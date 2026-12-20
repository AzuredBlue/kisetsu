//! The History page.

use std::collections::{BTreeSet, HashMap, HashSet};

use jiff::Timestamp;
use kisetsu_db::StoredEnum;
use kisetsu_db::schema::{Event, EventKind, Feed, Show};
use kisetsu_db::storage::Column;
use kisetsu_services::Result;
use kisetsu_services::context::{Context, get_state, set_state};
use serde_json::{Value, json};

use super::{iso, value_of};

/// The kinds of event the History page lists.
pub const HISTORY_KINDS: [EventKind; 6] = [
    EventKind::Grabbed,
    EventKind::Done,
    EventKind::Replaced,
    EventKind::Failed,
    EventKind::Missed,
    EventKind::Deleted,
];

/// When the user last saw the history, as the database keeps a time.
const HISTORY_SEEN_KEY: &str = "history_seen_at";

/// Marks every entry so far as seen.
pub fn see_history(ctx: &Context<'_>) -> Result<()> {
    let now = kisetsu_db::storage::format_timestamp(ctx.now);
    set_state(ctx.conn, HISTORY_SEEN_KEY, &now)
}

/// How many downloads ended, well or not, and episodes were missed since the user last saw the
/// history. The episodes of one release count once. Counting begins the first time it is asked for.
pub fn unseen(ctx: &Context<'_>) -> Result<(i64, Vec<i64>)> {
    let seen = get_state(ctx.conn, HISTORY_SEEN_KEY, "")?;
    if seen.is_empty() {
        see_history(ctx)?;
        return Ok((0, Vec::new()));
    }
    // Of a release that failed and then downloaded, only how it ended counts: SQLite takes the
    // kind from the row MAX(at) is on.
    let mut statement = ctx.conn.prepare_cached(
        "SELECT kind, MAX(id) FROM \
         (SELECT id, show_id, title, kind, MAX(at) FROM events \
         WHERE at > ? AND kind IN ('DONE', 'REPLACED', 'FAILED', 'MISSED') \
         GROUP BY show_id, episode, title) GROUP BY show_id, title, kind ORDER BY MAX(id) DESC",
    )?;
    let mut rows = statement.query([seen])?;
    let mut count = 0;
    let mut completed = Vec::new();
    while let Some(row) = rows.next()? {
        count += 1;
        if matches!(row.get::<_, String>(0)?.as_str(), "DONE" | "REPLACED") {
            completed.push(row.get(1)?);
        }
    }
    Ok((count, completed))
}

/// Only the last grab of an episode can still be queued. Even events outside the page,
/// like an adoption, can settle it. Check just the shows with grabs on this page.
fn retain_current_grabs(ctx: &Context<'_>, events: &mut Vec<Event>) -> Result<()> {
    let shows = events
        .iter()
        .filter(|event| event.kind == EventKind::Grabbed && event.episode.is_some())
        .filter_map(|event| event.show_id)
        .collect::<BTreeSet<_>>();
    if shows.is_empty() {
        return Ok(());
    }
    let ids = shows
        .iter()
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    let latest: HashMap<i64, Option<Timestamp>> = ctx
        .conn
        .prepare(&format!(
            "SELECT MAX(id) FILTER (WHERE kind = 'GRABBED') AS grab_id, \
             MAX(at) FILTER (WHERE kind != 'GRABBED') FROM events \
             WHERE show_id IN ({ids}) AND episode IS NOT NULL \
             GROUP BY show_id, episode HAVING grab_id IS NOT NULL"
        ))?
        .query_map([], |row| {
            Ok((row.get(0)?, Option::<Timestamp>::read(row, 1)?))
        })?
        .collect::<std::result::Result<_, _>>()?;
    events.retain(|event| {
        event.kind != EventKind::Grabbed
            || event.show_id.is_none()
            || event.episode.is_none()
            || event
                .id
                .and_then(|id| latest.get(&id))
                .is_some_and(|settled| settled.is_none_or(|at| at < event.at))
    });
    Ok(())
}

/// The newest `limit` entries: each download once, and a deletion as its own entry.
pub fn history(ctx: &Context<'_>, limit: i64) -> Result<Value> {
    let kinds = HISTORY_KINDS
        .iter()
        .map(|kind| format!("'{}'", kind.name()))
        .collect::<Vec<_>>()
        .join(", ");
    // Most events are history entries. Let SQLite walk the time index and stop at the limit.
    let mut rows = Event::select(
        ctx.conn,
        &format!("WHERE likely(kind IN ({kinds})) ORDER BY at DESC, id DESC LIMIT ?"),
        [limit.saturating_mul(3)],
    )?;
    retain_current_grabs(ctx, &mut rows)?;
    let mut seen = HashSet::new();
    let mut events = Vec::new();
    for event in rows {
        // A deletion is its own entry: the download it ends stays listed on its day.
        let key = (
            event.show_id,
            event.episode,
            event.title.clone(),
            event.kind == EventKind::Deleted,
        );
        if seen.insert(key) {
            events.push(event);
        }
    }
    events.truncate(usize::try_from(limit).unwrap_or(0));
    let shows: HashMap<i64, Show> = if events.is_empty() {
        HashMap::new()
    } else {
        let ids = events
            .iter()
            .filter_map(|event| event.show_id)
            .map(|id| id.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        Show::select(ctx.conn, &format!("WHERE id IN ({ids})"), [])?
            .into_iter()
            .filter_map(|show| show.id.map(|id| (id, show)))
            .collect()
    };
    let feeds: HashMap<i64, String> = Feed::select(ctx.conn, "", [])?
        .into_iter()
        .filter_map(|feed| feed.id.map(|id| (id, feed.name)))
        .collect();
    let language = &ctx.settings.title_language;
    let rows: Vec<Value> = events
        .iter()
        .map(|event| {
            let show = event.show_id.and_then(|id| shows.get(&id));
            json!({
                "id": event.id,
                "at": iso(Some(event.at)),
                "kind": value_of(event.kind),
                "show_id": event.show_id,
                "show": show.map(|show| show.title(language)),
                "cover": show.and_then(|show| show.cover_image.clone()),
                "cover_color": show.and_then(|show| show.cover_color.clone()),
                "episode": event.episode,
                "feed": event.feed_id.and_then(|id| feeds.get(&id)),
                "title": event.title,
                "message": event.message,
            })
        })
        .collect();
    Ok(Value::Array(rows))
}

#[cfg(test)]
mod tests {
    use super::*;
    use kisetsu_services::context::Caches;
    use kisetsu_services::fakes::{START, anilist_show};
    use kisetsu_services::shows::show_from_entry;

    #[test]
    fn unseen_counts_failures_but_only_announces_completed_releases() {
        let conn = kisetsu_db::store::open_in_memory().unwrap();
        let mut caches = Caches::default();
        let ctx = Context::new(&conn, START, &mut caches).unwrap();
        set_state(ctx.conn, HISTORY_SEEN_KEY, "2026-09-10 10:00:00").unwrap();
        conn.execute_batch(
            "INSERT INTO events(id, at, kind, episode, title, message) VALUES
             (1, '2026-09-10 09:00:00', 'DONE', 1, 'Old', ''),
             (2, '2026-09-10 10:01:00', 'FAILED', 2, 'Batch', ''),
             (3, '2026-09-10 10:02:00', 'DONE', 2, 'Batch', ''),
             (4, '2026-09-10 10:02:00', 'DONE', 3, 'Batch', ''),
             (5, '2026-09-10 10:03:00', 'REPLACED', 4, 'Upgrade', ''),
             (6, '2026-09-10 10:04:00', 'MISSED', 5, 'Miss', '');",
        )
        .unwrap();
        assert_eq!(unseen(&ctx).unwrap(), (3, vec![5, 4]));
    }

    #[test]
    fn history_keeps_only_current_grabs_and_lists_deletions_separately() {
        let conn = kisetsu_db::store::open_in_memory().unwrap();
        show_from_entry(&anilist_show(1, "Show"), false)
            .insert(&conn)
            .unwrap();
        conn.execute_batch(
            "INSERT INTO events(id, at, kind, show_id, episode, title, message) VALUES
             (1, '2026-09-10 10:00:00.000000', 'GRABBED', 1, 1, 'First', ''),
             (2, '2026-09-10 10:00:00', 'ADOPTED', 1, 1, 'Local', ''),
             (3, '2026-09-10 10:02:00', 'GRABBED', 1, 2, 'Old', ''),
             (4, '2026-09-10 10:01:00', 'GRABBED', 1, 2, 'Retry', ''),
             (5, '2026-09-10 10:03:00', 'DONE', 1, 3, 'Third', ''),
             (6, '2026-09-10 10:04:00', 'DELETED', 1, 3, 'Third', ''),
             (7, '2026-09-10 10:05:00', 'GRABBED', NULL, 1, 'Removed show', '');",
        )
        .unwrap();
        let mut caches = Caches::default();
        let ctx = Context::new(&conn, START, &mut caches).unwrap();
        let page = history(&ctx, 10).unwrap();
        let ids: Vec<_> = page
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["id"].as_i64().unwrap())
            .collect();
        assert_eq!(ids, [7, 6, 5, 4]);
    }
}
