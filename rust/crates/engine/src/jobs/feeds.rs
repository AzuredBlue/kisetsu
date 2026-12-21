//! Reading the feeds.

use std::time::Duration;

use kisetsu_clients::traffic::host_of;
use kisetsu_clients::{listing_pages::Pages, rss::FeedFetchError};
use kisetsu_services::feedsync::{self, FeedRef, FetchFailure, FetchResult, Outcome, ReadMode};

use super::*;
use crate::parallel::map_limited;

impl Jobs {
    /// Reads the feeds in parallel; a feed backing off after failures is skipped. Returns what
    /// each feed read gave, by feed, or `None` when no feed answered because the machine is
    /// offline.
    fn read_feeds(&self, refs: Vec<FeedRef>) -> Option<Vec<(FeedRef, FetchResult)>> {
        let now = self.engine.now();
        let due: Vec<FeedRef> = {
            let state = locked(&self.state);
            refs.into_iter()
                .filter(|feed| state.backoff.ready(&feed.url, now))
                .collect()
        };
        // A hunt can include several shows on different profiles of the same
        // Nyaa feed. Read each distinct page once, only for this poll.
        let pages = std::sync::Mutex::new(std::collections::HashMap::new());
        let results = map_limited(&due, due.len(), |feed| {
            let Some(rules) = kisetsu_clients::profile::rules(&feed.url)? else {
                return self.remote.fetch_feed(&feed.url);
            };
            kisetsu_clients::profile::verified(&rules, kisetsu_clients::profile::BASE, |address| {
                let page = locked(&pages)
                    .entry(address.to_owned())
                    .or_insert_with(|| std::sync::Arc::new(std::sync::OnceLock::new()))
                    .clone();
                page.get_or_init(|| self.remote.fetch_feed(address)).clone()
            })
        });
        let unanswered = !results.is_empty()
            && results.iter().all(|result| {
                matches!(
                    result,
                    Err(FeedFetchError::Timeout { .. } | FeedFetchError::Unreachable { .. })
                )
            });
        if unanswered && !self.online(true) {
            return None;
        }
        // Do network work before taking the scheduler locks. Only the RSS page
        // counts towards the search grouping estimate, never the entire week.
        let mut recovered = Vec::new();
        for (mut feed, mut result) in due.into_iter().zip(results) {
            let count = result.as_ref().map_or(0, Vec::len);
            if let (Some(previous), Ok(items)) = (feed.previous, &mut result) {
                if let Some(source) = Pages::for_url(&feed.url) {
                    let cutoff = previous
                        .saturating_sub(SignedDuration::from_mins(30))
                        .unwrap_or(previous);
                    // If the RSS window moved past our latest partial read, fill
                    // the new gap before continuing into the older one.
                    if feed
                        .history_head
                        .as_ref()
                        .is_some_and(|head| !items.iter().any(|a| &a.guid == head))
                    {
                        feed.history_page = 2;
                    }
                    // On retry re-read a boundary page to allow for new postings.
                    let mut resume = feed.history_page;
                    feed.history_error = source
                        .extend(
                            items,
                            feed.history_page,
                            |page| {
                                let older = self.remote.listing_page(source, &feed.url, page)?;
                                resume = page;
                                Ok(older)
                            },
                            |all| {
                                all.iter()
                                    .any(|a| a.published_at.is_some_and(|t| t <= cutoff))
                            },
                        )
                        .err();
                    if feed.history_error.is_some() {
                        feed.history_page = resume;
                    }
                    if items.len() > count {
                        tracing::info!(
                            "Recovered {} older listings for '{}'",
                            items.len() - count,
                            feed.name
                        );
                    }
                }
            }
            recovered.push((feed, result, count));
        }
        let mut state = locked(&self.state);
        let mut page_sizes = locked(&self.page_sizes);
        let mut read = Vec::with_capacity(recovered.len());
        for (feed, result, count) in recovered {
            let result = result.map_err(|error| FetchFailure::from(&error));
            match &result {
                Err(_) => {
                    state.backoff.failed(&feed.url, now);
                }
                Ok(_) => {
                    state.backoff.succeeded(&feed.url);
                    // A feed is a page of its site's search: how many it lists says how many a
                    // search's page holds.
                    let count = u64::try_from(count).unwrap_or(u64::MAX);
                    let largest = page_sizes.entry(host_of(&feed.url)).or_default();
                    *largest = (*largest).max(count);
                }
            }
            read.push((feed, result));
        }
        Some(read)
    }

    /// Stores what the feeds listed and asks for what that calls for.
    fn apply(&self, results: Vec<(FeedRef, FetchResult)>) -> Result<Outcome> {
        let outcome = self
            .engine
            .call(move |ctx| feedsync::apply_fetch(ctx, &results))?;
        if !outcome.matched_show_ids.is_empty() || outcome.new > 0 {
            self.poke_now(&["grab"]);
        }
        if !outcome.gaps.is_empty() {
            locked(&self.state).backfill_all = true;
            // Until startup is done, its own search takes this request; a job run beside it would
            // search the same shows again.
            if self.is_ready() {
                self.poke("backfill", GAP_BACKFILL_DELAY);
            }
        }
        if !outcome.reconsider.is_empty() {
            // A feed their searches left out has just shown it carries them: what it holds may be
            // what they miss.
            let shows: Vec<i64> = outcome.reconsider.iter().copied().collect();
            self.request_backfill(Some(&shows));
        }
        Ok(outcome)
    }

    /// Reads every feed on the next pass, needed or not.
    pub fn request_refresh(&self) {
        locked(&self.state).refresh_all = true;
        self.poke_now(&["refresh_feeds"]);
    }

    /// Fetches the feeds a show needs, or all of them, and stores what is new.
    pub(super) fn refresh_feeds(&self, everything: bool) -> JobResult {
        self.refresh(if everything {
            ReadMode::Manual
        } else {
            ReadMode::Routine
        })
    }

    pub(super) fn ensure_recent_feeds(&self) -> JobResult {
        self.refresh(ReadMode::StartupOrImport)
    }

    fn refresh(&self, mode: ReadMode) -> JobResult {
        if !self.configured()? {
            return Ok(None);
        }
        if !self.online(false) {
            return Ok(Some(NETWORK_RETRY));
        }
        {
            let _reading = locked(&self.feeds_lock);
            // A manual request queued before this pass can be served here. One queued while
            // the pass reads stays pending for the next pass.
            let requested = std::mem::take(&mut locked(&self.state).refresh_all);
            let mode = if requested { ReadMode::Manual } else { mode };
            let refs = self
                .engine
                .call(move |ctx| feedsync::plan_fetch(ctx, mode))?;
            let Some(results) = self.read_feeds(refs) else {
                if mode != ReadMode::Routine {
                    locked(&self.state).refresh_all = true;
                }
                return Ok(Some(NETWORK_RETRY));
            };
            if !results.is_empty() {
                self.apply(results)?;
            }
        }
        Ok(Some(self.next_read()?))
    }

    /// The time until the routine read has a feed to read; never sooner than its interval, as
    /// that is how often it looks.
    pub(super) fn next_read(&self) -> Result<Duration> {
        let (interval, at) = self.engine.read(|ctx| {
            let interval = SignedDuration::from_mins(ctx.settings.feed_refresh_minutes);
            Ok((interval, feedsync::next_read_at(ctx, interval)?))
        })?;
        let interval = Duration::try_from(interval).unwrap_or(Duration::ZERO);
        Ok(match at {
            None => interval,
            Some(at) => interval.max(until(self.engine.now(), at)),
        })
    }

    /// While shows are in their hunting window, fetches the feeds they may use more often.
    pub(super) fn hunt(&self) -> JobResult {
        if !self.configured()? {
            return Ok(None);
        }
        if !self.online(false) {
            return Ok(Some(NETWORK_RETRY));
        }
        // Planned under the lock, so a read still running (the startup one) counts as done
        // instead of being repeated.
        let info = {
            let _reading = locked(&self.feeds_lock);
            let info = self.engine.call(|ctx| feedsync::plan_hunt(ctx))?;
            if !info.show_ids.is_empty() && !info.feeds.is_empty() {
                let Some(results) = self.read_feeds(info.feeds.clone()) else {
                    return Ok(Some(NETWORK_RETRY));
                };
                if !results.is_empty() {
                    self.apply(results)?;
                }
            }
            info
        };
        let now = self.engine.now();
        let hunted = !info.show_ids.is_empty();
        if hunted && !info.feeds.is_empty() {
            let wait = Duration::from_secs(
                u64::try_from(info.interval_minutes)
                    .unwrap_or(0)
                    .saturating_mul(60),
            );
            locked(&self.state).hunt_read_at = Some(later(now, wait));
            return Ok(Some(wait));
        }
        if let Some(wait_seconds) = info.wait_seconds.filter(|_| hunted) {
            // Their feeds were just read by another job: hunt once the first of them is an
            // interval old.
            let wait = secs(wait_seconds);
            locked(&self.state).hunt_read_at = Some(later(now, wait));
            return Ok(Some(wait.max(HUNT_FLOOR)));
        }
        let start = info.plan.next_start;
        locked(&self.state).hunt_read_at = start;
        Ok(Some(match start {
            None => HUNT_IDLE_MAX,
            Some(start) => until(now, start).min(HUNT_IDLE_MAX).max(HUNT_FLOOR),
        }))
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use kisetsu_clients::qbittorrent::QbitError;
    use kisetsu_db::schema::Feed;

    use super::*;
    use crate::testing::Env;

    #[test]
    fn repeated_reads_keep_one_page_size_per_host() {
        let env = Env::new();
        env.add_feed("First", "https://releases.test/first");
        env.add_feed("Second", "https://releases.test/second");
        for _ in 0..3 {
            env.jobs.refresh_feeds(true).unwrap();
        }
        assert_eq!(locked(&env.jobs.page_sizes).len(), 1);
        env.jobs.with_grouping(|_| ());
        assert!(locked(&env.jobs.page_sizes).is_empty());
    }

    #[test]
    fn reconnect_and_added_shows_reuse_a_recent_feed_read() {
        let env = Env::new();
        let url = "https://releases.test/rss";
        env.add_feed("Test releases", url);
        *locked(&env.remote.read_time) = Duration::from_millis(40);

        env.qbit().unavailable = Some(QbitError::Unavailable("not ready".to_owned()));
        assert_eq!(env.jobs.startup().unwrap(), Some(QBIT_RETRY));
        let start = Instant::now();
        env.jobs.refresh_feeds(false).unwrap();
        env.qbit().unavailable = None;
        env.jobs.startup().unwrap();
        env.jobs.on_new_shows(&[]).unwrap();
        let reads = env.feeds().fetched().len();
        eprintln!("{reads} RSS reads in {:?}", start.elapsed());
        assert_eq!(reads, 1);
    }

    #[test]
    fn overlapping_automatic_reads_share_a_pass() {
        let env = Env::new();
        env.add_feed("Test releases", "https://releases.test/rss");
        *locked(&env.remote.read_time) = Duration::from_millis(40);

        std::thread::scope(|scope| {
            scope.spawn(|| env.jobs.refresh_feeds(false).unwrap());
            for _ in 0..2 {
                scope.spawn(|| env.jobs.ensure_recent_feeds().unwrap());
            }
        });

        assert_eq!(env.feeds().fetched().len(), 1);
    }

    #[test]
    fn a_new_or_edited_feed_a_stale_read_and_a_manual_refresh_still_fetch() {
        let env = Env::new();
        let original = "https://original.test/rss";
        let edited = "https://edited.test/rss";
        let added = "https://added.test/rss";
        let first = env.add_feed("Test releases", original);
        env.jobs.ensure_recent_feeds().unwrap();

        env.add_feed("Another test feed", added);
        env.engine
            .call(move |ctx| {
                let mut feed = Feed::find(ctx.conn, "WHERE id = ?", [first])?.unwrap();
                kisetsu_services::feeds::edit_feed(ctx, &mut feed, None, Some(edited))
            })
            .unwrap();
        env.jobs.ensure_recent_feeds().unwrap();
        assert_eq!(env.feeds().fetched().len(), 3);

        env.jobs.request_refresh();
        env.jobs.ensure_recent_feeds().unwrap();
        env.jobs.refresh_feeds(false).unwrap();
        assert_eq!(env.feeds().fetched().len(), 5);

        env.advance(SignedDuration::from_mins(1));
        env.jobs.ensure_recent_feeds().unwrap();
        assert_eq!(env.feeds().fetched().len(), 7);
        let reads = env.feeds();
        let reads = reads.fetched();
        assert_eq!(
            reads.iter().filter(|url| url.as_str() == original).count(),
            1
        );
        assert_eq!(reads.iter().filter(|url| url.as_str() == edited).count(), 3);
        assert_eq!(reads.iter().filter(|url| url.as_str() == added).count(), 3);
    }

    #[test]
    fn a_failed_read_does_not_make_previous_data_fresh() {
        let env = Env::new();
        let url = "https://releases.test/rss";
        env.add_feed("Test releases", url);
        env.jobs.ensure_recent_feeds().unwrap();
        env.feeds().fail(url, "test failure");
        env.jobs.refresh_feeds(true).unwrap();
        let due = env
            .engine
            .read(|ctx| feedsync::plan_fetch(ctx, ReadMode::StartupOrImport))
            .unwrap();
        assert_eq!(due.len(), 1);
    }
}
