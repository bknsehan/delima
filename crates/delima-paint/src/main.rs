//! `delima-paint` application entry point.

#![forbid(unsafe_code)]

mod window;

use std::cell::RefCell;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Instant;

use delima_paint::{APP_ID, APP_NAME, ICON_NAME};
use gtk::gio;
use gtk::gio::prelude::*;
use gtk::glib;
use tupai::{ThemeManager, TupaiApplication};
use window::PaintWindow;

thread_local! {
    static WINDOW: RefCell<Option<Rc<PaintWindow>>> = const { RefCell::new(None) };
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Options {
    path: Option<PathBuf>,
    help: bool,
}

impl Options {
    fn parse<I>(args: I) -> Self
    where
        I: IntoIterator<Item = OsString>,
    {
        let mut options = Self::default();
        let mut positional = false;
        for arg in args {
            if !positional {
                if arg == OsStr::new("--") {
                    positional = true;
                    continue;
                }
                if arg == OsStr::new("--help") || arg == OsStr::new("-h") {
                    options.help = true;
                    continue;
                }
                if arg.to_string_lossy().starts_with('-') && arg != OsStr::new("-") {
                    continue;
                }
            }
            if options.path.is_none() {
                options.path = Some(PathBuf::from(arg));
            }
        }
        options
    }
}

fn usage() -> &'static str {
    "Usage: delima-paint [FILE]\n\nDraw on a tiled raster canvas with DELIMA Paint.\nOpen a .delimapaint project or import a .png image.\n\nOptions:\n  -h, --help    Show this help\n"
}

fn application_run_args(program: &str, path: Option<&Path>) -> Vec<String> {
    let mut args = vec![program.to_string()];
    if let Some(path) = path {
        args.push(path.to_string_lossy().into_owned());
    }
    args
}

fn activate(
    application: &gtk::Application,
    theme: &ThemeManager,
    path: Option<&Path>,
    app_start: Instant,
) {
    let existing = WINDOW.with(|slot| slot.borrow().clone());
    if let Some(window) = existing {
        if let Some(path) = path {
            window.open_external_path(path);
        }
        window.window().present();
        return;
    }
    let window = PaintWindow::new(application, theme, app_start);
    WINDOW.with(|slot| *slot.borrow_mut() = Some(Rc::clone(&window)));
    window.window().present();
    if let Some(path) = path {
        window.open_external_path(path);
    } else {
        let weak = Rc::downgrade(&window);
        glib::idle_add_local_once(move || {
            if let Some(window) = weak.upgrade() {
                window.show_recovery_prompt();
            }
        });
    }
}

fn initialize_application() -> TupaiApplication {
    let app_id = std::env::var("DELIMA_PAINT_APP_ID")
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| APP_ID.to_owned());
    let app = TupaiApplication::new(&app_id);
    gtk::Window::set_default_icon_name(ICON_NAME);
    app
}

fn main() -> glib::ExitCode {
    let app_start = Instant::now();
    let options = Options::parse(std::env::args_os().skip(1));
    if options.help {
        print!("{}", usage());
        return glib::ExitCode::SUCCESS;
    }

    let app = initialize_application();
    let application = app.application().clone();
    application.set_flags(gio::ApplicationFlags::HANDLES_OPEN);

    let program = std::env::args_os()
        .next()
        .map(|arg| arg.to_string_lossy().into_owned())
        .unwrap_or_else(|| APP_NAME.to_ascii_lowercase());
    let run_args = application_run_args(&program, options.path.as_deref());

    let pending_initial = Rc::new(RefCell::new(options.path));
    {
        let weak_app = application.downgrade();
        let theme = app.theme().clone();
        let pending_initial = Rc::clone(&pending_initial);
        application.connect_open(move |_, files, _| {
            let Some(application) = weak_app.upgrade() else {
                return;
            };
            pending_initial.borrow_mut().take();
            let path = files.iter().filter_map(|file| file.path()).next();
            activate(&application, &theme, path.as_deref(), app_start);
        });
    }

    app.connect_activate(move |application, theme| {
        let path = pending_initial.borrow_mut().take();
        activate(application, theme, path.as_deref(), app_start);
    });

    app.application().run_with_args(&run_args)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn application_run_args_forwards_paint_path() {
        assert_eq!(
            application_run_args("delima-paint", None),
            vec!["delima-paint".to_string()]
        );
        assert_eq!(
            application_run_args("delima-paint", Some(Path::new("/tmp/drawing.delimapaint"))),
            vec![
                "delima-paint".to_string(),
                "/tmp/drawing.delimapaint".to_string()
            ]
        );
    }

    #[test]
    fn app_id_override_is_optional_and_non_empty() {
        assert_eq!(APP_ID, "io.delima.DelimaPaint");
        assert!(!APP_ID.is_empty());
    }

    #[test]
    fn options_parse_path_and_help() {
        assert_eq!(
            Options::parse(["--help".into()]),
            Options {
                path: None,
                help: true
            }
        );
        assert_eq!(
            Options::parse(["/tmp/drawing.png".into()]),
            Options {
                path: Some(PathBuf::from("/tmp/drawing.png")),
                help: false
            }
        );
    }
}
