//! The shows Kisetsu follows: taking AniList's list and schedules in, completion, pausing,
//! editing and deleting.
//!
//! Delete watched also removes completed shows once they are watched and hold no download.

use std::collections::{BTreeSet, HashMap, HashSet};

use jiff::{SignedDuration, Timestamp};
use kisetsu_clients::anilist::{AiringEpisode, ListEntry, Schedules};
use kisetsu_db::StoredEnum;
use kisetsu_db::schema::{
    DismissedShow, Download, DownloadState, EndReason, Episode, EpisodeOffset, Feed, FeedState,
    OffsetSource, PausedBy, ScheduleState, Show,
};
use kisetsu_domain::enums::EpisodeStatus;
use tracing::debug;

use crate::context::{Context, get_state, set_state};
use crate::downloads::{self, state_list};
use crate::error::{Error, Result};
use crate::library::{self, MovePlan};
use crate::{feeds, ingest, legacy, tags, watched};

/// Per-episode air times are refreshed this often.
pub const SCHEDULE_MAX_AGE: SignedDuration = SignedDuration::from_hours(6);
/// Shows whose past episodes are all dated only need what is still to come; this far back is
/// re-read.
pub const SCHEDULE_REFRESH_LOOKBACK: SignedDuration = SignedDuration::from_hours(3 * 24);
/// A first fetch reaches back far enough to date every episode of a current-season show.
pub const SCHEDULE_FULL_LOOKBACK: SignedDuration = SignedDuration::from_hours(180 * 24);
/// A finished show keeps its season open this long after the finale aired if it was missed.
const FINALE_GRACE: SignedDuration = SignedDuration::from_hours(14 * 24);
const ALL_PAUSED_KEY: &str = "all_paused";

/// Why a change to a show was not made. The messages are shown to the user.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Refusal {
    #[error(
        "Some of this show's downloads are still moving to their folder. Try again in a moment."
    )]
    DownloadsMoving,
    #[error("Pick a feed before setting its episode offset.")]
    NoFeedForOffset,
    #[error("Episode {number} is not skipped.")]
    NotSkipped { number: i64 },
}

/// What taking AniList's list in did.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ApplyResult {
    /// The shows that were new.
    pub added: Vec<Show>,
    pub logs: Vec<String>,
}

/// The changes the user asks for in a show. A field left `None` stays as it is.
#[derive(Debug, Clone, Default)]
pub struct Edit {
    pub save_folder: Option<String>,
    /// Replaces the hand-written names; the names AniList gives stay.
    pub aliases: Option<Vec<String>>,
    pub category: Option<String>,
    /// A negative ratio means the default.
    pub seed_ratio: Option<f64>,
    /// Lets go of the feed the show is held to, so that its profile picks again.
    pub unlock: bool,
    pub episode_offset: Option<i64>,
    pub filenames: Option<downloads::naming::Rules>,
}

/// What deleting a show may also remove.
#[derive(Debug, Clone, Copy, Default)]
pub struct Delete<'a> {
    /// Remember the delete, so the next sync does not add the show back while it is still on the
    /// AniList list.
    pub dismiss: bool,
    pub delete_torrents: bool,
    pub delete_files: bool,
    /// The torrents to delete, when the caller already looked them up.
    pub hashes: Option<&'a [String]>,
}

pub fn all_paused(ctx: &Context<'_>) -> Result<bool> {
    Ok(get_state(ctx.conn, ALL_PAUSED_KEY, "")? == "1")
}

/// Takes a completed show back to downloading; while every show is paused it is too.
pub fn reopen(ctx: &Context<'_>, show: &mut Show) -> Result<()> {
    show.completed = false;
    if !show.paused && all_paused(ctx)? {
        show.paused = true;
        show.paused_by = Some(PausedBy::All);
    }
    Ok(())
}

/// The show's episode rows, creating the ones from 1 up to the known season length.
pub fn ensure_episodes(ctx: &Context<'_>, show: &Show) -> Result<Vec<Episode>> {
    let mut rows = Episode::select(ctx.conn, "WHERE show_id = ? ORDER BY id", [show.id])?;
    if let Some(total) = show.total_episodes.filter(|total| *total != 0) {
        rows = without_surplus(ctx, rows, total)?;
    }
    let known: BTreeSet<i64> = rows.iter().map(|row| row.number).collect();
    let target = match show.total_episodes.filter(|total| *total != 0) {
        Some(total) => total,
        None => show
            .next_airing_episode
            .unwrap_or(0)
            .max(known.last().copied().unwrap_or(0))
            .max(1),
    };
    for number in 1..=target {
        if known.contains(&number) {
            continue;
        }
        let mut row = Episode {
            id: None,
            show_id: show.id.unwrap_or_default(),
            number,
            air_at: None,
            schedule_state: ScheduleState::Unknown,
            status: EpisodeStatus::Wanted,
            current_download_id: None,
            retry_after: None,
            last_error: None,
            attempts: 0,
        };
        if watched::is_watched(ctx, show, number) {
            row.status = EpisodeStatus::Skipped;
        }
        row.id = Some(row.insert(ctx.conn)?);
        rows.push(row);
    }
    Ok(rows)
}

/// Drops the rows past a season length AniList has lowered, which would wait for a release that
/// never comes. One that ever had a download, or that the user skipped, stays.
fn without_surplus(ctx: &Context<'_>, rows: Vec<Episode>, total: i64) -> Result<Vec<Episode>> {
    let surplus: Vec<i64> = rows
        .iter()
        .filter(|row| {
            row.number > total
                && matches!(row.status, EpisodeStatus::Wanted | EpisodeStatus::Missed)
        })
        .filter_map(|row| row.id)
        .collect();
    let mut used: HashSet<i64> = HashSet::new();
    let mut statement = ctx
        .conn
        .prepare_cached("SELECT 1 FROM downloads WHERE episode_id = ? LIMIT 1")?;
    for id in &surplus {
        if statement.exists([id])? {
            used.insert(*id);
        }
    }
    let mut kept = Vec::with_capacity(rows.len());
    for row in rows {
        match row.id {
            Some(id) if surplus.contains(&id) && !used.contains(&id) => {
                ctx.conn
                    .execute("DELETE FROM episodes WHERE id = ?", [id])?;
            }
            _ => kept.push(row),
        }
    }
    Ok(kept)
}

fn has_aired(ctx: &Context<'_>, episode: &Episode) -> bool {
    episode.air_at.is_some_and(|air_at| air_at <= ctx.now)
}

/// Whether every episode of a finished season is accounted for.
///
/// Every episode up to the season length must be completed, skipped by the user or missed (no
/// longer retrievable), and at least one completed, unless the user watched them all. A finale
/// that was only just given up on keeps the season open for as long as the grabber keeps looking
/// for it.
pub fn final_episode_accounted(ctx: &Context<'_>, show: &Show) -> Result<bool> {
    let (Some(total), Some(show_id)) = (show.total_episodes.filter(|total| *total > 0), show.id)
    else {
        return Ok(false);
    };
    let episodes = Episode::select(
        ctx.conn,
        "WHERE show_id = ? AND number BETWEEN 1 AND ? ORDER BY id",
        (show_id, total),
    )?;
    // The list can call a show finished and give its length before the last rows are made.
    if i64::try_from(episodes.len()).unwrap_or(i64::MAX) < total {
        return Ok(false);
    }
    if let Some(next) = show.next_airing_episode.filter(|next| *next != 0) {
        let ahead = show.next_airing_at.is_some_and(|at| at > ctx.now);
        // The list stops moving the next episode on for a show that left it, so the finale's own
        // air time counts too.
        let finale_aired = episodes
            .iter()
            .any(|episode| episode.number == total && has_aired(ctx, episode));
        if next <= total && ahead || next < total && !finale_aired {
            return Ok(false);
        }
    }
    let accounted = |episode: &Episode| match episode.status {
        EpisodeStatus::Completed | EpisodeStatus::Skipped => true,
        EpisodeStatus::Missed => {
            let recent_finale = episode.number == total
                && episode
                    .air_at
                    .is_some_and(|air_at| ctx.now.duration_since(air_at) <= FINALE_GRACE);
            !recent_finale
        }
        _ => false,
    };
    // A season the user watched to the end needs nothing downloaded, even when every episode was
    // skipped as watched.
    let obtained = episodes
        .iter()
        .any(|episode| episode.status == EpisodeStatus::Completed)
        || show.watched.is_some_and(|watched| watched >= total);
    Ok(episodes.iter().all(accounted) && obtained)
}

fn set_if<T: PartialEq>(field: &mut T, value: T) -> bool {
    if *field == value {
        return false;
    }
    *field = value;
    true
}

/// `Some(text)` unless `text` is empty.
pub(crate) fn present(text: &str) -> Option<String> {
    (!text.is_empty()).then(|| text.to_owned())
}

fn update_existing(
    ctx: &mut Context<'_>,
    show: &mut Show,
    data: &ListEntry,
    logs: &mut Vec<String>,
) -> Result<bool> {
    let mut updated = false;
    for (field, value) in [
        (&mut show.title_romaji, present(&data.title_romaji)),
        (&mut show.title_english, present(&data.title_english)),
        (&mut show.cover_image, present(&data.cover_image)),
        (&mut show.cover_color, present(&data.cover_color)),
        (&mut show.banner_image, present(&data.banner_image)),
        (
            &mut show.season_name,
            data.season
                .as_ref()
                .and_then(|season| present(season.as_str())),
        ),
    ] {
        if value.is_some() {
            updated |= set_if(field, value);
        }
    }
    if let Some(year) = data.season_year.filter(|year| *year != 0) {
        updated |= set_if(&mut show.season_year, Some(i64::from(year)));
    }
    updated |= set_if(&mut show.total_episodes, data.total_episodes);
    updated |= set_if(&mut show.anilist_status, present(data.status.as_str()));
    updated |= set_if(
        &mut show.list_status,
        data.list_status
            .as_ref()
            .and_then(|status| present(status.as_str())),
    );
    if let Some(progress) = data.progress {
        updated |= watched::note_progress(ctx, show, progress)?;
    }

    let incoming: BTreeSet<&str> = data
        .aliases
        .iter()
        .map(|alias| alias.trim())
        .filter(|alias| !alias.is_empty())
        .collect();
    let mut aliases = show.aliases();
    let missing: Vec<&str> = incoming
        .iter()
        .copied()
        .filter(|alias| !aliases.iter().any(|known| known == alias))
        .collect();
    if !missing.is_empty() {
        aliases.extend(missing.into_iter().map(str::to_owned));
        show.set_aliases(&aliases);
        updated = true;
    }

    let name = show.title(&ctx.settings.title_language);
    // The user's own list status never completes a show: a show finished watching keeps
    // downloading what it lacks.
    let finished = data.status.as_str() == "FINISHED" && data.next_airing_episode.is_none();
    if finished {
        if final_episode_accounted(ctx, show)? {
            updated |= set_if(&mut show.next_airing_episode, None);
            updated |= set_if(&mut show.next_airing_at, None);
            if !show.completed {
                show.completed = true;
                updated = true;
                let total = show.total_episodes.unwrap_or_default();
                logs.push(format!("'{name}' finished ({total}/{total} episodes)."));
            }
        } else if let Some(last) = show
            .total_episodes
            .filter(|total| *total != 0)
            .or(show.next_airing_episode.filter(|next| *next != 0))
        {
            updated |= set_if(&mut show.next_airing_episode, Some(last));
        }
    } else {
        updated |= set_if(&mut show.next_airing_episode, data.next_airing_episode);
        updated |= set_if(&mut show.next_airing_at, data.next_airing_at);
    }

    // A show completed on download evidence is reopened if that evidence was wrong.
    if show.completed && !final_episode_accounted(ctx, show)? {
        reopen(ctx, show)?;
        show.schedule_synced_at = None;
        updated = true;
    }
    Ok(updated)
}

/// A new, unsaved show for one AniList list entry.
pub fn show_from_entry(data: &ListEntry, paused_all: bool) -> Show {
    let mut show = Show {
        id: None,
        anilist_id: data.anilist_id,
        title_romaji: present(&data.title_romaji),
        title_english: present(&data.title_english),
        aliases_json: "[]".to_owned(),
        custom_aliases_json: "[]".to_owned(),
        cover_image: present(&data.cover_image),
        cover_color: present(&data.cover_color),
        banner_image: present(&data.banner_image),
        accent_hues: None,
        accent_src: None,
        cover_edge: None,
        cover_edge_src: None,
        season_name: data
            .season
            .as_ref()
            .map(|season| season.as_str().to_owned()),
        season_year: data.season_year.map(i64::from),
        total_episodes: data.total_episodes,
        anilist_status: present(data.status.as_str()),
        list_status: data
            .list_status
            .as_ref()
            .and_then(|status| present(status.as_str())),
        next_airing_episode: data.next_airing_episode,
        next_airing_at: data.next_airing_at,
        schedule_synced_at: None,
        feed_id: None,
        feed_state: FeedState::None,
        candidate_since: None,
        learned_name: None,
        learned_group: None,
        save_folder: String::new(),
        category: None,
        seed_ratio: None,
        qbit_tag: None,
        paused: paused_all,
        paused_by: paused_all.then_some(PausedBy::All),
        completed: false,
        last_backfill_at: None,
        watched: data.progress,
        watched_applied: data.progress,
    };
    show.set_aliases(&data.aliases);
    show
}

/// Updates the followed shows from AniList's list and adds the new ones.
pub fn apply_anilist(ctx: &mut Context<'_>, seasonal_list: &[ListEntry]) -> Result<ApplyResult> {
    apply_snapshot(ctx, seasonal_list, true)
}

pub(crate) fn apply_snapshot(
    ctx: &mut Context<'_>,
    seasonal_list: &[ListEntry],
    complete: bool,
) -> Result<ApplyResult> {
    let mut result = ApplyResult::default();
    let mut existing: HashMap<i64, Show> = Show::select(ctx.conn, "ORDER BY id", [])?
        .into_iter()
        .map(|show| (show.anilist_id, show))
        .collect();
    // Shows the user deleted stay out until they leave the AniList list.
    let mut dismissed: HashSet<i64> = DismissedShow::select(ctx.conn, "ORDER BY anilist_id", [])?
        .into_iter()
        .map(|row| row.anilist_id)
        .collect();
    let listed: HashSet<i64> = seasonal_list.iter().map(|entry| entry.anilist_id).collect();
    if complete && !listed.is_empty() {
        for gone in dismissed.difference(&listed) {
            ctx.conn
                .execute("DELETE FROM dismissed_shows WHERE anilist_id = ?", [gone])?;
        }
        dismissed.retain(|id| listed.contains(id));
    }
    let paused_all = all_paused(ctx)?;
    let default = crate::profiles::default_id(ctx)?;
    for data in seasonal_list {
        let anilist_id = data.anilist_id;
        if anilist_id == 0
            || (dismissed.contains(&anilist_id) && !existing.contains_key(&anilist_id))
        {
            continue;
        }
        if let Some(show) = existing.get_mut(&anilist_id) {
            if update_existing(ctx, show, data, &mut result.logs)? {
                show.update(ctx.conn)?;
            }
            apply_list_airing(ctx, show, data)?;
            continue;
        }
        let mut show = show_from_entry(data, paused_all);
        show.id = Some(show.insert(ctx.conn)?);
        if default != 0 {
            crate::profiles::assign(ctx, &show, default)?;
        }
        legacy::apply_pending(ctx, &mut show)?;
        apply_list_airing(ctx, &show, data)?;
        existing.insert(anilist_id, show.clone());
        result.added.push(show);
    }
    if !result.added.is_empty() {
        result.logs.push(format!(
            "Added {} new show(s) from AniList.",
            result.added.len()
        ));
        ctx.emit(&["shows"]);
    }
    Ok(result)
}

/// Removes a show and its downloads, but not its history; returns how many torrents were deleted
/// from qBittorrent.
pub fn delete_show(
    ctx: &mut Context<'_>,
    show: &mut Show,
    reason: &str,
    options: Delete<'_>,
) -> Result<usize> {
    let hashes: Vec<String> = if !options.delete_torrents {
        Vec::new()
    } else if let Some(given) = options.hashes {
        given.to_vec()
    } else {
        library::find_show_torrents(ctx, show)?
    };
    // Only a tag Kisetsu put on this show's torrents is its own to clear.
    let show_tag = show.qbit_tag.clone().filter(|tag| !tag.is_empty());
    for mut episode in Episode::select(ctx.conn, "WHERE show_id = ? ORDER BY id", [show.id])? {
        // The torrents to delete are in `hashes`; another show may follow any other.
        downloads::cancel_episode(ctx, show, &mut episode, reason, false, true)?;
    }
    if options.dismiss {
        let row = DismissedShow {
            anilist_id: show.anilist_id,
            created_at: ctx.now,
        };
        if row.update(ctx.conn)? == 0 {
            row.insert(ctx.conn)?;
        }
    }
    // The foreign key clears show_id on deletion. Keep the display data with
    // the events so it expires with History and cannot link to a reused ID.
    ctx.conn.execute(
        "UPDATE events SET show_title = ?, show_cover = ?, show_color = ? WHERE show_id = ?",
        (
            show.title(&ctx.settings.title_language),
            &show.cover_image,
            &show.cover_color,
            show.id,
        ),
    )?;
    ctx.conn
        .execute("DELETE FROM shows WHERE id = ?", [show.id])?;
    if !hashes.is_empty() {
        if options.delete_files {
            watched::delete_torrents(ctx, &hashes)?;
        } else {
            ctx.qbit()?.delete(&hashes, false)?;
        }
    }
    match show_tag {
        // The torrents stay, so the tag does too until none carries it; housekeeping clears it then.
        Some(tag) if !options.delete_torrents => tags::retire(ctx, Some(&tag))?,
        Some(tag) => {
            if let Err(error) = ctx.qbit()?.delete_tags(std::slice::from_ref(&tag)) {
                debug!("Could not delete the tag '{tag}': {error}");
            }
        }
        None => {}
    }
    downloads::naming::save_rules(ctx, show, &Default::default())?;
    // SQLite can give the next show the same id.
    if let Some(id) = show.id {
        ctx.caches.held.remove(&id);
        ctx.caches.misplaced.remove(&id);
        ctx.caches.searched.remove(&id);
        crate::backfill::forget_search(ctx, id)?;
        crate::grab::forget_decisions(ctx, Some(id))?;
        ctx.caches.off_schedule.remove(&id);
        ctx.caches.schedule_names.remove(&id);
        ctx.caches.skipped.remove(&id);
        ctx.caches.carried.remove(&id);
    }
    ctx.caches.matchers = None;
    ctx.emit(&["shows", "history", "profiles"]);
    Ok(hashes.len())
}

/// Takes back the user's choice to skip an episode, or gets one deleted after it was watched
/// again, so it is grabbed like any other.
pub fn want_episode(
    ctx: &mut Context<'_>,
    show: &mut Show,
    episode: &mut Episode,
) -> Result<String> {
    let cur = downloads::current(ctx, episode)?;
    let deleted = episode.status == EpisodeStatus::Completed
        && cur.is_some_and(|cur| {
            cur.end_reason == Some(EndReason::Watched) && cur.info_hash.is_none()
        });
    if episode.status != EpisodeStatus::Skipped && !deleted {
        return Err(Refusal::NotSkipped {
            number: episode.number,
        }
        .into());
    }
    if deleted {
        // The deleted release stays in the history; the episode no longer has it.
        episode.current_download_id = None;
    }
    episode.status = EpisodeStatus::Wanted;
    episode.update(ctx.conn)?;
    if show.completed {
        reopen(ctx, show)?;
        show.update(ctx.conn)?;
    }
    ctx.emit(&["shows", &format!("show:{}", show.id.unwrap_or_default())]);
    Ok(format!("Episode {} will be downloaded.", episode.number))
}

// -- schedules ----------------------------------------------------------------------------------

fn apply_list_airing(ctx: &mut Context<'_>, show: &Show, entry: &ListEntry) -> Result<()> {
    let mut episodes = ensure_episodes(ctx, show)?;
    if let Some((number, air_at)) = entry.next_airing_episode.zip(entry.next_airing_at)
        && let Some(episode) = episodes.iter_mut().find(|episode| episode.number == number)
        && apply_air_time(ctx, episode, air_at)?
    {
        ctx.emit(&["episodes", &format!("show:{}", episode.show_id)]);
    }
    Ok(())
}

/// Whether AniList calls the show finished, with no episode still to air.
pub(crate) fn finished_airing(ctx: &Context<'_>, show: &Show) -> bool {
    show.anilist_status.as_deref() == Some("FINISHED")
        && show.next_airing_at.is_none_or(|at| at <= ctx.now)
}

/// Episode numbers that should already have aired but have no air time yet.
pub fn undated_aired_numbers(ctx: &Context<'_>, show: &Show) -> Result<BTreeSet<i64>> {
    if show.anilist_status.as_deref() == Some("NOT_YET_RELEASED") {
        return Ok(BTreeSet::new());
    }
    let aired = match show.next_airing_episode.filter(|next| *next != 0) {
        // A finished show still missing episodes keeps its last one as the next.
        Some(next) if finished_airing(ctx, show) => next,
        Some(next) => next - 1,
        None => show.total_episodes.unwrap_or(0),
    };
    if aired <= 0 {
        return Ok(BTreeSet::new());
    }
    let dated: BTreeSet<i64> = ctx
        .conn
        .prepare_cached(
            "SELECT number FROM episodes WHERE show_id = ? AND number <= ? AND air_at IS NOT NULL",
        )?
        .query_map((show.id, aired), |row| row.get(0))?
        .collect::<std::result::Result<_, _>>()?;
    Ok((1..=aired)
        .filter(|number| !dated.contains(number))
        .collect())
}

pub fn schedule_is_dated(ctx: &Context<'_>, show: &Show) -> Result<bool> {
    Ok(show.schedule_synced_at.is_some() && undated_aired_numbers(ctx, show)?.is_empty())
}

/// Whether a windowed fetch returned an air time for every aired episode that still lacked one.
pub fn covers_undated(
    ctx: &Context<'_>,
    show: &Show,
    entries: Option<&[AiringEpisode]>,
) -> Result<bool> {
    let Some(entries) = entries else {
        return Ok(false);
    };
    let returned: BTreeSet<i64> = entries.iter().map(|entry| entry.episode).collect();
    Ok(undated_aired_numbers(ctx, show)?.is_subset(&returned))
}

/// Shows whose air times are older than the refresh age, the longest ago first.
pub fn schedules_due(ctx: &Context<'_>) -> Result<Vec<Show>> {
    let cutoff = ctx.now.saturating_sub(SCHEDULE_MAX_AGE).unwrap_or(ctx.now);
    let mut due = Vec::new();
    for show in Show::select(ctx.conn, "WHERE completed = 0 ORDER BY id", [])? {
        if show.schedule_synced_at.is_none_or(|synced| synced < cutoff)
            && !only_future_episode_is_dated(ctx, &show)?
        {
            due.push(show);
        }
    }
    due.sort_by_key(|show| show.schedule_synced_at);
    Ok(due)
}

/// A one-episode premiere with a date from the list already has its whole future schedule.
fn only_future_episode_is_dated(ctx: &Context<'_>, show: &Show) -> Result<bool> {
    if show.total_episodes != Some(1) || show.next_airing_episode != Some(1) {
        return Ok(false);
    }
    let Some(air_at) = show.next_airing_at.filter(|&at| at > ctx.now) else {
        return Ok(false);
    };
    Ok(
        Episode::find(ctx.conn, "WHERE show_id = ? AND number = 1", [show.id])?
            .is_some_and(|episode| episode.air_at == Some(air_at)),
    )
}

fn apply_air_time(ctx: &Context<'_>, episode: &mut Episode, air_at: Timestamp) -> Result<bool> {
    let aired = air_at <= ctx.now;
    let state = if aired {
        ScheduleState::Aired
    } else {
        ScheduleState::Scheduled
    };
    let mut changed = set_if(&mut episode.air_at, Some(air_at));
    changed |= set_if(&mut episode.schedule_state, state);
    if !aired && episode.status == EpisodeStatus::Missed {
        // AniList moved the air time into the future, so nothing was missed.
        episode.status = EpisodeStatus::Wanted;
        changed = true;
    }
    if changed {
        episode.update(ctx.conn)?;
    }
    Ok(changed)
}

/// Writes fetched air dates onto the shows' episodes.
pub fn apply_schedules(
    ctx: &mut Context<'_>,
    due: &mut [Show],
    schedules: &Schedules,
) -> Result<()> {
    let mut updated = 0;
    for show in due {
        let Some(entries) = schedules.get(&show.anilist_id) else {
            continue;
        };
        let mut by_number: HashMap<i64, Episode> = ensure_episodes(ctx, show)?
            .into_iter()
            .map(|row| (row.number, row))
            .collect();
        for entry in entries {
            let Some(episode) = by_number.get_mut(&entry.episode) else {
                continue;
            };
            apply_air_time(ctx, episode, entry.airing_at)?;
        }
        show.schedule_synced_at = Some(ctx.now);
        show.update(ctx.conn)?;
        updated += 1;
    }
    if updated > 0 {
        ctx.emit(&["shows"]);
    }
    Ok(())
}

/// Whether the last episode has aired and nothing is left to download, whatever AniList's next
/// air time says: it may be cleared already, or never have moved on.
///
/// A missed episode leaves the show to the list sync: a search that finds a release for one
/// reopens the show, which must stay open until it is grabbed.
fn season_over(ctx: &Context<'_>, show: &Show) -> Result<bool> {
    let last_aired = finished_airing(ctx, show)
        || Episode::find(
            ctx.conn,
            "WHERE show_id = ? AND number = ?",
            (show.id, show.total_episodes),
        )?
        .is_some_and(|episode| has_aired(ctx, &episode));
    let missed = Episode::find(
        ctx.conn,
        "WHERE show_id = ? AND status = 'MISSED'",
        [show.id],
    )?
    .is_some();
    Ok(last_aired && !missed && final_episode_accounted(ctx, show)?)
}

/// Marks the show completed; returns the line to log.
fn finish(ctx: &Context<'_>, show: &mut Show) -> Result<String> {
    show.next_airing_episode = None;
    show.next_airing_at = None;
    show.completed = true;
    show.update(ctx.conn)?;
    let total = show.total_episodes.unwrap_or_default();
    Ok(format!(
        "'{}' finished ({total}/{total} episodes).",
        show.title(&ctx.settings.title_language)
    ))
}

/// Deals with shows whose AniList air time has passed.
///
/// The schedule is never invented: an overdue episode is recorded as aired against its real air
/// time and left there, because guessing a weekly rollover would renumber a season against feeds
/// that carry absolute numbering.
pub fn rollover(ctx: &mut Context<'_>) -> Result<Vec<String>> {
    let mut logs = Vec::new();
    for mut show in Show::select(ctx.conn, "WHERE completed = 0 ORDER BY id", [])? {
        if !show.paused && season_over(ctx, &show)? {
            logs.push(finish(ctx, &mut show)?);
            continue;
        }
        let Some(next_at) = show
            .next_airing_at
            .filter(|at| !show.paused && *at <= ctx.now)
        else {
            continue;
        };
        let current = show
            .next_airing_episode
            .filter(|next| *next != 0)
            .unwrap_or(1);
        if let Some(total) = show.total_episodes.filter(|total| *total != 0)
            && current >= total
        {
            if final_episode_accounted(ctx, &show)? {
                logs.push(finish(ctx, &mut show)?);
            }
            continue;
        }
        match Episode::find(
            ctx.conn,
            "WHERE show_id = ? AND number = ?",
            (show.id, current),
        )? {
            Some(mut episode) => {
                if episode.schedule_state != ScheduleState::Aired {
                    episode.schedule_state = ScheduleState::Aired;
                    episode.update(ctx.conn)?;
                }
            }
            None => {
                Episode {
                    id: None,
                    show_id: show.id.unwrap_or_default(),
                    number: current,
                    air_at: Some(next_at),
                    schedule_state: ScheduleState::Aired,
                    status: EpisodeStatus::Wanted,
                    current_download_id: None,
                    retry_after: None,
                    last_error: None,
                    attempts: 0,
                }
                .insert(ctx.conn)?;
            }
        }
    }
    if !logs.is_empty() {
        ctx.emit(&["shows"]);
    }
    Ok(logs)
}

// -- pausing ------------------------------------------------------------------------------------

/// Stops the show's grabs. Torrents already added keep going; only adds that qBittorrent has not
/// shown yet are canceled.
pub fn pause(ctx: &mut Context<'_>, show: &mut Show, by: PausedBy) -> Result<()> {
    show.paused = true;
    show.paused_by = Some(by);
    show.update(ctx.conn)?;
    for mut episode in Episode::select(ctx.conn, "WHERE show_id = ? ORDER BY id", [show.id])? {
        downloads::cancel_episode(ctx, show, &mut episode, "Show paused by user.", true, false)?;
    }
    ctx.emit(&["shows", &format!("show:{}", show.id.unwrap_or_default())]);
    Ok(())
}

pub fn resume(ctx: &mut Context<'_>, show: &mut Show) -> Result<()> {
    show.paused = false;
    show.paused_by = None;
    show.update(ctx.conn)?;
    // Resuming the last show that was paused with all of them ends that pause: shows added later
    // are not paused, and completed ones get their corrected releases.
    if all_paused(ctx)?
        && Show::find(ctx.conn, "WHERE paused_by = ?", [PausedBy::All.name()])?.is_none()
    {
        set_state(ctx.conn, ALL_PAUSED_KEY, "0")?;
    }
    ctx.emit(&["shows", &format!("show:{}", show.id.unwrap_or_default())]);
    Ok(())
}

/// Pauses every show that is not paused or completed; returns how many.
pub fn pause_all(ctx: &mut Context<'_>) -> Result<usize> {
    let shows = Show::select(
        ctx.conn,
        "WHERE completed = 0 AND paused = 0 ORDER BY id",
        [],
    )?;
    let count = shows.len();
    for mut show in shows {
        pause(ctx, &mut show, PausedBy::All)?;
    }
    set_state(ctx.conn, ALL_PAUSED_KEY, "1")?;
    Ok(count)
}

/// Resumes only the shows `pause_all` paused; shows the user paused by hand stay paused. Returns
/// the ids of the resumed ones.
pub fn resume_all(ctx: &mut Context<'_>) -> Result<Vec<i64>> {
    let shows = Show::select(
        ctx.conn,
        "WHERE paused_by = ? ORDER BY id",
        [PausedBy::All.name()],
    )?;
    let ids = shows.iter().filter_map(|show| show.id).collect();
    for mut show in shows {
        resume(ctx, &mut show)?;
    }
    set_state(ctx.conn, ALL_PAUSED_KEY, "0")?;
    Ok(ids)
}

/// Returns every hand-pinned show to automatic discovery; shows with a proven feed keep it.
pub fn auto_discover_all(ctx: &mut Context<'_>) -> Result<usize> {
    let shows = Show::select(
        ctx.conn,
        "WHERE feed_state = ? ORDER BY id",
        [FeedState::Pinned.name()],
    )?;
    let count = shows.len();
    for mut show in shows {
        release_feed(ctx, &mut show)?;
    }
    Ok(count)
}

/// Back to automatic discovery. Adds qBittorrent has not shown yet are canceled: they come from
/// the old feed and, once they appeared, would lock the show to it again.
pub fn release_feed(ctx: &mut Context<'_>, show: &mut Show) -> Result<()> {
    feeds::release(ctx, show)?;
    let pending = Download::select(
        ctx.conn,
        &format!(
            "WHERE episode_id IN (SELECT id FROM episodes WHERE show_id = ?) \
             AND state IN ({}) ORDER BY id",
            state_list(&[DownloadState::Adding, DownloadState::RetryWait])
        ),
        [show.id],
    )?;
    for mut dl in pending {
        if downloads::locate(ctx, &mut dl)?.is_none() {
            downloads::cancel_download(
                ctx,
                show,
                &mut dl,
                "Canceled: the show went back to auto-discover.",
                true,
            )?;
        }
    }
    Ok(())
}

// -- editing ------------------------------------------------------------------------------------

/// The user's own numbering offset for a feed; it survives a canceled grab.
pub fn set_manual_offset(
    ctx: &Context<'_>,
    show: &Show,
    feed: Option<&Feed>,
    offset: i64,
) -> Result<()> {
    let Some(feed) = feed else {
        return Err(Refusal::NoFeedForOffset.into());
    };
    let mut row = EpisodeOffset::find(
        ctx.conn,
        "WHERE show_id = ? AND feed_id = ?",
        (show.id, feed.id),
    )?
    .unwrap_or(EpisodeOffset {
        id: None,
        show_id: show.id.unwrap_or_default(),
        feed_id: feed.id.unwrap_or_default(),
        offset: 0,
        source: OffsetSource::Inferred,
        evidence_count: 0,
        first_evidence_at: None,
        last_evidence_at: None,
    });
    row.offset = offset;
    row.source = OffsetSource::Manual;
    row.last_evidence_at = Some(ctx.now);
    if row.id.is_some() {
        row.update(ctx.conn)?;
    } else {
        row.insert(ctx.conn)?;
    }
    Ok(())
}

/// Moves the downloads already made to the show's new folder, unless qBittorrent cannot be asked.
fn plan_folder_move(
    ctx: &mut Context<'_>,
    show: &Show,
    folder: &str,
) -> Result<Option<Vec<MovePlan>>> {
    let settings = ctx.settings.clone();
    let language = settings.title_language.clone();
    let plan = library::plan_move(
        ctx,
        std::slice::from_ref(show),
        |shown| {
            let mut moved = shown.clone();
            moved.save_folder = folder.to_owned();
            library::save_path(&settings, &moved, &language)
        },
        true,
    );
    match plan {
        Ok(plan) => Ok(Some(plan)),
        Err(Error::Qbit(_)) => Ok(None),
        Err(other) => Err(other),
    }
}

/// Applies the user's changes to a show; returns what to tell them.
pub fn edit_show(ctx: &mut Context<'_>, show: &mut Show, edit: &Edit) -> Result<String> {
    if let Some(rules) = &edit.filenames {
        downloads::naming::save_rules(ctx, show, rules)?;
    }
    let mut moves: Option<Vec<MovePlan>> = None;
    let mut moves_unreachable = false;
    if let Some(requested) = &edit.save_folder {
        let value = requested.trim();
        let folder = if value.is_empty() || value == "{name}" {
            ""
        } else {
            value
        };
        if folder != show.save_folder {
            match plan_folder_move(ctx, show, folder)? {
                Some(plan) => {
                    if plan.iter().any(|item| item.moving > 0) {
                        return Err(Refusal::DownloadsMoving.into());
                    }
                    moves = Some(plan);
                }
                None => moves_unreachable = true,
            }
            show.save_folder = folder.to_owned();
        }
    }
    if let Some(aliases) = &edit.aliases {
        // Only the hand-written set is replaced; AniList re-supplies its own on every sync.
        let names: Vec<&str> = aliases
            .iter()
            .map(|alias| alias.trim())
            .filter(|alias| !alias.is_empty())
            .collect();
        show.set_custom_aliases(&names);
        ctx.caches.matchers = None;
    }
    if let Some(category) = &edit.category {
        show.category = present(category.trim());
    }
    if let Some(ratio) = edit.seed_ratio {
        show.seed_ratio = (ratio >= 0.0).then_some(ratio);
    }
    // What is saved so far is what the steps below read.
    show.update(ctx.conn)?;
    let mut message = "Saved.".to_owned();
    if edit.unlock {
        release_feed(ctx, show)?;
        message = format!(
            "'{}' is unlocked. Its profile picks the next release.",
            show.title(&ctx.settings.title_language)
        );
    }
    if let Some(offset) = edit.episode_offset {
        let feed = feeds::feed_by_id(ctx, show.feed_id)?;
        set_manual_offset(ctx, show, feed.as_ref(), offset)?;
    }
    show.update(ctx.conn)?;
    if edit.aliases.is_some() {
        ingest::ensure_matches_current(ctx)?;
    }
    ctx.emit(&["shows", &format!("show:{}", show.id.unwrap_or_default())]);
    match moves.filter(|plan| !plan.is_empty()) {
        Some(plan) => {
            ctx.checkpoint()?;
            let moved = library::relocate_torrents(ctx, &plan)?;
            message.push(' ');
            message.push_str(&moved.logs.join(" "));
        }
        None if moves_unreachable => message.push_str(
            " qBittorrent could not be reached, so the downloads already made stayed in the old folder.",
        ),
        None => {}
    }
    Ok(message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::Caches;
    use crate::fakes::{START, anilist_show};

    #[test]
    fn only_a_complete_sync_can_forget_a_dismissal() {
        let conn = kisetsu_db::store::open_in_memory().unwrap();
        let mut caches = Caches::default();
        let mut ctx = Context::new(&conn, START, &mut caches).unwrap();
        DismissedShow {
            anilist_id: 1,
            created_at: START,
        }
        .insert(&conn)
        .unwrap();
        let other = [anilist_show(2, "Other")];
        let dismissed = [anilist_show(1, "Dismissed")];
        assert_eq!(
            apply_snapshot(&mut ctx, &other, false).unwrap().added.len(),
            1
        );
        assert!(
            apply_anilist(&mut ctx, &dismissed)
                .unwrap()
                .added
                .is_empty()
        );
        apply_anilist(&mut ctx, &other).unwrap();
        assert_eq!(apply_anilist(&mut ctx, &dismissed).unwrap().added.len(), 1);
    }

    #[test]
    fn the_list_dates_a_premiere_and_updates_an_air_time_that_moved() {
        let conn = kisetsu_db::store::open_in_memory().unwrap();
        let mut caches = Caches::default();
        let mut ctx = Context::new(&conn, START, &mut caches).unwrap();
        let initial = START.checked_add(SignedDuration::from_hours(48)).unwrap();
        let mut entry = ListEntry {
            status: kisetsu_clients::anilist::MediaStatus::NotYetReleased,
            total_episodes: Some(1),
            next_airing_episode: Some(1),
            next_airing_at: Some(initial),
            ..anilist_show(1, "Synthetic")
        };
        let added = apply_anilist(&mut ctx, std::slice::from_ref(&entry)).unwrap();
        let show_id = added.added[0].id;
        let episode = || {
            Episode::find(&conn, "WHERE show_id = ? AND number = 1", [show_id])
                .unwrap()
                .unwrap()
        };
        let mut row = episode();
        assert_eq!(row.air_at, Some(initial));
        assert!(schedules_due(&ctx).unwrap().is_empty());

        row.status = EpisodeStatus::Missed;
        row.update(&conn).unwrap();
        let moved = initial.checked_add(SignedDuration::from_hours(24)).unwrap();
        ctx.now = initial;
        entry.next_airing_at = Some(moved);
        apply_anilist(&mut ctx, &[entry]).unwrap();
        let row = episode();
        assert_eq!(row.air_at, Some(moved));
        assert_eq!(row.status, EpisodeStatus::Wanted);
        assert_eq!(row.schedule_state, ScheduleState::Scheduled);

        ctx.now = moved;
        assert_eq!(schedules_due(&ctx).unwrap().len(), 1);
    }

    #[test]
    fn a_finale_downloaded_after_the_list_cleared_its_air_time_completes_the_show() {
        let conn = kisetsu_db::store::open_in_memory().unwrap();
        let mut caches = Caches::default();
        let mut ctx = Context::new(&conn, START, &mut caches).unwrap();
        let mut entry = ListEntry {
            status: kisetsu_clients::anilist::MediaStatus::Releasing,
            total_episodes: Some(2),
            next_airing_episode: Some(2),
            next_airing_at: Some(START),
            ..anilist_show(1, "Synthetic")
        };
        let added = apply_anilist(&mut ctx, std::slice::from_ref(&entry)).unwrap();
        let show_id = added.added[0].id;
        // The finale aired, but AniList does not call the show finished yet.
        entry.next_airing_episode = None;
        entry.next_airing_at = None;
        apply_anilist(&mut ctx, &[entry]).unwrap();
        let set = |number: i64, status: EpisodeStatus, air_at: Timestamp| {
            let mut row =
                Episode::find(&conn, "WHERE show_id = ? AND number = ?", (show_id, number))
                    .unwrap()
                    .unwrap();
            row.status = status;
            row.air_at = Some(air_at);
            row.update(&conn).unwrap();
        };
        let completed = |ctx: &mut Context<'_>| {
            rollover(ctx).unwrap();
            Show::find(&conn, "WHERE id = ?", [show_id])
                .unwrap()
                .unwrap()
                .completed
        };
        let week = SignedDuration::from_hours(7 * 24);
        let (before, after) = (START - week, START + week);

        set(1, EpisodeStatus::Completed, before);
        set(2, EpisodeStatus::Wanted, START);
        assert!(!completed(&mut ctx), "the finale is not downloaded");
        set(2, EpisodeStatus::Completed, after);
        assert!(!completed(&mut ctx), "the finale has not aired");
        set(1, EpisodeStatus::Missed, before);
        set(2, EpisodeStatus::Completed, START);
        assert!(
            !completed(&mut ctx),
            "a missed episode may still be grabbed"
        );
        set(1, EpisodeStatus::Completed, before);
        assert!(completed(&mut ctx));
    }

    /// A followed show with every episode downloaded; episode 1 aired a week ago.
    fn downloaded(ctx: &mut Context<'_>, entry: &ListEntry) -> Show {
        let show = apply_anilist(ctx, std::slice::from_ref(entry))
            .unwrap()
            .added
            .remove(0);
        for mut row in Episode::select(ctx.conn, "WHERE show_id = ?", [show.id]).unwrap() {
            row.status = EpisodeStatus::Completed;
            if row.number == 1 {
                row.air_at = Some(START - SignedDuration::from_hours(7 * 24));
            }
            row.update(ctx.conn).unwrap();
        }
        show
    }

    fn stored(ctx: &Context<'_>, show: &Show) -> Show {
        Show::find(ctx.conn, "WHERE id = ?", [show.id])
            .unwrap()
            .unwrap()
    }

    #[test]
    fn a_finished_show_completes_without_an_air_time_for_its_finale() {
        let conn = kisetsu_db::store::open_in_memory().unwrap();
        let mut caches = Caches::default();
        let mut ctx = Context::new(&conn, START, &mut caches).unwrap();
        let entry = ListEntry {
            status: kisetsu_clients::anilist::MediaStatus::Finished,
            total_episodes: Some(2),
            ..anilist_show(1, "Synthetic")
        };
        let show = downloaded(&mut ctx, &entry);
        rollover(&mut ctx).unwrap();
        assert!(stored(&ctx, &show).completed);
    }

    #[test]
    fn a_show_that_left_the_list_completes_once_its_finale_airs() {
        let conn = kisetsu_db::store::open_in_memory().unwrap();
        let mut caches = Caches::default();
        let mut ctx = Context::new(&conn, START, &mut caches).unwrap();
        // The list was last read a week before the finale, and never says what airs next again.
        let entry = ListEntry {
            total_episodes: Some(2),
            next_airing_episode: Some(1),
            next_airing_at: Some(START - SignedDuration::from_hours(7 * 24)),
            ..anilist_show(1, "Synthetic")
        };
        let show = downloaded(&mut ctx, &entry);
        let mut finale = Episode::find(
            &conn,
            "WHERE show_id = ? AND number = 2",
            [show.id.unwrap()],
        )
        .unwrap()
        .unwrap();
        finale.air_at = Some(START + SignedDuration::from_hours(1));
        finale.update(&conn).unwrap();
        rollover(&mut ctx).unwrap();
        assert!(!stored(&ctx, &show).completed, "the finale has not aired");
        ctx.now = START + SignedDuration::from_hours(1);
        rollover(&mut ctx).unwrap();
        assert!(stored(&ctx, &show).completed);
    }

    #[test]
    fn a_show_watched_to_the_end_stays_completed_without_deleting_watched_episodes() {
        let conn = kisetsu_db::store::open_in_memory().unwrap();
        let mut caches = Caches::default();
        let mut ctx = Context::new(&conn, START, &mut caches).unwrap();
        ctx.settings.delete_watched = true;
        let entry = ListEntry {
            status: kisetsu_clients::anilist::MediaStatus::Finished,
            total_episodes: Some(2),
            progress: Some(2),
            ..anilist_show(1, "Synthetic")
        };
        let show = apply_anilist(&mut ctx, std::slice::from_ref(&entry))
            .unwrap()
            .added
            .remove(0);
        apply_anilist(&mut ctx, std::slice::from_ref(&entry)).unwrap();
        assert!(stored(&ctx, &show).completed);
        ctx.settings.delete_watched = false;
        apply_anilist(&mut ctx, &[entry]).unwrap();
        assert!(stored(&ctx, &show).completed);
    }

    #[test]
    fn a_show_is_not_finished_before_its_last_episodes_have_rows() {
        let conn = kisetsu_db::store::open_in_memory().unwrap();
        let mut caches = Caches::default();
        let mut ctx = Context::new(&conn, START, &mut caches).unwrap();
        let mut entry = ListEntry {
            next_airing_episode: Some(2),
            next_airing_at: Some(START),
            ..anilist_show(1, "Synthetic")
        };
        let show = downloaded(&mut ctx, &entry);
        // The sync that gives the season's length also says the show finished.
        entry.status = kisetsu_clients::anilist::MediaStatus::Finished;
        entry.total_episodes = Some(3);
        entry.next_airing_episode = None;
        entry.next_airing_at = None;
        apply_anilist(&mut ctx, &[entry]).unwrap();
        assert!(!stored(&ctx, &show).completed);
        let finale = Episode::find(
            &conn,
            "WHERE show_id = ? AND number = 3",
            [show.id.unwrap()],
        )
        .unwrap()
        .unwrap();
        assert_eq!(finale.status, EpisodeStatus::Wanted);
        // Its air time is still unknown, so the full schedule is asked for.
        assert!(
            undated_aired_numbers(&ctx, &stored(&ctx, &show))
                .unwrap()
                .contains(&3)
        );
    }

    #[test]
    fn a_reused_show_id_does_not_inherit_the_previous_shows_hold() {
        let conn = kisetsu_db::store::open_in_memory().unwrap();
        let mut caches = Caches::default();
        let mut ctx = Context::new(&conn, START, &mut caches).unwrap();
        let mut first = show_from_entry(&anilist_show(1, "First"), false);
        let id = first.insert(&conn).unwrap();
        first.id = Some(id);
        library::hold(&mut ctx, id);
        ctx.caches.carried.insert(id, false);
        delete_show(&mut ctx, &mut first, "Removed", Delete::default()).unwrap();
        let next = show_from_entry(&anilist_show(2, "Next"), false)
            .insert(&conn)
            .unwrap();
        assert_eq!(next, id);
        assert!(!library::held_ids(&ctx).contains(&next));
        assert!(!ctx.caches.carried.contains_key(&next));
    }
}
