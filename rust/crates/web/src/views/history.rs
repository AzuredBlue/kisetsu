//! The History page.

use std::collections::{BTreeSet, HashMap, HashSet};

use jiff::Timestamp;
use kisetsu_db::StoredEnum;
use kisetsu_db::schema::{Event, EventKind, Show};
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

const HISTORY_SEEN_ID_KEY: &str = "history_seen_id";

fn watermark(ctx: &Context<'_>) -> Result<(String, i64)> {
    let at = get_state(ctx.conn, HISTORY_SEEN_KEY, "")?;
    // Legacy timestamps acknowledged the entire timestamp bucket.
    let id = get_state(ctx.conn, HISTORY_SEEN_ID_KEY, "")?
        .parse()
        .unwrap_or(i64::MAX);
    Ok((at, id))
}

pub fn see_history(ctx: &Context<'_>, id: i64) -> Result<()> {
    let mut statement = ctx
        .conn
        .prepare_cached("SELECT at FROM events WHERE id = ?")?;
    let Some(at) = statement
        .query_map([id], |row| row.get::<_, String>(0))?
        .next()
        .transpose()?
    else {
        return Ok(());
    };
    let previous = watermark(ctx)?;
    if (at.as_str(), id) > (previous.0.as_str(), previous.1) {
        set_state(ctx.conn, HISTORY_SEEN_KEY, &at)?;
        set_state(ctx.conn, HISTORY_SEEN_ID_KEY, &id.to_string())?;
    }
    Ok(())
}

/// How many downloads ended, well or not, and episodes were missed since the user last saw the
/// history. The episodes of one release count once. Counting begins the first time it is asked for.
pub fn unseen(ctx: &Context<'_>) -> Result<(i64, Vec<i64>)> {
    let (seen, id) = watermark(ctx)?;
    if seen.is_empty() {
        let now = kisetsu_db::storage::format_timestamp(ctx.now);
        let last: i64 =
            ctx.conn
                .query_row("SELECT COALESCE(MAX(id), 0) FROM events", [], |row| {
                    row.get(0)
                })?;
        set_state(ctx.conn, HISTORY_SEEN_KEY, &now)?;
        set_state(ctx.conn, HISTORY_SEEN_ID_KEY, &last.to_string())?;
        return Ok((0, Vec::new()));
    }
    let mut statement = ctx.conn.prepare_cached(
        "SELECT kind, MAX(id) FROM (
           SELECT id, show_id, title, kind,
             ROW_NUMBER() OVER (PARTITION BY show_id, episode, title ORDER BY at DESC, id DESC) AS position
           FROM events WHERE (at, id) > (?, ?) AND kind IN ('DONE', 'REPLACED', 'FAILED', 'MISSED')
         ) WHERE position = 1 GROUP BY show_id, title, kind ORDER BY MAX(id) DESC",
    )?;
    let mut rows = statement.query((seen, id))?;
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
    // A fully removed season cannot have a queued download.
    events.retain(|event| event.kind != EventKind::Grabbed || event.show_title.is_none());
    // The page is newest first. A later outcome on the page already rules out a
    // queued grab, so only unresolved grabs need a search through older events.
    let mut settled = HashSet::new();
    events.retain(|event| {
        let (Some(show), Some(episode)) = (event.show_id, event.episode) else {
            return true;
        };
        if event.kind == EventKind::Grabbed {
            return !settled.contains(&(show, episode));
        }
        settled.insert((show, episode));
        true
    });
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
    let limit = usize::try_from(limit).unwrap_or(0);
    let mut events = Vec::new();
    let mut seen = HashSet::new();
    let mut offset = 0;
    while events.len() < limit {
        let mut page = Event::select(
            ctx.conn,
            &format!("WHERE likely(kind IN ({kinds})) ORDER BY at DESC, id DESC LIMIT ? OFFSET ?"),
            (limit as i64, offset),
        )?;
        let read = page.len();
        offset += read as i64;
        retain_current_grabs(ctx, &mut page)?;
        for event in page {
            if seen.insert((
                event.show_id,
                event.show_title.clone(),
                event.episode,
                event.title.clone(),
                event.kind == EventKind::Deleted,
            )) {
                events.push(event);
                if events.len() == limit {
                    break;
                }
            }
        }
        if read < limit {
            break;
        }
    }
    if events.is_empty() {
        return Ok(Value::Array(Vec::new()));
    }
    let ids = events
        .iter()
        .filter_map(|event| event.show_id)
        .collect::<BTreeSet<_>>();
    let mut shows = HashMap::new();
    if !ids.is_empty() {
        let ids = ids
            .iter()
            .map(i64::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        for show in Show::select(ctx.conn, &format!("WHERE id IN ({ids})"), [])? {
            if let Some(id) = show.id {
                let title = show.title(&ctx.settings.title_language);
                shows.insert(id, (title, show.cover_image, show.cover_color));
            }
        }
    }
    let feeds: HashMap<i64, String> = ctx
        .conn
        .prepare_cached("SELECT id, name FROM feeds")?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<std::result::Result<_, _>>()?;
    let rows: Vec<Value> = events
        .iter()
        .map(|event| {
            let show = event.show_id.and_then(|id| shows.get(&id));
            json!({
                "id": event.id,
                "at": iso(Some(event.at)),
                "kind": value_of(event.kind),
                "show_id": event.show_id,
                "show": show.map(|(title, _, _)| title).or(event.show_title.as_ref()),
                "cover": show.and_then(|(_, cover, _)| cover.as_ref()).or(event.show_cover.as_ref()),
                "cover_color": show.and_then(|(_, _, color)| color.as_ref()).or(event.show_color.as_ref()),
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
    fn a_page_fills_past_duplicates_and_acknowledges_only_what_it_saw() {
        let conn = kisetsu_db::store::open_in_memory().unwrap();
        let mut caches = Caches::default();
        let ctx = Context::new(&conn, START, &mut caches).unwrap();
        set_state(ctx.conn, HISTORY_SEEN_KEY, "2026-09-10 09:00:00").unwrap();
        for n in 1..=10 {
            conn.execute("INSERT INTO events(at,kind,episode,title,message) VALUES ('2026-09-10 10:00:00', ?, ?, ?, '')",
                (if n < 10 {"FAILED"} else {"DONE"}, n.min(2), if n == 1 {"First"} else {"Second"})).unwrap();
        }
        let page = history(&ctx, 2).unwrap();
        assert_eq!(page[1]["id"], 1);
        assert_eq!(unseen(&ctx).unwrap(), (2, vec![10]));
        conn.execute("INSERT INTO events(at,kind,episode,title,message) VALUES ('2026-09-10 10:00:00','DONE',3,'Third','')", []).unwrap();
        see_history(&ctx, page[0]["id"].as_i64().unwrap()).unwrap();
        see_history(&ctx, 1).unwrap();
        assert_eq!(unseen(&ctx).unwrap(), (1, vec![11]));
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
             (7, '2026-09-10 10:05:00', 'GRABBED', NULL, 1, 'Removed show', ''),
             (8, '2026-09-10 10:02:00', 'GRABBED', 1, 3, 'Earlier release', '');",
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
        assert_eq!(page[1]["show"], "Show");
        assert_eq!(history(&ctx, 1).unwrap(), json!([page[0]]));
        assert_eq!(history(&ctx, 0).unwrap(), json!([]));
    }
}
