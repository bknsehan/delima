//! Application bootstrap and command-line handling.

use std::path::{Path, PathBuf};
use std::process::Command;

use tupai::TupaiApplication;
use gtk::gio;
use gtk::gio::prelude::{ApplicationExt as _, ApplicationExtManual as _};
use gtk::glib;

use crate::config::Config;
use crate::window::TerminalWindow;
use crate::{APP_ID, APP_NAME};

/// Usage text shown by `--help`.
pub const USAGE: &str = "\
Usage: delima-terminal [OPTIONS] [DIRECTORY]

  DIRECTORY   Open a shell in this directory.

Options:
  -h, --help  Show this help
  -V, --version  Show the version";

/// Parsed command line.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Options {
    /// Directory the first tab starts in.
    pub directory: Option<PathBuf>,
}

/// Parses the arguments, returning `None` when the process should exit without
/// opening a window (`--help`/`--version`).
#[must_use]
pub fn parse_args(args: &[String]) -> Option<Options> {
    let mut options = Options::default();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--working-directory" => {
                if let Some(dir) = iter.next() {
                    options.directory = Some(PathBuf::from(dir));
                }
            }
            other if other.starts_with("--working-directory=") => {
                let dir = &other["--working-directory=".len()..];
                if !dir.is_empty() {
                    options.directory = Some(PathBuf::from(dir));
                }
            }
            "-h" | "--help" => {
                println!("{USAGE}");
                return None;
            }
            "-V" | "--version" => {
                println!("{APP_NAME} {}", env!("CARGO_PKG_VERSION"));
                return None;
            }
            other if other.starts_with('-') => {}
            // Positional DIRECTORY is a fallback for `--working-directory`.
            other if options.directory.is_none() => {
                options.directory = Some(PathBuf::from(other));
            }
            _ => {}
        }
    }
    Some(options)
}

/// Marks the application as a fresh instance per launch.
///
/// `delima-files`'s "Open Terminal Here" launches a new process with
/// `--working-directory`; without `NON_UNIQUE` GApplication forwards that
/// launch to an existing process and `activate` only raises the old window.
fn configure_application(app: &TupaiApplication) {
    app.application()
        .set_flags(gio::ApplicationFlags::NON_UNIQUE);
}

/// Builds the command line for a fresh terminal window in `cwd`.
#[must_use]
pub fn new_window_args(cwd: Option<&Path>) -> Vec<std::ffi::OsString> {
    let mut args = Vec::new();
    if let Some(cwd) = cwd {
        args.push(std::ffi::OsString::from("--working-directory"));
        args.push(cwd.as_os_str().to_os_string());
    }
    args
}

/// Launches another `delima-terminal` process, optionally in `cwd`.
///
/// The application is `NON_UNIQUE`, so this opens an independent window
/// instead of forwarding activation to the current process.
pub fn launch_new_window(cwd: Option<&Path>) -> std::io::Result<()> {
    let executable = std::env::current_exe()?;
    let mut command = Command::new(executable);
    command.args(new_window_args(cwd));
    command.spawn().map(|_| ())
}

/// Arguments handed to `GApplication`.
///
/// Our parser owns the CLI (`--working-directory`, positional `DIRECTORY`),
/// so GTK sees only the program name; otherwise GApplication rejects the
/// custom option before activation ever runs.
fn application_argv(program: Option<String>) -> Vec<String> {
    vec![program.unwrap_or_else(|| "delima-terminal".to_owned())]
}

/// Runs the application.
pub fn run() -> glib::ExitCode {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let Some(options) = parse_args(&arguments) else {
        return glib::ExitCode::SUCCESS;
    };

    let app = TupaiApplication::new(APP_ID);
    configure_application(&app);
    app.connect_activate(move |application, theme| {
        let config_path = crate::config::config_path();
        let config = Config::load(&config_path);
        let window = TerminalWindow::new_with_config_path(
            application,
            theme,
            options.directory.clone(),
            config,
            Some(config_path),
        );
        window.present();
    });
    app.application()
        .run_with_args(&application_argv(std::env::args().next()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn parses_a_directory() {
        assert_eq!(
            parse_args(&args(&["/tmp"])),
            Some(Options {
                directory: Some(PathBuf::from("/tmp"))
            })
        );
        assert_eq!(parse_args(&args(&[])), Some(Options::default()));
    }

    #[test]
    fn unknown_flags_are_ignored() {
        assert_eq!(
            parse_args(&args(&["--unknown", "/srv"])),
            Some(Options {
                directory: Some(PathBuf::from("/srv"))
            })
        );
    }

    #[test]
    fn parses_working_directory_flag() {
        let expected = Some(Options {
            directory: Some(PathBuf::from("/srv/x")),
        });
        assert_eq!(
            parse_args(&args(&["--working-directory", "/srv/x"])),
            expected
        );
        assert_eq!(parse_args(&args(&["--working-directory=/srv/x"])), expected);
    }

    #[test]
    fn working_directory_flag_wins_over_a_positional_directory() {
        assert_eq!(
            parse_args(&args(&["/tmp", "--working-directory", "/srv/x"])),
            Some(Options {
                directory: Some(PathBuf::from("/srv/x"))
            })
        );
    }

    #[test]
    fn help_stops_parsing() {
        assert_eq!(parse_args(&args(&["--help"])), None);
        assert_eq!(parse_args(&args(&["-V"])), None);
    }

    #[test]
    fn new_window_args_carry_the_working_directory() {
        assert_eq!(
            new_window_args(Some(Path::new("/tmp/a b"))),
            vec![
                std::ffi::OsString::from("--working-directory"),
                std::ffi::OsString::from("/tmp/a b"),
            ]
        );
        assert!(new_window_args(None).is_empty());
    }

    #[test]
    fn gtk_argv_isolates_custom_cli_flags() {
        let parsed = parse_args(&args(&["--working-directory", "/srv/x"]));
        assert_eq!(
            parsed,
            Some(Options {
                directory: Some(PathBuf::from("/srv/x"))
            })
        );
        assert_eq!(
            application_argv(Some("delima-terminal".to_owned())),
            vec!["delima-terminal".to_owned()]
        );
        assert_eq!(application_argv(None), vec!["delima-terminal".to_owned()]);
    }

    #[gtk::test]
    fn application_is_non_unique() {
        let _lock = crate::gtk_test_lock::lock();
        if gtk::init().is_err() || gtk::gdk::Display::default().is_none() {
            return;
        }
        let app = TupaiApplication::new(APP_ID);
        configure_application(&app);
        assert!(
            app.application()
                .flags()
                .contains(gio::ApplicationFlags::NON_UNIQUE)
        );
    }
}
