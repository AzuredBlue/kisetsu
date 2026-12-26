//! Rename only the current, independently owned episode through qBittorrent.
use super::*;
pub mod titles;
pub mod undo;
use kisetsu_domain::parsing::{
    media_tags, parse_release_title, release_resolution, release_season, without_season,
};
use serde::{Deserialize, Serialize};

pub const DEFAULT: &str = "{name} {season} - {episode}";
/// How long a replacement waits for its name: qBittorrent deletes the previous release's files in
/// the background, and until then the name is taken.
const NAME_WAIT: SignedDuration = SignedDuration::from_mins(1);
pub fn enabled(ctx: &Context<'_>) -> Result<bool> {
    Ok(get_state(ctx.conn, "rename_files", "0")? == "1")
}
pub fn set_enabled(ctx: &Context<'_>, on: bool) -> Result<()> {
    if !on {
        undo::enqueue(ctx, None)?;
        ctx.conn
            .execute("DELETE FROM app_state WHERE key GLOB 'rename:*'", [])?;
    }
    set_state(ctx.conn, "rename_files", if on { "1" } else { "0" })
}

pub fn template(ctx: &Context<'_>) -> Result<String> {
    get_state(ctx.conn, "rename_template", DEFAULT)
}

/// Output numbering is independent from the feed offset used for matching releases.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rules {
    pub name: String,
    pub season: Option<i64>,
    pub offset: i64,
    #[serde(default)]
    pub template: String,
}

fn rules_key(show: &Show) -> String {
    format!("filenames:{}", show.anilist_id)
}

pub fn rules(ctx: &Context<'_>, show: &Show) -> Result<Rules> {
    let saved = get_state(ctx.conn, &rules_key(show), "")?;
    if saved.is_empty() {
        return Ok(Rules::default());
    }
    // Ignore the retired field on previously saved shows.
    let mut value: serde_json::Value = serde_json::from_str(&saved)
        .map_err(|_| Error::Invalid("Invalid saved filename settings".into()))?;
    if let Some(fields) = value.as_object_mut() {
        fields.remove("quality");
    }
    serde_json::from_value(value)
        .map_err(|_| Error::Invalid("Invalid saved filename settings".into()))
}

pub fn save_rules(ctx: &Context<'_>, show: &Show, rules: &Rules) -> Result<()> {
    if !rules.template.is_empty() {
        validate(&rules.template)?;
    }
    if rules.name.len() > 200
        || rules.name.chars().any(char::is_control)
        || rules.season.is_some_and(|n| !(0..=999).contains(&n))
        || !(-9999..=9999).contains(&rules.offset)
    {
        return Err(Error::Invalid(
            "Use a short name (200 bytes maximum), season 0–999 and offset −9999 to 9999.".into(),
        ));
    }
    let key = rules_key(show);
    if *rules == Rules::default() {
        ctx.conn
            .execute("DELETE FROM app_state WHERE key=?", [key])?;
    } else {
        set_state(ctx.conn, &key, &serde_json::json!(rules).to_string())?;
    }
    Ok(())
}

const TOKENS: [&str; 20] = [
    "name",
    "season",
    "episode",
    "group",
    "resolution",
    "year",
    "version",
    "anilist",
    "source",
    "codec",
    "audio",
    "language",
    "media_source",
    "title",
    "episode:1",
    "episode:02",
    "episode:03",
    "source:1",
    "source:02",
    "source:03",
];
pub fn validate(pattern: &str) -> Result<()> {
    let literal = TOKENS.iter().fold(pattern.to_owned(), |s, k| {
        s.replace(&format!("{{{k}}}"), "")
    });
    if pattern.len() > 200
        || literal.contains(['{', '}', '/', '\\', ':', '*', '?', '"', '<', '>', '|'])
        || literal.chars().any(char::is_control)
        || ![
            "{episode}",
            "{episode:1}",
            "{episode:02}",
            "{episode:03}",
            "{source}",
            "{source:1}",
            "{source:02}",
            "{source:03}",
        ]
        .iter()
        .any(|token| pattern.contains(token))
    {
        return Err(Error::Invalid("Use {episode} or {source}, known filename tokens and no path or reserved characters (200 bytes maximum).".into()));
    }
    Ok(())
}

fn render(
    pattern: &str,
    show: &Show,
    ctx: &Context<'_>,
    dl: &Download,
    episode: i64,
    original: &str,
    rules: &Rules,
) -> Result<String> {
    validate(pattern)?;
    let file = parse_release_title(original);
    let release = parse_release_title(&dl.title);
    let batch = dl.batch || release.batch || release.pair.is_some();
    if file.batch
        || file.pair.is_some()
        || [file.episode, if batch { None } else { release.episode }]
            .into_iter()
            .flatten()
            .any(|n| n != episode && Some(n) != dl.source_episode)
    {
        return Err(Error::Invalid(
            "Release or filename disagrees with the matched episode".into(),
        ));
    }
    let output = episode
        .checked_add(if pattern.contains("{episode") {
            rules.offset
        } else {
            0
        })
        .filter(|n| *n > 0)
        .ok_or_else(|| {
            Error::Invalid("Episode offset would produce a non-positive episode".into())
        })?;
    let mut name = show.title(&ctx.settings.title_language);
    let mut seasons = BTreeSet::new();
    seasons.extend(file.named_season);
    seasons.extend(release.named_season);
    seasons.extend(file.season);
    seasons.extend(release.season);
    for title in [show.title_english.as_deref(), show.title_romaji.as_deref()]
        .into_iter()
        .flatten()
    {
        seasons.extend(release_season(title));
    }
    if let Some(season) = rules.season {
        seasons = BTreeSet::from([season]);
    }
    if seasons.len() > 1 {
        return Err(Error::Invalid("Conflicting season numbers".into()));
    }
    if pattern.contains("{season}") && !seasons.is_empty() {
        name = without_season(&name);
    }
    if !rules.name.trim().is_empty() {
        name = rules.name.trim().to_owned();
    }
    let source = if batch {
        file.episode
    } else {
        dl.source_episode.or(file.episode).or(release.episode)
    }
    .unwrap_or(episode);
    let tags = media_tags(original);
    let fallback = media_tags(&dl.title);
    let pick = |a: &str, b: &str| {
        if a.is_empty() {
            b.to_owned()
        } else {
            a.to_owned()
        }
    };
    let values = [
        name,
        seasons
            .first()
            .map(|n| format!("S{n:02}"))
            .unwrap_or_default(),
        format!("{output:02}"),
        file.release_group
            .or(release.release_group)
            .or_else(|| {
                dl.release_group
                    .clone()
                    .filter(|g| !g.eq_ignore_ascii_case("dl"))
            })
            .unwrap_or_default(),
        release_resolution(original)
            .or_else(|| release_resolution(&dl.title))
            .map(|n| format!("{n}p"))
            .unwrap_or_default(),
        show.season_year.map(|n| n.to_string()).unwrap_or_default(),
        version_label(dl.version),
        show.anilist_id.to_string(),
        format!("{source:02}"),
        pick(tags.codec, fallback.codec),
        pick(tags.audio, fallback.audio),
        pick(&tags.language, &fallback.language),
        pick(tags.media_source, fallback.media_source),
        if pattern.contains("{title}") {
            titles::lookup(ctx, show.anilist_id, episode)?
        } else {
            String::new()
        },
        output.to_string(),
        format!("{output:02}"),
        format!("{output:03}"),
        source.to_string(),
        format!("{source:02}"),
        format!("{source:03}"),
    ];
    expand(pattern, &values)
}

fn version_label(version: i64) -> String {
    if version > 1 {
        format!("v{version}")
    } else {
        String::new()
    }
}

pub fn sample(
    pattern: &str,
    name: &str,
    season: &str,
    offset: &str,
    custom: bool,
) -> Result<String> {
    validate(pattern)?;
    let number = offset.parse::<i64>().unwrap_or_default().saturating_add(3);
    if number < 1 && pattern.contains("{episode") {
        return Err(Error::Invalid(
            "This offset would skip example episode 03.".into(),
        ));
    }
    let name = if name.is_empty() {
        "Blue Box Season 2"
    } else {
        name
    };
    let season = season
        .parse::<i64>()
        .ok()
        .or_else(|| if custom { None } else { release_season(name) });
    let name = if !custom && pattern.contains("{season}") && season.is_some() {
        without_season(name)
    } else {
        name.to_owned()
    };
    let values = [
        name,
        season.map(|n| format!("S{n:02}")).unwrap_or_default(),
        format!("{number:02}"),
        "VARYG".into(),
        "1080p".into(),
        "2026".into(),
        version_label(1),
        "189123".into(),
        "03".into(),
        "H.264".into(),
        "DDP".into(),
        "Dual".into(),
        "WEB-DL".into(),
        "They're One and the Same".into(),
        number.to_string(),
        format!("{number:02}"),
        format!("{number:03}"),
        "3".into(),
        "03".into(),
        "003".into(),
    ];
    Ok(format!("{}.mkv", expand(pattern, &values)?))
}

fn expand(pattern: &str, values: &[String; TOKENS.len()]) -> Result<String> {
    // Expand once, so braces in a title cannot introduce tokens.
    let mut parts = pattern.split('{');
    let mut out = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        let Some((token, rest)) = part.split_once('}') else {
            return Err(Error::Invalid("Invalid token".into()));
        };
        let Some(index) = TOKENS.iter().position(|k| *k == token) else {
            return Err(Error::Invalid("Unknown token".into()));
        };
        if values[index].is_empty() && out.ends_with(" - ") {
            out.truncate(out.len() - 3);
        }
        out.push_str(&values[index]);
        out.push_str(rest);
    }
    Ok(sanitize_folder_name(
        &out.replace("[]", "").replace("()", ""),
    ))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Plan {
    automatic: bool,
    series_id: i64,
    series: String,
    pub id: i64,
    hash: String,
    folder: String,
    pub old: String,
    pub new: String,
    pub numbering: Option<String>,
    pub subtitles: Vec<(String, String)>,
}

/// A batch is safe only when every video has one owner and every current
/// episode has one video. Keep the mapping after an offset changes its number.
fn batch_path<'a>(
    ctx: &Context<'_>,
    dl: &Download,
    ep: &Episode,
    hash: &str,
    files: &'a [String],
) -> Result<&'a String> {
    let ambiguous =
        || Error::Invalid("Batch needs one uniquely numbered video per current episode".into());
    let members = Download::select(
        ctx.conn,
        "WHERE info_hash = ? AND state NOT IN ('CANCELED','SUPERSEDED')",
        [hash],
    )?;
    let mut remaining: HashSet<_> = files
        .iter()
        .filter(|f| library::is_video_file(f) && !extra(f))
        .collect();
    if members.len() < 2 || members.len() != remaining.len() {
        return Err(ambiguous());
    }

    let mut wanted = HashMap::new();
    let mut selected = None;
    for member in members {
        let episode = episode_of(ctx, member.episode_id)?.ok_or_else(ambiguous)?;
        if !member.batch
            || member.state != DownloadState::Done
            || member.end_reason.is_some()
            || episode.show_id != ep.show_id
            || episode.current_download_id != member.id
            || active_download(ctx, &episode)?.is_some()
        {
            return Err(ambiguous());
        }
        let saved = get_state(ctx.conn, &format!("batch-path:{}", video_key(&member)), "")?;
        if saved.is_empty() {
            if wanted.insert(episode.number, member.id).is_some() {
                return Err(ambiguous());
            }
        } else {
            let path = remaining.take(&saved).ok_or_else(ambiguous)?;
            if member.id == dl.id {
                selected = Some(path);
            }
        }
    }
    for path in remaining {
        let name = path.rsplit('/').next().ok_or_else(ambiguous)?;
        let number = kisetsu_domain::parsing::batch_file_episode(name).ok_or_else(ambiguous)?;
        if wanted.remove(&number).ok_or_else(ambiguous)? == dl.id {
            selected = Some(path);
        }
    }
    if !wanted.is_empty() {
        return Err(ambiguous());
    }
    selected.ok_or_else(ambiguous)
}

fn safe_path(path: &str) -> bool {
    !path.contains(['\\', ':'])
        && !path.chars().any(char::is_control)
        && !path.split('/').any(|p| matches!(p, "" | "." | ".."))
}

fn occupied(ctx: &mut Context<'_>, t: &Torrent, old: &str, new: &str) -> Result<bool> {
    let path = Path::new(&t.save_path).join(new);
    let source = Path::new(&t.save_path).join(old);
    Ok(path.symlink_metadata().is_ok()
        || ctx.qbit()?.torrents().values().any(|other| {
            other.hash != t.hash
                && !other.content_path.is_empty()
                && [path.as_path(), source.as_path()]
                    .iter()
                    .any(|file| file.starts_with(&other.content_path))
        }))
}

fn extra(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let mut parts = lower.rsplit('/');
    let base = parts.next().unwrap_or_default();
    parts.any(|dir| {
        matches!(
            dir,
            "extras"
                | "specials"
                | "bonus"
                | "featurettes"
                | "trailers"
                | "creditless"
                | "fonts"
                | "samples"
                | "ncop"
                | "nced"
        )
    }) || base
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|word| {
            matches!(
                word.trim_end_matches(|c: char| c.is_ascii_digit()),
                "ncop" | "nced" | "trailer" | "sample" | "creditless" | "ova" | "oad" | "pv"
            )
        })
}

fn subtitles(files: &[String], old: &str, new: &str) -> Result<Vec<(String, String)>> {
    let Some((stem, _)) = old.rsplit_once('.') else {
        return Ok(vec![]);
    };
    let Some((dest, _)) = new.rsplit_once('.') else {
        return Ok(vec![]);
    };
    let mut moves = Vec::new();
    for file in files {
        let Some((base, ext)) = file.rsplit_once('.') else {
            continue;
        };
        if !matches!(
            ext.to_ascii_lowercase().as_str(),
            "srt" | "ass" | "ssa" | "vtt" | "sub" | "idx" | "sup" | "smi"
        ) {
            continue;
        }
        let (parent, name) = stem
            .rsplit_once('/')
            .map_or(("", stem), |(p, n)| (&stem[..p.len() + 1], n));
        let Some(relative) = base.strip_prefix(parent) else {
            continue;
        };
        let (subdir, subname) = relative
            .rsplit_once('/')
            .map_or(("", relative), |(p, n)| (&relative[..p.len() + 1], n));
        if !subdir.is_empty()
            && !matches!(
                subdir
                    .split('/')
                    .next()
                    .unwrap_or_default()
                    .to_ascii_lowercase()
                    .as_str(),
                "subtitles" | "subs" | "sub"
            )
        {
            continue;
        }
        let Some(suffix) = subname.strip_prefix(name) else {
            continue;
        };
        if (!suffix.is_empty() && !suffix.starts_with(['.', ' ', '-', '_'])) || suffix.contains('/')
        {
            continue;
        }
        // A shorter stem must not claim another video's subtitles.
        if files
            .iter()
            .filter(|v| library::is_video_file(v))
            .filter_map(|v| v.rsplit_once('.'))
            .any(|(s, _)| {
                s.len() > stem.len()
                    && s.strip_prefix(parent)
                        .is_some_and(|other| subname.starts_with(other))
            })
        {
            continue;
        }
        let dest = dest.rsplit('/').next().unwrap_or(dest);
        let target = format!("{parent}{subdir}{dest}{suffix}.{ext}");
        if !safe_path(file)
            || !safe_path(&target)
            || target.rsplit('/').next().is_some_and(|s| s.len() > 255)
            || files.iter().any(|f| f.eq_ignore_ascii_case(&target))
        {
            return Err(Error::Invalid(format!(
                "Cannot safely rename subtitle {file}"
            )));
        }
        moves.push((file.clone(), target));
    }
    moves.sort();
    Ok(moves)
}

fn plan(ctx: &mut Context<'_>, id: i64) -> Result<Option<Plan>> {
    let Some(dl) = download_of(ctx, Some(id))? else {
        return Ok(None);
    };
    if dl.state != DownloadState::Done
        || dl.end_reason.is_some()
        || !get_state(ctx.conn, &format!("verify:{}", video_key(&dl)), "")?.is_empty()
        || !get_state(ctx.conn, &format!("undo:{}", video_key(&dl)), "")?.is_empty()
    {
        return Ok(None);
    }
    let Some(hash) = dl.info_hash.as_deref() else {
        return Ok(None);
    };
    let Some(t) = torrent_of(ctx, hash)? else {
        return Ok(None);
    };
    let category = &ctx.settings.default_category;
    let managed = t.tags.contains(MANAGED_TAG) || (!category.is_empty() && t.category == *category);
    if !managed
        || !t.finished()
        || t.errored()
        || t.checking()
        || (!dl.batch && torrent_shared(ctx, &dl, hash)?)
    {
        return Ok(None);
    }
    let Some(ep) = episode_of(ctx, dl.episode_id)? else {
        return Ok(None);
    };
    if ep.current_download_id != Some(id) || active_download(ctx, &ep)?.is_some() {
        return Ok(None);
    }
    let Some(show) = show_of(ctx, ep.show_id)? else {
        return Ok(None);
    };
    let files = ctx.qbit()?.files(hash)?;
    let old = if dl.batch {
        batch_path(ctx, &dl, &ep, hash, &files)?
    } else if let [only] = files
        .iter()
        .filter(|f| library::is_video_file(f) && !extra(f))
        .collect::<Vec<_>>()
        .as_slice()
    {
        if is_batch_download(&dl) {
            return Ok(None);
        }
        *only
    } else {
        return Ok(None);
    };
    if !library::is_video_file(old)
        || old.contains(['\\', ':'])
        || old.split('/').any(|p| matches!(p, "" | "." | ".."))
    {
        return Ok(None);
    }
    let (parent, base) = old
        .rsplit_once('/')
        .map_or(("", old.as_str()), |(p, b)| (&old[..p.len() + 1], b));
    let Some((_, ext)) = base.rsplit_once('.') else {
        return Ok(None);
    };
    let original = get_state(ctx.conn, &format!("original:{}", video_key(&dl)), base)?;
    let rules = rules(ctx, &show)?;
    let pattern = if rules.template.is_empty() {
        template(ctx)?
    } else {
        rules.template.clone()
    };
    let stem = render(&pattern, &show, ctx, &dl, ep.number, &original, &rules)?;
    let file = format!("{stem}.{ext}");
    if file.len() > 255 || file.chars().any(char::is_control) || file.contains(['/', '\\']) {
        return Err(Error::Invalid("Unsafe or oversized filename".into()));
    }
    let new = format!("{parent}{file}");
    if old == &new {
        return Ok(None);
    }
    if files.iter().any(|other| other.eq_ignore_ascii_case(&new)) || occupied(ctx, &t, old, &new)? {
        return Err(Error::Invalid(
            "Destination exists or another torrent shares the file".into(),
        ));
    }
    let subtitles = subtitles(&files, old, &new)?;
    for (from, to) in &subtitles {
        if occupied(ctx, &t, from, to)? {
            return Err(Error::Invalid(format!(
                "Subtitle destination occupied: {to}"
            )));
        }
    }
    let source_number = parse_release_title(&original).episode.or(dl.source_episode);
    let output = ep.number + rules.offset;
    let numbering = source_number
        .filter(|n| pattern.contains("{episode") && *n != output)
        .map(|n| format!("Release {n:02} → episode {output:02}"));
    Ok(Some(Plan {
        automatic: enabled(ctx)?,
        series_id: show.anilist_id,
        series: show.title(&ctx.settings.title_language),
        subtitles,
        numbering,
        id,
        hash: hash.to_owned(),
        folder: t.save_path,
        old: old.clone(),
        new,
    }))
}

// False means qBittorrent accepted the writes but has yet to publish the new paths.
fn execute(ctx: &mut Context<'_>, p: &Plan) -> Result<bool> {
    let dl = download_of(ctx, Some(p.id))?
        .ok_or_else(|| Error::Invalid("Download no longer tracked".into()))?;
    let key = video_key(&dl);
    let original = format!("original:{key}");
    if get_state(ctx.conn, &original, "")?.is_empty() {
        set_state(
            ctx.conn,
            &original,
            p.old.rsplit('/').next().unwrap_or_default(),
        )?;
    }
    undo::record(ctx, &dl, p)?;
    ctx.checkpoint()?;
    for (old, new) in
        std::iter::once((&p.old, &p.new)).chain(p.subtitles.iter().map(|(a, b)| (a, b)))
    {
        if let Err(error) = ctx.qbit()?.rename_file(&p.hash, old, new) {
            undo::status(ctx, &dl, &format!("Rename failed: {error}"))?;
            ctx.checkpoint()?;
            return Err(error.into());
        }
    }
    // A successful POST may precede the actual disk rename. Do not cache an
    // unverified destination while qBittorrent still reports the old path.
    let confirmation = format!("confirm:{key}");
    set_state(ctx.conn, &confirmation, &p.new)?;
    set_state(ctx.conn, &format!("verify:{key}"), "4")?;
    ctx.checkpoint()?;
    match confirmed(ctx, &dl, &p.hash) {
        // The write succeeded. Retry only the read in the background.
        Err(Error::Qbit(_)) => Ok(false),
        result => result,
    }
}

fn confirmed(ctx: &mut Context<'_>, dl: &Download, hash: &str) -> Result<bool> {
    let key = video_key(dl);
    let confirmation = format!("confirm:{key}");
    let expected = get_state(ctx.conn, &confirmation, "")?;
    if expected.is_empty() {
        return Ok(true);
    }
    let files = ctx.qbit()?.files(hash)?;
    if !files.contains(&expected) || !undo::all_confirmed(ctx, dl, &files)? {
        return Ok(false);
    }
    if dl.batch {
        set_state(ctx.conn, &format!("batch-path:{key}"), &expected)?;
    }
    undo::status(ctx, dl, "Renamed")?;
    ctx.conn.execute(
        "DELETE FROM app_state WHERE key IN (?,?)",
        [confirmation, format!("verify:{key}")],
    )?;
    Ok(true)
}

pub fn preview(ctx: &mut Context<'_>) -> Result<serde_json::Value> {
    ctx.qbit()?.sync(false)?;
    let ids = ctx
        .conn
        .prepare(
            "SELECT id FROM downloads WHERE state='DONE' AND info_hash IS NOT NULL ORDER BY id",
        )?
        .query_map([], |r| r.get(0))?
        .collect::<std::result::Result<Vec<i64>, _>>()?;
    let mut plans = Vec::new();
    let mut skipped = 0;
    let mut warnings = Vec::new();
    for id in ids {
        match plan(ctx, id) {
            Ok(Some(p)) => plans.push(p),
            Ok(None) => skipped += 1,
            Err(Error::Invalid(reason)) => {
                skipped += 1;
                if let Some(dl) = download_of(ctx, Some(id))? {
                    warnings.push(format!("{} — {reason}", dl.title));
                }
            }
            Err(e) => return Err(e),
        }
    }
    let mut targets = HashMap::new();
    for p in &plans {
        *targets
            .entry((p.folder.clone(), p.new.to_lowercase()))
            .or_insert(0) += 1;
    }
    plans.retain(|p| {
        if targets[&(p.folder.clone(), p.new.to_lowercase())] > 1 {
            warnings.push(format!("{} — multiple files would become {}", p.old, p.new));
            skipped += 1;
            return false;
        }
        true
    });
    Ok(serde_json::json!({"plans":plans,"skipped":skipped,"warnings":warnings}))
}

pub fn apply(ctx: &mut Context<'_>, p: Plan) -> Result<bool> {
    ctx.qbit()?.sync(false)?;
    if plan(ctx, p.id)?.as_ref() != Some(&p) {
        return Err(Error::Invalid(
            "The proposed rename changed. Preview again.".into(),
        ));
    }
    execute(ctx, &p)
}

// Only re-read outstanding requests. Holding a confirmation prevents
// restoring a torrent while qBittorrent still reports its previous paths.
pub(super) fn verify(ctx: &mut Context<'_>) -> Result<bool> {
    let rows = ctx.conn.prepare_cached("SELECT key,CAST(value AS INTEGER) FROM app_state WHERE key GLOB 'verify:video:*' LIMIT 24")?
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let mut busy = rows.len() == 24;
    for (key, left) in rows {
        let id = key.split(':').nth(2).and_then(|n| n.parse().ok());
        if let Some(dl) = download_of(ctx, id)?.filter(|dl| {
            dl.state == DownloadState::Done && format!("verify:{}", video_key(dl)) == key
        }) {
            let torrents = ctx.qbit()?.torrents();
            if let Some(hash) = dl
                .info_hash
                .as_deref()
                .filter(|h| torrents.contains_key(*h))
            {
                match confirmed(ctx, &dl, hash) {
                    Ok(true) => continue,
                    Err(
                        e @ (Error::Database(_)
                        | Error::Qbit(QbitError::Unavailable(_) | QbitError::Auth(_))),
                    ) => return Err(e),
                    _ if left > 1 => {
                        set_state(ctx.conn, &key, &(left - 1).to_string())?;
                        busy = true;
                        continue;
                    }
                    _ => undo::status(
                        ctx,
                        &dl,
                        "Rename unconfirmed. Check the torrent before retrying.",
                    )?,
                }
            }
        }
        ctx.conn
            .execute("DELETE FROM app_state WHERE key=?", [key])?;
    }
    Ok(busy)
}

/// Renames what has finished; returns whether a replacement still waits for its name.
pub(super) fn pending(ctx: &mut Context<'_>) -> Result<bool> {
    let rows = ctx
        .conn
        .prepare_cached(
            "SELECT CAST(substr(key,8) AS INTEGER), value FROM app_state WHERE key GLOB 'rename:*'",
        )?
        .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    if !rows.is_empty() {
        // A replacement may have just removed the previous torrent at the target.
        ctx.qbit()?.sync(false)?;
    }
    let mut waiting = false;
    for (id, stamp) in rows {
        if enabled(ctx)?
            && let Some(dl) =
                download_of(ctx, Some(id))?.filter(|dl| format_timestamp(dl.created_at) == stamp)
        {
            let may_wait = dl.supersedes_id.is_some()
                && dl
                    .completed_at
                    .is_some_and(|at| ctx.now.duration_since(at) < NAME_WAIT);
            match plan(ctx, id).and_then(|p| p.map_or(Ok(()), |p| execute(ctx, &p).map(|_| ()))) {
                Err(Error::Qbit(QbitError::Unavailable(_) | QbitError::Auth(_))) => continue,
                Err(e @ Error::Database(_)) => return Err(e),
                Err(Error::Invalid(_)) if may_wait => {
                    waiting = true;
                    continue;
                }
                Err(e) => warn!("Skipped rename for download {id}: {e}"),
                Ok(()) => {}
            }
        }
        ctx.conn.execute(
            "DELETE FROM app_state WHERE key=?",
            [format!("rename:{id}")],
        )?;
    }
    Ok(waiting)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn batch_uses_distinct_paths_and_keeps_numbering_across_changes() {
        use crate::context::Caches;
        use crate::fakes::{FakeClock, FakeQbit, START, Seed, anilist_show, article};
        use crate::{ingest, shows};
        let conn = kisetsu_db::store::open_in_memory().unwrap();
        let mut caches = Caches::default();
        let mut qb = FakeQbit::new(FakeClock::new(START));
        let folder = tempfile::tempdir().unwrap();
        let mut seed = Seed::new("Pack", folder.path().display().to_string());
        seed.tags.insert(MANAGED_TAG.into());
        let hash = qb.seed(seed).hash;
        qb.file_names.insert(
            hash.clone(),
            vec![
                "Pack/02.mkv".into(),
                "Pack/01.mkv".into(),
                "Pack/01.en.forced.ass".into(),
                "Pack/Extras/NCOP.mkv".into(),
            ],
        );
        let mut ctx = Context::new(&conn, START, &mut caches)
            .unwrap()
            .with_qbit(&mut qb);
        ctx.settings.base_dir = folder.path().display().to_string();
        ctx.qbit().unwrap().sync(false).unwrap();
        let mut show = shows::show_from_entry(&anilist_show(1, "Test Season 2"), false);
        show.total_episodes = Some(2);
        show.id = Some(show.insert(&conn).unwrap());
        let feed = feeds::add_feed(&mut ctx, "Fixture", "https://fixture.test/rss", None).unwrap();
        let item = ingest::new_item(
            &feed,
            &article("[Group] Test S02 [Batch]", None, None, Some(&hash), None),
            START,
        );
        let custom = Rules {
            name: "Short".into(),
            season: Some(4),
            offset: 10,
            ..Default::default()
        };
        shows::edit_show(
            &mut ctx,
            &mut show,
            &shows::Edit {
                filenames: Some(custom.clone()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(rules(&ctx, &show).unwrap(), custom);
        set_enabled(&ctx, true).unwrap();
        for mut ep in shows::ensure_episodes(&ctx, &show).unwrap() {
            follow_download(
                &mut ctx,
                &mut show,
                &feed,
                &mut ep,
                &item,
                Follow {
                    info_hash: &hash,
                    source_episode: None,
                    supersedes: None,
                },
            )
            .unwrap();
        }
        let list = preview(&mut ctx).unwrap();
        assert_eq!(list["plans"][0]["new"], "Pack/Short S04 - 11.mkv", "{list}");
        assert_eq!(list["plans"][1]["new"], "Pack/Short S04 - 12.mkv");
        pending(&mut ctx).unwrap();
        assert_eq!(
            ctx.qbit().unwrap().files(&hash).unwrap(),
            [
                "Pack/Short S04 - 12.mkv",
                "Pack/Short S04 - 11.mkv",
                "Pack/Short S04 - 11.en.forced.ass",
                "Pack/Extras/NCOP.mkv"
            ]
        );
        assert_eq!(preview(&mut ctx).unwrap()["plans"], serde_json::json!([]));
        save_rules(&ctx, &show, &Rules::default()).unwrap();
        let list = preview(&mut ctx).unwrap();
        assert_eq!(list["plans"][0]["new"], "Pack/Test S02 - 01.mkv", "{list}");
        assert_eq!(list["plans"][1]["new"], "Pack/Test S02 - 02.mkv");
        assert!(
            save_rules(
                &ctx,
                &show,
                &Rules {
                    season: Some(-1),
                    ..Default::default()
                }
            )
            .is_err()
        );
        assert_eq!(rules(&ctx, &show).unwrap(), Rules::default());
        let list = preview(&mut ctx).unwrap();
        let p: Plan = serde_json::from_value(list["plans"][0].clone()).unwrap();
        assert_eq!(p.subtitles[0].1, "Pack/Test S02 - 01.en.forced.ass");
        apply(&mut ctx, p).unwrap();
        let missing = qb.file_names.get_mut(&hash).unwrap().remove(2);
        let mut ctx = Context::new(&conn, START, &mut caches)
            .unwrap()
            .with_qbit(&mut qb);
        set_enabled(&ctx, false).unwrap();
        assert!(!undo::run(&mut ctx).unwrap());
        assert!(
            undo::history(&ctx).unwrap()[0]["status"]
                .as_str()
                .unwrap()
                .contains("subtitle")
        );
        qb.file_names.get_mut(&hash).unwrap().insert(2, missing);
        let mut ctx = Context::new(&conn, START, &mut caches)
            .unwrap()
            .with_qbit(&mut qb);
        set_enabled(&ctx, true).unwrap();
        let blocked = folder.path().join("Pack/01.mkv");
        std::fs::create_dir(blocked.parent().unwrap()).unwrap();
        std::fs::write(&blocked, b"existing").unwrap();
        set_enabled(&ctx, false).unwrap();
        assert!(!enabled(&ctx).unwrap());
        assert_eq!(undo::history(&ctx).unwrap()[0]["queued"], true);
        assert!(!undo::run(&mut ctx).unwrap());
        assert!(
            undo::history(&ctx).unwrap()[0]["status"]
                .as_str()
                .unwrap()
                .contains("Cannot safely restore")
        );
        assert_eq!(
            ctx.qbit().unwrap().files(&hash).unwrap()[0],
            "Pack/Short S04 - 12.mkv"
        );
        std::fs::remove_file(blocked).unwrap();
        assert_eq!(undo::enqueue(&ctx, None).unwrap(), 2);
        qb.hold_renames = true;
        let mut ctx = Context::new(&conn, START, &mut caches)
            .unwrap()
            .with_qbit(&mut qb);
        assert!(undo::run(&mut ctx).unwrap());
        assert!(undo::run(&mut ctx).unwrap());
        assert_eq!(qb.deferred_renames.len(), 3);
        qb.hold_renames = false;
        let requests = std::mem::take(&mut qb.deferred_renames);
        let mut ctx = Context::new(&conn, START, &mut caches)
            .unwrap()
            .with_qbit(&mut qb);
        for (torrent, from, to) in requests {
            ctx.qbit()
                .unwrap()
                .rename_file(&torrent, &from, &to)
                .unwrap();
        }
        assert!(!undo::run(&mut ctx).unwrap());
        let names = ctx.qbit().unwrap().files(&hash).unwrap();
        assert_eq!(names[0], "Pack/02.mkv");
        assert_eq!(names[1], "Pack/01.mkv");
        assert_eq!(names[2], "Pack/01.en.forced.ass");
        assert_eq!(names[3], "Pack/Extras/NCOP.mkv");
        assert_eq!(undo::enqueue(&ctx, None).unwrap(), 0);
        // Re-enable on a previously restored batch and undo a second time.
        set_enabled(&ctx, true).unwrap();
        let plans = preview(&mut ctx).unwrap()["plans"]
            .as_array()
            .unwrap()
            .clone();
        assert_eq!(plans.len(), 2);
        // The POST succeeds while the file list is still stale, including subtitles.
        qb.hold_renames = true;
        let mut ctx = Context::new(&conn, START, &mut caches)
            .unwrap()
            .with_qbit(&mut qb);
        for plan in plans {
            assert!(!apply(&mut ctx, serde_json::from_value(plan).unwrap()).unwrap());
        }
        assert!(verify(&mut ctx).unwrap());
        assert!(
            undo::history(&ctx)
                .unwrap()
                .as_array()
                .unwrap()
                .iter()
                .all(|row| row["status"] == "Requested")
        );
        set_enabled(&ctx, false).unwrap();
        assert!(undo::run(&mut ctx).unwrap());
        assert_eq!(qb.deferred_renames.len(), 3);
        qb.hold_renames = false;
        let requests = std::mem::take(&mut qb.deferred_renames);
        let mut ctx = Context::new(&conn, START, &mut caches)
            .unwrap()
            .with_qbit(&mut qb);
        for (torrent, from, to) in requests {
            ctx.qbit()
                .unwrap()
                .rename_file(&torrent, &from, &to)
                .unwrap();
        }
        assert!(!verify(&mut ctx).unwrap());
        assert!(
            undo::history(&ctx)
                .unwrap()
                .as_array()
                .unwrap()
                .iter()
                .all(|row| row["status"] == "Renamed")
        );
        assert!(!undo::run(&mut ctx).unwrap());
        assert_eq!(ctx.qbit().unwrap().files(&hash).unwrap(), names);
        assert!(
            undo::history(&ctx)
                .unwrap()
                .as_array()
                .unwrap()
                .iter()
                .all(|row| row["status"] == "Restored")
        );
    }

    #[test]
    fn sample_uses_the_same_tokens_and_padding() {
        assert_eq!(
            sample(DEFAULT, "Custom Season 2", "4", "", true).unwrap(),
            "Custom Season 2 S04 - 03.mkv"
        );
        assert_eq!(
            sample(DEFAULT, "", "", "", false).unwrap(),
            "Blue Box S02 - 03.mkv"
        );
        assert_eq!(
            sample("{name} - {episode}", "", "", "", false).unwrap(),
            "Blue Box Season 2 - 03.mkv"
        );
        assert_eq!(
            sample(
                "{name} - {season}E{episode:03} - {title}",
                "Test",
                "4",
                "1",
                false
            )
            .unwrap(),
            "Test - S04E004 - They're One and the Same.mkv"
        );
        assert_eq!(sample("{episode:1}", "", "", "", false).unwrap(), "3.mkv");
        assert_eq!(
            sample(DEFAULT, "Test", "", "", false).unwrap(),
            "Test - 03.mkv"
        );
        assert_eq!(
            sample("{name} - {source} [{version}]", "Test", "", "-5", false).unwrap(),
            "Test - 03.mkv"
        );
        assert_eq!(
            sample("{source:03}{version}", "", "", "", false).unwrap(),
            "003.mkv"
        );
        assert_eq!(version_label(2), "v2");
        assert!(validate("{episode:04}").is_err());
    }

    #[test]
    fn sidecars_keep_language_flags_and_stay_in_their_own_folder() {
        let files = [
            "Pack/01.mkv",
            "Pack/01.en.srt",
            "Pack/Subs/French/01.fr.forced.ass",
            "Pack/02.ass",
            "Pack/Extras/01.srt",
        ]
        .map(String::from);
        assert_eq!(
            subtitles(&files, "Pack/01.mkv", "Pack/Example.mkv").unwrap(),
            vec![
                ("Pack/01.en.srt".into(), "Pack/Example.en.srt".into()),
                (
                    "Pack/Subs/French/01.fr.forced.ass".into(),
                    "Pack/Subs/French/Example.fr.forced.ass".into()
                )
            ]
        );
    }

    #[test]
    fn templates_require_an_episode_and_a_safe_basename() {
        for bad in [
            "{name}",
            "../{episode}",
            "{episode}{unknown}",
            "{episode}}",
            "C:\\{episode}",
        ] {
            assert!(validate(bad).is_err(), "{bad}");
        }
        assert!(validate(DEFAULT).is_ok());
    }
}
