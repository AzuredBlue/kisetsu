//! Taking over torrents that are already in qBittorrent, and locking a show's feed from what it
//! already has.

use std::collections::hash_map::Entry;
use std::collections::{BTreeSet, HashMap, HashSet};

use jiff::{SignedDuration, Timestamp};
use kisetsu_clients::qbittorrent::Torrent;
use kisetsu_db::schema::{
    ACTIVE_DOWNLOAD_STATES, Download, DownloadState, Episode, EpisodeOffset, EventKind, Feed,
    FeedItem, FeedState, Show,
};
use kisetsu_domain::matcher::{Matcher, decide, most_plainly_named};
use kisetsu_domain::numbering::SeasonFacts;
use kisetsu_domain::parsing::{
    ParsedRelease, names_something_else, parse_release_title, release_key,
};
use kisetsu_domain::schedule::{PUBLISHED_BEFORE_AIR_SLACK, published_before_air};
use tracing::debug;

use crate::context::{Context, Unnamed};
use crate::downloads::{MANAGED_TAG, recompute_episode, state_list};
use crate::error::Result;
use crate::events::{self, Subject};
use crate::facts::facts_for;
use crate::feeds::{self, Evidence};
use crate::grab::{self, ShowState};
use crate::{ingest, library, tags};

/// The refused torrents remembered at most; the memory is dropped once it grows past this.
const REFUSED_LIMIT: usize = 5000;
/// Hashes looked up in one statement, well under SQLite's variable limit.
const CHUNK: usize = 500;

/// What adopting did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AdoptResult {
    pub imported: usize,
    pub refused: usize,
}

/// Why an existing torrent cannot be taken as the episode's release.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Refusal {
    #[error("the episode has not aired yet")]
    NotAired,
    #[error("it was added before the episode aired")]
    AddedBeforeAir,
}

/// Torrents with the Kisetsu tag or in the user's category; torrents with neither are not ours.
pub fn managed_torrents(ctx: &mut Context<'_>) -> Result<Vec<Torrent>> {
    let category = ctx.settings.default_category.clone();
    Ok(ctx
        .qbit()?
        .torrents()
        .values()
        .filter(|torrent| {
            torrent.tags.contains(MANAGED_TAG)
                || (!category.is_empty() && torrent.category == category)
        })
        .cloned()
        .collect())
}

/// Whether qBittorrent added the torrent well before `reference`, so it cannot be a release of
/// what aired then.
fn added_before_air(
    added_on: Option<Timestamp>,
    reference: Option<Timestamp>,
    tolerance_hours: i64,
) -> bool {
    let (Some(added_on), Some(reference)) = (added_on, reference) else {
        return false;
    };
    let slack = PUBLISHED_BEFORE_AIR_SLACK.max(SignedDuration::from_hours(tolerance_hours));
    reference
        .checked_sub(slack)
        .is_ok_and(|limit| added_on < limit)
}

/// Why an existing torrent cannot be taken as the episode's release, or `None` when it can.
///
/// A release name does not tell one season of a show from the next, so adoption goes by dates:
/// an episode that has not aired has no release yet, and a torrent that qBittorrent added well
/// before the episode could have aired is from an earlier run.
pub fn adoption_refusal(
    ctx: &mut Context<'_>,
    show: &Show,
    episode: &Episode,
    torrent: &Torrent,
    newest_aired: Option<i64>,
    first_air: Option<Timestamp>,
) -> Option<Refusal> {
    let reason = if newest_aired.is_none_or(|newest| episode.number > newest) {
        Some(Refusal::NotAired)
    } else if added_before_air(
        torrent.added_on,
        episode.air_at.or(first_air),
        ctx.tolerance_hours(),
    ) {
        Some(Refusal::AddedBeforeAir)
    } else {
        None
    };
    if let Some(reason) = reason {
        if !ctx.caches.refused.contains(&torrent.hash) {
            if ctx.caches.refused.len() > REFUSED_LIMIT {
                ctx.caches.refused.clear();
            }
            ctx.caches.refused.insert(torrent.hash.clone());
            debug!(
                "Not adopting '{}' as Ep {} of '{}': {reason}.",
                torrent.name,
                episode.number,
                show.title("english")
            );
        }
    }
    reason
}

/// The one feed whose stored items carry this release, and its item; a release on several feeds
/// proves none, unless the user pinned one of them.
pub fn carriers(
    ctx: &Context<'_>,
    show: &Show,
    name: &str,
    info_hash: &str,
) -> Result<Option<(Feed, FeedItem)>> {
    let rows = FeedItem::select(
        ctx.conn,
        "JOIN feed_item_matches ON feed_item_matches.item_id = feed_items.id \
         WHERE feed_item_matches.show_id = ? ORDER BY feed_items.id",
        [show.id],
    )?;
    let by_hash: Vec<&FeedItem> = rows
        .iter()
        .filter(|row| !info_hash.is_empty() && row.info_hash.as_deref() == Some(info_hash))
        .collect();
    let found = if by_hash.is_empty() {
        let key = release_key(name);
        let same = |row: &&FeedItem| !key.is_empty() && release_key(&row.title) == key;
        let mut found: Vec<&FeedItem> = rows.iter().filter(same).collect();
        if found.is_empty() && !key.is_empty() {
            // The feed title may extend the torrent's name ("... (Ao no Hako Season 2, ...)").
            found = rows
                .iter()
                .filter(|row| {
                    let title = release_key(&row.title);
                    title.starts_with(&format!("{key} ")) || key.starts_with(&format!("{title} "))
                })
                .collect();
        }
        found
    } else {
        by_hash
    };
    let mut feed_ids: BTreeSet<i64> = found.iter().map(|row| row.feed_id).collect();
    if feed_ids.len() > 1
        && show.feed_is_fixed()
        && show.feed_id.is_some_and(|id| feed_ids.contains(&id))
    {
        feed_ids = show.feed_id.into_iter().collect();
    }
    let mut ids = feed_ids.into_iter();
    let (Some(feed_id), None) = (ids.next(), ids.next()) else {
        return Ok(None);
    };
    let item = found.iter().find(|row| row.feed_id == feed_id);
    let feed = Feed::find(ctx.conn, "WHERE id = ?", [feed_id])?;
    Ok(feed.zip(item.map(|item| (*item).clone())))
}

/// The feed the newest saved file came from, and its listing there.
#[derive(Debug, Clone, PartialEq)]
pub struct SavedFilesFeed {
    pub feed: Feed,
    pub item: FeedItem,
}

/// The feed the newest saved file came from, if exactly one feed carries it.
///
/// A file several feeds carry proves none of them. When the files came from different feeds, the
/// newest episode is the latest choice.
pub fn feed_from_saved_files(
    ctx: &Context<'_>,
    show: &Show,
    names: &[String],
    excluded: &[(i64, Option<String>)],
) -> Result<Option<SavedFilesFeed>> {
    let mut best: Option<(i64, SavedFilesFeed)> = None;
    for name in names {
        let Some((feed, item)) = carriers(ctx, show, name, "")? else {
            continue;
        };
        if excluded.contains(&(feeds::feed_id(&feed), item.release_group.clone())) {
            continue;
        }
        let episode = parse_release_title(name).episode.unwrap_or(0);
        if best.as_ref().is_none_or(|(newest, _)| episode >= *newest) {
            best = Some((episode, SavedFilesFeed { feed, item }));
        }
    }
    Ok(best.map(|(_, found)| found))
}

fn known_hashes(ctx: &Context<'_>) -> Result<HashSet<String>> {
    // A release a replacement superseded is accounted for: adopting it again would roll the
    // episode back.
    let hashes = ctx
        .conn
        .prepare_cached("SELECT info_hash FROM downloads WHERE info_hash IS NOT NULL")?
        .query_map([], |row| row.get(0))?
        .collect::<std::result::Result<_, _>>()?;
    Ok(hashes)
}

/// The show a stored feed item with this info-hash was matched to; a hash on items of several
/// shows names none.
fn hash_owners(
    ctx: &Context<'_>,
    hashes: &[&str],
    show_ids: &HashSet<i64>,
) -> Result<HashMap<String, i64>> {
    let mut owners: HashMap<String, BTreeSet<i64>> = HashMap::new();
    for chunk in hashes.chunks(CHUNK) {
        let marks = vec!["?"; chunk.len()].join(", ");
        let mut statement = ctx.conn.prepare(&format!(
            "SELECT feed_items.info_hash, feed_item_matches.show_id FROM feed_items \
             JOIN feed_item_matches ON feed_item_matches.item_id = feed_items.id \
             WHERE feed_items.info_hash IN ({marks})"
        ))?;
        let rows = statement.query_map(
            kisetsu_db::rusqlite::params_from_iter(chunk.iter()),
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
        )?;
        for row in rows {
            let (info_hash, show_id) = row?;
            if show_ids.contains(&show_id) {
                owners.entry(info_hash).or_default().insert(show_id);
            }
        }
    }
    Ok(owners
        .into_iter()
        .filter_map(
            |(hash, ids)| match ids.into_iter().collect::<Vec<_>>()[..] {
                [only] => Some((hash, only)),
                _ => None,
            },
        )
        .collect())
}

/// A pending torrent that belongs to a followed show.
struct Claim<'a> {
    torrent: &'a Torrent,
    parsed: ParsedRelease,
    raw: i64,
    /// The show, by position.
    at: usize,
    /// The one feed that carries the release, and its item.
    carrier: Option<(Feed, FeedItem)>,
    /// The offset saved for the carrying feed.
    saved: Option<i64>,
}

/// The offsets under which the torrent's number is an episode that has aired, and the torrent was
/// neither added nor published before that episode could have aired.
fn fitting_offsets(ctx: &Context<'_>, state: &ShowState, claim: &Claim<'_>) -> BTreeSet<i64> {
    let tolerance = ctx.tolerance_hours();
    let published = claim
        .carrier
        .as_ref()
        .and_then(|(_, item)| item.published_at);
    let first = (claim.raw - state.target_count).max(0);
    (first..claim.raw)
        .filter(|&offset| {
            let facts = SeasonFacts {
                offset: Some(offset),
                latest_aired: state.newest_aired,
                target_count: state.target_count,
                air_times: &state.air_times,
                tolerance_hours: tolerance,
                now: ctx.now,
            };
            let Some(episode) = facts
                .map_episode(claim.raw, None, None)
                .local
                .and_then(|number| state.episode(number))
            else {
                return false;
            };
            let reference = episode.air_at.or(state.first_air);
            !added_before_air(claim.torrent.added_on, reference, tolerance)
                && !published_before_air(published, reference, tolerance)
        })
        .collect()
}

/// The offset each claim is numbered by when no saved offset says, by claim position.
///
/// The claims of one show and release group (or, without a group, one feed) are numbered alike.
/// Each claim says which offsets it fits; one that fits none is a leftover and does not vote. An
/// offset is inferred only when they agree on exactly one, above zero and from at least two
/// claims, and only the claims that fit it take it. A claim with a saved offset votes for it.
fn inferred_offsets(
    ctx: &Context<'_>,
    claims: &[Claim<'_>],
    states: &HashMap<usize, ShowState>,
) -> HashMap<usize, i64> {
    let mut groups: HashMap<(usize, String), Vec<usize>> = HashMap::new();
    for (index, claim) in claims.iter().enumerate() {
        let source = match (&claim.parsed.release_group, &claim.carrier) {
            (Some(group), _) => group.to_lowercase(),
            (None, Some((feed, _))) => format!("feed {:?}", feed.id),
            (None, None) => continue,
        };
        groups.entry((claim.at, source)).or_default().push(index);
    }
    let mut inferred = HashMap::new();
    for ((at, _), members) in groups {
        let Some(state) = states.get(&at) else {
            continue;
        };
        let fits: Vec<(usize, BTreeSet<i64>)> = members
            .into_iter()
            .map(|index| {
                let claim = &claims[index];
                let offsets = match claim.saved {
                    Some(saved) => BTreeSet::from([saved]),
                    None => fitting_offsets(ctx, state, claim),
                };
                (index, offsets)
            })
            .filter(|(_, offsets)| !offsets.is_empty())
            .collect();
        let mut agreed = fits.iter().map(|(_, offsets)| offsets);
        let Some(first) = agreed.next() else {
            continue;
        };
        let common = agreed.fold(first.clone(), |common, offsets| {
            common.intersection(offsets).copied().collect()
        });
        let Some(offset) = common.first().copied().filter(|&offset| offset > 0) else {
            continue;
        };
        if common.len() == 1 && fits.len() >= 2 {
            inferred.extend(
                fits.iter()
                    .filter(|(index, _)| claims[*index].saved.is_none())
                    .map(|(index, _)| (*index, offset)),
            );
        }
    }
    inferred
}

/// Fills gaps with the torrents already in qBittorrent; a tracked release is never overwritten.
pub fn adopt_existing(ctx: &mut Context<'_>) -> Result<AdoptResult> {
    let mut result = AdoptResult::default();
    let torrents = managed_torrents(ctx)?;
    if torrents.is_empty() {
        return Ok(result);
    }
    let mut known = known_hashes(ctx)?;
    let pending: Vec<&Torrent> = torrents
        .iter()
        .filter(|torrent| !known.contains(&torrent.hash) && !torrent.name.is_empty())
        .collect();
    if pending.is_empty() {
        return Ok(result);
    }
    let mut shows: Vec<Show> = ingest::followed_shows(ctx)?
        .into_iter()
        .filter(|show| !show.completed)
        .collect();
    let facts = facts_for(ctx, &shows)?;
    let by_id: HashMap<i64, usize> = shows
        .iter()
        .enumerate()
        .filter_map(|(index, show)| Some((show.id?, index)))
        .collect();
    let set = ingest::matchers(ctx)?;
    let matchers: Vec<(usize, &Matcher)> = set
        .matchers
        .iter()
        .filter_map(|(show_id, matcher)| Some((*by_id.get(show_id)?, matcher)))
        .collect();
    if ctx
        .caches
        .unnamed
        .as_ref()
        .is_none_or(|unnamed| unnamed.built_from != set.signatures)
    {
        ctx.caches.unnamed = Some(Unnamed {
            built_from: set.signatures.clone(),
            torrents: HashSet::new(),
        });
    }
    let ids: HashSet<i64> = by_id.keys().copied().collect();
    let hashes: Vec<&str> = pending
        .iter()
        .map(|torrent| torrent.hash.as_str())
        .collect();
    let carried = hash_owners(ctx, &hashes, &ids)?;
    let tagged_shows = tags::owners(ctx)?;
    let retired_tags: HashSet<String> = tags::retired(ctx)?.into_iter().collect();
    let mut claims: Vec<Claim<'_>> = Vec::new();
    for torrent in pending {
        let parsed = parse_release_title(&torrent.name);
        let Some(raw) = parsed.episode else {
            continue;
        };
        // A series tag says which show the torrent belongs to; a show that is not followed now
        // leaves it alone.
        let tagged = tags::owner_id(torrent, &tagged_shows);
        let chosen = if let Some(owner) = tagged {
            by_id.get(&owner).copied()
        } else if torrent.tags.iter().any(|tag| retired_tags.contains(tag)) {
            None
        } else {
            let mut chosen = carried
                .get(&torrent.hash)
                .and_then(|owner| by_id.get(owner))
                .copied();
            let attempt = (torrent.hash.clone(), torrent.name.clone());
            let tried = ctx
                .caches
                .unnamed
                .as_ref()
                .is_some_and(|unnamed| unnamed.torrents.contains(&attempt));
            if chosen.is_none() && !tried {
                chosen = named_show(&matchers, &parsed);
                if chosen.is_none() {
                    if let Some(unnamed) = ctx.caches.unnamed.as_mut() {
                        unnamed.torrents.insert(attempt);
                    }
                }
            }
            chosen
        };
        let Some(at) = chosen else {
            continue;
        };
        // A series tag is proof. Without one the name decides, and it may name a movie or
        // another show that holds this one's name.
        if tagged.is_none() {
            let show = &shows[at];
            let mut names = show.effective_aliases();
            names.extend(show.learned_name.clone().filter(|name| !name.is_empty()));
            if names_something_else(&parsed, &names) {
                continue;
            }
        }
        let carrier = carriers(ctx, &shows[at], &torrent.name, &torrent.hash)?;
        let saved = match &carrier {
            Some((feed, _)) => offset_of(ctx, &shows[at], feed)?,
            None => None,
        };
        claims.push(Claim {
            torrent,
            parsed,
            raw,
            at,
            carrier,
            saved,
        });
    }
    let mut states: HashMap<usize, ShowState> = HashMap::new();
    for claim in &claims {
        if let Entry::Vacant(vacant) = states.entry(claim.at) {
            let show = &shows[claim.at];
            if let Some(facts) = facts.iter().find(|facts| Some(facts.id) == show.id) {
                vacant.insert(grab::show_state(ctx, show, facts)?);
            }
        }
    }
    let inferred = inferred_offsets(ctx, &claims, &states);
    for (position, claim) in claims.iter().enumerate() {
        let Claim {
            torrent,
            parsed,
            raw,
            at,
            ..
        } = claim;
        let (raw, at) = (*raw, *at);
        let Some(state) = states.get_mut(&at) else {
            continue;
        };
        // A feed that numbers episodes from the series' start (week 52 of a long run) is mapped
        // by its saved offset, else by the one its releases' dates prove.
        let offset = claim
            .saved
            .or_else(|| inferred.get(&position).copied())
            .unwrap_or(0);
        let Some(index) = state
            .episodes
            .iter()
            .position(|episode| episode.number == raw - offset)
        else {
            continue;
        };
        if !is_gap(ctx, &state.episodes[index])? {
            continue;
        }
        let refusal = adoption_refusal(
            ctx,
            &shows[at],
            &state.episodes[index],
            torrent,
            state.newest_aired,
            state.first_air,
        );
        if refusal.is_some() {
            result.refused += 1;
            continue;
        }
        adopt(
            ctx,
            &mut shows[at],
            &mut state.episodes[index],
            torrent,
            parsed,
            raw,
        )?;
        known.insert(torrent.hash.clone());
        result.imported += 1;
    }
    if result.imported > 0 {
        ctx.emit(&["shows", "history"]);
    }
    Ok(result)
}

/// The show (by position) a torrent's name is for. Several seasons of a series can all match
/// it; it belongs to the one it names.
fn named_show(matchers: &[(usize, &Matcher)], parsed: &ParsedRelease) -> Option<usize> {
    let matched: Vec<(i64, &Matcher)> = matchers
        .iter()
        .filter(|(_, matcher)| decide(matcher, parsed, false).0)
        .filter_map(|(at, matcher)| Some((i64::try_from(*at).ok()?, *matcher)))
        .collect();
    most_plainly_named(matched, parsed)
        .first()
        .and_then(|(at, _)| usize::try_from(*at).ok())
}

fn offset_of(ctx: &Context<'_>, show: &Show, feed: &Feed) -> Result<Option<i64>> {
    let row = EpisodeOffset::find(
        ctx.conn,
        "WHERE show_id = ? AND feed_id = ?",
        (show.id, feed.id),
    )?;
    Ok(row.map(|row| row.offset))
}

/// Whether the episode has no tracked torrent: only gaps are filled.
fn is_gap(ctx: &Context<'_>, episode: &Episode) -> Result<bool> {
    let active = ctx
        .conn
        .prepare_cached(&format!(
            "SELECT 1 FROM downloads WHERE episode_id = ? AND state IN ({}) LIMIT 1",
            state_list(&ACTIVE_DOWNLOAD_STATES)
        ))?
        .exists([episode.id])?;
    if active {
        return Ok(false);
    }
    let current = match episode.current_download_id {
        Some(id) => Download::find(ctx.conn, "WHERE id = ?", [id])?,
        None => None,
    };
    Ok(current.is_none_or(|current| current.info_hash.is_none()))
}

fn adopt(
    ctx: &mut Context<'_>,
    show: &mut Show,
    episode: &mut Episode,
    torrent: &Torrent,
    parsed: &ParsedRelease,
    raw: i64,
) -> Result<()> {
    let found = carriers(ctx, show, &torrent.name, &torrent.hash)?;
    let (feed, item) = match found {
        Some((feed, item)) => (Some(feed), Some(item)),
        None => (None, None),
    };
    let finished = torrent.finished();
    let mut dl = Download {
        id: None,
        episode_id: episode.id.unwrap_or_default(),
        feed_id: feed.as_ref().and_then(|feed| feed.id),
        feed_item_guid: item.as_ref().map(|item| item.guid.clone()),
        title: torrent.name.clone(),
        parsed_title: match &item {
            Some(item) => item.parsed_title.clone(),
            None => Some(parsed.title.clone()),
        },
        release_group: parsed.release_group.clone(),
        version: parsed.version.max(1),
        source_episode: Some(raw),
        torrent_url: item.as_ref().and_then(|item| item.torrent_url.clone()),
        info_hash: Some(torrent.hash.clone()),
        tag: None,
        state: if finished {
            DownloadState::Done
        } else {
            DownloadState::Downloading
        },
        supersedes_id: None,
        adopted: true,
        batch: false,
        attempts: 1,
        next_retry_at: None,
        last_error: None,
        end_reason: None,
        created_at: ctx.now,
        updated_at: ctx.now,
        completed_at: finished.then_some(ctx.now),
    };
    dl.id = Some(dl.insert(ctx.conn)?);
    if let Some(id) = episode.current_download_id {
        if let Some(mut previous) = Download::find(ctx.conn, "WHERE id = ?", [id])? {
            previous.state = DownloadState::Superseded;
            previous.update(ctx.conn)?;
        }
    }
    episode.current_download_id = dl.id;
    recompute_episode(ctx, episode)?;
    events::record(
        ctx,
        EventKind::Adopted,
        &format!("Found in qBittorrent: {}", torrent.name),
        Subject {
            show_id: show.id,
            episode: Some(episode.number),
            feed_id: dl.feed_id,
            title: &torrent.name,
        },
    )?;
    let tag = tags::series_tag(ctx, show)?;
    if let Err(error) = ctx
        .qbit()?
        .add_tags(std::slice::from_ref(&torrent.hash), &[tag])
    {
        debug!("Could not tag '{}' with its show: {error}", torrent.name);
    }
    // Only a feed that actually carries this release is recorded; an assigned feed is a guess
    // and never the lock.
    if let Some((feed, item)) = feed
        .zip(item)
        .filter(|_| show.feed_state != FeedState::Locked)
    {
        feeds::lock_listing(ctx, show, &feed, &item, Evidence::AdoptedUnique)?;
    }
    Ok(())
}

/// The feeds and release groups this show's downloads failed from for good.
fn failed_sources(ctx: &Context<'_>, show: &Show) -> Result<Vec<(i64, Option<String>)>> {
    let sources = ctx
        .conn
        .prepare_cached(
            "SELECT DISTINCT downloads.feed_id, downloads.release_group FROM downloads \
             JOIN episodes ON episodes.id = downloads.episode_id \
             WHERE episodes.show_id = ? AND downloads.state = 'FAILED' \
             AND downloads.info_hash IS NULL AND downloads.feed_id IS NOT NULL",
        )?
        .query_map([show.id], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<std::result::Result<_, _>>()?;
    Ok(sources)
}

/// The shows still open to a feed, with the names of their saved release files. The files of a
/// show Kisetsu downloaded for itself prove nothing more: it was unlocked on purpose.
fn saved_file_candidates(ctx: &Context<'_>) -> Result<Vec<(Show, Vec<String>)>> {
    let shows = Show::select(
        ctx.conn,
        "WHERE completed = 0 AND paused = 0 AND feed_state IN ('NONE', 'CANDIDATE', 'ASSIGNED') \
         AND NOT EXISTS (SELECT 1 FROM downloads \
             JOIN episodes ON episodes.id = downloads.episode_id \
             WHERE episodes.show_id = shows.id AND downloads.feed_id IS NOT NULL \
             AND downloads.state IN ('DONE', 'SUPERSEDED')) \
         ORDER BY id",
        [],
    )?;
    Ok(shows
        .into_iter()
        .filter_map(|show| {
            let names = library::saved_release_names(&show, &ctx.settings);
            (!names.is_empty()).then_some((show, names))
        })
        .collect())
}

/// Locks a show to the feed its saved files came from, so a library carried over from another
/// machine keeps its source.
pub fn lock_from_saved_files(ctx: &mut Context<'_>) -> Result<(usize, Vec<i64>)> {
    let mut locked = 0;
    let mut unmatched = Vec::new();
    for (mut show, names) in saved_file_candidates(ctx)? {
        let excluded = failed_sources(ctx, &show)?;
        let Some(found) = feed_from_saved_files(ctx, &show, &names, &excluded)? else {
            if let Some(id) = show.id {
                library::hold(ctx, id);
                unmatched.push(id);
            }
            continue;
        };
        let (feed, item) = (&found.feed, &found.item);
        if feeds::lock_listing(ctx, &mut show, feed, item, Evidence::SavedFilesUnique)? {
            locked += 1;
        }
        library::release(ctx, show.id.unwrap_or_default());
    }
    Ok((locked, unmatched))
}

/// Gives adopted downloads with no feed their feed once an item that carries them is stored.
///
/// A torrent adopted before its feed item was known is never revisited by adoption, so its feed
/// would stay unproven. Returns how many downloads got a feed.
pub fn reattribute(ctx: &mut Context<'_>) -> Result<usize> {
    let rows = Download::select(
        ctx.conn,
        "WHERE adopted = 1 AND feed_id IS NULL AND info_hash IS NOT NULL ORDER BY id",
        [],
    )?;
    let mut done = 0;
    for mut dl in rows {
        let Some(episode) = Episode::find(ctx.conn, "WHERE id = ?", [dl.episode_id])? else {
            continue;
        };
        let Some(mut show) = Show::find(ctx.conn, "WHERE id = ?", [episode.show_id])? else {
            continue;
        };
        let hash = dl.info_hash.as_deref().unwrap_or_default();
        let Some((feed, item)) = carriers(ctx, &show, &dl.title, hash)? else {
            continue;
        };
        dl.feed_id = feed.id;
        dl.feed_item_guid = Some(item.guid.clone());
        dl.torrent_url = dl
            .torrent_url
            .take()
            .filter(|url| !url.is_empty())
            .or(item.torrent_url.clone());
        dl.parsed_title = item
            .parsed_title
            .clone()
            .filter(|title| !title.is_empty())
            .or(dl.parsed_title.take());
        dl.update(ctx.conn)?;
        if show.feed_state != FeedState::Locked {
            feeds::lock_listing(ctx, &mut show, &feed, &item, Evidence::AdoptedUnique)?;
        }
        done += 1;
    }
    Ok(done)
}

#[cfg(test)]
mod tests {
    use jiff::ToSpan;
    use kisetsu_db::rusqlite::Connection;
    use kisetsu_db::schema::{FeedItemMatch, OffsetSource, ScheduleState, Settings};
    use kisetsu_db::store;
    use kisetsu_domain::enums::EpisodeStatus;

    use super::*;
    use crate::context::Caches;
    use crate::fakes::{FakeClock, FakeQbit, Seed};

    const NOW: &str = "2026-12-02T12:00:00Z";

    fn at(text: &str) -> Timestamp {
        text.parse().unwrap()
    }

    /// One followed show with its weekly episodes, one feed, and the torrents qBittorrent holds.
    struct World {
        conn: Connection,
        qbit: FakeQbit,
        caches: Caches,
        now: Timestamp,
        show_id: i64,
        feed: Feed,
        made: u64,
    }

    impl World {
        fn new(title: &str, total: i64, first_air: &str, feed_name: &str) -> Self {
            let conn = store::open_in_memory().unwrap();
            let now = at(NOW);
            let mut settings = Settings::find(&conn, "WHERE id = 1", []).unwrap().unwrap();
            "Seasonal".clone_into(&mut settings.default_category);
            settings.update(&conn).unwrap();
            let mut feed = Feed {
                id: None,
                name: feed_name.to_owned(),
                url: "https://feed.test/rss".to_owned(),
                priority: 1,
                qbit_path: None,
                last_fetch_at: Some(now),
                last_ok_at: Some(now),
                failing_since: None,
                last_error: None,
            };
            feed.id = Some(feed.insert(&conn).unwrap());
            let show = Show {
                id: None,
                anilist_id: 1,
                title_romaji: None,
                title_english: Some(title.to_owned()),
                aliases_json: format!("[{title:?}]"),
                custom_aliases_json: "[]".to_owned(),
                cover_image: None,
                cover_color: None,
                banner_image: None,
                accent_hues: None,
                accent_src: None,
                cover_edge: None,
                cover_edge_src: None,
                season_name: None,
                season_year: None,
                total_episodes: Some(total),
                anilist_status: None,
                list_status: None,
                next_airing_episode: None,
                next_airing_at: None,
                schedule_synced_at: None,
                feed_id: None,
                feed_state: FeedState::None,
                candidate_since: None,
                learned_name: None,
                learned_group: None,
                save_folder: String::new(),
                category: None,
                seed_ratio: None,
                qbit_tag: None,
                paused: false,
                paused_by: None,
                completed: false,
                last_backfill_at: None,
                watched: None,
                watched_applied: None,
            };
            let show_id = show.insert(&conn).unwrap();
            let first = at(first_air);
            for number in 1..=total {
                let air_at = first.checked_add((7 * 24 * (number - 1)).hours()).unwrap();
                Episode {
                    id: None,
                    show_id,
                    number,
                    air_at: Some(air_at),
                    schedule_state: if air_at <= now {
                        ScheduleState::Aired
                    } else {
                        ScheduleState::Scheduled
                    },
                    status: EpisodeStatus::Wanted,
                    current_download_id: None,
                    retry_after: None,
                    last_error: None,
                    attempts: 0,
                }
                .insert(&conn)
                .unwrap();
            }
            Self {
                conn,
                qbit: FakeQbit::new(FakeClock::new(now)),
                caches: Caches::default(),
                now,
                show_id,
                feed,
                made: 0,
            }
        }

        /// A torrent qBittorrent added at `added`; with `published` the feed carries it by hash.
        fn torrent(&mut self, name: &str, added: &str, published: Option<&str>) -> String {
            self.made += 1;
            let hash = format!("{:040x}", self.made);
            let seeded = self.qbit.seed(Seed {
                category: "Seasonal".to_owned(),
                url: Some(format!("https://tracker.test/{hash}.torrent")),
                ..Seed::new(name, "/anime")
            });
            assert_eq!(seeded.hash, hash);
            if let Some(torrent) = self.qbit.truth.get_mut(&hash) {
                torrent.added_on = Some(at(added));
            }
            if let Some(published) = published {
                let parsed = parse_release_title(name);
                let mut item = FeedItem {
                    trusted: false,
                    id: None,
                    feed_id: self.feed.id.unwrap(),
                    guid: hash.clone(),
                    info_hash: Some(hash.clone()),
                    title: name.to_owned(),
                    torrent_url: Some(format!("https://tracker.test/{hash}.torrent")),
                    published_at: Some(at(published)),
                    first_seen_at: self.now,
                    episode_raw: parsed.episode,
                    version: 1,
                    release_group: parsed.release_group,
                    parsed_title: Some(parsed.title),
                };
                item.id = Some(item.insert(&self.conn).unwrap());
                FeedItemMatch {
                    item_id: item.id.unwrap(),
                    show_id: self.show_id,
                }
                .insert(&self.conn)
                .unwrap();
            }
            hash
        }

        fn save_offset(&self, offset: i64) {
            EpisodeOffset {
                id: None,
                show_id: self.show_id,
                feed_id: self.feed.id.unwrap(),
                offset,
                source: OffsetSource::Manual,
                evidence_count: 1,
                first_evidence_at: Some(self.now),
                last_evidence_at: Some(self.now),
            }
            .insert(&self.conn)
            .unwrap();
        }

        fn adopt(&mut self) -> AdoptResult {
            let mut ctx = Context::new(&self.conn, self.now, &mut self.caches)
                .unwrap()
                .with_qbit(&mut self.qbit);
            ctx.qbit().unwrap().sync(true).unwrap();
            adopt_existing(&mut ctx).unwrap()
        }

        /// What each adopted download holds: (the number in its name, the episode it filled),
        /// sorted.
        fn adopted(&self) -> Vec<(i64, i64)> {
            let mut found: Vec<(i64, i64)> = Download::select(&self.conn, "ORDER BY id", [])
                .unwrap()
                .into_iter()
                .map(|dl| {
                    let episode = Episode::find(&self.conn, "WHERE id = ?", [dl.episode_id])
                        .unwrap()
                        .unwrap();
                    (dl.source_episode.unwrap(), episode.number)
                })
                .collect();
            found.sort_unstable();
            found
        }

        fn downloads_of(&self, hash: &str) -> usize {
            Download::select(&self.conn, "WHERE info_hash = ?", [hash])
                .unwrap()
                .len()
        }

        fn show(&self) -> Show {
            Show::find(&self.conn, "WHERE id = ?", [self.show_id])
                .unwrap()
                .unwrap()
        }
    }

    #[test]
    fn saved_files_hold_a_show_until_a_feed_carries_it() {
        let mut world = World::new("Kisetsu", 12, NOW, "Audit");
        let folder = tempfile::tempdir().unwrap();
        let mut show = world.show();
        show.save_folder = folder.path().to_string_lossy().into_owned();
        show.update(&world.conn).unwrap();
        let name = "[Audit] Kisetsu - 01 (1080p).mkv";
        std::fs::write(folder.path().join(name), []).unwrap();
        {
            let mut ctx = Context::new(&world.conn, world.now, &mut world.caches).unwrap();
            assert_eq!(
                crate::cycle::lock_saved_files(&mut ctx).unwrap(),
                (0, vec![world.show_id])
            );
            assert!(library::held_ids(&ctx).contains(&world.show_id));
        }
        world.torrent(name, NOW, Some(NOW));
        // Another group's release on the same feed failed for good.
        world
            .conn
            .execute(
                "INSERT INTO downloads(episode_id,feed_id,title,release_group,version,state,adopted,batch,attempts,created_at,updated_at) \
                 SELECT id,?,'Kisetsu - 02','Other',1,'FAILED',0,0,8,?2,?2 FROM episodes WHERE number=2",
                (world.feed.id, "2026-12-01 00:00:00.000000"),
            )
            .unwrap();
        let mut ctx = Context::new(&world.conn, world.now, &mut world.caches).unwrap();
        assert_eq!(
            crate::cycle::lock_saved_files(&mut ctx).unwrap(),
            (1, vec![])
        );
        assert!(library::held_ids(&ctx).is_empty());
        assert_eq!(world.show().feed_state, FeedState::Locked);
    }

    fn jojo() -> World {
        World::new(
            "JoJo's Bizarre Adventure",
            11,
            "2026-09-25T08:00:00Z",
            "Varyg [DUAL]",
        )
    }

    fn jojo_name(number: i64) -> String {
        format!(
            "JoJos.Bizarre.Adventure.S06E{number:02}.Tusk.Part.1.1080p.NF.WEB-DL.DUAL.AAC2.0.H.264-VARYG.mkv"
        )
    }

    /// The torrents qBittorrent holds for JoJo: S06E02 is episode 1 on AniList.
    const JOJO_ADDED: [(i64, &str); 10] = [
        (2, "2026-10-22T19:13:00Z"),
        (3, "2026-10-22T19:13:00Z"),
        (4, "2026-10-22T19:13:00Z"),
        (5, "2026-10-22T19:13:00Z"),
        (6, "2026-10-23T10:34:00Z"),
        (7, "2026-10-30T10:09:00Z"),
        (8, "2026-11-06T08:10:00Z"),
        (9, "2026-11-13T12:07:00Z"),
        (10, "2026-11-20T08:10:00Z"),
        (11, "2026-11-27T08:10:00Z"),
    ];

    fn jojo_with_torrents() -> World {
        let mut world = jojo();
        for (number, added) in JOJO_ADDED {
            world.torrent(&jojo_name(number), added, Some(added));
        }
        world
    }

    #[test]
    fn a_feed_numbering_one_ahead_is_adopted_by_what_the_dates_prove() {
        let mut world = jojo_with_torrents();
        let result = world.adopt();
        assert_eq!(
            world.adopted(),
            (2..=11).map(|raw| (raw, raw - 1)).collect::<Vec<_>>()
        );
        assert_eq!(result.imported, 10);
        assert_eq!(world.show().feed_state, FeedState::Locked);
    }

    #[test]
    fn torrents_before_any_feed_item_is_stored_are_numbered_by_when_qbit_added_them() {
        let mut world = jojo();
        for (number, added) in JOJO_ADDED {
            world.torrent(&jojo_name(number), added, None);
        }
        world.adopt();
        assert_eq!(
            world.adopted(),
            (2..=11).map(|raw| (raw, raw - 1)).collect::<Vec<_>>()
        );
        assert_eq!(world.show().feed_state, FeedState::None);
    }

    #[test]
    fn a_saved_offset_wins_over_what_the_dates_prove() {
        let mut world = jojo_with_torrents();
        world.save_offset(0);
        let result = world.adopt();
        assert_eq!(
            world.adopted(),
            (2..=5).map(|raw| (raw, raw)).collect::<Vec<_>>()
        );
        assert_eq!((result.imported, result.refused), (4, 6));
    }

    fn apothecary_name(number: i64) -> String {
        let version = if number == 49 { "v2" } else { "" };
        format!("[SubsPlease] Kusuriya no Hitorigoto - {number}{version} (1080p) [F14E89B9].mkv")
    }

    /// The torrents for Apothecary, where 49 is episode 1; only 57 is in the feed.
    fn apothecary_with_torrents() -> World {
        let mut world = World::new(
            "Kusuriya no Hitorigoto",
            12,
            "2026-10-02T14:00:00Z",
            "SubsPlease RSS",
        );
        let added = [
            (49, "2026-10-22T19:13:00Z"),
            (50, "2026-10-22T19:13:00Z"),
            (51, "2026-10-22T19:13:00Z"),
            (52, "2026-10-23T15:58:00Z"),
            (53, "2026-11-02T17:36:00Z"),
            (54, "2026-11-06T15:35:00Z"),
            (55, "2026-11-13T15:05:00Z"),
            (56, "2026-11-20T15:59:00Z"),
        ];
        for (number, added) in added {
            world.torrent(&apothecary_name(number), added, None);
        }
        world.torrent(
            &apothecary_name(57),
            "2026-11-29T17:23:00Z",
            Some("2026-11-27T14:30:00Z"),
        );
        world
    }

    #[test]
    fn torrents_no_feed_carries_take_the_numbering_their_release_group_proves() {
        let mut world = apothecary_with_torrents();
        let result = world.adopt();
        assert_eq!(
            world.adopted(),
            (49..=57).map(|raw| (raw, raw - 48)).collect::<Vec<_>>()
        );
        assert_eq!(result.imported, 9);
        let credited: Vec<Option<i64>> = Download::select(&world.conn, "ORDER BY id", [])
            .unwrap()
            .into_iter()
            .map(|dl| dl.feed_id)
            .collect();
        assert_eq!(credited.iter().flatten().count(), 1);
    }

    #[test]
    fn an_earlier_seasons_torrents_of_the_same_group_are_still_refused() {
        let mut world = apothecary_with_torrents();
        let old: Vec<String> = (1..=3)
            .map(|number| {
                let name = format!(
                    "[SubsPlease] Kusuriya no Hitorigoto - {number:02} (1080p) [AAAA000{number}].mkv"
                );
                world.torrent(&name, "2025-04-20T10:00:00Z", None)
            })
            .collect();
        world.adopt();
        assert_eq!(
            world.adopted(),
            (49..=57).map(|raw| (raw, raw - 48)).collect::<Vec<_>>()
        );
        for hash in old {
            assert_eq!(world.downloads_of(&hash), 0);
        }
    }

    fn frieren() -> World {
        World::new("Sousou no Frieren", 12, "2026-09-25T08:00:00Z", "Top")
    }

    fn frieren_name(number: i64) -> String {
        format!("[Grp] Sousou no Frieren - {number:02} (1080p).mkv")
    }

    #[test]
    fn a_show_numbered_like_anilist_is_adopted_as_numbered_even_when_added_late() {
        let mut world = frieren();
        for number in 3..=8 {
            world.torrent(&frieren_name(number), "2026-11-30T10:00:00Z", None);
        }
        world.adopt();
        assert_eq!(
            world.adopted(),
            (3..=8).map(|raw| (raw, raw)).collect::<Vec<_>>()
        );
    }

    #[test]
    fn releases_posted_hours_before_air_time_are_not_an_offset() {
        let mut world = frieren();
        // Each posted six hours before AniList's air time of the episode it is.
        for (number, added) in [
            (2, "2026-10-02T02:00:00Z"),
            (3, "2026-10-09T02:00:00Z"),
            (4, "2026-10-16T02:00:00Z"),
        ] {
            world.torrent(&frieren_name(number), added, Some(added));
        }
        world.adopt();
        assert_eq!(
            world.adopted(),
            (2..=4).map(|raw| (raw, raw)).collect::<Vec<_>>()
        );
    }

    #[test]
    fn evidence_that_disagrees_adopts_nothing_new() {
        let mut world = frieren();
        // Both were added as the first episode aired: 9 would need an offset of 8, 10 one of 9.
        for number in [9, 10] {
            world.torrent(&frieren_name(number), "2026-09-25T09:00:00Z", None);
        }
        let result = world.adopt();
        assert_eq!((result.imported, result.refused), (0, 2));
    }
}
