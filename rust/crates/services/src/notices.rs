//! Notifications, on the desktop and to the service the user chose: finished downloads and what
//! needs the user's eye.

use std::collections::{HashMap, HashSet};

use jiff::{SignedDuration, Timestamp};
use kisetsu_clients::push::{Kind, Message, Target};
use kisetsu_db::schema::{Download, Episode, Feed, Show};
use kisetsu_domain::schedule::WEEK;

use crate::context::{Context, get_state, set_state};
use crate::error::Result;
use crate::push;

/// A feed is announced once it has failed for this long: most failures pass by themselves.
const FEED_FAILING_AFTER: SignedDuration = SignedDuration::from_hours(1);
/// A torrent is announced once it was seen stalled for this long. After the computer was off or
/// asleep every unfinished torrent looks stalled until it gets going again.
const STALLED_FOR: SignedDuration = SignedDuration::from_hours(1);
/// The info hashes of the stalled torrents already announced, as a JSON list.
const STALLED_TOLD_KEY: &str = "stalled_told";
const SEE_WHY: &str = "Open Kisetsu to see why.";

/// The service to send to. A sandbox sends nothing: it can run on a copy of the real database.
fn service(ctx: &Context<'_>) -> Result<Option<Target>> {
    if ctx.qbit.as_deref().is_some_and(|qbit| qbit.pretends()) {
        return Ok(None);
    }
    push::target(ctx.conn)
}

fn send(ctx: &Context<'_>, message: Message) -> Result<()> {
    let Some(notifier) = ctx.notifier else {
        return Ok(());
    };
    if ctx.settings.desktop_notifications {
        notifier.notify(
            &message.heading(),
            &message.text(),
            message.image.as_deref(),
        );
    }
    if let Some(target) = service(ctx)? {
        notifier.push(target, message);
    }
    Ok(())
}

/// A message about episodes of a show.
fn about(ctx: &Context<'_>, show: &Show, kind: Kind, episode: String, status: &str) -> Message {
    Message {
        kind,
        title: show.title(&ctx.settings.title_language),
        episode: Some(episode),
        status: status.to_owned(),
        note: None,
        release: None,
        image: show.cover_image.clone(),
        banner: show.banner_image.clone(),
    }
}

/// An episode finished downloading. `replaced` is the finished release it took the place of.
pub fn done(
    ctx: &mut Context<'_>,
    show: &Show,
    dl: &Download,
    episode: &Episode,
    replaced: Option<&Download>,
) -> Result<()> {
    // One torrent is one notification, however many episodes finish with it.
    if dl.batch
        && !ctx
            .caches
            .announced_batches
            .insert(dl.info_hash.clone().unwrap_or_default())
    {
        return Ok(());
    }
    let episode = episode_or_batch(dl, episode);
    let mut message = about(ctx, show, Kind::Done, episode, "Download finished");
    message.release = Some(dl.title.clone());
    // Only some episodes of a batch may have had a release before.
    if let Some(old) = replaced.filter(|old| !dl.batch && old.title != dl.title) {
        message.status = "Release replaced".to_owned();
        message.note = Some(format!("Previous release: {}", old.title));
    }
    send(ctx, message)
}

/// Announces a problem of a show, unless Attention leaves the show out too.
fn send_for(ctx: &Context<'_>, show: &Show, message: Message) -> Result<()> {
    if show.paused || show.completed {
        return Ok(());
    }
    send(ctx, message)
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
    announce_failure(ctx, dl, episode, "Download failed", SEE_WHY)
}

/// A replacement failed, and the episode still has the release it had.
pub fn replacement_failed(ctx: &mut Context<'_>, dl: &Download, episode: &Episode) -> Result<()> {
    let note = format!("The previous release was kept. {SEE_WHY}");
    announce_failure(ctx, dl, episode, "Replacement failed", &note)
}

fn announce_failure(
    ctx: &mut Context<'_>,
    dl: &Download,
    episode: &Episode,
    status: &str,
    note: &str,
) -> Result<()> {
    if !ctx.caches.announced_failures.insert(dl.title.clone()) {
        return Ok(());
    }
    if let Some(show) = Show::find(ctx.conn, "WHERE id = ?", [episode.show_id])? {
        let episode = episode_or_batch(dl, episode);
        let mut message = about(ctx, &show, Kind::Failed, episode, status);
        message.note = Some(note.to_owned());
        message.release = Some(dl.title.clone());
        send_for(ctx, &show, message)?;
    }
    Ok(())
}

/// Episodes just marked as missed. Only those that aired within a week are announced: a show that
/// was just added can miss a whole season.
pub fn missed(ctx: &Context<'_>, show: &Show, episodes: &[Episode]) -> Result<()> {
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
        0 => return Ok(()),
        1 => "Episode",
        _ => "Episodes",
    };
    let episode = format!("{label} {}", recent.join(", "));
    let message = about(ctx, show, Kind::Warning, episode, "Not found in any feed");
    send_for(ctx, show, message)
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
    if found.is_empty()
        || ctx.notifier.is_none()
        || (!ctx.settings.desktop_notifications && service(ctx)?.is_none())
    {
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
            if show.paused || show.completed {
                continue;
            }
            let episode = episode_or_batch(&dl, &episode);
            let mut message = about(ctx, &show, Kind::Warning, episode, "Download stalled");
            message.note = Some("Nothing received for hours.".to_owned());
            message.release = Some(dl.title.clone());
            send(ctx, message)?;
            kept.push(hash);
        }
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
    if ctx.now.duration_since(since) < FEED_FAILING_AFTER
        || ctx.notifier.is_none()
        || (!ctx.settings.desktop_notifications && service(ctx)?.is_none())
    {
        return Ok(());
    }
    let key = format!("feed_told:{id}");
    let failure = since.to_string();
    if get_state(ctx.conn, &key, "")? != failure {
        send(
            ctx,
            Message {
                kind: Kind::Warning,
                title: format!("Feed {}", feed.name),
                episode: None,
                status: "Kisetsu can't read this feed".to_owned(),
                note: Some(SEE_WHY.to_owned()),
                release: None,
                image: None,
                banner: None,
            },
        )?;
        set_state(ctx.conn, &key, &failure)?;
    }
    Ok(())
}

pub fn backup_failed(ctx: &Context<'_>, error: &str) -> Result<()> {
    send(
        ctx,
        Message {
            kind: Kind::Failed,
            title: "Automatic backup".to_owned(),
            episode: None,
            status: "Backup failed".to_owned(),
            note: Some(error.to_owned()),
            release: None,
            image: None,
            banner: None,
        },
    )
}
