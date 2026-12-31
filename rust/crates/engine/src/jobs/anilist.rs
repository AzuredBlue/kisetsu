//! Syncing with AniList.

use std::collections::HashSet;
use std::time::Duration;

use kisetsu_clients::anilist::{AniListError, Deferral, Schedules};
use kisetsu_services::cycle;
use kisetsu_services::shows::{SCHEDULE_FULL_LOOKBACK, SCHEDULE_REFRESH_LOOKBACK};
use tracing::warn;

use super::*;

/// Why the air times could not all be fetched.
enum Stop {
    AniList(AniListError),
    Engine(Error),
}

impl From<AniListError> for Stop {
    fn from(error: AniListError) -> Self {
        Self::AniList(error)
    }
}

impl From<Error> for Stop {
    fn from(error: Error) -> Self {
        Self::Engine(error)
    }
}

/// What the air time passes have fetched so far.
#[derive(Default)]
struct Fetched {
    schedules: Schedules,
    /// The shows still owed their whole schedule; if AniList defers, they are left undated for
    /// the next pass.
    owed: BTreeSet<i64>,
}

fn minutes(seconds: f64) -> i64 {
    (seconds / 60.0).round() as i64
}

impl Jobs {
    pub fn refresh_episode_titles(&self) -> Result<()> {
        use kisetsu_services::downloads::naming::titles;
        let ids = self.engine.read(|ctx| titles::due(ctx))?;
        for chunk in ids.chunks(40) {
            let entries = match self.remote.episode_titles(chunk) {
                Ok(entries) => entries,
                Err(error) => {
                    warn!("Episode titles unavailable: {error}");
                    break;
                }
            };
            self.engine.call(move |ctx| {
                for (id, lines) in entries {
                    titles::store(ctx, id, &lines)?;
                }
                Ok(())
            })?;
        }
        Ok(())
    }

    pub(super) fn sync_anilist(&self, startup: bool) -> Result<Duration> {
        let _syncing = locked(&self.anilist_lock);
        self.sync(startup)
    }

    fn sync(&self, startup: bool) -> Result<Duration> {
        let input = self.engine.call(|ctx| cycle::sync_input(ctx))?;
        if input.username.is_empty() {
            return Ok(NO_USER_WAIT);
        }
        let interval =
            Duration::from_secs(u64::try_from(input.sync_minutes.max(1)).unwrap_or(1) * 60);
        let (requested, retry) = {
            let state = locked(&self.state);
            (state.sync_requested, state.schedule_retry.is_some())
        };
        if !requested
            && (startup || retry)
            && !input.monitored_ids.is_empty()
            && let Some(ago) = input
                .last_sync_ago
                .filter(|ago| (0.0..interval.as_secs_f64()).contains(ago))
        {
            self.engine.call(cycle::rollover)?;
            let wait = secs(interval.as_secs_f64() - ago).max(SYNC_RETRY_FLOOR);
            if retry {
                if !self.online(true) {
                    return Ok(NETWORK_RETRY);
                }
                self.set_anilist(None, None);
                let plan = self.engine.call(|ctx| cycle::schedule_plan(ctx, &[]))?;
                return self.sync_schedules(wait, plan);
            }
            info!(
                "AniList was synced {} min ago. Next list sync in {} min.",
                minutes(ago),
                minutes(wait.as_secs_f64())
            );
            return Ok(wait);
        }
        // Offline, every request would fail and pause AniList for a while after the network is back.
        if !self.online(true) {
            self.engine.call(cycle::rollover)?;
            return Ok(NETWORK_RETRY);
        }
        {
            let mut state = locked(&self.state);
            state.sync_requested = false;
            state.schedule_retry = None;
        }
        // A deleted show stays out while it is on the list, so its entry is needed in any season.
        let monitored: HashSet<i64> = input
            .monitored_ids
            .union(&input.dismissed_ids)
            .copied()
            .collect();
        // When qBittorrent is offline the initial list sync runs on its own timer.
        let initial = startup || input.last_sync_ago.is_none();
        let reuse = (initial && !requested).then_some(LIST_REUSE_SECONDS);
        let seasonal = match self.remote.seasonal(&input.username, &monitored, reuse) {
            Ok(seasonal) => seasonal,
            Err(AniListError::Deferred(deferral)) => {
                self.set_anilist(Some(deferral.to_string()), Some(deferral.retry_in));
                self.engine.call(cycle::rollover)?;
                return Ok(secs(deferral.retry_in).max(SYNC_RETRY_FLOOR));
            }
            Err(error) => {
                self.set_anilist(
                    Some(error.to_string()),
                    Some(ANILIST_ERROR_RETRY.as_secs_f64()),
                );
                self.engine.call(cycle::rollover)?;
                return Ok(ANILIST_ERROR_RETRY);
            }
        };
        self.set_anilist(None, None);
        let count = seasonal
            .entries
            .iter()
            .filter(|entry| !input.dismissed_ids.contains(&entry.anilist_id))
            .count();
        let Some((applied, plan)) = self.engine.call(move |ctx| {
            if ctx.settings.anilist_username.trim() != input.username {
                return Ok(None);
            }
            let applied = cycle::apply_sync(ctx, &seasonal)?;
            let plan = cycle::schedule_plan(ctx, if requested { &[] } else { &seasonal.entries })?;
            Ok(Some((applied, plan)))
        })?
        else {
            return Ok(SYNC_RETRY_FLOOR);
        };
        let wait = self.sync_schedules(interval, plan)?;
        self.refresh_episode_titles()?;
        info!(
            "AniList synced: {count} shows. Next list sync in {} min.",
            minutes(wait.as_secs_f64())
        );
        if !applied.added_ids.is_empty() && self.is_ready() {
            self.on_new_shows(&applied.added_ids)?;
        }
        // Settle deletes what the new progress says was watched.
        self.poke_now(&["grab", "hunt", "palette", "settle"]);
        Ok(wait)
    }

    fn sync_schedules(&self, until_list: Duration, plan: cycle::SchedulePlan) -> Result<Duration> {
        let (started, owed) = locked(&self.state)
            .schedule_retry
            .take()
            .unwrap_or_else(|| (self.engine.now(), BTreeSet::new()));
        let mut fetched = Fetched {
            owed,
            ..Fetched::default()
        };
        if let Some(retry) = self.refresh_due(plan, started, &mut fetched)? {
            locked(&self.state).schedule_retry = Some((started, fetched.owed));
            return Ok(retry.max(SYNC_RETRY_FLOOR).min(until_list));
        }
        Ok(until_list)
    }

    /// Dates the episodes of the shows whose air times are old; returns the wait if AniList
    /// deferred part of it.
    pub(super) fn refresh_schedules(&self) -> Result<Option<Duration>> {
        let plan = self.engine.call(|ctx| cycle::schedule_plan(ctx, &[]))?;
        self.refresh_due(plan, self.engine.now(), &mut Fetched::default())
    }

    fn refresh_due(
        &self,
        plan: cycle::SchedulePlan,
        started: Timestamp,
        fetched: &mut Fetched,
    ) -> Result<Option<Duration>> {
        if plan.due_ids.is_empty() {
            return Ok(None);
        }
        let mut deferral: Option<Deferral> = None;
        match self.fetch_schedules(&plan, started, fetched) {
            Ok(()) => {}
            Err(Stop::Engine(error)) => return Err(error),
            Err(Stop::AniList(AniListError::Deferred(mut deferred))) => {
                fetched
                    .schedules
                    .extend(std::mem::take(&mut deferred.partial));
                deferral = Some(deferred);
            }
            Err(Stop::AniList(error)) => {
                warn!("Could not refresh episode airing schedules: {error}");
                return Ok(Some(ANILIST_ERROR_RETRY));
            }
        }
        if !fetched.schedules.is_empty() {
            let due_ids = plan.due_ids;
            let schedules = std::mem::take(&mut fetched.schedules);
            self.engine
                .call(move |ctx| cycle::apply_schedule_results(ctx, &due_ids, &schedules))?;
            self.poke_now(&["grab", "hunt"]);
        }
        Ok(deferral.map(|deferral| {
            self.set_anilist(Some(deferral.to_string()), Some(deferral.retry_in));
            secs(deferral.retry_in)
        }))
    }

    /// Asks AniList for the air times the plan calls for: what is still to come for the shows
    /// whose past episodes are dated, and the whole schedule of the others.
    fn fetch_schedules(
        &self,
        plan: &cycle::SchedulePlan,
        now: Timestamp,
        fetched: &mut Fetched,
    ) -> std::result::Result<(), Stop> {
        fetched.owed.retain(|id| plan.full.contains(id));
        let full: Vec<_> = plan
            .full
            .iter()
            .copied()
            .filter(|id| !fetched.owed.contains(id))
            .collect();
        if !plan.windowed.is_empty() {
            let since = back(now, SCHEDULE_REFRESH_LOOKBACK);
            fetched
                .schedules
                .extend(self.remote.upcoming_schedules(&plan.windowed, since)?);
        }
        if !full.is_empty() {
            let since = back(now, SCHEDULE_FULL_LOOKBACK);
            // Only completed filters appear in a partial response. Keep those that
            // cover all aired episodes, and retry only what was missing.
            let (covering, deferred) = match self.remote.upcoming_schedules(&full, since) {
                Ok(covering) => (covering, None),
                Err(AniListError::Deferred(mut d)) => (std::mem::take(&mut d.partial), Some(d)),
                Err(error) => return Err(error.into()),
            };
            let asked: Vec<_> = full
                .into_iter()
                .filter(|id| deferred.is_none() || covering.contains_key(id))
                .collect();
            let (uncovered, covering) = self.engine.call(move |ctx| {
                let uncovered = cycle::uncovered(ctx, &asked, &covering)?;
                Ok((uncovered, covering))
            })?;
            fetched.owed.extend(uncovered);
            fetched.schedules.extend(
                covering
                    .into_iter()
                    .filter(|(id, _)| !fetched.owed.contains(id)),
            );
            if let Some(d) = deferred {
                return Err(AniListError::Deferred(d).into());
            }
        }
        if !fetched.owed.is_empty() {
            let full: Vec<_> = fetched.owed.iter().copied().collect();
            fetched
                .schedules
                .extend(self.remote.media_schedules(&full)?);
            fetched.owed.clear();
        }
        Ok(())
    }
}

fn back(from: Timestamp, by: SignedDuration) -> Timestamp {
    from.saturating_sub(by).unwrap_or(from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use kisetsu_clients::anilist::{ListEntry, MediaStatus};
    use kisetsu_db::schema::Episode;
    use kisetsu_services::fakes::{AniListCall, START, anilist_show};

    use crate::testing::Env;

    #[test]
    fn a_large_first_sync_fetches_full_histories_only_for_shows_that_need_them() {
        let env = Env::new();
        env.change_settings(|settings| settings.delete_watched = true);
        env.engine
            .call(|ctx| {
                kisetsu_services::shows::pause_all(ctx)?;
                kisetsu_services::context::set_state(
                    ctx.conn,
                    kisetsu_services::context::SETUP_REVIEW_KEY,
                    "1",
                )
            })
            .unwrap();
        env.add_feed("Fixture", "https://nyaa.si/?page=rss&c=1_2&f=0");
        let next = START.checked_add(SignedDuration::from_hours(48)).unwrap();
        for id in 1..=240 {
            let title = format!("Synthetic {id}");
            let source = anilist_show(id, &title);
            let entry = match id {
                1..=120 => ListEntry {
                    status: MediaStatus::NotYetReleased,
                    total_episodes: Some(12),
                    ..source
                },
                121..=200 => {
                    let week = SignedDuration::from_hours(168);
                    env.anilist()
                        .set_schedule(id, next.checked_sub(week * 68).unwrap(), 70, week);
                    ListEntry {
                        total_episodes: Some(70),
                        progress: Some(68),
                        next_airing_episode: Some(69),
                        next_airing_at: Some(next),
                        ..source
                    }
                }
                _ => ListEntry {
                    status: MediaStatus::NotYetReleased,
                    total_episodes: Some(1),
                    next_airing_episode: Some(1),
                    next_airing_at: Some(next),
                    ..source
                },
            };
            env.anilist().shows.push(entry);
        }

        env.jobs.startup().unwrap();
        let progress = env.jobs.setup_progress().unwrap();
        assert!(progress.done);
        assert_eq!((progress.searched, progress.total), (240, 240));
        assert!(env.show(121).paused);
        assert_eq!(env.feeds().fetched().len(), 1);
        assert_eq!(env.remote.searches_begun(), 0);
        let calls = env.anilist().calls();
        let upcoming: Vec<_> = calls
            .iter()
            .filter_map(|call| match call {
                AniListCall::FetchUpcomingAiringSchedules(ids) => Some(ids.len()),
                _ => None,
            })
            .collect();
        let full: usize = locked(&env.remote.media_calls).iter().map(Vec::len).sum();
        assert_eq!(full, 80);
        assert_eq!(upcoming, [200]);
        let movie = env.show(201);
        let series = env.show(121);
        env.engine
            .read(move |ctx| {
                let air_at = |show_id, number| -> kisetsu_services::Result<_> {
                    Ok(Episode::find(
                        ctx.conn,
                        "WHERE show_id = ? AND number = ?",
                        (show_id, number),
                    )?
                    .and_then(|episode| episode.air_at))
                };
                assert_eq!(air_at(movie.id, 1)?, Some(next));
                assert!(air_at(series.id, 1)?.is_some());
                assert!(air_at(series.id, 70)?.is_some());
                Ok(())
            })
            .unwrap();
    }
}
