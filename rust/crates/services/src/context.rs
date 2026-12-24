//! What a service function works with: the database, qBittorrent, the time and the seams to the
//! rest of the app.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use jiff::{SignedDuration, Timestamp};
use kisetsu_clients::anilist::{AniListError, ListEntry, Schedules};
use kisetsu_clients::push::{Message, Target};
use kisetsu_clients::qbittorrent::Qbit;
use kisetsu_clients::rss::{FeedArticle, FeedFetchError};
use kisetsu_db::rusqlite::{Connection, OptionalExtension};
use kisetsu_db::schema::{AppState, Settings};
use kisetsu_domain::matcher::Matcher;

use crate::error::{Error, Result};

/// The current time.
pub trait Clock {
    fn now(&self) -> Timestamp;
}

/// The system clock, at the precision the database keeps.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Timestamp {
        kisetsu_db::storage::utc_now()
    }
}

/// Where notifications go: a title, a body and the address of a cover image.
pub trait Notify {
    /// Shows one on the desktop.
    fn notify(&self, title: &str, body: &str, cover_url: Option<&str>);

    /// Sends one to a service, from a background thread.
    fn push(&self, target: Target, message: Message);
}

/// The tags that mark a torrent while its hash is not known yet. Each is used once.
pub trait TagSource {
    fn next_tag(&mut self) -> String;
}

/// The feeds Kisetsu reads, and the sites behind them that can be searched.
pub trait FeedSource {
    fn fetch(&self, url: &str) -> std::result::Result<Vec<FeedArticle>, FeedFetchError>;

    /// The items on the feed's site that match the term, or `None` when the site cannot be searched.
    fn search(
        &self,
        feed_url: &str,
        term: &str,
    ) -> std::result::Result<Option<Vec<FeedArticle>>, FeedFetchError>;
}

/// AniList, as far as the services ask it questions.
pub trait AniListSource {
    fn user_exists(&self, username: &str) -> std::result::Result<bool, AniListError>;

    fn fetch_user_seasonal_anime(
        &self,
        username: &str,
        monitored: &HashSet<i64>,
        reuse_within: Option<f64>,
    ) -> std::result::Result<Vec<ListEntry>, AniListError>;

    fn fetch_media_airing_schedules(
        &self,
        media_ids: &[i64],
    ) -> std::result::Result<Schedules, AniListError>;

    fn fetch_upcoming_airing_schedules(
        &self,
        media_ids: &[i64],
        since: Timestamp,
    ) -> std::result::Result<Schedules, AniListError>;
}

/// The matchers of the followed shows, rebuilt when `signatures` change.
#[derive(Debug)]
pub struct MatcherSet {
    /// What each matcher was built from, by show id.
    pub signatures: BTreeMap<i64, String>,
    pub matchers: Vec<(i64, Matcher)>,
}

/// What the last search of a show's missing episodes was.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchRecord {
    /// What the search asked: the terms, the feeds and the episodes.
    pub signature: u64,
    pub episodes: BTreeSet<i64>,
    /// How many searches in a row found nothing.
    pub fruitless: u32,
}

/// In-memory state that outlives a single job. Everything here can be rebuilt from the database.
#[derive(Debug, Default)]
pub struct Caches {
    /// Last automatic release decisions per show, so polling doesn't repeat log lines.
    pub release_decisions: HashMap<i64, HashSet<(i64, i64, String)>>,
    pub matchers: Option<Arc<MatcherSet>>,
    /// Settle passes in which a tracked torrent was missing from qBittorrent, by hash.
    pub absent: HashMap<String, u32>,
    /// How many torrents qBittorrent listed at the last settle pass.
    pub listed: Option<usize>,
    /// Since when qBittorrent has listed no torrent at all.
    pub empty_since: Option<Timestamp>,
    /// Shows whose grabs wait for their saved files to be matched to a feed, and since when.
    pub held: HashMap<i64, Timestamp>,
    /// Shows already told that qBittorrent keeps their torrents outside the folder it was given.
    pub misplaced: HashSet<i64>,
    /// Batch torrents whose finish the desktop notification already told of.
    pub announced_batches: HashSet<String>,
    /// The releases whose failure was announced in this settle pass, by title.
    pub announced_failures: HashSet<String>,
    /// By info hash: since when settle passes have found the torrent stalled.
    pub stalled_since: HashMap<String, Timestamp>,
    /// By show: the last search of its missing episodes.
    pub searched: HashMap<i64, SearchRecord>,
    /// By feed: the oldest release date its last successful read listed, and when that read was.
    pub read_windows: HashMap<i64, (Timestamp, Timestamp)>,
    /// Airing shows SubsPlease's schedule leaves out.
    pub off_schedule: HashSet<i64>,
    /// The name SubsPlease's schedule gives a show.
    pub schedule_names: HashMap<i64, String>,
    /// By show: the feeds its searches leave out as not carrying it.
    pub skipped: HashMap<i64, HashSet<i64>>,
    /// Downloads whose torrent has not moved for a long time, found by the last settle pass.
    pub stalled: HashSet<i64>,
    /// By show: whether the last grab pass found a release of it in a feed it may read.
    pub carried: HashMap<i64, bool>,
    /// Torrents already reported as refused for adoption, so one that stays refused is mentioned
    /// once.
    pub refused: HashSet<String>,
    /// The torrents in qBittorrent that no followed show's names match: adoption does not try
    /// them again until a show, an alias or a learned name changes.
    pub unnamed: Option<Unnamed>,
}

/// The `(hash, name)` of torrents no show's names match, for the matchers built from `built_from`.
#[derive(Debug, Default)]
pub struct Unnamed {
    /// What each matcher was built from, by show id.
    pub built_from: BTreeMap<i64, String>,
    pub torrents: HashSet<(String, String)>,
}

/// A torrent just added, which the next sync is to show: its download and the episode it is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingAdd {
    pub download_id: i64,
    pub episode_id: i64,
}

/// One database connection, qBittorrent and the time, for a unit of work.
///
/// The connection is a write transaction for a job that changes things; a service never commits.
pub struct Context<'a> {
    pub conn: &'a Connection,
    pub settings: Settings,
    pub qbit: Option<&'a mut dyn Qbit>,
    pub now: Timestamp,
    pub caches: &'a mut Caches,
    /// Parts of the UI whose data changed; the engine publishes them after the job commits.
    pub topics: BTreeSet<String>,
    pub notifier: Option<&'a dyn Notify>,
    pub download_tags: Option<&'a mut dyn TagSource>,
    /// While set, the torrents just added, which one sync looks for together afterwards.
    pub pending_adds: Option<Vec<PendingAdd>>,
}

impl<'a> Context<'a> {
    /// A context at `now` with the settings row of `conn`, which is added when it is missing.
    pub fn new(conn: &'a Connection, now: Timestamp, caches: &'a mut Caches) -> Result<Self> {
        let settings = match Settings::find(conn, "WHERE id = 1", [])? {
            Some(settings) => settings,
            None => {
                let settings = Settings::default();
                settings.insert(conn)?;
                settings
            }
        };
        Ok(Self {
            conn,
            settings,
            qbit: None,
            now,
            caches,
            topics: BTreeSet::new(),
            notifier: None,
            download_tags: None,
            pending_adds: None,
        })
    }

    pub fn with_qbit(mut self, qbit: &'a mut dyn Qbit) -> Self {
        self.qbit = Some(qbit);
        self
    }

    pub fn with_notifier(mut self, notifier: &'a dyn Notify) -> Self {
        self.notifier = Some(notifier);
        self
    }

    pub fn with_download_tags(mut self, tags: &'a mut dyn TagSource) -> Self {
        self.download_tags = Some(tags);
        self
    }

    /// Marks parts of the UI as changed.
    pub fn emit(&mut self, topics: &[&str]) {
        self.topics
            .extend(topics.iter().map(|topic| (*topic).to_owned()));
    }

    /// The time `by` after now.
    pub fn after(&self, by: SignedDuration) -> Timestamp {
        self.now.saturating_add(by).unwrap_or(self.now)
    }

    /// How early before its air time an episode may be released, in hours.
    pub fn tolerance_hours(&self) -> i64 {
        self.settings.early_air_tolerance_hours.max(0)
    }

    /// Commits what is done so far and goes on in a new transaction, so an error later in the job
    /// cannot undo what qBittorrent already did. Without a transaction there is nothing to commit.
    pub fn checkpoint(&self) -> Result<()> {
        if !self.conn.is_autocommit() {
            self.conn.execute_batch("COMMIT; BEGIN IMMEDIATE")?;
        }
        Ok(())
    }

    /// Undoes what was done since the last checkpoint, for a job that goes on after an error.
    pub fn rollback_to_checkpoint(&self) -> Result<()> {
        if !self.conn.is_autocommit() {
            self.conn.execute_batch("ROLLBACK; BEGIN IMMEDIATE")?;
        }
        Ok(())
    }

    /// A tag for a torrent about to be added, which is not known by its hash yet.
    pub fn next_download_tag(&mut self) -> Result<String> {
        match self.download_tags.as_deref_mut() {
            Some(tags) => Ok(tags.next_tag()),
            None => Err(Error::NoTagSource),
        }
    }

    /// qBittorrent, for a service that cannot do its work without it.
    pub fn qbit(&mut self) -> Result<&mut dyn Qbit> {
        match self.qbit.as_deref_mut() {
            Some(qbit) => Ok(qbit),
            None => Err(Error::NoQbit),
        }
    }
}

/// A time as the text kept in the database's state and in files: ISO 8601 with a `+00:00` offset,
/// and microseconds only when there are any.
pub fn iso_utc(at: Timestamp) -> String {
    let base = at.strftime("%Y-%m-%dT%H:%M:%S");
    match at.as_microsecond().rem_euclid(1_000_000) {
        0 => format!("{base}+00:00"),
        micros => format!("{base}.{micros:06}+00:00"),
    }
}

pub fn get_state(conn: &Connection, key: &str, default: &str) -> Result<String> {
    let value = conn
        .prepare_cached("SELECT value FROM app_state WHERE key = ?")?
        .query_row([key], |row| row.get(0))
        .optional()?;
    Ok(value.unwrap_or_else(|| default.to_owned()))
}

pub fn set_state(conn: &Connection, key: &str, value: &str) -> Result<()> {
    let row = AppState {
        key: key.to_owned(),
        value: value.to_owned(),
    };
    if row.update(conn)? == 0 {
        row.insert(conn)?;
    }
    Ok(())
}

pub const SETUP_KEY: &str = "setup_completed";

/// Whether the user finished the first-run setup.
pub fn setup_completed(conn: &Connection) -> Result<bool> {
    Ok(get_state(conn, SETUP_KEY, "")? == "1")
}

/// Set from the end of the first-run setup until the user decides whether the first downloads
/// start; every show stays paused meanwhile. `1` while the setup shows the review, `later` once
/// the user went into the app and confirms from the Shows page.
pub const SETUP_REVIEW_KEY: &str = "setup_review";
pub const SETUP_REVIEW_LATER: &str = "later";

/// Whether the first-run setup is waiting for the user to confirm its first downloads.
pub fn setup_reviewing(conn: &Connection) -> Result<bool> {
    let value = get_state(conn, SETUP_REVIEW_KEY, "")?;
    Ok(value == "1" || value == SETUP_REVIEW_LATER)
}

/// Whether the first downloads wait to be confirmed from the Shows page.
pub fn setup_review_later(conn: &Connection) -> Result<bool> {
    Ok(get_state(conn, SETUP_REVIEW_KEY, "")? == SETUP_REVIEW_LATER)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_checkpoint_keeps_what_was_done_when_the_job_fails_later() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = kisetsu_db::store::open(&dir.path().join("kisetsu.db")).unwrap();
        let outcome = kisetsu_db::store::session_scope(&mut conn, |tx| -> Result<()> {
            let mut caches = Caches::default();
            let ctx = Context::new(tx, Timestamp::UNIX_EPOCH, &mut caches)?;
            set_state(ctx.conn, "before", "kept")?;
            ctx.checkpoint()?;
            set_state(ctx.conn, "after", "lost")?;
            Err(Error::NoQbit)
        });
        assert!(outcome.is_err());
        assert_eq!(get_state(&conn, "before", "").unwrap(), "kept");
        assert_eq!(get_state(&conn, "after", "").unwrap(), "");
    }
}
