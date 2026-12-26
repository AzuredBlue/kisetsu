//! The user's settings: one validated shape for the Settings page and the first-run wizard.

use std::collections::BTreeSet;

use kisetsu_db::schema::{Settings, Show};
use kisetsu_domain::patterns::compress_home_path;
use kisetsu_services::context::{Context, set_state, setup_completed};
use kisetsu_services::{Error, Result, backup, library, push, tags, watched};
use serde_json::{Value, json};

use crate::check::Reader;

/// The least and most minutes between reads of the feeds.
const FEED_REFRESH_MINUTES: (i64, i64) = (5, 240);
/// The least and most minutes between the hunt's looks.
const HUNT_INTERVAL_MINUTES: (i64, i64) = (2, 60);
/// The resolutions a minimum may be.
const MIN_RESOLUTIONS: [i64; 3] = [480, 720, 1080];
const TINTS: [&str; 3] = ["off", "subtle", "full"];
pub const LANGUAGES: [&str; 2] = ["english", "romaji"];
/// The wizard may only set these; the rest of the page opens once setup is finished.
pub const SETUP_FIELDS: [&str; 11] = [
    "qbit_host",
    "qbit_username",
    "qbit_password",
    "base_dir",
    "default_category",
    "default_seed_ratio",
    "title_language",
    "accent_color",
    "accent_tint",
    "desktop_notifications",
    "delete_watched",
];

/// Any subset of the settings. A field left out, or sent as `null`, stays as it is.
#[derive(Debug, Default, Clone)]
pub struct SettingsPatch {
    pub qbit_host: Option<String>,
    pub qbit_username: Option<String>,
    pub qbit_password: Option<String>,
    pub base_dir: Option<String>,
    pub default_category: Option<String>,
    pub default_seed_ratio: Option<f64>,
    pub anilist_username: Option<String>,
    pub anilist_sync_minutes: Option<i64>,
    pub feed_refresh_minutes: Option<i64>,
    pub hunt_interval_minutes: Option<i64>,
    pub early_air_tolerance_hours: Option<i64>,
    pub title_language: Option<String>,
    pub move_existing: Option<bool>,
    pub accent_color: Option<String>,
    pub accent_tint: Option<String>,
    pub desktop_notifications: Option<bool>,
    pub min_resolution: Option<i64>,
    pub quality_upgrades: Option<bool>,
    pub rename_files: Option<bool>,
    pub rename_template: Option<String>,
    pub backup_dir: Option<String>,
    /// The service notifications are also sent to.
    pub push: push::Change,
    pub delete_watched: Option<bool>,
    /// With `delete_watched` turned on: also delete the torrents of the episodes already
    /// watched.
    pub delete_watched_now: Option<bool>,
}

/// The fields of [`push::Change`].
pub const PUSH_FIELDS: [&str; 4] = ["push_service", "push_address", "push_token", "push_chat"];

const PATCH_FIELDS: [&str; 27] = [
    "qbit_host",
    "qbit_username",
    "qbit_password",
    "base_dir",
    "default_category",
    "default_seed_ratio",
    "anilist_username",
    "anilist_sync_minutes",
    "feed_refresh_minutes",
    "hunt_interval_minutes",
    "early_air_tolerance_hours",
    "title_language",
    "move_existing",
    "accent_color",
    "accent_tint",
    "desktop_notifications",
    "min_resolution",
    "delete_watched",
    "delete_watched_now",
    "quality_upgrades",
    "rename_files",
    "rename_template",
    "backup_dir",
    "push_service",
    "push_address",
    "push_token",
    "push_chat",
];

fn in_range(
    reader: &mut Reader<'_>,
    name: &str,
    value: Option<i64>,
    (least, most): (i64, i64),
) -> Option<i64> {
    let value = value?;
    if value < least {
        reader.refuse_below(name, value, least);
        return None;
    }
    if value > most {
        reader.refuse_above(name, value, most);
        return None;
    }
    Some(value)
}

pub fn read_push(reader: &mut Reader<'_>, body: &Value) -> push::Change {
    let [service, address, token, chat] =
        PUSH_FIELDS.map(|field| reader.optional_string(body, field));
    push::Change {
        service,
        address,
        token,
        chat,
    }
}

/// An accent is a `#rrggbb` colour or `kisetsu`, the app's own palette.
fn is_accent(text: &str) -> bool {
    text.eq_ignore_ascii_case("kisetsu")
        || (text.len() == 7
            && text.starts_with('#')
            && text[1..].chars().all(|c| c.is_ascii_hexdigit()))
}

impl SettingsPatch {
    /// Reads the patch from a body, noting every problem in `reader`.
    pub fn read(reader: &mut Reader<'_>, body: &Value) -> Self {
        let mut patch = Self {
            qbit_host: reader.optional_string(body, "qbit_host"),
            qbit_username: reader.optional_string(body, "qbit_username"),
            qbit_password: reader.optional_string(body, "qbit_password"),
            base_dir: reader.optional_string(body, "base_dir"),
            default_category: reader.optional_string(body, "default_category"),
            anilist_username: reader.optional_string(body, "anilist_username"),
            move_existing: reader.optional_flag(body, "move_existing"),
            desktop_notifications: reader.optional_flag(body, "desktop_notifications"),
            quality_upgrades: reader.optional_flag(body, "quality_upgrades"),
            rename_files: reader.optional_flag(body, "rename_files"),
            rename_template: reader.optional_string(body, "rename_template"),
            backup_dir: reader.optional_string(body, "backup_dir"),
            push: read_push(reader, body),
            delete_watched: reader.optional_flag(body, "delete_watched"),
            delete_watched_now: reader.optional_flag(body, "delete_watched_now"),
            ..Self::default()
        };
        patch.default_seed_ratio = reader.optional_float(body, "default_seed_ratio");
        if let Some(ratio) = patch.default_seed_ratio.filter(|ratio| *ratio < 0.0) {
            reader.refuse_below_number("default_seed_ratio", ratio, 0);
            patch.default_seed_ratio = None;
        }
        let minutes = reader.optional_integer(body, "anilist_sync_minutes");
        patch.anilist_sync_minutes = in_range(reader, "anilist_sync_minutes", minutes, (1, 10080));
        let minutes = reader.optional_integer(body, "feed_refresh_minutes");
        patch.feed_refresh_minutes = in_range(
            reader,
            "feed_refresh_minutes",
            minutes,
            FEED_REFRESH_MINUTES,
        );
        let minutes = reader.optional_integer(body, "hunt_interval_minutes");
        patch.hunt_interval_minutes = in_range(
            reader,
            "hunt_interval_minutes",
            minutes,
            HUNT_INTERVAL_MINUTES,
        );
        let hours = reader.optional_integer(body, "early_air_tolerance_hours");
        patch.early_air_tolerance_hours =
            in_range(reader, "early_air_tolerance_hours", hours, (0, 168));
        patch.min_resolution = reader.optional_integer(body, "min_resolution");
        if let Some(value) = patch
            .min_resolution
            .filter(|value| !MIN_RESOLUTIONS.contains(value))
        {
            let allowed = MIN_RESOLUTIONS.map(|value| value.to_string()).join(", ");
            reader.refuse_value(
                "min_resolution",
                &value.to_string(),
                &format!("must be one of {allowed}"),
            );
            patch.min_resolution = None;
        }
        patch.title_language = lowered(reader, body, "title_language", &LANGUAGES);
        patch.accent_tint = lowered(reader, body, "accent_tint", &TINTS);
        if let Some(color) = reader.optional_string(body, "accent_color") {
            let color = color.trim().to_owned();
            if is_accent(&color) {
                patch.accent_color = Some(color.to_lowercase());
            } else {
                reader.refuse_value(
                    "accent_color",
                    &color,
                    "must be a #rrggbb colour or kisetsu",
                );
            }
        }
        reader.forbid_others(body, &PATCH_FIELDS);
        patch
    }

    /// The names of the fields the patch sets.
    pub fn given(&self) -> BTreeSet<&'static str> {
        let set = [
            ("qbit_host", self.qbit_host.is_some()),
            ("qbit_username", self.qbit_username.is_some()),
            ("qbit_password", self.qbit_password.is_some()),
            ("base_dir", self.base_dir.is_some()),
            ("default_category", self.default_category.is_some()),
            ("default_seed_ratio", self.default_seed_ratio.is_some()),
            ("anilist_username", self.anilist_username.is_some()),
            ("anilist_sync_minutes", self.anilist_sync_minutes.is_some()),
            ("feed_refresh_minutes", self.feed_refresh_minutes.is_some()),
            (
                "hunt_interval_minutes",
                self.hunt_interval_minutes.is_some(),
            ),
            (
                "early_air_tolerance_hours",
                self.early_air_tolerance_hours.is_some(),
            ),
            ("title_language", self.title_language.is_some()),
            ("move_existing", self.move_existing.is_some()),
            ("accent_color", self.accent_color.is_some()),
            ("accent_tint", self.accent_tint.is_some()),
            (
                "desktop_notifications",
                self.desktop_notifications.is_some(),
            ),
            ("min_resolution", self.min_resolution.is_some()),
            ("quality_upgrades", self.quality_upgrades.is_some()),
            ("rename_files", self.rename_files.is_some()),
            ("rename_template", self.rename_template.is_some()),
            ("backup_dir", self.backup_dir.is_some()),
            ("push", !self.push.is_empty()),
            ("delete_watched", self.delete_watched.is_some()),
            ("delete_watched_now", self.delete_watched_now.is_some()),
        ];
        set.into_iter()
            .filter(|(_, given)| *given)
            .map(|(name, _)| name)
            .collect()
    }
}

/// A text of a fixed set of words, stripped and lowered.
fn lowered(reader: &mut Reader<'_>, body: &Value, name: &str, allowed: &[&str]) -> Option<String> {
    let value = reader.optional_string(body, name)?;
    let lowered = value.trim().to_lowercase();
    if allowed.contains(&lowered.as_str()) {
        Some(lowered)
    } else {
        reader.refuse_value(name, &value, &format!("must be {}", allowed.join(" or ")));
        None
    }
}

/// The stored form of a base directory: it always ends in the `{name}` placeholder unless blank.
pub fn normalize_base_dir(raw: &str) -> String {
    let value = raw.trim();
    if !value.is_empty() && !value.contains("{name}") {
        format!("{}/{{name}}", value.trim_end_matches(['/', '\\']))
    } else {
        value.to_owned()
    }
}

/// The settings as the page shows them; the password is never sent.
pub fn settings_view(settings: &Settings) -> Value {
    let mut base_dir = settings.base_dir.clone();
    if !base_dir.is_empty() && !base_dir.contains("{name}") {
        base_dir = format!("{}/{{name}}", base_dir.trim_end_matches('/'));
    }
    let home = std::env::home_dir().unwrap_or_default();
    json!({
        "qbit_host": settings.qbit_host,
        "qbit_username": settings.qbit_username,
        "qbit_password_set": !settings.qbit_password.is_empty(),
        "base_dir": compress_home_path(&base_dir, &home.to_string_lossy()),
        "default_category": settings.default_category,
        "default_seed_ratio": settings.default_seed_ratio,
        "anilist_username": settings.anilist_username,
        "anilist_sync_minutes": settings.anilist_sync_minutes,
        "feed_refresh_minutes": settings.feed_refresh_minutes,
        "hunt_interval_minutes": settings.hunt_interval_minutes,
        "early_air_tolerance_hours": settings.early_air_tolerance_hours,
        "title_language": settings.title_language,
        "accent_color": settings.accent_color,
        "accent_tint": settings.accent_tint,
        "desktop_notifications": settings.desktop_notifications,
        "min_resolution": settings.min_resolution,
        "delete_watched": settings.delete_watched,
    })
}

/// Both probing and saving must use the same credentials for a changed host.
pub fn password_for_host(ctx: &Context<'_>, host: &str, password: Option<&str>) -> Result<String> {
    if let Some(password) = password.filter(|value| !value.is_empty()) {
        return Ok(password.to_owned());
    }
    let settings = &ctx.settings;
    if host.trim_end_matches('/') == settings.qbit_host.trim_end_matches('/') {
        return Ok(settings.qbit_password.clone());
    }
    if settings.qbit_password.is_empty()
        || (!setup_completed(ctx.conn)?
            && settings.qbit_password == Settings::default().qbit_password)
    {
        return Ok(String::new());
    }
    Err(Error::Invalid(
        "Enter the password to use a different qBittorrent host.".to_owned(),
    ))
}

fn moving_error(moving: usize) -> Error {
    Error::Invalid(format!(
        "{moving} downloads are still moving to their folders. Try again in a moment."
    ))
}

/// The folder renames a language switch causes, refusing while qBittorrent is still moving some.
pub fn move_plan(ctx: &mut Context<'_>, language: &str) -> Result<Vec<library::MovePlan>> {
    let plan = library::plan_language_move(ctx, language)?;
    let moving: usize = plan.iter().map(|item| item.moving).sum();
    if moving > 0 {
        return Err(moving_error(moving));
    }
    Ok(plan)
}

/// The folder moves this patch causes, and whether qBittorrent could not be asked.
///
/// A new base folder always moves the downloads; a new title language only when asked to.
/// Planned before anything changes, since the plan reads where the downloads are now, and
/// refused while qBittorrent is still moving some.
fn patch_moves(
    ctx: &mut Context<'_>,
    patch: &SettingsPatch,
) -> Result<(Vec<library::MovePlan>, bool)> {
    let current = ctx.settings.clone();
    let base_dir = patch
        .base_dir
        .as_deref()
        .map_or_else(|| current.base_dir.clone(), normalize_base_dir);
    let language = patch.title_language.as_deref();
    let rename = language.is_some_and(|language| language != current.title_language)
        && patch.move_existing == Some(true);
    if base_dir == current.base_dir && !rename {
        return Ok((Vec::new(), false));
    }
    let new_language = match language {
        Some(language) if rename => language.to_owned(),
        _ => current.title_language.clone(),
    };
    let mut moved = current.clone();
    moved.base_dir.clone_from(&base_dir);
    let shows = Show::select(ctx.conn, "ORDER BY id", [])?;
    let anywhere = base_dir != current.base_dir;
    let plan = library::plan_move(
        ctx,
        &shows,
        |show| library::save_path(&moved, show, &new_language),
        anywhere,
    );
    let plan = match plan {
        Ok(plan) => plan,
        Err(Error::Qbit(error)) => {
            if rename {
                return Err(Error::Qbit(error));
            }
            return Ok((Vec::new(), true));
        }
        Err(other) => return Err(other),
    };
    let moving: usize = plan.iter().map(|item| item.moving).sum();
    if moving > 0 {
        return Err(moving_error(moving));
    }
    Ok((plan, false))
}

/// Stores the patch; returns the log lines of a folder move the title language asked for.
pub fn apply_settings(ctx: &mut Context<'_>, patch: &SettingsPatch) -> Result<Vec<String>> {
    if let Some(template) = &patch.rename_template {
        kisetsu_services::downloads::naming::validate(template.trim())?;
    }
    let (plan, unreachable) = patch_moves(ctx, patch)?;
    if patch.qbit_host.is_some() || patch.qbit_password.is_some() {
        let host = patch
            .qbit_host
            .as_deref()
            .map_or(ctx.settings.qbit_host.as_str(), str::trim);
        let password = password_for_host(ctx, host, patch.qbit_password.as_deref())?;
        ctx.settings.qbit_host = host.to_owned();
        ctx.settings.qbit_password = password;
    }
    if let Some(name) = &patch.qbit_username {
        ctx.settings.qbit_username = name.trim().to_owned();
    }
    if let Some(base_dir) = &patch.base_dir {
        ctx.settings.base_dir = normalize_base_dir(base_dir);
    }
    if let Some(category) = &patch.default_category {
        ctx.settings.default_category = category.trim().to_owned();
    }
    let s = &mut ctx.settings;
    if let Some(ratio) = patch.default_seed_ratio {
        s.default_seed_ratio = ratio;
    }
    if let Some(value) = patch.anilist_sync_minutes {
        s.anilist_sync_minutes = value;
    }
    if let Some(value) = patch.feed_refresh_minutes {
        s.feed_refresh_minutes = value;
    }
    if let Some(value) = patch.hunt_interval_minutes {
        s.hunt_interval_minutes = value;
    }
    if let Some(value) = patch.early_air_tolerance_hours {
        s.early_air_tolerance_hours = value;
    }
    if let Some(value) = &patch.accent_color {
        s.accent_color.clone_from(value);
    }
    if let Some(value) = &patch.accent_tint {
        s.accent_tint.clone_from(value);
    }
    if let Some(value) = patch.desktop_notifications {
        s.desktop_notifications = value;
    }
    if let Some(value) = patch.min_resolution {
        s.min_resolution = value;
    }
    if let Some(name) = &patch.anilist_username {
        s.anilist_username = name.trim().to_owned();
    }
    if let Some(template) = &patch.rename_template {
        set_state(ctx.conn, "rename_template", template.trim())?;
    }
    if let Some(folder) = &patch.backup_dir {
        backup::set_automatic_folder(ctx, folder)?;
    }
    if !patch.push.is_empty() {
        let target = patch.push.apply(push::target(ctx.conn)?)?;
        push::set_target(ctx.conn, target.as_ref())?;
    }
    if let Some(on) = patch.quality_upgrades {
        set_state(ctx.conn, "quality_upgrades", if on { "1" } else { "0" })?;
    }
    if let Some(on) = patch.rename_files {
        kisetsu_services::downloads::naming::set_enabled(ctx, on)?;
    }
    if let Some(on) = patch
        .delete_watched
        .filter(|on| *on != ctx.settings.delete_watched)
    {
        ctx.settings.delete_watched = on;
        ctx.settings.update(ctx.conn)?;
        watched::switched(ctx, patch.delete_watched_now == Some(true))?;
    }
    if let Some(language) = patch
        .title_language
        .as_ref()
        .filter(|language| **language != ctx.settings.title_language)
    {
        ctx.settings.title_language.clone_from(language);
        ctx.settings.update(ctx.conn)?;
        tags::sync_tags(ctx)?;
    }
    ctx.settings.update(ctx.conn)?;
    ctx.emit(&["settings", "shows"]);
    if unreachable {
        return Ok(vec![
            "qBittorrent could not be reached, so the downloads already made stayed in their old folders."
                .to_owned(),
        ]);
    }
    if plan.is_empty() {
        return Ok(Vec::new());
    }
    ctx.checkpoint()?;
    let mut done = library::relocate_torrents(ctx, &plan)?;
    if !done.failed.is_empty() {
        done.logs.push(format!(
            "Some downloads stayed in their old folders: {}.",
            done.failed.join(", ")
        ));
    }
    Ok(done.logs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::check::Problems;
    use kisetsu_services::context::Caches;

    #[test]
    fn changing_host_during_setup_never_forwards_a_password() {
        let conn = kisetsu_db::store::open_in_memory().unwrap();
        let mut caches = Caches::default();
        let mut ctx = Context::new(&conn, jiff::Timestamp::UNIX_EPOCH, &mut caches).unwrap();
        let other = "https://other.invalid";
        assert_eq!(password_for_host(&ctx, other, None).unwrap(), "");
        ctx.settings.qbit_password = "private".into();
        assert!(password_for_host(&ctx, other, Some("")).is_err());
        assert_eq!(password_for_host(&ctx, other, Some("new")).unwrap(), "new");
        assert_eq!(
            password_for_host(&ctx, &ctx.settings.qbit_host, None).unwrap(),
            "private"
        );
    }

    #[test]
    fn rename_settings_validate_before_enabling_and_persist() {
        use kisetsu_services::downloads::naming;
        let conn = kisetsu_db::store::open_in_memory().unwrap();
        let mut caches = Caches::default();
        let mut ctx = Context::new(&conn, jiff::Timestamp::UNIX_EPOCH, &mut caches).unwrap();
        let mut problems = Problems::default();
        let mut patch = SettingsPatch::read(
            &mut Reader::new(&mut problems, "body"),
            &json!({"rename_files":true,"rename_template":"../{episode}"}),
        );
        assert!(problems.is_empty());
        assert!(apply_settings(&mut ctx, &patch).is_err());
        assert!(!naming::enabled(&ctx).unwrap());
        assert_eq!(naming::template(&ctx).unwrap(), naming::DEFAULT);
        patch.rename_template = Some("{episode} - {name}".into());
        apply_settings(&mut ctx, &patch).unwrap();
        let ctx = Context::new(&conn, jiff::Timestamp::UNIX_EPOCH, &mut caches).unwrap();
        assert!(naming::enabled(&ctx).unwrap());
        assert_eq!(naming::template(&ctx).unwrap(), "{episode} - {name}");
    }
}
