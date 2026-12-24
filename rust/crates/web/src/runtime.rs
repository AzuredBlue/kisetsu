//! What a request handler reaches the engine through.

use std::collections::BTreeMap;
use std::io;
use std::sync::Arc;
use std::time::Duration;

use kisetsu_clients::push::Pusher;
use kisetsu_clients::qbittorrent::{Qbit, QbitClient, QbitError};
use kisetsu_clients::traffic;
use kisetsu_engine::jobs::Jobs;
use kisetsu_engine::remote::Remote;
use kisetsu_engine::runner::Engine;
use kisetsu_engine::scheduler::Scheduler;

use kisetsu_services::context::get_state;

use crate::logs::LogRing;

/// The state row that holds the choice: `on` or `off`.
pub(crate) const TRAY_KEY: &str = "tray_icon";

/// Jobs whose runs the UI shows.
const VISIBLE_JOBS: [&str; 5] = [
    "startup",
    "refresh_feeds",
    "hunt",
    "sync_anilist",
    "backfill",
];
/// How soon at most the UI is told that the request counts changed.
const REQUESTS_PUBLISH: Duration = Duration::from_secs(2);

/// Logs in once with these credentials and reports qBittorrent's versions and its default save
/// folder: `(host, username, password)`.
pub type Probe =
    Box<dyn Fn(&str, &str, &str) -> Result<BTreeMap<String, String>, QbitError> + Send + Sync>;

/// The notification-area icon, as far as the web layer may ask about it.
pub trait TrayControl: Send + Sync {
    /// Whether this run can show an icon at all.
    fn available(&self) -> bool;
    /// Shows or removes the icon.
    fn set_visible(&self, visible: bool);
}

/// The control of a run that has no icon.
struct NoTray;

impl TrayControl for NoTray {
    fn available(&self) -> bool {
        false
    }

    fn set_visible(&self, _visible: bool) {}
}

/// Starting with Windows, as far as the web layer may ask about it.
pub trait AutostartControl: Send + Sync {
    /// Whether this run can be started at login at all.
    fn available(&self) -> bool;
    fn enabled(&self) -> io::Result<bool>;
    fn set(&self, enabled: bool) -> io::Result<()>;
}

/// The control of a run that cannot be started at login.
struct NoAutostart;

impl AutostartControl for NoAutostart {
    fn available(&self) -> bool {
        false
    }

    fn enabled(&self) -> io::Result<bool> {
        Ok(false)
    }

    fn set(&self, _enabled: bool) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

/// A newer release, as far as the web layer may ask about it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UpdateStatus {
    /// The newest release's version, when it is later than this one.
    pub latest: Option<String>,
    /// That release's page.
    pub page: Option<String>,
    /// Why it cannot be installed from the app, when it cannot.
    pub blocked: Option<String>,
    /// The commit this copy was built from, when it updates from its git checkout.
    pub commit: Option<String>,
    /// Whether newer commits are being pulled and built.
    pub updating: bool,
    /// Why the last update from the checkout failed.
    pub error: Option<String>,
}

/// Finding and installing newer releases.
pub trait UpdateControl: Send + Sync {
    fn status(&self) -> UpdateStatus;
    /// Downloads and checks the newer release, or starts building the newest commits, then
    /// restarts into it; the message says why not.
    fn install(&self) -> Result<(), String>;
}

/// The control of a run that does not update itself: a build outside a checkout, or a sandbox.
struct NoUpdates;

impl UpdateControl for NoUpdates {
    fn status(&self) -> UpdateStatus {
        UpdateStatus::default()
    }

    fn install(&self) -> Result<(), String> {
        Err("This copy of Kisetsu does not update itself.".to_owned())
    }
}

/// Everything the handlers talk to.
pub struct Runtime {
    pub engine: Arc<Engine>,
    pub scheduler: Scheduler,
    pub jobs: Arc<Jobs>,
    pub remote: Arc<dyn Remote>,
    pub logs: Arc<LogRing>,
    pub sandbox: bool,
    pub probe: Probe,
    /// Sends notifications to the service the user chose.
    pub push: Arc<Pusher>,
    pub tray: Arc<dyn TrayControl>,
    pub autostart: Arc<dyn AutostartControl>,
    pub updates: Arc<dyn UpdateControl>,
}

impl Runtime {
    /// A runtime whose connection test asks the real qBittorrent. It tells the UI, through the
    /// engine's change bus, when a log line is written, when a job it shows starts or ends and, in
    /// a sandbox, that the request counts moved.
    pub fn new(
        engine: Arc<Engine>,
        scheduler: Scheduler,
        jobs: Arc<Jobs>,
        remote: Arc<dyn Remote>,
        logs: Arc<LogRing>,
        sandbox: bool,
    ) -> Self {
        let bus = engine.bus().clone();
        {
            let bus = bus.clone();
            scheduler.on_change(move |name, _| {
                if VISIBLE_JOBS.contains(&name) {
                    bus.publish(["status"]);
                }
            });
        }
        {
            let bus = bus.clone();
            logs.on_line(move || bus.publish(["logs"]));
        }
        // They change with every request, so the UI hears of it every few seconds.
        if sandbox {
            traffic::set_listener(Some(Arc::new(move || {
                bus.publish_after("requests", REQUESTS_PUBLISH);
            })));
        }
        Self {
            engine,
            scheduler,
            jobs,
            remote,
            logs,
            sandbox,
            probe: Box::new(probe_qbit),
            push: Arc::new(Pusher::new(Box::new(|| {}))),
            tray: Arc::new(NoTray),
            autostart: Arc::new(NoAutostart),
            updates: Arc::new(NoUpdates),
        }
    }
}

impl Runtime {
    /// Names what the UI has been told of so far: it is the same until the next change, and never
    /// that of another run.
    pub fn state(&self) -> String {
        format!("{}-{}", self.logs.run(), self.engine.bus().rev())
    }

    /// Whether the user wants the icon: yes unless they turned it off.
    pub fn tray_wanted(&self) -> Result<bool, kisetsu_engine::Error> {
        let stored = self
            .engine
            .read(|ctx| get_state(ctx.conn, TRAY_KEY, "on"))?;
        Ok(stored != "off")
    }
}

fn probe_qbit(
    host: &str,
    username: &str,
    password: &str,
) -> Result<BTreeMap<String, String>, QbitError> {
    let mut client = QbitClient::new(host, username, password);
    let outcome = (|| {
        let versions = client.versions()?;
        let mut found = BTreeMap::from([
            ("app_version".to_owned(), versions.app_version),
            ("api_version".to_owned(), versions.api_version),
        ]);
        // The folder only fills in a suggestion, so a connection that answers is not failed over it.
        if let Ok(folder) = client.default_save_path() {
            found.insert("default_save_path".to_owned(), folder);
        }
        Ok(found)
    })();
    client.close();
    outcome
}

impl Drop for Runtime {
    fn drop(&mut self) {
        if self.sandbox {
            traffic::set_listener(None);
        }
    }
}
