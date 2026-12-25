//! Release profiles: ordered rules that decide which releases a show takes and which come first.
use std::cell::LazyCell;
use std::collections::HashMap;

use crate::{Error, Result, context::Context};
use jiff::SignedDuration;
use kisetsu_db::{
    rusqlite::OptionalExtension,
    schema::{FeedItem, Show},
    storage::Column,
};
use kisetsu_domain::matcher::{build_matcher, matching_show_ids};
use kisetsu_domain::parsing::{extract_release_group_tag, parse_release_title, release_resolution};
use kisetsu_domain::schedule::published_before_air;
use serde::{Deserialize, Serialize};

const MAX_RULES: usize = 24;
const DEFAULT_WAIT_MINUTES: i64 = 5;
/// An episode is only looked for often during its first day, so a longer wait gains nothing.
const MAX_WAIT_MINUTES: i64 = 24 * 60;

/// Blank fields leave their check out, and feed 0 is any feed.
#[derive(Clone, Debug, Default, PartialEq, Hash, Serialize, Deserialize)]
pub struct Rule {
    pub feed: i64,
    #[serde(default)]
    pub trusted: bool,
    #[serde(default)]
    pub release_group: String,
    pub include: String,
    #[serde(default)]
    pub include_any: String,
    pub exclude: String,
}

#[derive(Clone, Debug, PartialEq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    pub id: i64,
    pub name: String,
    pub resolution: i64,
    /// How long a release only a later rule takes waits for one of an earlier rule.
    #[serde(default = "default_wait_minutes")]
    pub wait_minutes: i64,
    pub rules: Vec<Rule>,
}

fn default_wait_minutes() -> i64 {
    DEFAULT_WAIT_MINUTES
}

/// A release as the rules see it.
#[derive(Clone, Copy, Debug)]
pub struct Listing<'a> {
    pub feed: i64,
    pub title: &'a str,
    pub trusted: bool,
}

impl<'a> From<&'a FeedItem> for Listing<'a> {
    fn from(item: &'a FeedItem) -> Self {
        Self {
            feed: item.feed_id,
            title: &item.title,
            trusted: item.trusted,
        }
    }
}

impl Profile {
    /// Takes any release: the rules of a show that has no profile yet.
    fn any() -> Self {
        Self {
            id: 0,
            name: String::new(),
            resolution: 0,
            wait_minutes: DEFAULT_WAIT_MINUTES,
            rules: vec![Rule::default()],
        }
    }

    pub fn minimum(&self, global: i64) -> i64 {
        if self.resolution == 0 {
            global
        } else {
            self.resolution
        }
    }

    pub(crate) fn wait(&self) -> SignedDuration {
        SignedDuration::from_mins(self.wait_minutes)
    }

    pub fn allows(&self, feed: i64) -> bool {
        self.first_rule_for(feed).is_some()
    }

    /// The first rule that reads the feed.
    pub(crate) fn first_rule_for(&self, feed: i64) -> Option<usize> {
        self.rules.iter().position(|rule| rule.reads(feed))
    }

    /// Whether a show reads the feed; one held to a `fixed` feed reads no other.
    pub fn reads(&self, feed: i64, fixed: Option<i64>) -> bool {
        fixed.is_none_or(|id| id == feed) && self.allows(feed)
    }

    /// The first rule that takes the listing. A show with a `lock` only has that rule.
    pub fn rank(&self, listing: Listing<'_>, global: i64, lock: Option<usize>) -> Option<usize> {
        let group = LazyCell::new(|| extract_release_group_tag(listing.title));
        self.rank_by(listing, || group.as_deref(), global, lock)
    }

    /// `rank` with the listing's release group, asked for only when a rule names one.
    pub(crate) fn rank_by<'g>(
        &self,
        listing: Listing<'_>,
        group: impl Fn() -> Option<&'g str>,
        global: i64,
        lock: Option<usize>,
    ) -> Option<usize> {
        let title = LazyCell::new(|| listing.title.to_lowercase());
        let (at, rule) = self.rules.iter().enumerate().find(|(at, rule)| {
            lock.is_none_or(|locked| locked == *at)
                && rule.reads(listing.feed)
                && (!rule.names_a_group() || rule.takes_group(group()))
                && rule.takes_title(&title)
        })?;
        // A listing that fails its rule's trust check never falls through to a later rule.
        ((!rule.trusted || listing.trusted) && self.too_low(listing.title, global).is_none())
            .then_some(at)
    }

    fn too_low(&self, title: &str, global: i64) -> Option<i64> {
        release_resolution(title).filter(|lines| *lines < self.minimum(global))
    }

    /// Why `rank` found no rule for a listing, as a sentence for the log and the preview.
    pub(crate) fn why_not(&self, listing: Listing<'_>, global: i64, lock: Option<usize>) -> String {
        let group = LazyCell::new(|| extract_release_group_tag(listing.title));
        self.why_not_by(listing, || group.as_deref(), global, lock)
    }

    /// `why_not` with the listing's release group, asked for only when a rule names one.
    pub(crate) fn why_not_by<'g>(
        &self,
        listing: Listing<'_>,
        group: impl FnOnce() -> Option<&'g str>,
        global: i64,
        lock: Option<usize>,
    ) -> String {
        let reason = self.refusal(listing, group, global, lock);
        let mut letters = reason.chars();
        letters.next().map_or_else(String::new, |first| {
            format!("{}{}.", first.to_uppercase(), letters.as_str())
        })
    }

    fn refusal<'g>(
        &self,
        listing: Listing<'_>,
        group: impl FnOnce() -> Option<&'g str>,
        global: i64,
        lock: Option<usize>,
    ) -> String {
        if let Some(lines) = self.too_low(listing.title, global) {
            return format!("{lines}p is below the {}p minimum", self.minimum(global));
        }
        let title = listing.title.to_lowercase();
        let group = if self.rules.iter().any(Rule::names_a_group) {
            group()
        } else {
            None
        };
        if let Some((at, rule)) = lock.and_then(|at| Some((at, self.rules.get(at)?))) {
            let locked = format!("this show is locked to {}", self.rule_name(at));
            return if !rule.reads(listing.feed) {
                format!("{locked}, which reads another feed")
            } else if !rule.takes_group(group) {
                match group {
                    Some(group) => format!("by {group}, but {locked}"),
                    None => format!("no release group in the title, and {locked}"),
                }
            } else {
                format!("{locked}, which {}", rule.needs(&title))
            };
        }
        let mut near = Vec::new();
        let mut group_differs = false;
        for (at, rule) in self.rules.iter().enumerate() {
            if !rule.reads(listing.feed) {
                continue;
            }
            if !rule.takes_group(group) {
                group_differs = true;
                continue;
            }
            near.push(format!("{} {}", self.rule_name(at), rule.needs(&title)));
            if rule.takes_title(&title) {
                break;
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

    /// "rule 2 (VARYG)".
    pub(crate) fn rule_name(&self, at: usize) -> String {
        let groups: Vec<_> = self
            .rules
            .get(at)
            .map(|rule| terms(&rule.release_group).collect())
            .unwrap_or_default();
        if groups.is_empty() {
            format!("rule {}", at + 1)
        } else {
            format!("rule {} ({})", at + 1, groups.join(" or "))
        }
    }
}

fn terms(list: &str) -> impl Iterator<Item = &str> {
    list.split(',')
        .map(str::trim)
        .filter(|term| !term.is_empty())
}

impl Rule {
    fn reads(&self, feed: i64) -> bool {
        self.feed == 0 || self.feed == feed
    }

    fn names_a_group(&self) -> bool {
        terms(&self.release_group).next().is_some()
    }

    fn takes_group(&self, group: Option<&str>) -> bool {
        !self.names_a_group()
            || group.is_some_and(|group| {
                terms(&self.release_group).any(|name| name.eq_ignore_ascii_case(group))
            })
    }

    /// `title` is lowercase, here and below.
    fn takes_title(&self, title: &str) -> bool {
        let has = |term: &str| title.contains(&term.to_lowercase());
        let mut any = terms(&self.include_any).peekable();
        terms(&self.include).all(has)
            && !terms(&self.exclude).any(has)
            && (any.peek().is_none() || any.any(has))
    }

    /// What the rule wants of a title by its group, like "needs 'Dual' in the title".
    fn needs(&self, title: &str) -> String {
        let listed = |list: &str, present: bool, word: &str| {
            terms(list)
                .filter(|term| title.contains(&term.to_lowercase()) == present)
                .map(|term| format!("'{term}'"))
                .collect::<Vec<_>>()
                .join(word)
        };
        let mut needs = Vec::new();
        let missing = listed(&self.include, false, " and ");
        if !missing.is_empty() {
            needs.push(format!("needs {missing} in the title"));
        }
        if listed(&self.include_any, true, "").is_empty() {
            let options = listed(&self.include_any, false, " or ");
            if !options.is_empty() {
                needs.push(format!("needs {options} in the title"));
            }
        }
        let unwanted = listed(&self.exclude, true, " and ");
        if !unwanted.is_empty() {
            needs.push(format!("excludes {unwanted}"));
        }
        if needs.is_empty() {
            "takes only listings marked trusted".to_owned()
        } else {
            needs.join(" and ")
        }
    }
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
    /// Shows without a stored listing are here too: their feeds carry nothing, which is not the
    /// same as a rule turning it down.
    pub shows: Vec<(i64, String)>,
}

/// What a draft would do with every stored listing. Episodes and locks do not matter to it.
pub fn preview(ctx: &Context<'_>, profile: &Profile) -> Result<Preview> {
    validate(ctx, profile)?;
    // The stored matches leave out low resolutions and shows far from their premiere, which a
    // draft has to explain, so every listing is matched here whatever its quality.
    let shows = Show::select(ctx.conn, "WHERE list_status IN ('CURRENT','PLANNING')", [])?;
    // A previous cour may share all its aliases with an upcoming one.
    // Only use a known premiere, never a later episode from a partial schedule.
    let premieres = ctx
        .conn
        .prepare("SELECT show_id,air_at FROM episodes WHERE number=1 AND air_at IS NOT NULL")?
        .query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, jiff::Timestamp::read(row, 1)?))
        })?
        .collect::<std::result::Result<HashMap<_, _>, _>>()?;
    let tolerance = ctx.tolerance_hours();
    let global = ctx.settings.min_resolution;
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
        "SELECT id,feed_id,title,trusted,published_at FROM feed_items
         ORDER BY coalesce(published_at,first_seen_at) DESC,id DESC",
    )?;
    let mut rows = statement.query([])?;
    let mut result = Vec::new();
    while let Some(row) = rows.next()? {
        let feed = row.get(1)?;
        let title: String = row.get(2)?;
        let listing = Listing {
            feed,
            title: &title,
            trusted: row.get(3)?,
        };
        let parsed = parse_release_title(&title);
        let group = || parsed.release_group.as_deref();
        let rank = profile.rank_by(listing, group, global, None);
        let reason = rank
            .is_none()
            .then(|| profile.why_not_by(listing, group, global, None));
        let published = Option::<jiff::Timestamp>::read(row, 4)?;
        let mut show_ids = if matchers.is_empty() {
            Vec::new()
        } else {
            matching_show_ids(&matchers, &parsed, None)
        };
        show_ids
            .retain(|id| !published_before_air(published, premieres.get(id).copied(), tolerance));
        result.push(PreviewRow {
            id: row.get(0)?,
            on_list: !show_ids.is_empty(),
            show_ids,
            feed,
            group: parsed.release_group,
            rank,
            reason,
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

type ProfileRow = (i64, String, i64, i64, String);

/// Reads a row of `id,name,resolution,wait_minutes,rules`.
fn decode(row: ProfileRow) -> Result<Profile> {
    let (id, name, resolution, wait_minutes, rules) = row;
    let rules =
        serde_json::from_str(&rules).map_err(|_| Error::Invalid("Invalid profile rules".into()))?;
    Ok(Profile {
        id,
        name,
        resolution,
        wait_minutes,
        rules,
    })
}

pub fn list(ctx: &Context<'_>) -> Result<Vec<Profile>> {
    let mut stmt = ctx.conn.prepare(
        "SELECT id,name,resolution,wait_minutes,rules FROM profiles ORDER BY name COLLATE NOCASE",
    )?;
    let rows = stmt.query_map([], |row| ProfileRow::try_from(row))?;
    rows.map(|row| decode(row?)).collect()
}

/// The show's profile, or one that takes any release when it has none.
pub fn for_show(ctx: &Context<'_>, id: Option<i64>) -> Result<Profile> {
    let row = ctx
        .conn
        .prepare_cached(
            "SELECT p.id,p.name,p.resolution,p.wait_minutes,p.rules FROM profiles p
             JOIN show_profiles s ON s.profile_id=p.id WHERE s.show_id=?",
        )?
        .query_row([id], |row| ProfileRow::try_from(row))
        .optional()?;
    row.map_or_else(|| Ok(Profile::any()), decode)
}

pub fn minimum(ctx: &Context<'_>, id: Option<i64>) -> Result<i64> {
    Ok(for_show(ctx, id)?.minimum(ctx.settings.min_resolution))
}

pub fn default_id(ctx: &Context<'_>) -> Result<i64> {
    Ok(crate::context::get_state(ctx.conn, "default_profile", "0")?
        .parse()
        .unwrap_or_default())
}

/// The profile with this id; 0 is none, which takes any release.
pub fn selected(ctx: &Context<'_>, id: i64) -> Result<Profile> {
    if id == 0 {
        Ok(Profile::any())
    } else {
        existing(ctx, id)
    }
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
            ..Rule::default()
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
                    wait_minutes: DEFAULT_WAIT_MINUTES,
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
    list(ctx)?
        .into_iter()
        .find(|p| p.id == id)
        .ok_or_else(|| Error::Invalid("Profile no longer exists.".into()))
}

pub fn set_default(ctx: &mut Context<'_>, id: i64) -> Result<()> {
    existing(ctx, id)?;
    crate::context::set_state(ctx.conn, "default_profile", &id.to_string())?;
    ctx.emit(&["profiles"]);
    Ok(())
}

/// Whether the show is held to a feed the profile does not read.
fn cut_off(show: &Show, profile: &Profile) -> bool {
    show.feed_is_fixed() && show.feed_id.is_some_and(|feed| !profile.allows(feed))
}

/// Gives every show the profile; returns how many changed, and how many were left alone because
/// they are held to a feed it does not read.
pub fn apply_all(ctx: &mut Context<'_>, id: i64) -> Result<(usize, usize)> {
    let profile = existing(ctx, id)?;
    let (mut changed, mut skipped) = (0, 0);
    for show in Show::select(ctx.conn, "ORDER BY id", [])? {
        if for_show(ctx, show.id)?.id == id {
            continue;
        }
        if cut_off(&show, &profile) {
            skipped += 1;
            continue;
        }
        replace(ctx, &show, id)?;
        changed += 1;
    }
    Ok((changed, skipped))
}

/// Refuses to delete a feed a profile names.
pub fn protect_feed(ctx: &Context<'_>, id: i64) -> Result<()> {
    for p in list(ctx)? {
        if p.rules.iter().any(|r| r.feed == id) {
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
    if !(0..=MAX_WAIT_MINUTES).contains(&p.wait_minutes) {
        return Err(Error::Invalid(format!(
            "The wait before a later rule can be 0 to {MAX_WAIT_MINUTES} minutes."
        )));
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
            || (r.feed != 0 && !feeds.iter().any(|f| f.id == Some(r.feed)))
        {
            return Err(Error::Invalid(
                "Check the filter terms and selected feeds.".into(),
            ));
        }
    }
    Ok(())
}

/// Whether an edited rule still takes its releases from the same groups. A group may also move out
/// of the words the title needs and into the release group.
fn keeps_group(before: &Rule, after: &Rule) -> bool {
    if before.names_a_group() {
        return before
            .release_group
            .eq_ignore_ascii_case(&after.release_group);
    }
    after.names_a_group()
        && terms(&after.release_group)
            .all(|group| terms(&before.include).any(|word| word.eq_ignore_ascii_case(group)))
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
            keeps_group(before, after) && before.feed == after.feed && !old.contains(after)
        })
        .map(|_| index)
}

pub fn save(ctx: &mut Context<'_>, p: Profile) -> Result<i64> {
    let name = p.name.trim();
    if name.is_empty() || name.chars().count() > 100 {
        return Err(Error::Invalid(
            "Choose a name of up to 100 characters.".into(),
        ));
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
            "INSERT INTO profiles(name,resolution,wait_minutes,rules) VALUES(?,?,?,?)",
            (name, p.resolution, p.wait_minutes, rules),
        )?;
        ctx.conn.last_insert_rowid()
    } else {
        let old = existing
            .iter()
            .find(|other| other.id == p.id)
            .ok_or_else(|| Error::Invalid("Profile no longer exists.".into()))?;
        let language = ctx.settings.title_language.clone();
        let mut moves = Vec::new();
        for show in Show::select(
            ctx.conn,
            "WHERE feed_id IS NOT NULL AND id IN (SELECT show_id FROM show_profiles WHERE profile_id=?)",
            [p.id],
        )? {
            if !show.completed && !cut_off(&show, old) && cut_off(&show, &p) {
                return Err(Error::Invalid(format!(
                    "Keep a rule for the feed used by '{}' or unlock the show first.",
                    show.title(&language)
                )));
            }
            let lock: Option<i64> = ctx
                .conn
                .prepare_cached("SELECT rule_index FROM release_locks WHERE show_id=?")?
                .query_row([show.id], |row| row.get(0))
                .optional()?;
            let Some(at) = lock.and_then(|at| usize::try_from(at).ok()) else {
                continue;
            };
            let now_at = rule_after_edit(&old.rules, &p.rules, at);
            // A finished show takes nothing more, so its lock does not keep a rule.
            if now_at.is_none() && !show.completed {
                return Err(Error::Invalid(format!(
                    "'{}' is locked to a rule you changed. Duplicate the profile or unlock the show first.",
                    show.title(&language)
                )));
            }
            if now_at != Some(at) {
                moves.push((show.id, now_at));
            }
        }
        for (show, now_at) in moves {
            match now_at.and_then(|at| i64::try_from(at).ok()) {
                Some(at) => ctx.conn.execute(
                    "UPDATE release_locks SET rule_index=? WHERE show_id=?",
                    (at, show),
                )?,
                None => ctx
                    .conn
                    .execute("DELETE FROM release_locks WHERE show_id=?", [show])?,
            };
        }
        ctx.conn.execute(
            "UPDATE profiles SET name=?,resolution=?,wait_minutes=?,rules=? WHERE id=?",
            (name, p.resolution, p.wait_minutes, rules, p.id),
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

/// Gives a show a profile. One held to a feed the profile does not read has to be unlocked first.
pub fn assign(ctx: &mut Context<'_>, show: &Show, id: i64) -> Result<()> {
    if cut_off(show, &existing(ctx, id)?) {
        return Err(Error::Invalid(
            "This profile does not read the feed the show is held to. Unlock the show first."
                .into(),
        ));
    }
    replace(ctx, show, id)
}

fn replace(ctx: &mut Context<'_>, show: &Show, id: i64) -> Result<()> {
    if for_show(ctx, show.id)?.id == id {
        return Ok(());
    }
    // The new profile may pick another group, which names the show its own way.
    ctx.conn.execute(
        "UPDATE shows SET learned_name=NULL,learned_group=NULL WHERE id=?",
        [show.id],
    )?;
    ctx.conn.execute(
        "INSERT OR REPLACE INTO show_profiles(show_id,profile_id) VALUES(?,?)",
        (show.id, id),
    )?;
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
    fn rule(feed: i64) -> Rule {
        Rule {
            feed,
            include: "web, 1080P".into(),
            exclude: "repack,cam".into(),
            ..Rule::default()
        }
    }

    /// An untrusted listing of feed 1.
    fn listed(title: &str) -> Listing<'_> {
        Listing {
            feed: 1,
            title,
            trusted: false,
        }
    }

    #[test]
    fn group_matches_parsed_names_exactly_and_quality_applies_to_every_rule() {
        let mut first = rule(0);
        first.include.clear();
        first.release_group = "subsplease, VARYG".into();
        let mut second = first.clone();
        second.release_group = "Commie".into();
        let p = Profile {
            id: 0,
            name: "HD".into(),
            resolution: 1080,
            wait_minutes: 5,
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
            assert_eq!(p.rank(listed(title), 720, None), want, "{title}");
        }
    }

    #[test]
    fn title_alternatives_combine_with_required_and_excluded_terms() {
        let conn = store::open_in_memory().unwrap();
        let mut caches = Caches::default();
        let mut ctx = Context::new(&conn, START, &mut caches).unwrap();
        let mut first = rule(0);
        first.include_any = " HEVC, x265, ".into();
        let id = save(
            &mut ctx,
            Profile {
                id: 0,
                name: "Codecs".into(),
                resolution: 1080,
                wait_minutes: 5,
                rules: vec![first, rule(0)],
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
            assert_eq!(p.rank(listed(title), 720, None), rank);
        }
        let title = "Show 1080p WEB AVC";
        assert_eq!(p.rank(listed(title), 720, Some(0)), None);
        assert!(
            p.why_not(listed(title), 720, Some(0))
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
        let mut first = rule(0);
        first.release_group = "Grp".into();
        let mut next = first.clone();
        next.include.clear();
        let p = Profile {
            id: 0,
            name: String::new(),
            resolution: 1080,
            wait_minutes: 5,
            rules: vec![first, next],
        };
        let results = preview(&ctx, &p).unwrap().rows;
        assert_eq!(results.len(), 4);
        for row in &results {
            assert_eq!(row.rank, p.rank(listed(&row.title), 1080, None));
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
            wait_minutes: 5,
            rules: vec![rule(0)],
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
        feeds::pin(&mut ctx, &mut original, &b).unwrap();
        let id = save(
            &mut ctx,
            Profile {
                id: 0,
                name: "HD".into(),
                resolution: 1080,
                wait_minutes: 5,
                rules: vec![rule(feeds::feed_id(&a))],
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
        assert_eq!(for_show(&ctx, original.id).unwrap().id, 0);
        assert_eq!(for_show(&ctx, next.id).unwrap().id, id);
        assert_eq!(apply_all(&mut ctx, id).unwrap(), (0, 1));
        assert!(apply_all(&mut ctx, 0).is_err());
        assert!(set_default(&mut ctx, 0).is_err());

        let mut profile = existing(&ctx, id).unwrap();
        profile.rules.push(rule(feeds::feed_id(&b)));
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
        let profile = for_show(&ctx, show.id).unwrap();
        assert_eq!(default_id(&ctx).unwrap(), profile.id);
        let sources: Vec<i64> = profile.rules.iter().map(|rule| rule.feed).collect();
        assert_eq!(sources, [ids[0], ids[1], 0]);
        let listing = Listing {
            feed: ids[1],
            ..listed("[Any] One - 01 1080p")
        };
        assert_eq!(profile.rank(listing, 1080, None), Some(1));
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
            ..Rule::default()
        };
        let mut p = Profile {
            id: 0,
            name: "Seasonal".into(),
            resolution: 1080,
            wait_minutes: 5,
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
        let rank = |lock| p.rank(listed(title), 1080, lock);
        assert_eq!((rank(None), rank(Some(1))), (Some(0), Some(1)));
        p.rules.remove(1);
        let refused = save(&mut ctx, p.clone()).unwrap_err().to_string();
        assert!(refused.contains("'One' is locked"), "{refused}");
        // A finished show takes nothing more, so its lock does not keep the rule.
        conn.execute("UPDATE shows SET completed=1 WHERE id=?", [show.id])
            .unwrap();
        save(&mut ctx, p.clone()).unwrap();
        assert_eq!(locked(&ctx, &show), None);
        assert_eq!(locked(&ctx, &second), Some(1));

        assert_eq!(apply_all(&mut ctx, p.id).unwrap(), (0, 0));
        assert_eq!(locked(&ctx, &second), Some(1));
        let other = Profile {
            id: 0,
            name: "Erai".into(),
            resolution: 1080,
            wait_minutes: 5,
            rules: vec![named("Erai-raws")],
        };
        let other = save(&mut ctx, other).unwrap();
        assert_eq!(apply_all(&mut ctx, other).unwrap(), (2, 0));
        let second = Show::find(&conn, "WHERE id=?", [second.id])
            .unwrap()
            .unwrap();
        assert_eq!((locked(&ctx, &second), second.learned_name), (None, None));
    }

    #[test]
    fn a_lock_follows_a_group_moved_out_of_the_title_words() {
        let with = |group: &str, include: &str| Rule {
            release_group: group.into(),
            include: include.into(),
            ..Rule::default()
        };
        let old = [with("", "varyg,NF")];
        let after = |rule: Rule| rule_after_edit(&old, &[rule], 0);
        assert_eq!(after(with("VARYG", "NF")), Some(0));
        assert_eq!(after(with("ToonsHub", "NF")), None);
        assert_eq!(after(with("VARYG,ToonsHub", "NF")), None);
        assert_eq!(after(with("", "NF")), None);
        let elsewhere = Rule {
            feed: 2,
            ..with("VARYG", "NF")
        };
        assert_eq!(after(elsewhere), None);
    }

    #[test]
    fn a_skipped_listing_says_which_rule_or_lock_it_failed() {
        let named = |group: &str, include: &str, exclude: &str| Rule {
            release_group: group.into(),
            include: include.into(),
            exclude: exclude.into(),
            ..rule(0)
        };
        let p = Profile {
            id: 1,
            name: "Seasonal".into(),
            resolution: 1080,
            wait_minutes: 5,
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
            assert_eq!(p.rank(listed(title), 1080, lock), None);
            assert_eq!(p.why_not(listed(title), 1080, lock), want);
        }
    }

    #[test]
    fn one_feed_can_enforce_trust_and_revoke_it_on_a_later_poll() {
        let conn = store::open_in_memory().unwrap();
        let mut caches = Caches::default();
        let mut ctx = Context::new(&conn, START, &mut caches).unwrap();
        let feed = feeds::add_feed(&mut ctx, "One", "https://one.test/rss", None).unwrap();
        let id = feed.id.unwrap();
        let mut filtered = rule(0);
        filtered.trusted = true;
        let p = Profile {
            id: 0,
            name: "Single".into(),
            resolution: 0,
            wait_minutes: 5,
            rules: vec![filtered, rule(0)],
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
            assert_eq!(p.rank((&stored).into(), 1080, None), expected.then_some(0));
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
    fn rules_stored_with_fields_of_older_versions_still_load() {
        let stored = r#"[{"feed":7,"confirm":0,"resolution":1080,"include":"NF","exclude":""}]"#;
        let profile = decode((1, "Old".into(), 0, 5, stored.into())).unwrap();
        let expected = Rule {
            feed: 7,
            include: "NF".into(),
            ..Rule::default()
        };
        assert_eq!(profile.rules, [expected]);
    }
}
