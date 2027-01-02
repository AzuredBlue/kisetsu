//! The totals the header and the nav badges need.

use std::collections::{BTreeMap, HashSet};

use jiff::SignedDuration;
use kisetsu_db::StoredEnum;
use kisetsu_db::schema::{DownloadState, FeedState, Show};
use kisetsu_db::storage::Column;
use kisetsu_domain::status::fixed_status;
use kisetsu_services::Result;
use kisetsu_services::context::Context;
use kisetsu_services::facts::facts_for;
use serde_json::{Value, json};

use super::shows::{SHOW_BATCH, library_filter, standing};
use super::{all_paused, bound, status_value};

/// An add that qBittorrent still hasn't shown after this long means qBittorrent is not picking
/// up new torrents.
const STUCK_ADD_AFTER: SignedDuration = SignedDuration::from_hours(1);

/// Episodes whose add qBittorrent seems to be ignoring, from the database alone (a read cannot
/// reach qBittorrent).
///
/// Either an add that is still ADDING or RETRY_WAIT after [`STUCK_ADD_AFTER`], or a give-up after
/// repeated attempts whose episode is waiting to be tried again and has not been supplied since.
/// A replacement that gave up after 48 hours is a slow torrent, not a lost add, so it does not
/// count. Paused and completed shows are left out.
pub fn stuck_adds(ctx: &Context<'_>) -> Result<i64> {
    let live = "shows.paused = 0 AND shows.completed = 0";
    let mut stuck: HashSet<i64> = HashSet::new();
    let waiting_since = bound(ctx.now.checked_sub(STUCK_ADD_AFTER).unwrap_or(ctx.now));
    let waiting = format!(
        "SELECT downloads.episode_id FROM downloads \
         JOIN episodes ON episodes.id = downloads.episode_id \
         JOIN shows ON shows.id = episodes.show_id \
         WHERE downloads.state IN ('{}', '{}') AND downloads.created_at < ? \
         AND episodes.status != 'COMPLETED' AND {live}",
        DownloadState::Adding.name(),
        DownloadState::RetryWait.name()
    );
    let gave_up = format!(
        "SELECT downloads.episode_id FROM downloads \
         JOIN episodes ON episodes.id = downloads.episode_id \
         JOIN shows ON shows.id = episodes.show_id \
         WHERE downloads.state = 'CANCELED' AND downloads.end_reason = 'ADD_GAVE_UP' \
         AND episodes.retry_after > ? \
         AND episodes.status NOT IN ('COMPLETED', 'SKIPPED') AND {live}"
    );
    for (sql, at) in [(waiting, waiting_since), (gave_up, bound(ctx.now))] {
        let mut statement = ctx.conn.prepare_cached(&sql)?;
        let rows = statement.query_map([at], |row| row.get::<_, i64>(0))?;
        for row in rows {
            stuck.insert(row?);
        }
    }
    Ok(i64::try_from(stuck.len()).unwrap_or(i64::MAX))
}

/// The header's totals.
pub fn counts(ctx: &mut Context<'_>) -> Result<Value> {
    // Only decode titles, artwork, paths and dates for shows that need episode rules.
    let mut by_status: BTreeMap<&str, i64> = BTreeMap::new();
    let mut show_count = 0;
    let mut dynamic = Vec::new();
    let sql = format!(
        "SELECT {} FROM shows {}",
        Show::COLUMNS,
        library_filter(ctx)
    );
    let mut shows = ctx.conn.prepare_cached(&sql)?;
    let paused = shows.column_index("paused")?;
    let completed = shows.column_index("completed")?;
    let feed_state = shows.column_index("feed_state")?;
    let mut rows = shows.query([])?;
    while let Some(row) = rows.next()? {
        show_count += 1;
        let locked = FeedState::read(row, feed_state)? == FeedState::Locked;
        if let Some(status) = fixed_status(row.get(paused)?, row.get(completed)?, locked) {
            *by_status.entry(status_value(status)).or_default() += 1;
        } else {
            dynamic.push(Show::from_row(row)?);
        }
    }
    for batch in dynamic.chunks(SHOW_BATCH) {
        for (show, facts) in batch.iter().zip(facts_for(ctx, batch)?) {
            let status = status_value(standing(ctx, show, &facts));
            *by_status.entry(status).or_default() += 1;
        }
    }
    // The status index covers this query, including episodes of the shows skipped above.
    let failed: i64 = ctx.conn.query_row(
        "SELECT COUNT(*) FROM episodes WHERE status = 'FAILED'",
        [],
        |row| row.get(0),
    )?;
    let mut feeds = ctx
        .conn
        .prepare_cached("SELECT name, failing_since IS NOT NULL FROM feeds ORDER BY id")?;
    let mut rows = feeds.query([])?;
    let mut feed_count = 0;
    let mut failing = Vec::<String>::new();
    while let Some(row) = rows.next()? {
        feed_count += 1;
        if row.get(1)? {
            failing.push(row.get(0)?);
        }
    }
    Ok(json!({
        "shows": show_count,
        "feeds": feed_count,
        "by_status": by_status,
        "episodes": {"failed": failed},
        "failing_feeds": failing,
        "all_paused": all_paused(ctx)?,
        "stuck_adds": stuck_adds(ctx)?,
    }))
}
