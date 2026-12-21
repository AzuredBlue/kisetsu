//! An explicit, reviewed conversion of ranked feeds on one indexer. Never run on startup.
use crate::{
    Error, Result, backup,
    context::{Context, get_state, set_state},
    feeds,
    profiles::{self, Rule},
};
use kisetsu_clients::feed_filters::shared_feed;
use kisetsu_db::schema::Show;
use kisetsu_domain::parsing::extract_release_group_tag;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::{
    hash::{BuildHasher, RandomState},
    sync::LazyLock,
};

#[derive(Serialize, Deserialize, PartialEq, Debug)]
#[serde(deny_unknown_fields)]
pub struct Source {
    name: String,
    revision: String,
    uploader: Option<String>,
    rule: Rule,
    fixed: Vec<String>,
}

#[derive(Serialize, Deserialize, PartialEq, Debug)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    profile: profiles::Profile,
    sources: Vec<Source>,
    shows: usize,
    listings: i64,
    duplicates: i64,
    target: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub plan: Plan,
    pub groups: Vec<String>,
}

fn invalid(message: &str) -> Error {
    Error::Invalid(message.into())
}

/// Set while an upgraded database still has the offer to combine its feeds.
const OFFER_KEY: &str = "feed_merge:offer";

pub(crate) fn make_offer(ctx: &Context<'_>) -> Result<()> {
    set_state(ctx.conn, OFFER_KEY, "1")
}

fn withdraw_offer(ctx: &Context<'_>) -> Result<()> {
    ctx.conn
        .execute("DELETE FROM app_state WHERE key=?", [OFFER_KEY])?;
    Ok(())
}

/// The plan to offer: `None` once answered, and while the feeds cannot be combined.
pub fn offer(ctx: &Context<'_>) -> Result<Option<Plan>> {
    if get_state(ctx.conn, OFFER_KEY, "")?.is_empty() {
        return Ok(None);
    }
    match review(ctx) {
        Ok(plan) => Ok(Some(plan)),
        Err(Error::Invalid(_)) => Ok(None),
        Err(error) => Err(error),
    }
}

pub fn decline(ctx: &mut Context<'_>) -> Result<()> {
    withdraw_offer(ctx)?;
    ctx.emit(&["feeds"]);
    Ok(())
}

fn review(ctx: &Context<'_>) -> Result<Plan> {
    Ok(prepare(ctx)?.0)
}

// Compare URLs on the server. An API key must never be round-tripped through the dialog.
fn prepare(ctx: &Context<'_>) -> Result<(Plan, String)> {
    static REVISIONS: LazyLock<RandomState> = LazyLock::new(RandomState::new);
    let ranked = feeds::ranked(ctx)?;
    if !(2..=24).contains(&ranked.len()) {
        return Err(invalid(
            "Choose between 2 and 24 ranked feeds on one indexer to combine.",
        ));
    }
    let mut saved = profiles::list(ctx)?;
    if saved.len() != 1 {
        return Err(invalid(
            "Combining feeds requires a single profile. Your custom profiles have been left unchanged.",
        ));
    }
    let profile = saved.remove(0);
    let order: Vec<_> = profile.rules.iter().map(|r| r.feed).collect();
    let original: Vec<_> = ranked
        .iter()
        .take(23)
        .map(feeds::feed_id)
        .chain([0])
        .collect();
    if profile.id != profiles::default_id(ctx)?
        || order != original
        || profile.rules.iter().any(|r| {
            r.trusted
                || !r.release_group.is_empty()
                || !r.include.is_empty()
                || !r.include_any.is_empty()
                || !r.exclude.is_empty()
        })
    {
        return Err(invalid(
            "This profile already has custom rules or a different feed order. Combining would overwrite them.",
        ));
    }
    let shows = Show::select(ctx.conn, "ORDER BY id", [])?;
    let mut sources = Vec::new();
    let mut destination = None;
    for feed in &ranked {
        let id = feeds::feed_id(feed);
        let shared = shared_feed(&feed.url).ok_or_else(|| Error::Invalid(format!(
            "Cannot convert '{}'. Use simple searches on Nyaa, Torznab (including nekoBT), Tokyo Toshokan or Anime Tosho.", feed.name
        )))?;
        let target = (shared.label, shared.address);
        if destination.as_ref().is_some_and(|first| first != &target) {
            return Err(invalid(
                "Feeds must use the same indexer, account, categories and options. Keep distinct sources in separate profile rules.",
            ));
        }
        destination = Some(target);
        let filter = shared.filters;
        let mut counts = BTreeMap::<String, usize>::new();
        if filter.uploader.is_some() {
            let mut query = ctx
                .conn
                .prepare_cached("SELECT title FROM feed_items WHERE feed_id=?")?;
            for title in query.query_map([id], |r| r.get::<_, String>(0))? {
                if let Some(group) = extract_release_group_tag(&title?) {
                    *counts.entry(group).or_default() += 1;
                }
            }
            // A show held to this feed keeps its group, which may have no listing stored.
            for show in shows
                .iter()
                .filter(|s| s.feed_is_fixed() && s.feed_id == feed.id)
            {
                if let Some(group) = &show.learned_group {
                    counts.entry(group.clone()).or_default();
                }
            }
        }
        // A single account may publish under several tags. Put its most frequent tag first.
        let mut tags: Vec<_> = counts.into_iter().collect();
        tags.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
        let group = if tags.is_empty() {
            filter.uploader.clone().unwrap_or_default()
        } else {
            tags.into_iter()
                .map(|(tag, _)| tag)
                .collect::<Vec<_>>()
                .join(", ")
        };
        let fixed = shows
            .iter()
            .filter(|s| s.feed_is_fixed() && s.feed_id == feed.id)
            .map(|s| s.title(&ctx.settings.title_language))
            .collect();
        sources.push(Source {
            name: feed.name.clone(),
            revision: format!("{:016x}", REVISIONS.hash_one(&feed.url)),
            uploader: filter.uploader,
            fixed,
            rule: Rule {
                feed: id,
                trusted: filter.trusted,
                release_group: group,
                include: filter.include.join(","),
                exclude: filter.exclude.join(","),
                include_any: String::new(),
            },
        });
    }
    let conn = ctx.conn;
    // A show held to one feed is numbered by that feed only.
    if conn
        .prepare(
            "SELECT 1 FROM episode_offsets o JOIN shows s ON s.id=o.show_id
             WHERE s.feed_state NOT IN ('PINNED','LOCKED') OR s.feed_id=o.feed_id
             GROUP BY o.show_id HAVING count(DISTINCT o.offset)>1",
        )?
        .exists([])?
    {
        return Err(invalid(
            "A show has different episode offsets on different feeds. Resolve the numbering before combining.",
        ));
    }
    // A site can edit a title, and some indexers make a new download link for every search. The
    // hash tells whether it is still the same release.
    if conn.prepare("SELECT 1 FROM feed_items GROUP BY guid HAVING count(DISTINCT info_hash)>1 OR (count(info_hash)<count(*) AND count(DISTINCT title)>1)")?.exists([])? {
        return Err(invalid("Two different releases share a listing ID. The feeds cannot be combined safely."));
    }
    let (listings, duplicates) = conn.query_row(
        "SELECT count(DISTINCT guid),count(*)-count(DISTINCT guid) FROM feed_items",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let (target, address) = destination.ok_or_else(|| invalid("No feeds to combine."))?;
    Ok((
        Plan {
            profile,
            sources,
            shows: shows.len(),
            listings,
            duplicates,
            target,
        },
        address,
    ))
}

pub fn apply(ctx: &mut Context<'_>, request: Request) -> Result<String> {
    let (plan, address) = prepare(ctx)?;
    if plan != request.plan || request.groups.len() != plan.sources.len() {
        return Err(invalid(
            "The feed setup changed. Review the migration again.",
        ));
    }
    let mut profile = plan.profile;
    profile.rules.clear();
    let shows = Show::select(ctx.conn, "ORDER BY id", [])?;
    for (source, group) in plan.sources.iter().zip(request.groups) {
        let mut rule = source.rule.clone();
        rule.release_group = group.trim().to_owned();
        if source.uploader.is_some() && rule.release_group.is_empty() {
            return Err(invalid("Choose a release group for each uploader."));
        }
        for show in shows
            .iter()
            .filter(|s| s.feed_is_fixed() && s.feed_id == Some(rule.feed))
        {
            if let Some(locked) = &show.learned_group {
                if !rule.release_group.is_empty()
                    && !rule
                        .release_group
                        .split(',')
                        .any(|g| g.trim().eq_ignore_ascii_case(locked))
                {
                    return Err(Error::Invalid(format!(
                        "Include '{}' for '{}' to preserve its lock.",
                        locked,
                        show.title(&ctx.settings.title_language)
                    )));
                }
            }
        }
        profile.rules.push(rule);
    }
    profiles::validate(ctx, &profile)?;
    let saved = backup::safety_copy(ctx, "feed-merge")?
        .ok_or_else(|| invalid("A backup file is required before combining feeds."))?;
    withdraw_offer(ctx)?;
    let target = feeds::add_feed(ctx, &plan.target, &address, None)?;
    let id = feeds::feed_id(&target);
    // Keep the union of show matches when the same listing occurred on several feeds, and the title
    // it was last seen with. A conflicting trust flag must not promote a release to trusted.
    let conn = ctx.conn;
    conn.execute_batch("
        CREATE TEMP TABLE merged_items AS SELECT guid,max(id) AS keep,min(trusted) AS trusted,
            min(first_seen_at) AS first_seen FROM feed_items GROUP BY guid;
        CREATE UNIQUE INDEX merged_guid ON merged_items(guid);
        INSERT OR IGNORE INTO feed_item_matches(item_id,show_id)
            SELECT m.keep,x.show_id FROM feed_item_matches x JOIN feed_items f ON f.id=x.item_id
            JOIN merged_items m ON m.guid=f.guid WHERE m.keep!=f.id;
        DELETE FROM feed_items WHERE id NOT IN (SELECT keep FROM merged_items);
        UPDATE feed_items SET (trusted,first_seen_at)=(SELECT trusted,first_seen FROM merged_items m WHERE m.guid=feed_items.guid);
        DROP TABLE merged_items;
        DELETE FROM episode_offsets WHERE feed_id!=(
            SELECT feed_id FROM shows WHERE id=show_id AND feed_state IN ('PINNED','LOCKED'));
        DELETE FROM episode_offsets WHERE id NOT IN (
            SELECT first_value(id) OVER (PARTITION BY show_id ORDER BY
                CASE source WHEN 'MANUAL' THEN 0 WHEN 'CONFIRMED' THEN 1 ELSE 2 END,evidence_count DESC,id)
            FROM episode_offsets);
        DELETE FROM release_locks;
    ")?;
    for table in [
        "feed_items",
        "downloads",
        "events",
        "episode_offsets",
        "shows",
    ] {
        conn.execute(
            &format!("UPDATE {table} SET feed_id=? WHERE feed_id IS NOT NULL"),
            [id],
        )?;
    }
    for rule in &mut profile.rules {
        rule.feed = id;
    }
    profiles::save(ctx, profile)?;
    for (rank, source) in plan.sources.iter().enumerate() {
        for show in shows
            .iter()
            .filter(|s| s.feed_is_fixed() && s.feed_id == Some(source.rule.feed))
        {
            feeds::remember_rule(ctx, show, Some(id), rank)?;
        }
        conn.execute(
            "DELETE FROM app_state WHERE key=?",
            [format!("nyaa:history:{}", source.rule.feed)],
        )?;
    }
    conn.execute("DELETE FROM feeds WHERE id!=?", [id])?;
    conn.execute("UPDATE feeds SET priority=1 WHERE id=?", [id])?;
    ctx.caches.known_items = None;
    ctx.caches.skipped.clear();
    ctx.caches.read_windows.clear();
    ctx.caches.searched.clear();
    ctx.caches.release_decisions.clear();
    ctx.caches.carried.clear();
    ctx.caches.unnamed = None;
    ctx.emit(&[
        "feeds",
        "feed_items",
        "profiles",
        "shows",
        "history",
        "episodes",
    ]);
    Ok(saved.display().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        context::Caches,
        fakes::{START, anilist_show, article},
        ingest, shows,
    };
    use kisetsu_clients::nyaa::BASE;
    use kisetsu_db::store;
    use std::path::Path;

    fn request(ctx: &Context<'_>) -> Request {
        let plan = review(ctx).unwrap();
        let groups = plan
            .sources
            .iter()
            .map(|s| s.rule.release_group.clone())
            .collect();
        Request { plan, groups }
    }

    #[test]
    fn merge_preserves_ranks_and_pins_and_writes_a_restorable_backup() {
        let dir = tempfile::tempdir().unwrap();
        let conn = store::open(&dir.path().join("test.db")).unwrap();
        let mut caches = Caches::default();
        let mut ctx = Context::new(&conn, START, &mut caches).unwrap();
        let first = feeds::add_feed(
            &mut ctx,
            "Uploader",
            &format!("{BASE}&u=account&q=1080p+-HEVC"),
            None,
        )
        .unwrap();
        let second = feeds::add_feed(&mut ctx, "Other", BASE, None).unwrap();
        profiles::ensure_default(&mut ctx).unwrap();
        let listed = [anilist_show(1, "One"), anilist_show(2, "Two")];
        let mut added = shows::apply_anilist(&mut ctx, &listed).unwrap().added;
        let mut locked = added.remove(1);
        let grab = feeds::Evidence::Grab;
        feeds::lock(&mut ctx, &mut locked, &first, grab, None, Some("OldTeam")).unwrap();
        let mut show = added.remove(0);
        for (feed, offset) in [(&first, 12), (&second, 0)] {
            conn.execute(
                "INSERT INTO episode_offsets(show_id,feed_id,offset,source,evidence_count) VALUES(?,?,?,'MANUAL',1)",
                (show.id, feed.id, offset),
            )
            .unwrap();
        }
        feeds::pin(&mut ctx, &mut show, &second).unwrap();
        let items = ["[Team] One - 01 (1080p)", "[TeamRaws] One - 02 (1080p)"]
            .map(|t| article(t, Some(START), None, None, None));
        ingest::ingest(&mut ctx, &first, &items).unwrap();
        ingest::ingest(&mut ctx, &second, &items[..1]).unwrap();
        let mut stale = request(&ctx);
        stale.plan.sources.reverse();
        assert!(apply(&mut ctx, stale).is_err());
        let mut bad = request(&ctx);
        bad.groups[0].clear();
        assert!(apply(&mut ctx, bad).is_err());
        assert_eq!(feeds::ranked(&ctx).unwrap().len(), 2);
        assert!(offer(&ctx).unwrap().is_some());
        let req = request(&ctx);
        assert_eq!((req.plan.listings, req.plan.duplicates), (2, 1));
        assert_eq!(req.groups[0], "Team, TeamRaws, OldTeam");
        let archive = apply(&mut ctx, req).unwrap();
        assert!(offer(&ctx).unwrap().is_none());
        assert_eq!(feeds::ranked(&ctx).unwrap().len(), 1);
        assert_eq!(feeds::locked_rule(&ctx, &show, &second).unwrap(), Some(1));
        let p = profiles::list(&ctx).unwrap().remove(0);
        let rank = |title| {
            let feed = feeds::feed_id(&second);
            let listing = profiles::Listing {
                feed,
                title,
                trusted: false,
            };
            p.rank(listing, 1080, None)
        };
        assert_eq!(rank(&items[1].title), Some(0));
        assert_eq!(rank("[Team] One - 01 (1080p HEVC)"), Some(1));
        assert_eq!(
            conn.query_row("SELECT count(*) FROM feed_items", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            2
        );
        let count = |sql: &str| conn.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
        assert_eq!(count("SELECT max(offset) FROM episode_offsets"), 0);
        let scratch = tempfile::tempdir().unwrap();
        let staged = backup::unpack(Path::new(&archive), scratch.path()).unwrap();
        backup::restore(&mut ctx, &staged, "").unwrap();
        assert_eq!(review(&ctx).unwrap().duplicates, 1);
    }

    #[test]
    fn only_an_upgraded_database_is_offered_the_merge_until_declined() {
        for upgraded in [true, false] {
            let conn = store::open_in_memory().unwrap();
            let mut caches = Caches::default();
            let mut ctx = Context::new(&conn, START, &mut caches).unwrap();
            if !upgraded {
                profiles::ensure_default(&mut ctx).unwrap();
            }
            for (name, query) in [("A", "&q=One"), ("B", "&q=Two")] {
                feeds::add_feed(&mut ctx, name, &format!("{BASE}{query}"), None).unwrap();
            }
            profiles::ensure_default(&mut ctx).unwrap();
            assert_eq!(offer(&ctx).unwrap().is_some(), upgraded);
            decline(&mut ctx).unwrap();
            profiles::ensure_default(&mut ctx).unwrap();
            assert!(offer(&ctx).unwrap().is_none());
        }
    }

    #[test]
    fn custom_rules_and_conflicting_listing_ids_are_never_overwritten() {
        let conn = store::open_in_memory().unwrap();
        let mut caches = Caches::default();
        let mut ctx = Context::new(&conn, START, &mut caches).unwrap();
        let a = feeds::add_feed(&mut ctx, "A", BASE, None).unwrap();
        let b = feeds::add_feed(&mut ctx, "B", &format!("{BASE}&q=Test"), None).unwrap();
        profiles::ensure_default(&mut ctx).unwrap();
        let mut p = review(&ctx).unwrap().profile;
        p.rules[0].trusted = true;
        profiles::save(&mut ctx, p.clone()).unwrap();
        assert!(review(&ctx).is_err());
        p.rules[0].trusted = false;
        let any = profiles::Profile {
            rules: p.rules[2..].to_vec(),
            ..p.clone()
        };
        profiles::save(&mut ctx, any).unwrap();
        assert!(review(&ctx).is_err());
        profiles::save(&mut ctx, p).unwrap();
        for feed in [&a, &b] {
            // The site edited the title, and its links differ from one search to the next.
            let link = Some(feed.name.as_str());
            let item = article(&feed.name, Some(START), Some("edited"), None, link);
            ingest::ingest(&mut ctx, feed, &[item]).unwrap();
        }
        assert!(review(&ctx).is_ok());
        for feed in [&a, &b] {
            let hash = Some(feed.name.as_str());
            let item = article("Title", Some(START), Some("reused"), hash, None);
            ingest::ingest(&mut ctx, feed, &[item]).unwrap();
        }
        assert!(review(&ctx).is_err());
    }
    #[test]
    fn nekobt_migration_keeps_search_rank_and_does_not_expose_the_api_key() {
        let dir = tempfile::tempdir().unwrap();
        let conn = store::open(&dir.path().join("test.db")).unwrap();
        let mut caches = Caches::default();
        let mut ctx = Context::new(&conn, START, &mut caches).unwrap();
        let base = "https://nekobt.to/api/torznab/api";
        let a = feeds::add_feed(
            &mut ctx,
            "First",
            &format!("{base}?t=search&cat=5070&apikey=private&q=Knight-Subs"),
            None,
        )
        .unwrap();
        let b = feeds::add_feed(
            &mut ctx,
            "Second",
            &format!("{base}?apikey=private&q=ToonsHub&cat=5070&t=search"),
            None,
        )
        .unwrap();
        profiles::ensure_default(&mut ctx).unwrap();
        let items = kisetsu_clients::rss::parse_feed(
            include_bytes!("../../clients/src/rss/fixtures/nekobt.xml"),
            None,
        )
        .unwrap();
        ingest::ingest(&mut ctx, &a, &items[..1]).unwrap();
        ingest::ingest(&mut ctx, &b, &items[1..]).unwrap();
        let req = request(&ctx);
        assert_eq!(req.plan.target, "nekoBT");
        assert!(
            !serde_json::to_string(&req.plan)
                .unwrap()
                .contains("private")
        );
        apply(&mut ctx, req).unwrap();
        let shared = feeds::ranked(&ctx).unwrap().remove(0);
        assert_eq!(
            shared.url,
            format!("{base}?apikey=private&cat=5070&t=search")
        );
        let p = profiles::list(&ctx).unwrap().remove(0);
        let listing = |at: usize| profiles::Listing {
            feed: feeds::feed_id(&shared),
            title: &items[at].title,
            trusted: false,
        };
        for (index, item) in items.iter().enumerate() {
            assert!(!item.title.contains("{Tags:"));
            assert!(!item.trusted);
            assert_eq!(p.rank(listing(index), 1080, None), Some(index));
        }
        let preview = profiles::preview(&ctx, &p).unwrap();
        assert_eq!(preview.rows.len(), 2);
        let mut trusted = p;
        trusted.rules[0].trusted = true;
        assert_eq!(trusted.rank(listing(0), 1080, None), None);
    }

    #[test]
    fn merging_requires_the_same_indexer_and_settings() {
        let conn = store::open_in_memory().unwrap();
        let mut caches = Caches::default();
        let mut ctx = Context::new(&conn, START, &mut caches).unwrap();
        feeds::add_feed(
            &mut ctx,
            "A",
            "http://localhost:9696/1/api?t=search&cat=5070&apikey=a&q=First",
            None,
        )
        .unwrap();
        let second = feeds::add_feed(
            &mut ctx,
            "B",
            "http://localhost:9696/1/api?t=search&cat=5070&apikey=a&q=Second",
            None,
        )
        .unwrap();
        profiles::ensure_default(&mut ctx).unwrap();
        let stale = request(&ctx);
        for url in [
            "http://localhost:9696/2/api?t=search&cat=5070&apikey=a&q=Second",
            "http://localhost:9696/1/api?t=search&cat=5070&apikey=b&q=Second",
            "http://localhost:9696/1/api?t=search&cat=5000&apikey=a&q=Second",
            BASE,
        ] {
            conn.execute(
                "UPDATE feeds SET url=? WHERE id=?",
                kisetsu_db::rusqlite::params![url, second.id],
            )
            .unwrap();
            assert!(review(&ctx).is_err());
        }
        conn.execute(
            "UPDATE feeds SET url=replace(url,'apikey=a','apikey=b')",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE feeds SET url=replace(?,'apikey=a','apikey=b') WHERE id=?",
            kisetsu_db::rusqlite::params![second.url, second.id],
        )
        .unwrap();
        assert_ne!(review(&ctx).unwrap(), stale.plan);
        assert!(apply(&mut ctx, stale).is_err());
    }
}
