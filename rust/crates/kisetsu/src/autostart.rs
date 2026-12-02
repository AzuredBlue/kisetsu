//! Starting with Windows: an entry in the user's `Run` registry key. Other platforms have none.

use std::sync::Arc;

use kisetsu_web::AutostartControl;

#[cfg(windows)]
pub use imp::switch;

/// The login entry that starts this program again as it was started now, where there is one.
#[cfg(windows)]
pub fn for_this_run() -> Option<Arc<dyn AutostartControl>> {
    match imp::LoginEntry::for_this_run() {
        Ok(entry) => Some(Arc::new(entry)),
        Err(error) => {
            tracing::warn!("Cannot offer starting with Windows: {error}");
            None
        }
    }
}

#[cfg(not(windows))]
pub fn for_this_run() -> Option<Arc<dyn AutostartControl>> {
    None
}

#[cfg(windows)]
mod imp {
    use std::ffi::{OsStr, OsString};
    use std::path::{Path, PathBuf};
    use std::{env, io};

    use kisetsu_web::AutostartControl;
    use tracing::warn;
    use winreg::RegKey;
    use winreg::enums::{HKEY_CURRENT_USER, KEY_SET_VALUE};

    const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    /// Where Windows keeps which entries the user turned off, as in Task Manager. Only read: that
    /// choice is the user's.
    const APPROVED: &str =
        r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";
    const ENTRY: &str = "Kisetsu";

    /// The login entry for one program and the arguments it is started with.
    pub struct LoginEntry {
        run: String,
        approved: String,
        program: PathBuf,
        arguments: Vec<OsString>,
    }

    /// `text` in quotes, as a command line takes a path with spaces.
    fn quoted(text: &OsStr) -> OsString {
        let mut out = OsString::from("\"");
        out.push(text);
        out.push("\"");
        out
    }

    /// `result`, with a key or value that does not exist as `None`.
    fn existing<T>(result: io::Result<T>) -> io::Result<Option<T>> {
        match result {
            Ok(value) => Ok(Some(value)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    impl LoginEntry {
        pub fn for_this_run() -> io::Result<Self> {
            let arguments: Vec<OsString> = env::args_os().skip(1).collect();
            Ok(Self::in_keys(
                RUN,
                APPROVED,
                &env::current_exe()?,
                &arguments,
            ))
        }

        fn in_keys(run: &str, approved: &str, program: &Path, arguments: &[OsString]) -> Self {
            Self {
                run: run.to_owned(),
                approved: approved.to_owned(),
                program: program.to_path_buf(),
                arguments: arguments.to_vec(),
            }
        }

        fn command(&self) -> OsString {
            let mut command = quoted(self.program.as_os_str());
            for argument in &self.arguments {
                command.push(" ");
                command.push(quoted(argument));
            }
            command
        }

        /// Whether the entry in the registry starts this program, with whatever arguments.
        fn is_own(&self) -> io::Result<bool> {
            let user = RegKey::predef(HKEY_CURRENT_USER);
            let Some(key) = existing(user.open_subkey(&self.run))? else {
                return Ok(false);
            };
            let Some(command) = existing(key.get_value::<String, _>(ENTRY))? else {
                return Ok(false);
            };
            let program = quoted(self.program.as_os_str());
            let program = program.to_string_lossy().to_lowercase();
            Ok(command.to_lowercase().starts_with(&program))
        }

        /// Whether Windows skips the entry because the user turned it off there: the value's
        /// first byte is then odd.
        fn turned_off_in_windows(&self) -> io::Result<bool> {
            let user = RegKey::predef(HKEY_CURRENT_USER);
            let Some(key) = existing(user.open_subkey(&self.approved))? else {
                return Ok(false);
            };
            let value = existing(key.get_raw_value(ENTRY))?;
            Ok(value.is_some_and(|value| value.bytes.first().is_some_and(|byte| byte % 2 == 1)))
        }
    }

    impl AutostartControl for LoginEntry {
        fn available(&self) -> bool {
            true
        }

        fn enabled(&self) -> io::Result<bool> {
            Ok(self.is_own()? && !self.turned_off_in_windows()?)
        }

        fn set(&self, enabled: bool) -> io::Result<()> {
            let user = RegKey::predef(HKEY_CURRENT_USER);
            if !enabled {
                // The entry of another copy is left to that copy.
                return if self.is_own()? {
                    user.open_subkey_with_flags(&self.run, KEY_SET_VALUE)?
                        .delete_value(ENTRY)
                } else {
                    Ok(())
                };
            }
            let (key, _) = user.create_subkey(&self.run)?;
            key.set_value(ENTRY, &self.command())?;
            if self.turned_off_in_windows()? {
                // Windows still skips the entry, and lists it so that it can be turned on.
                return Err(io::Error::other(
                    "it is turned off in Task Manager, under Startup apps. Turn it on there.",
                ));
            }
            Ok(())
        }
    }

    /// Makes the choice the tray menu asks for; returns whether it is on afterwards.
    pub fn switch(autostart: &dyn AutostartControl, wanted: bool) -> bool {
        if let Err(error) = autostart.set(wanted) {
            warn!("Cannot change Start with Windows: {error}");
        }
        autostart.enabled().unwrap_or(false)
    }

    #[cfg(test)]
    mod tests {
        use winreg::enums::RegType;

        use super::*;

        const PROGRAM: &str = r"C:\Program Files\Kisetsu\kisetsu.exe";

        /// Keys of a test's own, removed when it ends.
        struct Scratch(String);

        impl Scratch {
            fn new(name: &str) -> Self {
                Self(format!(
                    r"Software\kisetsu-test-{}-{name}",
                    std::process::id()
                ))
            }

            fn run(&self) -> String {
                format!(r"{}\Run", self.0)
            }

            fn approved(&self) -> String {
                format!(r"{}\Approved", self.0)
            }

            fn entry(&self, program: &str, arguments: &[&str]) -> LoginEntry {
                let arguments: Vec<OsString> = arguments.iter().map(OsString::from).collect();
                LoginEntry::in_keys(
                    &self.run(),
                    &self.approved(),
                    Path::new(program),
                    &arguments,
                )
            }

            fn command(&self) -> Option<String> {
                RegKey::predef(HKEY_CURRENT_USER)
                    .open_subkey(self.run())
                    .ok()?
                    .get_value(ENTRY)
                    .ok()
            }

            /// What Task Manager stores when the user turns the entry on (2) or off (3).
            fn approve(&self, first: u8) {
                let (key, _) = RegKey::predef(HKEY_CURRENT_USER)
                    .create_subkey(self.approved())
                    .unwrap();
                let value = winreg::RegValue {
                    bytes: vec![first, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0].into(),
                    vtype: RegType::REG_BINARY,
                };
                key.set_raw_value(ENTRY, &value).unwrap();
            }
        }

        impl Drop for Scratch {
            fn drop(&mut self) {
                let _ = RegKey::predef(HKEY_CURRENT_USER).delete_subkey_all(&self.0);
            }
        }

        #[test]
        fn it_is_off_until_turned_on_and_off_again_once_turned_off() {
            let scratch = Scratch::new("toggle");
            let entry = scratch.entry(PROGRAM, &[]);
            assert!(!entry.enabled().unwrap());
            entry.set(true).unwrap();
            assert!(entry.enabled().unwrap());
            entry.set(false).unwrap();
            assert!(!entry.enabled().unwrap());
            assert_eq!(scratch.command(), None);
        }

        #[test]
        fn the_tray_menu_shows_what_windows_does_after_a_choice() {
            let scratch = Scratch::new("tray");
            let entry = scratch.entry(PROGRAM, &[]);
            assert!(switch(&entry, true));
            assert!(entry.enabled().unwrap());
            assert!(!switch(&entry, false));
            assert!(!entry.enabled().unwrap());
            scratch.approve(3);
            assert!(!switch(&entry, true));
        }

        #[test]
        fn turning_it_off_when_it_is_off_is_no_error() {
            let scratch = Scratch::new("twice");
            scratch.entry(PROGRAM, &[]).set(false).unwrap();
        }

        #[test]
        fn the_entry_starts_the_program_with_the_arguments_of_this_run() {
            let scratch = Scratch::new("command");
            scratch
                .entry(PROGRAM, &["--port", "9000"])
                .set(true)
                .unwrap();
            assert_eq!(
                scratch.command().as_deref(),
                Some(r#""C:\Program Files\Kisetsu\kisetsu.exe" "--port" "9000""#)
            );
        }

        #[test]
        fn an_entry_for_another_copy_of_the_program_is_not_this_one() {
            let scratch = Scratch::new("copy");
            scratch.entry(r"D:\old\kisetsu.exe", &[]).set(true).unwrap();
            let entry = scratch.entry(PROGRAM, &[]);
            assert!(!entry.enabled().unwrap());
            entry.set(false).unwrap();
            assert!(scratch.command().is_some());
            entry.set(true).unwrap();
            assert!(entry.enabled().unwrap());
        }

        #[test]
        fn an_entry_turned_off_in_task_manager_stays_off_until_turned_on_there() {
            let scratch = Scratch::new("approved");
            let entry = scratch.entry(PROGRAM, &[]);
            entry.set(true).unwrap();
            scratch.approve(3);
            assert!(!entry.enabled().unwrap());
            assert!(entry.set(true).is_err());
            assert!(!entry.enabled().unwrap());
            // Task Manager lists only what is in the `Run` key, so it stays there to be turned on.
            assert!(scratch.command().is_some());
            scratch.approve(2);
            assert!(entry.enabled().unwrap());
        }
    }
}
