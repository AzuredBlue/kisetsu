//! Reusable selection rules. Feed identity and show locks are independent of title filters.
use crate::{Error, Result, context::Context};
use kisetsu_db::{rusqlite::OptionalExtension, schema::Show, storage::Column};
use kisetsu_domain::matcher::{build_matcher, matching_show_ids};
use kisetsu_domain::parsing::{extract_release_group_tag, parse_release_title, release_resolution};
use kisetsu_domain::schedule::published_before_air;
use serde::{Deserialize, Serialize};

const MAX_RULES: usize = 24;

#[derive(Clone, Debug, PartialEq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    pub feed: i64,
    #[serde(default)]
    pub trusted: bool,
    #[serde(default)]
    pub release_group: String,
    // Preserve previously saved checks until the user explicitly replaces them.
    #[serde(default)]
    pub confirm: i64,
    pub include: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub include_any: String,
    pub exclude: String,
}

#[derive(Clone, Debug, PartialEq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    pub id: i64,
    pub name: String,
    pub resolution: i64,
    pub rules: Vec<Rule>,
}

impl Profile {
    pub fn minimum(&self, global: i64) -> i64 {
        if self.resolution == 0 {
            global
        } else {
            self.resolution
        }
    }
    pub fn allows(&self, feed: i64) -> bool {
        self.rules.iter().any(|r| r.feed == 0 || r.feed == feed)
    }
    pub fn reads(&self, feed: i64, fixed: Option<i64>) -> bool {
        self.rules
            .iter()
            .filter(|r| fixed.is_none_or(|id| r.feed == 0 || id == r.feed))
            .any(|r| {
                r.confirm == feed || fixed.map_or(r.feed == 0 || r.feed == feed, |id| id == feed)
            })
    }
    /// The first rule that takes the listing. A show with a `lock` only has that rule.
    pub fn rank(
        &self,
        ctx: &Context<'_>,
        feed: i64,
        title: &str,
        hash: Option<&str>,
        trusted: bool,
        lock: Option<usize>,
    ) -> Result<Option<usize>> {
        let global = ctx.settings.min_resolution;
        self.rank_with(feed, title, trusted, global, lock, |rule| {
            confirmed(ctx, rule.confirm, feed, hash)
        })
    }

    // Searching outside the database cannot prove a second-feed confirmation.
    // Keep looking until the stored releases can be checked by the grabber.
    pub(crate) fn search_rank(
        &self,
        feed: i64,
        title: &str,
        trusted: bool,
        global: i64,
        lock: Option<usize>,
    ) -> Option<usize> {
        self.rank_with(feed, title, trusted, global, lock, |_| Ok(false))
            .ok()
            .flatten()
    }

    fn too_low(&self, title: &str, global: i64) -> Option<i64> {
        release_resolution(title).filter(|n| *n < self.minimum(global))
    }

    fn rank_with(
        &self,
        feed: i64,
        title: &str,
        trusted: bool,
        global: i64,
        lock: Option<usize>,
        confirmed: impl Fn(&Rule) -> Result<bool>,
    ) -> Result<Option<usize>> {
        if self.too_low(title, global).is_some() {
            return Ok(None);
        }
        let group = extract_release_group_tag(title);
        let lower = title.to_lowercase();
        for (i, rule) in self.rules.iter().enumerate() {
            if lock.is_none_or(|locked| locked == i)
                && rule.refusal(feed, group.as_deref(), &lower).is_none()
            {
                // A listing that fails its rule's source check never falls through to a later rule.
                let vouched = (!rule.trusted || trusted) && (rule.confirm == 0 || confirmed(rule)?);
                return Ok(vouched.then_some(i));
            }
        }
        Ok(None)
    }

    /// Why `rank` found no rule for a listing, as a sentence for the log and the preview.
    pub(crate) fn why_not(
        &self,
        ctx: &Context<'_>,
        feed: i64,
        title: &str,
        trusted: bool,
        lock: Option<usize>,
    ) -> String {
        let reason = self.refusal(ctx, feed, title, trusted, lock);
        let mut letters = reason.chars();
        letters.next().map_or_else(String::new, |first| {
            format!("{}{}.", first.to_uppercase(), letters.as_str())
        })
    }

    fn refusal(
        &self,
        ctx: &Context<'_>,
        feed: i64,
        title: &str,
        trusted: bool,
        lock: Option<usize>,
    ) -> String {
        let global = ctx.settings.min_resolution;
        if let Some(lines) = self.too_low(title, global) {
            return format!("{lines}p is below the {}p minimum", self.minimum(global));
        }
        let group = extract_release_group_tag(title);
        let lower = title.to_lowercase();
        if let Some((n, rule)) = lock.and_then(|i| Some((i + 1, self.rules.get(i)?))) {
            let locked = format!("this show is locked to {}", rule.label(n));
            return match rule.refusal(feed, group.as_deref(), &lower) {
                Some(Refusal::Feed) => format!("{locked}, which reads another feed"),
                Some(Refusal::Group) => match group {
                    Some(group) => format!("by {group}, but {locked}"),
                    None => format!("no release group in the title, and {locked}"),
                },
                Some(Refusal::Terms(needs)) => format!("{locked}, which {needs}"),
                None => format!("{locked}, which {}", rule.unvouched(trusted)),
            };
        }
        let mut near = Vec::new();
        let mut group_differs = false;
        for (i, rule) in self.rules.iter().enumerate() {
            match rule.refusal(feed, group.as_deref(), &lower) {
                Some(Refusal::Feed) => {}
                Some(Refusal::Group) => group_differs = true,
                Some(Refusal::Terms(needs)) => near.push(format!("{} {needs}", rule.label(i + 1))),
                None => {
                    near.push(format!("{} {}", rule.label(i + 1), rule.unvouched(trusted)));
                    break;
                }
            }
        }
        let profile = if self.name.trim().is_empty() {
            "this profile".to_owned()
        } else {
            format!("'{}'", self.name)
        };
        if !near.is_empty() {
            near.join("; ")
        } else if !group_differs {
            format!("no rule in {profile} reads this feed")
        } else if let Some(group) = group {
            format!("no rule in {profile} takes {group}")
        } else {
            format!("no release group in the title, and every rule in {profile} names one")
        }
    }
}

/// Why a rule does not take a title.
enum Refusal {
    Feed,
    Group,
    /// What the rule wants of the title, like "needs 'Dual'".
    Terms(String),
}

impl Rule {
    /// `title` is lowercase and `group` the release group read from it.
    fn refusal(&self, feed: i64, group: Option<&str>, title: &str) -> Option<Refusal> {
        if self.feed != 0 && self.feed != feed {
            return Some(Refusal::Feed);
        }
        if !self.release_group.trim().is_empty()
            && !group.is_some_and(|group| {
                self.release_group
                    .split(',')
                    .any(|g| g.trim().eq_ignore_ascii_case(group))
            })
        {
            return Some(Refusal::Group);
        }
        let listed = |terms: &str, present: bool| {
            terms
                .split(',')
                .map(str::trim)
                .filter(|term| !term.is_empty())
                .filter(|term| title.contains(&term.to_lowercase()) == present)
                .map(|term| format!("'{term}'"))
                .collect::<Vec<_>>()
        };
        let (missing, unwanted) = (listed(&self.include, false), listed(&self.exclude, true));
        let mut needs = Vec::new();
        if !missing.is_empty() {
            needs.push(format!("needs {} in the title", missing.join(" and ")));
        }
        let alternatives = self
            .include_any
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if alternatives.clone().next().is_some()
            && !alternatives
                .clone()
                .any(|term| title.contains(&term.to_lowercase()))
        {
            let options = alternatives
                .map(|term| format!("'{term}'"))
                .collect::<Vec<_>>();
            needs.push(format!("needs {} in the title", options.join(" or ")));
        }
        if !unwanted.is_empty() {
            needs.push(format!("excludes {}", unwanted.join(" and ")));
        }
        (!needs.is_empty()).then(|| Refusal::Terms(needs.join(" and ")))
    }

    fn label(&self, number: usize) -> String {
        let groups: Vec<_> = self
            .release_group
            .split(',')
            .map(str::trim)
            .filter(|group| !group.is_empty())
            .collect();
        if groups.is_empty() {
            format!("rule {number}")
        } else {
            format!("rule {number} ({})", groups.join(" or "))
        }
    }

    /// What a rule that fits the title still waits for.
    fn unvouched(&self, trusted: bool) -> &'static str {
        if self.trusted && !trusted {
            "takes only listings marked trusted"
        } else {
            "waits for its second feed to list this release"
        }
    }
}

/// Whether the second feed lists the same torrent.
fn confirmed(ctx: &Context<'_>, confirm: i64, feed: i64, hash: Option<&str>) -> Result<bool> {
    let Some(hash) = hash.filter(|h| h.len() == 40 && h.bytes().all(|c| c.is_ascii_hexdigit()))
    else {
        return Ok(false);
    };
    let mut query = ctx.conn.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM feed_items WHERE feed_id=? AND info_hash=?)",
    )?;
    Ok(confirm != feed && query.query_row((confirm, hash), |row| row.get::<_, bool>(0))?)
}

#[derive(Serialize)]
pub struct PreviewRow {
    id: i64,
    feed: i64,
    title: String,
    on_list: bool,
    show_ids: Vec<i64>,
    group: Option<String>,
    rank: Option<usize>,
    /// Why no rule takes it.
    reason: Option<String>,
}

#[derive(Serialize)]
pub struct Preview {
    pub rows: Vec<PreviewRow>,
    // Include shows with no stored listings so the editor can distinguish
    // missing feed coverage from titles rejected by a rule.
    pub shows: Vec<(i64, String)>,
}

/// List membership scopes the preview independently of profile acceptance.
/// Episode state and source locks do not affect a draft.
pub fn preview(ctx: &Context<'_>, profile: &Profile) -> Result<Preview> {
    validate(ctx, profile)?;
    // Stored matches omit low resolutions and shows far from their premiere.
    // Match independently of quality so a draft can explain those rejections.
    let shows = Show::select(ctx.conn, "WHERE list_status IN ('CURRENT','PLANNING')", [])?;
    // A previous cour may share all its aliases with an upcoming one.
    // Only use a known premiere, never a later episode from a partial schedule.
    let premieres = ctx
        .conn
        .prepare("SELECT show_id,air_at FROM episodes WHERE number=1 AND air_at IS NOT NULL")?
        .query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, jiff::Timestamp::read(row, 1)?))
        })?
        .collect::<std::result::Result<std::collections::HashMap<_, _>, _>>()?;
    let tolerance = ctx.tolerance_hours();
    let matchers: Vec<_> = shows
        .iter()
        .filter_map(|show| {
            Some((
                show.id?,
                build_matcher(&show.effective_aliases(), show.learned_name.as_deref(), 0),
            ))
        })
        .collect();
    let mut statement = ctx.conn.prepare(
        "SELECT id,feed_id,title,info_hash,trusted,published_at FROM feed_items
         ORDER BY coalesce(published_at,first_seen_at) DESC,id DESC",
    )?;
    let mut rows = statement.query([])?;
    let mut result = Vec::new();
    while let Some(row) = rows.next()? {
        let feed = row.get(1)?;
        let title: String = row.get(2)?;
        let hash: Option<String> = row.get(3)?;
        let trusted = row.get(4)?;
        let rank = profile.rank(ctx, feed, &title, hash.as_deref(), trusted, None)?;
        let published = Option::<jiff::Timestamp>::read(row, 5)?;
        let mut show_ids = if matchers.is_empty() {
            Vec::new()
        } else {
            matching_show_ids(&matchers, &parse_release_title(&title), None)
        };
        show_ids
            .retain(|id| !published_before_air(published, premieres.get(id).copied(), tolerance));
        result.push(PreviewRow {
            id: row.get(0)?,
            on_list: !show_ids.is_empty(),
            show_ids,
            feed,
            group: extract_release_group_tag(&title),
            rank,
            reason: rank
                .is_none()
                .then(|| profile.why_not(ctx, feed, &title, trusted, None)),
            title,
        });
    }
    let shows = shows
        .iter()
        .filter_map(|show| Some((show.id?, show.title(&ctx.settings.title_language))))
        .collect();
    Ok(Preview {
        rows: result,
        shows,
    })
}

fn decode(id: i64, name: String, resolution: i64, rules: String) -> Result<Profile> {
    // Rules saved by the experimental editor included a local quality override.
    let mut stored: Vec<serde_json::Value> =
        serde_json::from_str(&rules).map_err(|_| Error::Invalid("Invalid profile rules".into()))?;
    for rule in &mut stored {
        if let Some(fields) = rule.as_object_mut() {
            fields.remove("resolution");
        }
    }
    let rules = serde_json::from_value(serde_json::Value::Array(stored))
        .map_err(|_| Error::Invalid("Invalid profile rules".into()))?;
    Ok(Profile {
        id,
        name,
        resolution,
        rules,
    })
}

pub fn list(ctx: &Context<'_>) -> Result<Vec<Profile>> {
    let mut stmt = ctx
        .conn
        .prepare("SELECT id,name,resolution,rules FROM profiles ORDER BY name COLLATE NOCASE")?;
    let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
    rows.map(|row| {
        let (id, name, res, rules) = row?;
        decode(id, name, res, rules)
    })
    .collect()
}

pub fn for_show(ctx: &Context<'_>, id: Option<i64>) -> Result<Option<Profile>> {
    let row=ctx.conn.prepare_cached("SELECT p.id,p.name,p.resolution,p.rules FROM profiles p JOIN show_profiles s ON s.profile_id=p.id WHERE s.show_id=?")?
        .query_row([id],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).optional()?;
    row.map(|(id, name, res, rules)| decode(id, name, res, rules))
        .transpose()
}

pub fn minimum(ctx: &Context<'_>, id: Option<i64>) -> Result<i64> {
    Ok(for_show(ctx, id)?.map_or(ctx.settings.min_resolution, |p| {
        p.minimum(ctx.settings.min_resolution)
    }))
}

pub fn default_id(ctx: &Context<'_>) -> Result<i64> {
    Ok(crate::context::get_state(ctx.conn, "default_profile", "0")?
        .parse()
        .unwrap_or_default())
}

pub fn selected(ctx: &Context<'_>, id: i64) -> Result<Option<Profile>> {
    if id == 0 {
        return Ok(None);
    }
    list(ctx)?
        .into_iter()
        .find(|p| p.id == id)
        .map(Some)
        .ok_or_else(|| Error::Invalid("Profile no longer exists.".into()))
}

/// Gives every show a profile, making an ordinary one when there is no default yet. Its rules
/// follow the feeds' order, which decided between them before profiles did.
pub fn ensure_default(ctx: &mut Context<'_>) -> Result<()> {
    let existing = list(ctx)?;
    let mut default = default_id(ctx)?;
    if !existing.iter().any(|p| p.id == default) {
        const NAME: &str = "Standard";
        let rule = |feed| Rule {
            feed,
            trusted: false,
            release_group: String::new(),
            confirm: 0,
            include: String::new(),
            include_any: String::new(),
            exclude: String::new(),
        };
        let feeds = crate::feeds::ranked(ctx)?;
        let mut rules = Vec::new();
        if feeds.len() > 1 {
            // Ranked feeds without any profile come from a version before profiles.
            if existing.is_empty() {
                crate::feed_migration::make_offer(ctx)?;
            }
            rules.extend(
                feeds
                    .iter()
                    .take(MAX_RULES - 1)
                    .map(|feed| rule(crate::feeds::feed_id(feed))),
            );
        }
        rules.push(rule(0));
        default = match existing.iter().find(|p| p.name.eq_ignore_ascii_case(NAME)) {
            Some(p) => p.id,
            None => save(
                ctx,
                Profile {
                    id: 0,
                    name: NAME.into(),
                    resolution: 0,
                    rules,
                },
            )?,
        };
        set_default(ctx, default)?;
    }
    // A rule number recorded without a profile means nothing in this one.
    ctx.conn.execute(
        "DELETE FROM release_locks WHERE show_id NOT IN (SELECT show_id FROM show_profiles)",
        [],
    )?;
    let assigned = ctx.conn.execute(
        "INSERT INTO show_profiles(show_id,profile_id)
         SELECT id,? FROM shows WHERE id NOT IN (SELECT show_id FROM show_profiles)",
        [default],
    )?;
    if assigned > 0 {
        ctx.caches.matchers = None;
        ctx.emit(&["shows", "profiles"]);
    }
    Ok(())
}

fn existing(ctx: &Context<'_>, id: i64) -> Result<Profile> {
    selected(ctx, id)?.ok_or_else(|| Error::Invalid("Profile no longer exists.".into()))
}

pub fn set_default(ctx: &mut Context<'_>, id: i64) -> Result<()> {
    existing(ctx, id)?;
    crate::context::set_state(ctx.conn, "default_profile", &id.to_string())?;
    ctx.emit(&["profiles"]);
    Ok(())
}

pub fn apply_all(ctx: &mut Context<'_>, id: i64) -> Result<(usize, usize)> {
    let profile = existing(ctx, id)?;
    let (mut changed, mut skipped) = (0, 0);
    for show in Show::select(ctx.conn, "ORDER BY id", [])? {
        if for_show(ctx, show.id)?.map_or(0, |p| p.id) == id {
            continue;
        }
        if show.feed_is_fixed() && show.feed_id.is_some_and(|f| !profile.allows(f)) {
            skipped += 1;
            continue;
        }
        replace(ctx, &show, id)?;
        changed += 1;
    }
    Ok((changed, skipped))
}

pub fn protect_feed(ctx: &Context<'_>, id: i64) -> Result<()> {
    for p in list(ctx)? {
        if p.rules.iter().any(|r| r.feed == id || r.confirm == id) {
            return Err(Error::Invalid(format!(
                "Remove this feed from '{}' first.",
                p.name
            )));
        }
    }
    Ok(())
}

pub(crate) fn validate(ctx: &Context<'_>, p: &Profile) -> Result<()> {
    if !matches!(p.resolution, 0 | 480 | 720 | 1080) || !(1..=MAX_RULES).contains(&p.rules.len()) {
        return Err(Error::Invalid("Choose a resolution and 1–24 rules.".into()));
    }
    let feeds = crate::feeds::ranked(ctx)?;
    for r in &p.rules {
        if [&r.release_group, &r.include, &r.include_any, &r.exclude]
            .iter()
            .any(|terms| terms.chars().count() > 512)
        {
            return Err(Error::Invalid(
                "Release groups and title words can take up to 512 characters.".into(),
            ));
        }
        if (!r.release_group.is_empty() && r.release_group.split(',').any(|g| g.trim().is_empty()))
            || (r.confirm != 0 && r.confirm == r.feed)
            || [r.feed, r.confirm]
                .iter()
                .any(|id| *id != 0 && !feeds.iter().any(|f| f.id == Some(*id)))
        {
            return Err(Error::Invalid(
                "Check the filter terms and selected feeds.".into(),
            ));
        }
    }
    Ok(())
}

/// Where the rule at `index` is after an edit, or `None` when it is gone. Title filters may be
/// tuned in place, but a lock never moves to a different source or variant of one group.
fn rule_after_edit(old: &[Rule], new: &[Rule], index: usize) -> Option<usize> {
    let before = old.get(index)?;
    let after = new.get(index);
    if after == Some(before) {
        return Some(index);
    }
    if let Some(moved) = new.iter().position(|rule| rule == before) {
        return Some(moved);
    }
    after
        .filter(|after| {
            !before.release_group.is_empty()
                && before
                    .release_group
                    .eq_ignore_ascii_case(&after.release_group)
                && before.feed == after.feed
                && before.confirm == after.confirm
                && !old.contains(after)
        })
        .map(|_| index)
}

pub fn save(ctx: &mut Context<'_>, p: Profile) -> Result<i64> {
    let name = p.name.trim();
    if name.is_empty() || name.len() > 100 {
        return Err(Error::Invalid("Choose a name of up to 100 bytes.".into()));
    }
    validate(ctx, &p)?;
    let existing = list(ctx)?;
    if existing
        .iter()
        .any(|other| other.id != p.id && other.name.eq_ignore_ascii_case(name))
    {
        return Err(Error::Invalid("That profile name is taken.".into()));
    }
    let rules =
        serde_json::to_string(&p.rules).map_err(|_| Error::Invalid("Invalid rules".into()))?;
    let id = if p.id == 0 {
        ctx.conn.execute(
            "INSERT INTO profiles(name,resolution,rules) VALUES(?,?,?)",
            (name, p.resolution, rules),
        )?;
        ctx.conn.last_insert_rowid()
    } else {
        let old = existing
            .iter()
            .find(|other| other.id == p.id)
            .ok_or_else(|| Error::Invalid("Profile no longer exists.".into()))?;
        // A pinned show may have no release lock yet. Keep its feed reachable
        // just as we do when assigning a different profile.
        if !p.rules.iter().any(|rule| rule.feed == 0) {
            for show in Show::select(
                ctx.conn,
                "WHERE feed_id IS NOT NULL AND id IN (SELECT show_id FROM show_profiles WHERE profile_id=?)",
                [p.id],
            )? {
                if show.feed_is_fixed()
                    && show
                        .feed_id
                        .is_some_and(|id| old.allows(id) && !p.allows(id))
                {
                    return Err(Error::Invalid(format!(
                        "Keep a rule for the feed used by '{}' or unlock the show first.",
                        show.title(&ctx.settings.title_language)
                    )));
                }
            }
        }
        let locks: Vec<(i64, u8)> = ctx
            .conn
            .prepare(
                "SELECT l.show_id,l.rule_index FROM release_locks l JOIN show_profiles s
                 ON s.show_id=l.show_id WHERE s.profile_id=?",
            )?
            .query_map([p.id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<std::result::Result<_, _>>()?;
        let mut moves = Vec::new();
        for (show, index) in locks {
            let i = usize::from(index);
            let Some(now_at) = rule_after_edit(&old.rules, &p.rules, i) else {
                return Err(Error::Invalid("A show is locked to a rule you changed. Duplicate the profile or unlock that show first.".into()));
            };
            if now_at != i {
                moves.push((show, now_at));
            }
        }
        for (show, now_at) in moves {
            ctx.conn.execute(
                "UPDATE release_locks SET rule_index=? WHERE show_id=?",
                (i64::try_from(now_at).unwrap_or_default(), show),
            )?;
        }
        ctx.conn.execute(
            "UPDATE profiles SET name=?,resolution=?,rules=? WHERE id=?",
            (name, p.resolution, rules, p.id),
        )?;
        p.id
    };
    ctx.caches.matchers = None;
    ctx.emit(&["shows", "profiles"]);
    Ok(id)
}

pub fn delete(ctx: &mut Context<'_>, id: i64) -> Result<()> {
    if default_id(ctx)? == id {
        return Err(Error::Invalid(
            "Change the default profile before deleting it.".into(),
        ));
    }
    if ctx.conn.execute("DELETE FROM profiles WHERE id=? AND NOT EXISTS(SELECT 1 FROM show_profiles WHERE profile_id=?)",(id,id))?==0 {
        return Err(Error::Invalid("Move shows off this profile before deleting it.".into()));
    }
    ctx.emit(&["profiles"]);
    Ok(())
}

pub fn assign(ctx: &mut Context<'_>, show: &Show, id: i64) -> Result<()> {
    if let Some(profile) = selected(ctx, id)? {
        if show.feed_is_fixed() && show.feed_id.is_some_and(|f| !profile.allows(f)) {
            return Err(Error::Invalid(
                "This profile does not read the feed the show is held to. Unlock the show first."
                    .into(),
            ));
        }
    }
    replace(ctx, show, id)
}

fn replace(ctx: &mut Context<'_>, show: &Show, id: i64) -> Result<()> {
    if id != 0 && for_show(ctx, show.id)?.is_some_and(|p| p.id == id) {
        return Ok(());
    }
    // The new profile may pick another group, which names the show its own way.
    ctx.conn.execute(
        "UPDATE shows SET learned_name=NULL,learned_group=NULL WHERE id=?",
        [show.id],
    )?;
    ctx.conn
        .execute("DELETE FROM show_profiles WHERE show_id=?", [show.id])?;
    if id != 0 {
        ctx.conn.execute(
            "INSERT INTO show_profiles(show_id,profile_id) VALUES(?,?)",
            (show.id, id),
        )?;
    }
    ctx.conn
        .execute("DELETE FROM release_locks WHERE show_id=?", [show.id])?;
    ctx.caches.matchers = None;
    crate::backfill::forget_search(ctx, show.id.unwrap_or_default())?;
    ctx.emit(&["shows", "profiles"]);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        context::Caches,
        fakes::{START, article},
        feeds, ingest,
    };
    use kisetsu_db::store;
    fn rule(feed: i64, confirm: i64) -> Rule {
        Rule {
            feed,
            confirm,
            trusted: false,
            release_group: String::new(),
            include: "web, 1080P".into(),
            include_any: String::new(),
            exclude: "repack,cam".into(),
        }
    }

    #[test]
    fn group_matches_parsed_names_exactly_and_quality_applies_to_every_rule() {
        let conn = store::open_in_memory().unwrap();
        let mut caches = Caches::default();
        let ctx = Context::new(&conn, START, &mut caches).unwrap();
        let mut first = rule(0, 0);
        first.include.clear();
        first.release_group = "subsplease, VARYG".into();
        let mut second = first.clone();
        second.release_group = "Commie".into();
        let p = Profile {
            id: 0,
            name: "HD".into(),
            resolution: 1080,
            rules: vec![first, second],
        };
        for (title, want) in [
            ("[SubsPlease] Show 1080p", Some(0)),
            ("Show.S01E02.1080p.NF.WEB-DL-VARYG.mkv", Some(0)),
            ("[Commie] Show 720p", None),
            ("[Commie] Show", Some(1)),
            ("[CommieRaws] Show", None),
            ("Show SubsPlease 1080p", None),
        ] {
            assert_eq!(
                p.rank(&ctx, 1, title, None, false, None).unwrap(),
                want,
                "{title}"
            );
            assert_eq!(p.search_rank(1, title, false, 720, None), want);
        }
    }

    #[test]
    fn title_alternatives_combine_with_required_and_excluded_terms() {
        let conn = store::open_in_memory().unwrap();
        let mut caches = Caches::default();
        let mut ctx = Context::new(&conn, START, &mut caches).unwrap();
        let mut first = rule(0, 0);
        first.include_any = " HEVC, x265, ".into();
        let id = save(
            &mut ctx,
            Profile {
                id: 0,
                name: "Codecs".into(),
                resolution: 1080,
                rules: vec![first, rule(0, 0)],
            },
        )
        .unwrap();
        let p = existing(&ctx, id).unwrap();
        for (title, rank) in [
            ("Show 1080p WEB hevc", Some(0)),
            ("Show 1080p WEB x265", Some(0)),
            ("Show 1080p WEB AVC", Some(1)),
            ("Show 1080p x265", None),
            ("Show 1080p WEB x265 REPACK", None),
        ] {
            assert_eq!(p.rank(&ctx, 1, title, None, false, None).unwrap(), rank);
            assert_eq!(p.search_rank(1, title, false, 720, None), rank);
        }
        let title = "Show 1080p WEB AVC";
        assert_eq!(p.search_rank(1, title, false, 720, Some(0)), None);
        assert!(
            p.why_not(&ctx, 1, title, false, Some(0))
                .contains("needs 'HEVC' or 'x265'")
        );
    }

    #[test]
    fn preview_uses_the_first_matching_rule_and_explains_rejections_without_saving() {
        let conn = store::open_in_memory().unwrap();
        let mut caches = Caches::default();
        let mut ctx = Context::new(&conn, START, &mut caches).unwrap();
        let feed = feeds::add_feed(&mut ctx, "Nyaa", "https://nyaa.si/?page=rss", None).unwrap();
        let listings = [
            "[Grp] Show - 01 WEB 1080p",
            "[Grp] Show - 02 1080p",
            "[Other] Show - 03 1080p",
            "[Grp] Show - 04 720p",
        ]
        .map(|title| article(title, Some(START), None, None, None));
        ingest::ingest(&mut ctx, &feed, &listings).unwrap();
        let mut first = rule(0, 0);
        first.release_group = "Grp".into();
        let mut next = first.clone();
        next.include.clear();
        let p = Profile {
            id: 0,
            name: String::new(),
            resolution: 1080,
            rules: vec![first, next],
        };
        let results = preview(&ctx, &p).unwrap().rows;
        assert_eq!(results.len(), 4);
        for row in &results {
            assert_eq!(
                row.rank,
                p.rank(&ctx, row.feed, &row.title, None, false, None)
                    .unwrap()
            );
        }
        assert_eq!(
            results[0].reason.as_deref(),
            Some("720p is below the 1080p minimum.")
        );
        assert_eq!(
            results[1].reason.as_deref(),
            Some("No rule in this profile takes Other.")
        );
        assert_eq!(results[2].rank, Some(1));
        assert_eq!(results[3].rank, Some(0));
        assert!(list(&ctx).unwrap().is_empty());
    }

    #[test]
    fn preview_scopes_by_list_even_when_current_quality_or_schedule_would_skip_a_show() {
        use crate::{fakes::anilist_show, shows};
        let conn = store::open_in_memory().unwrap();
        let mut caches = Caches::default();
        let mut ctx = Context::new(&conn, START, &mut caches).unwrap();
        let feed = feeds::add_feed(&mut ctx, "Nyaa", "https://nyaa.si/?page=rss", None).unwrap();
        let titles = ["Blue Box", "Dungeon Meshi", "Chainsaw Man", "Spy Family"];
        let mut upcoming = anilist_show(4, titles[3]);
        upcoming.next_airing_episode = Some(1);
        upcoming.next_airing_at = Some(
            START
                .checked_add(jiff::SignedDuration::from_hours(720))
                .unwrap(),
        );
        upcoming.total_episodes = Some(12);
        let entries = [
            upcoming,
            anilist_show(1, titles[0]),
            anilist_show(2, titles[1]),
            anilist_show(3, titles[2]),
        ];
        shows::apply_anilist(&mut ctx, &entries).unwrap();
        conn.execute(
            "UPDATE shows SET list_status='PLANNING' WHERE anilist_id=2",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE shows SET list_status='DROPPED' WHERE anilist_id=3",
            [],
        )
        .unwrap();
        let listings = titles.map(|name| {
            article(
                &format!("[Grp] {name} - 01 (720p).mkv"),
                Some(START),
                None,
                None,
                None,
            )
        });
        ingest::ingest(&mut ctx, &feed, &listings).unwrap();
        let p = Profile {
            id: 0,
            name: String::new(),
            resolution: 1080,
            rules: vec![rule(0, 0)],
        };
        let preview = preview(&ctx, &p).unwrap();
        assert_eq!(preview.shows.len(), 3);
        assert_eq!(preview.rows.len(), 4);
        for row in preview.rows {
            let ids: Vec<_> = preview
                .shows
                .iter()
                .filter(|(_, name)| name != "Spy Family" && row.title.contains(name))
                .map(|(id, _)| *id)
                .collect();
            assert_eq!(row.show_ids, ids);
            assert_eq!(
                row.on_list,
                row.title.contains("Blue Box") || row.title.contains("Dungeon Meshi")
            );
            assert_eq!(
                row.reason.as_deref(),
                Some("720p is below the 1080p minimum.")
            );
        }
    }

    #[test]
    fn defaults_only_affect_new_shows_and_bulk_preserves_feed_picks() {
        use crate::{fakes::anilist_show, shows};
        let conn = store::open_in_memory().unwrap();
        let mut caches = Caches::default();
        let mut ctx = Context::new(&conn, START, &mut caches).unwrap();
        let a = feeds::add_feed(&mut ctx, "A", "https://a.test/rss", None).unwrap();
        let b = feeds::add_feed(&mut ctx, "B", "https://b.test/rss", None).unwrap();
        let mut original = shows::apply_anilist(&mut ctx, &[anilist_show(1, "One")])
            .unwrap()
            .added
            .remove(0);
        feeds::pin(&mut ctx, &mut original, &b, false).unwrap();
        let id = save(
            &mut ctx,
            Profile {
                id: 0,
                name: "HD".into(),
                resolution: 1080,
                rules: vec![rule(feeds::feed_id(&a), 0)],
            },
        )
        .unwrap();
        set_default(&mut ctx, id).unwrap();
        assert!(delete(&mut ctx, id).is_err());
        let next =
            shows::apply_anilist(&mut ctx, &[anilist_show(1, "One"), anilist_show(2, "Two")])
                .unwrap()
                .added
                .remove(0);
        assert!(for_show(&ctx, original.id).unwrap().is_none());
        assert_eq!(for_show(&ctx, next.id).unwrap().unwrap().id, id);
        assert_eq!(apply_all(&mut ctx, id).unwrap(), (0, 1));
        assert!(apply_all(&mut ctx, 0).is_err());
        assert!(set_default(&mut ctx, 0).is_err());

        let mut profile = existing(&ctx, id).unwrap();
        profile.rules.push(rule(feeds::feed_id(&b), 0));
        save(&mut ctx, profile.clone()).unwrap();
        assign(&mut ctx, &original, id).unwrap();
        profile.rules.pop();
        assert!(save(&mut ctx, profile).is_err());
        assert!(existing(&ctx, id).unwrap().allows(feeds::feed_id(&b)));
    }

    #[test]
    fn every_show_gets_an_editable_profile_that_follows_the_feed_order() {
        use crate::{fakes::anilist_show, shows};
        let conn = store::open_in_memory().unwrap();
        let mut caches = Caches::default();
        let mut ctx = Context::new(&conn, START, &mut caches).unwrap();
        let ids = ["A", "B"].map(|name| {
            let url = format!("https://{name}.test/rss");
            feeds::feed_id(&feeds::add_feed(&mut ctx, name, &url, None).unwrap())
        });
        let show = shows::apply_anilist(&mut ctx, &[anilist_show(1, "One")])
            .unwrap()
            .added
            .remove(0);
        for _ in 0..2 {
            ensure_default(&mut ctx).unwrap();
            assert_eq!(list(&ctx).unwrap().len(), 1);
        }
        let profile = for_show(&ctx, show.id).unwrap().unwrap();
        assert_eq!(default_id(&ctx).unwrap(), profile.id);
        let sources: Vec<i64> = profile.rules.iter().map(|rule| rule.feed).collect();
        assert_eq!(sources, [ids[0], ids[1], 0]);
        let title = "[Any] One - 01 1080p";
        assert_eq!(
            profile
                .rank(&ctx, ids[1], title, None, false, None)
                .unwrap(),
            Some(1)
        );
    }

    #[test]
    fn a_locked_show_keeps_its_rule_when_the_rules_around_it_change() {
        use crate::{fakes::anilist_show, shows};
        let conn = store::open_in_memory().unwrap();
        let mut caches = Caches::default();
        let mut ctx = Context::new(&conn, START, &mut caches).unwrap();
        let feed = feeds::add_feed(&mut ctx, "Nyaa", "https://nyaa.test/rss", None).unwrap();
        let named = |group: &str| Rule {
            release_group: group.into(),
            include: String::new(),
            include_any: String::new(),
            exclude: String::new(),
            ..rule(0, 0)
        };
        let mut p = Profile {
            id: 0,
            name: "Seasonal".into(),
            resolution: 1080,
            rules: vec![named("SubsPlease"), named("VARYG")],
        };
        p.id = save(&mut ctx, p.clone()).unwrap();
        let mut show = shows::apply_anilist(&mut ctx, &[anilist_show(1, "One")])
            .unwrap()
            .added
            .remove(0);
        assign(&mut ctx, &show, p.id).unwrap();
        let group = Some("VARYG");
        feeds::lock(
            &mut ctx,
            &mut show,
            &feed,
            feeds::Evidence::Grab,
            Some("One"),
            group,
        )
        .unwrap();
        feeds::remember_rule(&ctx, &show, feed.id, 1).unwrap();
        let locked = |ctx: &Context<'_>, show: &Show| feeds::locked_rule(ctx, show, &feed).unwrap();

        let mut second =
            shows::apply_anilist(&mut ctx, &[anilist_show(1, "One"), anilist_show(2, "Two")])
                .unwrap()
                .added
                .remove(0);
        assign(&mut ctx, &second, p.id).unwrap();
        feeds::lock(
            &mut ctx,
            &mut second,
            &feed,
            feeds::Evidence::Grab,
            Some("Two"),
            Some("SubsPlease"),
        )
        .unwrap();
        feeds::remember_rule(&ctx, &second, feed.id, 0).unwrap();
        let mut invalid = p.clone();
        invalid.rules.remove(0);
        assert!(save(&mut ctx, invalid).is_err());
        assert_eq!(locked(&ctx, &show), Some(1));
        assert_eq!(locked(&ctx, &second), Some(0));

        p.rules.swap(0, 1);
        p.rules.insert(0, named(""));
        save(&mut ctx, p.clone()).unwrap();
        assert_eq!(locked(&ctx, &show), Some(1));
        let title = "One - 01 1080p WEB-DL-VARYG";
        let rank = |lock| p.rank(&ctx, 1, title, None, false, lock).unwrap();
        assert_eq!((rank(None), rank(Some(1))), (Some(0), Some(1)));
        p.rules.remove(1);
        assert!(save(&mut ctx, p.clone()).is_err());

        assert_eq!(apply_all(&mut ctx, p.id).unwrap(), (0, 0));
        assert_eq!(locked(&ctx, &show), Some(1));
        let other = Profile {
            id: 0,
            name: "Erai".into(),
            resolution: 1080,
            rules: vec![named("Erai-raws")],
        };
        let other = save(&mut ctx, other).unwrap();
        assert_eq!(apply_all(&mut ctx, other).unwrap(), (2, 0));
        let show = Show::find(&conn, "WHERE id=?", [show.id]).unwrap().unwrap();
        assert_eq!((locked(&ctx, &show), show.learned_name), (None, None));
    }

    #[test]
    fn a_skipped_listing_says_which_rule_or_lock_it_failed() {
        let conn = store::open_in_memory().unwrap();
        let mut caches = Caches::default();
        let ctx = Context::new(&conn, START, &mut caches).unwrap();
        let named = |group: &str, include: &str, exclude: &str| Rule {
            release_group: group.into(),
            include: include.into(),
            exclude: exclude.into(),
            ..rule(0, 0)
        };
        let p = Profile {
            id: 1,
            name: "Seasonal".into(),
            resolution: 1080,
            rules: vec![
                named("SubsPlease", "", ""),
                named("VARYG", "NF,Dual", "REPACK"),
            ],
        };
        for (title, lock, want) in [
            (
                "[Erai-raws] Show - 01 [1080p]",
                Some(1),
                "By Erai-raws, but this show is locked to rule 2 (VARYG).",
            ),
            (
                "[SubsPlease] Show - 01 [1080p]",
                Some(1),
                "By SubsPlease, but this show is locked to rule 2 (VARYG).",
            ),
            (
                "Show S01E01 REPACK 1080p NF WEB-DL-VARYG",
                None,
                "Rule 2 (VARYG) needs 'Dual' in the title and excludes 'REPACK'.",
            ),
            (
                "[Trix] Show - 01 [1080p]",
                None,
                "No rule in 'Seasonal' takes Trix.",
            ),
            (
                "[SubsPlease] Show - 01 [720p]",
                None,
                "720p is below the 1080p minimum.",
            ),
        ] {
            assert!(p.rank(&ctx, 1, title, None, false, lock).unwrap().is_none());
            assert_eq!(p.why_not(&ctx, 1, title, false, lock), want);
        }
    }

    #[test]
    fn one_feed_can_enforce_trust_and_revoke_it_on_a_later_poll() {
        let conn = store::open_in_memory().unwrap();
        let mut caches = Caches::default();
        let mut ctx = Context::new(&conn, START, &mut caches).unwrap();
        let feed = feeds::add_feed(&mut ctx, "One", "https://one.test/rss", None).unwrap();
        let id = feed.id.unwrap();
        let mut filtered = rule(0, 0);
        filtered.trusted = true;
        let p = Profile {
            id: 0,
            name: "Single".into(),
            resolution: 0,
            rules: vec![filtered, rule(0, 0)],
        };
        save(&mut ctx, p.clone()).unwrap();
        let mut listing = article("Show 01 WEB 1080p", Some(START), None, None, None);
        for expected in [false, true, false] {
            listing.trusted = expected;
            ingest::ingest(&mut ctx, &feed, std::slice::from_ref(&listing)).unwrap();
            let stored = kisetsu_db::schema::FeedItem::find(&conn, "WHERE feed_id=?", [id])
                .unwrap()
                .unwrap();
            assert_eq!(stored.trusted, expected);
            assert_eq!(
                p.rank(
                    &ctx,
                    id,
                    &stored.title,
                    stored.info_hash.as_deref(),
                    stored.trusted,
                    None
                )
                .unwrap(),
                expected.then_some(0)
            );
        }
        listing.trusted = true;
        listing.info_hash = Some("d".repeat(40));
        ingest::ingest(&mut ctx, &feed, &[listing]).unwrap();
        assert!(
            !kisetsu_db::schema::FeedItem::find(&conn, "WHERE feed_id=?", [id])
                .unwrap()
                .unwrap()
                .trusted
        );
    }

    #[test]
    fn confirmation_needs_an_independent_matching_hash_even_with_a_catchall() {
        let conn = store::open_in_memory().unwrap();
        let mut caches = Caches::default();
        let mut ctx = Context::new(&conn, START, &mut caches).unwrap();
        let source = feeds::add_feed(&mut ctx, "One", "https://one.test/rss", None)
            .unwrap()
            .id
            .unwrap();
        let other =
            feeds::add_feed(&mut ctx, "Two", "https://two.test/api?t=search", None).unwrap();
        let confirm = other.id.unwrap();
        let p = Profile {
            id: 0,
            name: "Test".into(),
            resolution: 0,
            rules: vec![rule(0, confirm), rule(0, 0)],
        };
        let id = save(&mut ctx, p.clone()).unwrap();
        assert!(p.reads(confirm, Some(source)));
        assert!(protect_feed(&ctx, confirm).is_err());
        let hash = "a".repeat(40);
        let title = "Show 01 WEB 1080p";
        assert_eq!(
            p.rank(&ctx, source, title, None, false, None).unwrap(),
            None
        );
        assert_eq!(
            p.rank(&ctx, source, title, Some(&hash), false, None)
                .unwrap(),
            None
        );
        let stored = article(title, Some(START), None, Some(&hash), None);
        ingest::ingest(&mut ctx, &other, &[stored]).unwrap();
        assert_eq!(
            p.rank(&ctx, source, title, Some(&hash), false, None)
                .unwrap(),
            Some(0)
        );
        assert_eq!(
            p.rank(&ctx, confirm, title, Some(&hash), false, None)
                .unwrap(),
            None
        );
        assert_eq!(
            p.rank(&ctx, source, "WEB 1080p REPACK", Some(&hash), false, None)
                .unwrap(),
            None
        );
        assert_eq!(
            p.rank(&ctx, source, title, Some(&"b".repeat(40)), false, None)
                .unwrap(),
            None
        );
        delete(&mut ctx, id).unwrap();
        assert!(list(&ctx).unwrap().is_empty());
    }

    #[test]
    #[ignore = "requires a local capture of a Torznab search response"]
    fn torznab_capture() {
        let data = std::fs::read(std::env::var("TORZNAB_CAPTURE").unwrap()).unwrap();
        let items = kisetsu_clients::rss::parse_feed(&data, None).unwrap();
        let conn = store::open_in_memory().unwrap();
        let mut caches = Caches::default();
        let mut ctx = Context::new(&conn, START, &mut caches).unwrap();
        let feed = feeds::add_feed(
            &mut ctx,
            "Example",
            "https://example.test/api/torznab/api?t=search",
            None,
        )
        .unwrap();
        let p = Profile {
            id: 0,
            name: "HD".into(),
            resolution: 0,
            rules: vec![rule(feed.id.unwrap(), 0)],
        };
        assert_eq!(
            ingest::ingest(&mut ctx, &feed, &items).unwrap().new,
            items.len()
        );
        let matched = items
            .iter()
            .filter(|item| {
                p.rank(
                    &ctx,
                    feed.id.unwrap(),
                    &item.title,
                    item.info_hash.as_deref(),
                    item.trusted,
                    None,
                )
                .unwrap()
                .is_some()
            })
            .count();
        println!(
            "{} listings, {} with hashes, {matched} matching WEB and 1080p",
            items.len(),
            items.iter().filter(|a| a.info_hash.is_some()).count()
        );
        assert!(matched > 0);
    }
}
