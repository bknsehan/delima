//! `delima-greeter` binary entry point.

use std::path::PathBuf;

use delima_greeter::config;
use delima_greeter::greetd::{GREETD_SOCK_ENV, GreetdBackend, MockGreetd, UnixGreetd};
use delima_greeter::sessions::discover_sessions;
use delima_greeter::ui::{self, UiOptions};
use delima_greeter::users::discover_users;
use gtk::prelude::*;
use gtk::{Application, glib};
use tupai::ThemeManager;

const APP_ID: &str = "io.delima.DelimaGreeter";

#[derive(Debug, Default, Eq, PartialEq)]
struct CliOptions {
    preview: bool,
    require_greetd: bool,
    layer_shell: bool,
    config_path: Option<PathBuf>,
    help: bool,
}

impl CliOptions {
    fn parse(args: impl IntoIterator<Item = String>) -> Self {
        let mut opts = Self::default();
        let mut iter = args.into_iter();
        while let Some(arg) = iter.next() {
            match arg.as_str() {
                "--preview" => opts.preview = true,
                "--require-greetd" => opts.require_greetd = true,
                "--layer-shell" => opts.layer_shell = true,
                "--config" => {
                    if let Some(path) = iter.next() {
                        opts.config_path = Some(PathBuf::from(path));
                    }
                }
                other if other.starts_with("--config=") => {
                    opts.config_path = Some(PathBuf::from(&other["--config=".len()..]));
                }
                "-h" | "--help" => opts.help = true,
                _ => {}
            }
        }
        opts
    }
}

fn usage() -> &'static str {
    "\
DELIMA login screen (greetd greeter)

USAGE:
    delima-greeter [OPTIONS]

OPTIONS:
    --preview          Run safely inside a desktop session with mock PAM & power actions
    --require-greetd   Require GREETD_SOCK and fail cleanly if unavailable
    --config <PATH>    Read greeter.conf from an explicit path
    --layer-shell      Mount as a wlr-layer-shell overlay (requires `layer-shell` feature)
    -h, --help         Show this help
"
}

fn runtime_appearance_path() -> PathBuf {
    let base = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join(format!(
        "delima-greeter-appearance-{}.conf",
        std::process::id()
    ))
}

fn main() -> glib::ExitCode {
    let opts = CliOptions::parse(std::env::args().skip(1));
    if opts.help {
        print!("{}", usage());
        return glib::ExitCode::SUCCESS;
    }

    if opts.preview && opts.require_greetd {
        eprintln!("delima-greeter: --preview and --require-greetd cannot be used together");
        return glib::ExitCode::from(2);
    }

    #[cfg(feature = "layer-shell")]
    delima_greeter::layer_preload::ensure_preloaded(opts.layer_shell);

    let greeter_config = config::load_effective(opts.config_path.as_deref());

    let (backend, effective_preview): (Box<dyn GreetdBackend>, bool) = if opts.preview {
        (Box::new(MockGreetd::preview()), true)
    } else if opts.require_greetd {
        match UnixGreetd::connect_env() {
            Ok(client) => (Box::new(client), false),
            Err(err) => {
                eprintln!("delima-greeter: {err}");
                return glib::ExitCode::from(1);
            }
        }
    } else if std::env::var_os(GREETD_SOCK_ENV).is_some_and(|v| !v.is_empty()) {
        match UnixGreetd::connect_env() {
            Ok(client) => (Box::new(client), false),
            Err(err) => {
                eprintln!("delima-greeter: failed to connect to {GREETD_SOCK_ENV}: {err}");
                return glib::ExitCode::from(1);
            }
        }
    } else {
        (Box::new(MockGreetd::preview()), true)
    };

    if let Err(err) = gtk::init() {
        eprintln!("delima-greeter: failed to initialize GTK: {err}");
        return glib::ExitCode::from(1);
    }

    let appearance_path = runtime_appearance_path();
    let mut runtime_appearance = greeter_config.to_appearance();
    runtime_appearance.color_scheme = config::resolve_color_scheme(runtime_appearance.color_scheme);
    let _ = tupai::save_appearance(&appearance_path, runtime_appearance);
    let theme = ThemeManager::install_with_path(appearance_path.clone());

    let app = Application::builder().application_id(APP_ID).build();
    let backend_slot = std::cell::RefCell::new(Some(backend));
    let layer_shell = opts.layer_shell;

    app.connect_activate(move |gtk_app| {
        let Some(backend) = backend_slot.borrow_mut().take() else {
            return;
        };
        let sessions = discover_sessions();
        let users = discover_users();
        let built = ui::build(
            gtk_app,
            &theme,
            &greeter_config,
            sessions,
            users,
            backend,
            UiOptions {
                preview: effective_preview,
                layer_shell,
            },
        );
        built.window.present();
    });

    let program = std::env::args()
        .next()
        .unwrap_or_else(|| "delima-greeter".to_string());
    let exit_code = app.run_with_args(&[program]);
    let _ = std::fs::remove_file(&appearance_path);
    exit_code
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parses_flags_and_config_forms() {
        let parsed = CliOptions::parse(
            [
                "--preview",
                "--layer-shell",
                "--config",
                "/etc/delima/g.conf",
            ]
            .into_iter()
            .map(str::to_string),
        );
        assert!(parsed.preview);
        assert!(parsed.layer_shell);
        assert!(!parsed.require_greetd);
        assert_eq!(
            parsed.config_path,
            Some(PathBuf::from("/etc/delima/g.conf"))
        );

        let eq = CliOptions::parse(
            ["--require-greetd", "--config=/tmp/g.conf"]
                .into_iter()
                .map(str::to_string),
        );
        assert!(eq.require_greetd);
        assert_eq!(eq.config_path, Some(PathBuf::from("/tmp/g.conf")));
    }
}
