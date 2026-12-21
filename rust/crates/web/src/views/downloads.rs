//! The downloads under way, as qBittorrent has them now.

use std::collections::BTreeMap;

use jiff::SignedDuration;
use kisetsu_clients::qbittorrent::Torrent;
use kisetsu_db::StoredEnum;
use kisetsu_db::schema::{ACTIVE_DOWNLOAD_STATES, Download, DownloadState, Episode, Feed, Show};
use kisetsu_services::Result;
use kisetsu_services::context::Context;
use kisetsu_services::downloads::is_stalled;
use serde_json::{Value, json};

use super::{bound, iso, unseen};

/// How long a finished download stays listed, so a page that asks every few seconds sees it end.
const DONE_KEEP: SignedDuration = SignedDuration::from_secs(60);

/// What the torrent is doing, in the UI's words.
fn torrent_state(ctx: &Context<'_>, torrent: &Torrent) -> &'static str {
    if torrent.finished() {
        "done"
    } else if torrent.errored() {
        "error"
    } else if torrent.checking() {
        "checking"
    } else if torrent.paused() {
        "paused"
    } else if torrent.state_starts_with("queued") {
        "queued"
    } else if torrent
        .state
        .as_bytes()
        .last_chunk::<6>()
        .is_some_and(|suffix| suffix.eq_ignore_ascii_case(b"metaDL"))
    {
        "starting"
    } else if is_stalled(torrent, ctx.now) {
        "stalled"
    } else if torrent.state.eq_ignore_ascii_case("stalledDL") {
        "waiting"
    } else {
        "downloading"
    }
}

/// Every download under way and those that ended within [`DONE_KEEP`], newest first, one entry per
/// torrent, with the number of history entries the user has not seen; and whether qBittorrent is
/// further along with one than its download says.
pub fn downloads(ctx: &mut Context<'_>) -> Result<(Value, bool)> {
    let active = ACTIVE_DOWNLOAD_STATES
        .iter()
        .map(|state| format!("'{}'", state.name()))
        .collect::<Vec<_>>()
        .join(", ");
    let since = ctx.now.saturating_sub(DONE_KEEP).unwrap_or(ctx.now);
    // A failed download that kept its hash is a torrent qBittorrent reports as errored.
    let rows = Download::select(
        ctx.conn,
        &format!(
            "WHERE state IN ({active}) OR (state = 'FAILED' AND info_hash IS NOT NULL) \
             OR (state = 'DONE' AND completed_at >= ?) ORDER BY id"
        ),
        [bound(since)],
    )?;
    let (unseen, completed) = unseen(ctx)?;
    if rows.is_empty() {
        return Ok((
            json!({"items": [], "unseen": unseen, "unseen_completed": completed}),
            false,
        ));
    }
    let answers = ctx.qbit()?.sync(false).is_ok();
    let mut groups: BTreeMap<String, Vec<Download>> = BTreeMap::new();
    for row in rows {
        // The episodes of a batch share a torrent, which has no hash until qBittorrent shows it.
        let key = row.info_hash.clone().or_else(|| row.torrent_url.clone());
        let key = key.unwrap_or_else(|| format!("#{}", row.id.unwrap_or_default()));
        groups.entry(key).or_default().push(row);
    }
    let mut items = Vec::with_capacity(groups.len());
    let mut unsettled = false;
    for rows in groups.into_values() {
        let first = &rows[0];
        let torrent = match &first.info_hash {
            Some(hash) => ctx.qbit()?.torrents().get(hash).cloned(),
            None => None,
        };
        let state = match (&torrent, first.state) {
            (_, DownloadState::Done) => "done",
            (None, DownloadState::RetryWait) => "retrying",
            // What was last known of the torrent is all there is.
            (_, _) if !answers => "offline",
            (Some(torrent), _) => torrent_state(ctx, torrent),
            (None, DownloadState::Failed) => continue,
            (None, _) => "starting",
        };
        unsettled |= match state {
            "done" => first.state != DownloadState::Done,
            "error" => first.state != DownloadState::Failed,
            _ => false,
        };
        let mut episodes = Vec::with_capacity(rows.len());
        let mut show = None;
        for row in &rows {
            let Some(episode) = Episode::find(ctx.conn, "WHERE id = ?", [row.episode_id])? else {
                continue;
            };
            if show.is_none() {
                show = Show::find(ctx.conn, "WHERE id = ?", [episode.show_id])?;
            }
            episodes.push(episode.number);
        }
        let Some(show) = show else { continue };
        episodes.sort_unstable();
        let feed = Feed::find(ctx.conn, "WHERE id = ?", [first.feed_id])?;
        let torrent = torrent.as_ref();
        items.push((
            first.id,
            json!({
                "id": first.id,
                "state": state,
                "show_id": show.id,
                "show": show.title(&ctx.settings.title_language),
                "cover": show.cover_image,
                "cover_color": show.cover_color,
                "episodes": episodes,
                "feed": feed.map(|feed| feed.name),
                "title": first.title,
                "message": first.last_error,
                "replacing": first.supersedes_id.is_some(),
                "at": iso(Some(first.created_at)),
                "progress": if state == "done" { Some(1.0) } else { torrent.map(|torrent| torrent.progress) },
                "size": torrent.map(|torrent| torrent.size),
                "speed": torrent.map(|torrent| torrent.speed),
                "eta": torrent.and_then(|torrent| torrent.eta),
            }),
        ));
    }
    items.sort_by_key(|(id, _)| std::cmp::Reverse(*id));
    let items: Vec<Value> = items.into_iter().map(|(_, item)| item).collect();
    Ok((
        json!({"items": items, "unseen": unseen, "unseen_completed": completed}),
        unsettled,
    ))
}
