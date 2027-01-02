//! The Shows page and the show page.

use std::collections::{BTreeMap, HashMap};

use jiff::{SignedDuration, Timestamp};
use kisetsu_db::schema::{
    ACTIVE_DOWNLOAD_STATES, Download, EndReason, Episode, EpisodeOffset, Feed, Show,
};
use kisetsu_domain::enums::EpisodeStatus;
use kisetsu_domain::patterns::compress_home_path;
use kisetsu_domain::schedule::{ShowFacts, is_unreleased};
use kisetsu_domain::status::{ShowStatus, show_status};
use kisetsu_services::context::Context;
use kisetsu_services::facts::{facts_for, release_delays};
use kisetsu_services::{Result, grab, library, manual};
use serde_json::{Map, Value, json};

use super::{bound, iso, status_value, value_of};

/// Air dates older than this are not sent: a long-running show would otherwise send hundreds of
/// years-old dates on every refresh.
const AIRINGS_KEEP: SignedDuration = SignedDuration::from_hours(24 * 365);

fn status_label(status: ShowStatus) -> &'static str {
    match status {
        ShowStatus::Paused => "Paused",
        ShowStatus::Completed => "Completed",
        ShowStatus::Working => "Working",
        ShowStatus::Upcoming => "Upcoming",
        ShowStatus::Waiting => "Waiting",
        // Looking for its first release.
        ShowStatus::Testing => "Searching",
    }
}

/// The colours the banner was read for, or nothing when they are unreadable.
fn hues(show: &Show) -> Value {
    let Some(text) = show.accent_hues.as_deref().filter(|text| !text.is_empty()) else {
        return Value::Null;
    };
    let parsed: std::result::Result<Vec<f64>, _> = text
        .split(',')
        .map(|part| part.trim().parse::<f64>())
        .collect();
    parsed.map_or(Value::Null, |hues| json!(hues))
}

/// The shows whose every aired episode was skipped because the user watched it, with the newest
/// one's air time. Nothing is looked for in such a show until its next episode airs.
pub(super) fn caught_up(ctx: &Context<'_>) -> Result<HashMap<i64, Timestamp>> {
    if !ctx.settings.delete_watched {
        return Ok(HashMap::new());
    }
    let mut statement = ctx.conn.prepare_cached(
        "SELECT episodes.show_id, COUNT(episodes.id), \
         SUM(CASE WHEN episodes.status = 'SKIPPED' AND episodes.number <= shows.watched THEN 1 ELSE 0 END), \
         MAX(episodes.air_at) FROM episodes JOIN shows ON shows.id = episodes.show_id \
         WHERE shows.watched IS NOT NULL AND episodes.air_at IS NOT NULL AND episodes.air_at <= ? \
         GROUP BY episodes.show_id",
    )?;
    let rows = statement
        .query_map([bound(ctx.now)], |row| {
            let newest: Option<String> = row.get(3)?;
            let newest = newest.and_then(|text| kisetsu_db::storage::parse_timestamp(&text));
            Ok((
                row.get(0)?,
                (
                    row.get::<_, i64>(1)?,
                    row.get::<_, Option<i64>>(2)?.unwrap_or(0),
                    newest,
                ),
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows
        .into_iter()
        .filter_map(|(id, (aired, skipped, newest))| {
            (aired > 0 && skipped == aired)
                .then_some(newest)
                .flatten()
                .map(|newest| (id, newest))
        })
        .collect())
}

/// How the show is presented. One that has nothing to look for until its next episode airs, and
/// that a feed carries, is not searching for a release even before a grab has proven its feed.
pub(super) fn standing(ctx: &Context<'_>, show: &Show, facts: &ShowFacts) -> ShowStatus {
    let status = show_status(facts, ctx.now);
    let carried = show
        .id
        .is_some_and(|id| ctx.caches.carried.get(&id).copied().unwrap_or(false));
    if status == ShowStatus::Testing && carried && ctx.settings.delete_watched {
        let Some(watched) = show.watched else {
            return status;
        };
        let mut aired = facts
            .episodes
            .iter()
            .filter(|ep| ep.air_at.is_some_and(|at| at <= ctx.now))
            .peekable();
        if aired.peek().is_some()
            && aired.all(|ep| ep.status == EpisodeStatus::Skipped && ep.number <= watched)
        {
            return ShowStatus::Working;
        }
    }
    status
}

/// The Shows page section: Completed once it finished airing, even while episodes are still
/// downloading.
fn section(show: &Show, released: bool) -> &'static str {
    if show.completed || show.anilist_status.as_deref() == Some("FINISHED") {
        "completed"
    } else if released {
        "releasing"
    } else {
        "planned"
    }
}

/// `"FALL"` and 2023 as `"Fall 2023"`.
fn season_text(show: &Show) -> Value {
    let name = show.season_name.as_deref().filter(|name| !name.is_empty());
    let name = name.map(|name| {
        let mut letters = name.chars();
        letters.next().map_or_else(String::new, |first| {
            first
                .to_uppercase()
                .chain(letters.flat_map(char::to_lowercase))
                .collect()
        })
    });
    let year = show
        .season_year
        .filter(|year| *year != 0)
        .map(|year| year.to_string());
    let text = [name, year]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" ");
    if text.is_empty() {
        Value::Null
    } else {
        json!(text)
    }
}

/// What the card of one show is made of beyond the show itself.
struct Standing<'a> {
    status: ShowStatus,
    facts: &'a ShowFacts,
    feed: Option<&'a Feed>,
    released: bool,
    release_delay: Option<SignedDuration>,
}

fn card(ctx: &Context<'_>, show: &Show, standing: Standing<'_>) -> Value {
    let language = &ctx.settings.title_language;
    // The status rules already loaded these episodes in number order.
    let mut counts = HashMap::<EpisodeStatus, i64>::new();
    let mut last_done = None;
    let mut watched_skipped = 0;
    let mut airings = Vec::new();
    let since = ctx.now.checked_sub(AIRINGS_KEEP).unwrap_or(ctx.now);
    for episode in &standing.facts.episodes {
        *counts.entry(episode.status).or_default() += 1;
        if episode.status == EpisodeStatus::Completed {
            last_done = Some(episode.number);
        }
        let skipped = ctx.settings.delete_watched
            && episode.status == EpisodeStatus::Skipped
            && show.watched.is_some_and(|number| episode.number <= number);
        watched_skipped += i64::from(skipped);
        if let Some(at) = episode.air_at.filter(|at| *at >= since) {
            airings.push(json!({
                "episode": episode.number,
                "at": iso(Some(at)),
                "status": value_of(episode.status),
                "done": skipped || episode.status == EpisodeStatus::Completed,
            }));
        }
    }
    let count = |status| counts.get(&status).copied().unwrap_or(0);
    let completed = count(EpisodeStatus::Completed);
    // The episodes skipped because the user watched them are done as well.
    let done = completed + watched_skipped;
    let home = std::env::home_dir().unwrap_or_default();
    let save_path = compress_home_path(
        &library::save_path(&ctx.settings, show, language),
        &home.to_string_lossy(),
    );
    let feed = standing.feed.map_or(Value::Null, |feed| {
        json!({
            "id": feed.id,
            "name": feed.name,
            "state": value_of(show.feed_state),
            "failing": feed.failing_since.is_some(),
        })
    });
    let mut body = json!({
        "id": show.id,
        "anilist_id": show.anilist_id,
        "title": show.title(language),
        "title_romaji": show.title_romaji,
        "title_english": show.title_english,
        "cover": show.cover_image,
        "cover_color": show.cover_color,
        "banner": show.banner_image,
        "accent_hues": hues(show),
        "season": season_text(show),
        "status": status_value(standing.status),
        "status_label": status_label(standing.status),
        "section": section(show, standing.released),
        "last_done": last_done,
        "paused": show.paused,
        "feed": feed,
        "progress": {"done": done, "total": show.total_episodes},
        // The AniList progress, while watched episodes are deleted; the episodes up to it are
        // not downloaded.
        "watched": if ctx.settings.delete_watched { json!(show.watched) } else { Value::Null },
        "counts": {
            "missed": count(EpisodeStatus::Missed),
            "failed": count(EpisodeStatus::Failed),
        },
        "next_airing": show.next_airing_at.map_or(Value::Null, |at| json!({
            "episode": show.next_airing_episode,
            "at": iso(Some(at)),
        })),
        // How long after its air time a release usually comes out; the UI adds it to each air
        // time in the viewer's timezone.
        "release_delay_minutes": standing.release_delay.map(|delay| (delay.as_secs_f64() / 60.0).round_ties_even() as i64),
        "save_folder": show.save_folder,
        "save_path": save_path,
        "category": show.category,
        "seed_ratio": show.seed_ratio,
        "custom_aliases": show.custom_aliases(),
        "learned_name": show.learned_name,
    });
    body["airings"] = Value::Array(airings);
    body
}

// Bound live episode histories while keeping the queries batched.
pub(super) const SHOW_BATCH: usize = 64;

/// Every show's card, for the Shows page.
#[cfg(test)]
fn shows(ctx: &mut Context<'_>) -> Result<Value> {
    let mut cards = Vec::new();
    each_card(ctx, |card| {
        cards.push(card);
        Ok(())
    })?;
    Ok(Value::Array(cards))
}

/// Encode one card at a time so the response buffer never coexists with a
/// library's worth of JSON objects for the calendar.
pub(crate) fn shows_json(ctx: &mut Context<'_>) -> Result<Vec<u8>> {
    let mut bytes = vec![b'['];
    each_card(ctx, |card| {
        if bytes.len() > 1 {
            bytes.push(b',');
        }
        serde_json::to_writer(&mut bytes, &card)
            .map_err(|error| kisetsu_services::Error::Invalid(error.to_string()))
    })?;
    bytes.push(b']');
    Ok(bytes)
}

fn each_card(ctx: &Context<'_>, mut emit: impl FnMut(Value) -> Result<()>) -> Result<()> {
    let all = Show::select(ctx.conn, "ORDER BY id", [])?;
    let feeds: HashMap<i64, Feed> = Feed::select(ctx.conn, "", [])?
        .into_iter()
        .filter_map(|feed| feed.id.map(|id| (id, feed)))
        .collect();
    let delays = release_delays(ctx, None)?;
    for batch in all.chunks(SHOW_BATCH) {
        for (show, facts) in batch.iter().zip(facts_for(ctx, batch)?) {
            let id = facts.id;
            emit(card(
                ctx,
                show,
                Standing {
                    status: standing(ctx, show, &facts),
                    facts: &facts,
                    feed: show.feed_id.and_then(|feed_id| feeds.get(&feed_id)),
                    released: !is_unreleased(&facts, ctx.now),
                    release_delay: delays.get(&id).copied(),
                },
            ))?;
        }
    }
    Ok(())
}

fn card_with_facts(ctx: &mut Context<'_>, show: &Show, facts: &ShowFacts) -> Result<Value> {
    let id = show.id.unwrap_or_default();
    let feed = match show.feed_id {
        Some(feed_id) => Feed::find(ctx.conn, "WHERE id = ?", [feed_id])?,
        None => None,
    };
    let delays = release_delays(ctx, Some(&[id]))?;
    let standing = Standing {
        status: standing(ctx, show, facts),
        facts,
        feed: feed.as_ref(),
        released: !is_unreleased(facts, ctx.now),
        release_delay: delays.get(&id).copied(),
    };
    Ok(card(ctx, show, standing))
}

/// An episode whose active download the last settle pass found stalled, and how many other
/// releases could replace it.
fn stalled(
    ctx: &mut Context<'_>,
    show: &Show,
    episode: &Episode,
    active: Option<&Download>,
    found: &mut Option<Vec<manual::Candidate>>,
) -> Result<Value> {
    let Some(active) = active else {
        return Ok(Value::Null);
    };
    if !active.id.is_some_and(|id| ctx.caches.stalled.contains(&id)) {
        return Ok(Value::Null);
    }
    if found.is_none() {
        *found = Some(manual::candidates(ctx, show, None, None)?);
    }
    let alternatives = manual::alternatives(ctx, show, episode, active, found.as_deref())?;
    Ok(json!({"alternatives": alternatives.len()}))
}

/// What the show's downloads were read as: by id, and the newest active one by episode.
struct Loaded<'a> {
    by_id: HashMap<i64, &'a Download>,
    active: HashMap<i64, &'a Download>,
}

fn episode_row(
    ctx: &mut Context<'_>,
    episode: &Episode,
    feed_names: &HashMap<i64, String>,
    show: &Show,
    found: &mut Option<Vec<manual::Candidate>>,
    loaded: &Loaded<'_>,
) -> Result<Value> {
    let current = episode
        .current_download_id
        .and_then(|id| loaded.by_id.get(&id).copied());
    let active = episode.id.and_then(|id| loaded.active.get(&id).copied());
    let release = current.or(active);
    let stalled = stalled(ctx, show, episode, active, found)?;
    Ok(json!({
        "stalled": stalled,
        "id": episode.id,
        "number": episode.number,
        "status": value_of(episode.status),
        "air_at": iso(episode.air_at),
        "retry_after": iso(episode.retry_after),
        "last_error": episode.last_error,
        "release": release.map(|release| json!({
            "title": release.title,
            "version": release.version,
            "feed": release.feed_id.and_then(|id| feed_names.get(&id)),
            "tracked": release.info_hash.is_some(),
            "completed_at": iso(release.completed_at),
            // Watched on AniList: "pending" while its torrent waits to be deleted, "deleted"
            // once it is.
            "watched": match (release.end_reason, &release.info_hash) {
                (Some(EndReason::Watched), Some(hash)) if !hash.is_empty() => json!("pending"),
                (Some(EndReason::Watched), _) => json!("deleted"),
                _ => Value::Null,
            },
        })),
        "replacing": active.is_some_and(|dl| dl.supersedes_id.is_some()),
    }))
}

/// One show's page: its card, its episodes with the release each holds, and its episode offsets.
pub fn show_view(ctx: &mut Context<'_>, show: &Show) -> Result<Value> {
    let facts = facts_for(ctx, std::slice::from_ref(show))?;
    let Some(facts) = facts.first() else {
        return Ok(Value::Null);
    };
    let Value::Object(mut page) = card_with_facts(ctx, show, facts)? else {
        return Ok(Value::Null);
    };
    let show_id = show.id.unwrap_or_default();
    let profile = kisetsu_services::profiles::for_show(ctx, show.id)?;
    page.insert("profile_id".into(), json!(profile.id));
    if let Some(feed) = kisetsu_services::feeds::feed_by_id(ctx, show.feed_id)?
        && let Some(rank) = kisetsu_services::feeds::locked_rule(ctx, show, &feed)?
    {
        page.insert(
            "release_rule".into(),
            json!({"number":rank+1, "group":show.learned_group}),
        );
    }
    let feed_names: HashMap<i64, String> = Feed::select(ctx.conn, "", [])?
        .into_iter()
        .filter_map(|feed| feed.id.map(|id| (id, feed.name)))
        .collect();
    let episodes = Episode::select(ctx.conn, "WHERE show_id = ? ORDER BY number", [show_id])?;
    let offsets = EpisodeOffset::select(ctx.conn, "WHERE show_id = ?", [show_id])?;
    // Every download of the show at once, instead of two queries per episode.
    let downloads = downloads_of(ctx, show_id)?;
    let mut loaded = Loaded {
        by_id: HashMap::new(),
        active: HashMap::new(),
    };
    for download in &downloads {
        if ACTIVE_DOWNLOAD_STATES.contains(&download.state) {
            loaded.active.insert(download.episode_id, download);
        }
        if let Some(id) = download.id {
            loaded.by_id.insert(id, download);
        }
    }
    let mut found = None;
    let mut rows = Vec::with_capacity(episodes.len());
    for episode in &episodes {
        rows.push(episode_row(
            ctx,
            episode,
            &feed_names,
            show,
            &mut found,
            &loaded,
        )?);
    }
    let matched_season = grab::enforced_season(ctx, show, facts)?;
    let mut sorted: BTreeMap<i64, &EpisodeOffset> = BTreeMap::new();
    for offset in &offsets {
        sorted.insert(offset.feed_id, offset);
    }
    let offsets: Vec<Value> = sorted
        .values()
        .map(|offset| {
            json!({
                "feed_id": offset.feed_id,
                "feed": feed_names.get(&offset.feed_id),
                "offset": offset.offset,
                "source": value_of(offset.source),
            })
        })
        .collect();
    let extra: Map<String, Value> = [
        ("episodes".to_owned(), Value::Array(rows)),
        ("matched_season".to_owned(), json!(matched_season)),
        ("episode_offsets".to_owned(), Value::Array(offsets)),
        (
            "filenames".to_owned(),
            json!(kisetsu_services::downloads::naming::rules(ctx, show)?),
        ),
    ]
    .into_iter()
    .collect();
    page.extend(extra);
    Ok(Value::Object(page))
}

/// Every download of the show, oldest first.
fn downloads_of(ctx: &Context<'_>, show_id: i64) -> Result<Vec<Download>> {
    Ok(Download::select(
        ctx.conn,
        "WHERE episode_id IN (SELECT id FROM episodes WHERE show_id = ?) \
         ORDER BY created_at, id",
        [show_id],
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use kisetsu_services::context::Caches;
    use kisetsu_services::fakes::{START, anilist_show};
    use kisetsu_services::shows::show_from_entry;

    #[test]
    fn encoded_cards_match_the_view_and_count_watched_episodes() {
        let conn = kisetsu_db::store::open_in_memory().unwrap();
        let mut caches = Caches::default();
        let mut ctx = Context::new(&conn, START, &mut caches).unwrap();
        assert_eq!(shows_json(&mut ctx).unwrap(), b"[]");
        ctx.settings.delete_watched = true;
        for id in 1..=2 {
            let mut show = show_from_entry(&anilist_show(id, "Show"), false);
            show.watched = Some(1);
            show.insert(&conn).unwrap();
        }
        conn.execute_batch(
            "INSERT INTO episodes(show_id, number, air_at, schedule_state, status, attempts) VALUES
            (1, 2, '2026-09-10 10:00:00.000000', 'AIRED', 'MISSED', 0),
            (1, 1, '2026-09-03 10:00:00.000000', 'AIRED', 'SKIPPED', 0)",
        )
        .unwrap();
        let cards = shows(&mut ctx).unwrap();
        assert_eq!(shows_json(&mut ctx).unwrap(), cards.to_string().as_bytes());
        assert_eq!(cards[0]["progress"]["done"], 1);
        assert_eq!(cards[0]["airings"][0]["done"], true);
        assert_eq!(cards[0]["airings"][1]["done"], false);
        assert_eq!(
            crate::views::attention(&mut ctx).unwrap()[0]["episodes"],
            json!([2])
        );
        assert_eq!(crate::views::counts(&mut ctx).unwrap()["shows"], 2);
    }

    #[test]
    fn only_a_watched_season_with_no_downloads_left_leaves_the_library_and_keeps_its_history() {
        let conn = kisetsu_db::store::open_in_memory().unwrap();
        let mut caches = Caches::default();
        use kisetsu_services::fakes::{FakeClock, FakeQbit};
        let mut qb = FakeQbit::new(FakeClock::new(START));
        let mut ctx = Context::new(&conn, START, &mut caches)
            .unwrap()
            .with_qbit(&mut qb);
        ctx.settings.delete_watched = true;
        let mut show = show_from_entry(&anilist_show(1, "Synthetic"), false);
        show.completed = true;
        show.cover_image = Some("cover.jpg".into());
        show.total_episodes = Some(2);
        show.watched = Some(2);
        show.id = Some(show.insert(&conn).unwrap());
        conn.execute_batch(
            "INSERT INTO episodes(show_id, number, schedule_state, status, attempts, current_download_id)
             VALUES (1, 1, 'AIRED', 'COMPLETED', 0, 1), (1, 2, 'AIRED', 'COMPLETED', 0, 2);
             INSERT INTO downloads(episode_id, title, version, state, adopted, batch, attempts,
                                   created_at, updated_at, end_reason, info_hash)
             SELECT id, 'Release', 1, 'DONE', 0, 0, 1, CURRENT_TIMESTAMP, CURRENT_TIMESTAMP,
                    'WATCHED', CASE WHEN number = 2 THEN 'seeding' END FROM episodes ORDER BY id;
             INSERT INTO events(at,kind,show_id,episode,title,message)
             VALUES(CURRENT_TIMESTAMP,'GRABBED',1,1,'Release','Queued'),
                   (CURRENT_TIMESTAMP,'DONE',1,1,'Release','Downloaded'),
                   (CURRENT_TIMESTAMP,'DELETED',1,1,'Release','Watched, so deleted');",
        ).unwrap();
        let check = |ctx: &mut Context<'_>, count: usize| {
            kisetsu_services::cycle::settle_cycle(ctx, false).unwrap();
            assert_eq!(shows(ctx).unwrap().as_array().unwrap().len(), count);
            assert_eq!(crate::views::counts(ctx).unwrap()["shows"], count);
        };
        check(&mut ctx, 1); // Still seeding.
        conn.execute("UPDATE downloads SET info_hash=NULL WHERE id=2", [])
            .unwrap();

        conn.execute("UPDATE downloads SET end_reason=NULL WHERE id=2", [])
            .unwrap();
        check(&mut ctx, 1); // A missing torrent alone is not a watched deletion.
        conn.execute("UPDATE downloads SET end_reason='WATCHED' WHERE id=2", [])
            .unwrap();
        conn.execute("UPDATE shows SET completed=0, paused=1", [])
            .unwrap();
        check(&mut ctx, 1);
        conn.execute("UPDATE shows SET completed=1, paused=0", [])
            .unwrap();
        conn.execute_batch(
            "INSERT INTO downloads(episode_id, title, version, state, adopted, batch, attempts,
                                   created_at, updated_at)
             VALUES(2, 'Replacement', 2, 'DOWNLOADING', 0, 0, 1, CURRENT_TIMESTAMP, CURRENT_TIMESTAMP);",
        ).unwrap();
        check(&mut ctx, 1);
        conn.execute("DELETE FROM downloads WHERE title='Replacement'", [])
            .unwrap();

        ctx.settings.delete_watched = false;
        check(&mut ctx, 1);
        ctx.settings.delete_watched = true;
        check(&mut ctx, 0);
        let history = crate::views::history(&ctx, 10).unwrap();
        assert_eq!(history.as_array().unwrap().len(), 2);
        assert_eq!(history[0]["kind"], "deleted");
        assert_eq!(history[1]["kind"], "done");
        for row in history.as_array().unwrap() {
            assert_eq!(row["show"], "Synthetic");
            assert_eq!(row["cover"], "cover.jpg");
            assert!(row["show_id"].is_null());
        }
        assert!(Show::find(&conn, "WHERE id=1", []).unwrap().is_none());
        let sync =
            kisetsu_services::shows::apply_anilist(&mut ctx, &[anilist_show(1, "Synthetic")])
                .unwrap();
        assert!(sync.added.is_empty());
    }

    #[test]
    fn a_show_watched_elsewhere_leaves_the_library_once_it_holds_nothing() {
        use kisetsu_services::fakes::{FakeClock, FakeQbit};
        // Some episodes deleted and the rest never downloaded, then none ever downloaded.
        for deleted in [1, 0] {
            let conn = kisetsu_db::store::open_in_memory().unwrap();
            let mut caches = Caches::default();
            let mut qb = FakeQbit::new(FakeClock::new(START));
            let mut ctx = Context::new(&conn, START, &mut caches)
                .unwrap()
                .with_qbit(&mut qb);
            ctx.settings.delete_watched = true;
            let mut show = show_from_entry(&anilist_show(1, "Synthetic"), false);
            show.completed = true;
            show.total_episodes = Some(2);
            show.watched = Some(1);
            show.insert(&conn).unwrap();
            conn.execute_batch(
                "INSERT INTO episodes(show_id, number, schedule_state, status, attempts)
                 VALUES (1, 1, 'AIRED', 'SKIPPED', 0), (1, 2, 'AIRED', 'SKIPPED', 0);
                 INSERT INTO downloads(episode_id, title, version, state, adopted, batch, attempts,
                                       created_at, updated_at, end_reason)
                 VALUES (1, 'Release', 1, 'DONE', 0, 0, 1, CURRENT_TIMESTAMP, CURRENT_TIMESTAMP,
                         'WATCHED');",
            )
            .unwrap();
            conn.execute(
                "UPDATE episodes SET status='COMPLETED', current_download_id=1 WHERE id <= ?",
                [deleted],
            )
            .unwrap();
            kisetsu_services::cycle::settle_cycle(&mut ctx, false).unwrap();
            assert_eq!(
                Show::select(&conn, "", []).unwrap().len(),
                1,
                "skipped by hand, not watched"
            );
            conn.execute("UPDATE shows SET watched=2", []).unwrap();
            kisetsu_services::cycle::settle_cycle(&mut ctx, false).unwrap();
            assert!(Show::select(&conn, "", []).unwrap().is_empty());
        }
    }

    #[test]
    fn a_show_the_user_deletes_keeps_its_name_and_cover_in_history() {
        let conn = kisetsu_db::store::open_in_memory().unwrap();
        let mut caches = Caches::default();
        let mut ctx = Context::new(&conn, START, &mut caches).unwrap();
        let mut show = show_from_entry(&anilist_show(1, "Synthetic"), false);
        show.cover_image = Some("cover.jpg".into());
        show.id = Some(show.insert(&conn).unwrap());
        conn.execute_batch(
            "INSERT INTO events(at,kind,show_id,episode,title,message)
             VALUES(CURRENT_TIMESTAMP,'DONE',1,1,'Release','Downloaded');",
        )
        .unwrap();
        kisetsu_services::shows::delete_show(&mut ctx, &mut show, "Removed", Default::default())
            .unwrap();
        let history = crate::views::history(&ctx, 10).unwrap();
        assert_eq!(history[0]["show"], "Synthetic");
        assert_eq!(history[0]["cover"], "cover.jpg");
        assert!(history[0]["show_id"].is_null());
    }

    #[test]
    // Run each mode in its own process to compare peak resident memory.
    #[ignore = "benchmark of 500 shows with 52 airings each"]
    fn profile_shows_response() {
        let conn = kisetsu_db::store::open_in_memory().unwrap();
        for id in 1..=500 {
            show_from_entry(&anilist_show(id, "Show"), false)
                .insert(&conn)
                .unwrap();
        }
        conn.execute_batch(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<52)
        INSERT INTO episodes(show_id, number, air_at, schedule_state, status, attempts)
        SELECT shows.id,i,'2026-09-10 10:00:00.000000','AIRED','COMPLETED',0 FROM shows,n",
        )
        .unwrap();
        let mut caches = Caches::default();
        let mut ctx = Context::new(&conn, START, &mut caches).unwrap();
        let start = std::time::Instant::now();
        let bytes = if std::env::var_os("KISETSU_BUFFER_CARDS").is_some() {
            shows(&mut ctx).unwrap().to_string().into_bytes()
        } else {
            shows_json(&mut ctx).unwrap()
        };
        eprintln!("{} bytes in {:?}", bytes.len(), start.elapsed());
    }
}
