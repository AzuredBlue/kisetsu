//! Keeping what the feeds publish: store each new article once, and match it to the followed shows.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use jiff::SignedDuration;
use kisetsu_clients::rss::FeedArticle;
use kisetsu_db::schema::{Feed, FeedItem, FeedItemMatch, Show};
use kisetsu_db::storage::{Column, format_timestamp};
use kisetsu_domain::matcher::{Matcher, broad_match, build_matcher, matching_show_ids, signature};
use kisetsu_domain::parsing::{ParsedRelease, parse_release_title, release_resolution};
use kisetsu_domain::schedule::{PREMIERE_SLACK, premiere_out_of_reach};

use crate::context::{Context, MatcherSet, get_state, set_state};
use crate::error::Result;
use crate::facts::facts_for;

/// Articles not matched to any show are kept this long.
const UNMATCHED_KEEP: SignedDuration = SignedDuration::from_hours(30 * 24);
/// Matches of a completed show are kept this long.
const COMPLETED_KEEP: SignedDuration = SignedDuration::from_hours(60 * 24);
/// An episode of a completed show may still get a corrected release (v2 or REPACK) this long
/// after it aired.
pub(crate) const CORRECTED_FOR: SignedDuration = SignedDuration::from_hours(30 * 24);
/// Items kept per show, newest first.
const PER_SHOW_CAP: i64 = 300;
const SIGNATURE_KEY: &str = "match_signature";
/// Items looked at in one statement, well under SQLite's variable limit.
const CHUNK: usize = 500;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IngestResult {
    pub new: usize,
    pub matched: usize,
    pub show_ids: BTreeSet<i64>,
    /// Shows matched on a feed their searches had left out as not carrying them: they are to be
    /// searched again.
    pub reconsider: BTreeSet<i64>,
}

/// Shows whose releases are looked for: already near enough to premiere, and not completed.
///
/// A completed show the user has not watched to the end stays for a while, for corrected
/// releases of what it has from its feed.
pub fn followed_shows(ctx: &Context<'_>) -> Result<Vec<Show>> {
    let corrected_since = ctx.now.saturating_sub(CORRECTED_FOR).unwrap_or(ctx.now);
    let shows = Show::select(
        ctx.conn,
        "WHERE completed = 0 OR (feed_state IN ('PINNED', 'LOCKED') \
         AND coalesce(watched, 0) < total_episodes \
         AND EXISTS (SELECT 1 FROM episodes WHERE show_id = shows.id AND air_at > ?)) ORDER BY id",
        [format_timestamp(corrected_since)],
    )?;
    let facts = facts_for(ctx, &shows)?;
    Ok(shows
        .into_iter()
        .zip(&facts)
        .filter(|(_, facts)| !premiere_out_of_reach(facts, ctx.now))
        .map(|(show, _)| show)
        .collect())
}

/// Each followed show's matcher, and the signature of what it was built from, rebuilt when a
/// show or what it is matched by changed.
pub(crate) fn matchers(ctx: &mut Context<'_>) -> Result<Arc<MatcherSet>> {
    let shows = followed_shows(ctx)?;
    let minimums: HashMap<_, _> = crate::profiles::list(ctx)?
        .into_iter()
        .map(|p| (p.id, p.minimum(ctx.settings.min_resolution)))
        .collect();
    let mut statement = ctx
        .conn
        .prepare_cached("SELECT show_id,profile_id FROM show_profiles")?;
    let overrides = statement
        .query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)))?
        .collect::<std::result::Result<HashMap<_, _>, _>>()?;
    let minimum = |id| {
        overrides
            .get(&id)
            .and_then(|profile| minimums.get(profile))
            .copied()
            .unwrap_or(ctx.settings.min_resolution)
    };
    let aliases: Vec<Vec<String>> = shows.iter().map(Show::effective_aliases).collect();
    let signatures: BTreeMap<i64, String> = shows
        .iter()
        .zip(&aliases)
        .filter_map(|(show, aliases)| {
            let id = show.id?;
            Some((id, matcher_signature(show, id, aliases, minimum(id))))
        })
        .collect();
    if let Some(cached) = ctx
        .caches
        .matchers
        .as_ref()
        .filter(|cached| cached.signatures == signatures)
    {
        return Ok(Arc::clone(cached));
    }
    let built = shows
        .iter()
        .zip(&aliases)
        .filter_map(|(show, aliases)| {
            let matcher = build_matcher(
                aliases,
                show.learned_name.as_deref(),
                minimum(show.id.unwrap_or_default()),
            );
            show.id.map(|id| (id, matcher))
        })
        .collect();
    let set = Arc::new(MatcherSet {
        signatures,
        matchers: built,
    });
    ctx.caches.matchers = Some(Arc::clone(&set));
    Ok(set)
}

/// What a show's matcher is built from. The minimum resolution decides what matches too, so a
/// change to it rematches every show.
fn matcher_signature(show: &Show, id: i64, aliases: &[String], min_resolution: i64) -> String {
    let learned = show.learned_name.as_deref().unwrap_or_default();
    let extra = format!("matcher=3,min_resolution={min_resolution}");
    signature([(id, aliases, learned)], &extra)
}

/// The show's matcher from the cache `matchers` keeps, when it was built from what the show is
/// now.
pub(crate) fn cached_matcher(ctx: &Context<'_>, show: &Show) -> Option<Matcher> {
    let set = ctx.caches.matchers.as_ref()?;
    let id = show.id?;
    let built_from = set.signatures.get(&id)?;
    let now = matcher_signature(
        show,
        id,
        &show.effective_aliases(),
        crate::profiles::minimum(ctx, show.id).ok()?,
    );
    if *built_from != now {
        return None;
    }
    set.matchers
        .iter()
        .find(|(of, _)| *of == id)
        .map(|(_, matcher)| matcher.clone())
}

/// Whether the feed holds an item with this guid.
pub fn is_stored(ctx: &Context<'_>, feed_id: i64, guid: &str) -> Result<bool> {
    Ok(ctx
        .conn
        .prepare_cached("SELECT 1 FROM feed_items WHERE feed_id = ? AND guid = ?")?
        .exists((feed_id, guid))?)
}

/// The feed item an article makes, not yet stored.
pub fn new_item(feed: &Feed, article: &FeedArticle, first_seen_at: jiff::Timestamp) -> FeedItem {
    item_from_release(
        feed,
        article,
        first_seen_at,
        &parse_release_title(&article.title),
    )
}

fn item_from_release(
    feed: &Feed,
    article: &FeedArticle,
    first_seen_at: jiff::Timestamp,
    release: &ParsedRelease,
) -> FeedItem {
    // Every single release is parsed, whatever its resolution: the minimum is a setting that can change later.
    let parsed = (!release.batch).then_some(release);
    FeedItem {
        trusted: article.trusted,
        id: None,
        feed_id: feed.id.unwrap_or_default(),
        guid: article.guid.clone(),
        info_hash: article.info_hash.clone(),
        title: article.title.clone(),
        torrent_url: Some(article.torrent_url.clone()),
        published_at: article.published_at,
        first_seen_at,
        episode_raw: parsed.as_ref().and_then(|parsed| parsed.episode),
        version: parsed.as_ref().map_or(1, |parsed| parsed.version.max(1)),
        release_group: parsed
            .as_ref()
            .and_then(|parsed| parsed.release_group.clone()),
        parsed_title: parsed.map(|parsed| parsed.title.clone()),
    }
}

/// Stores the articles this feed has not shown before and matches them to the followed shows.
pub fn ingest(
    ctx: &mut Context<'_>,
    feed: &Feed,
    articles: &[FeedArticle],
) -> Result<IngestResult> {
    let mut result = IngestResult::default();
    let feed_id = feed.id.unwrap_or_default();
    let set = matchers(ctx)?;
    let now = ctx.now;
    let mut fresh = Vec::new();
    let mut repeated = Vec::new();
    let mut seen = HashSet::new();
    for article in articles {
        if article.title.is_empty() {
            continue;
        }
        if !seen.insert(&article.guid) || is_stored(ctx, feed_id, &article.guid)? {
            repeated.push(article);
            continue;
        }
        let parsed = parse_release_title(&article.title);
        fresh.push((item_from_release(feed, article, now, &parsed), parsed));
    }
    for (item, _) in &mut fresh {
        item.id = Some(item.insert(ctx.conn)?);
    }
    // Refresh cached trust after upgrades or revocations. A reused GUID cannot grant a badge to a
    // different file; some indexers make a new link for every read, so the hash decides first.
    let mut changed = false;
    {
        let mut update = ctx.conn.prepare_cached(
            "UPDATE feed_items SET trusted = (?1 AND title=?4 AND info_hash IS ?5 AND (?5 IS NOT NULL OR torrent_url IS ?6))
            WHERE feed_id=?2 AND guid=?3 AND
            trusted != (?1 AND title=?4 AND info_hash IS ?5 AND (?5 IS NOT NULL OR torrent_url IS ?6))",
        )?;
        for a in repeated {
            changed |= update.execute((
                a.trusted,
                feed_id,
                &a.guid,
                &a.title,
                &a.info_hash,
                &a.torrent_url,
            ))? > 0;
        }
    }
    if changed {
        ctx.emit(&["feed_items", "shows"]);
        result
            .show_ids
            .extend(set.matchers.iter().map(|(id, _)| *id));
    }
    if fresh.is_empty() {
        return Ok(result);
    }
    result.new = fresh.len();
    ctx.emit(&["feed_items"]);
    // A low-resolution release never reaches the grab pass. Check its name only
    // for diagnostics, without inserting a match or changing discovery.
    let relaxed = std::cell::LazyCell::new(|| {
        let mut matchers = set.matchers.clone();
        for (_, matcher) in &mut matchers {
            matcher.min_resolution = 0;
        }
        matchers
    });
    let mut shows = HashMap::new();
    for (item, parsed) in &fresh {
        let resolution = release_resolution(&item.title);
        let low = resolution.filter(|&n| set.matchers.iter().any(|(_, m)| n < m.min_resolution));
        let mut matched = matching_show_ids(&set.matchers, parsed);
        if low.is_some() && matched.is_empty() {
            matched = matching_show_ids(&relaxed, parsed);
        }
        for show_id in matched {
            let minimum = set
                .matchers
                .iter()
                .find(|(id, _)| *id == show_id)
                .map_or(ctx.settings.min_resolution, |(_, m)| m.min_resolution);
            let low = resolution.filter(|n| *n < minimum);
            let show = match shows.entry(show_id) {
                std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(Show::find(ctx.conn, "WHERE id = ?", [show_id])?)
                }
            };
            if let Some(show) = show.as_ref().filter(|show| !show.paused) {
                if let Some(lines) = low {
                    tracing::info!(
                        "{}: skipped {} from {}. {lines}p is below the {minimum}p minimum.",
                        show.title(&ctx.settings.title_language),
                        item.title,
                        feed.name
                    );
                } else if show.feed_is_fixed() && show.feed_id != feed.id {
                    tracing::info!(
                        "{}: skipped {} from {}. This show uses another feed.",
                        show.title(&ctx.settings.title_language),
                        item.title,
                        feed.name
                    );
                }
            }
            if low.is_some() {
                continue;
            }
            insert_match(ctx, item.id.unwrap_or_default(), show_id)?;
            result.show_ids.insert(show_id);
            result.matched += 1;
            if ctx
                .caches
                .skipped
                .get(&show_id)
                .is_some_and(|feeds| feeds.contains(&feed_id))
            {
                result.reconsider.insert(show_id);
            }
        }
    }
    if result.matched > 0 {
        ctx.emit(&["shows"]);
    }
    Ok(result)
}

fn insert_match(ctx: &Context<'_>, item_id: i64, show_id: i64) -> Result<()> {
    FeedItemMatch { item_id, show_id }.insert(ctx.conn)?;
    Ok(())
}

/// Redo all active matches while retaining the history of completed shows.
fn rematch(ctx: &mut Context<'_>) -> Result<()> {
    let set = matchers(ctx)?;
    let kept = no_longer_matched(ctx, &set)?;
    ctx.conn.execute(
        &format!(
            "DELETE FROM feed_item_matches WHERE show_id NOT IN ({})",
            id_list(&kept)
        ),
        [],
    )?;
    for (item_id, title) in item_titles(ctx)? {
        let parsed = parse_release_title(&title);
        for show_id in matching_show_ids(&set.matchers, &parsed) {
            insert_match(ctx, item_id, show_id)?;
        }
    }
    store_signatures(ctx, &set.signatures)?;
    ctx.emit(&["shows"]);
    Ok(())
}

/// The completed shows that are not followed. They are not matched any more, so the Releases tab
/// of each lives on the matches it has until `prune` ages them out.
fn no_longer_matched(ctx: &Context<'_>, set: &MatcherSet) -> Result<Vec<i64>> {
    let mut completed: Vec<i64> = ctx
        .conn
        .prepare_cached("SELECT id FROM shows WHERE completed = 1")?
        .query_map([], |row| row.get(0))?
        .collect::<std::result::Result<_, _>>()?;
    completed.retain(|id| !set.signatures.contains_key(id));
    Ok(completed)
}

fn id_list(ids: &[i64]) -> String {
    ids.iter()
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

/// Every stored item's id and title.
fn item_titles(ctx: &Context<'_>) -> Result<Vec<(i64, String)>> {
    let mut statement = ctx
        .conn
        .prepare_cached("SELECT id, title FROM feed_items ORDER BY id")?;
    let titles = statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<std::result::Result<_, _>>()?;
    Ok(titles)
}

/// The signatures as stored: a JSON object by show id.
fn store_signatures(ctx: &Context<'_>, signatures: &BTreeMap<i64, String>) -> Result<()> {
    set_state(
        ctx.conn,
        SIGNATURE_KEY,
        &serde_json::json!(signatures).to_string(),
    )
}

/// Redoes the matches of the shows that were added, removed, or whose aliases or learned name
/// changed since they were made.
///
/// Only those shows are tried against every stored item; the items they touch are then matched
/// again against every followed show, so a title several shows compete for still goes to the
/// right one. Returns whether anything was redone.
pub fn ensure_matches_current(ctx: &mut Context<'_>) -> Result<bool> {
    let set = matchers(ctx)?;
    let stored = serde_json::from_str::<HashMap<String, Option<String>>>(&get_state(
        ctx.conn,
        SIGNATURE_KEY,
        "",
    )?)
    .ok();
    let Some(stored) = stored else {
        // Nothing to compare with (a new database, or one from before signatures were kept per show).
        rematch(ctx)?;
        return Ok(true);
    };
    let stored: HashMap<i64, Option<&str>> = stored
        .iter()
        .filter_map(|(id, value)| Some((id.parse().ok()?, value.as_deref())))
        .collect();
    let changed: BTreeSet<i64> = set
        .signatures
        .iter()
        .filter(|(id, signature)| stored.get(id).copied().flatten() != Some(signature.as_str()))
        .map(|(id, _)| *id)
        .collect();
    let removed: BTreeSet<i64> = stored
        .keys()
        .filter(|id| !set.signatures.contains_key(id))
        .copied()
        .collect();
    if changed.is_empty() && removed.is_empty() {
        return Ok(false);
    }
    rematch_affected(ctx, &set, &changed, &removed)?;
    store_signatures(ctx, &set.signatures)?;
    ctx.emit(&["shows"]);
    Ok(true)
}

/// `rematch` limited to the items the changed or removed shows matched before or match now.
fn rematch_affected(
    ctx: &Context<'_>,
    set: &MatcherSet,
    changed: &BTreeSet<i64>,
    removed: &BTreeSet<i64>,
) -> Result<()> {
    let kept = no_longer_matched(ctx, set)?;
    let touched: Vec<i64> = changed.union(removed).copied().collect();
    let mut affected: BTreeSet<i64> = ctx
        .conn
        .prepare(&format!(
            "SELECT DISTINCT item_id FROM feed_item_matches WHERE show_id IN ({})",
            id_list(&touched)
        ))?
        .query_map([], |row| row.get(0))?
        .collect::<std::result::Result<_, _>>()?;
    let newcomers: Vec<_> = set
        .matchers
        .iter()
        .filter(|(show_id, _)| changed.contains(show_id))
        .map(|(_, matcher)| matcher)
        .collect();
    let titles: BTreeMap<i64, String> = item_titles(ctx)?.into_iter().collect();
    for (item_id, title) in &titles {
        if !affected.contains(item_id) && !newcomers.is_empty() {
            let parsed = parse_release_title(title);
            if newcomers
                .iter()
                .any(|matcher| broad_match(matcher, &parsed))
            {
                affected.insert(*item_id);
            }
        }
    }
    let gone: Vec<i64> = removed
        .iter()
        .filter(|id| !kept.contains(id))
        .copied()
        .collect();
    if !gone.is_empty() {
        ctx.conn.execute(
            &format!(
                "DELETE FROM feed_item_matches WHERE show_id IN ({})",
                id_list(&gone)
            ),
            [],
        )?;
    }
    let ordered: Vec<i64> = affected.into_iter().collect();
    for chunk in ordered.chunks(CHUNK) {
        ctx.conn.execute(
            &format!(
                "DELETE FROM feed_item_matches WHERE item_id IN ({}) AND show_id NOT IN ({})",
                id_list(chunk),
                id_list(&kept)
            ),
            [],
        )?;
    }
    for item_id in ordered {
        let Some(title) = titles.get(&item_id) else {
            continue;
        };
        let parsed = parse_release_title(title);
        for show_id in matching_show_ids(&set.matchers, &parsed) {
            insert_match(ctx, item_id, show_id)?;
        }
    }
    Ok(())
}

/// Drops what no longer makes sense to keep; returns how many rows went.
pub fn prune(ctx: &mut Context<'_>) -> Result<usize> {
    let conn = ctx.conn;
    let mut removed = 0;

    // A release published well before its show's first episode aired belongs to an earlier
    // season; nothing can use it. Undated items stay.
    let first_airs: Vec<(i64, jiff::Timestamp)> = conn
        .prepare_cached(
            "SELECT show_id, min(air_at) FROM episodes WHERE air_at IS NOT NULL GROUP BY show_id",
        )?
        .query_map([], |row| {
            Ok((i64::read(row, 0)?, jiff::Timestamp::read(row, 1)?))
        })?
        .collect::<std::result::Result<_, _>>()?;
    // Look up only the items matched to each show, without rescanning the feed for every cutoff.
    let mut before_premiere = conn.prepare(
        "DELETE FROM feed_item_matches WHERE show_id = ? AND EXISTS \
         (SELECT 1 FROM feed_items WHERE id = feed_item_matches.item_id AND published_at < ?)",
    )?;
    for (show_id, first_air) in first_airs {
        let cutoff = first_air
            .saturating_sub(PREMIERE_SLACK)
            .unwrap_or(first_air);
        removed += before_premiere.execute((show_id, format_timestamp(cutoff)))?;
    }

    // A show that has not started airing has no releases of its own.
    let shows = Show::select(conn, "WHERE completed = 0 ORDER BY id", [])?;
    let facts = facts_for(ctx, &shows)?;
    let not_started: Vec<i64> = facts
        .iter()
        .filter(|facts| premiere_out_of_reach(facts, ctx.now))
        .map(|facts| facts.id)
        .collect();
    if !not_started.is_empty() {
        removed += conn.execute(
            &format!(
                "DELETE FROM feed_item_matches WHERE show_id IN ({})",
                id_list(&not_started)
            ),
            [],
        )?;
    }

    let completed_cutoff = ctx.now.saturating_sub(COMPLETED_KEEP).unwrap_or(ctx.now);
    removed += conn.execute(
        "DELETE FROM feed_item_matches WHERE show_id IN (SELECT id FROM shows WHERE completed = 1) \
         AND item_id IN (SELECT id FROM feed_items WHERE coalesce(published_at, first_seen_at) < ?)",
        [format_timestamp(completed_cutoff)],
    )?;

    // A broad feed can fill the display cap with other groups before the
    // grabber gets to a recovered episode. Retain the recent search results
    // while an aired episode is still missing, even across a paused week.
    let unmatched_cutoff =
        format_timestamp(ctx.now.saturating_sub(UNMATCHED_KEEP).unwrap_or(ctx.now));
    let counts: Vec<(i64, i64)> = conn
        .prepare_cached("SELECT show_id, count(*) FROM feed_item_matches GROUP BY show_id")?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<std::result::Result<_, _>>()?;
    for show_id in counts
        .into_iter()
        .filter(|(_, count)| *count > PER_SHOW_CAP)
        .map(|(show_id, _)| show_id)
    {
        removed += conn.execute(
            "DELETE FROM feed_item_matches WHERE show_id = ?1 AND \
             (NOT EXISTS (SELECT 1 FROM episodes WHERE show_id=?1 AND status IN ('WANTED','MISSED') AND air_at<=?4) \
              OR item_id IN (SELECT id FROM feed_items WHERE first_seen_at < ?3)) AND item_id NOT IN \
             (SELECT feed_items.id FROM feed_items \
              JOIN feed_item_matches ON feed_item_matches.item_id = feed_items.id \
              WHERE feed_item_matches.show_id = ?1 \
              ORDER BY feed_items.published_at DESC, feed_items.first_seen_at DESC LIMIT ?2)",
            (show_id, PER_SHOW_CAP,&unmatched_cutoff,format_timestamp(ctx.now)),
        )?;
    }

    // A pruned item looks new again when the feed still lists it, which re-adds it and its matches.
    removed += conn.execute(
        "DELETE FROM feed_items \
         WHERE id NOT IN (SELECT item_id FROM feed_item_matches) AND first_seen_at < ?",
        [&unmatched_cutoff],
    )?;
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::Caches;
    use crate::fakes::{START, anilist_show};
    use crate::shows::show_from_entry;

    #[test]
    fn a_repeated_guid_can_revoke_trust_within_the_first_response() {
        let conn = kisetsu_db::store::open_in_memory().unwrap();
        conn.execute(
            "INSERT INTO feeds(id,name,url,priority) VALUES (1,'Nyaa','url',1)",
            [],
        )
        .unwrap();
        let feed = Feed::find(&conn, "", []).unwrap().unwrap();
        let mut caches = Caches::default();
        let mut ctx = Context::new(&conn, START, &mut caches).unwrap();
        let mut article = crate::fakes::article("Show - 01", Some(START), None, None, None);
        article.trusted = true;
        let mut revoked = article.clone();
        revoked.trusted = false;
        ingest(&mut ctx, &feed, &[article, revoked]).unwrap();
        let items = FeedItem::select(&conn, "", []).unwrap();
        assert_eq!(items.len(), 1);
        assert!(!items[0].trusted);
    }

    #[test]
    fn recently_recovered_matches_survive_the_cap_until_the_gap_is_filled() {
        let conn = kisetsu_db::store::open_in_memory().unwrap();
        show_from_entry(&anilist_show(1, "Show"), false)
            .insert(&conn)
            .unwrap();
        conn.execute_batch(
            "INSERT INTO feeds(id,name,url,priority) VALUES (1,'Nyaa','url',1);
             INSERT INTO episodes(show_id,number,air_at,schedule_state,status,attempts)
             VALUES (1,1,'2026-09-25 00:00:00','AIRED','MISSED',0);
             WITH RECURSIVE items(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM items WHERE n<350)
             INSERT INTO feed_items(id,feed_id,guid,title,first_seen_at,version)
             SELECT n,1,n,'Show','2026-09-26 00:00:00',1 FROM items;
             INSERT INTO feed_item_matches SELECT id,1 FROM feed_items;",
        )
        .unwrap();
        let mut caches = Caches::default();
        let mut ctx = Context::new(&conn, START, &mut caches).unwrap();
        assert_eq!(prune(&mut ctx).unwrap(), 0);
        conn.execute("UPDATE episodes SET status='COMPLETED'", [])
            .unwrap();
        assert_eq!(prune(&mut ctx).unwrap(), 50);
    }

    #[test]
    fn pruning_uses_each_shows_premiere_and_keeps_undated_items() {
        let conn = kisetsu_db::store::open_in_memory().unwrap();
        for id in [1, 2] {
            show_from_entry(&anilist_show(id, "Show"), false)
                .insert(&conn)
                .unwrap();
        }
        conn.execute_batch(
            "INSERT INTO feeds(id, name, url, priority) VALUES (1, 'feed', 'url', 1);
             INSERT INTO episodes(show_id, number, air_at, schedule_state, status, attempts)
             VALUES (1, 1, '2026-09-10 00:00:00', 'AIRED', 'WANTED', 0),
                    (2, 1, '2026-09-11 00:00:00', 'AIRED', 'WANTED', 0);
             INSERT INTO feed_items(id, feed_id, guid, title, first_seen_at, published_at, version)
             VALUES (1, 1, 'shared', '', '2026-09-07 00:00:00', '2026-09-07 00:00:00.000000', 1),
                    (2, 1, 'undated', '', '2026-09-07 00:00:00', NULL, 1);
             INSERT INTO feed_item_matches VALUES (1, 1), (1, 2), (2, 2);",
        )
        .unwrap();
        let mut caches = Caches::default();
        let mut ctx = Context::new(&conn, START, &mut caches).unwrap();
        assert_eq!(prune(&mut ctx).unwrap(), 1);
        assert_eq!(prune(&mut ctx).unwrap(), 0);
        let kept = FeedItemMatch::select(&conn, "ORDER BY item_id", []).unwrap();
        assert_eq!(
            kept.iter()
                .map(|m| (m.item_id, m.show_id))
                .collect::<Vec<_>>(),
            [(1, 1), (2, 2)]
        );
    }
}
