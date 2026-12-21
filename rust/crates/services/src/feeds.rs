//! The feed list and which feed each show downloads from.
//!
//! This module is the only writer of a show's feed state. A lock is set only from evidence that
//! a real release came from the feed; an assignment is a guess and never becomes the lock.

use std::collections::HashSet;

use jiff::{SignedDuration, Timestamp};
use kisetsu_db::StoredEnum;
use kisetsu_db::schema::{
    ACTIVE_DOWNLOAD_STATES, Download, DownloadState, EventKind, Feed, FeedItem, FeedState,
    OffsetSource, Show,
};
use kisetsu_domain::schedule::premiere_out_of_reach;

use crate::adoption;
use crate::context::Context;
use crate::error::{Error, Result};
use crate::events::{self, Subject};
use crate::facts::facts_for;
use crate::library;
use crate::profiles::Listing;

/// A release only a later profile rule takes waits this long for one of an earlier rule.
pub const CANDIDATE_GRACE: SignedDuration = SignedDuration::from_secs(300);

/// What proved that a show's releases really come from a feed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Evidence {
    /// A release was grabbed from the feed.
    Grab,
    /// A torrent the show already had is named by exactly one feed's items.
    AdoptedUnique,
    /// The files already saved for the show are named by exactly one feed's items.
    SavedFilesUnique,
}

impl Evidence {
    fn label(self) -> &'static str {
        match self {
            Self::Grab => "grab",
            Self::AdoptedUnique => "adopted unique",
            Self::SavedFilesUnique => "saved files unique",
        }
    }
}

/// A feed that carries a release for a show, and when that release was published.
#[derive(Debug, Clone, PartialEq)]
pub struct Carrier {
    pub feed: Feed,
    pub published_at: Option<Timestamp>,
}

/// The id of a feed read from the database.
pub fn feed_id(feed: &Feed) -> i64 {
    feed.id.unwrap_or_default()
}

pub fn feed_by_id(ctx: &Context<'_>, id: Option<i64>) -> Result<Option<Feed>> {
    match id {
        Some(id) => Ok(Feed::find(ctx.conn, "WHERE id = ?", [id])?),
        None => Ok(None),
    }
}

/// The feeds in the order they were added.
pub fn ranked(ctx: &Context<'_>) -> Result<Vec<Feed>> {
    Ok(Feed::select(ctx.conn, "ORDER BY priority, id", [])?)
}

/// Adds a feed at the end; a URL that is already listed is returned as it is.
pub fn add_feed(
    ctx: &mut Context<'_>,
    name: &str,
    url: &str,
    qbit_path: Option<&str>,
) -> Result<Feed> {
    if let Some(existing) = Feed::find(ctx.conn, "WHERE url = ?", [url])? {
        return Ok(existing);
    }
    let last = ranked(ctx)?.last().map_or(0, |feed| feed.priority);
    let mut feed = Feed {
        id: None,
        name: name.to_owned(),
        url: url.to_owned(),
        priority: last + 1,
        qbit_path: qbit_path.map(str::to_owned),
        last_fetch_at: None,
        last_ok_at: None,
        failing_since: None,
        last_error: None,
    };
    feed.id = Some(feed.insert(ctx.conn)?);
    ctx.emit(&["feeds"]);
    Ok(feed)
}

/// Renames a feed or points it at another URL. Items already stored from the old URL stay.
pub fn edit_feed(
    ctx: &mut Context<'_>,
    feed: &mut Feed,
    name: Option<&str>,
    url: Option<&str>,
) -> Result<()> {
    if let Some(url) = url.filter(|url| *url != feed.url) {
        crate::profiles::protect_feed(ctx, feed_id(feed))?;
        if let Some(clash) = Feed::find(ctx.conn, "WHERE url = ? AND id != ?", (url, feed.id))? {
            return Err(Error::FeedUrlTaken { name: clash.name });
        }
        // Old listings remain in history, but the new source did not vouch for them.
        ctx.conn.execute(
            "UPDATE feed_items SET trusted=0 WHERE feed_id=? AND trusted=1",
            [feed.id],
        )?;
        feed.url = url.to_owned();
        feed.failing_since = None;
        feed.last_error = None;
        // Not read at its new address yet, so the next pass reads it.
        feed.last_fetch_at = None;
        feed.last_ok_at = None;
        ctx.caches.read_windows.remove(&feed_id(feed));
    }
    if let Some(name) = name.filter(|name| *name != feed.name) {
        feed.name = name.to_owned();
    }
    feed.update(ctx.conn)?;
    ctx.emit(&["feeds"]);
    Ok(())
}

/// The last part of a path in qBittorrent's RSS tree.
fn leaf(path: &str) -> &str {
    let after_backslash = path.rsplit('\\').next().unwrap_or(path);
    after_backslash
        .rsplit('/')
        .next()
        .unwrap_or(after_backslash)
}

/// Adds the feeds in qBittorrent's RSS tree that Kisetsu does not list yet; returns the new ones.
pub fn import_from_qbit(ctx: &mut Context<'_>) -> Result<Vec<Feed>> {
    let mut known: HashSet<String> = ranked(ctx)?.into_iter().map(|feed| feed.url).collect();
    let mut added = Vec::new();
    for item in ctx.qbit()?.rss_feeds()? {
        if item.url.is_empty() || !known.insert(item.url.clone()) {
            continue;
        }
        added.push(add_feed(
            ctx,
            leaf(&item.path),
            &item.url,
            Some(&item.path),
        )?);
    }
    Ok(added)
}

/// Removes a feed. Shows that were using it go back to discovery; returns how many.
pub fn forget_feed(ctx: &mut Context<'_>, feed: &Feed) -> Result<usize> {
    crate::profiles::protect_feed(ctx, feed_id(feed))?;
    let shows = Show::select(ctx.conn, "WHERE feed_id = ? ORDER BY id", [feed.id])?;
    for mut show in shows.iter().cloned() {
        clear(ctx, &mut show)?;
        show.update(ctx.conn)?;
    }
    ctx.conn
        .execute("DELETE FROM episode_offsets WHERE feed_id = ?", [feed.id])?;
    if let Some(known) = ctx.caches.known_items.as_mut() {
        known.retain(|(feed_of_item, _)| Some(*feed_of_item) != feed.id);
    }
    ctx.caches.read_windows.remove(&feed_id(feed));
    ctx.conn
        .execute("DELETE FROM feeds WHERE id = ?", [feed.id])?;
    ctx.emit(&["feeds", "shows"]);
    Ok(shows.len())
}

fn clear(ctx: &Context<'_>, show: &mut Show) -> Result<()> {
    forget_rule(ctx, show)?;
    show.feed_id = None;
    show.feed_state = FeedState::None;
    show.candidate_since = None;
    show.learned_name = None;
    show.learned_group = None;
    Ok(())
}

/// Deletes the offsets of the show from the given sources, of one feed or of every feed.
fn drop_offsets(
    ctx: &Context<'_>,
    show: &Show,
    feed_id: Option<i64>,
    sources: &[OffsetSource],
) -> Result<()> {
    let sources = sources
        .iter()
        .map(|source| format!("'{}'", source.name()))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!("DELETE FROM episode_offsets WHERE show_id = ? AND source IN ({sources})");
    match feed_id {
        Some(feed_id) => ctx
            .conn
            .execute(&format!("{sql} AND feed_id = ?"), (show.id, feed_id))?,
        None => ctx.conn.execute(&sql, [show.id])?,
    };
    Ok(())
}

/// Whether the show may take the release `best` carries now; takes its feed when it may.
///
/// A release of the profile's first choice is taken at once. Any other waits out the grace
/// period, counted from when it was published, in case an earlier rule's release still arrives.
pub(crate) fn choose(
    ctx: &mut Context<'_>,
    show: &mut Show,
    best: &Carrier,
    first_choice: bool,
) -> Result<bool> {
    // A show that already has its feed keeps it while it waits for a better rule there.
    let settled = show.feed_is_fixed()
        || (show.feed_state == FeedState::Assigned && show.feed_id == best.feed.id);
    if !first_choice {
        let since = show
            .candidate_since
            .filter(|_| show.feed_id == best.feed.id)
            .unwrap_or_else(|| best.published_at.unwrap_or(ctx.now));
        if grace_over(since) > ctx.now {
            let mut waiting = show.clone();
            waiting.candidate_since = Some(since);
            if !settled {
                waiting.feed_id = best.feed.id;
                waiting.feed_state = FeedState::Candidate;
            }
            if waiting != *show {
                *show = waiting;
                show.update(ctx.conn)?;
                ctx.emit(&["shows"]);
            }
            return Ok(false);
        }
    }
    stop_waiting(ctx, show)?;
    if !settled {
        set_assigned(ctx, show, &best.feed)?;
    }
    Ok(true)
}

/// Ends the wait for an earlier rule's release: one is taken, or none is left to take.
pub(crate) fn stop_waiting(ctx: &mut Context<'_>, show: &mut Show) -> Result<()> {
    if show.candidate_since.is_none() && show.feed_state != FeedState::Candidate {
        return Ok(());
    }
    show.candidate_since = None;
    if show.feed_state == FeedState::Candidate {
        show.feed_id = None;
        show.feed_state = FeedState::None;
    }
    show.update(ctx.conn)?;
    ctx.emit(&["shows"]);
    Ok(())
}

fn grace_over(since: Timestamp) -> Timestamp {
    since.checked_add(CANDIDATE_GRACE).unwrap_or(Timestamp::MAX)
}

/// When the first show waiting for an earlier rule may take what it has, for the scheduler's
/// timer.
pub fn next_candidate_due(ctx: &Context<'_>) -> Result<Option<Timestamp>> {
    let waiting = Show::select(
        ctx.conn,
        "WHERE candidate_since IS NOT NULL AND paused = 0 AND completed = 0",
        [],
    )?;
    Ok(waiting
        .iter()
        .filter_map(|show| show.candidate_since.map(grace_over))
        .min())
}

/// Makes a feed the show's guess: it downloads from it, but an assignment is not the lock.
pub fn set_assigned(ctx: &mut Context<'_>, show: &mut Show, feed: &Feed) -> Result<()> {
    if show.feed_state == FeedState::Assigned && show.feed_id == feed.id {
        return Ok(());
    }
    show.feed_id = feed.id;
    show.feed_state = FeedState::Assigned;
    show.candidate_since = None;
    show.update(ctx.conn)?;
    ctx.emit(&["shows"]);
    Ok(())
}

/// Makes a feed the show's only source because a real release came from it.
///
/// A show pinned or locked to another feed is not moved; returns whether the lock was set.
pub fn lock(
    ctx: &mut Context<'_>,
    show: &mut Show,
    feed: &Feed,
    evidence: Evidence,
    learned_name: Option<&str>,
    learned_group: Option<&str>,
) -> Result<bool> {
    if show.feed_is_fixed() && show.feed_id != feed.id {
        return Ok(false);
    }
    let mut changed = false;
    if !(show.feed_state == FeedState::Locked && show.feed_id == feed.id) {
        show.feed_id = feed.id;
        show.feed_state = FeedState::Locked;
        show.candidate_since = None;
        changed = true;
    }
    changed |= learn(&mut show.learned_name, learned_name);
    changed |= learn(&mut show.learned_group, learned_group);
    if changed {
        show.update(ctx.conn)?;
        ctx.emit(&["shows"]);
        events::record(
            ctx,
            EventKind::Feed,
            &format!("Locked to '{}' ({}).", feed.name, evidence.label()),
            Subject {
                show_id: show.id,
                feed_id: feed.id,
                ..Subject::default()
            },
        )?;
    }
    Ok(changed)
}

/// Locks to the feed of a listing the user already has, with the rule that takes it. A listing the
/// show's profile, or the rule it already keeps on that feed, would not take says nothing of where
/// its next episodes should come from.
pub fn lock_listing(
    ctx: &mut Context<'_>,
    show: &mut Show,
    feed: &Feed,
    item: &FeedItem,
    evidence: Evidence,
) -> Result<bool> {
    let profile = crate::profiles::for_show(ctx, show.id)?;
    let kept = locked_rule(ctx, show, feed)?;
    let Some(rank) = profile.rank(item.into(), ctx.settings.min_resolution, kept) else {
        return Ok(false);
    };
    lock(
        ctx,
        show,
        feed,
        evidence,
        item.parsed_title.as_deref(),
        item.release_group.as_deref(),
    )?;
    if show.feed_id == feed.id {
        remember_rule(ctx, show, feed.id, rank)?;
    }
    Ok(true)
}

/// The user picks the feed. A show locked to another one has to be released first.
pub fn pin(ctx: &mut Context<'_>, show: &mut Show, feed: &Feed) -> Result<()> {
    if show.feed_state == FeedState::Locked {
        return if show.feed_id == feed.id {
            Ok(())
        } else {
            Err(Error::FeedLocked {
                title: show.title("english"),
            })
        };
    }
    show.feed_id = feed.id;
    show.feed_state = FeedState::Pinned;
    show.candidate_since = None;
    show.update(ctx.conn)?;
    ctx.emit(&["shows"]);
    Ok(())
}

/// Back to automatic discovery: clears a pin or a lock and what the lock taught.
pub fn release(ctx: &mut Context<'_>, show: &mut Show) -> Result<()> {
    drop_offsets(
        ctx,
        show,
        None,
        &[OffsetSource::Inferred, OffsetSource::Confirmed],
    )?;
    clear(ctx, show)?;
    show.update(ctx.conn)?;
    ctx.emit(&["shows"]);
    Ok(())
}

/// Drops the lock on a feed once nothing downloaded from it is left (every such grab was
/// canceled).
///
/// Returns whether anything was released. A pin stays, and so do offsets the user set.
pub fn unwind_unproven(
    ctx: &mut Context<'_>,
    show: &mut Show,
    feed_id: Option<i64>,
) -> Result<bool> {
    let (Some(feed_id), Some(show_id)) = (feed_id, show.id) else {
        return Ok(false);
    };
    let states = ACTIVE_DOWNLOAD_STATES
        .iter()
        .chain(&[DownloadState::Done, DownloadState::Superseded])
        .map(|state| format!("'{}'", state.name()))
        .collect::<Vec<_>>()
        .join(", ");
    // One feed carries many groups: with a rule locked, only that group's downloads prove it.
    let group = locked_group(ctx, show)?;
    let holder = ctx
        .conn
        .prepare_cached(&format!(
            "SELECT downloads.id FROM downloads \
             JOIN episodes ON episodes.id = downloads.episode_id \
             WHERE episodes.show_id = ?1 AND downloads.feed_id = ?2 AND downloads.state IN ({states}) \
             AND (?3 IS NULL OR downloads.release_group IS NULL \
                  OR downloads.release_group = ?3 COLLATE NOCASE) \
             LIMIT 1"
        ))?
        .exists((show_id, feed_id, &group))?;
    if holder {
        return Ok(false);
    }
    let locked_here = show.feed_state == FeedState::Locked && show.feed_id == Some(feed_id);
    if locked_here && saved_files_prove(ctx, show, feed_id)? {
        // The files on disk still came from this feed: that evidence did not go away with the canceled grab.
        return Ok(false);
    }
    drop_offsets(
        ctx,
        show,
        Some(feed_id),
        &[OffsetSource::Inferred, OffsetSource::Confirmed],
    )?;
    if locked_here {
        clear(ctx, show)?;
        show.update(ctx.conn)?;
        ctx.emit(&["shows"]);
        return Ok(true);
    }
    Ok(false)
}

/// Whether the show's saved files point to this one feed, the evidence a saved-files lock rests on.
fn saved_files_prove(ctx: &Context<'_>, show: &Show, feed_id: i64) -> Result<bool> {
    let names = library::saved_release_names(show, &ctx.settings);
    if names.is_empty() {
        return Ok(false);
    }
    let group = locked_group(ctx, show)?;
    let found = adoption::feed_from_saved_files(ctx, show, &names, &[])?;
    Ok(found.is_some_and(|found| {
        found.feed.id == Some(feed_id)
            && match (&group, &found.item.release_group) {
                (Some(locked), Some(saved)) => locked.eq_ignore_ascii_case(saved),
                _ => true,
            }
    }))
}

/// The release group a show is locked to, when it is locked to a rule.
fn locked_group(ctx: &Context<'_>, show: &Show) -> Result<Option<String>> {
    let ruled = ctx
        .conn
        .prepare_cached("SELECT 1 FROM release_locks WHERE show_id = ?")?
        .exists([show.id])?;
    Ok(show.learned_group.clone().filter(|_| ruled))
}

/// Puts back to discovery the shows matched before they started airing.
///
/// Such a match is an earlier season's release. A show that is locked, pinned or has a download
/// is left alone.
pub fn unwind_unreleased(ctx: &mut Context<'_>) -> Result<Vec<Show>> {
    let candidates = Show::select(
        ctx.conn,
        "WHERE completed = 0 AND feed_state IN ('CANDIDATE', 'ASSIGNED') ORDER BY id",
        [],
    )?;
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    let facts = facts_for(ctx, &candidates)?;
    let downloaded: HashSet<i64> = ctx
        .conn
        .prepare_cached(
            "SELECT DISTINCT episodes.show_id FROM episodes \
             JOIN downloads ON downloads.episode_id = episodes.id",
        )?
        .query_map([], |row| row.get(0))?
        .collect::<std::result::Result<_, _>>()?;
    let mut undone = Vec::new();
    for (mut show, facts) in candidates.into_iter().zip(&facts) {
        if downloaded.contains(&facts.id) || !premiere_out_of_reach(facts, ctx.now) {
            continue;
        }
        clear(ctx, &mut show)?;
        show.update(ctx.conn)?;
        events::record(
            ctx,
            EventKind::Info,
            "Put back to Upcoming: it hasn't started airing, so the releases it matched were from an earlier season.",
            Subject {
                show_id: show.id,
                ..Subject::default()
            },
        )?;
        undone.push(show);
    }
    if !undone.is_empty() {
        ctx.emit(&["shows"]);
    }
    Ok(undone)
}

/// Remembers what a feed calls a show's releases; returns whether that changed anything.
fn learn(learned: &mut Option<String>, name: Option<&str>) -> bool {
    match name.filter(|name| !name.is_empty()) {
        Some(name) if learned.as_deref() != Some(name) => {
            *learned = Some(name.to_owned());
            true
        }
        _ => false,
    }
}

fn forget_rule(ctx: &Context<'_>, show: &Show) -> Result<()> {
    ctx.conn
        .execute("DELETE FROM release_locks WHERE show_id = ?", [show.id])?;
    Ok(())
}

pub fn locked_rule(ctx: &Context<'_>, show: &Show, feed: &Feed) -> Result<Option<usize>> {
    use kisetsu_db::rusqlite::OptionalExtension;
    if show.feed_id != feed.id {
        return Ok(None);
    }
    Ok(ctx
        .conn
        .query_row(
            "SELECT rule_index FROM release_locks WHERE show_id = ? AND feed_id = ?",
            (show.id, feed.id),
            |row| row.get::<_, u8>(0).map(usize::from),
        )
        .optional()?)
}

/// The rule that takes a release for the show from this feed, or why none does.
pub fn check_rule(
    ctx: &Context<'_>,
    show: &Show,
    feed: &Feed,
    release: Listing<'_>,
) -> Result<usize> {
    let global = ctx.settings.min_resolution;
    let profile = crate::profiles::for_show(ctx, show.id)?;
    let lock = locked_rule(ctx, show, feed)?;
    profile
        .rank(release, global, lock)
        .ok_or_else(|| Error::Invalid(profile.why_not(release, global, lock)))
}

/// Whether the feed still marks the release of this download as trusted.
pub fn still_trusted(ctx: &Context<'_>, dl: &Download) -> Result<bool> {
    Ok(ctx
        .conn
        .prepare_cached(
            "SELECT 1 FROM feed_items
             WHERE feed_id = ? AND guid = ? AND title = ? AND torrent_url IS ? AND trusted = 1",
        )?
        .exists((dl.feed_id, &dl.feed_item_guid, &dl.title, &dl.torrent_url))?)
}

pub fn remember_rule(
    ctx: &Context<'_>,
    show: &Show,
    feed_id: Option<i64>,
    rank: usize,
) -> Result<()> {
    ctx.conn.execute(
        "INSERT OR REPLACE INTO release_locks(show_id, feed_id, rule_index) VALUES (?, ?, ?)",
        (show.id, feed_id, i64::try_from(rank).unwrap_or(-1)),
    )?;
    Ok(())
}
