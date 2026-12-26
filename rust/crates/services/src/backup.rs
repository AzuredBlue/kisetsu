//! Backups: everything Kisetsu keeps, as one zip file that can be restored here or on another
//! machine.
//!
//! The zip holds a copy of the database and a small manifest. A backup from an older release goes
//! through the same migrations as an old database. Rows are copied table by table in both
//! directions, so only the columns Kisetsu knows ever leave or enter the live database, and a
//! restore that fails changes nothing.
//!
//! The qBittorrent password is never in a backup: a stored password only goes to the host it was
//! saved for, and a file that held it would undo that for anyone who can open the UI. Nor is the
//! service notifications are sent to: a restore keeps the one set here. The covers
//! and the saved AniList list are caches, and refill by themselves.

use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use jiff::Timestamp;
use jiff::civil::{Date, DateTime};
use kisetsu_db::migrations::{LATEST_VERSION, migrate};
use kisetsu_db::rusqlite::types::Value as Sql;
use kisetsu_db::rusqlite::{Connection, params_from_iter};
use kisetsu_db::schema::{
    AppState, DismissedShow, Download, Episode, EpisodeOffset, Event, Feed, FeedItem,
    FeedItemMatch, Settings, Show,
};
use kisetsu_db::store;
use kisetsu_domain::patterns::compress_home_path;
use serde::{Deserialize, Serialize};
use tracing::{info, warn};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

use crate::context::{Caches, Context, get_state, iso_utc, set_state, setup_completed};
use crate::error::{Error, Result};
use crate::{notices, paths, push};

/// Where automatic backups go, as the user wrote it; blank is a folder beside the database.
const FOLDER_KEY: &str = "backup_dir";
/// When the last automatic backup was written.
const LAST_KEY: &str = "backup_last";
/// Why the last try at an automatic backup failed; blank when it did not.
const ERROR_KEY: &str = "backup_error";
const AUTOMATIC_PREFIX: &str = "kisetsu-auto-";
/// One is written a day, and this many are kept.
const AUTOMATIC_KEEP: usize = 7;
const FORMAT: i64 = 1;
const DB_FILE: &str = "kisetsu.db";
const MANIFEST_FILE: &str = "manifest.json";
/// Far past any real database; stops a damaged or hostile file from filling the disk.
pub const MAX_BACKUP_BYTES: u64 = 1024 * 1024 * 1024;
const MAX_MANIFEST_BYTES: u64 = 1024 * 1024;
const THEMES: [&str; 3] = ["system", "light", "dark"];

/// Every table, parents before the tables that refer to them.
const TABLES: [&str; 14] = [
    "settings",
    "app_state",
    "feeds",
    "shows",
    "profiles",
    "show_profiles",
    "release_locks",
    "dismissed_shows",
    "episodes",
    "feed_items",
    "downloads",
    "feed_item_matches",
    "episode_offsets",
    "events",
];

/// Why a backup could not be written, read or restored. The messages are shown to the user.
#[derive(Debug, thiserror::Error)]
pub enum BackupError {
    #[error("This file is not a Kisetsu backup, or it is damaged.")]
    NotABackup,
    #[error("This backup comes from a newer version of Kisetsu. Update Kisetsu, then restore it.")]
    FromNewerRelease,
    #[error("The backup could not be restored, so nothing changed: {0}")]
    NotRestored(String),
    #[error("The backup could not be written: {0}")]
    Write(String),
}

/// What a database holds, for the user to compare before restoring.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Summary {
    pub shows: i64,
    pub feeds: i64,
    pub downloaded: i64,
    pub qbit_host: String,
    pub anilist_username: String,
}

/// A checked backup, unpacked and migrated, ready to restore.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Staged {
    pub db_path: PathBuf,
    pub summary: Summary,
    pub exported_at: Option<String>,
    pub theme: Option<String>,
}

/// What a restore would change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Preview {
    pub exported_at: Option<String>,
    pub backup: Summary,
    pub current: Summary,
    pub password_needed: bool,
}

/// What a restore did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Restored {
    /// Where the data that was replaced was saved, when there was a file to save it beside.
    pub saved_as: Option<String>,
    pub theme: Option<String>,
    pub shows: i64,
}

#[derive(Serialize)]
struct Manifest<'a> {
    app: &'a str,
    format: i64,
    schema: i64,
    exported_at: String,
    theme: Option<&'a str>,
}

/// A manifest field that is read when it is text and ignored when it is anything else.
#[derive(Deserialize)]
#[serde(untagged)]
enum Text {
    Str(String),
    Other(serde::de::IgnoredAny),
}

impl Text {
    fn into_text(self) -> Option<String> {
        match self {
            Text::Str(text) => Some(text),
            Text::Other(_) => None,
        }
    }
}

/// The manifest as read from a backup. Only `app` and `format` decide whether the file is accepted.
#[derive(Deserialize)]
struct ManifestHeader {
    app: String,
    format: i64,
    #[serde(default)]
    exported_at: Option<Text>,
    #[serde(default)]
    theme: Option<Text>,
}

fn write_failed(error: impl std::fmt::Display) -> BackupError {
    BackupError::Write(error.to_string())
}

fn restore_failed(error: impl std::fmt::Display) -> BackupError {
    BackupError::NotRestored(error.to_string())
}

/// A file that cannot be read as a backup, whatever the reason.
fn unreadable<E>(_: E) -> BackupError {
    BackupError::NotABackup
}

/// The columns of a table, in order.
fn columns(conn: &Connection, table: &str) -> kisetsu_db::rusqlite::Result<Vec<String>> {
    conn.prepare(&format!("PRAGMA table_info(\"{table}\")"))?
        .query_map([], |row| row.get(1))?
        .collect()
}

/// Replaces the target's rows with the source's, inside the transaction the caller began.
fn copy_tables(source: &Connection, target: &Connection) -> kisetsu_db::rusqlite::Result<()> {
    target.execute_batch("PRAGMA defer_foreign_keys=ON")?;
    for table in TABLES.iter().rev() {
        target.execute(&format!("DELETE FROM \"{table}\""), [])?;
    }
    for table in TABLES {
        let names = columns(target, table)?;
        let list = names
            .iter()
            .map(|name| format!("\"{name}\""))
            .collect::<Vec<_>>()
            .join(", ");
        let marks = vec!["?"; names.len()].join(", ");
        let mut insert = target.prepare(&format!(
            "INSERT INTO \"{table}\" ({list}) VALUES ({marks})"
        ))?;
        let mut select = source.prepare(&format!("SELECT {list} FROM \"{table}\""))?;
        let mut rows = select.query([])?;
        while let Some(row) = rows.next()? {
            let mut values = (0..names.len())
                .map(|index| row.get::<_, Sql>(index))
                .collect::<kisetsu_db::rusqlite::Result<Vec<_>>>()?;
            if table == "settings"
                && let Some(at) = names.iter().position(|name| name == "qbit_password")
            {
                values[at] = Sql::Text(String::new());
            }
            if table == "app_state" && row.get::<_, String>("key")? == push::TARGET_KEY {
                continue;
            }
            insert.execute(params_from_iter(values))?;
        }
    }
    Ok(())
}

/// Removes rows whose parent is gone, as nothing can use them and a restore would refuse them.
/// Removing one can orphan another.
fn drop_orphans(conn: &Connection) -> kisetsu_db::rusqlite::Result<()> {
    loop {
        let orphans: Vec<(String, i64)> = conn
            .prepare("PRAGMA foreign_key_check")?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<kisetsu_db::rusqlite::Result<_>>()?;
        if orphans.is_empty() {
            return Ok(());
        }
        for (table, rowid) in orphans {
            conn.execute(&format!("DELETE FROM \"{table}\" WHERE rowid = ?"), [rowid])?;
        }
    }
}

fn count(conn: &Connection, sql: &str) -> kisetsu_db::rusqlite::Result<i64> {
    conn.query_row(sql, [], |row| row.get(0))
}

fn summary(conn: &Connection) -> kisetsu_db::rusqlite::Result<Summary> {
    let (qbit_host, anilist_username) = conn.query_row(
        "SELECT qbit_host, anilist_username FROM settings",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    Ok(Summary {
        shows: count(conn, "SELECT count(*) FROM shows")?,
        feeds: count(conn, "SELECT count(*) FROM feeds")?,
        downloaded: count(
            conn,
            "SELECT count(*) FROM episodes WHERE status = 'COMPLETED'",
        )?,
        qbit_host,
        anilist_username,
    })
}

/// Writes everything to the zip file `target`.
///
/// Must run on the engine thread, so no job writes halfway through the copy.
pub fn write_backup(
    ctx: &Context<'_>,
    target: &Path,
    theme: Option<&str>,
) -> std::result::Result<(), BackupError> {
    let scratch = tempfile::Builder::new()
        .prefix("kisetsu-backup-")
        .tempdir()
        .map_err(write_failed)?;
    let db_path = scratch.path().join(DB_FILE);
    {
        let out = store::open(&db_path).map_err(write_failed)?;
        out.execute_batch("PRAGMA foreign_keys=OFF; BEGIN IMMEDIATE")
            .map_err(write_failed)?;
        copy_tables(ctx.conn, &out)
            .and_then(|()| drop_orphans(&out))
            .and_then(|()| out.execute_batch("COMMIT"))
            .map_err(write_failed)?;
        store::close(out).map_err(write_failed)?;
    }
    let manifest = Manifest {
        app: "kisetsu",
        format: FORMAT,
        schema: LATEST_VERSION,
        exported_at: iso_utc(ctx.now),
        theme: theme.filter(|theme| THEMES.contains(theme)),
    };
    let manifest = serde_json::to_string_pretty(&manifest).map_err(write_failed)?;
    zip_up(target, &manifest, &db_path).map_err(write_failed)
}

fn zip_up(
    target: &Path,
    manifest: &str,
    db_path: &Path,
) -> std::result::Result<(), zip::result::ZipError> {
    let mut bundle = ZipWriter::new(File::create(target)?);
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    bundle.start_file(MANIFEST_FILE, options)?;
    bundle.write_all(manifest.as_bytes())?;
    bundle.start_file(DB_FILE, options)?;
    io::copy(&mut File::open(db_path)?, &mut bundle)?;
    bundle.finish()?;
    Ok(())
}

/// Unpacks the database and returns the manifest. Only the two known names are ever read from the
/// zip.
fn extract(archive: &Path, db_path: &Path) -> std::result::Result<ManifestHeader, BackupError> {
    let mut bundle =
        ZipArchive::new(File::open(archive).map_err(unreadable)?).map_err(unreadable)?;
    let manifest = {
        let entry = bundle.by_name(MANIFEST_FILE).map_err(unreadable)?;
        if entry.size() > MAX_MANIFEST_BYTES {
            return Err(BackupError::NotABackup);
        }
        let mut text = Vec::new();
        entry
            .take(MAX_MANIFEST_BYTES)
            .read_to_end(&mut text)
            .map_err(unreadable)?;
        // A JSON array would otherwise be read field by field.
        if text.trim_ascii_start().first() != Some(&b'{') {
            return Err(BackupError::NotABackup);
        }
        serde_json::from_slice::<ManifestHeader>(&text).map_err(unreadable)?
    };
    let mut packed = bundle.by_name(DB_FILE).map_err(unreadable)?;
    if packed.size() > MAX_BACKUP_BYTES {
        return Err(BackupError::NotABackup);
    }
    let mut out = File::create(db_path).map_err(unreadable)?;
    io::copy(&mut (&mut packed).take(MAX_BACKUP_BYTES), &mut out).map_err(unreadable)?;
    if manifest.app != "kisetsu" {
        return Err(BackupError::NotABackup);
    }
    if manifest.format > FORMAT {
        return Err(BackupError::FromNewerRelease);
    }
    Ok(manifest)
}

/// Brings the unpacked database up to date and reads every row, so a bad one is refused before
/// anything is replaced.
fn checked_summary(db_path: &Path) -> std::result::Result<Summary, BackupError> {
    let mut conn = store::connect(db_path).map_err(unreadable)?;
    let version: i64 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(unreadable)?;
    if version > LATEST_VERSION {
        return Err(BackupError::FromNewerRelease);
    }
    if version < 1 {
        return Err(BackupError::NotABackup);
    }
    migrate(&mut conn).map_err(unreadable)?;
    let intact: String = conn
        .pragma_query_value(None, "integrity_check", |row| row.get(0))
        .map_err(unreadable)?;
    let orphans = conn
        .prepare("PRAGMA foreign_key_check")
        .and_then(|mut check| check.exists([]))
        .map_err(unreadable)?;
    if intact != "ok" || orphans {
        return Err(BackupError::NotABackup);
    }
    read_every_row(&conn).map_err(unreadable)?;
    let mut caches = Caches::default();
    Context::new(&conn, Timestamp::UNIX_EPOCH, &mut caches)
        .and_then(|ctx| crate::profiles::list(&ctx))
        .map_err(unreadable)?;
    summary(&conn).map_err(unreadable)
}

/// Reads every row of every table as the app does, which refuses a value it cannot represent.
fn read_every_row(conn: &Connection) -> kisetsu_db::rusqlite::Result<()> {
    Settings::select(conn, "", [])?;
    AppState::select(conn, "", [])?;
    Feed::select(conn, "", [])?;
    Show::select(conn, "", [])?;
    DismissedShow::select(conn, "", [])?;
    Episode::select(conn, "", [])?;
    FeedItem::select(conn, "", [])?;
    Download::select(conn, "", [])?;
    FeedItemMatch::select(conn, "", [])?;
    EpisodeOffset::select(conn, "", [])?;
    Event::select(conn, "", [])?;
    Ok(())
}

/// Checks an uploaded file and unpacks it into `scratch`. Touches nothing else.
pub fn unpack(archive: &Path, scratch: &Path) -> std::result::Result<Staged, BackupError> {
    let db_path = scratch.join(DB_FILE);
    let manifest = extract(archive, &db_path)?;
    let summary = checked_summary(&db_path)?;
    let exported_at = manifest
        .exported_at
        .and_then(Text::into_text)
        .filter(|text| text.parse::<Timestamp>().is_ok() || text.parse::<DateTime>().is_ok());
    let theme = manifest
        .theme
        .and_then(Text::into_text)
        .filter(|theme| THEMES.contains(&theme.as_str()));
    Ok(Staged {
        db_path,
        summary,
        exported_at,
        theme,
    })
}

/// The saved password stays when the backup uses the same qBittorrent. Before setup is finished
/// it is only the default.
fn keeps_password(ctx: &Context<'_>, host: &str) -> Result<bool> {
    Ok(setup_completed(ctx.conn)?
        && host.trim_end_matches('/') == ctx.settings.qbit_host.trim_end_matches('/'))
}

/// What a restore would change, for the user to confirm.
pub fn preview(ctx: &Context<'_>, staged: &Staged) -> Result<Preview> {
    Ok(Preview {
        exported_at: staged.exported_at.clone(),
        backup: staged.summary.clone(),
        current: summary(ctx.conn)?,
        password_needed: !keeps_password(ctx, &staged.summary.qbit_host)?,
    })
}

/// Saves what is about to be replaced as a backup beside the database, so a wrong restore can be
/// restored away.
pub(crate) fn safety_copy(
    ctx: &Context<'_>,
    operation: &str,
) -> std::result::Result<Option<PathBuf>, BackupError> {
    let Some(path) = ctx
        .conn
        .path()
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
    else {
        return Ok(None);
    };
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let stamp = ctx.now.strftime("%Y%m%dT%H%M%SZ");
    let target = path.with_file_name(format!("{name}.pre-{operation}.{stamp}.zip"));
    let folder = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let partial = tempfile::NamedTempFile::new_in(folder)
        .map_err(write_failed)?
        .into_temp_path();
    write_backup(ctx, &partial, None)?;
    let mut candidate = target.clone();
    let mut temp = partial;
    let mut suffix = 0_u64;
    loop {
        match temp.persist_noclobber(&candidate) {
            Ok(()) => return Ok(Some(candidate)),
            Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
                suffix += 1;
                temp = error.path;
                candidate = target.with_extension(format!("{suffix}.zip"));
            }
            Err(error) => return Err(write_failed(error)),
        }
    }
}

/// How the automatic backups stand, for the Settings page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Automatic {
    pub folder: String,
    pub last: String,
    pub error: String,
}

pub fn automatic_status(ctx: &Context<'_>) -> Result<Automatic> {
    Ok(Automatic {
        folder: get_state(ctx.conn, FOLDER_KEY, "")?,
        last: get_state(ctx.conn, LAST_KEY, "")?,
        error: get_state(ctx.conn, ERROR_KEY, "")?,
    })
}

/// The user's folder must exist: made here, it would stand in for a disk that is not mounted.
fn chosen_folder(raw: &str) -> std::result::Result<PathBuf, String> {
    let folder = PathBuf::from(paths::expand_home(raw));
    if !folder.is_absolute() {
        return Err("The backup folder must be a full path.".to_owned());
    }
    if !folder.is_dir() {
        return Err(format!("The backup folder {raw} does not exist."));
    }
    Ok(folder)
}

/// Sets where automatic backups go.
pub fn set_automatic_folder(ctx: &Context<'_>, raw: &str) -> Result<()> {
    let raw = raw.trim();
    if !raw.is_empty() {
        chosen_folder(raw).map_err(Error::Invalid)?;
    }
    set_state(ctx.conn, FOLDER_KEY, raw)
}

/// Writes today's automatic backup, if there is none yet, and removes the oldest ones. A failure
/// is kept for the Settings page and announced once.
pub fn automatic(ctx: &mut Context<'_>) -> Result<()> {
    // A sandbox can run on a copy of the real database, which names the real folder.
    if ctx.qbit.as_deref().is_some_and(|qbit| qbit.pretends()) {
        return Ok(());
    }
    let Some(database) = ctx.conn.path().filter(|path| !path.is_empty()) else {
        return Ok(());
    };
    let database = PathBuf::from(database);
    let before = automatic_status(ctx)?;
    let error = match write_automatic(ctx, &before.folder, &database) {
        Ok(written) => {
            if written {
                set_state(ctx.conn, LAST_KEY, &iso_utc(ctx.now))?;
            }
            String::new()
        }
        Err(error) => error,
    };
    if !error.is_empty() && before.error.is_empty() {
        warn!("Automatic backup failed: {error}");
        notices::backup_failed(ctx, &error)?;
    }
    if error != before.error {
        set_state(ctx.conn, ERROR_KEY, &error)?;
    }
    ctx.emit(&["settings"]);
    Ok(())
}

/// Returns whether a backup was written.
fn write_automatic(
    ctx: &Context<'_>,
    folder: &str,
    database: &Path,
) -> std::result::Result<bool, String> {
    let folder = if folder.is_empty() {
        let folder = database.with_file_name("backups");
        std::fs::create_dir_all(&folder).map_err(|error| error.to_string())?;
        folder
    } else {
        chosen_folder(folder)?
    };
    let day = ctx.now.strftime("%Y-%m-%d");
    let target = folder.join(format!("{AUTOMATIC_PREFIX}{day}.zip"));
    if target.exists() {
        return Ok(false);
    }
    // Written under another name first, so a half-written file never counts as a backup. Only the
    // user can read it: feed addresses can hold keys.
    let partial = tempfile::Builder::new()
        .prefix(".kisetsu-auto-")
        .tempfile_in(&folder)
        .map_err(|error| error.to_string())?
        .into_temp_path();
    write_backup(ctx, &partial, None).map_err(|error| error.to_string())?;
    partial
        .persist(&target)
        .map_err(|error| error.to_string())?;
    prune_automatic(&folder);
    Ok(true)
}

/// Removes all but the newest automatic backups. Files with any other name are left alone.
fn prune_automatic(folder: &Path) {
    let Ok(entries) = std::fs::read_dir(folder) else {
        return;
    };
    let mut backups: Vec<PathBuf> = entries
        .filter_map(|entry| {
            let entry = entry.ok()?;
            entry.file_type().ok()?.is_file().then(|| entry.path())
        })
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| name.strip_prefix(AUTOMATIC_PREFIX)?.strip_suffix(".zip"))
                .is_some_and(|day| {
                    day.parse::<Date>()
                        .is_ok_and(|date| date.to_string() == day)
                })
        })
        .collect();
    backups.sort();
    let excess = backups.len().saturating_sub(AUTOMATIC_KEEP);
    for path in &backups[..excess] {
        if let Err(error) = std::fs::remove_file(path) {
            warn!("Could not remove an old backup: {error}");
        }
    }
}

/// Replaces everything with the backup. An error anywhere rolls back to what was there.
pub fn restore(ctx: &mut Context<'_>, staged: &Staged, password: &str) -> Result<Restored> {
    let keep = if keeps_password(ctx, &staged.summary.qbit_host)? {
        ctx.settings.qbit_password.clone()
    } else {
        String::new()
    };
    let source = store::connect(&staged.db_path).map_err(restore_failed)?;
    let service = push::target(ctx.conn)?;
    let saved = safety_copy(ctx, "restore").map_err(restore_failed)?;
    ctx.conn
        .execute_batch("SAVEPOINT restore")
        .map_err(restore_failed)?;
    let replaced = copy_tables(&source, ctx.conn)
        .and_then(|()| {
            ctx.conn.execute(
                "UPDATE settings SET qbit_password = ?",
                [if password.is_empty() { &keep } else { password }],
            )
        })
        .and_then(|_| ctx.conn.execute_batch("RELEASE restore"));
    if let Err(error) = replaced {
        // The savepoint is dropped either way, so nothing of the half-copied rows stays.
        let _ = ctx
            .conn
            .execute_batch("ROLLBACK TO restore; RELEASE restore");
        return Err(restore_failed(error).into());
    }
    if service.is_some() {
        push::set_target(ctx.conn, service.as_ref())?;
    }
    ctx.checkpoint().map_err(restore_failed)?;
    *ctx.caches = Caches::default();
    if let Err(error) = crate::profiles::ensure_default(ctx) {
        warn!("Could not set up the default profile: {error}");
    }
    ctx.emit(&["*"]);
    let home = std::env::home_dir().unwrap_or_default();
    let saved_as =
        saved.map(|path| compress_home_path(&path.to_string_lossy(), &home.to_string_lossy()));
    info!(
        "Restored a backup from {}. The previous data was saved as {}.",
        staged.exported_at.as_deref().unwrap_or("an unknown date"),
        saved_as.as_deref().unwrap_or("nothing")
    );
    Ok(Restored {
        saved_as,
        theme: staged.theme.clone(),
        shows: staged.summary.shows,
    })
}

#[cfg(test)]
mod tests {
    use kisetsu_db::store::{open, open_in_memory};

    use super::*;
    use crate::fakes::START;

    fn feed(name: &str) -> Feed {
        Feed {
            id: None,
            name: name.to_owned(),
            url: format!("https://{name}.test/rss"),
            priority: 1,
            qbit_path: None,
            last_fetch_at: None,
            last_ok_at: None,
            failing_since: None,
            last_error: None,
        }
    }

    fn webhook(address: &str) -> Option<kisetsu_clients::push::Target> {
        push::Change {
            service: Some("webhook".to_owned()),
            address: Some(address.to_owned()),
            ..push::Change::default()
        }
        .apply(None)
        .unwrap()
    }

    #[test]
    fn every_table_is_copied() {
        let conn = open_in_memory().unwrap();
        let mut found: Vec<String> = conn
            .prepare(
                "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
            )
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap();
        found.sort();
        let mut copied: Vec<String> = TABLES.iter().map(|table| (*table).to_owned()).collect();
        copied.sort();
        assert_eq!(found, copied);
    }

    #[test]
    fn a_backup_restores_what_it_held_and_never_carries_the_password() {
        let dir = tempfile::tempdir().unwrap();
        let source = open(&dir.path().join("a.db")).unwrap();
        let mut caches = Caches::default();
        {
            let mut ctx = Context::new(&source, START, &mut caches).unwrap();
            ctx.settings.qbit_host = "http://nas:8080".to_owned();
            ctx.settings.qbit_password = "secret".to_owned();
            ctx.settings.update(&source).unwrap();
            feed("one").insert(&source).unwrap();
            push::set_target(&source, webhook("https://source/hook").as_ref()).unwrap();
        }
        let archive = dir.path().join("backup.zip");
        let ctx = Context::new(&source, START, &mut caches).unwrap();
        write_backup(&ctx, &archive, Some("dark")).unwrap();

        let scratch = dir.path().join("scratch");
        std::fs::create_dir(&scratch).unwrap();
        let staged = unpack(&archive, &scratch).unwrap();
        assert_eq!(staged.theme.as_deref(), Some("dark"));
        assert_eq!(staged.summary.feeds, 1);
        assert_eq!(staged.summary.qbit_host, "http://nas:8080");

        let target = open(&dir.path().join("b.db")).unwrap();
        let mut other = Caches::default();
        let mut ctx = Context::new(&target, START, &mut other).unwrap();
        assert!(preview(&ctx, &staged).unwrap().password_needed);
        let unpacked = store::connect(&staged.db_path).unwrap();
        assert!(push::target(&unpacked).unwrap().is_none());
        drop(unpacked);
        push::set_target(&target, webhook("https://here/hook").as_ref()).unwrap();
        let restored = restore(&mut ctx, &staged, "typed").unwrap();
        assert_eq!(restored.theme.as_deref(), Some("dark"));
        assert!(restored.saved_as.is_some());
        let feeds = Feed::select(&target, "", []).unwrap();
        assert_eq!(feeds.len(), 1);
        let settings = Settings::find(&target, "WHERE id = 1", [])
            .unwrap()
            .unwrap();
        assert_eq!(settings.qbit_password, "typed");
        assert!(push::target(&target).unwrap() == webhook("https://here/hook"));
        assert_eq!(settings.qbit_host, "http://nas:8080");
    }

    #[test]
    fn a_restore_that_fails_halfway_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let source = open(&dir.path().join("a.db")).unwrap();
        let mut caches = Caches::default();
        feed("incoming").insert(&source).unwrap();
        let archive = dir.path().join("backup.zip");
        let ctx = Context::new(&source, START, &mut caches).unwrap();
        write_backup(&ctx, &archive, None).unwrap();
        let scratch = dir.path().join("scratch");
        std::fs::create_dir(&scratch).unwrap();
        let staged = unpack(&archive, &scratch).unwrap();
        // The last table to be copied is gone from the backup.
        {
            let damaged = store::connect(&staged.db_path).unwrap();
            damaged.execute_batch("DROP TABLE events").unwrap();
        }

        let target = open(&dir.path().join("b.db")).unwrap();
        feed("keep").insert(&target).unwrap();
        let mut other = Caches::default();
        let mut ctx = Context::new(&target, START, &mut other).unwrap();
        let outcome = restore(&mut ctx, &staged, "");
        assert!(matches!(
            outcome,
            Err(crate::Error::Backup(BackupError::NotRestored(_)))
        ));
        let names: Vec<String> = Feed::select(&target, "", [])
            .unwrap()
            .into_iter()
            .map(|feed| feed.name)
            .collect();
        assert_eq!(names, ["keep"]);
        assert!(target.is_autocommit());
    }

    #[test]
    fn a_file_that_is_not_a_backup_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("x.zip");
        std::fs::write(&file, b"not a zip").unwrap();
        assert!(matches!(
            unpack(&file, dir.path()),
            Err(BackupError::NotABackup)
        ));
        let conn = open_in_memory().unwrap();
        conn.execute(
            r#"INSERT INTO profiles(name,resolution,rules) VALUES('A',0,'[{"unknown":1}]')"#,
            [],
        )
        .unwrap();
        let mut caches = Caches::default();
        let ctx = Context::new(&conn, START, &mut caches).unwrap();
        write_backup(&ctx, &file, None).unwrap();
        assert!(matches!(
            unpack(&file, dir.path()),
            Err(BackupError::NotABackup)
        ));
    }

    #[test]
    fn safety_copies_in_the_same_second_never_replace_one_another() {
        let dir = tempfile::tempdir().unwrap();
        let conn = open(&dir.path().join("k.db")).unwrap();
        let mut caches = Caches::default();
        let ctx = Context::new(&conn, START, &mut caches).unwrap();
        let first = safety_copy(&ctx, "restore").unwrap().unwrap();
        let bytes = std::fs::read(&first).unwrap();
        let second = safety_copy(&ctx, "restore").unwrap().unwrap();
        assert_ne!(first, second);
        assert!(second.is_file());
        assert_eq!(std::fs::read(first).unwrap(), bytes);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(second.metadata().unwrap().permissions().mode() & 0o077, 0);
        }
    }

    #[test]
    fn automatic_backups_are_daily_and_keep_the_last_seven() {
        let dir = tempfile::tempdir().unwrap();
        let conn = open(&dir.path().join("k.db")).unwrap();
        let folder = dir.path().join("backups");
        std::fs::create_dir(&folder).unwrap();
        let manual = folder.join("kisetsu-auto-2000-01-01T120000.zip");
        std::fs::write(&manual, b"").unwrap();
        std::fs::write(folder.join("kisetsu-auto-mine.zip"), b"").unwrap();
        let mut caches = Caches::default();
        for hours in (0..10 * 24).step_by(12) {
            let now = START + jiff::SignedDuration::from_hours(hours);
            automatic(&mut Context::new(&conn, now, &mut caches).unwrap()).unwrap();
        }
        let mut names: Vec<String> = std::fs::read_dir(&folder)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names.pop().as_deref(), Some("kisetsu-auto-mine.zip"));
        assert!(manual.exists());
        names.retain(|name| folder.join(name) != manual);
        assert_eq!(names.len(), AUTOMATIC_KEEP);
        let scratch = dir.path().join("scratch");
        std::fs::create_dir(&scratch).unwrap();
        unpack(&folder.join(&names[6]), &scratch).unwrap();
    }

    #[test]
    fn a_missing_backup_folder_is_reported_and_never_made() {
        let dir = tempfile::tempdir().unwrap();
        let conn = open(&dir.path().join("k.db")).unwrap();
        let mut caches = Caches::default();
        let mut ctx = Context::new(&conn, START, &mut caches).unwrap();
        let disk = dir.path().join("disk");
        let raw = disk.to_str().unwrap();
        assert!(set_automatic_folder(&ctx, raw).is_err());
        assert!(set_automatic_folder(&ctx, "relative").is_err());
        std::fs::create_dir(&disk).unwrap();
        set_automatic_folder(&ctx, raw).unwrap();
        std::fs::remove_dir(&disk).unwrap();
        automatic(&mut ctx).unwrap();
        assert!(!disk.exists());
        assert!(
            automatic_status(&ctx)
                .unwrap()
                .error
                .contains("does not exist")
        );
        std::fs::create_dir(&disk).unwrap();
        automatic(&mut ctx).unwrap();
        let status = automatic_status(&ctx).unwrap();
        assert_eq!((status.error.as_str(), status.last), ("", iso_utc(START)));
    }

    /// A backup file whose manifest is `manifest`, around a database made here.
    fn archive_with(dir: &Path, manifest: &str, with_db: bool) -> PathBuf {
        let db_path = dir.join("inner.db");
        drop(open(&db_path).unwrap());
        let archive = dir.join("custom.zip");
        let mut bundle = ZipWriter::new(File::create(&archive).unwrap());
        let options = SimpleFileOptions::default();
        bundle.start_file(MANIFEST_FILE, options).unwrap();
        bundle.write_all(manifest.as_bytes()).unwrap();
        if with_db {
            bundle.start_file(DB_FILE, options).unwrap();
            io::copy(&mut File::open(&db_path).unwrap(), &mut bundle).unwrap();
        }
        bundle.finish().unwrap();
        archive
    }

    fn unpacked(manifest: &str, with_db: bool) -> std::result::Result<Staged, BackupError> {
        let dir = tempfile::tempdir().unwrap();
        let archive = archive_with(dir.path(), manifest, with_db);
        let scratch = dir.path().join("scratch");
        std::fs::create_dir(&scratch).unwrap();
        unpack(&archive, &scratch)
    }

    #[test]
    fn a_manifest_field_that_is_not_text_is_ignored() {
        let staged = unpacked(
            r#"{"app": "kisetsu", "format": 1, "exported_at": 5, "theme": ["dark"]}"#,
            true,
        )
        .unwrap();
        assert_eq!(staged.exported_at, None);
        assert_eq!(staged.theme, None);
        let staged = unpacked(
            r#"{"app": "kisetsu", "format": 1, "exported_at": "2026-01-02T03:04:05+00:00", "theme": "light"}"#,
            true,
        )
        .unwrap();
        assert_eq!(
            staged.exported_at.as_deref(),
            Some("2026-01-02T03:04:05+00:00")
        );
        assert_eq!(staged.theme.as_deref(), Some("light"));
        let staged = unpacked(r#"{"app": "kisetsu", "format": 1, "theme": "pink"}"#, true).unwrap();
        assert_eq!(staged.theme, None);
    }

    #[test]
    fn a_manifest_that_does_not_name_this_app_or_a_format_is_refused() {
        for manifest in [
            r#"{"app": "other", "format": 1}"#,
            r#"{"app": "kisetsu"}"#,
            r#"{"app": "kisetsu", "format": "1"}"#,
            r#"{"app": "other", "format": 99}"#,
            r#"["kisetsu", 1]"#,
        ] {
            assert!(
                matches!(unpacked(manifest, true), Err(BackupError::NotABackup)),
                "{manifest}"
            );
        }
    }

    #[test]
    fn a_newer_format_is_told_apart_only_once_the_database_is_there() {
        let newer = r#"{"app": "kisetsu", "format": 99}"#;
        assert!(matches!(
            unpacked(newer, true),
            Err(BackupError::FromNewerRelease)
        ));
        assert!(matches!(
            unpacked(newer, false),
            Err(BackupError::NotABackup)
        ));
    }
}
