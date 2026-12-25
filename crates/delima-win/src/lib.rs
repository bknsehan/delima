//! Pure model and Tupai GTK4 interface for `delima-win`.
//!
//! The crate manages isolated Wine/Proton prefixes, per-application launch
//! profiles, desktop launcher shortcuts and an optional curated
//! `winetricks`/`protontricks` frontend on top of `delima_system::win`.

#![forbid(unsafe_code)]

pub mod icon;
pub mod runner;
pub mod runners_mgr;
pub mod tricks;
pub mod ui;

use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// GApplication identifier used by the Windows compatibility manager.
pub const APP_ID: &str = "io.delima.DelimaWin";
/// Visible application name.
pub const APP_NAME: &str = "Windows Apps";
/// Icon name shared with the desktop entry.
pub const ICON_NAME: &str = "delima-win";

/// A request to open a Windows application, either from the command line or
/// from a desktop file-manager `open` signal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaunchRequest {
    /// Path to the `.exe` or `.msi` file.
    pub path: PathBuf,
    /// Optional prefix override from `--prefix`.
    pub prefix: Option<String>,
    /// Optional runner override from `--runner`.
    pub runner: Option<String>,
}

/// Parsed command-line arguments for `delima-win`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CliOptions {
    /// Windows application passed on the command line.
    pub path: Option<PathBuf>,
    /// Named prefix override supplied with `--prefix`.
    pub prefix: Option<String>,
    /// Runner override supplied with `--runner`.
    pub runner: Option<String>,
    /// Print usage and exit.
    pub help: bool,
}

impl CliOptions {
    /// Parses arguments (without argv[0]).
    ///
    /// Unknown flags are ignored, `--` ends option parsing, and only the first
    /// positional path is kept. `--prefix` and `--runner` accept both a
    /// following argument and an `=VALUE` form.
    #[must_use]
    pub fn parse<I>(args: I) -> Self
    where
        I: IntoIterator<Item = OsString>,
    {
        let mut options = Self::default();
        let mut positional = false;
        let mut arguments = args.into_iter();
        while let Some(argument) = arguments.next() {
            if !positional {
                if argument == "--" {
                    positional = true;
                    continue;
                }
                if argument == "-h" || argument == "--help" {
                    options.help = true;
                    continue;
                }
                if let Some(text) = argument.to_str() {
                    if let Some(value) = text.strip_prefix("--prefix=") {
                        if !value.is_empty() {
                            options.prefix = Some(value.to_string());
                        }
                        continue;
                    }
                    if let Some(value) = text.strip_prefix("--runner=") {
                        if !value.is_empty() {
                            options.runner = Some(value.to_string());
                        }
                        continue;
                    }
                }
                if argument == "--prefix" {
                    if let Some(value) = arguments.next() {
                        let value = value.to_string_lossy().into_owned();
                        if !value.is_empty() {
                            options.prefix = Some(value);
                        }
                    }
                    continue;
                }
                if argument == "--runner" {
                    if let Some(value) = arguments.next() {
                        let value = value.to_string_lossy().into_owned();
                        if !value.is_empty() {
                            options.runner = Some(value);
                        }
                    }
                    continue;
                }
                if argument.to_string_lossy().starts_with('-') && argument != "-" {
                    continue;
                }
            }
            if options.path.is_none() {
                options.path = Some(PathBuf::from(argument));
            }
        }
        options
    }

    /// Converts parsed options into a launch request, when a path was given.
    #[must_use]
    pub fn request(&self) -> Option<LaunchRequest> {
        self.path.as_ref().map(|path| LaunchRequest {
            path: path.clone(),
            prefix: self.prefix.clone(),
            runner: self.runner.clone(),
        })
    }
}

/// Usage text printed for `--help`.
#[must_use]
pub fn usage() -> &'static str {
    "Usage: delima-win [OPTIONS] [APP.exe|APP.msi]\n\n\
Launch Windows applications with Wine or Proton in isolated prefixes.\n\n\
Options:\n\
  --prefix <NAME>    Use or create the named isolated prefix\n\
  --runner <ID>      Runner to use (wine, wine64, proton:<build>)\n\
  -h, --help         Show this help\n"
}

/// Builds the argument list forwarded to `GApplication`, keeping any file path
/// supplied on the command line so `open` is emitted for the primary instance
/// instead of activating it without a document.
#[must_use]
pub fn application_run_args(program: &str, path: Option<&Path>) -> Vec<String> {
    let mut arguments = vec![program.to_string()];
    if let Some(path) = path {
        arguments.push(path.to_string_lossy().into_owned());
    }
    arguments
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_options_parse_path_prefix_runner_and_help() {
        assert_eq!(
            CliOptions::parse(["--help".into()]),
            CliOptions {
                path: None,
                prefix: None,
                runner: None,
                help: true,
            }
        );
        assert_eq!(
            CliOptions::parse([
                "/tmp/app.exe".into(),
                "--prefix".into(),
                "games".into(),
                "--runner".into(),
                "wine".into(),
            ]),
            CliOptions {
                path: Some(PathBuf::from("/tmp/app.exe")),
                prefix: Some("games".into()),
                runner: Some("wine".into()),
                help: false,
            }
        );
        assert_eq!(
            CliOptions::parse([
                "--prefix=work".into(),
                "--runner=proton:GE-Proton9-20".into(),
                "setup.msi".into(),
            ]),
            CliOptions {
                path: Some(PathBuf::from("setup.msi")),
                prefix: Some("work".into()),
                runner: Some("proton:GE-Proton9-20".into()),
                help: false,
            }
        );
    }

    #[test]
    fn cli_options_support_double_dash_unknown_flags_and_request() {
        assert_eq!(
            CliOptions::parse(["--".into(), "-dash.exe".into()]),
            CliOptions {
                path: Some(PathBuf::from("-dash.exe")),
                prefix: None,
                runner: None,
                help: false,
            }
        );
        assert_eq!(
            CliOptions::parse(["--unknown".into(), "one.exe".into(), "two.exe".into()]),
            CliOptions {
                path: Some(PathBuf::from("one.exe")),
                prefix: None,
                runner: None,
                help: false,
            }
        );
        let options = CliOptions::parse([
            "setup.exe".into(),
            "--prefix".into(),
            "play".into(),
            "--runner".into(),
            "wine".into(),
        ]);
        assert_eq!(
            options.request(),
            Some(LaunchRequest {
                path: PathBuf::from("setup.exe"),
                prefix: Some("play".into()),
                runner: Some("wine".into()),
            })
        );
        assert_eq!(CliOptions::default().request(), None);
    }

    #[test]
    fn help_text_mentions_exe_msi_and_flags() {
        let text = usage();
        for needle in [
            "delima-win",
            ".exe",
            ".msi",
            "--prefix",
            "--runner",
            "--help",
        ] {
            assert!(text.contains(needle), "usage missing {needle:?}");
        }
    }

    #[test]
    fn application_run_args_forwards_path() {
        assert_eq!(
            application_run_args("delima-win", None),
            vec!["delima-win".to_string()]
        );
        assert_eq!(
            application_run_args("delima-win", Some(Path::new("/tmp/app.exe"))),
            vec!["delima-win".to_string(), "/tmp/app.exe".to_string()]
        );
    }
}
