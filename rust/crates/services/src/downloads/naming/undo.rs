//! A durable record of paths Kisetsu changed, separate from the release title.
//! Persist intentions before the API write. Recovery checks the torrent's actual
//! file list, including when a previous process stopped halfway through a batch.
use super::*;
use std::collections::BTreeMap;

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Change {
    at: String,
    files: Vec<(String, String)>,
}

#[derive(Default, Debug, Serialize, Deserialize)]
struct Journal {
    hash: String,
    changes: Vec<Change>,
    status: String,
    #[serde(default)]
    restoring: Vec<(String, String)>,
    #[serde(default)]
    checks: u8,
}

fn load(ctx: &Context<'_>, dl: &Download) -> Result<Journal> {
    let raw = get_state(ctx.conn, &format!("journal:{}", video_key(dl)), "")?;
    if raw.is_empty() {
        return Ok(Journal::default());
    }
    serde_json::from_str(&raw).map_err(|_| Error::Invalid("Unreadable rename history".into()))
}

fn save(ctx: &Context<'_>, dl: &Download, j: &Journal) -> Result<()> {
    set_state(
        ctx.conn,
        &format!("journal:{}", video_key(dl)),
        &serde_json::json!(j).to_string(),
    )
}

pub(super) fn record(ctx: &Context<'_>, dl: &Download, p: &Plan) -> Result<()> {
    let mut j = load(ctx, dl)?;
    if !j.hash.is_empty() && j.hash != p.hash {
        return Err(Error::Invalid("Torrent identity changed".into()));
    }
    j.hash = p.hash.clone();
    j.restoring.clear();
    j.checks = 0;
    let mut files = vec![(p.old.clone(), p.new.clone())];
    files.extend(p.subtitles.clone());
    if j.changes.is_empty() {
        let original = get_state(ctx.conn, &format!("original:{}", video_key(dl)), "")?;
        let path = with_name(&p.old, &original);
        if !original.is_empty() && path != p.old {
            j.changes.push(Change {
                at: String::new(),
                files: vec![(path, p.old.clone())],
            });
        }
    }
    j.changes.push(Change {
        at: ctx.now.to_string(),
        files,
    });
    j.status = "Requested".into();
    save(ctx, dl, &j)
}

pub(super) fn all_confirmed(ctx: &Context<'_>, dl: &Download, files: &[String]) -> Result<bool> {
    let j = load(ctx, dl)?;
    Ok(j.changes.last().is_none_or(|step| {
        step.files
            .iter()
            .all(|(old, new)| files.contains(new) && !files.contains(old))
    }))
}

pub(super) fn status(ctx: &Context<'_>, dl: &Download, status: &str) -> Result<()> {
    let mut j = load(ctx, dl)?;
    j.status = status.to_owned();
    save(ctx, dl, &j)
}

fn with_name(path: &str, name: &str) -> String {
    path.rsplit_once('/')
        .map_or_else(|| name.to_owned(), |(dir, _)| format!("{dir}/{name}"))
}

fn tracked(ctx: &Context<'_>) -> Result<Vec<Download>> {
    Ok(Download::select(
        ctx.conn,
        "WHERE state='DONE' AND info_hash IS NOT NULL AND id IN (SELECT CAST(substr(key,16) AS INTEGER) FROM app_state WHERE key GLOB 'original:video:*') ORDER BY id DESC",
        [],
    )?)
}

pub fn history(ctx: &Context<'_>) -> Result<serde_json::Value> {
    let mut rows = Vec::new();
    for dl in tracked(ctx)? {
        let original = get_state(ctx.conn, &format!("original:{}", video_key(&dl)), "")?;
        if original.is_empty() {
            continue;
        }
        let j = load(ctx, &dl)?;
        let queued = !get_state(ctx.conn, &format!("undo:{}", video_key(&dl)), "")?.is_empty();
        rows.push(serde_json::json!({"id":dl.id,"original":original,"changes":j.changes,"status":j.status,"queued":queued}));
    }
    Ok(serde_json::json!(rows))
}

pub fn enqueue(ctx: &Context<'_>, only: Option<i64>) -> Result<usize> {
    let mut count = 0;
    for dl in tracked(ctx)? {
        if only.is_some() && only != dl.id {
            continue;
        }
        let key = video_key(&dl);
        if get_state(ctx.conn, &format!("original:{key}"), "")?.is_empty()
            || load(ctx, &dl)?.status == "Restored"
        {
            continue;
        }
        if let Some(hash) = &dl.info_hash {
            set_state(ctx.conn, &format!("undo:{key}"), hash)?;
            count += 1;
        }
    }
    Ok(count)
}

fn restore_paths(
    ctx: &Context<'_>,
    dl: &Download,
    files: &HashSet<String>,
) -> Result<Vec<(String, String)>> {
    let j = load(ctx, dl)?;
    if !j.hash.is_empty() && Some(&j.hash) != dl.info_hash.as_ref() {
        return Err(Error::Invalid("Torrent identity changed".into()));
    }
    if j.changes.is_empty() {
        // Earlier installations saved the video basename and, for batches, its last path.
        let current = if dl.batch {
            get_state(ctx.conn, &format!("batch-path:{}", video_key(dl)), "")?
        } else if files.len() == 1 {
            files.iter().next().cloned().unwrap_or_default()
        } else {
            String::new()
        };
        if !files.contains(&current) {
            return Err(Error::Invalid("Original file cannot be identified".into()));
        }
        let original = get_state(ctx.conn, &format!("original:{}", video_key(dl)), "")?;
        let target = with_name(&current, &original);
        return Ok(if target == current {
            vec![]
        } else {
            vec![(current, target)]
        });
    }
    // Trace each actual path backwards through all template changes. An interrupted
    // request can leave some of the subtitle paths at the previous step.
    let mut changes = Vec::new();
    let mut found_video = false;
    // Restrict recovery to the recorded destinations. A different episode may
    // have taken over an earlier name after switching templates.
    let mut candidates = HashSet::new();
    let mut originals = HashSet::new();
    for change in &j.changes {
        for (old, new) in &change.files {
            if !candidates.contains(old) {
                originals.insert(old);
            }
            candidates.insert(old);
            candidates.insert(new);
        }
    }
    for path in files.iter().filter(|p| candidates.contains(*p)) {
        let mut target = path;
        for change in j.changes.iter().rev() {
            if let Some((old, _)) = change.files.iter().find(|(_, new)| new == target) {
                target = old;
            }
        }
        if j.changes[0]
            .files
            .first()
            .is_some_and(|(first, _)| first == target)
        {
            if found_video {
                return Err(Error::Invalid(
                    "More than one file matches the rename history".into(),
                ));
            }
            found_video = true;
        }
        if !originals.remove(target) {
            return Err(Error::Invalid("Ambiguous path in rename history".into()));
        }
        if target != path {
            changes.push((path.clone(), target.clone()));
        }
    }
    if !found_video {
        return Err(Error::Invalid(
            "Video was moved or renamed outside Kisetsu".into(),
        ));
    }
    if !originals.is_empty() {
        return Err(Error::Invalid(
            "A matching subtitle was moved or renamed outside Kisetsu".into(),
        ));
    }
    Ok(changes)
}

fn restore_group(ctx: &mut Context<'_>, hash: &str, downloads: &[Download]) -> Result<()> {
    for dl in downloads {
        if !get_state(ctx.conn, &format!("verify:{}", video_key(dl)), "")?.is_empty() {
            return Ok(());
        }
    }
    let t = torrent_of(ctx, hash)?.ok_or_else(|| Error::Invalid("Torrent unavailable".into()))?;
    if !t.finished()
        || t.checking()
        || t.errored()
        || !(t.tags.contains(MANAGED_TAG)
            || (!ctx.settings.default_category.is_empty()
                && t.category == ctx.settings.default_category))
    {
        return Err(Error::Invalid(
            "Torrent unavailable or no longer managed".into(),
        ));
    }
    let files: HashSet<_> = ctx.qbit()?.files(hash)?.into_iter().collect();
    // A successful POST may precede the file list update. Poll outstanding
    // moves without sending them again, even across a process restart.
    let mut pending = Vec::new();
    for dl in downloads {
        let j = load(ctx, dl)?;
        if !j.restoring.is_empty() {
            pending.push((dl, j));
        }
    }
    if pending.iter().any(|(_, j)| {
        j.restoring
            .iter()
            .any(|(old, new)| files.contains(old) || !files.contains(new))
    }) {
        for (dl, mut j) in pending {
            if j.checks >= 4 {
                return Err(Error::Invalid(
                    "Restoration unconfirmed. Check the torrent and retry.".into(),
                ));
            }
            j.checks += 1;
            save(ctx, dl, &j)?;
        }
        return Ok(());
    }
    let mut work = Vec::new();
    let mut targets = HashSet::new();
    let mut sources = HashSet::new();
    for dl in downloads {
        let ep = episode_of(ctx, dl.episode_id)?
            .ok_or_else(|| Error::Invalid("Episode no longer tracked".into()))?;
        if ep.current_download_id != dl.id
            || active_download(ctx, &ep)?.is_some()
            || dl.end_reason.is_some()
            || (!dl.batch && torrent_shared(ctx, dl, hash)?)
        {
            return Err(Error::Invalid(
                "Episode is no longer current or is being replaced".into(),
            ));
        }
        if let Some((_, j)) = pending.iter().find(|(d, _)| d.id == dl.id) {
            work.push((dl, j.restoring.clone()));
            continue;
        }
        let moves = restore_paths(ctx, dl, &files)?;
        for (old, new) in &moves {
            if !safe_path(old)
                || !safe_path(new)
                || old.rsplit_once('/').map(|x| x.0) != new.rsplit_once('/').map(|x| x.0)
                || !targets.insert(new.to_lowercase())
                || !sources.insert(old.clone())
                || files.iter().any(|f| f.eq_ignore_ascii_case(new))
                || occupied(ctx, &t, old, new)?
            {
                return Err(Error::Invalid(format!("Cannot safely restore {new}")));
            }
        }
        work.push((dl, moves));
    }
    let mut requests = Vec::new();
    for (dl, moves) in &work {
        if moves.is_empty() || pending.iter().any(|(d, _)| d.id == dl.id) {
            continue;
        }
        let mut j = load(ctx, dl)?;
        j.restoring = moves.clone();
        j.status = "Waiting for qBittorrent".into();
        save(ctx, dl, &j)?;
        requests.extend(moves.iter());
    }
    if !requests.is_empty() {
        ctx.checkpoint()?;
        for (old, new) in requests {
            ctx.qbit()?.rename_file(hash, old, new)?;
        }
        let after: HashSet<_> = ctx.qbit()?.files(hash)?.into_iter().collect();
        if work
            .iter()
            .flat_map(|(_, m)| m)
            .any(|(old, new)| !after.contains(new) || after.contains(old))
        {
            return Ok(());
        }
    }
    for (dl, moves) in work {
        let key = video_key(dl);
        let mut j = load(ctx, dl)?;
        if !moves.is_empty() {
            if j.changes.is_empty() {
                j.changes.push(Change {
                    at: String::new(),
                    files: moves.iter().map(|(a, b)| (b.clone(), a.clone())).collect(),
                });
            }
            j.changes.push(Change {
                at: ctx.now.to_string(),
                files: moves.clone(),
            });
        }
        j.restoring.clear();
        j.checks = 0;
        j.status = "Restored".into();
        j.hash = hash.to_owned();
        save(ctx, dl, &j)?;
        let base = get_state(ctx.conn, &format!("original:{key}"), "")?;
        if dl.batch {
            let last = get_state(ctx.conn, &format!("batch-path:{key}"), "")?;
            let path = moves
                .iter()
                .find(|(_, n)| library::is_video_file(n))
                .map(|(_, n)| n.clone())
                .unwrap_or_else(|| with_name(&last, &base));
            set_state(ctx.conn, &format!("batch-path:{key}"), &path)?;
        }
        for prefix in ["confirm:", "undo:"] {
            ctx.conn.execute(
                "DELETE FROM app_state WHERE key=?",
                [format!("{prefix}{key}")],
            )?;
        }
    }
    Ok(())
}

pub(crate) fn run(ctx: &mut Context<'_>) -> Result<bool> {
    let queued = ctx
        .conn
        .prepare_cached(
            "SELECT key,value FROM app_state WHERE key GLOB 'undo:video:*' AND value IN
        (SELECT DISTINCT value FROM app_state WHERE key GLOB 'undo:video:*' LIMIT 12)",
        )?
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    if queued.is_empty() {
        return Ok(false);
    }
    let mut groups: BTreeMap<String, Vec<Download>> = BTreeMap::new();
    for (key, hash) in queued {
        let id = key.split(':').nth(2).and_then(|n| n.parse().ok());
        if let Some(dl) = download_of(ctx, id)?.filter(|dl| {
            dl.state == DownloadState::Done
                && dl.info_hash.as_ref() == Some(&hash)
                && format!("undo:{}", video_key(dl)) == key
        }) {
            groups.entry(hash).or_default().push(dl);
        } else {
            ctx.conn
                .execute("DELETE FROM app_state WHERE key=?", [key])?;
        }
    }
    for (hash, downloads) in groups {
        match restore_group(ctx, &hash, &downloads) {
            Ok(()) => {}
            Err(
                e @ (Error::Database(_)
                | Error::Qbit(QbitError::Unavailable(_) | QbitError::Auth(_))),
            ) => return Err(e),
            Err(error) => {
                for dl in &downloads {
                    let mut j = load(ctx, dl)?;
                    j.restoring.clear();
                    j.checks = 0;
                    j.status = error.to_string();
                    save(ctx, dl, &j)?;
                    ctx.conn.execute(
                        "DELETE FROM app_state WHERE key=?",
                        [format!("undo:{}", video_key(dl))],
                    )?;
                }
                warn!("Rename restore: {error}");
            }
        }
        ctx.checkpoint()?;
    }
    ctx.emit(&["settings", "episodes"]);
    Ok(ctx
        .conn
        .prepare_cached("SELECT 1 FROM app_state WHERE key GLOB 'undo:video:*'")?
        .exists([])?)
}
