//! Whether Kisetsu starts when the user logs in to Windows.

use std::io;

use serde_json::{Value, json};

use super::{checked, ok};
use crate::app::Call;
use crate::check::{Problems, Reader};
use crate::error::{ApiError, ApiResult};
use crate::runtime::Runtime;

fn refused(error: &io::Error) -> ApiError {
    ApiError::Conflict(format!("Cannot change Start with Windows: {error}"))
}

/// The choice as the UI shows it: whether it is on, and whether this run can change it.
fn view(runtime: &Runtime) -> Result<Value, ApiError> {
    let autostart = &runtime.autostart;
    let enabled = autostart.enabled().map_err(|error| refused(&error))?;
    Ok(json!({"enabled": enabled, "available": autostart.available()}))
}

/// Applies the choice. Windows holds it, so nothing is stored.
fn apply(runtime: &Runtime, enabled: bool) -> Result<Value, ApiError> {
    if !runtime.autostart.available() {
        return Err(ApiError::Conflict(
            "Starting with Windows is not available in this run.".to_owned(),
        ));
    }
    runtime
        .autostart
        .set(enabled)
        .map_err(|error| refused(&error))?;
    runtime.engine.bus().publish(["autostart"]);
    view(runtime)
}

pub(super) fn get(call: &mut Call<'_, '_>) -> ApiResult {
    ok(&view(call.runtime())?)
}

pub(super) fn set(call: &mut Call<'_, '_>) -> ApiResult {
    let mut problems = Problems::default();
    let body = call.object(&mut problems);
    let mut enabled = None;
    if let Some(body) = &body {
        let mut reader = Reader::new(&mut problems, "body");
        enabled = reader.required_flag(body, "enabled");
        reader.forbid_others(body, &["enabled"]);
    }
    checked(problems)?;
    ok(&apply(call.runtime(), enabled.unwrap_or_default())?)
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use jiff::Timestamp;
    use kisetsu_engine::jobs::Jobs;
    use kisetsu_engine::remote::{Remote, WebRemote};
    use kisetsu_engine::runner::{Engine, Parts};
    use kisetsu_engine::scheduler::Scheduler;
    use kisetsu_services::fakes::{FakeClock, FakeQbit};
    use serde_json::json;

    use super::{apply, view};
    use crate::error::ApiError;
    use crate::logs::LogRing;
    use crate::runtime::{AutostartControl, Runtime};

    /// A login entry kept in memory; a `broken` one refuses to be written.
    struct FakeAutostart {
        available: bool,
        broken: bool,
        enabled: AtomicBool,
    }

    impl AutostartControl for FakeAutostart {
        fn available(&self) -> bool {
            self.available
        }

        fn enabled(&self) -> io::Result<bool> {
            Ok(self.enabled.load(Ordering::SeqCst))
        }

        fn set(&self, enabled: bool) -> io::Result<()> {
            if self.broken {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            self.enabled.store(enabled, Ordering::SeqCst);
            Ok(())
        }
    }

    fn runtime(
        folder: &std::path::Path,
        available: bool,
        broken: bool,
    ) -> (Runtime, Arc<FakeAutostart>) {
        let engine = Arc::new(
            Engine::start(
                &folder.join("kisetsu.db"),
                Parts::new(Box::new(|_| {
                    Box::new(FakeQbit::new(FakeClock::new(Timestamp::UNIX_EPOCH)))
                })),
            )
            .unwrap(),
        );
        let scheduler = Scheduler::default();
        let remote: Arc<dyn Remote> =
            Arc::new(WebRemote::new(folder.join("kisetsu.db.userlist.json")));
        let jobs = Jobs::new(Arc::clone(&engine), scheduler.clone(), Arc::clone(&remote));
        let mut runtime = Runtime::new(
            engine,
            scheduler,
            jobs,
            remote,
            Arc::new(LogRing::new()),
            false,
        );
        let autostart = Arc::new(FakeAutostart {
            available,
            broken,
            enabled: AtomicBool::new(false),
        });
        runtime.autostart = Arc::clone(&autostart) as Arc<dyn AutostartControl>;
        (runtime, autostart)
    }

    #[test]
    fn the_choice_is_applied_and_reported() {
        let folder = tempfile::tempdir().unwrap();
        let (runtime, autostart) = runtime(folder.path(), true, false);
        assert_eq!(
            view(&runtime).unwrap(),
            json!({"enabled": false, "available": true})
        );
        assert_eq!(
            apply(&runtime, true).unwrap(),
            json!({"enabled": true, "available": true})
        );
        assert!(autostart.enabled.load(Ordering::SeqCst));
        assert_eq!(
            apply(&runtime, false).unwrap(),
            json!({"enabled": false, "available": true})
        );
        runtime.engine.close();
    }

    #[test]
    fn a_run_that_cannot_start_at_login_refuses_the_change() {
        let folder = tempfile::tempdir().unwrap();
        let (runtime, autostart) = runtime(folder.path(), false, false);
        assert_eq!(
            view(&runtime).unwrap(),
            json!({"enabled": false, "available": false})
        );
        assert!(matches!(apply(&runtime, true), Err(ApiError::Conflict(_))));
        assert!(!autostart.enabled.load(Ordering::SeqCst));
        runtime.engine.close();
    }

    #[test]
    fn a_refused_write_is_told_to_the_user() {
        let folder = tempfile::tempdir().unwrap();
        let (runtime, _) = runtime(folder.path(), true, true);
        assert!(matches!(apply(&runtime, true), Err(ApiError::Conflict(_))));
        runtime.engine.close();
    }
}
