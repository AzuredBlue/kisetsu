//! Updating a build of one's own from its git checkout: on the user's word the branch's new
//! commits are pulled and built, and the app restarts into them. Nothing is looked for before that.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::{env, fs, io, thread};

use kisetsu_engine::bus::ChangeBus;
use kisetsu_web::{UpdateControl, UpdateStatus};
use tracing::{info, warn};

use crate::update::{clear_leftovers, staging_path};

/// The commit this program was built from; none for a build outside a checkout.
const COMMIT: Option<&str> = option_env!("KISETSU_COMMIT");
/// How much of a failed command's output is logged.
const LOGGED_LINES: usize = 40;

#[derive(Default)]
struct Progress {
    updating: bool,
    /// Why the last update stopped.
    error: Option<String>,
    staged: Option<PathBuf>,
}

struct State {
    commit: &'static str,
    root: PathBuf,
    program: PathBuf,
    progress: Mutex<Progress>,
    stop: Sender<()>,
    bus: ChangeBus,
}

/// The checkout this program was built in.
#[derive(Clone)]
pub struct Checkout(Arc<State>);

impl Checkout {
    /// `None` when the program was not built in a checkout, or the checkout is gone. `stop` ends
    /// the run, after which [`Checkout::staged`] says whether to restart into a new program.
    pub fn for_this_build(stop: Sender<()>, bus: ChangeBus) -> Option<Self> {
        let commit = COMMIT?;
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).ancestors().nth(3)?;
        if !root.join(".git").exists() {
            return None;
        }
        let program = env::current_exe().ok()?;
        clear_leftovers(&program);
        Some(Self(Arc::new(State {
            commit,
            root: root.to_path_buf(),
            program,
            progress: Mutex::default(),
            stop,
            bus,
        })))
    }

    /// The built program to restart into, once an update stopped the run.
    pub fn staged(&self) -> Option<PathBuf> {
        self.0.progress().staged.clone()
    }
}

impl UpdateControl for Checkout {
    fn status(&self) -> UpdateStatus {
        let progress = self.0.progress();
        UpdateStatus {
            commit: Some(self.0.commit.to_owned()),
            updating: progress.updating,
            error: progress.error.clone(),
            ..UpdateStatus::default()
        }
    }

    /// Starts the update and returns: a build can take minutes.
    fn install(&self) -> Result<(), String> {
        {
            let mut progress = self.0.progress();
            if progress.updating {
                return Err("The update is already being built.".to_owned());
            }
            progress.updating = true;
            progress.error = None;
        }
        let state = Arc::clone(&self.0);
        let started = thread::Builder::new()
            .name("update".to_owned())
            .spawn(move || state.run());
        if let Err(error) = started {
            self.0.progress().updating = false;
            return Err(format!("The update could not be started: {error}"));
        }
        self.0.bus.publish(["update"]);
        Ok(())
    }
}

impl State {
    fn progress(&self) -> MutexGuard<'_, Progress> {
        self.progress.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn run(&self) {
        match self.build_latest() {
            Ok(Some(staged)) => {
                info!("The new version is built; restarting into it.");
                self.progress().staged = Some(staged);
                let _ = self.stop.send(());
                return;
            }
            Ok(None) => {
                info!("Kisetsu is already on the latest commit.");
                self.progress().updating = false;
            }
            Err(error) => {
                let mut progress = self.progress();
                progress.updating = false;
                progress.error = Some(error);
            }
        }
        self.bus.publish(["update"]);
    }

    /// Pulls and builds; `None` when this program is of the latest commit already.
    fn build_latest(&self) -> Result<Option<PathBuf>, String> {
        info!("Pulling the latest commits.");
        self.git(&["pull", "--ff-only"])?;
        let head = self.git(&["rev-parse", "HEAD"])?;
        let head = head.trim();
        if head == self.commit {
            return Ok(None);
        }
        info!("Building commit {}.", head.get(..7).unwrap_or(head));
        let rust = self.root.join("rust");
        // Windows cannot replace a running program, which may be the one in the usual folder.
        let target = rust.join(if cfg!(windows) {
            "target/update"
        } else {
            "target"
        });
        let mut build = command(&cargo());
        build
            .current_dir(&rust)
            .args(["build", "--release", "--locked", "--package", "kisetsu"])
            .arg("--target-dir")
            .arg(&target);
        output(build, "cargo")?;
        let built = target
            .join("release")
            .join(format!("kisetsu{}", env::consts::EXE_SUFFIX));
        let staging = staging_path(&self.program);
        if let Err(error) = fs::copy(&built, &staging) {
            let _ = fs::remove_file(&staging);
            warn!(
                "Could not copy {} to {}: {error}",
                built.display(),
                staging.display()
            );
            return Err(format!(
                "The new version could not be put in place: {error}"
            ));
        }
        Ok(Some(staging))
    }

    fn git(&self, arguments: &[&str]) -> Result<String, String> {
        let mut git = command(Path::new("git"));
        git.current_dir(&self.root)
            .args(arguments)
            // Nobody is there to answer a password prompt.
            .env("GIT_TERMINAL_PROMPT", "0");
        output(git, "git")
    }
}

/// Cargo by its name, or where rustup puts it: a service's `PATH` often leaves that folder out.
fn cargo() -> PathBuf {
    let name = format!("cargo{}", env::consts::EXE_SUFFIX);
    let on_path = env::var_os("PATH")
        .is_some_and(|path| env::split_paths(&path).any(|dir| dir.join(&name).is_file()));
    let home = env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| Some(env::home_dir()?.join(".cargo")));
    match home {
        Some(home) if !on_path => home.join("bin").join(name),
        _ => PathBuf::from(name),
    }
}

fn command(program: &Path) -> Command {
    let mut command = Command::new(program);
    // Its messages are searched for the reason of a failure.
    command
        .env("LC_ALL", "C")
        .stdin(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

/// Runs the command and returns what it printed. The error is a sentence for the user; the rest
/// of what the command said goes to the log.
fn output(mut command: Command, name: &str) -> Result<String, String> {
    let output = command.output().map_err(|error| {
        warn!("Could not run {name}: {error}");
        if error.kind() == io::ErrorKind::NotFound {
            format!("{name} was not found. It is needed to update a copy built from source.")
        } else {
            format!("Could not run {name}: {error}")
        }
    })?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    let said = String::from_utf8_lossy(&output.stderr);
    let lines: Vec<&str> = said.lines().collect();
    let at = lines
        .iter()
        .position(|line| line.starts_with("error") || line.starts_with("fatal:"))
        .unwrap_or_default();
    let reason = &lines[at..];
    warn!(
        "{name} failed:\n{}",
        reason[..reason.len().min(LOGGED_LINES)].join("\n")
    );
    let first = reason.first().copied().unwrap_or("no reason given");
    let first = first
        .trim_start_matches("error: ")
        .trim_start_matches("fatal: ")
        .trim_end_matches([':', '.']);
    Err(format!("{name} failed: {first}. See the Logs page."))
}
