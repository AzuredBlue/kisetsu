//! Searching the feeds' sites for past episodes that scrolled out of the RSS ("Search older").

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};

use jiff::{SignedDuration, Timestamp};
use kisetsu_clients::rss::{FeedArticle, FeedFetchError};
use kisetsu_clients::sites::{self, Grouping, Site};
use kisetsu_clients::{listing_pages::Pages, nyaa, traffic};
use kisetsu_db::rusqlite::Params;
use kisetsu_db::schema::{Episode, Feed, Show};
use kisetsu_db::storage::format_timestamp;
use kisetsu_domain::enums::EpisodeStatus;
use kisetsu_domain::matcher::{Matcher, broad_match, build_matcher, decide};
use kisetsu_domain::numbering::SeasonFacts;
use kisetsu_domain::parsing::parse_release_title;
use kisetsu_domain::schedule::{
    AIR_DATE_TOLERANCE, PUBLISHED_BEFORE_AIR_SLACK, WEEK, plausible_for_show,
};
use tracing::{debug, info, warn};

use crate::context::{Context, SearchRecord, get_state, set_state, setup_reviewing};
use crate::downloads;
use crate::error::Result;
use crate::facts::facts_for;
use crate::feeds;
use crate::grab;
use crate::ingest;
use crate::profiles::Listing;

/// The same search is not repeated for the same missing episodes within this time,
const REPEAT: SignedDuration = SignedDuration::from_hours(6);
/// which doubles, up to this, for each search in a row that found nothing (a show no feed
/// carries).
const REPEAT_MAX: SignedDuration = SignedDuration::from_hours(7 * 24);
const SEARCH_KEY: &str = "backfill:search:";

/// A show with episodes to search for, and what the search is made of.
#[derive(Debug, Clone, PartialEq)]
pub struct Due {
    pub profile: crate::profiles::Profile,
    pub global_resolution: i64,
    pub locked_rule: Option<usize>,
    pub show_id: i64,
    pub name: String,
    pub terms: Vec<String>,
    pub feeds: Vec<Feed>,
    pub missing: Vec<i64>,
    /// What was asked: the terms, the feeds and the episodes.
    pub signature: u64,
    pub first_air: Option<Timestamp>,
    /// What maps a feed's episode numbers onto the show's, as the grab does.
    pub air_times: Vec<(i64, Timestamp)>,
    pub target_count: Option<i64>,
    pub latest_aired: Option<i64>,
    pub tolerance_hours: i64,
    /// The name SubsPlease's schedule gives the show, searched for first on SubsPlease.
    pub subsplease_name: Option<String>,
}

/// Which shows `due` looks at, and how hard.
#[derive(Debug, Clone, Copy, Default)]
pub struct DueOptions {
    /// Only this show, which also covers a paused one, and with `unmanaged` a finished one.
    pub show_id: Option<i64>,
    /// Ignore that the same search ran lately.
    pub force: bool,
    /// Also count finished episodes Kisetsu holds no torrent for.
    pub unmanaged: bool,
    /// A search the user asked for: feeds that seem not to carry the show are asked too.
    pub everywhere: bool,
    /// Also the paused shows.
    pub paused: bool,
}

fn hash_of(
    ctx: &Context<'_>,
    show: &Show,
    terms: &[String],
    feeds: &[Feed],
    missing: &[i64],
    subsplease_name: Option<&str>,
    selection: (&crate::profiles::Profile, Option<usize>),
) -> u64 {
    let mut hasher = DefaultHasher::new();
    (
        show.anilist_id,
        &show.aliases_json,
        &show.custom_aliases_json,
        &show.learned_name,
        &show.learned_group,
        ctx.settings.min_resolution,
        ctx.tolerance_hours(),
        subsplease_name,
        selection,
    )
        .hash(&mut hasher);
    terms.hash(&mut hasher);
    for feed in feeds {
        (feed.id, &feed.url).hash(&mut hasher);
    }
    missing.hash(&mut hasher);
    hasher.finish()
}

/// Old databases have the time of the last search, but only newer ones remember what it asked.
fn previous_search(ctx: &Context<'_>, show: &Show) -> Result<Option<(u64, u32)>> {
    let Some(show_id) = show.id.filter(|_| show.last_backfill_at.is_some()) else {
        return Ok(None);
    };
    if let Some(record) = ctx.caches.searched.get(&show_id) {
        return Ok(Some((record.signature, record.fruitless)));
    }
    let stored = get_state(ctx.conn, &format!("{SEARCH_KEY}{show_id}"), "")?;
    Ok(stored.split_once(':').and_then(|(signature, fruitless)| {
        Some((signature.parse().ok()?, fruitless.parse().ok()?))
    }))
}

/// Clears the saved search when a show is removed.
pub fn forget_search(ctx: &Context<'_>, show_id: i64) -> Result<()> {
    ctx.conn.execute(
        "DELETE FROM app_state WHERE key = ?",
        [format!("{SEARCH_KEY}{show_id}")],
    )?;
    Ok(())
}

/// The feeds a show's search may ask.
fn searchable_feeds(ctx: &Context<'_>, show: &Show) -> Result<Vec<Feed>> {
    let mut all_feeds = feeds::ranked(ctx)?;
    let profile = crate::profiles::for_show(ctx, show.id)?;
    // A locked show reads one feed; searching others would only fill the store with releases it
    // may not use.
    let fixed = show.feed_id.filter(|_| show.feed_is_fixed());
    all_feeds.retain(|feed| {
        profile.reads(feeds::feed_id(feed), fixed) && sites::site_of(&feed.url).is_some()
    });
    // The feed that may hold the best release first, so the later ones may not have to be asked.
    all_feeds.sort_by_key(|feed| profile.first_rule_for(feeds::feed_id(feed)));
    Ok(all_feeds)
}

/// The feeds that do not carry the show, so a search of them would find nothing.
///
/// A feed that ever listed the show, or on which a search found it, carries it. Otherwise:
///
/// - A feed lists its newest releases. When its last read reached back past one of the show's
///   aired episodes, far enough that a release of it would be listed even if posted early, and
///   was read late enough that it would have been posted, the feed lacks the show.
/// - A SubsPlease feed lacks an airing show SubsPlease's own schedule leaves out
///   (`note_schedule`).
fn lacking(ctx: &Context<'_>, show: &Show, show_feeds: &[Feed]) -> Result<HashSet<i64>> {
    let windows: HashMap<i64, (Timestamp, Timestamp)> = show_feeds
        .iter()
        .filter_map(|feed| {
            let id = feed.id?;
            Some((id, *ctx.caches.read_windows.get(&id)?))
        })
        .collect();
    let off_schedule = show
        .id
        .is_some_and(|id| ctx.caches.off_schedule.contains(&id));
    if windows.is_empty() && !off_schedule {
        return Ok(HashSet::new());
    }
    let carrying: HashSet<i64> = ctx
        .conn
        .prepare_cached(
            "SELECT DISTINCT feed_items.feed_id FROM feed_items \
             JOIN feed_item_matches ON feed_item_matches.item_id = feed_items.id \
             WHERE feed_item_matches.show_id = ?",
        )?
        .query_map([show.id], |row| row.get(0))?
        .collect::<std::result::Result<_, _>>()?;
    let mut lacking: HashSet<i64> = show_feeds
        .iter()
        .filter(|feed| {
            off_schedule
                && sites::site_of(&feed.url) == Some(Site::SubsPlease)
                && feed.id.is_some_and(|id| !carrying.contains(&id))
        })
        .filter_map(|feed| feed.id)
        .collect();
    let aired: Vec<Timestamp> = if windows.is_empty() {
        Vec::new()
    } else {
        Episode::select(
            ctx.conn,
            "WHERE show_id = ? AND air_at IS NOT NULL AND air_at <= ?",
            (show.id, format_timestamp(ctx.now)),
        )?
        .into_iter()
        .filter_map(|episode| episode.air_at)
        .collect()
    };
    lacking.extend(
        windows
            .iter()
            .filter(|(feed_id, _)| !carrying.contains(feed_id))
            .filter(|(_, (oldest, read_at))| {
                aired.iter().any(|air| {
                    oldest
                        .saturating_add(PUBLISHED_BEFORE_AIR_SLACK)
                        .is_ok_and(|from| from <= *air)
                        && air
                            .saturating_add(AIR_DATE_TOLERANCE)
                            .is_ok_and(|to| to <= *read_at)
                })
            })
            .map(|(feed_id, _)| *feed_id),
    );
    Ok(lacking)
}

/// A site schedule can only help when an aired episode is eligible for a search.
pub fn needs_subsplease_schedule(ctx: &Context<'_>) -> Result<bool> {
    if subsplease_feeds(ctx)?.is_empty() {
        return Ok(false);
    }
    Ok(ctx
        .conn
        .prepare_cached(
            "SELECT 1 FROM episodes JOIN shows ON shows.id = episodes.show_id \
         WHERE shows.completed = 0 AND (shows.paused = 0 OR ?) \
         AND episodes.status IN ('WANTED', 'MISSED') AND episodes.air_at <= ? LIMIT 1",
        )?
        .exists((setup_reviewing(ctx.conn)?, format_timestamp(ctx.now)))?)
}

fn subsplease_feeds(ctx: &Context<'_>) -> Result<Vec<i64>> {
    Ok(Feed::select(ctx.conn, "ORDER BY id", [])?
        .into_iter()
        .filter(|feed| sites::site_of(&feed.url) == Some(Site::SubsPlease))
        .filter_map(|feed| feed.id)
        .collect())
}

/// The show ids a query selects.
fn show_ids(ctx: &Context<'_>, sql: &str, params: impl Params) -> Result<HashSet<i64>> {
    Ok(ctx
        .conn
        .prepare_cached(sql)?
        .query_map(params, |row| row.get(0))?
        .collect::<std::result::Result<_, _>>()?)
}

/// Takes SubsPlease's schedule in: which airing shows it leaves out, so its feeds are not
/// searched for them.
///
/// Only a show airing week by week now (an episode in the last week and one still to come) is
/// judged, as that is all the schedule lists. It is matched as a release named after the
/// schedule's title would be. The schedule is not assumed complete: when it leaves out a show
/// airing now that a SubsPlease feed carries, it is not used at all.
pub fn note_schedule(ctx: &mut Context<'_>, titles: Option<&[String]>) -> Result<()> {
    ctx.caches.off_schedule.clear();
    ctx.caches.schedule_names.clear();
    let feeds_on = subsplease_feeds(ctx)?;
    let Some(titles) = titles.filter(|titles| !titles.is_empty()) else {
        return Ok(());
    };
    if feeds_on.is_empty() {
        return Ok(());
    }
    let week_ago = ctx.now.saturating_sub(WEEK).unwrap_or(ctx.now);
    let mut airing_ids = show_ids(
        ctx,
        "SELECT show_id FROM episodes WHERE air_at > ? AND air_at <= ?",
        (format_timestamp(week_ago), format_timestamp(ctx.now)),
    )?;
    let upcoming = show_ids(
        ctx,
        "SELECT show_id FROM episodes WHERE air_at > ?",
        [format_timestamp(ctx.now)],
    )?;
    airing_ids.retain(|id| upcoming.contains(id));
    let set = ingest::matchers(ctx)?;
    for (show_id, matcher) in &set.matchers {
        let named = titles.iter().find(|title| {
            let release = parse_release_title(&format!("[SubsPlease] {title} - 01 (1080p).mkv"));
            broad_match(matcher, &release)
        });
        if let Some(named) = named {
            ctx.caches.schedule_names.insert(*show_id, named.clone());
        }
    }
    let off: HashSet<i64> = set
        .matchers
        .iter()
        .map(|(show_id, _)| *show_id)
        .filter(|id| airing_ids.contains(id) && !ctx.caches.schedule_names.contains_key(id))
        .collect();
    let feed_list = feeds_on
        .iter()
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    let carried = show_ids(
        ctx,
        &format!(
            "SELECT feed_item_matches.show_id FROM feed_item_matches \
             JOIN feed_items ON feed_items.id = feed_item_matches.item_id \
             WHERE feed_items.feed_id IN ({feed_list})"
        ),
        [],
    )?;
    let both: BTreeSet<i64> = off.intersection(&carried).copied().collect();
    if !both.is_empty() {
        let mut names = Vec::new();
        for id in &both {
            if let Some(show) = Show::find(ctx.conn, "WHERE id = ?", [id])? {
                names.push(show.title(&ctx.settings.title_language));
            }
        }
        names.sort();
        warn!(
            "SubsPlease's schedule leaves out {}, which its feed carries, so it is not used to skip searches.",
            names.join(", ")
        );
        return Ok(());
    }
    ctx.caches.off_schedule = off;
    Ok(())
}

/// Shows with an aired episode that is still wanted and that no stored feed item can supply.
///
/// Searching is only for what the feeds have lost, and only on feeds that may carry the show
/// (`lacking`), unless `everywhere` (a search the user asked for) or `unmanaged`, which also
/// counts finished episodes Kisetsu holds no torrent for. `unsearchable`, when given, collects
/// the ids of shows skipped because no feed can be searched or the show has no usable search term.
pub fn due(
    ctx: &mut Context<'_>,
    options: DueOptions,
    mut unsearchable: Option<&mut Vec<i64>>,
) -> Result<Vec<Due>> {
    let shows = match options.show_id {
        Some(id) => Show::select(ctx.conn, "WHERE id = ?", [id])?,
        None => Show::select(
            ctx.conn,
            "WHERE completed = 0 AND (paused = 0 OR ?) ORDER BY id",
            [options.paused],
        )?,
    };
    let mut result = Vec::new();
    for show in shows {
        let wanted = outstanding(ctx, &show, options.unmanaged)?;
        if wanted.is_empty() {
            continue;
        }
        let Some(show_id) = show.id else {
            continue;
        };
        // The names that found releases before come first, so the few terms searched include them.
        let custom = show.custom_aliases();
        let aliases = show.aliases();
        let titles = std::iter::once(show.learned_name.as_deref())
            .chain(custom.iter().map(|alias| Some(alias.as_str())))
            .chain([show.title_romaji.as_deref(), show.title_english.as_deref()])
            .chain(aliases.iter().map(|alias| Some(alias.as_str())));
        let terms = sites::search_terms(titles);
        let mut show_feeds = searchable_feeds(ctx, &show)?;
        if terms.is_empty() || show_feeds.is_empty() {
            if let Some(unsearchable) = unsearchable.as_deref_mut() {
                unsearchable.push(show_id);
            }
            continue;
        }
        let covered = grab::covered_numbers(ctx, &show)?;
        let missing: Vec<i64> = wanted
            .into_iter()
            .filter(|number| !covered.contains(number))
            .collect();
        if missing.is_empty() {
            continue;
        }
        if !(options.unmanaged || options.everywhere) {
            // Saved files may come from a feed that has since stopped carrying the show, so they
            // are looked for everywhere.
            let skipped = lacking(ctx, &show, &show_feeds)?;
            show_feeds.retain(|feed| feed.id.is_some_and(|id| !skipped.contains(&id)));
            // A release from one of them later has the show searched again
            // (`ingest::IngestResult::reconsider`).
            if skipped.is_empty() {
                ctx.caches.skipped.remove(&show_id);
            } else {
                ctx.caches.skipped.insert(show_id, skipped);
            }
            if show_feeds.is_empty() {
                continue;
            }
        }
        let subsplease_name = show_feeds
            .iter()
            .any(|feed| sites::site_of(&feed.url) == Some(Site::SubsPlease))
            .then(|| ctx.caches.schedule_names.get(&show_id))
            .flatten()
            .cloned();
        let locked_rule = show_feeds
            .iter()
            .find(|f| f.id == show.feed_id)
            .map(|feed| crate::feeds::locked_rule(ctx, &show, feed))
            .transpose()?
            .flatten();
        let profile = crate::profiles::for_show(ctx, show.id)?;
        let signature = hash_of(
            ctx,
            &show,
            &terms,
            &show_feeds,
            &missing,
            subsplease_name.as_deref(),
            (&profile, locked_rule),
        );
        if let Some(at) = show.last_backfill_at.filter(|_| !options.force) {
            let wait = match previous_search(ctx, &show)? {
                Some((last, fruitless)) if last == signature => Some(repeat(fruitless)),
                Some(_) => None,
                None => Some(REPEAT),
            };
            if wait.is_some_and(|wait| ctx.now.duration_since(at) < wait) {
                continue;
            }
        }
        let facts = facts_for(ctx, std::slice::from_ref(&show))?;
        let Some(facts) = facts.first() else {
            continue;
        };
        let state = grab::show_state(ctx, &show, facts)?;
        result.push(Due {
            profile,
            global_resolution: ctx.settings.min_resolution,
            locked_rule,
            show_id,
            name: show.title(&ctx.settings.title_language),
            terms,
            feeds: show_feeds,
            missing,
            signature,
            first_air: state.first_air,
            air_times: state.air_times,
            target_count: Some(state.target_count),
            latest_aired: state.newest_aired,
            tolerance_hours: ctx.tolerance_hours(),
            subsplease_name,
        });
    }
    Ok(result)
}

/// How long the same search waits: longer after each one in a row that found nothing.
fn repeat(fruitless: u32) -> SignedDuration {
    let doublings = fruitless.saturating_sub(1).min(16);
    REPEAT
        .checked_mul(1_i32 << doublings)
        .map_or(REPEAT_MAX, |wait| wait.min(REPEAT_MAX))
}

/// The aired episodes to search for. In a finished season one AniList never dated has aired too;
/// with no dates at all a search could not tell the season from an earlier one.
fn outstanding(ctx: &Context<'_>, show: &Show, unmanaged: bool) -> Result<Vec<i64>> {
    let rows = Episode::select(
        ctx.conn,
        "WHERE show_id = ?1 AND (air_at <= ?2 OR air_at IS NULL AND ?3 AND EXISTS \
         (SELECT 1 FROM episodes WHERE show_id = ?1 AND air_at IS NOT NULL)) ORDER BY number",
        (
            show.id,
            format_timestamp(ctx.now),
            crate::shows::finished_airing(ctx, show),
        ),
    )?;
    let mut numbers = Vec::new();
    for episode in rows {
        match episode.status {
            EpisodeStatus::Wanted | EpisodeStatus::Missed => numbers.push(episode.number),
            EpisodeStatus::Completed if unmanaged => {
                let cur = downloads::current(ctx, &episode)?;
                if cur.is_none_or(|cur| cur.info_hash.is_none()) {
                    numbers.push(episode.number);
                }
            }
            _ => {}
        }
    }
    Ok(numbers)
}

/// The show's aired, still wanted episodes that a stored feed item can supply: what the grab takes
/// once the show is not paused.
pub fn grabbable(ctx: &mut Context<'_>, show: &Show) -> Result<Vec<i64>> {
    let wanted = outstanding(ctx, show, false)?;
    if wanted.is_empty() {
        return Ok(wanted);
    }
    let covered = grab::covered_numbers(ctx, show)?;
    Ok(wanted
        .into_iter()
        .filter(|number| covered.contains(number))
        .collect())
}

/// Whether the show's aired episodes were searched for, or no search has anything left to look
/// for.
///
/// A show without air dates has not been searched, however empty the search looks.
pub fn search_completed(ctx: &mut Context<'_>, show_id: i64) -> Result<bool> {
    let dated = ctx
        .conn
        .prepare_cached("SELECT 1 FROM episodes WHERE show_id = ? AND air_at IS NOT NULL")?
        .exists([show_id])?;
    if !dated {
        return Ok(false);
    }
    if ctx.caches.searched.contains_key(&show_id) {
        return Ok(true);
    }
    let options = DueOptions {
        show_id: Some(show_id),
        force: true,
        ..DueOptions::default()
    };
    Ok(due(ctx, options, None)?.is_empty())
}

/// Whether a search of the feeds' sites for these episodes is still to run, so they may yet turn
/// up.
pub fn search_pending(ctx: &mut Context<'_>, show_id: i64, numbers: &[i64]) -> Result<bool> {
    if let Some(last) = ctx.caches.searched.get(&show_id)
        && numbers.iter().all(|number| last.episodes.contains(number))
    {
        return Ok(false);
    }
    let options = DueOptions {
        show_id: Some(show_id),
        ..DueOptions::default()
    };
    Ok(!due(ctx, options, None)?.is_empty())
}

/// The episodes of one show that a search the user asks for would look for (empty: nothing is
/// missing).
pub fn missing_episodes(ctx: &mut Context<'_>, show_id: i64, unmanaged: bool) -> Result<Vec<i64>> {
    let options = DueOptions {
        show_id: Some(show_id),
        force: true,
        unmanaged,
        everywhere: true,
        paused: false,
    };
    Ok(due(ctx, options, None)?
        .into_iter()
        .next()
        .map(|item| item.missing)
        .unwrap_or_default())
}

/// Whether the show has episodes to look for but no feed or search term to look with.
pub fn search_unavailable(ctx: &mut Context<'_>, show_id: i64, unmanaged: bool) -> Result<bool> {
    let mut skipped = Vec::new();
    let options = DueOptions {
        show_id: Some(show_id),
        force: true,
        unmanaged,
        everywhere: false,
        paused: false,
    };
    due(ctx, options, Some(&mut skipped))?;
    Ok(skipped.contains(&show_id))
}

/// A search shared by several shows is sized to fill at most this share of a page, as the
/// releases it will list are only estimated (one per aired episode), and a page that comes back
/// full has left the oldest of them out.
const SHARED_PAGE_SHARE: f64 = 0.6;

impl Due {
    /// The show's episodes that one feed's releases are for, each with the first rule that takes
    /// one of them.
    ///
    /// A feed counting on from an earlier season ("49" for episode 1) is mapped, so its releases
    /// count as found. Without the show's schedule the numbers are taken as they are.
    fn covered(&self, releases: &[Release], now: Timestamp) -> Covered {
        let newest_raw = releases.iter().map(|release| release.raw).max();
        let numbers: Vec<_> = releases
            .iter()
            .map(|release| (release.raw, release.published_at))
            .collect();
        let facts = self.target_count.map(|target_count| SeasonFacts {
            offset: None,
            latest_aired: self.latest_aired,
            target_count,
            air_times: &self.air_times,
            releases: &numbers,
            tolerance_hours: self.tolerance_hours,
            now,
        });
        let mut covered = Covered::new();
        for release in releases {
            let number = match &facts {
                Some(facts) => {
                    let mapped = facts.map_episode(release.raw, release.published_at, newest_raw);
                    mapped.local
                }
                None => Some(release.raw),
            };
            if let Some(number) = number {
                add_rule(&mut covered, number, release.rule);
            }
        }
        covered
    }

    /// No release of a missing episode was published before this.
    fn search_back_to(&self) -> Option<Timestamp> {
        self.missing
            .iter()
            .map(|number| {
                let aired = self.air_times.iter().find(|(of, _)| of == number);
                aired.map(|(_, at)| *at)
            })
            .min()
            .flatten()
            .or(self.first_air)
            .map(|air| air.saturating_sub(WEEK).unwrap_or(air))
    }

    /// Whether the feed cannot have a better release of any missing episode than `covered` does:
    /// each has one of the first rule that reads the feed, or of an earlier rule.
    fn settled_for(&self, feed: &Feed, covered: &Covered) -> bool {
        let first = self
            .locked_rule
            .or_else(|| self.profile.first_rule_for(feeds::feed_id(feed)));
        self.missing.iter().all(|number| {
            covered
                .get(number)
                .is_some_and(|rule| first.is_none_or(|first| *rule <= first))
        })
    }
}

/// What a search returned, by feed id, and whether it stopped early.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Searched {
    pub articles: Vec<(i64, Vec<FeedArticle>)>,
    /// Why the site cut the search short.
    pub stopped: Option<String>,
    /// A failed feed request is no evidence that the site held nothing.
    pub failed: bool,
}

impl Searched {
    fn add(&mut self, feed_id: i64, articles: &[FeedArticle]) {
        match self.articles.iter_mut().find(|(id, _)| *id == feed_id) {
            Some((_, held)) => held.extend_from_slice(articles),
            None => self.articles.push((feed_id, articles.to_vec())),
        }
    }
}

/// The episodes a release was found for, each with the first rule of the show's profile that
/// takes one.
type Covered = BTreeMap<i64, usize>;

fn add_rule(covered: &mut Covered, number: i64, rule: usize) {
    let first = covered.entry(number).or_insert(rule);
    *first = rule.min(*first);
}

/// A shared first feed page and the episodes it already covers.
#[derive(Default)]
pub struct SharedSearch {
    found: Searched,
    covered: Covered,
}

/// A release of a show in what a feed listed.
struct Release {
    /// The episode number in its title.
    raw: i64,
    published_at: Option<Timestamp>,
    /// The rule of the show's profile that takes it.
    rule: usize,
}

/// Asks a site's search for a feed's releases of a term.
pub trait Searcher {
    fn listing_page(
        &self,
        pages: Pages,
        address: &str,
        page: usize,
    ) -> std::result::Result<Vec<FeedArticle>, FeedFetchError>;
    /// The releases, or `None` when this kind of feed cannot be searched.
    fn search(
        &self,
        feed_url: &str,
        term: &str,
        now: Timestamp,
    ) -> std::result::Result<Option<Vec<FeedArticle>>, FeedFetchError>;
}

/// How to tell the show's releases from other titles.
pub fn matcher_for(show: &Show, min_resolution: i64) -> Matcher {
    build_matcher(
        &show.effective_aliases(),
        show.learned_name.as_deref(),
        min_resolution,
    )
}

/// The releases of the show among the articles.
fn releases_in(
    feed: &Feed,
    articles: &[FeedArticle],
    item: &Due,
    matcher: &Matcher,
    now: Timestamp,
) -> Vec<Release> {
    let mut found = Vec::new();
    for article in articles {
        if !plausible_for_show(article.published_at, item.first_air, now) {
            continue;
        }
        let listing = Listing {
            feed: feeds::feed_id(feed),
            title: &article.title,
            trusted: article.trusted,
        };
        let Some(rule) = item
            .profile
            .rank(listing, item.global_resolution, item.locked_rule)
        else {
            continue;
        };
        let parsed = parse_release_title(&article.title);
        let (matched, _) = decide(matcher, &parsed, false);
        if let Some(raw) = parsed.episode.filter(|raw| matched && *raw > 0) {
            found.push(Release {
                raw,
                published_at: article.published_at,
                rule,
            });
        }
    }
    found
}

/// One search of a site; a rate-limited site is recorded as the reason to stop.
fn ask(
    searcher: &dyn Searcher,
    found: &mut Searched,
    feed: &Feed,
    term: &str,
    now: Timestamp,
) -> Option<Vec<FeedArticle>> {
    match searcher.search(&feed.url, term, now) {
        Ok(articles) => articles,
        Err(error) => {
            found.failed = true;
            let message = error.to_string();
            if message.contains("rate limiting") {
                found.stopped = Some(message);
            } else {
                warn!("Searching '{}' for '{term}' failed: {message}", feed.name);
            }
            None
        }
    }
}

/// A search for one show.
struct SiteSearch<'a> {
    item: &'a Due,
    matcher: &'a Matcher,
    now: Timestamp,
    searcher: &'a dyn Searcher,
}

impl SiteSearch<'_> {
    /// Searches the feeds for the show, one request after another.
    ///
    /// A feed's remaining pages and terms are skipped once it cannot have a better release of any
    /// missing episode than those found (`Due::settled_for`). With `across_feeds` that counts the
    /// releases of the feeds before it too, so a feed may not be asked at all.
    ///
    /// With `grouping` a nyaa feed is asked for all the show's names in one search, once a check
    /// has shown the site answers that as it answers the names one by one. A page short of full
    /// then holds every match, so the names are not asked for alone; a full page may have left
    /// some out, so they still are.
    fn run(
        &self,
        site_feeds: &[Feed],
        across_feeds: bool,
        grouping: Option<&Grouping>,
        starting: SharedSearch,
    ) -> Searched {
        let item = self.item;
        let SharedSearch {
            mut found,
            covered: mut before,
        } = starting;
        let back_to = item.search_back_to();
        for feed in site_feeds {
            if !across_feeds {
                before = Covered::new();
            } else if item.settled_for(feed, &before) {
                continue;
            }
            let covered_by = |releases: &[Release]| {
                let mut covered = item.covered(releases, self.now);
                for (number, rule) in &before {
                    add_rule(&mut covered, *number, *rule);
                }
                covered
            };
            let mut releases = Vec::new();
            let host = traffic::host_of(&feed.url);
            let site = sites::site_of(&feed.url);
            // Several names in one search is nyaa's form; even there it is used only once checked.
            let groupable = grouping.is_some() && site == Some(Site::Nyaa) && item.terms.len() > 1;
            let works = grouping
                .filter(|_| groupable)
                .and_then(|grouping| grouping.works(&host));
            let grouped = sites::any_of(&item.terms);
            let mut queries: Vec<String> = if groupable && works == Some(true) {
                std::iter::once(grouped.clone())
                    .chain(item.terms.iter().cloned())
                    .collect()
            } else {
                item.terms.clone()
            };
            if let Some(name) = item
                .subsplease_name
                .as_ref()
                .filter(|_| site == Some(Site::SubsPlease))
            {
                let lower = name.to_lowercase();
                queries.retain(|query| query.to_lowercase() != lower);
                queries.insert(0, name.clone());
            }
            // The search that checks the host asks for every name alone, so the grouped search can
            // be compared with them.
            let claimed = groupable
                && works.is_none()
                && grouping.is_some_and(|grouping| grouping.claim(&host));
            let mut checking = claimed;
            // Each page found, and whether it held every match (judged before it counts towards
            // the host's page size).
            let mut pages: Vec<(Vec<FeedArticle>, bool)> = Vec::new();
            let mut stopped = false;
            for term in &queries {
                let articles = ask(self.searcher, &mut found, feed, term, self.now);
                if found.stopped.is_some() {
                    stopped = true;
                    break;
                }
                let Some(mut articles) = articles else {
                    checking = false;
                    continue;
                };
                let size = u64::try_from(articles.len()).unwrap_or(u64::MAX);
                let complete = (site != Some(Site::Nyaa) || articles.len() < nyaa::PAGE_SIZE)
                    && grouping.is_some_and(|grouping| grouping.complete(&host, size));
                if let Some(grouping) = grouping {
                    grouping.saw(&host, size);
                }
                let mut exhausted = false;
                if let Some(source) =
                    Pages::for_url(&feed.url).filter(|p| articles.len() >= p.size())
                {
                    let address = sites::with_search_term(&feed.url, "q", term);
                    let mut matched = Vec::new();
                    let result = source.extend(
                        &mut articles,
                        None,
                        |page| self.searcher.listing_page(source, &address, page),
                        |new| {
                            matched.extend(releases_in(feed, new, item, self.matcher, self.now));
                            item.settled_for(feed, &covered_by(&matched))
                                || new
                                    .iter()
                                    .rev()
                                    .find_map(|a| a.published_at)
                                    .zip(back_to)
                                    .is_some_and(|(date, start)| date < start)
                        },
                    );
                    exhausted = result.is_ok();
                    if let Err(reason) = result {
                        warn!("Incomplete search for '{}': {reason}", item.name);
                        found.failed = true;
                        checking = false;
                        if reason.contains("rate limiting") {
                            found.stopped = Some(reason);
                            stopped = true;
                        }
                    }
                }
                found.add(feed.id.unwrap_or_default(), &articles);
                releases.extend(releases_in(feed, &articles, item, self.matcher, self.now));
                pages.push((articles, complete));
                if stopped {
                    break;
                }
                if groupable && works == Some(true) && *term == grouped && (complete || exhausted) {
                    // The grouped search held every match: the names alone could find nothing more.
                    break;
                }
                if !checking && item.settled_for(feed, &covered_by(&releases)) {
                    break;
                }
            }
            if checking
                && !stopped
                && let Some(grouping) = grouping
            {
                self.check_grouping(grouping, &host, feed, &grouped, &pages, &mut found);
            }
            if claimed && let Some(grouping) = grouping {
                grouping.release(&host);
            }
            if found.stopped.is_some() {
                return found;
            }
            before = covered_by(&releases);
        }
        found
    }

    /// Asks the grouped search once, and keeps grouping only if it found exactly what the names
    /// found alone.
    ///
    /// Nothing is decided from empty pages or pages that may have been cut off: an empty one
    /// cannot tell a search that works from one that ignores the names, and a cut one may have
    /// left matches out.
    fn check_grouping(
        &self,
        grouping: &Grouping,
        host: &str,
        feed: &Feed,
        grouped: &str,
        pages: &[(Vec<FeedArticle>, bool)],
        found: &mut Searched,
    ) {
        let alone: HashSet<&str> = pages
            .iter()
            .flat_map(|(articles, _)| articles.iter().map(|article| article.guid.as_str()))
            .collect();
        if alone.is_empty() || !pages.iter().all(|(_, complete)| *complete) {
            return;
        }
        let Some(together) = ask(self.searcher, found, feed, grouped, self.now) else {
            return;
        };
        let size = u64::try_from(together.len()).unwrap_or(u64::MAX);
        let same: HashSet<&str> = together
            .iter()
            .map(|article| article.guid.as_str())
            .collect();
        let works = grouping.complete(host, size) && same == alone;
        grouping.saw(host, size);
        grouping.record(host, works);
        if works {
            info!(
                "{host} finds a show's names in one search, so they are asked for together from now on."
            );
        } else {
            warn!(
                "{host} did not answer a search for several names as it answers each alone, so each is asked for alone."
            );
        }
    }
}

/// Runs the searches for one show: hosts in turn, each host's requests one after another.
///
/// With `stop_when_found` the feeds are asked one after another instead, and those that cannot have
/// a better release of any missing episode than the ones found are skipped. That saves most
/// searches of a first run; it is not for finding which feed holds a show's saved files, nor for
/// showing what every feed carries.
pub fn search(
    item: &Due,
    matcher: &Matcher,
    now: Timestamp,
    searcher: &dyn Searcher,
    stop_when_found: bool,
    grouping: Option<&Grouping>,
) -> Searched {
    let run = SiteSearch {
        item,
        matcher,
        now,
        searcher,
    };
    if stop_when_found {
        return run.run(&item.feeds, true, grouping, SharedSearch::default());
    }
    // Torznab indexers share a kind of site but not a host, so a host that stops answering stops
    // only its own feeds.
    let mut by_host: Vec<(String, Vec<Feed>)> = Vec::new();
    for feed in &item.feeds {
        let host = traffic::host_of(&feed.url);
        match by_host.iter_mut().find(|(known, _)| *known == host) {
            Some((_, feeds)) => feeds.push(feed.clone()),
            None => by_host.push((host, vec![feed.clone()])),
        }
    }
    let mut merged = Searched::default();
    for (_, group) in &by_host {
        let result = run.run(group, false, grouping, SharedSearch::default());
        for (feed_id, articles) in &result.articles {
            merged.add(*feed_id, articles);
        }
        if merged.stopped.is_none() {
            merged.stopped = result.stopped;
        }
        merged.failed |= result.failed;
    }
    merged
}

/// Continues a shared search on the next feed if episodes are still missing.
pub fn search_after_shared(
    item: &Due,
    matcher: &Matcher,
    now: Timestamp,
    searcher: &dyn Searcher,
    grouping: &Grouping,
    shared: SharedSearch,
) -> Searched {
    SiteSearch {
        item,
        matcher,
        now,
        searcher,
    }
    .run(&item.feeds[1..], true, Some(grouping), shared)
}

/// The feed a show's search starts with and its host, when that feed is on nyaa.
fn first_nyaa_feed(item: &Due) -> Option<(&Feed, String)> {
    let feed = item.feeds.first()?;
    (sites::site_of(&feed.url) == Some(Site::Nyaa)).then(|| (feed, traffic::host_of(&feed.url)))
}

/// A show whose own search would check whether its first feed's host takes several names at
/// once, if any host is still to be checked.
pub fn unchecked<'a>(items: &'a [Due], grouping: &Grouping) -> Option<&'a Due> {
    items.iter().find(|item| {
        item.terms.len() > 1
            && first_nyaa_feed(item).is_some_and(|(_, host)| grouping.works(&host).is_none())
    })
}

/// The shows in groups whose releases one page should hold, going by how many episodes of each
/// have aired.
fn shared_groups(items: &[&Due], room: u64) -> Vec<Vec<usize>> {
    let mut groups: Vec<Vec<usize>> = vec![Vec::new()];
    let mut used: u64 = 0;
    for (at, item) in items.iter().enumerate() {
        let aired = item
            .latest_aired
            .filter(|aired| *aired != 0)
            .unwrap_or_else(|| i64::try_from(item.missing.len()).unwrap_or(i64::MAX));
        let expected = u64::try_from(aired).unwrap_or(0) + 1;
        if groups.last().is_some_and(|group| !group.is_empty()) && used + expected > room {
            groups.push(Vec::new());
            used = 0;
        }
        if let Some(group) = groups.last_mut() {
            group.push(at);
        }
        used += expected;
    }
    groups
}

/// Searches for several shows with one request per nyaa feed they start on; returns, by show,
/// what covered it.
///
/// Only for hosts shown to take several names in one search. A complete page covers the first
/// feed, including for shows that still need a lower feed. When the page may be incomplete,
/// only shows with every missing episode skip their standalone search.
pub fn search_shared(
    items: &[Due],
    matchers: &HashMap<i64, &Matcher>,
    now: Timestamp,
    searcher: &dyn Searcher,
    grouping: &Grouping,
) -> Vec<(i64, SharedSearch)> {
    let mut found = Vec::new();
    let mut by_feed: Vec<(&Feed, String, Vec<&Due>)> = Vec::new();
    for item in items {
        let Some((feed, host)) = first_nyaa_feed(item) else {
            continue;
        };
        if grouping.works(&host) != Some(true) || !matchers.contains_key(&item.show_id) {
            continue;
        }
        match by_feed.iter_mut().find(|(known, _, _)| known.id == feed.id) {
            Some((_, _, sharing)) => sharing.push(item),
            None => by_feed.push((feed, host, vec![item])),
        }
    }
    for (feed, host, sharing) in by_feed {
        let room = (grouping.page_size(&host) as f64 * SHARED_PAGE_SHARE) as u64;
        for group in shared_groups(&sharing, room) {
            if group.len() < 2 {
                continue;
            }
            let mut terms: Vec<String> = Vec::new();
            for term in group.iter().flat_map(|at| sharing[*at].terms.iter()) {
                if !terms.contains(term) {
                    terms.push(term.clone());
                }
            }
            let articles = match searcher.search(&feed.url, &sites::any_of(&terms), now) {
                // Each show's own search follows and reports what is wrong with the site.
                Err(error) => {
                    debug!("A shared search of '{}' failed: {error}", feed.name);
                    return found;
                }
                Ok(None) => break,
                Ok(Some(articles)) => articles,
            };
            let size = u64::try_from(articles.len()).unwrap_or(u64::MAX);
            let complete = size < nyaa::PAGE_SIZE as u64 && grouping.complete(&host, size);
            grouping.saw(&host, size);
            for at in group {
                let item = sharing[at];
                let Some(matcher) = matchers.get(&item.show_id) else {
                    continue;
                };
                let releases = releases_in(feed, &articles, item, matcher, now);
                let covered = item.covered(&releases, now);
                if complete || item.settled_for(feed, &covered) {
                    let kept = articles
                        .iter()
                        .filter(|article| {
                            plausible_for_show(article.published_at, item.first_air, now)
                                && broad_match(matcher, &parse_release_title(&article.title))
                        })
                        .cloned()
                        .collect();
                    found.push((
                        item.show_id,
                        SharedSearch {
                            found: Searched {
                                articles: vec![(feed.id.unwrap_or_default(), kept)],
                                ..Searched::default()
                            },
                            covered,
                        },
                    ));
                }
            }
        }
    }
    found
}

/// Stores what a search found: dated plausibly for the show, and titled so that it could be the
/// show's. Returns the rows added.
pub fn apply(ctx: &mut Context<'_>, item: &Due, found: &Searched) -> Result<usize> {
    let Some(mut show) = Show::find(ctx.conn, "WHERE id = ?", [item.show_id])? else {
        return Ok(0);
    };
    let mut added = 0;
    let matcher = matcher_for(&show, crate::profiles::minimum(ctx, show.id)?);
    for (feed_id, articles) in &found.articles {
        if articles.is_empty() {
            continue;
        }
        // An edit or a reused id must not attribute another site's results to this feed.
        let Some(source) = item.feeds.iter().find(|feed| feed.id == Some(*feed_id)) else {
            continue;
        };
        let Some(feed) = Feed::find(ctx.conn, "WHERE id = ? AND url = ?", (feed_id, &source.url))?
        else {
            continue;
        };
        // Only what this show would match is stored: a stored article is marked known, so a later
        // RSS read would skip it and a followed show it belongs to would never get it. What is
        // kept is matched as any article is, so a title this show and another both match reaches
        // the right one. (A completed show is not followed, hence its own matcher.)
        let kept: Vec<FeedArticle> = articles
            .iter()
            .filter(|article| {
                plausible_for_show(article.published_at, item.first_air, ctx.now)
                    && broad_match(&matcher, &parse_release_title(&article.title))
            })
            .cloned()
            .collect();
        if !kept.is_empty() {
            added += ingest::ingest(ctx, &feed, &kept)?.new;
        }
    }
    if added > 0 && show.completed && !outstanding(ctx, &show, false)?.is_empty() {
        // A finished show is not followed, so an episode it never fetched would not be grabbed.
        crate::shows::reopen(ctx, &mut show)?;
    }
    if !found.failed && found.stopped.is_none() {
        // Only a search that ran to the end counts as done; one a site cut short is tried again.
        let fruitless = if added > 0 {
            0
        } else {
            match previous_search(ctx, &show)? {
                Some((last, fruitless)) if last == item.signature => fruitless.saturating_add(1),
                _ => 1,
            }
        };
        set_state(
            ctx.conn,
            &format!("{SEARCH_KEY}{}", item.show_id),
            &format!("{}:{fruitless}", item.signature),
        )?;
        ctx.caches.searched.insert(
            item.show_id,
            SearchRecord {
                signature: item.signature,
                episodes: item.missing.iter().copied().collect(),
                fruitless,
            },
        );
        show.last_backfill_at = Some(ctx.now);
    }
    show.update(ctx.conn)?;
    Ok(added)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::Caches;
    use crate::fakes::{START, anilist_show, article};
    use crate::feedsync::{FeedRef, apply_fetch};
    use crate::shows::show_from_entry;

    #[test]
    fn a_new_feed_address_does_not_inherit_the_old_search_or_read_window() {
        let conn = kisetsu_db::store::open_in_memory().unwrap();
        let mut caches = Caches::default();
        let mut ctx = Context::new(&conn, START, &mut caches).unwrap();
        show_from_entry(&anilist_show(1, "Frieren"), false)
            .insert(&conn)
            .unwrap();
        conn.execute_batch(
            "INSERT INTO episodes(show_id, number, air_at, schedule_state, status, attempts)
             VALUES (1, 1, '2026-09-25 00:00:00', 'AIRED', 'MISSED', 0)",
        )
        .unwrap();
        let mut feed =
            feeds::add_feed(&mut ctx, "Feed", "https://nyaa.si/?page=rss&f=0", None).unwrap();
        let automatic = DueOptions::default();
        let planned = due(&mut ctx, automatic, None).unwrap();
        apply(&mut ctx, &planned[0], &Searched::default()).unwrap();
        ctx.caches.searched.clear();
        feeds::edit_feed(&mut ctx, &mut feed, Some("Renamed"), None).unwrap();
        assert!(due(&mut ctx, automatic, None).unwrap().is_empty());
        feeds::edit_feed(
            &mut ctx,
            &mut feed,
            None,
            Some("https://nyaa.si/?page=rss&f=1"),
        )
        .unwrap();
        assert_eq!(due(&mut ctx, automatic, None).unwrap().len(), 1);

        // The feed covered the air date without listing this show. Manual searches still ask it.
        let oldest = START
            .checked_sub(SignedDuration::from_hours(10 * 24))
            .unwrap();
        let unrelated = article("[Group] Other - 01", Some(oldest), None, None, None);
        let mut read = [(FeedRef::from(&feed), Ok(vec![unrelated]))];
        apply_fetch(&mut ctx, &read).unwrap();
        assert!(due(&mut ctx, automatic, None).unwrap().is_empty());
        assert_eq!(missing_episodes(&mut ctx, 1, false).unwrap(), [1]);
        feeds::edit_feed(
            &mut ctx,
            &mut feed,
            None,
            Some("https://nyaa.si/?page=rss&f=2"),
        )
        .unwrap();
        apply_fetch(&mut ctx, &read).unwrap();
        assert_eq!(due(&mut ctx, automatic, None).unwrap().len(), 1);

        read[0].0 = FeedRef::from(&feed);
        apply_fetch(&mut ctx, &read).unwrap();
        feeds::forget_feed(&mut ctx, &feed).unwrap();
        let new =
            feeds::add_feed(&mut ctx, "New", "https://subsplease.org/rss/?r=1080", None).unwrap();
        assert_eq!(new.id, feed.id);
        assert_eq!(due(&mut ctx, automatic, None).unwrap().len(), 1);

        // A search started against the original feed can finish after the id was reused.
        let late = article(
            "[Group] Frieren - 01 (1080p)",
            Some(START),
            None,
            None,
            None,
        );
        let mut found = Searched::default();
        found.add(feed.id.unwrap(), &[late]);
        assert_eq!(apply(&mut ctx, &planned[0], &found).unwrap(), 0);
    }
}
