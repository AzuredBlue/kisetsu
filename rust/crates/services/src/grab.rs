//! Deciding which stored feed item becomes which episode's download, and which episodes are
//! missed.
//!
//! A pass holds one copy of each show and episode it works on and hands it to what it calls, so
//! what a download or a feed lock changes is seen by the rest of the pass.

use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use jiff::{SignedDuration, Timestamp};
use kisetsu_db::schema::{
    Download, Episode, EpisodeOffset, EventKind, Feed, FeedItem, FeedState, OffsetSource, Show,
};
use kisetsu_domain::enums::EpisodeStatus;
use kisetsu_domain::matcher::{
    DatedMatch, Matcher, Shortlist, broad_match, build_matcher, decide_dated, narrow_to_feed,
};
use kisetsu_domain::numbering::{LedgerRow, SeasonFacts, inferred_offset, rebase_plan};
use kisetsu_domain::parsing::{
    is_batch, names_something_else, parse_release_title, release_resolution, release_season,
    resolution_rank, season_conflict, strip_batch,
};
use kisetsu_domain::schedule::{
    RELEASE_HOLDING, ShowFacts, air_horizon, date_mapped_episode, is_dated, latest_aired,
    missed_numbers, premiere_out_of_reach, published_before_air,
};
use tracing::warn;

use crate::backfill;
use crate::context::{Context, get_state, set_state};
use crate::downloads::{self, StartOptions};
use crate::error::{Error, Result};
use crate::events::{self, Subject};
use crate::facts::facts_for;
use crate::feeds::{self, Carrier};
use crate::ingest::{self, followed_shows};
use crate::library;
use crate::notices;
use crate::profiles::{self, Profile};
use crate::shows;
use crate::watched;

/// An episode older than this is not taken from an item whose publish date says nothing.
const HUNTING_RECENT: SignedDuration = SignedDuration::from_hours(14 * 24);

/// What a grab pass did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GrabResult {
    pub started: usize,
    pub missed: usize,
    /// qBittorrent errors, which stop the pass.
    pub errors: Vec<String>,
    /// Shows whose pass broke on something else ("Name: error"); the others were still grabbed
    /// for.
    pub failed: Vec<String>,
    /// By show looked at: whether a feed it may read carries any release of it.
    pub carried: BTreeMap<i64, bool>,
}

/// A stored feed item that is some episode of the show.
#[derive(Debug, Clone, PartialEq)]
pub struct Resolved {
    pub preferred: i64,
    pub item: FeedItem,
    /// The rule of the show's profile that takes it.
    pub rule: usize,
    /// The number the feed gives the episode.
    pub raw: i64,
    /// The episode's number in the show.
    pub number: i64,
    pub version: i64,
    /// The item's torrent holds another episode too (a double episode), so it is added once and
    /// never replaced on its own.
    pub shared: bool,
}

/// What grabbing for one show needs: its episodes, schedule and the downloads they hold.
#[derive(Debug, Clone)]
pub struct ShowState {
    profile: Profile,
    preferred: i64,
    quality_upgrades: bool,
    pub episodes: Vec<Episode>,
    index: HashMap<i64, usize>,
    /// By episode id: the download it currently has its release from.
    pub current: HashMap<i64, Option<Download>>,
    /// By episode id: the versions that failed for good.
    pub failed: HashMap<i64, HashSet<i64>>,
    pub target_count: i64,
    pub newest_aired: Option<i64>,
    pub horizon: Timestamp,
    pub air_times: Vec<(i64, Timestamp)>,
    pub first_air: Option<Timestamp>,
}

impl ShowState {
    pub fn episode(&self, number: i64) -> Option<&Episode> {
        self.index.get(&number).map(|at| &self.episodes[*at])
    }

    fn episode_mut(&mut self, number: i64) -> Option<&mut Episode> {
        let at = *self.index.get(&number)?;
        self.episodes.get_mut(at)
    }

    /// The download an episode has its release from.
    pub fn current_of(&self, episode: &Episode) -> Option<&Download> {
        self.current
            .get(&episode.id.unwrap_or_default())
            .and_then(Option::as_ref)
    }

    /// The version the episode holds, or 1 when it holds none.
    pub fn held_version(&self, episode: &Episode) -> i64 {
        match self.current_of(episode) {
            Some(cur)
                if RELEASE_HOLDING.contains(&episode.status)
                    || episode.status == EpisodeStatus::Failed =>
            {
                cur.version
            }
            _ => 1,
        }
    }

    fn failed_versions(&self, episode: &Episode) -> Option<&HashSet<i64>> {
        self.failed.get(&episode.id.unwrap_or_default())
    }

    /// Whether the version of the entry already failed for good.
    fn failed_for_good(&self, entry: &Resolved) -> bool {
        self.episode(entry.number)
            .and_then(|episode| self.failed_versions(episode))
            .is_some_and(|versions| versions.contains(&entry.version))
    }

    /// Whether the entry is for an episode still to get. A failed one is only served by a version
    /// newer than the one that failed.
    fn lacks(&self, entry: &Resolved) -> bool {
        self.episode(entry.number).is_some_and(|episode| {
            wants(episode)
                || (episode.status == EpisodeStatus::Failed
                    && entry.version > self.held_version(episode))
        })
    }
}

pub fn show_state(ctx: &Context<'_>, show: &Show, facts: &ShowFacts) -> Result<ShowState> {
    let episodes = Episode::select(ctx.conn, "WHERE show_id = ? ORDER BY number", [show.id])?;
    let mut current = HashMap::new();
    let mut failed: HashMap<i64, HashSet<i64>> = HashMap::new();
    if !episodes.is_empty() {
        let downloads = Download::select(
            ctx.conn,
            "WHERE episode_id IN (SELECT id FROM episodes WHERE show_id = ?)",
            [show.id],
        )?;
        let by_id: HashMap<i64, &Download> = downloads
            .iter()
            .filter_map(|dl| Some((dl.id?, dl)))
            .collect();
        for episode in &episodes {
            let held = episode
                .current_download_id
                .and_then(|id| by_id.get(&id))
                .map(|dl| (*dl).clone());
            current.insert(episode.id.unwrap_or_default(), held);
        }
        for dl in &downloads {
            if downloads::is_final_failure(dl) {
                failed.entry(dl.episode_id).or_default().insert(dl.version);
            }
        }
    }
    let canonical_max = episodes
        .iter()
        .map(|episode| episode.number)
        .max()
        .unwrap_or(0);
    let target_count = show
        .total_episodes
        .filter(|total| *total != 0)
        .unwrap_or_else(|| {
            show.next_airing_episode
                .unwrap_or(0)
                .max(canonical_max)
                .max(1)
        });
    let horizon = air_horizon(facts, ctx.now, ctx.tolerance_hours());
    let air_times: Vec<(i64, Timestamp)> = episodes
        .iter()
        .filter_map(|episode| Some((episode.number, episode.air_at?)))
        .collect();
    let index = episodes
        .iter()
        .enumerate()
        .map(|(at, episode)| (episode.number, at))
        .collect();
    let profile = profiles::for_show(ctx, show.id)?;
    Ok(ShowState {
        preferred: profile.minimum(ctx.settings.min_resolution),
        profile,
        quality_upgrades: crate::context::get_state(ctx.conn, "quality_upgrades", "0")? == "1",
        index,
        current,
        failed,
        target_count,
        newest_aired: latest_aired(facts, horizon),
        horizon,
        first_air: air_times.iter().map(|(_, air_at)| *air_at).min(),
        air_times,
        episodes,
    })
}

fn offset_of(ctx: &Context<'_>, show: &Show, feed: &Feed) -> Result<Option<EpisodeOffset>> {
    Ok(EpisodeOffset::find(
        ctx.conn,
        "WHERE show_id = ? AND feed_id = ?",
        (show.id, feed.id),
    )?)
}

/// How to tell the show's releases from other titles, on any feed it is not locked to.
pub fn show_matcher(ctx: &Context<'_>, show: &Show) -> Matcher {
    ingest::cached_matcher(ctx, show).unwrap_or_else(|| {
        build_matcher(
            &show.effective_aliases(),
            show.learned_name.as_deref(),
            profiles::minimum(ctx, show.id).unwrap_or(ctx.settings.min_resolution),
        )
    })
}

/// How to tell the show's releases from other titles on this feed.
pub fn matcher_for(ctx: &Context<'_>, show: &Show, state: &ShowState, feed: &Feed) -> Matcher {
    narrowed_for(show_matcher(ctx, show), show, state, feed)
}

/// `base`, the show's matcher, narrowed to the feed when the show is locked to it.
fn narrowed_for(base: Matcher, show: &Show, state: &ShowState, feed: &Feed) -> Matcher {
    if show.feed_state != FeedState::Locked || show.feed_id != feed.id {
        return base;
    }
    let held: Vec<Option<i64>> = state
        .episodes
        .iter()
        .filter(|episode| RELEASE_HOLDING.contains(&episode.status))
        .filter_map(|episode| state.current_of(episode))
        // A batch names its season its own way ("S01"), which says nothing of how the feed names
        // single episodes. Same rule as `downloads::is_batch_download`, on the season's own parse.
        .filter(|cur| !cur.batch && cur.feed_id.is_none_or(|from| Some(from) == feed.id))
        .map(|cur| parse_release_title(&cur.title))
        .filter(|release| !release.batch && release.pair.is_none())
        .map(|release| release.named_season)
        .collect();
    narrow_to_feed(base, show.learned_name.as_deref(), &held)
}

/// The season a release must name to be grabbed from the show's locked feed, or `None` when no
/// season is required.
pub fn enforced_season(ctx: &Context<'_>, show: &Show, facts: &ShowFacts) -> Result<Option<i64>> {
    if show.feed_state != FeedState::Locked {
        return Ok(None);
    }
    let Some(feed) = feeds::feed_by_id(ctx, show.feed_id)? else {
        return Ok(None);
    };
    let state = show_state(ctx, show, facts)?;
    let matcher = matcher_for(ctx, show, &state, &feed);
    Ok(matcher.season.filter(|_| matcher.season_known))
}

/// The feed's stored items of the show, newest first.
fn items_of(ctx: &Context<'_>, show: &Show, feed: &Feed) -> Result<Vec<FeedItem>> {
    Ok(FeedItem::select(
        ctx.conn,
        "JOIN feed_item_matches ON feed_item_matches.item_id = feed_items.id \
         WHERE feed_item_matches.show_id = ? AND feed_items.feed_id = ? \
         ORDER BY feed_items.published_at DESC, feed_items.id DESC",
        (show.id, feed.id),
    )?)
}

/// What `resolve` is asked for beyond the items.
#[derive(Debug, Default)]
pub struct ResolveOptions<'a> {
    /// Learn the feed's numbering from items its air dates number: this renumbers stored
    /// releases.
    pub learn: bool,
    /// Collects the items turned down, each with why.
    pub rejected: Option<&'a mut Vec<(FeedItem, String)>>,
    /// Collects the items numbered by their air date alone, the only ones a feed's numbering is
    /// learned from.
    pub dated: Option<&'a mut Vec<FeedItem>>,
    /// The show's matcher (`show_matcher`), when the caller reads several feeds with it.
    pub matcher: Option<&'a Matcher>,
}

/// Which episode each stored item of a feed is for, and the newest usable version of each.
///
/// The one place that decides whether an item is this show's release of one of its episodes:
/// the grab acts on the result and the missed rule asks the same question without `learn`.
pub fn resolve(
    ctx: &mut Context<'_>,
    show: &Show,
    state: &mut ShowState,
    feed: &Feed,
    mut options: ResolveOptions<'_>,
) -> Result<(Vec<Resolved>, BTreeMap<i64, i64>)> {
    let base = match options.matcher {
        Some(matcher) => matcher.clone(),
        None => show_matcher(ctx, show),
    };
    let matcher = narrowed_for(base, show, state, feed);
    let mut turn_down = |item: FeedItem, reason: &dyn Fn(&FeedItem) -> String| {
        if let Some(rejected) = options.rejected.as_deref_mut() {
            let reason = reason(&item);
            rejected.push((item, reason));
        }
    };
    let lock = feeds::locked_rule(ctx, show, feed)?;
    let global = ctx.settings.min_resolution;
    let mut items = Vec::new();
    for item in items_of(ctx, show, feed)? {
        // Parsed once at most. The stored release group can be out of date, so it is not used.
        let parsed = OnceCell::new();
        let parse = |item: &FeedItem| parse_release_title(&item.title);
        let group = |item: &FeedItem| {
            let parsed = parsed.get_or_init(|| parse(item));
            parsed.release_group.as_deref()
        };
        let listing = (&item).into();
        match state
            .profile
            .rank_by(listing, || group(&item), global, lock)
        {
            Some(rule) => {
                let parsed = parsed.into_inner().unwrap_or_else(|| parse(&item));
                items.push((item, rule, parsed));
            }
            None => turn_down(item, &|item| {
                let listing = item.into();
                state
                    .profile
                    .why_not_by(listing, || group(item), global, lock)
            }),
        }
    }
    let tolerance = ctx.tolerance_hours();
    let mut names = show.effective_aliases();
    names.extend(show.learned_name.clone());
    let stored = offset_of(ctx, show, feed)?;
    let offset = stored.as_ref().map(|row| row.offset);
    // A feed can mix unmarked absolute numbers with season-local releases.
    // An offset learned from the former must not shift the latter on a later pass.
    let absolute_unmarked = stored.as_ref().is_some_and(|row| {
        row.source != OffsetSource::Manual
            && row.offset > 0
            && state.episodes.iter().any(|ep| {
                state.current_of(ep).is_some_and(|dl| {
                    dl.feed_id == feed.id
                        && dl
                            .source_episode
                            .is_some_and(|n| n - ep.number == row.offset)
                        && release_season(&dl.title).is_none()
                })
            })
    });
    // With no air dates, a finished base series cannot anchor an absolute
    // number to its finale. It may be the sequel continuing the count.
    let unanchored = offset.is_none()
        && state.air_times.is_empty()
        && show.anilist_status.as_deref() == Some("FINISHED")
        && !names.iter().any(|name| release_season(name).is_some());
    let mut newest_raw = None;
    let mut releases = Vec::new();
    let matches: Vec<_> = items
        .iter()
        .map(|(item, _, parsed)| {
            let matched = decide_dated(&matcher, parsed, |_| {
                item.published_at.is_some_and(|published| {
                    date_mapped_episode(&state.air_times, published, state.target_count, tolerance)
                        .is_some()
                })
            });
            // A movie, special, side story or another show can still match the show's name.
            let other_title =
                matched != DatedMatch::Rejected && names_something_else(parsed, &names);
            // Absolute numbering requires a title match that belongs to this show.
            if matched == DatedMatch::Title && !other_title && !parsed.raw_title.is_empty() {
                newest_raw = newest_raw.max(parsed.episode.filter(|&raw| raw > 0));
            }
            if matched != DatedMatch::Rejected && !other_title {
                let second = parsed.pair.map(|(_, second)| second);
                releases.extend(
                    parsed
                        .episode
                        .into_iter()
                        .chain(second)
                        .map(|raw| (raw, item.published_at)),
                );
            }
            (matched, other_title)
        })
        .collect();
    let mut resolved = Vec::new();
    for ((item, rule, parsed), (matched, other_title)) in items.into_iter().zip(matches) {
        if matched == DatedMatch::Rejected {
            turn_down(item, &|item| why_not_matched(&matcher, &item.title));
            continue;
        }
        if other_title {
            turn_down(item, &|_| {
                "A movie, special, side story or another show whose name holds this one's, not one of the episodes. \
                 If it is this show, add its full name as a custom alias."
                    .to_owned()
            });
            continue;
        }
        let raw = parsed
            .episode
            .or_else(|| (state.target_count == 1).then_some(1));
        let Some(raw) = raw.filter(|raw| *raw > 0) else {
            turn_down(item, &|_| {
                "Its name has no episode number (a recap like \"12.5\", or a special).".to_owned()
            });
            continue;
        };
        if unanchored && raw > state.target_count {
            turn_down(item, &|_| {
                "No schedule or offset ties this absolute number to the finished series.".to_owned()
            });
            continue;
        }
        let local_number =
            absolute_unmarked && raw <= state.target_count && parsed.named_season.is_some();
        let mapped = SeasonFacts {
            offset: if local_number { None } else { offset },
            latest_aired: state.newest_aired,
            target_count: state.target_count,
            air_times: &state.air_times,
            releases: &releases,
            tolerance_hours: tolerance,
            now: ctx.now,
        }
        .map_episode(raw, item.published_at, newest_raw);
        let Some(number) = mapped.local else {
            turn_down(item, &|_| {
                format!("Its episode {raw} does not fit this season's aired episodes (yet).")
            });
            continue;
        };
        if mapped.by_date {
            if let Some(dated) = options.dated.as_deref_mut() {
                dated.push(item.clone());
            }
            if options.learn {
                learn_offset(ctx, show, state, feed, raw, number)?;
            }
        }
        let Some(episode) = state.episode(number) else {
            turn_down(item, &|_| format!("This season has no episode {number}."));
            continue;
        };
        if published_before_air(
            item.published_at,
            episode.air_at.or(state.first_air),
            tolerance,
        ) {
            turn_down(item, &|_| {
                "Published before this episode aired, so it is an earlier season's release."
                    .to_owned()
            });
            continue;
        }
        let version = parsed.version.max(1);
        let pair = parsed.pair;
        let second = pair
            .filter(|pair| pair.0 == raw)
            .and_then(|_| state.episode(number + 1))
            // The second half has not aired by AniList's times: only the first is taken from it.
            .filter(|second| {
                let unaired = state
                    .newest_aired
                    .is_some_and(|newest| second.number > newest)
                    || published_before_air(
                        item.published_at,
                        second.air_at.or(state.first_air),
                        tolerance,
                    );
                !unaired
            });
        let entry = Resolved {
            preferred: state.preferred,
            item,
            rule,
            raw,
            number,
            version,
            shared: pair.is_some(),
        };
        let second = second.map(|second| Resolved {
            raw: raw + 1,
            number: second.number,
            ..entry.clone()
        });
        resolved.push(entry);
        resolved.extend(second);
    }
    // Choose a single rule before comparing versions. A lower-priority group's
    // v2 must never displace another group's v1 or supply a second episode.
    let first = resolved
        .iter()
        .filter(|entry| state.lacks(entry) && !state.failed_for_good(entry))
        .map(|entry| entry.rule)
        .min();
    if let Some(first) = first {
        let (kept, mut later): (Vec<_>, Vec<_>) =
            resolved.into_iter().partition(|entry| entry.rule == first);
        resolved = kept;
        // A double episode is two entries of one item.
        later.dedup_by_key(|entry| entry.item.id);
        for entry in later {
            turn_down(entry.item, &|_| {
                format!(
                    "An earlier rule of this show's profile has a release: {}.",
                    state.profile.rule_name(first)
                )
            });
        }
    }
    let mut best: BTreeMap<i64, i64> = BTreeMap::new();
    for entry in &resolved {
        if !state.failed_for_good(entry) {
            let top = best.entry(entry.number).or_insert(0);
            *top = (*top).max(entry.version);
        }
    }
    Ok((resolved, best))
}

/// Why a release carrying the show's name is still not taken as one of its episodes.
fn why_not_matched(matcher: &Matcher, title: &str) -> String {
    if is_batch(title) {
        return "A batch (several episodes in one torrent). Download it by hand, or add the show again from Add show to take it.".to_owned();
    }
    let minimum = matcher.min_resolution;
    if let Some(resolution) = release_resolution(title).filter(|resolution| *resolution < minimum) {
        return format!(
            "{resolution}p is below the {minimum}p minimum, and lower ones are never taken."
        );
    }
    if season_conflict(title, &matcher.aliases) {
        return "It names another season.".to_owned();
    }
    if matcher.strict {
        return "Named differently from the releases this show is locked to.".to_owned();
    }
    "Its name does not match this show's names closely enough. A custom alias can fix that."
        .to_owned()
}

/// The feed's recent items that carry the show's name but were never matched to it: batches and
/// lower resolutions. `matcher` is the show's (`show_matcher`).
pub fn unmatched_releases(
    ctx: &Context<'_>,
    matcher: &Matcher,
    feed: &Feed,
    seen: &HashSet<i64>,
    limit: usize,
) -> Result<Vec<(FeedItem, String)>> {
    let relaxed = Matcher {
        min_resolution: 0,
        ..matcher.clone()
    };
    let shortlist = Shortlist::new(&relaxed);
    let mut titles = ctx.conn.prepare_cached(
        "SELECT id, title FROM feed_items WHERE feed_id = ? \
         ORDER BY published_at DESC, id DESC LIMIT ?",
    )?;
    let mut rows = titles.query((feed.id, i64::try_from(limit).unwrap_or(i64::MAX)))?;
    let mut found = Vec::new();
    while let Some(row) = rows.next()? {
        let id: i64 = row.get(0)?;
        if seen.contains(&id) {
            continue;
        }
        let title: String = row.get(1)?;
        // A batch is matched without its markers. Whether it is one takes a slow parse, so titles
        // that lack the show's name either way are left out first.
        if !shortlist.has(&title) && !shortlist.has(&strip_batch(&title)) {
            continue;
        }
        let mut release = parse_release_title(&title);
        if release.batch {
            release = parse_release_title(&strip_batch(&title));
        }
        if shortlist.has(&release.raw_title) && broad_match(&relaxed, &release) {
            let why = why_not_matched(matcher, &title);
            if let Some(item) = FeedItem::find(ctx.conn, "WHERE id = ?", [id])? {
                found.push((item, why));
            }
        }
    }
    Ok(found)
}

fn ledger(state: &ShowState, feed: &Feed) -> Vec<LedgerRow> {
    state
        .episodes
        .iter()
        .map(|episode| {
            let cur = state
                .current_of(episode)
                .filter(|_| RELEASE_HOLDING.contains(&episode.status));
            LedgerRow {
                number: episode.number,
                holds_release: cur.is_some(),
                source_episode: cur.and_then(|cur| cur.source_episode),
                from_this_feed: cur
                    .is_some_and(|cur| cur.feed_id.is_none_or(|from| Some(from) == feed.id)),
                has_torrent: cur.is_some_and(|cur| {
                    cur.info_hash
                        .as_deref()
                        .is_some_and(|hash| !hash.is_empty())
                }),
            }
        })
        .collect()
}

/// Learns a feed's numbering when a release's air date contradicts the stored releases, and
/// renumbers them.
fn learn_offset(
    ctx: &mut Context<'_>,
    show: &Show,
    state: &mut ShowState,
    feed: &Feed,
    raw: i64,
    local: i64,
) -> Result<()> {
    let rows = ledger(state, feed);
    let holder = rows.iter().find(|row| row.number == local);
    let held_sources: Vec<i64> = rows
        .iter()
        .filter(|row| row.holds_release)
        .filter_map(|row| row.source_episode)
        .collect();
    let Some(offset) = inferred_offset(raw, local, holder, &held_sources) else {
        return Ok(());
    };
    let Some(moves) = rebase_plan(&rows, offset, state.newest_aired, state.target_count)
        .filter(|moves| !moves.is_empty())
    else {
        return Ok(());
    };
    let touched: BTreeSet<i64> = moves.iter().flat_map(|(from, to)| [*from, *to]).collect();
    for number in &touched {
        let Some(episode) = state.episode(*number) else {
            continue;
        };
        if downloads::active_download(ctx, episode)?.is_some() {
            return Ok(());
        }
    }
    // What each moving episode holds, read before anything moves.
    let mut carried: HashMap<i64, (Option<i64>, Vec<Download>)> = HashMap::new();
    for (source, _) in &moves {
        let Some(episode) = state.episode(*source) else {
            continue;
        };
        let history = Download::select(ctx.conn, "WHERE episode_id = ? ORDER BY id", [episode.id])?;
        carried.insert(
            *source,
            (state.current_of(episode).and_then(|cur| cur.id), history),
        );
    }
    for number in &touched {
        if let Some(episode) = state.episode_mut(*number) {
            episode.current_download_id = None;
        }
    }
    for (source, target) in &moves {
        let Some((current, history)) = carried.remove(source) else {
            continue;
        };
        let Some(target_id) = state.episode(*target).and_then(|episode| episode.id) else {
            continue;
        };
        for mut dl in history {
            dl.episode_id = target_id;
            dl.update(ctx.conn)?;
        }
        if let Some(episode) = state.episode_mut(*target) {
            episode.current_download_id = current;
        }
    }
    for number in &touched {
        let Some(at) = state.index.get(number).copied() else {
            continue;
        };
        let mut episode = state.episodes[at].clone();
        episode.update(ctx.conn)?;
        downloads::recompute_episode(ctx, &mut episode)?;
        let held = downloads::current(ctx, &episode)?;
        state.current.insert(episode.id.unwrap_or_default(), held);
        state.episodes[at] = episode;
    }
    // An episode whose release moved away is wanted again, unless it was watched.
    let mut moved: Vec<Episode> = touched
        .iter()
        .filter_map(|number| state.episode(*number).cloned())
        .collect();
    watched::skip_among(ctx, show, 0, moved.iter_mut())?;
    for episode in moved {
        if let Some(at) = state.index.get(&episode.number).copied() {
            state.episodes[at] = episode;
        }
    }
    events::record(
        ctx,
        EventKind::Info,
        &format!(
            "'{}' numbers episodes {offset} higher than AniList; renumbered the stored releases.",
            feed.name
        ),
        Subject {
            show_id: show.id,
            feed_id: feed.id,
            ..Subject::default()
        },
    )?;
    Ok(())
}

/// Keeps or confirms a feed's numbering offset once a release was actually accepted.
pub fn record_evidence(
    ctx: &Context<'_>,
    show: &Show,
    state: &ShowState,
    feed: &Feed,
    raw: i64,
    local: i64,
) -> Result<()> {
    let Some(mut row) = offset_of(ctx, show, feed)? else {
        EpisodeOffset {
            id: None,
            show_id: show.id.unwrap_or_default(),
            feed_id: feed.id.unwrap_or_default(),
            offset: raw - local,
            source: OffsetSource::Inferred,
            evidence_count: 1,
            first_evidence_at: Some(ctx.now),
            last_evidence_at: Some(ctx.now),
        }
        .insert(ctx.conn)?;
        return Ok(());
    };
    if row.source != OffsetSource::Inferred {
        return Ok(());
    }
    let consistent = state
        .episodes
        .iter()
        .filter(|episode| RELEASE_HOLDING.contains(&episode.status))
        .filter_map(|episode| Some((episode, state.current_of(episode)?)))
        .filter(|(episode, cur)| {
            cur.feed_id == feed.id
                && cur
                    .source_episode
                    .is_some_and(|source| source - episode.number == row.offset)
        })
        .count();
    row.evidence_count = row.evidence_count.max(
        i64::try_from(consistent)
            .unwrap_or(i64::MAX)
            .saturating_add(1),
    );
    row.last_evidence_at = Some(ctx.now);
    if consistent > 0 {
        row.source = OffsetSource::Confirmed;
    }
    row.update(ctx.conn)?;
    Ok(())
}

/// The feeds a show may read.
pub fn candidate_feeds(show: &Show, all_feeds: &[Feed]) -> Vec<Feed> {
    if show.feed_is_fixed() {
        // A show with a proven or chosen feed reads that one or none; fanning out is what the
        // lock prevents.
        return all_feeds
            .iter()
            .filter(|feed| feed.id == show.feed_id)
            .cloned()
            .collect();
    }
    all_feeds.to_vec()
}

fn wants(episode: &Episode) -> bool {
    matches!(
        episode.status,
        EpisodeStatus::Wanted | EpisodeStatus::Missed
    )
}

/// Starts downloads for the stored feed items that are some followed show's next episodes.
///
/// `held` are shows waiting for their saved files to be matched to a feed; they are not grabbed
/// for until released. `None` asks what is held now.
pub fn grab_pass(
    ctx: &mut Context<'_>,
    only: Option<&HashSet<i64>>,
    held: Option<&HashSet<i64>>,
) -> Result<GrabResult> {
    let mut result = GrabResult::default();
    ingest::ensure_matches_current(ctx)?;
    feeds::unwind_unreleased(ctx)?;
    let all_feeds = feeds::ranked(ctx)?;
    if all_feeds.is_empty() {
        return Ok(result);
    }
    // Pause All leaves completed shows as they are, but their corrected releases wait too.
    let all_paused = shows::all_paused(ctx)?;
    let shows: Vec<Show> = followed_shows(ctx)?
        .into_iter()
        .filter(|show| {
            !(show.paused || show.completed && all_paused)
                && only.is_none_or(|only| show.id.is_some_and(|id| only.contains(&id)))
        })
        .collect();
    if shows.is_empty() {
        return Ok(result);
    }
    let held = match held {
        Some(held) => held.clone(),
        None => library::held_ids(ctx),
    };
    let facts = facts_for(ctx, &shows)?;
    // Every torrent the pass adds is looked for with one qBittorrent sync at the end, not one
    // sync per add.
    downloads::batched_adds(ctx, |ctx| {
        for (mut show, facts) in shows.into_iter().zip(&facts) {
            let held_back = show.id.is_some_and(|id| held.contains(&id));
            if show.feed_state != FeedState::Locked && held_back {
                continue;
            }
            let name = show.title(&ctx.settings.title_language);
            match grab_show(ctx, &mut show, facts, &all_feeds, &mut result) {
                Ok(()) => ctx.checkpoint()?,
                Err(Error::Qbit(error)) => {
                    result.errors.push(format!("{name}: {error}"));
                    break;
                }
                Err(error) => {
                    // One show's bad data must not stop every other show from being grabbed for.
                    ctx.rollback_to_checkpoint()?;
                    warn!("Grabbing for '{name}' failed: {error}");
                    result.failed.push(format!("{name}: {error}"));
                }
            }
        }
        Ok(())
    })?;
    let mut carried = ctx.caches.carried.clone();
    carried.extend(result.carried.iter().map(|(show, found)| (*show, *found)));
    if carried != ctx.caches.carried {
        // Whether a feed carries a show tells a show the user watched to the end apart from one
        // no feed has.
        ctx.caches.carried = carried;
        ctx.emit(&["shows"]);
    }
    if result.started > 0 || result.missed > 0 {
        ctx.emit(&["episodes", "history"]);
    }
    Ok(result)
}

/// What reading one feed for a show found.
struct FeedRead {
    rejected: Vec<(FeedItem, String)>,
    resolved: Vec<Resolved>,
    best: BTreeMap<i64, i64>,
    /// The items numbered by their air date alone.
    dated: Vec<FeedItem>,
}

/// Expected of most of what a feed lists, so it is not logged.
const ALREADY_HAVE: &str = "You already have this episode";

/// Prefix of the state entries that keep each show's logged decisions, so a restart does not log
/// them again.
const DECISIONS_KEY: &str = "decisions:";

/// The decisions already logged for a show.
fn logged_decisions(ctx: &mut Context<'_>, show_id: i64) -> Result<HashSet<(i64, i64, String)>> {
    if let Some(known) = ctx.caches.release_decisions.remove(&show_id) {
        return Ok(known);
    }
    let stored = get_state(ctx.conn, &format!("{DECISIONS_KEY}{show_id}"), "[]")?;
    Ok(serde_json::from_str(&stored).unwrap_or_default())
}

/// Clears the logged decisions of one show, or of every show.
pub fn forget_decisions(ctx: &mut Context<'_>, show_id: Option<i64>) -> Result<()> {
    if let Some(id) = show_id {
        ctx.caches.release_decisions.remove(&id);
        ctx.conn.execute(
            "DELETE FROM app_state WHERE key = ?",
            [format!("{DECISIONS_KEY}{id}")],
        )?;
    } else {
        ctx.caches.release_decisions.clear();
        ctx.conn.execute(
            "DELETE FROM app_state WHERE key GLOB ?",
            [format!("{DECISIONS_KEY}*")],
        )?;
    }
    Ok(())
}

/// Releases a pass left alone, one log line per feed and reason.
#[derive(Default)]
struct Skips(Vec<Skip>);

struct Skip {
    feed: String,
    reason: String,
    /// The first one reported, which is the newest.
    title: String,
    items: HashSet<Option<i64>>,
    episodes: BTreeSet<i64>,
}

impl Skips {
    fn add(&mut self, feed: &Feed, item: &FeedItem, number: i64, reason: &str) {
        let at = self
            .0
            .iter()
            .position(|skip| skip.feed == feed.name && skip.reason == reason)
            .unwrap_or_else(|| {
                self.0.push(Skip {
                    feed: feed.name.clone(),
                    reason: reason.to_owned(),
                    title: item.title.clone(),
                    items: HashSet::new(),
                    episodes: BTreeSet::new(),
                });
                self.0.len() - 1
            });
        let skip = &mut self.0[at];
        skip.items.insert(item.id);
        // A release turned down before it was numbered still names its episode.
        skip.episodes.extend(if number > 0 {
            Some(number)
        } else {
            parse_release_title(&item.title).episode
        });
    }

    fn log(&self, show: &str) {
        for skip in &self.0 {
            tracing::info!("{}", skip.line(show));
        }
    }
}

impl Skip {
    fn line(&self, show: &str) -> String {
        let reason = self.reason.trim_end_matches('.');
        let episodes = match self.episodes.len() {
            0 => String::new(),
            1 => format!(" ep {}", ranges(&self.episodes)),
            _ => format!(" eps {}", ranges(&self.episodes)),
        };
        if self.items.len() == 1 {
            return format!(
                "{show}{episodes}: skipped {} from {}. {reason}.",
                self.title, self.feed
            );
        }
        format!(
            "{show}{episodes}: skipped {} releases from {}. {reason}. Newest: {}",
            self.items.len(),
            self.feed,
            self.title
        )
    }
}

/// Numbers as "1-4, 6".
fn ranges(numbers: &BTreeSet<i64>) -> String {
    let mut runs: Vec<(i64, i64)> = Vec::new();
    for &n in numbers {
        match runs.last_mut() {
            Some((_, end)) if *end + 1 == n => *end = n,
            _ => runs.push((n, n)),
        }
    }
    runs.iter()
        .map(|(start, end)| {
            if start == end {
                start.to_string()
            } else {
                format!("{start}-{end}")
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn grab_show(
    ctx: &mut Context<'_>,
    show: &mut Show,
    facts: &ShowFacts,
    all_feeds: &[Feed],
    result: &mut GrabResult,
) -> Result<()> {
    let mut state = show_state(ctx, show, facts)?;
    let airs_later = show.next_airing_episode == Some(1)
        && show.next_airing_at.is_some_and(|at| at > state.horizon);
    if premiere_out_of_reach(facts, ctx.now) || airs_later {
        return Ok(());
    }
    let candidates = candidate_feeds(show, all_feeds);
    // Choosing a feed reads every candidate without learning from it; only the feed taken is
    // read again with learning, and only when it has something to learn from.
    let mut resolved_by_feed: Vec<FeedRead> = Vec::new();
    let matcher = show_matcher(ctx, show);
    for feed in &candidates {
        let mut dated = Vec::new();
        let mut rejected = Vec::new();
        let (resolved, best) = resolve(
            ctx,
            show,
            &mut state,
            feed,
            ResolveOptions {
                dated: Some(&mut dated),
                rejected: Some(&mut rejected),
                matcher: Some(&matcher),
                ..ResolveOptions::default()
            },
        )?;
        resolved_by_feed.push(FeedRead {
            rejected,
            resolved,
            best,
            dated,
        });
    }
    result.carried.insert(
        show.id.unwrap_or_default(),
        resolved_by_feed
            .iter()
            .any(|read| !read.resolved.is_empty()),
    );
    let chosen = choose_feed(ctx, show, &state, &candidates, &resolved_by_feed)?;
    let mut grabbed = false;
    let mut decisions = HashSet::new();
    let show_id = show.id.unwrap_or_default();
    let previous = logged_decisions(ctx, show_id)?;
    let name = show.title(&ctx.settings.title_language);
    let mut skips = Skips::default();
    let mut skip = |feed: &Feed, item: &FeedItem, number: i64, reason: &str| {
        let key = (item.id.unwrap_or_default(), number, reason.to_owned());
        if !previous.contains(&key) {
            skips.add(feed, item, number, reason);
        }
        decisions.insert(key);
    };
    if let Some(chosen) = &chosen {
        let at = candidates.iter().position(|feed| feed.id == chosen.id);
        if let Some(at) = at {
            if !resolved_by_feed[at].dated.is_empty() {
                resolved_by_feed[at].rejected.clear();
                let (resolved, best) = resolve(
                    ctx,
                    show,
                    &mut state,
                    chosen,
                    ResolveOptions {
                        learn: true,
                        rejected: Some(&mut resolved_by_feed[at].rejected),
                        ..ResolveOptions::default()
                    },
                )?;
                resolved_by_feed[at].resolved = resolved;
                resolved_by_feed[at].best = best;
            }
            let FeedRead { resolved, best, .. } = &resolved_by_feed[at];
            let mut ordered: Vec<&Resolved> = resolved.iter().collect();
            ordered.sort_by_key(|entry| resolution_rank(&entry.item.title, entry.preferred));
            // The torrents this pass added that hold a second episode, by item: that episode
            // follows the same torrent.
            let mut added: HashMap<i64, String> = HashMap::new();
            for entry in ordered {
                if let Some(reason) = take(ctx, show, &mut state, chosen, entry, best, &mut added)?
                {
                    // The current download is not a competing release on the next poll.
                    let current = state
                        .episode(entry.number)
                        .and_then(|ep| state.current_of(ep));
                    if reason != ALREADY_HAVE
                        && !current.is_some_and(|dl| {
                            dl.feed_id == chosen.id
                                && dl.feed_item_guid.as_ref() == Some(&entry.item.guid)
                        })
                    {
                        skip(chosen, &entry.item, entry.number, reason);
                    }
                } else {
                    tracing::info!(
                        "{name} ep {}: selected {} from {}",
                        entry.number,
                        entry.item.title,
                        chosen.name
                    );
                    grabbed = true;
                    result.started += 1;
                }
            }
        }
    }
    for (feed, read) in candidates.iter().zip(&resolved_by_feed) {
        for (item, reason) in &read.rejected {
            skip(feed, item, 0, reason);
        }
        if chosen
            .as_ref()
            .is_some_and(|selected| selected.id == feed.id)
        {
            continue;
        }
        for entry in &read.resolved {
            let reason = match &chosen {
                Some(selected) => format!("This show uses {} instead", selected.name),
                None if show.candidate_since.is_some() && state.lacks(entry) => {
                    "Waiting for a higher-priority profile rule".to_owned()
                }
                None => continue,
            };
            skip(feed, &entry.item, entry.number, &reason);
        }
    }
    skips.log(&name);
    if decisions != previous {
        let key = format!("{DECISIONS_KEY}{show_id}");
        set_state(ctx.conn, &key, &serde_json::json!(decisions).to_string())?;
    }
    ctx.caches.release_decisions.insert(show_id, decisions);
    let read_ok = candidates
        .iter()
        .any(|feed| feed.last_ok_at.is_some() && feed.failing_since.is_none());
    if read_ok {
        let covered: BTreeSet<i64> = resolved_by_feed
            .iter()
            .flat_map(|read| read.best.keys().copied())
            .collect();
        result.missed += mark_missed(ctx, show, &state, &covered)?;
    }
    if let Some(chosen) = chosen.filter(|_| grabbed)
        && matches!(show.feed_state, FeedState::None | FeedState::Candidate)
    {
        feeds::set_assigned(ctx, show, &chosen)?;
    }
    Ok(())
}

/// The feed to grab from now, or `None` while the show has none or waits for an earlier rule of
/// its profile.
fn choose_feed(
    ctx: &mut Context<'_>,
    show: &mut Show,
    state: &ShowState,
    candidates: &[Feed],
    resolved_by_feed: &[FeedRead],
) -> Result<Option<Feed>> {
    let own = candidates
        .iter()
        .find(|feed| feed.id == show.feed_id)
        .filter(|_| show.feed_is_fixed() || show.feed_state == FeedState::Assigned);
    if let Some(own) = own
        && feeds::locked_rule(ctx, show, own)?.is_some()
    {
        return Ok(Some(own.clone()));
    }
    // The best rule, then the release published first, then the feed's id.
    let best = candidates
        .iter()
        .zip(resolved_by_feed)
        .filter_map(|(feed, read)| {
            let carried: Vec<&Resolved> = read
                .resolved
                .iter()
                .filter(|entry| {
                    let newest = read.best.get(&entry.number).copied();
                    state.lacks(entry) && entry.version >= newest.unwrap_or(entry.version)
                })
                .collect();
            let rule = carried.iter().map(|entry| entry.rule).min()?;
            let published_at = carried
                .iter()
                .filter_map(|entry| entry.item.published_at)
                .filter(|at| is_dated(Some(*at)))
                .min();
            let carrier = Carrier {
                feed: feed.clone(),
                published_at,
            };
            Some((rule, carrier))
        })
        .min_by_key(|(rule, carrier)| {
            let at = carrier.published_at;
            (*rule, at.is_none(), at, carrier.feed.id)
        });
    let Some((rule, best)) = best else {
        // A profile edit or a trust revocation can take away the release it waited with.
        feeds::stop_waiting(ctx, show)?;
        // Its own feed is still read: it may teach its numbering or correct a release even when
        // nothing there is wanted.
        return Ok(own.cloned());
    };
    let first = if show.feed_is_fixed() {
        state.profile.first_rule_for(feeds::feed_id(&best.feed))
    } else {
        Some(0)
    };
    let free = feeds::choose(ctx, show, &best, first == Some(rule), state.profile.wait())?;
    Ok(free.then_some(best.feed))
}

/// Starts the download of one resolved item when the episode may take it; returns the reason if skipped.
fn take(
    ctx: &mut Context<'_>,
    show: &mut Show,
    state: &mut ShowState,
    feed: &Feed,
    entry: &Resolved,
    best: &BTreeMap<i64, i64>,
    added: &mut HashMap<i64, String>,
) -> Result<Option<&'static str>> {
    let Some(episode) = state.episode(entry.number).cloned() else {
        return Ok(Some("This season has no such episode"));
    };
    let (version, item) = (entry.version, &entry.item);
    // The user chose to go without this one: only taking that back, or grabbing it by hand, gets it.
    if episode.status == EpisodeStatus::Skipped {
        return Ok(Some("You skipped this episode"));
    }
    if version < best.get(&entry.number).copied().unwrap_or(version) {
        let have =
            RELEASE_HOLDING.contains(&episode.status) && state.held_version(&episode) > version;
        return Ok(Some(if have {
            "You already have a corrected version (v2 or REPACK)"
        } else {
            "The feed has a corrected version (v2 or REPACK)"
        }));
    }
    let held = state.held_version(&episode);
    if show.completed {
        // It is only followed for corrected releases of what it has, and for an episode it missed
        // that turns up late.
        let missed = episode.status == EpisodeStatus::Missed;
        if !missed && episode.status != EpisodeStatus::Completed {
            return Ok(Some("The show is complete"));
        }
        if !missed && version <= held {
            return Ok(Some(ALREADY_HAVE));
        }
        // The next season may be on the same feed, named and numbered much like this one.
        let recent = episode
            .air_at
            .is_some_and(|air_at| ctx.now.duration_since(air_at) <= ingest::CORRECTED_FOR);
        let title = parse_release_title(&item.title).title;
        let same = missed
            || state
                .current_of(&episode)
                .is_some_and(|old| parse_release_title(&old.title).title == title);
        if !recent || !same {
            return Ok(Some("The show is complete"));
        }
    }
    let cur = state.current_of(&episode);
    let preferred = entry.preferred;
    let quality_upgrade = state.quality_upgrades
        && version == held
        && !entry.shared
        && show.watched.is_none_or(|n| episode.number > n)
        && cur.is_some_and(|old| {
            old.state == kisetsu_db::schema::DownloadState::Done
                && old.end_reason.is_none()
                && !old.adopted
                && !downloads::is_batch_download(old)
                && old.feed_id == feed.id
                && old.feed_item_guid.as_ref() != Some(&item.guid)
                && (item.info_hash.is_none() || item.info_hash != old.info_hash)
                && old.torrent_url != item.torrent_url
                && release_resolution(&item.title).is_some_and(|new| {
                    new >= preferred
                        && release_resolution(&old.title).is_some_and(|old| old < preferred)
                })
        })
        && downloads::replaceable(ctx, &episode)?.is_some();
    if quality_upgrade {
        let torrents = ctx.qbit()?.torrents();
        let owned = cur
            .and_then(|dl| dl.info_hash.as_ref())
            .and_then(|hash| torrents.get(hash))
            .is_some_and(|t| {
                t.tags.contains(downloads::MANAGED_TAG)
                    && t.finished()
                    && !t.checking()
                    && !t.errored()
            });
        if !owned
            || item
                .info_hash
                .as_ref()
                .is_some_and(|hash| torrents.contains_key(hash))
        {
            return Ok(Some(
                "The current torrent cannot be replaced: it is unfinished, not managed by Kisetsu, or the new one is already in qBittorrent",
            ));
        }
    }
    // A corrected version only corrects its own group's release.
    let same_group = cur.is_none_or(|old| match (&old.release_group, &item.release_group) {
        (Some(old), Some(new)) => old.eq_ignore_ascii_case(new),
        _ => true,
    });
    let corrected = version > held && (same_group || !RELEASE_HOLDING.contains(&episode.status));
    let upgrade = corrected || quality_upgrade;
    if upgrade
        && cur.is_some_and(downloads::is_batch_download)
        && RELEASE_HOLDING.contains(&episode.status)
    {
        // An episode that came in a batch keeps it: replacing it would delete the whole batch with its files.
        return Ok(Some("The episode came in a batch, which is kept whole"));
    }
    if cur.is_some_and(|cur| cur.end_reason == Some(kisetsu_db::schema::EndReason::Watched)) {
        // Watched, and deleted or about to be: a newer version is not wanted either.
        return Ok(Some("You already watched it"));
    }
    // An episode with no air time is taken like any other (the whole season is eligible);
    // the mapping already refuses numbers past the newest aired one.
    if !upgrade
        && !is_dated(item.published_at)
        && episode
            .air_at
            .is_some_and(|air_at| ctx.now.duration_since(air_at) > HUNTING_RECENT)
    {
        return Ok(Some(
            "The feed gives no date for it and the episode aired a while ago",
        ));
    }
    if episode.retry_after.is_some_and(|after| after > ctx.now) {
        return Ok(Some("Waiting before the next try"));
    }
    if state
        .failed_versions(&episode)
        .is_some_and(|versions| versions.contains(&version))
    {
        return Ok(Some("This version already failed to download"));
    }
    if episode.status == EpisodeStatus::Failed && version <= held {
        return Ok(Some("The episode failed and this is not a newer version"));
    }
    if RELEASE_HOLDING.contains(&episode.status) && !upgrade {
        return Ok(Some(ALREADY_HAVE));
    }
    if downloads::active_download(ctx, &episode)?.is_some() {
        return Ok(Some("Already downloading"));
    }
    // The first release this pass took locked the show to its rule.
    if feeds::locked_rule(ctx, show, feed)?.is_some_and(|rule| rule != entry.rule) {
        return Ok(Some(
            "This show just took a release of another profile rule",
        ));
    }
    if show.completed && episode.status == EpisodeStatus::Missed {
        // It has something to download again.
        shows::reopen(ctx, show)?;
        show.update(ctx.conn)?;
    }
    record_evidence(ctx, show, state, feed, entry.raw, entry.number)?;
    let item_id = item.id.unwrap_or_default();
    let Some(at) = state.index.get(&entry.number).copied() else {
        return Ok(Some("Kisetsu no longer tracks this episode"));
    };
    let mut episode = state.episodes[at].clone();
    let dl = match added.get(&item_id) {
        Some(hash) => Some(downloads::follow_download(
            ctx,
            show,
            feed,
            &mut episode,
            item,
            downloads::Follow {
                info_hash: hash,
                source_episode: Some(entry.raw),
                supersedes: None,
            },
        )?),
        None => {
            let started = downloads::start_download(
                ctx,
                show,
                feed,
                &mut episode,
                item,
                StartOptions {
                    switch_source: quality_upgrade,
                    source_episode: Some(entry.raw),
                    ..StartOptions::default()
                },
            )?;
            if let Some(hash) = started
                .as_ref()
                .filter(|_| entry.shared)
                .and_then(|dl| dl.info_hash.clone())
            {
                added.insert(item_id, hash);
            }
            started
        }
    };
    let Some(dl) = dl else {
        // Nothing changed, but start_download may have refreshed the episode's copy.
        state.episodes[at] = episode;
        return Ok(Some("The download did not start"));
    };
    if episode.current_download_id == dl.id {
        state
            .current
            .insert(episode.id.unwrap_or_default(), Some(dl));
    }
    state.episodes[at] = episode;
    Ok(None)
}

fn mark_missed(
    ctx: &mut Context<'_>,
    show: &Show,
    state: &ShowState,
    covered: &BTreeSet<i64>,
) -> Result<usize> {
    let facts = facts_for(ctx, std::slice::from_ref(show))?;
    let Some(refreshed) = facts.first() else {
        return Ok(0);
    };
    if !refreshed
        .episodes
        .iter()
        .any(|episode| episode.status == EpisodeStatus::Wanted)
    {
        return Ok(0);
    }
    let covered: Vec<i64> = covered.iter().copied().collect();
    let numbers: Vec<i64> = missed_numbers(
        &refreshed.episodes,
        ctx.now,
        state.horizon,
        state.newest_aired,
        &covered,
    )
    .into_iter()
    .filter(|number| {
        state
            .episode(*number)
            .is_some_and(|episode| episode.status == EpisodeStatus::Wanted)
    })
    .collect();
    // Not missed while the search of the feeds' sites for it is still to run: it may well find it.
    if numbers.is_empty() || backfill::search_pending(ctx, show.id.unwrap_or_default(), &numbers)? {
        return Ok(0);
    }
    let mut missed = Vec::new();
    for number in &numbers {
        let Some(mut episode) = Episode::find(
            ctx.conn,
            "WHERE show_id = ? AND number = ?",
            (show.id, number),
        )?
        else {
            continue;
        };
        episode.status = EpisodeStatus::Missed;
        episode.update(ctx.conn)?;
        events::record(
            ctx,
            EventKind::Missed,
            "Not in the feed",
            Subject {
                show_id: show.id,
                episode: Some(*number),
                ..Subject::default()
            },
        )?;
        missed.push(episode);
    }
    notices::missed(ctx, show, &missed)?;
    ctx.emit(&[&format!("show:{}", show.id.unwrap_or_default())]);
    Ok(numbers.len())
}

/// The show's episodes that the stored feed items can already supply; read only.
pub fn covered_numbers(ctx: &mut Context<'_>, show: &Show) -> Result<BTreeSet<i64>> {
    let facts = facts_for(ctx, std::slice::from_ref(show))?;
    let Some(facts) = facts.first() else {
        return Ok(BTreeSet::new());
    };
    let mut state = show_state(ctx, show, facts)?;
    let mut covered = BTreeSet::new();
    for feed in candidate_feeds(show, &feeds::ranked(ctx)?) {
        let (_, best) = resolve(ctx, show, &mut state, &feed, ResolveOptions::default())?;
        covered.extend(best.into_keys());
    }
    Ok(covered)
}

#[cfg(test)]
mod tests {
    use jiff::ToSpan;
    use kisetsu_db::schema::{DownloadState, FeedItemMatch, ScheduleState};
    use kisetsu_db::store;

    use super::*;
    use crate::context::Caches;
    use crate::fakes::{CountedTags, FakeClock, FakeQbit, START, article};

    fn show() -> Show {
        Show {
            id: None,
            anilist_id: 1,
            title_romaji: None,
            title_english: Some("Sousou no Frieren".to_owned()),
            aliases_json: r#"["Sousou no Frieren"]"#.to_owned(),
            custom_aliases_json: "[]".to_owned(),
            cover_image: None,
            cover_color: None,
            banner_image: None,
            accent_hues: None,
            accent_src: None,
            cover_edge: None,
            cover_edge_src: None,
            season_name: None,
            season_year: None,
            total_episodes: Some(1),
            anilist_status: None,
            list_status: None,
            next_airing_episode: None,
            next_airing_at: None,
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
            paused: false,
            paused_by: None,
            completed: false,
            last_backfill_at: None,
            watched: None,
            watched_applied: None,
        }
    }

    fn numbering_fixture(
        ctx: &mut Context<'_>,
        title: &str,
        aliases_json: &str,
        first: Timestamp,
        items: &[(&str, Option<Timestamp>)],
    ) -> (Show, Feed, ShowState) {
        let feed = feeds::add_feed(ctx, "Fixture", "https://fixture.test/rss", None).unwrap();
        let mut show = show();
        show.total_episodes = Some(2);
        show.title_english = Some(title.to_owned());
        show.aliases_json = aliases_json.to_owned();
        show.id = Some(show.insert(ctx.conn).unwrap());
        let episodes = crate::shows::ensure_episodes(ctx, &show).unwrap();
        for (mut episode, air_at) in episodes.into_iter().zip([first, START]) {
            episode.air_at = Some(air_at);
            episode.schedule_state = ScheduleState::Aired;
            episode.update(ctx.conn).unwrap();
        }
        for &(title, published_at) in items {
            let item = ingest::new_item(
                &feed,
                &article(title, published_at, None, None, None),
                START,
            );
            FeedItemMatch {
                item_id: item.insert(ctx.conn).unwrap(),
                show_id: show.id.unwrap(),
            }
            .insert(ctx.conn)
            .unwrap();
        }
        let facts = facts_for(ctx, std::slice::from_ref(&show))
            .unwrap()
            .remove(0);
        let state = show_state(ctx, &show, &facts).unwrap();
        (show, feed, state)
    }

    #[test]
    fn fallback_wait_expires_or_ends_when_the_first_rule_arrives() {
        use crate::profiles::{self, Profile, Rule};
        let minute_ago = START.checked_sub(1.minute()).unwrap();
        for (pinned, preferred_arrives, published, wait_minutes, remaining) in [
            (false, false, Some(minute_ago), 30, 1740),
            (false, true, None, 5, 300),
            (true, false, None, 5, 300),
            (true, true, Some(minute_ago), 5, 240),
        ] {
            let conn = store::open_in_memory().unwrap();
            let mut caches = Caches::default();
            let mut qbit = FakeQbit::new(FakeClock::new(START));
            let folder = tempfile::tempdir().unwrap();
            let mut tags = CountedTags::default();
            let mut ctx = Context::new(&conn, START, &mut caches)
                .unwrap()
                .with_qbit(&mut qbit)
                .with_download_tags(&mut tags);
            ctx.settings.base_dir = format!("{}/{{name}}", folder.path().display());
            let (mut show, feed, _) = numbering_fixture(
                &mut ctx,
                "Frieren",
                r#"["Frieren"]"#,
                START.checked_sub(2.hours()).unwrap(),
                &[("[Other] Frieren - 01 [1080p]", published)],
            );
            if pinned {
                feeds::pin(&mut ctx, &mut show, &feed).unwrap();
            }
            let rule = |name: &str| Rule {
                release_group: name.into(),
                ..Rule::default()
            };
            let id = profiles::save(
                &mut ctx,
                Profile {
                    id: 0,
                    name: "Weekly".into(),
                    resolution: 720,
                    wait_minutes,
                    rules: vec![rule("First"), rule("Other")],
                },
            )
            .unwrap();
            profiles::assign(&mut ctx, &show, id).unwrap();
            let first = crate::cycle::grab_cycle(&mut ctx).unwrap();
            assert_eq!(first.started, 0);
            assert_eq!(first.next_candidate_in, Some(f64::from(remaining)));
            ctx.now = START.checked_add((remaining - 60).seconds()).unwrap();
            let again = crate::cycle::grab_cycle(&mut ctx).unwrap();
            assert_eq!(again.started, 0);
            assert_eq!(again.next_candidate_in, Some(60.0));
            let pending = Show::find(&conn, "WHERE id=?", [show.id]).unwrap().unwrap();
            assert_eq!(
                (pending.feed_state, pending.feed_id, pending.candidate_since),
                (
                    if pinned {
                        FeedState::Pinned
                    } else {
                        FeedState::Candidate
                    },
                    feed.id,
                    Some(published.unwrap_or(START))
                )
            );
            if preferred_arrives {
                let listing = article(
                    "[First] Frieren - 01 [1080p]",
                    Some(ctx.now),
                    None,
                    None,
                    None,
                );
                ingest::ingest(&mut ctx, &feed, &[listing]).unwrap();
            } else {
                ctx.now = START.checked_add(remaining.seconds()).unwrap();
            }
            let result = grab_pass(&mut ctx, None, None).unwrap();
            assert_eq!(result.started, 1, "{result:?}");
            let show = Show::find(&conn, "WHERE id=?", [show.id]).unwrap().unwrap();
            assert_eq!(
                (show.feed_state, show.candidate_since),
                (FeedState::Locked, None)
            );
            assert_eq!(
                feeds::locked_rule(&ctx, &show, &feed).unwrap(),
                Some(usize::from(!preferred_arrives))
            );
            assert_eq!(feeds::next_candidate_due(&ctx).unwrap(), None);
        }
    }

    #[test]
    fn a_release_accepted_by_date_does_not_anchor_absolute_numbering() {
        let conn = store::open_in_memory().unwrap();
        let mut caches = Caches::default();
        let mut ctx = Context::new(&conn, START, &mut caches).unwrap();
        let first = START.checked_sub(168.hours()).unwrap();
        let items = [
            ("[G] Racing 2nd Stage - 45 [1080p]", None),
            ("[G] Racing 2nd Stage - 46 [1080p]", None),
            ("[G] Racing - 80v2 [1080p]", Some(first)),
            ("[G] Racing - 81 [1080p]", None),
            ("[G] Racing 1st Stage - 82 [1080p]", Some(first)),
        ];
        let (show, feed, mut state) = numbering_fixture(
            &mut ctx,
            "Racing 2nd & 3rd STAGE",
            r#"["Racing 2nd & 3rd STAGE","Racing"]"#,
            first,
            &items,
        );
        let mut dated = Vec::new();
        let mut rejected = Vec::new();
        let (resolved, best) = resolve(
            &mut ctx,
            &show,
            &mut state,
            &feed,
            ResolveOptions {
                rejected: Some(&mut rejected),
                dated: Some(&mut dated),
                ..ResolveOptions::default()
            },
        )
        .unwrap();
        let mapped: BTreeMap<_, _> = resolved
            .iter()
            .map(|release| (release.raw, release.number))
            .collect();
        assert_eq!(mapped, BTreeMap::from([(45, 1), (46, 2), (80, 1)]));
        assert_eq!(best, BTreeMap::from([(1, 2), (2, 1)]));
        assert_eq!(dated.len(), 1);
        assert_eq!(dated[0].title, items[2].0);
        assert_eq!(rejected.len(), 2);
    }

    #[test]
    fn another_shows_release_does_not_anchor_absolute_numbering() {
        let conn = store::open_in_memory().unwrap();
        let mut caches = Caches::default();
        let mut ctx = Context::new(&conn, START, &mut caches).unwrap();
        let first = START.checked_sub(168.hours()).unwrap();
        let other_show = "[G] Monster Musume - 83 [1080p]";
        let items = [
            ("[G] Monster - 45 [1080p]", None),
            ("[G] Monster - 46 [1080p]", None),
            (other_show, None),
        ];
        let (show, feed, mut state) =
            numbering_fixture(&mut ctx, "Monster", r#"["Monster"]"#, first, &items);
        let mut rejected = Vec::new();
        let (resolved, best) = resolve(
            &mut ctx,
            &show,
            &mut state,
            &feed,
            ResolveOptions {
                rejected: Some(&mut rejected),
                ..ResolveOptions::default()
            },
        )
        .unwrap();
        let mapped: BTreeMap<_, _> = resolved
            .iter()
            .map(|release| (release.raw, release.number))
            .collect();
        assert_eq!(mapped, BTreeMap::from([(45, 1), (46, 2)]));
        assert_eq!(best, BTreeMap::from([(1, 1), (2, 1)]));
        assert_eq!(rejected.len(), 1);
        assert_eq!(rejected[0].0.title, other_show);
        assert!(rejected[0].1.contains("another show"));
    }

    #[test]
    fn an_unmatched_batch_is_found_by_its_name_without_the_markers() {
        let conn = store::open_in_memory().unwrap();
        let mut caches = Caches::default();
        let mut ctx = Context::new(&conn, START, &mut caches).unwrap();
        let feed = feeds::add_feed(&mut ctx, "Fixture", "https://fixture.test/rss", None).unwrap();
        let batch = "[G]_The_Lightseekers_(01-12)_[1080p]";
        for title in [batch, "[G] Frieren - 01 [1080p]"] {
            ingest::new_item(&feed, &article(title, None, None, None, None), START)
                .insert(ctx.conn)
                .unwrap();
        }
        let matcher = build_matcher(&["The Lightseeker".to_owned()], None, 0);
        assert!(!Shortlist::new(&matcher).has(batch));
        let found = unmatched_releases(&ctx, &matcher, &feed, &HashSet::new(), 10).unwrap();
        let titles: Vec<_> = found.iter().map(|(item, _)| item.title.as_str()).collect();
        assert_eq!(titles, [batch]);
    }

    #[test]
    fn a_locked_feed_requires_the_season_its_single_episodes_name() {
        let conn = store::open_in_memory().unwrap();
        let mut caches = Caches::default();
        let mut qbit = FakeQbit::new(FakeClock::new(START));
        let folder = tempfile::tempdir().unwrap();
        let mut tags = CountedTags::default();
        let mut ctx = Context::new(&conn, START, &mut caches)
            .unwrap()
            .with_qbit(&mut qbit)
            .with_download_tags(&mut tags);
        ctx.settings.base_dir = format!("{}/{{name}}", folder.path().display());
        let first = START.checked_sub(168.hours()).unwrap();
        let items = [("[G] Frieren - 01 [1080p]", None)];
        let (show, feed, _) =
            numbering_fixture(&mut ctx, "Frieren", r#"["Frieren"]"#, first, &items);
        assert_eq!(grab_pass(&mut ctx, None, None).unwrap().started, 1);
        let show = Show::find(&conn, "WHERE id=?", [show.id]).unwrap().unwrap();
        assert_eq!(show.feed_state, FeedState::Locked);
        for (title, batch, required) in [
            ("[G] Frieren S02E01 [1080p]", false, (true, Some(2))),
            // Naming no season counts too: later releases must not name one.
            ("[G] Frieren - 01 [1080p]", false, (true, None)),
            // What holds several episodes says nothing.
            ("[G] Frieren S02E01 [1080p]", true, (false, None)),
            ("[G] Frieren S02E01-E12 [1080p]", false, (false, None)),
            ("[G] Frieren S02E01-E02 [1080p]", false, (false, None)),
        ] {
            conn.execute("UPDATE downloads SET title=?, batch=?", (title, batch))
                .unwrap();
            let facts = facts_for(&ctx, std::slice::from_ref(&show)).unwrap();
            let state = show_state(&ctx, &show, &facts[0]).unwrap();
            let matcher = matcher_for(&ctx, &show, &state, &feed);
            assert_eq!((matcher.season_known, matcher.season), required, "{title}");
        }
    }

    // A grab changes the show (the feed lock, its series tag) and the episode inside the
    // download it starts; what the pass writes afterwards must keep those changes.
    #[test]
    fn a_grab_keeps_the_lock_the_tag_and_the_episode_it_set_while_the_pass_goes_on() {
        grab_episode(false, false, false);
    }

    #[test]
    fn managed_rename_and_retroactive_preview() {
        grab_episode(true, false, false);
    }

    #[test]
    fn profile_rule_beats_another_groups_v2_and_locks_after_acceptance() {
        grab_episode(false, true, false);
    }

    #[test]
    fn first_profile_rule_beats_a_higher_priority_rss_feed() {
        grab_episode(false, true, true);
    }

    fn grab_episode(rename: bool, profile: bool, two_feeds: bool) {
        let conn = store::open_in_memory().unwrap();
        let now = START;
        if rename {
            crate::context::set_state(&conn, "rename_files", "1").unwrap();
        }
        let mut feed = Feed {
            id: None,
            name: "Top".to_owned(),
            url: "https://top/rss".to_owned(),
            priority: 1,
            qbit_path: None,
            last_fetch_at: Some(now),
            last_ok_at: Some(now),
            failing_since: None,
            last_error: None,
        };
        feed.id = Some(feed.insert(&conn).unwrap());
        let mut show = show();
        show.id = Some(show.insert(&conn).unwrap());
        let mut episode = Episode {
            id: None,
            show_id: show.id.unwrap(),
            number: 1,
            air_at: Some(now.checked_sub(24.hours()).unwrap()),
            schedule_state: ScheduleState::Aired,
            status: EpisodeStatus::Wanted,
            current_download_id: None,
            retry_after: None,
            last_error: None,
            attempts: 0,
        };
        episode.id = Some(episode.insert(&conn).unwrap());
        let mut item = FeedItem {
            trusted: false,
            id: None,
            feed_id: feed.id.unwrap(),
            guid: "g1".to_owned(),
            info_hash: None,
            title: "[Grp] Sousou no Frieren - 01 (1080p).mkv".to_owned(),
            torrent_url: Some("https://example.test/a.torrent".to_owned()),
            published_at: Some(now.checked_sub(12.hours()).unwrap()),
            first_seen_at: now,
            episode_raw: Some(1),
            version: 1,
            release_group: Some("Grp".to_owned()),
            parsed_title: Some("Sousou no Frieren".to_owned()),
        };

        item.id = Some(item.insert(&conn).unwrap());
        FeedItemMatch {
            item_id: item.id.unwrap(),
            show_id: show.id.unwrap(),
        }
        .insert(&conn)
        .unwrap();

        let mut older = item.clone();
        older.id = None;
        older.guid = "older".to_owned();
        older.title = older.title.replace("1080p", "2160p");
        if profile {
            older.title = older.title.replace("Grp", "Other").replace("01 ", "01v2 ");
            older.version = 2;
        }
        if two_feeds {
            let other = Feed {
                id: None,
                name: "Higher".into(),
                url: "https://other.test/rss".into(),
                priority: 0,
                ..feed.clone()
            };
            older.feed_id = other.insert(&conn).unwrap();
            older.published_at = Some(now);
        }
        let older_id = older.insert(&conn).unwrap();
        FeedItemMatch {
            item_id: older_id,
            show_id: show.id.unwrap(),
        }
        .insert(&conn)
        .unwrap();

        let mut caches = Caches::default();
        let mut qbit = FakeQbit::new(FakeClock::new(now));
        let folder = tempfile::tempdir().unwrap();
        let url = item.torrent_url.clone().unwrap();
        qbit.names.insert(url.clone(), item.title.clone());
        let mut tags = CountedTags::default();
        let mut ctx = Context::new(&conn, now, &mut caches)
            .unwrap()
            .with_qbit(&mut qbit)
            .with_download_tags(&mut tags);
        ctx.settings.base_dir = format!("{}/{{name}}", folder.path().display());
        if profile {
            use crate::profiles::{self, Profile, Rule};
            let rule = |term: &str| Rule {
                feed: feed.id.unwrap(),
                include: term.into(),
                ..Rule::default()
            };
            let id = profiles::save(
                &mut ctx,
                Profile {
                    id: 0,
                    name: "Weekly".into(),
                    resolution: 720,
                    wait_minutes: 5,
                    rules: vec![
                        rule("1080p"),
                        Rule {
                            feed: older.feed_id,
                            ..rule("")
                        },
                    ],
                },
            )
            .unwrap();
            profiles::assign(&mut ctx, &show, id).unwrap();
            assert_eq!(profiles::minimum(&ctx, show.id).unwrap(), 720);
            assert!(profiles::delete(&mut ctx, id).is_err());
        }
        let result = grab_pass(&mut ctx, None, None).unwrap();
        assert_eq!((result.started, result.errors.len()), (1, 0));

        let decisions = &ctx.caches.release_decisions[&show.id.unwrap()];
        assert!(!decisions.iter().any(|(id, ..)| *id == item.id.unwrap()));
        assert!(
            !decisions
                .iter()
                .any(|(_, _, reason)| reason == ALREADY_HAVE)
        );
        let show = Show::find(&conn, "WHERE id = ?", [show.id])
            .unwrap()
            .unwrap();
        assert_eq!(
            (show.feed_state, show.feed_id),
            (FeedState::Locked, feed.id)
        );
        if profile {
            assert_eq!(feeds::locked_rule(&ctx, &show, &feed).unwrap(), Some(0));
            assert!(feeds::check_rule(&ctx, &show, &feed, (&older).into()).is_err());
            let mut released = show.clone();
            feeds::release(&mut ctx, &mut released).unwrap();
            assert_eq!(feeds::locked_rule(&ctx, &show, &feed).unwrap(), None);
            return;
        }
        assert_eq!(show.qbit_tag.as_deref(), Some("Sousou no Frieren"));
        let episode = Episode::find(&conn, "WHERE id = ?", [episode.id])
            .unwrap()
            .unwrap();
        assert_eq!(episode.status, EpisodeStatus::Downloading);
        let dl = Download::find(&conn, "WHERE id = ?", [episode.current_download_id])
            .unwrap()
            .unwrap();
        assert_eq!(dl.state, DownloadState::Downloading);
        let settings = ctx.settings.clone();
        qbit.finish(&url);
        let file = std::path::PathBuf::from(&qbit.torrent_for(&url).unwrap().content_path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let mut ctx = Context::new(&conn, now, &mut caches)
            .unwrap()
            .with_qbit(&mut qbit);
        ctx.settings = settings;
        downloads::settle(&mut ctx, false).unwrap();
        assert_eq!(ctx.qbit().unwrap().torrents().len(), 1);
        downloads::settle(&mut ctx, true).unwrap();
        downloads::settle(&mut ctx, false).unwrap();
        let dl = Download::find(&conn, "WHERE id = ?", [dl.id])
            .unwrap()
            .unwrap();
        assert_eq!(dl.state, DownloadState::Done);
        assert!(dl.info_hash.is_some());
        if !rename {
            let hash = dl.info_hash.as_deref().unwrap();
            assert_eq!(
                ctx.qbit().unwrap().files(hash).unwrap(),
                [item.title.clone()]
            );
        }
        if rename {
            use crate::context::set_state;
            use downloads::naming::{Plan, apply, preview};
            let hash = dl.info_hash.as_deref().unwrap();
            assert_eq!(
                ctx.qbit().unwrap().files(hash).unwrap(),
                ["Sousou no Frieren - 01.mkv"]
            );
            assert_eq!(preview(&mut ctx).unwrap()["plans"], serde_json::json!([]));
            set_state(
                &conn,
                "rename_template",
                "[{group}] {name} {season} - {episode} {resolution} {version}",
            )
            .unwrap();
            let list = preview(&mut ctx).unwrap();
            let plan: Plan = serde_json::from_value(list["plans"][0].clone()).unwrap();
            assert_eq!(plan.new, "[Grp] Sousou no Frieren - 01 1080p.mkv");
            let mut changed = plan.clone();
            changed.new = "../wrong.mkv".into();
            assert!(apply(&mut ctx, changed).is_err());
            let target = file.with_file_name(&plan.new);
            std::fs::write(&target, b"existing").unwrap();
            assert!(apply(&mut ctx, plan.clone()).is_err());
            assert_eq!(std::fs::read(&target).unwrap(), b"existing");
            std::fs::remove_file(target).unwrap();
            apply(&mut ctx, plan.clone()).unwrap();
            assert!(apply(&mut ctx, plan).is_err());
            assert_eq!(dl.title, item.title);
            let mut series = show.clone();
            series.title_english = Some("Sousou no Frieren 2nd Season".into());
            series.update(&conn).unwrap();
            set_state(
                &conn,
                "rename_template",
                "{name} {season} - {episode} [{source}]",
            )
            .unwrap();
            let mut release = dl.clone();
            release.source_episode = Some(29);
            release.title = "[Grp] Sousou no Frieren S02E01 (1080p).mkv".into();
            release.update(&conn).unwrap();
            let list = preview(&mut ctx).unwrap();
            assert_eq!(
                list["plans"][0]["new"], "Sousou no Frieren S02 - 01 [29].mkv",
                "{list}"
            );
            set_state(&conn, "rename_template", "{name} - {source}{version}").unwrap();
            release.version = 2;
            release.update(&conn).unwrap();
            let list = preview(&mut ctx).unwrap();
            assert_eq!(
                list["plans"][0]["new"],
                "Sousou no Frieren 2nd Season - 29v2.mkv"
            );
            assert!(list["plans"][0]["numbering"].is_null());
            assert_eq!(list["plans"][0]["series_id"], series.anilist_id);
            release.title = "[Grp] Sousou no Frieren S02E09.mkv".into();
            release.update(&conn).unwrap();
            assert_eq!(preview(&mut ctx).unwrap()["plans"], serde_json::json!([]));
            release.title = "[Grp] Sousou no Frieren S03E01.mkv".into();
            release.update(&conn).unwrap();
            let list = preview(&mut ctx).unwrap();
            assert_eq!(list["plans"], serde_json::json!([]));
            assert!(
                list["warnings"][0]
                    .as_str()
                    .unwrap()
                    .contains("Conflicting season")
            );
        }
        assert_eq!(qbit.truth.len(), 1);
        assert!(qbit.deleted_with_files.is_empty());
    }
}
