//! Reusable selection rules. Feed identity and show locks are independent of title filters.
use crate::{Error, Result, context::Context};
use kisetsu_db::{rusqlite::OptionalExtension, schema::Show};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    pub feed: i64,
    #[serde(default)]
    pub trusted: bool,
    // Preserve previously saved checks until the user explicitly replaces them.
    #[serde(default)]
    pub confirm: i64,
    pub include: String,
    pub exclude: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    pub id: i64,
    pub name: String,
    pub resolution: i64,
    pub rules: Vec<Rule>,
}

impl Profile {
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
    pub fn rank(
        &self,
        ctx: &Context<'_>,
        feed: i64,
        title: &str,
        hash: Option<&str>,
        trusted: bool,
    ) -> Result<Option<usize>> {
        let lower = title.to_lowercase();
        let contains = |term: &str| lower.contains(&term.trim().to_lowercase());
        for (i, r) in self.rules.iter().enumerate() {
            if (r.feed != 0 && r.feed != feed)
                || !r.include.split(',').all(contains)
                || r.exclude
                    .split(',')
                    .filter(|s| !s.trim().is_empty())
                    .any(contains)
            {
                continue;
            }
            if r.trusted && !trusted {
                return Ok(None);
            }
            if r.confirm != 0 {
                let Some(hash) =
                    hash.filter(|h| h.len() == 40 && h.bytes().all(|c| c.is_ascii_hexdigit()))
                else {
                    return Ok(None);
                };
                // A later catch-all rule must not bypass a pending confirmation.
                let known = ctx
                    .conn
                    .prepare_cached(
                        "SELECT EXISTS(SELECT 1 FROM feed_items WHERE feed_id=? AND info_hash=?)",
                    )?
                    .query_row((r.confirm, hash), |row| row.get::<_, bool>(0))?;
                if r.confirm == feed || !known {
                    return Ok(None);
                }
            }
            return Ok(Some(i));
        }
        Ok(None)
    }
}

fn decode(id: i64, name: String, resolution: i64, rules: String) -> Result<Profile> {
    let rules =
        serde_json::from_str(&rules).map_err(|_| Error::Invalid("Invalid profile rules".into()))?;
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
    Ok(ctx.conn.prepare_cached("SELECT p.resolution FROM profiles p JOIN show_profiles s ON s.profile_id=p.id WHERE s.show_id=?")?
        .query_row([id],|r|r.get::<_,i64>(0)).optional()?.filter(|&n|n>0).unwrap_or(ctx.settings.min_resolution))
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

pub fn save(ctx: &mut Context<'_>, p: Profile) -> Result<i64> {
    let name = p.name.trim();
    if name.is_empty()
        || name.len() > 100
        || name.eq_ignore_ascii_case("any")
        || !matches!(p.resolution, 0 | 480 | 720 | 1080)
        || !(1..=24).contains(&p.rules.len())
    {
        return Err(Error::Invalid(
            "Choose a profile name, a resolution and 1–24 rules.".into(),
        ));
    }
    let feeds = crate::feeds::ranked(ctx)?;
    for r in &p.rules {
        if r.include.len() > 512
            || r.exclude.len() > 512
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
        let mut stmt=ctx.conn.prepare("SELECT l.rule_index FROM release_locks l JOIN show_profiles s ON s.show_id=l.show_id WHERE s.profile_id=?")?;
        for index in stmt.query_map([p.id], |r| r.get::<_, u8>(0))? {
            let i = usize::from(index?);
            if old.rules.get(..=i) != p.rules.get(..=i) {
                return Err(Error::Invalid("A show is locked to a rule you changed. Duplicate the profile or unlock that show first.".into()));
            }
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
    if ctx.conn.execute("DELETE FROM profiles WHERE id=? AND NOT EXISTS(SELECT 1 FROM show_profiles WHERE profile_id=?)",(id,id))?==0 {
        return Err(Error::Invalid("Move shows off this profile before deleting it.".into()));
    }
    ctx.emit(&["profiles"]);
    Ok(())
}

pub fn assign(ctx: &mut Context<'_>, show: &Show, id: i64) -> Result<()> {
    if id != 0 {
        let profile = list(ctx)?
            .into_iter()
            .find(|p| p.id == id)
            .ok_or_else(|| Error::Invalid("Profile no longer exists.".into()))?;
        if show.feed_is_fixed() && show.feed_id.is_some_and(|f| !profile.allows(f)) {
            return Err(Error::Invalid(
                "Choose a feed allowed by this profile or reset to auto-discovery.".into(),
            ));
        }
    }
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
            include: "web, 1080P".into(),
            exclude: "repack,cam".into(),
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
                    stored.trusted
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
        assert_eq!(p.rank(&ctx, source, title, None, false).unwrap(), None);
        assert_eq!(
            p.rank(&ctx, source, title, Some(&hash), false).unwrap(),
            None
        );
        let stored = article(title, Some(START), None, Some(&hash), None);
        ingest::ingest(&mut ctx, &other, &[stored]).unwrap();
        assert_eq!(
            p.rank(&ctx, source, title, Some(&hash), false).unwrap(),
            Some(0)
        );
        assert_eq!(
            p.rank(&ctx, confirm, title, Some(&hash), false).unwrap(),
            None
        );
        assert_eq!(
            p.rank(&ctx, source, "WEB 1080p REPACK", Some(&hash), false)
                .unwrap(),
            None
        );
        assert_eq!(
            p.rank(&ctx, source, title, Some(&"b".repeat(40)), false)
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
