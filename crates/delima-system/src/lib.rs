//! Pure, display-free Linux system probes shared by `delima-shell` and
//! `delima-settings`.
//!
//! Nothing here links a toolkit or spawns a process: every parser takes text or
//! a sysfs root and returns plain data, and every mutation is described as a
//! [`Command`] the caller runs through its own event loop. That keeps the shell
//! off the GTK main thread and lets the settings app and the shell agree on
//! exactly one interpretation of `wpctl`, `nmcli`, `powerprofilesctl`,
//! `brightnessctl` and MPRIS metadata.

pub mod audio;
pub mod backlight;
pub mod bluetooth;
pub mod mpris;
pub mod network;
pub mod notifications;
pub mod power;
pub mod session_lock;
pub mod sound;
pub mod waydroid;
pub mod win;

use std::ffi::OsString;

/// Environment variable that forces every backend into its read-only mock.
pub const MOCK_ENV: &str = "DELIMA_MOCK_BACKENDS";
/// Harness variables that imply [`mock`].
pub const MOCK_IMPLIED_ENV: [&str; 2] = ["DELIMA_SELF_TEST", "DELIMA_VERIFY"];

/// `true` when host state must not be mutated (tests, self-test, verify).
///
/// Reads stay allowed: probing sysfs or listing D-Bus names cannot disturb the
/// desktop, and mock runs still exercise the parsers against real hardware.
#[must_use]
pub fn mock() -> bool {
    std::env::var(MOCK_ENV).ok().as_deref() == Some("1")
        || MOCK_IMPLIED_ENV
            .iter()
            .any(|name| std::env::var(name).ok().as_deref() == Some("1"))
}

/// Whether a named tool resolves on `PATH`.
#[must_use]
pub fn tool_available(name: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|paths| std::env::split_paths(&paths).any(|dir| dir.join(name).is_file()))
}

/// One external command, ready to hand to a launcher.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Command {
    /// Program name, resolved through `PATH`.
    pub program: &'static str,
    /// Arguments, in order.
    pub args: Vec<OsString>,
}

impl Command {
    /// Builds a command from a program name and string arguments.
    #[must_use]
    pub fn new(program: &'static str, args: impl IntoIterator<Item = impl Into<OsString>>) -> Self {
        Self {
            program,
            args: args.into_iter().map(Into::into).collect(),
        }
    }

    /// The command line as one string, for logs and tooltips.
    #[must_use]
    pub fn display(&self) -> String {
        let mut out = self.program.to_string();
        for arg in &self.args {
            out.push(' ');
            out.push_str(&arg.to_string_lossy());
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_display_is_shell_readable() {
        let command = Command::new("wpctl", ["set-volume", "@DEFAULT_AUDIO_SINK@", "0.42"]);
        assert_eq!(
            command.display(),
            "wpctl set-volume @DEFAULT_AUDIO_SINK@ 0.42"
        );
        assert_eq!(command.args.len(), 3);
    }

    #[test]
    fn tool_available_never_matches_an_absent_binary() {
        assert!(!tool_available("delima-definitely-not-installed-xyz"));
    }
}
