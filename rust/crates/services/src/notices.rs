//! Desktop notifications about what needs the user's eye. A finished download is announced where
//! it finishes, in `downloads`.

use std::collections::{HashMap, HashSet};

use jiff::{SignedDuration, Timestamp};
use kisetsu_db::schema::{Download, Episode, Feed, Show};
use kisetsu_domain::schedule::WEEK;

use crate::context::{Context, get_state, set_state};
use crate::error::Result;

/// A feed is announced once it has failed for this long: most failures pass by themselves.
const FEED_FAILING_AFTER: SignedDuration = SignedDuration::from_hours(1);
/// A torrent is announced once it was seen stalled for this long. After the computer was off or
/// asleep every unfinished torrent looks stalled until it gets going again.
const STALLED_FOR: SignedDuration = SignedDuration::from_hours(1);
/// The info hashes of the stalled torrents already announced, as a JSON list.
const STALLED_TOLD_KEY: &str = "stalled_told";

fn send(ctx: &Context<'_>, title: &str, body: &str, cover: Option<&str>) {
    if let Some(notifier) = ctx.notifier.filter(|_| ctx.settings.desktop_notifications) {
        notifier.notify(title, body, cover);
    }
}

/// Announces a problem of a show, unless Attention leaves the show out too.
fn send_for(ctx: &Context<'_>, show: &Show, what: &str, body: &str) {
    if !show.paused && !show.completed {
        let name = show.title(&ctx.settings.title_language);
        send(
            ctx,
            &format!("{name} - {what}"),
            body,
            show.cover_image.as_deref(),
        );
    }
}

fn episode_or_batch(dl: &Download, episode: &Episode) -> String {
    if dl.batch {
        "Batch".to_owned()
    } else {
        format!("Episode {}", episode.number)
    }
}

/// An episode is left without a release. A batch fails once for each of its episodes, in one
/// settle pass, and is announced once.
pub fn failed(ctx: &mut Context<'_>, dl: &Download, episode: &Episode) -> Result<()> {
    if !ctx.caches.announced_failures.insert(dl.title.clone()) {
        return Ok(());
    }
    if let Some(show) = Show::find(ctx.conn, "WHERE id = ?", [episode.show_id])? {
        send_for(
            ctx,
            &show,
            &episode_or_batch(dl, episode),
            "Download failed. Open Kisetsu to see why.",
        );
    }
    Ok(())
}

/// Episodes just marked as missed. Only those that aired within a week are announced: a show that
/// was just added can miss a whole season.
pub fn missed(ctx: &Context<'_>, show: &Show, episodes: &[Episode]) {
    let recent: Vec<String> = episodes
        .iter()
        .filter(|episode| {
            episode
                .air_at
                .is_some_and(|aired| ctx.now.duration_since(aired) <= WEEK)
        })
        .map(|episode| episode.number.to_string())
        .collect();
    let label = match recent.len() {
        0 => return,
        1 => "Episode",
        _ => "Episodes",
    };
    send_for(
        ctx,
        show,
        &format!("{label} {}", recent.join(", ")),
        "Not found in any feed",
    );
}

/// Announces the torrents that stay stalled, each once, even across restarts.
pub fn stalled(ctx: &mut Context<'_>, ids: &HashSet<i64>) -> Result<()> {
    let mut found: HashMap<String, Download> = HashMap::new();
    for id in ids {
        if let Some(dl) = Download::find(ctx.conn, "WHERE id = ?", [id])?
            && let Some(hash) = dl.info_hash.clone()
        {
            found.insert(hash, dl);
        }
    }
    let now = ctx.now;
    let since = &mut ctx.caches.stalled_since;
    since.retain(|hash, _| found.contains_key(hash));
    found.retain(|hash, _| {
        let first: Timestamp = *since.entry(hash.clone()).or_insert(now);
        now.duration_since(first) >= STALLED_FOR
    });
    if found.is_empty() || ctx.notifier.is_none() || !ctx.settings.desktop_notifications {
        return Ok(());
    }
    let mut told: Vec<String> =
        serde_json::from_str(&get_state(ctx.conn, STALLED_TOLD_KEY, "[]")?).unwrap_or_default();
    found.retain(|hash, _| !told.contains(hash));
    if found.is_empty() {
        return Ok(());
    }
    // Those that finished or are gone need not be remembered.
    let mut unfinished = ctx.conn.prepare_cached(
        "SELECT 1 FROM downloads WHERE info_hash = ? AND state IN ('VERIFYING', 'DOWNLOADING')",
    )?;
    let mut kept = Vec::new();
    for hash in told.drain(..) {
        if unfinished.exists([&hash])? {
            kept.push(hash);
        }
    }
    for (hash, dl) in found {
        if let Some(episode) = Episode::find(ctx.conn, "WHERE id = ?", [dl.episode_id])?
            && let Some(show) = Show::find(ctx.conn, "WHERE id = ?", [episode.show_id])?
        {
            send_for(
                ctx,
                &show,
                &episode_or_batch(&dl, &episode),
                "Download stalled: nothing received for hours",
            );
        }
        kept.push(hash);
    }
    set_state(
        ctx.conn,
        STALLED_TOLD_KEY,
        &serde_json::json!(kept).to_string(),
    )
}

/// Announces a feed that keeps failing, once until it can be read again.
pub fn feed_failing(ctx: &Context<'_>, feed: &Feed) -> Result<()> {
    let (Some(id), Some(since)) = (feed.id, feed.failing_since) else {
        return Ok(());
    };
    if ctx.now.duration_since(since) < FEED_FAILING_AFTER {
        return Ok(());
    }
    let key = format!("feed_told:{id}");
    let failure = since.to_string();
    if get_state(ctx.conn, &key, "")? != failure {
        send(
            ctx,
            &format!("Feed {}", feed.name),
            "Kisetsu can't read this feed. Open Kisetsu to see why.",
            None,
        );
        set_state(ctx.conn, &key, &failure)?;
    }
    Ok(())
}

pub fn backup_failed(ctx: &Context<'_>, error: &str) {
    send(ctx, "Automatic backup failed", error, None);
}
