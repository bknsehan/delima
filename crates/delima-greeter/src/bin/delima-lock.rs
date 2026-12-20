//! `delima-lock`: DELIMA's native `ext-session-lock-v1` screen locker.

use std::path::PathBuf;

use delima_greeter::lock;
use gtk::glib;

#[derive(Debug, Default, Eq, PartialEq)]
struct CliOptions {
    preview: bool,
    config_path: Option<PathBuf>,
    control_socket: Option<PathBuf>,
    help: bool,
}

impl CliOptions {
    fn parse(args: impl IntoIterator<Item = String>) -> Self {
        let mut options = Self::default();
        let mut iter = args.into_iter();
        while let Some(arg) = iter.next() {
            match arg.as_str() {
                "--preview" => options.preview = true,
                "--config" => {
                    if let Some(path) = iter.next() {
                        options.config_path = Some(PathBuf::from(path));
                    }
                }
                other if other.starts_with("--config=") => {
                    options.config_path = Some(PathBuf::from(&other["--config=".len()..]));
                }
                "--control-socket" => {
                    if let Some(path) = iter.next() {
                        options.control_socket = Some(PathBuf::from(path));
                    }
                }
                other if other.starts_with("--control-socket=") => {
                    options.control_socket =
                        Some(PathBuf::from(&other["--control-socket=".len()..]));
                }
                "-h" | "--help" => options.help = true,
                _ => {}
            }
        }
        options
    }
}

fn usage() -> &'static str {
    "\
DELIMA native screen locker (ext-session-lock-v1)

USAGE:
    delima-lock [OPTIONS]

OPTIONS:
    --preview                  Run safely inside a session without taking the lock
    --config <PATH>            Read greeter.conf from an explicit path
    --control-socket <PATH>    Keyring control socket for best-effort unlock
    -h, --help                 Show this help
"
}

fn main() -> glib::ExitCode {
    let options = CliOptions::parse(std::env::args().skip(1));
    if options.help {
        print!("{}", usage());
        return glib::ExitCode::SUCCESS;
    }
    if options.preview {
        return lock::run_preview(options.config_path.as_deref());
    }
    match lock::run_lock(
        options.config_path.as_deref(),
        options.control_socket.as_deref(),
    ) {
        Ok(()) => glib::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("delima-lock: {error}");
            glib::ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parses_preview_config_and_control_socket_forms() {
        let parsed = CliOptions::parse(
            [
                "--preview",
                "--config",
                "/etc/delima/greeter.conf",
                "--control-socket=/run/user/1000/delima-keyring/control.sock",
            ]
            .into_iter()
            .map(str::to_string),
        );
        assert!(parsed.preview);
        assert_eq!(
            parsed.config_path,
            Some(PathBuf::from("/etc/delima/greeter.conf"))
        );
        assert_eq!(
            parsed.control_socket,
            Some(PathBuf::from("/run/user/1000/delima-keyring/control.sock"))
        );

        let eq = CliOptions::parse(
            ["--config=/tmp/g.conf", "--control-socket", "/tmp/c.sock"]
                .into_iter()
                .map(str::to_string),
        );
        assert!(!eq.preview);
        assert_eq!(eq.config_path, Some(PathBuf::from("/tmp/g.conf")));
        assert_eq!(eq.control_socket, Some(PathBuf::from("/tmp/c.sock")));
        assert!(!eq.help);
    }
}
