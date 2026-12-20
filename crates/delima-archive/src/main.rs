#![forbid(unsafe_code)]

//! `delima-archive`: the DELIMA Archive Manager application entry point.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use tupai::{TupaiApplication, ThemeManager};
use delima_archive::ui::{ArchiveWindow, install_style};
use gtk::gio;
use gtk::gio::prelude::*;
use gtk::glib;

thread_local! {
    static WINDOW: RefCell<Option<Rc<ArchiveWindow>>> = const { RefCell::new(None) };
}

/// First non-flag positional argument, if any, treated as an archive to open.
fn initial_archive() -> Option<PathBuf> {
    std::env::args_os()
        .skip(1)
        .map(PathBuf::from)
        .find(|argument| !argument.to_string_lossy().starts_with('-'))
}

/// Builds the argument list forwarded to `GApplication`, keeping any archive
/// path supplied on the command line so `open` is emitted for the primary
/// instance instead of activating it without a file.
fn application_run_args(program: &str, path: Option<&std::path::Path>) -> Vec<String> {
    let mut args = vec![program.to_string()];
    if let Some(path) = path {
        args.push(path.to_string_lossy().into_owned());
    }
    args
}

fn activate(application: &gtk::Application, theme: &ThemeManager, path: Option<PathBuf>) {
    let existing = WINDOW.with(|slot| slot.borrow().clone());
    if let Some(window) = existing {
        if let Some(path) = path {
            window.open_archive(path);
        }
        window.present();
        return;
    }
    let window = ArchiveWindow::new(application, theme, path);
    WINDOW.with(|slot| *slot.borrow_mut() = Some(Rc::clone(&window)));
    window.present();
}

fn main() -> glib::ExitCode {
    glib::set_prgname(Some("delima-archive"));
    glib::set_application_name(delima_archive::APP_NAME);
    let initial = initial_archive();
    let app = TupaiApplication::new(delima_archive::APP_ID);
    let application = app.application().clone();
    application.set_flags(gio::ApplicationFlags::HANDLES_OPEN);

    let program = std::env::args_os()
        .next()
        .map(|argument| argument.to_string_lossy().into_owned())
        .unwrap_or_else(|| "delima-archive".to_string());
    let run_args = application_run_args(&program, initial.as_deref());

    let pending_initial = Rc::new(RefCell::new(initial));
    {
        let weak = application.downgrade();
        let theme = app.theme().clone();
        let pending_initial = Rc::clone(&pending_initial);
        application.connect_open(move |_, files, _| {
            let Some(application) = weak.upgrade() else {
                return;
            };
            // The path arrived through the `open` signal; do not replay it
            // from the activation fallback later.
            pending_initial.borrow_mut().take();
            let path = files.first().and_then(|file| file.path());
            activate(&application, &theme, path);
        });
    }

    app.connect_activate(move |application, theme| {
        let path = pending_initial.borrow_mut().take();
        activate(application, theme, path);
    });

    install_style();
    app.application().run_with_args(&run_args)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn application_run_args_forwards_archive_path() {
        assert_eq!(
            application_run_args("delima-archive", None),
            vec!["delima-archive"]
        );
        assert_eq!(
            application_run_args("delima-archive", Some(Path::new("/tmp/archive.zip"))),
            vec!["delima-archive", "/tmp/archive.zip"]
        );
    }
}
