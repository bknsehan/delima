//! `delima-notes`: the DELIMA Notes application entry point.

#![forbid(unsafe_code)]

mod ui;

use std::cell::RefCell;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use tupai::{TupaiApplication, ThemeManager};
use gtk::gio;
use gtk::gio::prelude::*;
use gtk::glib;

use ui::window::NotesWindow;

thread_local! {
    static WINDOW: RefCell<Option<Rc<NotesWindow>>> = const { RefCell::new(None) };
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
    "Usage: delima-notes [FILE]\n\nWrite plain-text and Markdown notes with DELIMA Notes.\n\nOptions:\n  -h, --help    Show this help\n"
}

/// Builds the argument list forwarded to `GApplication`, keeping any file path
/// supplied on the command line so `open` is emitted for the primary instance
/// instead of activating it without a file.
fn application_run_args(program: &str, path: Option<&Path>) -> Vec<String> {
    let mut args = vec![program.to_string()];
    if let Some(path) = path {
        args.push(path.to_string_lossy().into_owned());
    }
    args
}

fn activate(application: &gtk::Application, theme: &ThemeManager, path: Option<&Path>) {
    let existing = WINDOW.with(|slot| slot.borrow().clone());
    if let Some(window) = existing {
        if let Some(path) = path {
            window.open_external_path(path);
        }
        window.present();
        return;
    }
    let window = NotesWindow::new(application, theme);
    WINDOW.with(|slot| *slot.borrow_mut() = Some(Rc::clone(&window)));
    window.present();
    window.show_startup_errors();
    if let Some(path) = path {
        window.open_external_path(path);
    }
}

/// Initializes GTK and the Tupai application, then sets the default icon.
fn initialize_application() -> TupaiApplication {
    let app = TupaiApplication::new(delima_notes::APP_ID);
    gtk::Window::set_default_icon_name(delima_notes::ICON_NAME);
    app
}

fn main() -> glib::ExitCode {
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
        .unwrap_or_else(|| "delima-notes".to_string());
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
            activate(&application, &theme, path.as_deref());
        });
    }

    app.connect_activate(move |application, theme| {
        let path = pending_initial.borrow_mut().take();
        activate(application, theme, path.as_deref());
    });

    app.application().run_with_args(&run_args)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn application_run_args_forwards_note_path() {
        assert_eq!(
            application_run_args("delima-notes", None),
            vec!["delima-notes".to_string()]
        );
        assert_eq!(
            application_run_args("delima-notes", Some(Path::new("/tmp/note.txt"))),
            vec!["delima-notes".to_string(), "/tmp/note.txt".to_string()]
        );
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
            Options::parse(["/tmp/note.md".into()]),
            Options {
                path: Some(PathBuf::from("/tmp/note.md")),
                help: false
            }
        );
        assert_eq!(
            Options::parse(["--".into(), "-dash.txt".into()]),
            Options {
                path: Some(PathBuf::from("-dash.txt")),
                help: false
            }
        );
    }
}
