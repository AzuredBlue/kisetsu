use std::sync::atomic::Ordering;

use kisetsu_clients::anilist::{AniListError, Deferral, DeferralKind, ListEntry, Schedules};
use kisetsu_clients::qbittorrent::QbitError;
use kisetsu_db::schema::{Download, Feed, FeedState, Show};
use kisetsu_services::backfill::{self, DueOptions};
use kisetsu_services::context::set_state;
use kisetsu_services::fakes::{AniListCall, START, Seed, anilist_show, article};

use super::*;
use crate::bus::RecvError;
use crate::testing::Env;

const TOP: &str = "https://top/rss";
const NYAA: &str = "https://nyaa.si/?page=rss&c=1_2&f=0";
const SUBSPLEASE: &str = "https://subsplease.org/rss/?r=1080";
const DAY: SignedDuration = SignedDuration::from_hours(24);

fn title(number: i64) -> String {
    format!("[Grp] Sousou no Frieren - {number:02} (1080p).mkv")
}

fn at(start: Timestamp, by: SignedDuration) -> Timestamp {
    start.checked_add(by).unwrap()
}

/// AniList lists one show whose newest of `episodes` aired just now; returns when the first aired.
fn airing(env: &Env, episodes: i64) -> Timestamp {
    let first = at(START, DAY * 7 * i32::try_from(1 - episodes).unwrap());
    env.anilist().shows.push(ListEntry {
        total_episodes: Some(12),
        next_airing_episode: Some(episodes + 1),
        next_airing_at: Some(at(START, DAY * 7)),
        ..anilist_show(1, "Sousou no Frieren")
    });
    env.anilist().set_schedule(1, first, episodes, DAY * 7);
    first
}

fn post(env: &Env, url: &str, name: &str, published: Timestamp) {
    env.feeds()
        .post(url, article(name, Some(published), None, None, None));
}

fn full_sync(env: &Env) {
    env.engine
        .call(|ctx| {
            ctx.qbit()?.sync(true)?;
            Ok(())
        })
        .unwrap();
}

fn deferral(retry_in: f64) -> AniListError {
    AniListError::Deferred(Deferral {
        kind: DeferralKind::RateLimited,
        message: "rate limited".to_owned(),
        retry_in,
        partial: Schedules::new(),
    })
}

fn drain(changes: &crate::bus::Subscription) -> Vec<String> {
    let mut seen = Vec::new();
    while let Ok(change) = changes.recv_timeout(Duration::from_millis(20)) {
        seen.extend(change.changed);
    }
    seen
}

fn fetched(env: &Env, url: &str) -> usize {
    env.feeds()
        .fetched()
        .iter()
        .filter(|fetched| *fetched == url)
        .count()
}

fn seasonal_fetches(env: &Env) -> usize {
    env.anilist()
        .calls()
        .iter()
        .filter(|call| matches!(call, AniListCall::FetchUserSeasonalAnime(_)))
        .count()
}

fn unfinished_setup(env: &Env) {
    env.engine
        .call(|ctx| set_state(ctx.conn, "setup_completed", "0"))
        .unwrap();
}

// -- startup and the gates --

#[test]
fn a_fresh_start_adopts_what_qbit_has_then_grabs_the_new_episode_and_finishes_it() {
    let env = Env::new();
    let first = airing(&env, 3);
    let top = env.add_feed("Top", TOP);
    for number in 1..=3 {
        post(
            &env,
            TOP,
            &title(number),
            at(first, DAY * 7 * i32::try_from(number - 1).unwrap()),
        );
    }
    for number in 1..=2 {
        env.qbit().seed(Seed {
            category: "Seasonal".to_owned(),
            ..Seed::new(title(number), "/anime/Sousou no Frieren")
        });
    }
    assert_eq!(env.jobs.startup().unwrap(), None);
    assert!(env.jobs.is_ready());
    assert_eq!(
        env.statuses(1)
            .values()
            .copied()
            .take(3)
            .collect::<Vec<_>>(),
        ["COMPLETED", "COMPLETED", "WANTED"]
    );
    let show = env.show(1);
    assert_eq!(
        (show.feed_id, show.feed_state),
        (Some(top), FeedState::Locked)
    );
    for name in ["grab", "settle", "hunt", "palette"] {
        assert_eq!(env.due_in(name), Some(Duration::ZERO), "{name}");
    }
    assert_eq!(env.jobs.grab().unwrap(), None);
    assert_eq!(env.statuses(1)[&3], "DOWNLOADING");
    let hash = env
        .qbit()
        .truth
        .values()
        .find(|torrent| torrent.name.ends_with(".torrent"))
        .map(|torrent| torrent.hash.clone())
        .unwrap();
    env.qbit().finish(&hash);
    assert_eq!(env.jobs.settle().unwrap(), Some(SETTLE_IDLE));
    assert_eq!(env.statuses(1)[&3], "COMPLETED");
}

#[test]
fn nothing_is_grabbed_before_qbit_has_been_read() {
    let env = Env::new();
    airing(&env, 3);
    env.add_feed("Top", TOP);
    post(&env, TOP, &title(3), START);
    env.qbit().unavailable = Some(QbitError::Unavailable("down".to_owned()));
    assert_eq!(env.jobs.startup().unwrap(), Some(QBIT_RETRY));
    assert_eq!(env.jobs.grab().unwrap(), None);
    assert_eq!(env.jobs.settle().unwrap(), None);
    assert!(!env.jobs.is_ready());
    let downloads = env
        .engine
        .read(|ctx| Ok(Download::select(ctx.conn, "", [])?.len()))
        .unwrap();
    assert_eq!(downloads, 0);
    assert_eq!(env.jobs.health().qbit.as_deref(), Some("down"));
}

#[test]
fn startup_keeps_anilist_and_the_feeds_current_while_qbit_is_away_and_asks_once() {
    let env = Env::new();
    airing(&env, 3);
    env.add_feed("Top", TOP);
    env.qbit().unavailable = Some(QbitError::Unavailable("down".to_owned()));
    env.jobs.startup().unwrap();
    for name in ["sync_anilist", "refresh_feeds"] {
        assert_eq!(env.due_in(name), Some(Duration::ZERO), "{name}");
    }
    env.forget_pokes();
    env.jobs.startup().unwrap();
    for name in ["sync_anilist", "refresh_feeds"] {
        assert_ne!(env.due_in(name), Some(Duration::ZERO), "{name}");
    }
}

#[test]
fn nothing_contacts_qbit_or_the_feeds_until_the_wizard_is_done() {
    let env = Env::new();
    unfinished_setup(&env);
    airing(&env, 3);
    env.add_feed("Top", TOP);
    post(&env, TOP, &title(1), START);
    assert_eq!(env.jobs.startup().unwrap(), Some(SETUP_WAIT));
    assert_eq!(env.jobs.refresh(ReadMode::Routine).unwrap(), None);
    assert_eq!(env.jobs.hunt().unwrap(), None);
    assert_eq!(env.jobs.housekeeping().unwrap(), None);
    assert!(env.qbit().calls.is_empty());
    assert!(env.anilist().calls().is_empty());
    assert!(env.feeds().fetched().is_empty());
    assert!(!env.jobs.is_ready());
}

#[test]
fn the_ui_hears_when_qbit_goes_down_and_comes_back() {
    let env = Env::new();
    airing(&env, 3);
    env.add_feed("Top", TOP);
    let changes = env.engine.bus().subscribe();
    env.qbit().unavailable = Some(QbitError::Unavailable("down".to_owned()));
    env.jobs.startup().unwrap();
    assert!(drain(&changes).contains(&"status".to_owned()));
    env.qbit().unavailable = None;
    env.jobs.startup().unwrap();
    assert!(drain(&changes).contains(&"status".to_owned()));
    assert_eq!(env.jobs.health().qbit, None);
    assert_eq!(
        changes.recv_timeout(Duration::from_millis(20)),
        Err(RecvError::Timeout)
    );
}

#[test]
fn startup_books_the_next_anilist_sync_as_nothing_else_wakes_it() {
    let env = Env::new();
    airing(&env, 3);
    env.add_feed("Top", TOP);
    env.jobs.startup().unwrap();
    assert_eq!(
        env.due_in("sync_anilist"),
        Some(Duration::from_secs(360 * 60))
    );
    assert_eq!(env.due_in("backfill"), Some(BACKFILL_INTERVAL));
}

#[test]
fn the_jobs_are_registered_with_their_first_runs() {
    let env = Env::new();
    assert_eq!(env.due_in("startup"), Some(Duration::ZERO));
    assert_eq!(env.due_in("housekeeping"), Some(HOUSEKEEPING_FIRST));
    for name in [
        "refresh_feeds",
        "hunt",
        "sync_anilist",
        "grab",
        "settle",
        "backfill",
        "palette",
    ] {
        assert_eq!(env.due_in(name), None, "{name}");
    }
}

#[test]
fn a_grab_that_never_reached_qbit_keeps_the_unreachable_warning_until_settle_clears_it() {
    let env = Env::new();
    airing(&env, 3);
    env.add_feed("Top", TOP);
    env.jobs.startup().unwrap();
    env.qbit().unavailable = Some(QbitError::Unavailable("down".to_owned()));
    assert_eq!(env.jobs.settle().unwrap(), Some(QBIT_RETRY));
    env.jobs.grab().unwrap();
    assert_eq!(env.jobs.health().qbit.as_deref(), Some("down"));
    env.qbit().unavailable = None;
    env.jobs.settle().unwrap();
    assert_eq!(env.jobs.health().qbit, None);
}

// -- feeds --

#[test]
fn a_feed_that_fails_is_marked_and_backs_off_while_healthy_feeds_carry_on() {
    let env = Env::new();
    airing(&env, 3);
    let good = env.add_feed("Good", "https://good/rss");
    let bad = env.add_feed("Bad", "https://bad/rss");
    post(&env, "https://good/rss", &title(3), START);
    env.feeds()
        .fail("https://bad/rss", "bad.example did not answer in time");
    full_sync(&env);
    env.jobs.sync_anilist(false).unwrap();
    env.jobs.refresh(ReadMode::Routine).unwrap();
    let first = fetched(&env, "https://bad/rss");
    env.jobs.refresh(ReadMode::Routine).unwrap();
    assert_eq!((first, fetched(&env, "https://bad/rss")), (1, 1));
    let feeds = env
        .engine
        .read(|ctx| Ok(Feed::select(ctx.conn, "ORDER BY id", [])?))
        .unwrap();
    let by_id = |id: i64| feeds.iter().find(|feed| feed.id == Some(id)).unwrap();
    assert!(by_id(good).last_ok_at.is_some() && by_id(good).failing_since.is_none());
    assert_eq!(by_id(bad).failing_since, Some(START));
    assert!(
        by_id(bad)
            .last_error
            .as_deref()
            .is_some_and(|error| error.contains("bad.example did not answer in time"))
    );
    assert_eq!(env.due_in("grab"), Some(Duration::ZERO));
    env.engine
        .call(move |ctx| {
            let mut feed = Feed::find(ctx.conn, "WHERE id = ?", [bad])?.unwrap();
            kisetsu_services::feeds::edit_feed(ctx, &mut feed, None, Some("https://fixed/rss"))
        })
        .unwrap();
    env.jobs.refresh(ReadMode::Manual).unwrap();
    assert_eq!(fetched(&env, "https://fixed/rss"), 1);
}

#[test]
fn a_routine_read_skips_an_idle_feed_but_startup_and_a_manual_refresh_read_it() {
    let env = Env::new();
    env.add_feed("Top", TOP);
    assert_eq!(env.jobs.startup().unwrap(), None);
    let once = fetched(&env, TOP);
    env.jobs.refresh(ReadMode::Routine).unwrap();
    let idle = fetched(&env, TOP);
    env.jobs.request_refresh();
    assert_eq!(env.due_in("refresh_feeds"), Some(Duration::ZERO));
    env.jobs.refresh(ReadMode::Routine).unwrap();
    assert_eq!((once, idle, fetched(&env, TOP)), (1, 1, 2));
    assert!(!locked(&env.jobs.state).refresh_all);
}

#[test]
fn nekobt_recovers_a_gap_after_an_idle_hour_without_repeating_listings() {
    let env = Env::new();
    let url = "https://nekobt.to/api/torznab/api?t=search&limit=2";
    env.anilist()
        .shows
        .push(anilist_show(1, "Sousou no Frieren"));
    env.add_feed("nekoBT", url);
    post(&env, url, "Original", START);
    env.jobs.startup().unwrap();
    assert_eq!(
        env.jobs.refresh(ReadMode::Routine).unwrap(),
        Some(Duration::from_secs(3600))
    );
    env.advance(SignedDuration::from_hours(1));
    env.feeds().items.remove(url);
    post(
        &env,
        url,
        "Middle",
        at(START, SignedDuration::from_mins(45)),
    );
    post(
        &env,
        url,
        "Newest",
        at(START, SignedDuration::from_mins(55)),
    );
    let next = format!("{url}&offset=2");
    post(&env, &next, "Original", START);
    post(
        &env,
        &next,
        "Older",
        at(START, SignedDuration::from_mins(5)),
    );
    env.jobs.refresh(ReadMode::Routine).unwrap();
    assert_eq!(fetched(&env, &next), 1);
    let count = env
        .engine
        .read(|ctx| {
            Ok(ctx
                .conn
                .query_row("SELECT count(*) FROM feed_items", [], |row| {
                    row.get::<_, i64>(0)
                })?)
        })
        .unwrap();
    assert_eq!(count, 4);
}

#[test]
fn shared_nyaa_keeps_an_hourly_overlap_and_respects_the_hunt_interval() {
    let env = Env::new();
    env.anilist()
        .shows
        .push(anilist_show(1, "Sousou no Frieren"));
    env.add_feed("Nyaa", NYAA);
    env.jobs.startup().unwrap();
    assert_eq!(
        env.jobs.refresh(ReadMode::Routine).unwrap(),
        Some(Duration::from_secs(3600))
    );
    env.advance(SignedDuration::from_mins(59));
    env.jobs.refresh(ReadMode::Routine).unwrap();
    assert_eq!(fetched(&env, NYAA), 1);
    env.advance(SignedDuration::from_mins(1));
    env.jobs.refresh(ReadMode::Routine).unwrap();
    assert_eq!(fetched(&env, NYAA), 2);

    let env = Env::new();
    env.change_settings(|settings| settings.hunt_interval_minutes = 2);
    airing(&env, 1);
    env.add_feed("Nyaa", NYAA);
    env.jobs.startup().unwrap();
    for reads in 1..=3 {
        assert_eq!(env.jobs.hunt().unwrap(), Some(Duration::from_secs(120)));
        assert_eq!(fetched(&env, NYAA), reads);
        env.advance(SignedDuration::from_mins(2));
    }
}

#[test]
fn with_nothing_missing_the_routine_read_sleeps_until_a_feed_is_idle_and_the_hunt_reports_no_read()
{
    let env = Env::new();
    env.anilist()
        .shows
        .push(anilist_show(1, "Sousou no Frieren"));
    env.add_feed("Top", TOP);
    env.jobs.startup().unwrap();
    assert_eq!(
        env.jobs.refresh(ReadMode::Routine).unwrap(),
        Some(Duration::from_secs(6 * 3600))
    );
    assert!(env.jobs.hunt().unwrap().is_some());
    assert_eq!(env.jobs.hunt_read_at(), None);
}

#[test]
fn the_hunt_polls_while_a_show_airs_and_otherwise_sleeps_until_the_next_one() {
    let env = Env::new();
    let first = airing(&env, 1);
    env.add_feed("Top", TOP);
    full_sync(&env);
    env.jobs.sync_anilist(false).unwrap();
    post(&env, TOP, &title(1), first);
    assert_eq!(env.jobs.hunt().unwrap(), Some(Duration::from_secs(5 * 60)));
    assert_eq!(
        env.jobs.hunt_read_at(),
        Some(at(START, SignedDuration::from_mins(5)))
    );
    env.advance(DAY * 2);
    assert_eq!(env.jobs.hunt().unwrap(), Some(HUNT_IDLE_MAX));
    assert_eq!(fetched(&env, TOP), 1);
}

#[test]
fn the_hunt_grabs_a_release_listed_one_poll_late_without_another_list_sync() {
    let env = Env::new();
    airing(&env, 1);
    env.add_feed("Top", TOP);
    env.jobs.startup().unwrap();
    let syncs = seasonal_fetches(&env);
    let interval = SignedDuration::from_mins(5);
    env.advance(interval);
    assert_eq!(env.jobs.hunt().unwrap(), Some(Duration::from_secs(300)));
    assert_eq!(env.statuses(1)[&1], "WANTED");
    env.forget_pokes();

    // The publish time predates the last successful read, but the feed only lists it now.
    post(
        &env,
        TOP,
        &title(1),
        at(START, SignedDuration::from_mins(1)),
    );
    env.advance(interval);
    env.jobs.hunt().unwrap();
    assert_eq!(env.due_in("grab"), Some(Duration::ZERO));
    env.jobs.grab().unwrap();
    assert_eq!(env.statuses(1)[&1], "DOWNLOADING");
    assert_eq!(seasonal_fetches(&env), syncs);
}

#[test]
fn the_hunt_reports_when_it_will_next_read_even_past_its_hourly_recheck() {
    let env = Env::new();
    env.anilist().shows.push(ListEntry {
        total_episodes: Some(12),
        next_airing_episode: Some(1),
        next_airing_at: Some(at(START, DAY * 3)),
        ..anilist_show(1, "Sousou no Frieren")
    });
    env.add_feed("Top", TOP);
    env.jobs.startup().unwrap();
    assert_eq!(env.jobs.hunt().unwrap(), Some(HUNT_IDLE_MAX));
    // A premiere is looked for early by the early-air setting.
    assert_eq!(
        env.jobs.hunt_read_at(),
        Some(at(START, DAY * 3 - SignedDuration::from_hours(6)))
    );
}

#[test]
fn a_read_that_misses_what_was_stored_asks_for_a_search() {
    let env = Env::new();
    airing(&env, 3);
    env.add_feed("Top", TOP);
    post(&env, TOP, &title(3), START);
    full_sync(&env);
    env.jobs.sync_anilist(false).unwrap();
    env.jobs.ready.store(true, Ordering::Release);
    env.jobs.refresh(ReadMode::Routine).unwrap();
    post(&env, TOP, &title(9), START);
    post(&env, TOP, &title(10), START);
    env.feeds()
        .items
        .entry(TOP.to_owned())
        .and_modify(|items| items.truncate(2));
    env.advance(SignedDuration::from_mins(15));
    env.jobs.refresh(ReadMode::Routine).unwrap();
    assert!(locked(&env.jobs.state).backfill_all);
    assert_eq!(env.due_in("backfill"), Some(GAP_BACKFILL_DELAY));
}

#[test]
fn two_reads_of_the_feeds_never_run_at_once() {
    let env = Env::new();
    airing(&env, 3);
    env.add_feed("Top", TOP);
    *locked(&env.remote.read_time) = Duration::from_millis(40);
    full_sync(&env);
    env.jobs.sync_anilist(false).unwrap();
    std::thread::scope(|scope| {
        for _ in 0..3 {
            scope.spawn(|| env.jobs.refresh(ReadMode::Manual).unwrap());
        }
    });
    assert_eq!(env.remote.most_reading.load(Ordering::SeqCst), 1);
    assert_eq!(fetched(&env, TOP), 3);
}

#[test]
fn feeds_are_read_in_parallel_within_one_pass() {
    let env = Env::new();
    for index in 0..3 {
        env.add_feed(&format!("F{index}"), &format!("https://f{index}/rss"));
    }
    *locked(&env.remote.read_time) = Duration::from_millis(60);
    env.jobs.refresh(ReadMode::Manual).unwrap();
    assert!(env.remote.most_reading.load(Ordering::SeqCst) > 1);
}

#[test]
fn a_feed_read_teaches_how_many_results_its_sites_pages_hold() {
    let env = Env::new();
    env.add_feed("Nyaa", NYAA);
    for number in 1..=4 {
        post(&env, NYAA, &title(number), START);
    }
    env.jobs.refresh(ReadMode::Manual).unwrap();
    env.jobs
        .with_grouping(|grouping| assert_eq!(grouping.page_size("nyaa.si"), 4));
}

// -- AniList --

#[test]
fn changing_accounts_during_a_sync_never_grabs_the_previous_users_shows() {
    let env = Env::new();
    env.add_feed("Top", TOP);
    post(&env, TOP, &title(1), START);
    env.jobs.startup().unwrap();
    airing(&env, 1);

    // Hold the answer until the job has read the old username and settings have changed.
    let answer = env.anilist();
    env.jobs.poke("sync_anilist", Duration::ZERO);
    let jobs = env.jobs.clone();
    let sync = std::thread::spawn(move || jobs.sync_anilist(false));
    while locked(&env.jobs.state).sync_requested {
        std::thread::yield_now();
    }
    env.change_settings(|settings| "another".clone_into(&mut settings.anilist_username));
    drop(answer);
    sync.join().unwrap().unwrap();
    env.jobs.grab().unwrap();
    assert!(env.qbit().truth.is_empty());
    assert!(
        env.engine
            .read(|ctx| Ok(Show::select(ctx.conn, "", [])?))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn anilist_deferring_keeps_the_shows_and_asks_to_be_called_again_later() {
    let env = Env::new();
    airing(&env, 3);
    env.jobs.sync_anilist(false).unwrap();
    env.anilist().error = Some(deferral(90.0));
    assert_eq!(
        env.jobs.sync_anilist(false).unwrap(),
        Duration::from_secs(90)
    );
    assert_eq!(env.show(1).anilist_id, 1);
    let health = env.jobs.health();
    assert!(
        health
            .anilist
            .as_deref()
            .is_some_and(|text| text.contains("rate limited"))
    );
    assert_eq!(health.anilist_retry_in, Some(90.0));
    env.anilist().error = Some(deferral(5.0));
    assert_eq!(env.jobs.sync_anilist(false).unwrap(), SYNC_RETRY_FLOOR);
}

#[test]
fn a_failed_sync_keeps_the_last_known_airing_pointer_and_retries_in_five_minutes() {
    let env = Env::new();
    airing(&env, 3);
    env.jobs.sync_anilist(false).unwrap();
    let before = env.show(1);
    env.anilist().error = Some(AniListError::GraphQl("offline".to_owned()));
    assert_eq!(env.jobs.sync_anilist(false).unwrap(), ANILIST_ERROR_RETRY);
    let after = env.show(1);
    assert_eq!(
        (after.next_airing_episode, after.next_airing_at),
        (before.next_airing_episode, before.next_airing_at)
    );
    assert_eq!(after.next_airing_episode, Some(4));
    assert!(
        env.jobs
            .health()
            .anilist
            .is_some_and(|text| text.contains("offline"))
    );
    env.anilist().error = None;
    env.jobs.sync_anilist(false).unwrap();
    assert_eq!(env.jobs.health().anilist, None);
    assert_eq!(env.jobs.health().anilist_retry_in, None);
}

#[test]
fn a_manual_sync_ignores_the_refresh_window_that_a_startup_sync_respects() {
    let env = Env::new();
    airing(&env, 3);
    env.jobs.sync_anilist(false).unwrap();
    env.jobs.sync_anilist(true).unwrap();
    let skipped = seasonal_fetches(&env);
    env.jobs.sync_anilist(false).unwrap();
    assert_eq!((skipped, seasonal_fetches(&env)), (1, 2));
}

#[test]
fn a_sync_at_startup_that_is_within_the_window_waits_out_the_rest_of_it() {
    let env = Env::new();
    airing(&env, 3);
    env.jobs.sync_anilist(false).unwrap();
    env.advance(SignedDuration::from_mins(60));
    assert_eq!(
        env.jobs.sync_anilist(true).unwrap(),
        Duration::from_secs(300 * 60)
    );
}

#[test]
fn without_an_anilist_user_the_job_waits_for_the_settings() {
    let env = Env::new();
    env.change_settings(|settings| settings.anilist_username.clear());
    assert_eq!(env.jobs.sync_anilist(false).unwrap(), NO_USER_WAIT);
    assert!(env.anilist().calls().is_empty());
}

#[test]
fn shows_owed_a_full_schedule_when_anilist_defers_it_are_fetched_on_the_next_pass() {
    let env = Env::new();
    env.anilist().shows.push(ListEntry {
        next_airing_episode: Some(30),
        next_airing_at: Some(at(START, DAY * 7)),
        ..anilist_show(1, "Long Show")
    });
    env.anilist()
        .set_schedule(1, at(START, DAY * -196), 29, DAY * 7);
    locked(&env.remote.media_deferrals).push_back(deferral(30.0));
    assert_eq!(
        env.jobs.sync_anilist(false).unwrap(),
        Duration::from_secs(30)
    );
    env.advance(SignedDuration::from_secs(60));
    assert_eq!(
        env.jobs.sync_anilist(false).unwrap(),
        Duration::from_secs(359 * 60)
    );
    assert_eq!(seasonal_fetches(&env), 1);
    assert_eq!(
        env.anilist()
            .calls()
            .iter()
            .filter(|call| matches!(call, AniListCall::FetchUpcomingAiringSchedules(_)))
            .count(),
        1
    );
    assert_eq!(env.jobs.health().anilist_retry_in, None);
    assert_eq!(env.remote.media_calls.lock().unwrap().len(), 2);
    let undated = env
        .engine
        .read(|ctx| {
            Ok(ctx.conn.query_row(
                "SELECT count(*) FROM episodes WHERE number <= 3 AND air_at IS NULL",
                [],
                |row| row.get::<_, i64>(0),
            )?)
        })
        .unwrap();
    assert_eq!(undated, 0);
}

#[test]
fn a_partial_schedule_keeps_completed_shows_and_retries_only_the_gaps() {
    let env = Env::new();
    for id in 1..=3 {
        env.anilist().shows.push(ListEntry {
            next_airing_episode: Some(2),
            next_airing_at: Some(at(START, DAY * 7)),
            ..anilist_show(id, &format!("Series {id}"))
        });
        env.anilist().set_schedule(id, START, 1, DAY * 7);
    }
    let AniListError::Deferred(mut partial) = deferral(60.0) else {
        unreachable!()
    };
    partial
        .partial
        .insert(1, env.anilist().schedules[&1].clone());
    partial.partial.insert(2, Vec::new());
    locked(&env.remote.upcoming_deferrals).push_back(AniListError::Deferred(partial));
    env.jobs.sync_anilist(false).unwrap();
    assert!(env.show(1).schedule_synced_at.is_some());
    assert!(env.show(2).schedule_synced_at.is_none());
    assert!(env.show(3).schedule_synced_at.is_none());
    env.advance(SignedDuration::from_mins(1));
    env.jobs.sync_anilist(false).unwrap();
    assert_eq!(seasonal_fetches(&env), 1);
    assert!(
        env.anilist()
            .calls()
            .contains(&AniListCall::FetchUpcomingAiringSchedules(vec![3]))
    );
    assert_eq!(*locked(&env.remote.media_calls), [vec![2]]);
    for id in 1..=3 {
        assert!(env.show(id).schedule_synced_at.is_some());
    }
}

#[test]
fn a_weekly_show_with_known_dates_checks_the_full_calendar_once_a_day() {
    let env = Env::new();
    airing(&env, 3);
    env.jobs.sync_anilist(false).unwrap();
    for _ in 0..4 {
        env.advance(SignedDuration::from_secs(6 * 3600 + 1));
        env.jobs.sync_anilist(false).unwrap();
    }
    let upcoming = || {
        env.anilist()
            .calls()
            .iter()
            .filter(|call| matches!(call, AniListCall::FetchUpcomingAiringSchedules(_)))
            .count()
    };
    assert_eq!(seasonal_fetches(&env), 5);
    assert_eq!(upcoming(), 2);
    env.advance(SignedDuration::from_hours(7));
    let sooner = at(env.engine.now(), SignedDuration::from_hours(3));
    env.anilist().shows[0].next_airing_at = Some(sooner);
    env.jobs.sync_anilist(false).unwrap();
    assert_eq!(upcoming(), 3);
    assert_eq!(env.show(1).next_airing_at, Some(sooner));
}

#[test]
fn a_manual_refresh_during_a_schedule_retry_still_reads_the_list() {
    let env = Env::new();
    airing(&env, 1);
    locked(&env.remote.upcoming_deferrals).push_back(deferral(60.0));
    env.jobs.sync_anilist(false).unwrap();
    env.jobs.poke("sync_anilist", Duration::ZERO);
    env.jobs.sync_anilist(false).unwrap();
    assert_eq!(seasonal_fetches(&env), 2);
}

// -- downloads --

#[test]
fn a_paused_candidate_does_not_keep_grabbing_after_the_fallback_grace() {
    use kisetsu_db::schema::PausedBy;
    use kisetsu_services::{profiles, shows};

    let env = Env::new();
    airing(&env, 1);
    env.add_feed("Top", TOP);
    let fallback = env.add_feed("Fallback", NYAA);
    env.engine.call(profiles::ensure_default).unwrap();
    post(&env, NYAA, &title(1), START);
    env.jobs.startup().unwrap();
    assert_eq!(env.jobs.grab().unwrap(), Some(Duration::from_secs(300)));
    let mut show = env.show(1);
    assert_eq!(show.feed_state, FeedState::Candidate);
    env.engine
        .call(move |ctx| shows::pause(ctx, &mut show, PausedBy::User))
        .unwrap();
    env.advance(SignedDuration::from_mins(6));
    assert_eq!(env.jobs.grab().unwrap(), None);

    let mut show = env.show(1);
    env.engine
        .call(move |ctx| shows::resume(ctx, &mut show))
        .unwrap();
    env.jobs.grab().unwrap();
    let show = env.show(1);
    assert_eq!(
        (show.feed_id, show.feed_state),
        (Some(fallback), FeedState::Locked)
    );
}

#[test]
fn a_finished_torrent_must_be_missing_twice_in_a_row_to_be_forgotten() {
    let env = Env::new();
    airing(&env, 1);
    env.add_feed("Top", TOP);
    post(&env, TOP, &title(1), START);
    env.jobs.startup().unwrap();
    env.jobs.grab().unwrap();
    let hash = env.qbit().truth.keys().next().unwrap().clone();
    env.qbit().finish(&hash);
    env.jobs.settle().unwrap();

    // Keep the list size stable, so only seeing the hash again clears its absence.
    let torrent = env.qbit().truth.remove(&hash).unwrap();
    let other = env.qbit().seed(Seed::new("other", "/anime"));
    assert_eq!(env.jobs.settle().unwrap(), Some(SETTLE_BUSY));
    env.qbit().remove(&other.hash);
    env.qbit().truth.insert(hash.clone(), torrent);
    assert_eq!(env.jobs.settle().unwrap(), Some(SETTLE_IDLE));
    env.qbit().remove(&hash);
    env.qbit().seed(Seed::new("other", "/anime"));
    assert_eq!(env.jobs.settle().unwrap(), Some(SETTLE_BUSY));
    assert_eq!(env.jobs.settle().unwrap(), Some(SETTLE_IDLE));
    let dl = env
        .engine
        .read(|ctx| Ok(Download::find(ctx.conn, "", [])?))
        .unwrap()
        .unwrap();
    assert!(dl.info_hash.is_none());
    assert_eq!(env.statuses(1)[&1], "COMPLETED");
}

#[test]
fn an_empty_client_after_startup_eventually_forgets_three_missing_torrents() {
    let env = Env::new();
    airing(&env, 3);
    env.add_feed("Top", TOP);
    for n in 1..=3 {
        post(&env, TOP, &title(n), START);
    }
    env.jobs.startup().unwrap();
    env.jobs.grab().unwrap();
    let hashes: Vec<_> = env.qbit().truth.keys().cloned().collect();
    assert_eq!(hashes.len(), 3);
    for hash in &hashes {
        env.qbit().finish(hash);
    }
    env.jobs.settle().unwrap();
    for hash in &hashes {
        env.qbit().remove(hash);
    }
    let tracked = || {
        env.engine
            .read(|ctx| Ok(Download::select(ctx.conn, "WHERE info_hash IS NOT NULL", [])?.len()))
            .unwrap()
    };
    env.jobs.settle().unwrap();
    env.jobs.settle().unwrap();
    assert_eq!(tracked(), 3);
    env.advance(SignedDuration::from_secs(301));
    env.jobs.settle().unwrap();
    env.jobs.settle().unwrap();
    assert_eq!(tracked(), 0);
}

#[test]
fn an_overdue_add_on_a_paused_show_does_not_poll_every_second() {
    let env = Env::new();
    airing(&env, 1);
    env.add_feed("Top", TOP);
    post(&env, TOP, &title(1), START);
    env.jobs.startup().unwrap();
    env.qbit().reject_adds = Some(QbitError::Unavailable("offline".to_owned()));
    env.jobs.grab().unwrap();
    let pause = |paused| {
        let mut show = env.show(1);
        show.paused = paused;
        env.engine
            .call(move |ctx| {
                show.update(ctx.conn)?;
                Ok(())
            })
            .unwrap();
    };
    pause(true);
    env.advance(SignedDuration::from_mins(2));
    assert_eq!(env.jobs.settle().unwrap(), Some(SETTLE_ACTIVE));
    env.qbit().reject_adds = None;
    pause(false);
    env.jobs.settle().unwrap();
    assert_eq!(env.statuses(1)[&1], "DOWNLOADING");
}

#[test]
fn an_add_whose_torrent_file_qbit_could_not_fetch_is_tried_again_soon() {
    let env = Env::new();
    airing(&env, 1);
    env.add_feed("Top", TOP);
    post(&env, TOP, &title(1), START);
    env.jobs.startup().unwrap();
    env.qbit().hide_added = true;
    env.jobs.grab().unwrap();
    // qBittorrent accepts the URL, then fails to fetch it.
    env.qbit().hidden.clear();
    env.qbit().hide_added = false;
    let adds = || {
        env.qbit()
            .calls
            .iter()
            .filter(|call| call.name() == "add_torrent")
            .count()
    };
    env.advance(SignedDuration::from_mins(1));
    env.jobs.settle().unwrap();
    assert_eq!(adds(), 1);
    env.advance(SignedDuration::from_mins(1));
    env.jobs.settle().unwrap();
    env.jobs.settle().unwrap();
    assert_eq!(adds(), 2);
    env.jobs.settle().unwrap();
    assert_eq!(env.statuses(1)[&1], "DOWNLOADING");
}

#[test]
fn an_add_without_a_feed_hash_survives_a_rollback_after_qbit_accepts_it() {
    use kisetsu_services::manual;

    let env = Env::new();
    airing(&env, 1);
    env.add_feed("Top", TOP);
    let mut item = article(&title(1), Some(START), None, None, None);
    item.info_hash = None;
    env.feeds().post(TOP, item);
    env.jobs.startup().unwrap();
    let mut show = env.show(1);
    env.engine
        .call(move |ctx| {
            manual::manual_grab(ctx, &mut show, &title(1), false, Some(1))?;
            ctx.rollback_to_checkpoint()
        })
        .unwrap();

    env.advance(SignedDuration::from_mins(16));
    env.jobs.settle().unwrap();
    env.jobs.settle().unwrap();
    env.jobs.grab().unwrap();
    assert_eq!(
        env.qbit()
            .calls
            .iter()
            .filter(|call| call.name() == "add_torrent")
            .count(),
        1
    );
    assert_eq!(env.statuses(1)[&1], "DOWNLOADING");
}

#[test]
fn a_finished_replacement_waits_before_retrying_cleanup_of_shared_files() {
    let r = replacement();
    r.add();
    let old = r
        .downloads()
        .into_iter()
        .find(|dl| dl.adopted)
        .unwrap()
        .info_hash
        .unwrap();
    let batch = r.batch_hash();
    {
        let mut qbit = r.env.qbit();
        qbit.file_names
            .insert(batch.clone(), vec![r.disk[0].clone()]);
        qbit.finish(&batch);
        qbit.truth.get_mut(&batch).unwrap().state = "stoppedUP".to_owned();
        qbit.overrides
            .entry("delete".to_owned())
            .or_default()
            .push_back(QbitError::Unavailable("offline".to_owned()));
    }
    r.env.jobs.settle().unwrap();
    assert!(r.env.qbit().truth.contains_key(&old));
    r.env.advance(SignedDuration::from_mins(4));
    r.env.jobs.settle().unwrap();
    assert!(r.env.qbit().truth.contains_key(&old));
    r.env.advance(SignedDuration::from_mins(1));
    r.env.jobs.settle().unwrap();
    assert!(!r.env.qbit().truth.contains_key(&old));
    assert!(r.env.qbit().truth.contains_key(&batch));
    assert!(!r.env.qbit().deleted_with_files.contains(&old));
}

#[test]
fn a_resumed_replacement_does_not_keep_its_expired_retry_time() {
    let r = replacement();
    r.env
        .qbit()
        .overrides
        .entry("resume".to_owned())
        .or_default()
        .push_back(QbitError::Unavailable("offline".to_owned()));
    r.add();
    r.env.advance(SignedDuration::from_secs(30));
    assert_eq!(r.env.jobs.settle().unwrap(), Some(Duration::from_secs(30)));
    r.env.advance(SignedDuration::from_secs(30));
    assert_eq!(r.env.jobs.settle().unwrap(), Some(SETTLE_BUSY));
}

#[test]
#[ignore = "release benchmark of 1,000 finished torrents"]
fn profile_finished_torrents() {
    use kisetsu_db::schema::Episode;
    let env = Env::new();
    airing(&env, 1);
    env.add_feed("Top", TOP);
    post(&env, TOP, &title(1), START);
    env.jobs.startup().unwrap();
    env.jobs.grab().unwrap();
    let hash = env.qbit().truth.keys().next().unwrap().clone();
    env.qbit().finish(&hash);
    env.jobs.settle().unwrap();
    let hashes: Vec<_> = (2..=1000)
        .map(|n| env.qbit().seed(Seed::new(title(n), "/anime")).hash)
        .collect();
    env.engine
        .call(move |ctx| {
            let mut dl = Download::find(ctx.conn, "", [])?.unwrap();
            let mut ep = Episode::find(ctx.conn, "WHERE number = 1", [])?.unwrap();
            for hash in hashes {
                ep.id = None;
                ep.number += 12; // Keep clear of the show's original twelve episode numbers.
                ep.id = Some(ep.insert(ctx.conn)?);
                dl.id = None;
                dl.info_hash = Some(hash);
                dl.episode_id = ep.id.unwrap();
                ep.current_download_id = Some(dl.insert(ctx.conn)?);
                ep.update(ctx.conn)?;
            }
            Ok(())
        })
        .unwrap();
    for count in [1, 30, 30, 30] {
        let start = std::time::Instant::now();
        for _ in 0..count {
            assert_eq!(env.jobs.settle().unwrap(), Some(SETTLE_IDLE));
        }
        eprintln!("{count} settles: {:?}", start.elapsed());
    }
}

#[test]
fn settle_waits_the_shorter_of_its_pace_and_the_next_due_time() {
    let env = Env::new();
    airing(&env, 3);
    env.add_feed("Top", TOP);
    env.jobs.startup().unwrap();
    // No torrents and nothing due: the idle pace.
    assert_eq!(env.jobs.settle().unwrap(), Some(SETTLE_IDLE));
}

#[test]
fn a_burst_of_pokes_runs_the_job_at_most_once_a_second() {
    let env = Env::new();
    let ahead = |env: &Env| env.due_in("grab");
    env.jobs.poke_soon("grab", BURST_GAP);
    assert_eq!(ahead(&env), Some(Duration::ZERO));
    env.jobs.poke_soon("grab", BURST_GAP);
    assert_eq!(ahead(&env), Some(Duration::ZERO));
    // The first poke is still to run: later pokes join it instead of asking for more.
    env.jobs.poke_soon("settle", BURST_GAP);
    env.ticks.advance(Duration::from_millis(100));
    env.jobs.poke_soon("settle", BURST_GAP);
    assert_eq!(env.due_in("settle"), Some(Duration::ZERO));
    // Once that run happened, the next poke waits out the rest of the second.
    env.scheduler.delay("settle", Duration::from_secs(1_000));
    env.ticks.advance(Duration::from_millis(100));
    env.jobs.poke_soon("settle", BURST_GAP);
    assert_eq!(env.due_in("settle"), Some(Duration::from_millis(800)));
    // A lone poke long afterwards runs at once.
    env.ticks.advance(Duration::from_secs(10));
    env.scheduler.delay("settle", Duration::from_secs(1_000));
    env.jobs.poke_soon("settle", BURST_GAP);
    assert_eq!(env.due_in("settle"), Some(Duration::ZERO));
}

// -- past releases --

#[test]
fn a_week_away_recovers_a_release_buried_under_a_thousand_newer_listings() {
    use kisetsu_clients::nyaa;
    let env = Env::new();
    airing(&env, 3);
    env.add_feed("Nyaa", NYAA);
    full_sync(&env);
    env.jobs.sync_anilist(false).unwrap();
    env.jobs.ready.store(true, Ordering::Release);
    post(&env, NYAA, "Old listing", START);
    env.jobs.refresh(ReadMode::Manual).unwrap();
    env.advance(DAY * 7);
    let mut listings = Vec::new();
    for n in 0..1050 {
        let when = at(START, DAY * 7 - SignedDuration::from_mins(n * 9));
        listings.push(article(
            &format!("Other release {n}"),
            Some(when),
            None,
            None,
            None,
        ));
    }
    listings.push(article(
        &title(3),
        Some(at(START, SignedDuration::from_hours(1))),
        None,
        None,
        None,
    ));
    listings.push(article("Old listing", Some(START), None, None, None));
    for (i, page) in listings.chunks(nyaa::PAGE_SIZE).enumerate() {
        let url = if i == 0 {
            NYAA.to_owned()
        } else {
            nyaa::page_url(NYAA, i + 1)
        };
        env.feeds().items.insert(url, page.to_vec());
    }
    env.jobs.ensure_recent_feeds().unwrap();
    assert!(env.feeds().fetched().contains(&nyaa::page_url(NYAA, 15)));
    let count = || {
        env.engine
            .read(|ctx| {
                Ok(ctx
                    .conn
                    .query_row("SELECT COUNT(*) FROM feed_items", [], |row| {
                        row.get::<_, i64>(0)
                    })?)
            })
            .unwrap()
    };
    assert_eq!(count(), listings.len() as i64);
    env.jobs.grab().unwrap();
    assert_eq!(env.statuses(1)[&3], "DOWNLOADING");
    let reads = env.feeds().fetched().len();
    env.jobs.refresh(ReadMode::Manual).unwrap();
    assert_eq!(env.feeds().fetched().len(), reads + 1);
    assert_eq!(count(), listings.len() as i64);
}

#[test]
fn an_interrupted_archive_keeps_new_releases_and_resumes_after_restart() {
    use kisetsu_clients::nyaa;
    let env = Env::new();
    env.add_feed("Nyaa", NYAA);
    post(&env, NYAA, "Old listing", START);
    env.jobs.refresh(ReadMode::Manual).unwrap();
    env.advance(DAY * 7);
    for page in 1..=4 {
        let url = if page == 1 {
            NYAA.to_owned()
        } else {
            nyaa::page_url(NYAA, page)
        };
        let rows = (0..75)
            .map(|i| {
                article(
                    &format!("Release {page}-{i}"),
                    Some(at(START, DAY * 6)),
                    None,
                    None,
                    None,
                )
            })
            .collect();
        env.feeds().items.insert(url, rows);
    }
    let fourth = nyaa::page_url(NYAA, 4);
    env.feeds().fail(&fourth, "offline");
    env.jobs.refresh(ReadMode::Manual).unwrap();
    assert!(locked(&env.jobs.state).backfill_all);
    let status = || {
        env.engine
            .read(|ctx| {
                let feed = Feed::select(ctx.conn, "", [])?.remove(0);
                let count: i64 =
                    ctx.conn
                        .query_row("SELECT count(*) FROM feed_items", [], |r| r.get(0))?;
                Ok((feed.last_ok_at, feed.last_error.is_some(), count))
            })
            .unwrap()
    };
    assert_eq!(status(), (Some(START), true, 226));
    // Trying the page again does not ask for the searches again.
    locked(&env.jobs.state).backfill_all = false;
    env.jobs.refresh(ReadMode::Manual).unwrap();
    assert!(!locked(&env.jobs.state).backfill_all);
    env.feeds().errors.remove(&fourth);
    let jobs = Jobs::new(
        env.engine.clone(),
        env.scheduler.clone(),
        env.remote.clone(),
    );
    jobs.ensure_recent_feeds().unwrap();
    assert_eq!(status(), (Some(at(START, DAY * 7)), false, 301));
    assert_eq!(
        env.feeds()
            .fetched()
            .iter()
            .filter(|url| **url == nyaa::page_url(NYAA, 2))
            .count(),
        1
    );
}

#[test]
fn a_profile_takes_a_matching_release_without_waiting_for_an_idle_feed() {
    use kisetsu_services::profiles::{self, Profile, Rule};
    let env = Env::new();
    airing(&env, 1);
    env.add_feed("First", TOP);
    env.add_feed("Second", NYAA);
    env.engine
        .call(|ctx| {
            let id = profiles::save(
                ctx,
                Profile {
                    id: 0,
                    name: "Seasonal".into(),
                    resolution: 0,
                    wait_minutes: 5,
                    rules: vec![Rule {
                        release_group: "Grp".into(),
                        ..Rule::default()
                    }],
                },
            )?;
            profiles::set_default(ctx, id)
        })
        .unwrap();
    post(&env, NYAA, &title(1), START);
    env.jobs.startup().unwrap();
    env.jobs.grab().unwrap();
    assert_eq!(env.statuses(1)[&1], "DOWNLOADING");
}

#[test]
fn search_older_continues_past_a_full_page_of_rejected_releases() {
    for url in [
        NYAA,
        "https://nekobt.to/api/torznab/api?t=search",
        "http://localhost:9696/3/api?t=search&cat=5070&limit=10",
    ] {
        use kisetsu_clients::{listing_pages::Pages, sites};
        let pages = Pages::for_url(url).unwrap();
        use kisetsu_services::profiles::{self, Profile, Rule};
        let env = Env::new();
        airing(&env, 1);
        let feed = env.add_feed("Shared", url);
        full_sync(&env);
        env.jobs.sync_anilist(false).unwrap();
        env.jobs.ready.store(true, Ordering::Release);
        let show = env.show(1);
        let id = show.id.unwrap();
        let due = env
            .engine
            .call(move |ctx| {
                let profile = profiles::save(
                    ctx,
                    Profile {
                        id: 0,
                        name: "Preferred".into(),
                        resolution: 1080,
                        wait_minutes: 5,
                        rules: vec![Rule {
                            feed,
                            release_group: "Grp".into(),
                            ..Rule::default()
                        }],
                    },
                )?;
                profiles::assign(ctx, &show, profile)?;
                backfill::due(
                    ctx,
                    DueOptions {
                        force: true,
                        everywhere: true,
                        ..DueOptions::default()
                    },
                    None,
                )
            })
            .unwrap();
        let address = sites::with_search_term(url, "q", &due[0].terms[0]);
        let decoys = (0..pages.size())
            .map(|i| {
                article(
                    &title(1).replace("[Grp]", &format!("[Other{i}]")),
                    Some(START),
                    None,
                    None,
                    None,
                )
            })
            .collect();
        env.feeds().searchable.insert(url.into(), decoys);
        post(&env, &pages.address(&address, 2), &title(1), START);
        env.jobs.search_older(id).unwrap();
        assert!(env.feeds().fetched().contains(&pages.address(&address, 2)));
        env.jobs.grab().unwrap();
        assert_eq!(env.statuses(1)[&1], "DOWNLOADING");
        assert_eq!(env.jobs.search_older(id).unwrap(), (0, false));
    }
}

#[test]
fn backfill_finds_a_lost_episode_and_the_next_grab_takes_it() {
    let env = Env::new();
    let first = airing(&env, 3);
    env.add_feed("Nyaa", NYAA);
    env.feeds().searchable.insert(
        NYAA.to_owned(),
        vec![article(
            &title(2),
            Some(at(first, DAY * 7)),
            None,
            None,
            None,
        )],
    );
    full_sync(&env);
    env.jobs.sync_anilist(false).unwrap();
    env.jobs.ready.store(true, Ordering::Release);
    assert_eq!(env.jobs.backfill().unwrap(), None);
    assert!(!env.feeds().searched().is_empty());
    assert_eq!(env.due_in("grab"), Some(Duration::ZERO));
    env.jobs.grab().unwrap();
    assert_eq!(env.statuses(1)[&2], "DOWNLOADING");
}

#[test]
fn what_the_searches_learned_of_a_site_outlives_a_restart() {
    let env = Env::new();
    env.jobs.with_grouping(|grouping| {
        grouping.saw("nyaa.si", 75);
        grouping.record("nyaa.si", true);
    });
    let restarted = Jobs::new(
        env.engine.clone(),
        env.scheduler.clone(),
        env.remote.clone(),
    );
    env.jobs.backfill().unwrap();
    restarted.backfill().unwrap();
    restarted.with_grouping(|grouping| {
        assert_eq!(grouping.works("nyaa.si"), Some(true));
        assert!(grouping.complete("nyaa.si", 74));
    });
}

#[test]
fn a_first_search_checks_the_site_with_one_show_and_the_others_share_one_search() {
    let env = Env::new();
    env.add_feed("Nyaa", NYAA);
    let names = [
        ("Sousou no Frieren", "Frieren"),
        ("Kusuriya no Hitorigoto", "Apothecary Diaries"),
        ("Hotaru no Yomeiri", "Firefly Wedding"),
    ];
    let first = at(START, DAY * -14);
    for (index, (romaji, english)) in names.iter().enumerate() {
        let id = i64::try_from(index + 1).unwrap();
        env.anilist().shows.push(ListEntry {
            title_romaji: (*romaji).to_owned(),
            aliases: vec![(*romaji).to_owned(), (*english).to_owned()],
            total_episodes: Some(12),
            next_airing_episode: Some(4),
            next_airing_at: Some(at(START, DAY * 7)),
            ..anilist_show(id, english)
        });
        env.anilist().set_schedule(id, first, 3, DAY * 7);
    }
    // The feed lists only other shows by now; its site still finds the three.
    for number in 0..20 {
        post(
            &env,
            NYAA,
            &format!("[Grp] Another Show {number} - 01 (1080p).mkv"),
            START,
        );
    }
    let found: Vec<_> = names
        .iter()
        .flat_map(|(romaji, _)| {
            (1..=3).map(move |n| {
                let published = at(first, DAY * 7 * (n - 1));
                article(
                    &format!("[Grp] {romaji} - {n:02} (1080p).mkv"),
                    Some(published),
                    None,
                    None,
                    None,
                )
            })
        })
        .collect();
    env.feeds().searchable.insert(NYAA.to_owned(), found);
    env.jobs.sync_anilist(false).unwrap();
    env.jobs.refresh(ReadMode::Manual).unwrap();
    env.jobs.backfill().unwrap();
    // One show asks for each of its two names and then for both at once, which checks the site;
    // the other two share one search.
    assert_eq!(env.feeds().searched().len(), 4);
    let stored = env
        .engine
        .read(|ctx| {
            Ok(ctx.conn.query_row(
                "SELECT count(*) FROM feed_items WHERE title NOT LIKE '%Another Show%'",
                [],
                |row| row.get::<_, i64>(0),
            )?)
        })
        .unwrap();
    assert_eq!(stored, 9);
}

#[test]
fn a_show_deleted_before_its_search_ran_is_skipped() {
    let env = Env::new();
    airing(&env, 3);
    env.add_feed("Nyaa", NYAA);
    full_sync(&env);
    env.jobs.sync_anilist(false).unwrap();
    let due = env
        .engine
        .call(|ctx| backfill::due(ctx, DueOptions::default(), None))
        .unwrap();
    assert!(!due.is_empty());
    env.engine
        .call(|ctx| {
            ctx.conn.execute("DELETE FROM episodes", [])?;
            ctx.conn.execute("DELETE FROM shows", [])?;
            Ok(())
        })
        .unwrap();
    assert_eq!(env.jobs.search(due, false).unwrap(), 0);
    assert!(env.feeds().searched().is_empty());
}

/// Six shows, each with one name, all missing episodes on one searchable feed; returns what is due.
fn six_shows_due(env: &Env) -> Vec<backfill::Due> {
    env.add_feed("Nyaa", NYAA);
    env.feeds().searchable.insert(NYAA.to_owned(), Vec::new());
    let first = at(START, DAY * -14);
    for id in 1..=6 {
        let name = format!("Show Number {id}");
        env.anilist().shows.push(ListEntry {
            total_episodes: Some(12),
            next_airing_episode: Some(4),
            next_airing_at: Some(at(START, DAY * 7)),
            ..anilist_show(id, &name)
        });
        env.anilist().set_schedule(id, first, 3, DAY * 7);
    }
    full_sync(env);
    env.jobs.sync_anilist(false).unwrap();
    let due = env
        .engine
        .call(|ctx| backfill::due(ctx, DueOptions::default(), None))
        .unwrap();
    assert_eq!(due.len(), 6);
    assert!(due.iter().all(|item| item.terms.len() == 1));
    due
}

#[test]
fn up_to_four_shows_are_searched_at_the_same_time() {
    let env = Env::new();
    let due = six_shows_due(&env);
    // Each search waits for three others, so they only get on if four really overlap.
    env.remote.search_meeting.store(4, Ordering::SeqCst);
    env.jobs.search(due, false).unwrap();
    assert_eq!(env.remote.searches_begun(), 6);
    assert_eq!(env.remote.most_searching(), SEARCH_CONCURRENCY);
}

#[test]
fn a_site_cutting_a_search_short_stops_the_shows_not_yet_started() {
    let env = Env::new();
    let due = six_shows_due(&env);
    env.remote.search_meeting.store(4, Ordering::SeqCst);
    env.remote.search_rate_limited.store(true, Ordering::SeqCst);
    assert_eq!(env.jobs.search(due, false).unwrap(), 0);
    assert_eq!(env.remote.searches_begun(), SEARCH_CONCURRENCY);
}

#[test]
fn the_subsplease_schedule_is_read_once_and_only_with_a_subsplease_feed() {
    let env = Env::new();
    *locked(&env.remote.schedule) = Some(vec!["Sousou no Frieren".to_owned()]);
    env.jobs.read_schedule().unwrap();
    assert_eq!(env.remote.schedule_reads.load(Ordering::SeqCst), 0);
    env.add_feed("SubsPlease", SUBSPLEASE);
    env.jobs.read_schedule().unwrap();
    assert_eq!(env.remote.schedule_reads.load(Ordering::SeqCst), 0);
    airing(&env, 1);
    env.jobs.sync_anilist(false).unwrap();
    env.jobs.read_schedule().unwrap();
    env.jobs.read_schedule().unwrap();
    assert_eq!(env.remote.schedule_reads.load(Ordering::SeqCst), 1);
    env.advance(SignedDuration::from_mins(61));
    env.jobs.read_schedule().unwrap();
    assert_eq!(env.remote.schedule_reads.load(Ordering::SeqCst), 2);
}

#[test]
fn requests_for_a_search_are_taken_up_by_the_next_backfill_run() {
    let env = Env::new();
    airing(&env, 3);
    env.add_feed("Nyaa", NYAA);
    full_sync(&env);
    env.jobs.sync_anilist(false).unwrap();
    env.jobs.request_backfill(Some(&[1]));
    assert_eq!(env.due_in("backfill"), Some(Duration::ZERO));
    assert_eq!(locked(&env.jobs.state).backfill_requests.len(), 1);
    env.jobs.backfill().unwrap();
    assert!(locked(&env.jobs.state).backfill_requests.is_empty());
    assert!(!locked(&env.jobs.state).backfill_all);
}

// -- notifications --

fn notified(env: &Env) -> Vec<String> {
    env.notices
        .take()
        .into_iter()
        .map(|(title, _)| title)
        .collect()
}

/// An episode that is downloading, with notifications on; returns its torrent's hash.
fn downloading(env: &Env) -> String {
    env.change_settings(|settings| settings.desktop_notifications = true);
    airing(env, 1);
    env.add_feed("Top", TOP);
    post(env, TOP, &title(1), START);
    env.jobs.startup().unwrap();
    env.jobs.grab().unwrap();
    env.jobs.settle().unwrap();
    assert_eq!(env.statuses(1)[&1], "DOWNLOADING");
    assert!(notified(env).is_empty());
    env.qbit().truth.keys().next().unwrap().clone()
}

#[test]
fn a_torrent_that_errors_is_announced_once_and_again_only_after_it_recovered() {
    let env = Env::new();
    let hash = downloading(&env);
    let state = |state: &str| {
        let mut qbit = env.qbit();
        let torrent = qbit.truth.get_mut(&hash).unwrap();
        torrent.state = state.to_owned();
        torrent.progress = 0.5;
    };
    state("error");
    env.jobs.settle().unwrap();
    env.jobs.settle().unwrap();
    assert_eq!(notified(&env), ["Sousou no Frieren - Episode 1"]);
    state("missingFiles");
    env.jobs.settle().unwrap();
    assert!(notified(&env).is_empty());
    state("downloading");
    env.jobs.settle().unwrap();
    state("error");
    env.jobs.settle().unwrap();
    assert_eq!(notified(&env).len(), 1);
}

/// `downloading`, then finished, with its v2 downloading; returns the v2's hash.
fn replacing(env: &Env) -> String {
    let old = downloading(env);
    env.qbit().finish(&old);
    env.jobs.settle().unwrap();
    assert_eq!(notified(env).len(), 1);
    post(env, TOP, &title(1).replace("01", "01v2"), START);
    env.jobs.refresh(ReadMode::Manual).unwrap();
    env.jobs.grab().unwrap();
    env.jobs.settle().unwrap();
    assert!(notified(env).is_empty());
    let qbit = env.qbit();
    qbit.truth
        .keys()
        .find(|hash| **hash != old)
        .unwrap()
        .clone()
}

#[test]
fn a_replacement_stuck_retrying_verification_expires_without_losing_the_original() {
    for operation in ["recheck", "resume"] {
        let env = Env::new();
        env.qbit().hold_checks = true;
        env.qbit().overrides.insert(
            operation.into(),
            vec![QbitError::Unavailable("offline".into()); 8].into(),
        );
        let new = replacing(&env);
        env.advance(SignedDuration::from_hours(49));
        env.jobs.settle().unwrap();
        assert!(!env.qbit().truth.contains_key(&new), "{operation}");
        assert_eq!(env.qbit().truth.len(), 1);
        assert_eq!(env.statuses(1)[&1], "COMPLETED");
    }
}

#[test]
fn a_finished_replacement_is_announced_with_the_release_it_replaced() {
    let env = Env::new();
    let new = replacing(&env);
    env.qbit().finish(&new);
    env.jobs.settle().unwrap();
    env.jobs.settle().unwrap();
    assert_eq!(
        env.notices.take(),
        [(
            "Sousou no Frieren - Episode 1".to_owned(),
            format!("Release replaced. Previous release: {}", title(1))
        )]
    );
}

#[test]
fn a_replacement_that_errors_is_announced_once_and_the_episode_keeps_its_release() {
    let env = Env::new();
    let new = replacing(&env);
    {
        let mut qbit = env.qbit();
        let torrent = qbit.truth.get_mut(&new).unwrap();
        torrent.state = "error".to_owned();
        torrent.progress = 0.5;
    }
    for _ in 0..3 {
        env.jobs.settle().unwrap();
        env.advance(SignedDuration::from_hours(2));
    }
    assert_eq!(env.statuses(1)[&1], "COMPLETED");
    let told = env.notices.take();
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(
        told[0]
            .1
            .starts_with("Replacement failed. The previous release was kept.")
    );
}

#[test]
fn a_replacement_that_uses_up_its_tries_is_announced_and_one_the_user_removes_is_not() {
    let env = Env::new();
    replacing(&env);
    // Four tries of 48 hours, with waits of 2, 6 and 12 hours between them.
    for _ in 0..(10 * 24) {
        env.advance(SignedDuration::from_hours(1));
        env.jobs.settle().unwrap();
        env.jobs.grab().unwrap();
    }
    let told = env.notices.take();
    let failed = |body: &str| body.starts_with("Replacement failed");
    assert_eq!(
        told.iter().filter(|(_, body)| failed(body)).count(),
        1,
        "{told:?}"
    );
    assert_eq!(env.statuses(1)[&1], "COMPLETED");

    let env = Env::new();
    let new = replacing(&env);
    env.qbit().remove(&new);
    for _ in 0..4 {
        env.advance(SignedDuration::from_mins(5));
        env.jobs.settle().unwrap();
    }
    assert!(
        env.engine
            .read(|ctx| Ok(Download::find(ctx.conn, "WHERE state = 'FAILED'", [])?))
            .unwrap()
            .is_some()
    );
    assert!(notified(&env).is_empty());
}

#[test]
fn a_problem_is_not_announced_with_notifications_off_or_for_a_paused_show() {
    let env = Env::new();
    let hash = downloading(&env);
    let set = |state: &str| {
        let mut qbit = env.qbit();
        let torrent = qbit.truth.get_mut(&hash).unwrap();
        torrent.state = state.to_owned();
        torrent.progress = 0.5;
    };
    env.change_settings(|settings| settings.desktop_notifications = false);
    set("error");
    env.jobs.settle().unwrap();
    set("downloading");
    env.jobs.settle().unwrap();
    env.change_settings(|settings| settings.desktop_notifications = true);
    let mut show = env.show(1);
    show.paused = true;
    env.engine
        .call(move |ctx| {
            show.update(ctx.conn)?;
            Ok(())
        })
        .unwrap();
    set("error");
    env.jobs.settle().unwrap();
    assert_eq!(env.statuses(1)[&1], "FAILED");
    assert!(notified(&env).is_empty());
}

#[test]
fn a_service_is_sent_the_same_with_the_desktop_off() {
    use kisetsu_services::push;

    let env = Env::new();
    let hash = downloading(&env);
    env.change_settings(|settings| settings.desktop_notifications = false);
    env.engine
        .call(|ctx| {
            let change = push::Change {
                service: Some("webhook".to_owned()),
                address: Some("https://nas/hook".to_owned()),
                ..push::Change::default()
            };
            push::set_target(ctx.conn, change.apply(None)?.as_ref())
        })
        .unwrap();
    {
        let mut qbit = env.qbit();
        let torrent = qbit.truth.get_mut(&hash).unwrap();
        torrent.state = "stalledDL".to_owned();
        torrent.last_activity = Some(START);
    }
    for _ in 0..2 {
        env.advance(SignedDuration::from_hours(8));
        env.jobs.settle().unwrap();
    }
    assert_eq!(
        env.notices.take_pushed(),
        [(
            "Sousou no Frieren - Episode 1".to_owned(),
            "Download stalled. Nothing received for hours.".to_owned()
        )]
    );
    env.qbit().finish(&hash);
    env.jobs.settle().unwrap();
    assert!(notified(&env).is_empty());
    assert_eq!(
        env.notices.take_pushed(),
        [(
            "Sousou no Frieren - Episode 1".to_owned(),
            "Download finished".to_owned()
        )]
    );
}

#[test]
fn a_stalled_torrent_is_announced_once_and_only_if_it_stays_stalled() {
    let env = Env::new();
    let hash = downloading(&env);
    let moved_at = |at: Timestamp| {
        let mut qbit = env.qbit();
        let torrent = qbit.truth.get_mut(&hash).unwrap();
        torrent.state = "stalledDL".to_owned();
        torrent.last_activity = Some(at);
    };
    // The computer slept: the torrent looks stalled until it gets going again.
    moved_at(START);
    env.advance(SignedDuration::from_hours(8));
    env.jobs.settle().unwrap();
    moved_at(at(START, SignedDuration::from_hours(8)));
    env.advance(SignedDuration::from_mins(61));
    env.jobs.settle().unwrap();
    assert!(notified(&env).is_empty());

    env.advance(SignedDuration::from_hours(6));
    env.jobs.settle().unwrap();
    assert!(notified(&env).is_empty());
    env.advance(SignedDuration::from_mins(61));
    env.jobs.settle().unwrap();
    assert_eq!(notified(&env), ["Sousou no Frieren - Episode 1"]);

    // A restart forgets since when it was stalled, not that it was announced.
    env.engine
        .call(|ctx| {
            ctx.caches.stalled_since.clear();
            Ok(())
        })
        .unwrap();
    env.jobs.settle().unwrap();
    env.advance(SignedDuration::from_mins(61));
    env.jobs.settle().unwrap();
    assert!(notified(&env).is_empty());
}

#[test]
fn a_feed_is_announced_once_after_failing_for_an_hour() {
    let env = Env::new();
    env.change_settings(|settings| settings.desktop_notifications = true);
    airing(&env, 1);
    env.add_feed("Bad", TOP);
    env.feeds().fail(TOP, "no answer");
    full_sync(&env);
    env.jobs.sync_anilist(false).unwrap();
    env.jobs.refresh(ReadMode::Manual).unwrap();
    assert!(notified(&env).is_empty());
    env.advance(SignedDuration::from_hours(2));
    env.jobs.refresh(ReadMode::Manual).unwrap();
    assert_eq!(notified(&env), ["Feed Bad"]);
    env.advance(SignedDuration::from_hours(2));
    env.jobs.refresh(ReadMode::Manual).unwrap();
    assert!(notified(&env).is_empty());
}

#[test]
fn only_recently_aired_missed_episodes_are_announced() {
    let env = Env::new();
    env.change_settings(|settings| settings.desktop_notifications = true);
    airing(&env, 4);
    env.add_feed("Top", TOP);
    post(&env, TOP, "[Grp] Another Show - 01 (1080p).mkv", START);
    env.jobs.startup().unwrap();
    env.advance(SignedDuration::from_hours(25));
    env.jobs.refresh(ReadMode::Manual).unwrap();
    env.jobs.backfill().unwrap();
    env.jobs.grab().unwrap();
    assert!(
        env.statuses(1)
            .iter()
            .filter(|(number, _)| **number <= 4)
            .all(|(_, status)| *status == "MISSED")
    );
    assert_eq!(notified(&env), ["Sousou no Frieren - Episode 4"]);
}

// -- upkeep --

#[test]
fn housekeeping_and_palette_run_without_a_qbit_or_images() {
    let env = Env::new();
    airing(&env, 3);
    env.jobs.sync_anilist(false).unwrap();
    assert_eq!(env.jobs.housekeeping().unwrap(), None);
    assert_eq!(env.jobs.palette().unwrap(), None);
}

#[test]
fn housekeeping_that_cannot_reach_qbit_is_not_a_failure() {
    let env = Env::new();
    env.qbit().unavailable = Some(QbitError::Unavailable("down".to_owned()));
    assert_eq!(env.jobs.housekeeping().unwrap(), None);
}

#[test]
fn the_colours_of_every_show_are_stored_together_as_one_change() {
    let env = Env::new();
    airing(&env, 3);
    env.anilist().shows.push(ListEntry {
        total_episodes: Some(12),
        ..anilist_show(2, "Kusuriya no Hitorigoto")
    });
    env.jobs.sync_anilist(false).unwrap();
    env.engine
        .call(|ctx| {
            ctx.conn.execute(
                "UPDATE shows SET cover_image = 'https://s4.anilist.co/' || id || '.jpg'",
                [],
            )?;
            Ok(())
        })
        .unwrap();
    let changes = env.engine.bus().subscribe();
    env.jobs.palette().unwrap();
    assert_eq!(env.remote.hue_calls.lock().unwrap().len(), 2);
    let mut messages = Vec::new();
    while let Ok(change) = changes.recv_timeout(Duration::from_millis(20)) {
        messages.push(change.changed);
    }
    assert_eq!(messages.len(), 1);
    assert!(messages[0].contains(&"shows".to_owned()));
    let stored = env
        .engine
        .read(|ctx| {
            Ok(Show::select(
                ctx.conn,
                "WHERE accent_src IS NOT NULL AND accent_hues IS NOT NULL",
                [],
            )?
            .len())
        })
        .unwrap();
    assert_eq!(stored, 2);
}

#[test]
fn a_cover_that_could_not_be_read_is_tried_again_next_time() {
    let env = Env::new();
    airing(&env, 3);
    env.jobs.sync_anilist(false).unwrap();
    env.engine
        .call(|ctx| {
            ctx.conn.execute(
                "UPDATE shows SET cover_image = 'https://s4.anilist.co/1.jpg'",
                [],
            )?;
            Ok(())
        })
        .unwrap();
    env.remote.hues_fail.store(true, Ordering::SeqCst);
    env.jobs.palette().unwrap();
    env.remote.hues_fail.store(false, Ordering::SeqCst);
    env.jobs.palette().unwrap();
    // The first pass stored nothing, so the second asked again; the third finds it done.
    env.jobs.palette().unwrap();
    assert_eq!(env.remote.hue_calls.lock().unwrap().len(), 2);
}

#[test]
fn a_search_for_a_new_show_is_kept_until_the_show_is_added() {
    let env = Env::new();
    env.add_feed("Nyaa", NYAA);
    let entry = ListEntry {
        total_episodes: Some(12),
        ..anilist_show(7, "Sousou no Frieren")
    };
    env.feeds().searchable.insert(
        NYAA.to_owned(),
        vec![article(&title(1), Some(START), None, None, None)],
    );

    let searched = env.jobs.search_new_show(&entry, 0).unwrap();

    assert_eq!(searched.preview.anilist_id, 7);
    assert!(
        env.jobs
            .found_for(7)
            .iter()
            .any(|(_, found)| !found.is_empty())
    );
    assert!(env.jobs.found_for(8).is_empty());
    env.jobs.forget_found(7);
    assert!(env.jobs.found_for(7).is_empty());
}

#[test]
fn add_show_previews_the_profile_resolution_and_keeps_the_profile() {
    use kisetsu_services::addshow;
    use kisetsu_services::profiles::{self, Profile, Rule};
    let env = Env::new();
    let feed = env.add_feed("Nyaa", NYAA);
    let id = env
        .engine
        .call(move |ctx| {
            let rule = Rule {
                feed,
                release_group: "Grp".into(),
                ..Rule::default()
            };
            profiles::save(
                ctx,
                Profile {
                    id: 0,
                    name: "HD".into(),
                    resolution: 720,
                    wait_minutes: 5,
                    rules: vec![rule],
                },
            )
        })
        .unwrap();
    let entry = ListEntry {
        total_episodes: Some(12),
        ..anilist_show(7, "Sousou no Frieren")
    };
    let release = title(1).replace("1080p", "720p");
    env.feeds().searchable.insert(
        NYAA.to_owned(),
        vec![article(&release, Some(START), None, None, None)],
    );
    let searched = env.jobs.search_new_show(&entry, id).unwrap();
    assert_eq!(searched.preview.feeds[0].episodes[0].title, release);
    let found = env.jobs.found_for(7);
    let saved = env
        .engine
        .call(move |ctx| addshow::confirm(ctx, &entry, feed, &[], &found, &Default::default(), id))
        .unwrap();
    assert_eq!(
        env.engine
            .read(|ctx| profiles::for_show(ctx, Some(saved.show_id)))
            .unwrap()
            .id,
        id
    );
}

#[test]
fn holding_the_jobs_starts_them_over_as_after_a_restart() {
    let env = Env::new();
    env.jobs.ready.store(true, Ordering::Release);
    locked(&env.jobs.state).health.grab = Some("boom".to_owned());
    env.scheduler
        .add("updates", Arc::new(|| Ok(None)), None, None);
    env.scheduler.start();

    let during = env
        .jobs
        .while_stopped(|| Ok(env.scheduler.is_started()))
        .unwrap();

    assert!(!during);
    assert!(
        env.scheduler
            .statuses()
            .iter()
            .any(|(name, _)| name == "updates")
    );
    assert!(env.scheduler.is_started());
    assert!(!env.jobs.is_ready());
    assert_eq!(env.jobs.health(), Health::default());
    env.scheduler.stop(Duration::from_secs(1));
}

#[test]
fn a_job_still_running_after_the_grace_refuses_the_work_and_the_jobs_go_on() {
    let env = Env::new();
    env.jobs.ready.store(true, Ordering::Release);
    env.scheduler.clear();
    let (began, began_rx) = std::sync::mpsc::channel();
    let (release, release_rx) = std::sync::mpsc::channel::<()>();
    let (began, release_rx) = (Mutex::new(began), Mutex::new(release_rx));
    env.scheduler.add(
        "slow",
        Arc::new(move || {
            let _ = locked(&began).send(());
            let _ = locked(&release_rx).recv_timeout(Duration::from_secs(10));
            Ok(None)
        }),
        None,
        Some(Duration::ZERO),
    );
    env.scheduler.start();
    began_rx.recv_timeout(Duration::from_secs(5)).unwrap();

    let mut worked = false;
    let refused = env
        .jobs
        .while_stopped_within(Duration::from_millis(100), || {
            worked = true;
            Ok(())
        })
        .unwrap_err();

    assert!(!worked);
    assert!(matches!(&refused, Error::JobsRunning(jobs) if *jobs == ["slow"]));
    assert!(refused.to_string().contains("slow"));
    assert!(env.scheduler.is_started());
    assert!(env.jobs.is_ready());
    release.send(()).unwrap();
    assert!(env.scheduler.stop(Duration::from_secs(5)).is_empty());
}

/// A `.torrent` file holding `files` at the top level.
fn torrent_of(files: &[String]) -> Vec<u8> {
    let list: String = files
        .iter()
        .map(|name| format!("d6:lengthi100e4:pathl{}:{name}ee", name.len()))
        .collect();
    format!("d4:infod5:filesl{list}e4:name4:Show12:piece lengthi16384eee").into_bytes()
}

#[test]
fn a_batch_next_to_files_on_disk_is_counted_by_its_files_and_replaces_the_older_ones() {
    use kisetsu_services::addshow;
    use kisetsu_services::context::get_state;
    let Replacement {
        env,
        folder,
        disk,
        entry,
        feed_id,
        key,
        listed,
        _dir,
        ..
    } = batch_fixture();

    let searched = env.jobs.search_new_show(&entry, 0).unwrap();

    let offer = &searched.preview.feeds[0].batches[0];
    assert_eq!(offer.item_key, key);
    assert_eq!(
        (
            offer.files_known,
            offer.on_disk,
            offer.newer.len(),
            offer.to_download
        ),
        (true, 7, 5, 0)
    );
    assert_eq!(env.jobs.torrent_files_for(7)[&key], listed);

    let (found, files) = (env.jobs.found_for(7), env.jobs.torrent_files_for(7));
    let keys = vec![key];
    env.engine
        .call(move |ctx| addshow::confirm(ctx, &entry, feed_id, &keys, &found, &files, 0))
        .unwrap();
    let waiting = env
        .engine
        .read(|ctx| {
            Ok(ctx
                .conn
                .prepare("SELECT key FROM app_state WHERE key LIKE 'older_files:%'")?
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?)
        })
        .unwrap();
    assert_eq!(waiting.len(), 1, "{waiting:?}");
    let value = env
        .engine
        .read(|ctx| get_state(ctx.conn, &waiting[0], ""))
        .unwrap();
    for name in &disk[..5] {
        assert!(value.contains(name), "{value}");
    }
    // The files the batch holds too are listed only as the batch's own, never to delete.
    let files = value.split("\"batch_files\"").next().unwrap();
    assert!(!files.contains(&disk[5]), "{value}");

    env.jobs.ready.store(true, Ordering::Release);
    env.jobs.synced.store(true, Ordering::Release);
    env.jobs.settle().unwrap();
    assert!(folder.join(&disk[0]).exists());
    let hash = env.qbit().truth.keys().next().cloned().unwrap();
    env.qbit().finish(&hash);
    env.jobs.settle().unwrap();
    for (index, name) in disk.iter().enumerate() {
        assert_eq!(folder.join(name).exists(), index >= 5, "{name}");
    }
}

/// A show whose folder holds its twelve single-episode files, offered a batch with newer
/// versions of episodes 1 to 5. Torrent 1 is a finished one Kisetsu takes over, torrent 2 one
/// it leaves alone.
struct Replacement {
    env: Env,
    folder: std::path::PathBuf,
    disk: Vec<String>,
    entry: ListEntry,
    feed_id: i64,
    key: String,
    batch_url: &'static str,
    listed: Vec<String>,
    _dir: tempfile::TempDir,
}

fn replacement() -> Replacement {
    use kisetsu_services::downloads::MANAGED_TAG;
    let fixture = batch_fixture();
    let Replacement {
        env, folder, disk, ..
    } = &fixture;
    let save = folder.to_string_lossy().into_owned();
    env.qbit().seed(Seed {
        tags: [MANAGED_TAG.to_owned()].into(),
        ..Seed::new(disk[0].clone(), save.clone())
    });
    env.qbit().seed(Seed::new(disk[1].clone(), save));
    full_sync(env);
    fixture
}

fn batch_fixture() -> Replacement {
    use kisetsu_clients::anilist::MediaStatus;

    let env = Env::new();
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("Grand Blue");
    std::fs::create_dir(&folder).unwrap();
    let disk: Vec<String> = (1..=12)
        .map(|n| format!("[SubsPlease] Grand Blue - {n:02} (1080p) [A13D69{n:02}].mkv"))
        .collect();
    for name in &disk {
        std::fs::write(folder.join(name), "v1").unwrap();
    }
    let root = dir
        .path()
        .to_string_lossy()
        .replace(std::path::MAIN_SEPARATOR, "/");
    let base = format!("{root}/{{name}}");
    env.change_settings(move |settings| settings.base_dir = base);
    let feed_id = env.add_feed("Nyaa", NYAA);
    let batch_url = "https://nyaa.si/download/2179602.torrent";
    let batch = article(
        "[SubsPlease] Grand Blue (01-12) (1080p) [Batch]",
        Some(START),
        None,
        None,
        Some(batch_url),
    );
    let key = format!("{feed_id}:{}", batch.guid);
    env.feeds().searchable.insert(NYAA.to_owned(), vec![batch]);
    let listed: Vec<String> = (1..=12)
        .map(|n| {
            if n <= 5 {
                format!("[SubsPlease] Grand Blue - {n:02}v2 (1080p) [96D6C3{n:02}].mkv")
            } else {
                disk[n - 1].clone()
            }
        })
        .collect();
    env.remote
        .torrents
        .lock()
        .unwrap()
        .insert(batch_url.to_owned(), torrent_of(&listed));
    let entry = ListEntry {
        total_episodes: Some(12),
        status: MediaStatus::Finished,
        ..anilist_show(7, "Grand Blue")
    };
    Replacement {
        env,
        folder,
        disk,
        entry,
        feed_id,
        key,
        batch_url,
        listed,
        _dir: dir,
    }
}

impl Replacement {
    /// Searches, then adds the show from the batch.
    fn add(&self) {
        use kisetsu_services::addshow;

        self.env.jobs.search_new_show(&self.entry, 0).unwrap();
        let (entry, feed_id) = (self.entry.clone(), self.feed_id);
        let found = self.env.jobs.found_for(7);
        let files = self.env.jobs.torrent_files_for(7);
        let keys = vec![self.key.clone()];
        self.env
            .engine
            .call(move |ctx| addshow::confirm(ctx, &entry, feed_id, &keys, &found, &files, 0))
            .unwrap();
        self.env.jobs.ready.store(true, Ordering::Release);
        self.env.jobs.synced.store(true, Ordering::Release);
    }

    fn batch_hash(&self) -> String {
        let url = self.batch_url;
        self.env
            .qbit()
            .truth
            .values()
            .find(|torrent| url.ends_with(&torrent.name))
            .map(|torrent| torrent.hash.clone())
            .unwrap()
    }

    fn downloads(&self) -> Vec<Download> {
        self.env
            .engine
            .read(|ctx| Ok(Download::select(ctx.conn, "ORDER BY id", [])?))
            .unwrap()
    }

    fn wait(&self) -> String {
        use kisetsu_services::context::get_state;

        self.env
            .engine
            .read(|ctx| {
                let key: Option<String> = ctx
                    .conn
                    .prepare("SELECT key FROM app_state WHERE key LIKE 'older_files:%'")?
                    .query_map([], |row| row.get(0))?
                    .next()
                    .transpose()?;
                get_state(ctx.conn, &key.unwrap_or_default(), "")
            })
            .unwrap()
    }
}

#[test]
fn a_batch_at_full_progress_keeps_the_older_files_until_it_is_usable() {
    let r = batch_fixture();
    r.add();
    let batch = r.batch_hash();
    r.env.qbit().finish(&batch);
    for state in ["checkingUP", "moving", "missingFiles", "error"] {
        state.clone_into(&mut r.env.qbit().truth.get_mut(&batch).unwrap().state);
        r.env.jobs.settle().unwrap();
        assert!(r.folder.join(&r.disk[2]).exists(), "{state}");
        assert!(!r.wait().is_empty());
    }
    r.env.qbit().finish(&batch);
    r.env.jobs.settle().unwrap();
    assert!(!r.folder.join(&r.disk[2]).exists());
}

#[test]
fn a_batch_replaces_a_taken_over_torrent_and_deletes_loose_older_files_but_not_held_ones() {
    use kisetsu_db::schema::DownloadState;

    let r = replacement();
    r.add();

    let downloads = r.downloads();
    let adopted = downloads.iter().find(|dl| dl.adopted).unwrap();
    let replacement = downloads
        .iter()
        .find(|dl| dl.supersedes_id.is_some())
        .unwrap();
    assert_eq!(replacement.supersedes_id, adopted.id);
    assert_eq!(adopted.state, DownloadState::Done);
    // The taken over torrent's file is the replacement's to deal with, not a loose file.
    let wait = r.wait();
    assert!(!wait.contains(&r.disk[0]), "{wait}");
    for name in &r.disk[1..5] {
        assert!(wait.contains(name), "{wait}");
    }

    r.env.jobs.settle().unwrap();
    assert!(
        r.env
            .qbit()
            .truth
            .contains_key(&adopted.info_hash.clone().unwrap())
    );
    let batch = r.batch_hash();
    r.env.qbit().finish(&batch);
    r.env.jobs.settle().unwrap();

    let old_hash = adopted.info_hash.clone().unwrap();
    assert!(r.env.qbit().deleted_with_files.contains(&old_hash));
    assert!(
        r.downloads()
            .iter()
            .any(|dl| dl.id == adopted.id && dl.state == DownloadState::Superseded)
    );
    // Loose files of episodes 3 to 5 are deleted; the one a torrent in qBittorrent holds stays,
    // as do the files the batch holds too.
    for (index, name) in r.disk.iter().enumerate() {
        let gone = (2..5).contains(&index);
        assert_eq!(r.folder.join(name).exists(), !gone, "{name}");
    }
}

#[test]
fn a_finished_replacement_keeps_the_previous_torrent_of_another_episode() {
    use kisetsu_db::schema::{DownloadState, Episode};
    use kisetsu_domain::enums::EpisodeStatus;

    let r = replacement();
    r.add();
    let old = r.downloads().into_iter().find(|dl| dl.adopted).unwrap();
    let old_id = old.id;
    let old_hash = old.info_hash.clone().unwrap();
    let other = r
        .env
        .engine
        .call(move |ctx| {
            let mut other = Episode::find(ctx.conn, "WHERE number = 6", [])?.unwrap();
            other.id = None;
            other.number = 13;
            other.current_download_id = None;
            other.status = EpisodeStatus::Completed;
            other.id = Some(other.insert(ctx.conn)?);
            let mut shared = old;
            shared.id = None;
            shared.episode_id = other.id.unwrap();
            shared.batch = true;
            other.current_download_id = Some(shared.insert(ctx.conn)?);
            other.update(ctx.conn)?;
            Ok(other.current_download_id)
        })
        .unwrap();

    let batch = r.batch_hash();
    r.env.qbit().finish(&batch);
    r.env.jobs.settle().unwrap();
    assert!(r.env.qbit().truth.contains_key(&old_hash));
    assert!(!r.env.qbit().deleted_with_files.contains(&old_hash));
    let downloads = r.downloads();
    assert!(
        downloads
            .iter()
            .any(|dl| dl.id == other && dl.state == DownloadState::Done)
    );
    assert!(
        downloads
            .iter()
            .any(|dl| dl.id == old_id && dl.state == DownloadState::Superseded)
    );
    assert_eq!(r.env.statuses(7)[&1], "COMPLETED");
    assert_eq!(r.env.statuses(7)[&13], "COMPLETED");
}

#[test]
fn a_replacement_that_gives_up_leaves_the_files_of_the_batch_in_place() {
    use kisetsu_db::schema::DownloadState;

    let r = replacement();
    r.add();
    r.env.jobs.settle().unwrap();
    let old_hash = r
        .downloads()
        .iter()
        .find(|dl| dl.adopted)
        .and_then(|dl| dl.info_hash.clone())
        .unwrap();

    r.env.advance(SignedDuration::from_hours(49));
    r.env.jobs.settle().unwrap();

    assert!(r.env.qbit().deleted_with_files.is_empty());
    assert!(r.env.qbit().truth.contains_key(&old_hash));
    assert!(
        r.downloads()
            .iter()
            .any(|dl| dl.supersedes_id.is_some() && dl.state == DownloadState::Canceled)
    );
    for name in &r.disk {
        assert!(r.folder.join(name).exists(), "{name}");
    }
}

#[test]
fn same_version_quality_upgrade_is_opt_in_and_keeps_old_until_finished() {
    let env = Env::new();
    airing(&env, 1);
    env.add_feed("Top", TOP);
    env.engine
        .call(|ctx| {
            ctx.conn
                .execute("UPDATE settings SET min_resolution=720", [])?;
            Ok(())
        })
        .unwrap();
    post(&env, TOP, &title(1).replace("1080p", "720p"), START);
    env.jobs.startup().unwrap();
    env.jobs.grab().unwrap();
    let old = env.qbit().truth.keys().next().unwrap().clone();
    env.qbit().finish(&old);
    env.jobs.settle().unwrap();
    env.engine
        .call(|ctx| {
            ctx.conn
                .execute("UPDATE settings SET min_resolution=1080", [])?;
            Ok(())
        })
        .unwrap();
    post(&env, TOP, &title(1), START);
    env.jobs.refresh(ReadMode::Manual).unwrap();
    env.jobs.grab().unwrap();
    assert_eq!(env.qbit().truth.len(), 1);
    env.engine
        .call(|ctx| set_state(ctx.conn, "quality_upgrades", "1"))
        .unwrap();
    env.jobs.grab().unwrap();
    assert_eq!(env.qbit().truth.len(), 2);
    let new = env
        .qbit()
        .truth
        .keys()
        .find(|hash| **hash != old)
        .unwrap()
        .clone();
    assert!(env.qbit().truth.contains_key(&old));
    env.qbit().finish(&new);
    env.jobs.settle().unwrap();
    env.jobs.grab().unwrap();
    assert_eq!(env.qbit().truth.len(), 1);
    assert!(env.qbit().truth.contains_key(&new));
}

/// Two seasons of a show whose first episodes both follow one torrent, as from a batch of both.
fn two_shows_on_one_torrent(env: &Env, state: &'static str) -> String {
    let torrent = env.qbit().seed(Seed {
        finished: state == "DONE",
        ..Seed::new("[Grp] Show S1+S2 [Batch]", "/anime/Show")
    });
    let hash = torrent.hash.clone();
    env.engine
        .call(move |ctx| {
            for id in 1..=2 {
                let show = kisetsu_services::shows::show_from_entry(
                    &anilist_show(id, &format!("Show {id}")),
                    false,
                )
                .insert(ctx.conn)?;
                ctx.conn.execute(
                    "INSERT INTO episodes(id, show_id, number, air_at, schedule_state, status, attempts)
                     VALUES (?1, ?1, 1, '2026-09-25 00:00:00', 'AIRED', 'WANTED', 0)",
                    [show],
                )?;
                let columns = "episode_id, title, version, batch, info_hash, state, attempts, \
                     adopted, created_at, updated_at";
                ctx.conn.execute(
                    &format!(
                        "INSERT INTO downloads({columns}) VALUES (?1, 'Batch', 1, 1, ?2, ?3, 1, 0, \
                         '2026-09-26 00:00:00', '2026-09-26 00:00:00')"
                    ),
                    (show, &hash, state),
                )?;
                ctx.conn.execute(
                    "UPDATE episodes SET current_download_id = ?1 WHERE id = ?2",
                    (ctx.conn.last_insert_rowid(), show),
                )?;
            }
            Ok(())
        })
        .unwrap();
    full_sync(env);
    torrent.hash
}

fn delete_with_files(env: &Env, anilist_id: i64) {
    use kisetsu_services::shows::{Delete, delete_show};

    let mut show = env.show(anilist_id);
    env.engine
        .call(move |ctx| {
            let options = Delete {
                dismiss: true,
                delete_torrents: true,
                delete_files: true,
                hashes: None,
            };
            delete_show(ctx, &mut show, "Show deleted by user.", options)
        })
        .unwrap();
}

#[test]
fn deleting_a_show_keeps_a_torrent_another_show_uses_until_that_one_goes_too() {
    for state in ["DONE", "DOWNLOADING"] {
        let env = Env::new();
        let hash = two_shows_on_one_torrent(&env, state);
        delete_with_files(&env, 1);
        assert!(env.qbit().truth.contains_key(&hash), "{state}");
        assert!(env.qbit().deleted_with_files.is_empty(), "{state}");
        delete_with_files(&env, 2);
        assert!(!env.qbit().truth.contains_key(&hash), "{state}");
        assert_eq!(env.qbit().deleted_with_files.last(), Some(&hash), "{state}");
    }
}

#[test]
fn deleting_a_show_keeps_files_a_torrent_that_stays_also_has() {
    let env = Env::new();
    let batch = two_shows_on_one_torrent(&env, "DONE");
    let single = env
        .qbit()
        .seed(Seed::new("02.mkv", "/anime/Show/[Grp] Show S1+S2 [Batch]"));
    env.qbit().file_names.insert(
        batch.clone(),
        vec!["[Grp] Show S1+S2 [Batch]/02.mkv".to_owned()],
    );
    env.engine
        .call(|ctx| {
            ctx.conn
                .execute("DELETE FROM downloads WHERE episode_id = 2", [])?;
            Ok(())
        })
        .unwrap();
    delete_with_files(&env, 1);
    assert!(!env.qbit().truth.contains_key(&batch));
    assert!(env.qbit().truth.contains_key(&single.hash));
    assert!(env.qbit().deleted_with_files.is_empty());
}

#[test]
fn pause_all_also_stops_a_corrected_release_for_a_completed_show() {
    use kisetsu_services::shows;

    let env = Env::new();
    env.anilist().shows.push(ListEntry {
        total_episodes: Some(1),
        status: kisetsu_clients::anilist::MediaStatus::Finished,
        ..anilist_show(1, "Sousou no Frieren")
    });
    env.anilist().set_schedule(1, START, 1, DAY * 7);
    env.add_feed("Top", TOP);
    post(&env, TOP, &title(1), START);
    env.jobs.startup().unwrap();
    env.jobs.grab().unwrap();
    let hash = env.qbit().truth.keys().next().unwrap().clone();
    env.qbit().finish(&hash);
    env.jobs.settle().unwrap();
    env.jobs.sync_anilist(false).unwrap();
    assert!(env.show(1).completed);

    env.engine.call(shows::pause_all).unwrap();
    post(&env, TOP, &title(1).replace("01", "01v2"), START);
    env.jobs.refresh(ReadMode::Manual).unwrap();
    env.jobs.grab().unwrap();
    assert_eq!(env.qbit().truth.len(), 1);

    // An add already waiting for its retry waits for Resume All as well.
    env.engine.call(shows::resume_all).unwrap();
    env.qbit().reject_adds = Some(QbitError::Unavailable("offline".to_owned()));
    env.jobs.grab().unwrap();
    env.engine.call(shows::pause_all).unwrap();
    env.qbit().reject_adds = None;
    env.advance(SignedDuration::from_mins(2));
    env.jobs.settle().unwrap();
    assert_eq!(env.qbit().truth.len(), 1);

    env.engine.call(shows::resume_all).unwrap();
    env.jobs.settle().unwrap();
    assert_eq!(env.qbit().truth.len(), 2);
}

#[test]
fn a_completed_show_reopened_while_all_are_paused_waits_with_them() {
    use kisetsu_db::schema::PausedBy;
    use kisetsu_services::shows;

    let env = Env::new();
    airing(&env, 1);
    env.jobs.sync_anilist(false).unwrap();
    let mut show = env.show(1);
    show.completed = true;
    env.engine
        .call(move |ctx| {
            show.update(ctx.conn)?;
            shows::pause_all(ctx)
        })
        .unwrap();
    env.jobs.sync_anilist(false).unwrap();
    let show = env.show(1);
    assert!(!show.completed);
    assert_eq!((show.paused, show.paused_by), (true, Some(PausedBy::All)));
    env.engine.call(shows::resume_all).unwrap();
    assert!(!env.show(1).paused);
}

#[test]
fn a_resumed_show_is_searched_for_what_left_the_feeds_while_it_was_paused() {
    use kisetsu_db::schema::PausedBy;
    use kisetsu_services::shows;

    let env = Env::new();
    let first = airing(&env, 3);
    env.add_feed("Nyaa", NYAA);
    full_sync(&env);
    env.jobs.sync_anilist(false).unwrap();
    env.jobs.ready.store(true, Ordering::Release);
    // Nothing is out yet, so the same search is not due again for a while.
    env.feeds().searchable.insert(NYAA.to_owned(), Vec::new());
    env.jobs.backfill().unwrap();
    let mut show = env.show(1);
    env.engine
        .call(move |ctx| shows::pause(ctx, &mut show, PausedBy::User))
        .unwrap();
    env.advance(SignedDuration::from_hours(5));
    let lost = article(&title(2), Some(at(first, DAY * 7)), None, None, None);
    env.feeds().searchable.insert(NYAA.to_owned(), vec![lost]);

    let mut show = env.show(1);
    let id = show.id.unwrap();
    env.engine
        .call(move |ctx| shows::resume(ctx, &mut show))
        .unwrap();
    env.forget_pokes();
    env.jobs.catch_up(&[id]);
    for name in ["grab", "refresh_feeds", "backfill"] {
        assert_eq!(env.due_in(name), Some(Duration::ZERO), "{name}");
    }
    env.jobs.backfill().unwrap();
    env.jobs.grab().unwrap();
    assert_eq!(env.statuses(1)[&2], "DOWNLOADING");
}

/// A two-episode season AniList calls finished, its first episode aired a week before its second
/// one and downloaded; the season's second aired just now.
fn finished_season(env: &Env) {
    env.anilist().shows.push(ListEntry {
        total_episodes: Some(2),
        status: kisetsu_clients::anilist::MediaStatus::Finished,
        ..anilist_show(1, "Sousou no Frieren")
    });
    env.anilist()
        .set_schedule(1, at(START, -(DAY * 7)), 2, DAY * 7);
    env.add_feed("Nyaa", NYAA);
    post(env, NYAA, &title(1), at(START, -(DAY * 7)));
    env.jobs.startup().unwrap();
    env.jobs.grab().unwrap();
    let hash = env.qbit().truth.keys().next().unwrap().clone();
    env.qbit().finish(&hash);
    env.jobs.settle().unwrap();
    assert_eq!(env.statuses(1)[&1], "COMPLETED");
}

#[test]
fn an_episode_missed_at_the_end_of_a_season_is_still_taken_when_it_turns_up() {
    let env = Env::new();
    finished_season(&env);
    env.advance(DAY * 15);
    env.jobs.refresh(ReadMode::Manual).unwrap();
    env.jobs.grab().unwrap();
    env.jobs.sync_anilist(false).unwrap();
    assert_eq!(env.statuses(1)[&2], "MISSED");
    assert!(env.show(1).completed);

    post(&env, NYAA, &title(2), at(START, DAY * 15));
    env.jobs.refresh(ReadMode::Manual).unwrap();
    env.jobs.grab().unwrap();
    assert_eq!(env.statuses(1)[&2], "DOWNLOADING");
    assert!(!env.show(1).completed);
    let hashes: Vec<String> = env.qbit().truth.keys().cloned().collect();
    for hash in hashes {
        env.qbit().finish(&hash);
    }
    env.jobs.settle().unwrap();
    assert!(env.show(1).completed);
}

#[test]
fn a_finale_downloaded_early_completes_its_show_once_it_airs() {
    let env = Env::new();
    finished_season(&env);
    env.engine
        .call(|ctx| {
            ctx.conn.execute_batch(
                "UPDATE shows SET anilist_status = 'RELEASING', next_airing_episode = NULL;
                 UPDATE episodes SET status = 'COMPLETED', air_at = '2099-01-01 00:00:00.000000' \
                 WHERE number = 2;",
            )?;
            Ok(())
        })
        .unwrap();
    env.jobs.settle().unwrap();
    assert!(!env.show(1).completed);
    // Only the clock moved: no download changes.
    env.engine
        .call(|ctx| {
            let aired = kisetsu_db::storage::format_timestamp(ctx.now);
            ctx.conn
                .execute("UPDATE episodes SET air_at = ? WHERE number = 2", [aired])?;
            Ok(())
        })
        .unwrap();
    env.jobs.settle().unwrap();
    assert!(env.show(1).completed);
}

#[test]
fn a_finale_with_no_air_time_is_searched_for() {
    let env = Env::new();
    finished_season(&env);
    let missing = || {
        env.engine
            .call(|ctx| {
                ctx.conn
                    .execute("UPDATE episodes SET air_at = NULL WHERE number = 2", [])?;
                backfill::missing_episodes(ctx, 1, false)
            })
            .unwrap()
            .len()
    };
    assert_eq!(missing(), 1);
}

#[test]
fn resuming_the_last_show_by_itself_ends_pause_all() {
    use kisetsu_services::shows;

    let env = Env::new();
    airing(&env, 1);
    env.jobs.sync_anilist(false).unwrap();
    env.engine.call(shows::pause_all).unwrap();
    assert!(env.engine.read(|ctx| shows::all_paused(ctx)).unwrap());
    let mut show = env.show(1);
    env.engine
        .call(move |ctx| shows::resume(ctx, &mut show))
        .unwrap();
    assert!(!env.engine.read(|ctx| shows::all_paused(ctx)).unwrap());
}

#[test]
fn removing_a_failed_torrent_while_its_replacement_downloads_keeps_the_episode_downloading() {
    let env = Env::new();
    let old = downloading(&env);
    {
        let mut qbit = env.qbit();
        let torrent = qbit.truth.get_mut(&old).unwrap();
        torrent.state = "error".to_owned();
        torrent.progress = 0.5;
    }
    env.jobs.settle().unwrap();
    assert_eq!(env.statuses(1)[&1], "FAILED");
    post(&env, TOP, &title(1).replace("01", "01v2"), START);
    env.jobs.refresh(ReadMode::Manual).unwrap();
    env.jobs.grab().unwrap();
    env.jobs.settle().unwrap();
    assert_eq!(env.statuses(1)[&1], "DOWNLOADING");
    assert_eq!(env.qbit().truth.len(), 2);
    env.qbit().remove(&old);
    for _ in 0..3 {
        env.jobs.settle().unwrap();
    }
    assert_eq!(env.statuses(1)[&1], "DOWNLOADING");
    let new = env.qbit().truth.keys().next().unwrap().clone();
    env.qbit().finish(&new);
    env.jobs.settle().unwrap();
    assert_eq!(env.statuses(1)[&1], "COMPLETED");
}

#[test]
fn an_add_canceled_by_a_pause_does_not_hold_the_episode_back_after_resuming() {
    use kisetsu_services::shows;

    let env = Env::new();
    airing(&env, 1);
    env.add_feed("Top", TOP);
    post(&env, TOP, &title(1), START);
    env.jobs.startup().unwrap();
    env.qbit().reject_adds = Some(QbitError::Unavailable("busy".to_owned()));
    env.jobs.grab().unwrap();
    env.qbit().reject_adds = None;
    let mut show = env.show(1);
    env.engine
        .call(move |ctx| {
            shows::pause(ctx, &mut show, kisetsu_db::schema::PausedBy::User)?;
            shows::resume(ctx, &mut show)
        })
        .unwrap();
    env.jobs.grab().unwrap();
    assert_eq!(env.statuses(1)[&1], "DOWNLOADING");
}

/// Searches for a finished two-episode show with every show paused, then adds it with the
/// release `name` ticked.
fn add_while_paused(
    env: &Env,
    name: &str,
) -> crate::error::Result<kisetsu_services::addshow::Confirmed> {
    use kisetsu_services::{addshow, shows};

    let feed_id = env.add_feed("Nyaa", NYAA);
    let release = article(name, Some(START), None, None, None);
    let keys = vec![format!("{feed_id}:{}", release.guid)];
    env.feeds()
        .searchable
        .insert(NYAA.to_owned(), vec![release]);
    env.jobs.startup().unwrap();
    env.engine.call(shows::pause_all).unwrap();
    let entry = ListEntry {
        total_episodes: Some(2),
        status: kisetsu_clients::anilist::MediaStatus::Finished,
        ..anilist_show(7, "Sousou no Frieren")
    };
    env.jobs.search_new_show(&entry, 0).unwrap();
    let (found, files) = (env.jobs.found_for(7), env.jobs.torrent_files_for(7));
    env.engine
        .call(move |ctx| addshow::confirm(ctx, &entry, feed_id, &keys, &found, &files, 0))
}

#[test]
fn a_batch_is_not_dropped_when_its_show_is_added_while_everything_is_paused() {
    let env = Env::new();
    let refused = add_while_paused(&env, "[Grp] Sousou no Frieren (01-02) (1080p) [Batch]");
    assert!(refused.unwrap_err().to_string().contains("paused"));
    let followed = env
        .engine
        .read(|ctx| Ok(Show::select(ctx.conn, "", [])?.len()))
        .unwrap();
    assert_eq!(followed, 0);
}

#[test]
fn a_release_ticked_while_everything_is_paused_downloads_after_resuming() {
    use kisetsu_services::shows;

    let env = Env::new();
    let added = add_while_paused(&env, &title(1)).unwrap();
    assert_eq!(added.started, 0);
    assert!(added.errors.iter().any(|error| error.contains("paused")));
    env.engine.call(shows::resume_all).unwrap();
    env.jobs.grab().unwrap();
    assert_eq!(env.statuses(7)[&1], "DOWNLOADING");
}
