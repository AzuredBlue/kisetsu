//! The AniList GraphQL client: the user's list and the air times of shows, spaced by a rate
//! governor that every request of the client draws on.

mod error;
mod governor;
mod list;
mod transport;

use std::collections::HashSet;
use std::fs::File;
use std::io::{BufReader, BufWriter, Write as _};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use jiff::Timestamp;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};

use crate::fetch::{Clock, SystemClock};
use crate::locked;
use crate::traffic::{self, Outcome};

pub use error::{AiringEpisode, AniListError, Deferral, DeferralKind, Schedules};
pub use governor::{RateGovernor, RateHeaders};
pub use list::{
    ListEntry, ListSnapshot, ListStatus, MediaStatus, Season, SeasonOfYear,
    current_and_next_season, select_seasonal,
};
pub use transport::{Answer, Transport, TransportError, UreqTransport};

use list::{ListAnswer, SavedAt, SavedList, SavedListRef};

pub const GRAPHQL_URL: &str = "https://graphql.anilist.co";
pub(crate) const HOST: &str = "graphql.anilist.co";
/// Setup validation, confirmation and the initial sync can share a recent list.
pub const LIST_REUSE_SECONDS: f64 = 120.0;

/// The most pages of air times asked for per show.
const MAX_SCHEDULE_PAGES: usize = 20;
/// How long one multi-request pass may spend asking AniList before it hands the rest to the next pass.
const PASS_BUDGET: f64 = 30.0;
const PASS_RESUME: f64 = 30.0;
/// Shows asked about in one batched schedule query.
const UPCOMING_CHUNK: usize = 40;
/// Pages of air times one request asks for, each under its own alias. AniList counts every alias
/// against its rate limit, so a request asks only for pages known to be wanted.
const PAGES_PER_REQUEST: usize = 8;
/// The longest part of an error body that goes into a message, in characters.
const ERROR_BODY_CHARS: usize = 200;
const RETRY_BACKOFF_START: f64 = 2.0;
const DEFAULT_RETRIES: u32 = 3;

pub const USER_LIST_QUERY: &str = r"
query ($userName: String) {
  MediaListCollection(userName: $userName, type: ANIME, status_in: [CURRENT, PLANNING, COMPLETED, PAUSED, DROPPED, REPEATING]) {
    lists {
      entries {
        status
        progress
        media {
          id
          title {
            romaji
            english
            native
            userPreferred
          }
          synonyms
          status
          episodes
          nextAiringEpisode {
            airingAt
            episode
          }
          season
          seasonYear
          endDate { year month }
          coverImage {
            extraLarge
            large
            color
          }
          bannerImage
        }
      }
    }
  }
}
";

/// What a request is for; each kind is counted on its own (see [`traffic`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Query {
    UserList,
    FullSchedule,
    UpcomingSchedule,
    EpisodeTitles,
}

impl Query {
    fn kind(self) -> &'static str {
        match self {
            Self::EpisodeTitles => "AniList episode titles",
            Self::UserList => "AniList list sync",
            Self::FullSchedule => "AniList full schedule",
            Self::UpcomingSchedule => "AniList upcoming schedule",
        }
    }
}

/// One query for several pages of air times: `pages` holds (filter, page) pairs, the i-th
/// answered as `p{i}`. The filters are built from integers only, so they are written into the
/// query itself.
pub fn schedule_query(pages: &[(String, usize)]) -> String {
    let blocks: Vec<String> = pages
        .iter()
        .enumerate()
        .map(|(i, (filter, page))| {
            format!(
                "  p{i}: Page(page: {page}, perPage: 50) {{ pageInfo {{ hasNextPage }} \
                 airingSchedules({filter}, sort: TIME) {{ mediaId episode airingAt }} }}"
            )
        })
        .collect();
    format!("query {{\n{}\n}}", blocks.join("\n"))
}

/// What AniList answered to a query: its `data`, and the `errors` that came with it when partial
/// answers were accepted.
#[derive(Deserialize)]
struct Payload<T> {
    data: Option<T>,
    errors: Option<Value>,
}

/// What an answer means for the request.
enum Verdict<T> {
    Answered(Payload<T>),
    /// The request failed in a way that may pass, for this reason.
    Retry(String),
}

/// The user's list as last fetched.
#[derive(Debug, Default)]
struct Listing {
    /// Empty once the list is saved to disk: it is read back from there when asked for.
    entries: Vec<ListEntry>,
    /// Whether the list is the one saved to disk.
    saved: bool,
    complete: bool,
    fetched_at: Option<Timestamp>,
    /// Whose list `entries` is, when it was fetched in this run.
    of: Option<String>,
}

#[derive(Debug, Default)]
struct State {
    listing: Listing,
    /// Only in-flight filters from the most recent deferred request, at most eight.
    pending: Vec<PendingPages>,
}

#[derive(Debug)]
struct PendingPages {
    filter: String,
    next: usize,
    nodes: Vec<Node>,
    at: f64,
}

/// Asks AniList for the user's list and for air times.
pub struct AniListClient {
    transport: Box<dyn Transport>,
    clock: Arc<dyn Clock>,
    governor: Mutex<RateGovernor>,
    cache_path: Option<PathBuf>,
    state: Mutex<State>,
}

impl AniListClient {
    /// A client for the real AniList, keeping the list at `cache_path` between runs.
    pub fn new(cache_path: Option<PathBuf>) -> Self {
        Self::with_parts(
            Box::new(UreqTransport::new(Duration::from_secs(15))),
            Arc::<SystemClock>::default(),
            cache_path,
        )
    }

    pub fn with_parts(
        transport: Box<dyn Transport>,
        clock: Arc<dyn Clock>,
        cache_path: Option<PathBuf>,
    ) -> Self {
        let client = Self {
            transport,
            clock,
            governor: Mutex::new(RateGovernor::default()),
            cache_path,
            state: Mutex::new(State::default()),
        };
        client.load_saved_list();
        client
    }

    // -- the list on disk --

    /// Picks up the list kept on disk, so a restart does not leave the add-show search with nothing.
    fn load_saved_list(&self) {
        let Some(path) = &self.cache_path else { return };
        let file = match File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
            Err(error) => {
                tracing::warn!("Ignoring the saved AniList list: {error}");
                return;
            }
        };
        match serde_json::from_reader::<_, SavedAt>(BufReader::new(file)) {
            Ok(saved) => {
                locked(&self.state).listing = Listing {
                    entries: Vec::new(),
                    saved: true,
                    complete: false,
                    fetched_at: Some(saved.fetched_at),
                    of: None,
                };
            }
            Err(error) => tracing::warn!("Ignoring the saved AniList list: {error}"),
        }
    }

    /// Saves the list to disk; returns whether it is there.
    fn save_list(&self, fetched_at: Timestamp, entries: &[ListEntry]) -> bool {
        let Some(path) = &self.cache_path else {
            return false;
        };
        let saved = SavedListRef {
            fetched_at,
            entries,
        };
        let written = File::create(path).and_then(|file| {
            let mut file = BufWriter::new(file);
            serde_json::to_writer(&mut file, &saved)?;
            file.flush()
        });
        if let Err(error) = &written {
            tracing::warn!("Could not save the AniList list: {error}");
        }
        written.is_ok()
    }

    /// The entries of the list saved to disk; none when it cannot be read.
    fn saved_entries(&self) -> Option<Vec<ListEntry>> {
        let path = self.cache_path.as_ref()?;
        let read = File::open(path)
            .map_err(serde_json::Error::io)
            .and_then(|file| serde_json::from_reader::<_, SavedList>(BufReader::new(file)));
        match read {
            Ok(saved) => Some(saved.entries),
            Err(error) => {
                tracing::warn!("Could not read the saved AniList list: {error}");
                None
            }
        }
    }

    // -- the state of the sync --

    /// The list as last fetched or loaded from disk.
    pub fn user_list(&self) -> Vec<ListEntry> {
        self.cached_entries(&locked(&self.state).listing)
            .unwrap_or_default()
    }

    // A missing or unreadable cache differs from a successful sync of an empty list.
    fn cached_entries(&self, listing: &Listing) -> Option<Vec<ListEntry>> {
        if listing.saved {
            return self.saved_entries();
        }
        Some(listing.entries.clone())
    }

    /// When `user_list` was fetched.
    pub fn user_list_at(&self) -> Option<Timestamp> {
        locked(&self.state).listing.fetched_at
    }

    /// When AniList may be asked again, and in how many seconds; `None` when it is not blocked.
    pub fn rate_limit_status(&self) -> RateLimitStatus {
        let governor = locked(&self.governor);
        let now = self.clock.now();
        RateLimitStatus {
            blocked_until: governor.blocked_until_epoch(now, epoch_seconds(self.clock.wall())),
        }
    }

    // -- requests --

    /// Runs a GraphQL query, spaced by the governor.
    ///
    /// A 429 is never waited out here: the governor remembers when AniList may be asked again and
    /// the caller gets a deferral at once. A server error, a lost connection or an unreadable
    /// answer is retried with backoff; when every retry fails, requests pause for a growing while.
    /// Any other HTTP error is the request's own fault and is not retried.
    ///
    /// With `allow_partial` an answer that carries both `data` and `errors` returns the usable
    /// part, so one bad alias cannot discard the whole batch. `cost` is how much of the rate limit
    /// the query uses: AniList counts every page asked for under an alias.
    fn post_query<T: DeserializeOwned>(
        &self,
        query: &str,
        variables: &Value,
        max_retries: u32,
        allow_partial: bool,
        kind: Query,
        cost: usize,
    ) -> Result<Payload<T>, AniListError> {
        let body = json!({"query": query, "variables": variables}).to_string();
        let mut backoff = RETRY_BACKOFF_START;
        let mut problem = String::from("AniList did not answer.");
        for attempt in 0..max_retries {
            let wait = locked(&self.governor)
                .acquire(self.clock.now(), cost)
                .map_err(AniListError::Deferred)?;
            if wait > 0.0 {
                self.clock.sleep(wait);
            }
            match self.transport.post_json(GRAPHQL_URL, body.as_bytes()) {
                Err(error) => {
                    traffic::record(kind.kind(), HOST, Outcome::Error);
                    problem = format!("AniList network connection failed: {error}");
                }
                Ok(answer) => {
                    traffic::record(kind.kind(), HOST, Outcome::of_status(answer.status));
                    match self.read_answer(&answer, allow_partial)? {
                        Verdict::Answered(payload) => return Ok(payload),
                        Verdict::Retry(reason) => problem = reason,
                    }
                }
            }
            if attempt + 1 < max_retries {
                self.clock.sleep(backoff);
                backoff *= 2.0;
            }
        }
        let wait = locked(&self.governor).note_failure(self.clock.now());
        Err(AniListError::Deferred(Deferral::new(
            DeferralKind::Unavailable,
            format!("{problem} Pausing AniList requests for {wait:.0}s."),
            wait,
        )))
    }

    /// Judges an answer: its payload, or why the request is to be tried again; an error when asking
    /// again would not help.
    fn read_answer<T: DeserializeOwned>(
        &self,
        answer: &Answer,
        allow_partial: bool,
    ) -> Result<Verdict<T>, AniListError> {
        let headers = answer.rate_headers();
        let now = self.clock.now();
        let body_start = || -> String {
            String::from_utf8_lossy(&answer.body)
                .chars()
                .take(ERROR_BODY_CHARS)
                .collect()
        };
        let mut governor = locked(&self.governor);
        governor.note_response(now, &headers);
        match answer.status {
            429 => {
                let wait =
                    governor.note_rate_limited(now, epoch_seconds(self.clock.wall()), &headers);
                tracing::warn!("AniList rate limited (429). Not asking again for {wait:.0}s.");
                Err(AniListError::Deferred(Deferral::new(
                    DeferralKind::RateLimited,
                    format!("AniList is rate limiting this client; retry in {wait:.0}s."),
                    wait,
                )))
            }
            404 => Err(AniListError::NotFound { body: body_start() }),
            status @ 400..=499 => Err(AniListError::Rejected {
                status,
                body: body_start(),
            }),
            status if status >= 300 => Ok(Verdict::Retry(format!(
                "AniList HTTP error: {status} - {}",
                body_start()
            ))),
            _ => {
                let payload = match serde_json::from_slice::<Payload<T>>(&answer.body) {
                    Ok(payload) => payload,
                    // Readable, but not what was asked for: asking again gives the same.
                    Err(error) if error.is_data() => {
                        governor.note_success();
                        return Err(AniListError::Unexpected(error.to_string()));
                    }
                    Err(_) => {
                        return Ok(Verdict::Retry(String::from(
                            "AniList returned an unreadable answer.",
                        )));
                    }
                };
                governor.note_success();
                match payload.errors {
                    Some(errors) if !allow_partial => {
                        Err(AniListError::GraphQl(errors.to_string()))
                    }
                    _ => Ok(Verdict::Answered(payload)),
                }
            }
        }
    }

    // -- the user's list --

    /// Optional public streaming metadata, fetched only for filename formats using titles.
    pub fn episode_titles(&self, ids: &[i64]) -> Result<Vec<(i64, Vec<String>)>, AniListError> {
        let response = self.post_query::<Value>(
            "query ($ids: [Int]) { Page(perPage: 50) { media(id_in: $ids, type: ANIME) { id streamingEpisodes { title } } } }",
            &json!({"ids":ids}), 1, false, Query::EpisodeTitles, 1,
        )?;
        let data = response.data.unwrap_or_default();
        Ok(data["Page"]["media"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|show| {
                let id = show["id"].as_i64()?;
                let titles = show["streamingEpisodes"]
                    .as_array()?
                    .iter()
                    .filter_map(|entry| entry["title"].as_str().map(str::to_owned))
                    .collect();
                Some((id, titles))
            })
            .collect())
    }

    /// Whether AniList knows this user name, told by asking for the user's list.
    ///
    /// The list is kept, so the sync that follows setup takes it instead of asking AniList again
    /// (`reuse_within`). One attempt only: the retry backoff would make a typo take several
    /// seconds to report.
    pub fn user_exists(&self, username: &str) -> Result<bool, AniListError> {
        if self.fresh_list(
            &locked(&self.state).listing,
            username.trim(),
            LIST_REUSE_SECONDS,
        ) {
            return Ok(true);
        }
        match self.fetch_list(username, 1) {
            Ok(_) => Ok(true),
            Err(AniListError::NotFound { .. }) => Ok(false),
            Err(error) => Err(error),
        }
    }

    fn fresh_list(&self, listing: &Listing, username: &str, within: f64) -> bool {
        listing.of.as_deref() == Some(username)
            && listing.fetched_at.is_some_and(|at| {
                (0.0..within).contains(&self.clock.wall().duration_since(at).as_secs_f64())
            })
    }

    /// Every entry on the user's list in the statuses Kisetsu reads, unfiltered.
    ///
    /// The answer is kept (see [`Self::user_list`]) so the add-show search can look through it
    /// without asking AniList again. With `reuse_within`, a list of this user fetched less than
    /// that many seconds ago is taken instead of a new request.
    pub fn fetch_user_list(
        &self,
        username: &str,
        reuse_within: Option<f64>,
    ) -> Result<Vec<ListEntry>, AniListError> {
        Ok(self.fetch_snapshot(username, reuse_within)?.entries)
    }

    fn fetch_snapshot(
        &self,
        username: &str,
        reuse_within: Option<f64>,
    ) -> Result<ListSnapshot, AniListError> {
        let username = username.trim();
        if username.is_empty() {
            return Ok(ListSnapshot {
                entries: Vec::new(),
                complete: false,
            });
        }
        if let Some(within) = reuse_within {
            // Keep the entries and their completeness from the same sync.
            let state = locked(&self.state);
            let listing = &state.listing;
            if self.fresh_list(listing, username, within)
                && let Some(entries) = self.cached_entries(listing)
            {
                return Ok(ListSnapshot {
                    entries,
                    complete: listing.complete,
                });
            }
        }
        self.fetch_list(username, DEFAULT_RETRIES)
    }

    fn fetch_list(&self, username: &str, max_retries: u32) -> Result<ListSnapshot, AniListError> {
        let username = username.trim();
        let payload = self.post_query::<ListAnswer>(
            USER_LIST_QUERY,
            &json!({"userName": username}),
            max_retries,
            false,
            Query::UserList,
            1,
        )?;
        let now = self.clock.wall();
        let snapshot = payload
            .data
            .and_then(ListAnswer::into_entries)
            .ok_or_else(|| {
                AniListError::Unexpected("Incomplete AniList list response".to_owned())
            })?;
        let mut state = locked(&self.state);
        let saved = self.save_list(now, &snapshot.entries);
        state.listing = Listing {
            entries: if saved {
                Vec::new()
            } else {
                snapshot.entries.clone()
            },
            saved,
            fetched_at: Some(now),
            complete: snapshot.complete,
            of: Some(username.to_owned()),
        };
        Ok(snapshot)
    }

    /// The user's entries Kisetsu acts on (see [`select_seasonal`]), each with its own list status.
    pub fn fetch_user_seasonal_anime(
        &self,
        username: &str,
        monitored: &HashSet<i64>,
        reuse_within: Option<f64>,
    ) -> Result<ListSnapshot, AniListError> {
        let mut snapshot = self.fetch_snapshot(username, reuse_within)?;
        let seasons = current_and_next_season(self.clock.wall());
        snapshot.entries = select_seasonal(&snapshot.entries, monitored, seasons);
        Ok(snapshot)
    }

    // -- air times --

    /// Every page of air times each filter selects, several pages in each request.
    ///
    /// A request asks for the next page of up to [`PAGES_PER_REQUEST`] filters, each under its own
    /// alias; a filter's next page is asked for only once AniList says it has one. The result holds
    /// each filter's nodes, `None` for a filter AniList answered with an error. A deferral carries
    /// the filters finished so far.
    fn schedule_pages(
        &self,
        filters: &[String],
        kind: Query,
    ) -> Result<Vec<Option<Vec<Node>>>, Interrupted> {
        let mut nodes: Vec<Option<Vec<Node>>> = vec![Some(Vec::new()); filters.len()];
        let mut next_page = vec![1usize; filters.len()];
        let mut remaining: Vec<usize> = (0..filters.len()).collect();
        let now = self.clock.now();
        let deadline = now + PASS_BUDGET;
        // A dense batch may need more pages than the entire minute's budget.
        // Resume only identical filters, including the original airing cutoff.
        let pending = std::mem::take(&mut locked(&self.state).pending);
        for saved in pending {
            if now - saved.at < 600.0
                && let Some(key) = filters.iter().position(|filter| *filter == saved.filter)
            {
                nodes[key] = Some(saved.nodes);
                next_page[key] = saved.next;
            }
        }
        remaining.sort_by_key(|&key| next_page[key] == 1);
        let pause =
            |deferral, nodes: Vec<Option<Vec<Node>>>, remaining: &[usize], next: &[usize]| {
                let mut finished = Vec::new();
                let mut pending = Vec::new();
                for (key, found) in nodes.into_iter().enumerate() {
                    if !remaining.contains(&key) {
                        finished.push((key, found));
                    } else if next[key] > 1 {
                        pending.push(PendingPages {
                            filter: filters[key].clone(),
                            next: next[key],
                            nodes: found.unwrap_or_default(),
                            at: self.clock.now(),
                        });
                    }
                }
                locked(&self.state).pending = pending;
                Interrupted::Deferred { deferral, finished }
            };
        while !remaining.is_empty() {
            if self.clock.now() >= deadline {
                return Err(pause(
                    Deferral::new(
                        DeferralKind::RateLimited,
                        String::from("AniList request budget for this pass is used up."),
                        PASS_RESUME,
                    ),
                    nodes,
                    &remaining,
                    &next_page,
                ));
            }
            let asked: Vec<(usize, usize)> = remaining
                .iter()
                .take(PAGES_PER_REQUEST)
                .map(|&key| (key, next_page[key]))
                .collect();
            let pages: Vec<(String, usize)> = asked
                .iter()
                .map(|&(key, page)| (filters[key].clone(), page))
                .collect();
            let payload = match self.post_query::<Map<String, Value>>(
                &schedule_query(&pages),
                &json!({}),
                DEFAULT_RETRIES,
                true,
                kind,
                pages.len(),
            ) {
                Ok(payload) => payload,
                Err(AniListError::Deferred(deferral)) => {
                    return Err(pause(deferral, nodes, &remaining, &next_page));
                }
                Err(other) => return Err(Interrupted::Failed(other)),
            };
            let mut ended: HashSet<usize> = HashSet::new();
            for (i, &(key, page)) in asked.iter().enumerate() {
                let block = payload
                    .data
                    .as_ref()
                    .and_then(|data| data.get(&format!("p{i}")))
                    .and_then(|block| Block::deserialize(block).ok());
                let Some(block) = block else {
                    tracing::warn!(
                        "AniList answered part of a schedule query with an error: {}",
                        payload
                            .errors
                            .as_ref()
                            .map(ToString::to_string)
                            .unwrap_or_default()
                    );
                    nodes[key] = None;
                    continue;
                };
                if let Some(found) = &mut nodes[key] {
                    found.extend(block.airing_schedules.unwrap_or_default());
                }
                next_page[key] = page + 1;
                // Only hasNextPage is reliable: AniList's page total is a placeholder.
                if !block
                    .page_info
                    .and_then(|info| info.has_next_page)
                    .unwrap_or(false)
                {
                    ended.insert(key);
                }
            }
            remaining.retain(|key| {
                nodes[*key].is_some()
                    && !ended.contains(key)
                    && next_page[*key] <= MAX_SCHEDULE_PAGES
            });
        }
        Ok(nodes)
    }

    /// Complete airing schedules, several shows in each request.
    ///
    /// A show AniList answers with an error is logged and left out, so it does not cost the others
    /// their schedules. When AniList defers the rest (a rate limit, a pause after repeated
    /// failures, or this pass's time budget), the shows already fetched travel on the deferral as
    /// `partial` and the rest are fetched on a later pass.
    pub fn fetch_media_airing_schedules(
        &self,
        media_ids: &[i64],
    ) -> Result<Schedules, AniListError> {
        let ids = unique(media_ids);
        let filters: Vec<String> = ids.iter().map(|id| format!("mediaId: {id}")).collect();
        match self.schedule_pages(&filters, Query::FullSchedule) {
            Ok(found) => {
                for (id, nodes) in ids.iter().zip(&found) {
                    if nodes.is_none() {
                        tracing::warn!("Could not fetch airing schedule for media {id}.");
                    }
                }
                Ok(full_schedules(ids.iter().copied().zip(found)))
            }
            Err(interrupted) => Err(interrupted.into_error(|finished| {
                full_schedules(finished.into_iter().map(|(key, nodes)| (ids[key], nodes)))
            })),
        }
    }

    /// Air times from `since` on for many shows at once, usually in a single request.
    ///
    /// A refresh of shows whose past episodes are already dated only needs what is still to come.
    /// Every id asked about is in the result (an empty list when nothing is scheduled), so a show
    /// that simply has no more episodes is not mistaken for one that failed. A chunk AniList
    /// rejects is fetched show by show instead. As with [`Self::fetch_media_airing_schedules`], a
    /// deferral carries what was already fetched.
    pub fn fetch_upcoming_airing_schedules(
        &self,
        media_ids: &[i64],
        since: Timestamp,
    ) -> Result<Schedules, AniListError> {
        let ids = unique(media_ids);
        let chunks: Vec<&[i64]> = ids.chunks(UPCOMING_CHUNK).collect();
        let after = since.as_second();
        let filters: Vec<String> = chunks
            .iter()
            .map(|chunk| {
                let listed: Vec<String> = chunk.iter().map(i64::to_string).collect();
                format!(
                    "mediaId_in: [{}], airingAt_greater: {after}",
                    listed.join(", ")
                )
            })
            .collect();
        let found = match self.schedule_pages(&filters, Query::UpcomingSchedule) {
            Ok(found) => found,
            Err(interrupted) => {
                return Err(interrupted
                    .into_error(|finished| upcoming_schedules(&chunks, finished.into_iter())));
            }
        };
        let mut schedules = upcoming_schedules(&chunks, found.iter().cloned().enumerate());
        let rejected: Vec<i64> = chunks
            .iter()
            .zip(&found)
            .filter(|(_, nodes)| nodes.is_none())
            .flat_map(|(chunk, _)| chunk.iter().copied())
            .collect();
        if !rejected.is_empty() {
            tracing::warn!(
                "Batched airing schedule query failed; fetching those shows one at a time."
            );
            match self.fetch_media_airing_schedules(&rejected) {
                Ok(single) => schedules.extend(single),
                Err(AniListError::Deferred(mut deferral)) => {
                    schedules.extend(std::mem::take(&mut deferral.partial));
                    deferral.partial = schedules;
                    return Err(AniListError::Deferred(deferral));
                }
                Err(other) => return Err(other),
            }
        }
        Ok(schedules)
    }
}

/// When AniList may be asked again, for the status endpoint.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RateLimitStatus {
    /// The epoch second, `None` when AniList is not blocked.
    pub blocked_until: Option<f64>,
}

fn epoch_seconds(instant: Timestamp) -> f64 {
    instant.as_millisecond() as f64 / 1000.0
}

fn unique(ids: &[i64]) -> Vec<i64> {
    let mut seen = HashSet::new();
    ids.iter().copied().filter(|id| seen.insert(*id)).collect()
}

// -- air time pages --

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Node {
    media_id: Option<i64>,
    episode: Option<i64>,
    airing_at: Option<i64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Block {
    page_info: Option<PageInfo>,
    airing_schedules: Option<Vec<Node>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PageInfo {
    has_next_page: Option<bool>,
}

/// The nodes found for each filter that was finished.
type Finished = Vec<(usize, Option<Vec<Node>>)>;

/// A pass that stopped before every filter was done.
enum Interrupted {
    /// AniList should not be asked again yet; the filters finished so far are kept.
    Deferred {
        deferral: Deferral,
        finished: Finished,
    },
    Failed(AniListError),
}

impl Interrupted {
    /// The error to report, with the finished filters turned into `partial` schedules.
    fn into_error(self, schedules: impl FnOnce(Finished) -> Schedules) -> AniListError {
        match self {
            Self::Deferred {
                mut deferral,
                finished,
            } => {
                deferral.partial = schedules(finished);
                AniListError::Deferred(deferral)
            }
            Self::Failed(error) => error,
        }
    }
}

fn instant(seconds: i64) -> Option<Timestamp> {
    Timestamp::from_second(seconds).ok()
}

/// Each answered show's nodes as its schedule, in air order, an episode listed twice kept once.
fn full_schedules(found: impl Iterator<Item = (i64, Option<Vec<Node>>)>) -> Schedules {
    let mut schedules = Schedules::new();
    for (media_id, nodes) in found {
        let Some(nodes) = nodes else { continue };
        let mut seen = HashSet::new();
        let mut schedule = Vec::new();
        for node in nodes {
            let (Some(episode), Some(airing_at)) = (node.episode, node.airing_at.and_then(instant))
            else {
                continue;
            };
            if seen.insert(episode) {
                schedule.push(AiringEpisode { episode, airing_at });
            }
        }
        schedules.insert(media_id, schedule);
    }
    schedules
}

/// The schedules of the chunks answered, by show in episode order, every show of such a chunk
/// included.
fn upcoming_schedules(
    chunks: &[&[i64]],
    found: impl Iterator<Item = (usize, Option<Vec<Node>>)>,
) -> Schedules {
    let mut schedules = Schedules::new();
    for (index, nodes) in found {
        let Some(nodes) = nodes else { continue };
        let mut by_show: std::collections::BTreeMap<
            i64,
            std::collections::BTreeMap<i64, Timestamp>,
        > = chunks[index]
            .iter()
            .map(|&id| (id, Default::default()))
            .collect();
        for node in nodes {
            let (Some(media_id), Some(episode), Some(airing_at)) = (
                node.media_id,
                node.episode,
                node.airing_at.and_then(instant),
            ) else {
                continue;
            };
            if let Some(episodes) = by_show.get_mut(&media_id) {
                episodes.insert(episode, airing_at);
            }
        }
        for (media_id, episodes) in by_show {
            schedules.insert(
                media_id,
                episodes
                    .into_iter()
                    .map(|(episode, airing_at)| AiringEpisode { episode, airing_at })
                    .collect(),
            );
        }
    }
    schedules
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    use super::*;

    struct Always(String);

    impl Transport for Always {
        fn post_json(&self, _url: &str, _body: &[u8]) -> Result<Answer, TransportError> {
            Ok(Answer {
                status: 200,
                headers: Vec::new(),
                body: self.0.as_bytes().to_vec(),
            })
        }
    }

    /// Held by every test that asks for a list, as one counts those requests.
    static ASKING: Mutex<()> = Mutex::new(());

    fn row_count() -> u64 {
        traffic::snapshot()
            .rows
            .iter()
            .filter(|row| row.kind == Query::UserList.kind() && row.host == HOST)
            .map(|row| row.requests)
            .sum()
    }

    #[test]
    fn a_large_schedule_resumes_at_the_next_page_after_the_rate_limit() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        #[derive(Default)]
        struct Pages {
            elapsed: AtomicUsize,
            calls: AtomicUsize,
        }
        impl Clock for Pages {
            fn now(&self) -> f64 {
                self.elapsed.load(Ordering::Relaxed) as f64
            }
            fn sleep(&self, seconds: f64) {
                self.elapsed
                    .fetch_add(seconds.ceil() as usize, Ordering::Relaxed);
            }
        }
        impl Transport for Arc<Pages> {
            fn post_json(&self, _: &str, body: &[u8]) -> Result<Answer, TransportError> {
                self.calls.fetch_add(1, Ordering::Relaxed);
                let request: Value = serde_json::from_slice(body).unwrap();
                let mut data = Map::new();
                for (i, line) in request["query"]
                    .as_str()
                    .unwrap()
                    .lines()
                    .filter(|l| l.contains("Page("))
                    .enumerate()
                {
                    let page: i64 = line
                        .split_once("page: ")
                        .unwrap()
                        .1
                        .split_once(',')
                        .unwrap()
                        .0
                        .parse()
                        .unwrap();
                    data.insert(
                        format!("p{i}"),
                        json!({
                            "pageInfo":{"hasNextPage":page < 4},
                            "airingSchedules":[{"episode":page,"airingAt": 1000 + page}]
                        }),
                    );
                }
                Ok(Answer {
                    status: 200,
                    body: json!({"data":data}).to_string().into_bytes(),
                    ..Answer::default()
                })
            }
        }
        let pages = Arc::new(Pages::default());
        let client = AniListClient::with_parts(Box::new(pages.clone()), pages.clone(), None);
        let ids = [1, 2, 3, 4, 5, 6, 7, 8];
        assert!(matches!(
            client.fetch_media_airing_schedules(&ids),
            Err(AniListError::Deferred(_))
        ));
        pages.sleep(61.0);
        let schedules = client.fetch_media_airing_schedules(&ids).unwrap();
        assert_eq!(schedules.len(), 8);
        assert!(schedules.values().all(|episodes| episodes.len() == 4));
        assert_eq!(pages.calls.load(Ordering::Relaxed), 4);
    }

    #[test]
    fn setup_checks_and_import_share_one_large_list_for_the_same_user() {
        let _asking = locked(&ASKING);
        let before = row_count();
        let entries: Vec<_> = (1..=2500)
            .map(|id| json!({"status":"CURRENT","media":{"id":id,"status": "RELEASING"}}))
            .collect();
        let response = json!({"data":{"MediaListCollection":{"lists":[{"entries":entries}]}}});
        let client = client(&response.to_string(), None);
        for _ in 0..2 {
            assert!(client.user_exists("someone").unwrap());
            let shows = client
                .fetch_user_seasonal_anime("someone", &HashSet::new(), Some(LIST_REUSE_SECONDS))
                .unwrap();
            assert!(shows.complete);
            assert_eq!(shows.entries.len(), 2500);
        }
        assert_eq!(row_count() - before, 1);
        assert!(client.user_exists("another").unwrap());
        assert_eq!(row_count() - before, 2);
        client.fetch_user_list("another", None).unwrap();
        assert_eq!(row_count() - before, 3);
    }

    #[test]
    fn every_attempt_is_counted_under_its_kind() {
        let _asking = locked(&ASKING);
        let before = row_count();
        let client = client(r#"{"data":{"MediaListCollection":{"lists":[]}}}"#, None);
        assert_eq!(client.fetch_user_list("someone", None), Ok(Vec::new()));
        assert_eq!(row_count(), before + 1);
    }

    fn client(answer: &str, cache_path: Option<PathBuf>) -> AniListClient {
        AniListClient::with_parts(
            Box::new(Always(answer.to_owned())),
            Arc::<SystemClock>::default(),
            cache_path,
        )
    }

    #[test]
    fn streaming_metadata_keeps_the_show_id_and_ignores_missing_titles() {
        let client = client(
            r#"{"data":{"Page":{"media":[{"id":42,"streamingEpisodes":[{"title":"Episode 1 - First"},{"title":null}]}]}}}"#,
            None,
        );
        assert_eq!(
            client.episode_titles(&[42]).unwrap(),
            vec![(42, vec!["Episode 1 - First".to_owned()])]
        );
    }

    #[test]
    fn partial_sync_only_introduces_explicitly_watched_or_planned_shows() {
        let _asking = locked(&ASKING);
        let before = row_count();
        let client = client(
            r#"{"data":{"MediaListCollection":{"lists":[{"entries":[
            {"media":null}, {"media":{"id":1,"status":"RELEASING"}},
            {"status":"UNKNOWN","media":{"id":2,"status":"RELEASING"}},
            {"status":"PLANNING","media":{"id":3,"status":"RELEASING"}},
            {"media":{"id":4,"status":"RELEASING"}}
        ]}]}}}"#,
            None,
        );
        assert!(client.user_exists("someone").unwrap());
        let list = client
            .fetch_user_seasonal_anime("someone", &HashSet::from([4]), Some(LIST_REUSE_SECONDS))
            .unwrap();
        assert_eq!(row_count() - before, 1);
        assert!(!list.complete);
        assert_eq!(
            list.entries
                .iter()
                .map(|e| e.anilist_id)
                .collect::<Vec<_>>(),
            [3, 4]
        );
    }

    #[test]
    fn an_answer_to_the_list_query_is_read_as_what_it_says() {
        let _asking = locked(&ASKING);
        let ask = |answer| client(answer, None).fetch_list("someone", 1);
        for incomplete in [
            r#"{"data":{"MediaListCollection":{"lists":[{"entries":[{"status":"CURRENT","media":{"id":1}}]},{"entries":null}]}}}"#,
            r#"{"data":{"MediaListCollection":{"lists":null}}}"#,
            "{}",
            r#"{"data":null}"#,
            r#"{"data":{"MediaListCollection":null}}"#,
        ] {
            assert!(
                matches!(ask(incomplete), Err(AniListError::Unexpected(_))),
                "{incomplete}"
            );
        }
        let odd = r#"{"data":{"MediaListCollection":{"lists":[{"entries":[{"status":"CURRENT","media":null},{"status":"CURRENT","media":{}},{"media":{"id":1}},{"status":"CURRENT","media":{"id":2}}]}]}}}"#;
        let snapshot = ask(odd).unwrap();
        assert!(!snapshot.complete);
        let ids: Vec<_> = snapshot
            .entries
            .iter()
            .map(|entry| entry.anilist_id)
            .collect();
        assert_eq!(ids, [1, 2]);
        assert_eq!(
            ask(r#"{"data":{"MediaListCollection":null},"errors":[{"message":"no"}]}"#),
            Err(AniListError::GraphQl(r#"[{"message":"no"}]"#.to_owned()))
        );
        assert!(matches!(
            ask(r#"{"data":{"MediaListCollection":{"lists":7}}}"#),
            Err(AniListError::Unexpected(_))
        ));
        for unreadable in ["<html>", r#"{"data":{"MediaListColl"#, ""] {
            assert!(
                matches!(
                    ask(unreadable),
                    Err(AniListError::Deferred(deferral)) if deferral.kind == DeferralKind::Unavailable
                ),
                "{unreadable}"
            );
        }
    }

    #[test]
    fn a_fetched_list_is_read_back_from_disk_after_a_restart() {
        let _asking = locked(&ASKING);
        let path = tempfile_dir("restart").join("list.json");
        let first = client(
            r#"{"data":{"MediaListCollection":{"lists":[{"entries":[{"status":"CURRENT","progress":2,"media":{"id":5,"title":{"romaji":"Ao no Hako"},"synonyms":["Blue Box"],"status":"RELEASING"}}]}]}}}"#,
            Some(path.clone()),
        );
        let fetched = first.fetch_user_list("someone", None).unwrap();
        assert_eq!(fetched[0].aliases, ["Ao no Hako", "Blue Box"]);
        assert_eq!(first.user_list(), fetched);
        let restarted = client("{}", Some(path));
        assert_eq!(restarted.user_list(), fetched);
        assert!(restarted.user_list_at().is_some());
    }

    #[test]
    fn setup_refetches_if_the_recent_list_becomes_unreadable() {
        let _asking = locked(&ASKING);
        let path = tempfile_dir("damaged").join("list.json");
        let client = client(
            r#"{"data":{"MediaListCollection":{"lists":[{"entries":[{"status":"CURRENT","media":{"id":7,"status":"RELEASING"}}]}]}}}"#,
            Some(path.clone()),
        );
        assert!(client.user_exists("someone").unwrap());
        std::fs::write(&path, "{").unwrap();
        let recovered = client
            .fetch_user_list("someone", Some(LIST_REUSE_SECONDS))
            .unwrap();
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].anilist_id, 7);
        assert_eq!(client.user_list(), recovered);
    }

    #[test]
    fn a_saved_list_that_cannot_be_read_is_ignored() {
        let folder = tempfile_dir("unreadable");
        for (index, content) in ["{not json", r#"{"entries": []}"#, ""].iter().enumerate() {
            let path = folder.join(format!("list-{index}.json"));
            std::fs::write(&path, content).unwrap();
            let client = AniListClient::with_parts(
                Box::new(Always("{}".to_owned())),
                Arc::<SystemClock>::default(),
                Some(path),
            );
            assert!(client.user_list().is_empty() && client.user_list_at().is_none());
        }
        let missing = AniListClient::with_parts(
            Box::new(Always("{}".to_owned())),
            Arc::<SystemClock>::default(),
            Some(folder.join("absent.json")),
        );
        assert!(missing.user_list().is_empty());
    }

    fn tempfile_dir(name: &str) -> PathBuf {
        let folder =
            std::env::temp_dir().join(format!("kisetsu-anilist-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        folder
    }

    #[test]
    fn the_connection_reads_headers_and_body_and_follows_no_redirect() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            if let Some(mut stream) = listener.incoming().flatten().next() {
                // Closing with unread request bytes resets the connection, so read it all.
                let mut request = Vec::new();
                let mut chunk = [0u8; 4096];
                while !request.ends_with(b"\r\n\r\n{}") {
                    match stream.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(read) => request.extend_from_slice(&chunk[..read]),
                    }
                }
                let _ = stream.write_all(
                    b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/elsewhere\r\nX-RateLimit-Remaining: 7\r\nContent-Length: 2\r\nConnection: close\r\n\r\nhi",
                );
            }
        });
        let answer = UreqTransport::new(Duration::from_secs(5))
            .post_json(&url, b"{}")
            .unwrap();
        assert_eq!((answer.status, answer.body.as_slice()), (302, &b"hi"[..]));
        assert_eq!(answer.rate_headers().remaining, Some(7.0));
    }

    #[test]
    fn a_refused_connection_is_a_transport_error() {
        let url = {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            format!("http://{}/", listener.local_addr().unwrap())
        };
        assert!(
            UreqTransport::new(Duration::from_secs(5))
                .post_json(&url, b"{}")
                .is_err()
        );
    }
}
