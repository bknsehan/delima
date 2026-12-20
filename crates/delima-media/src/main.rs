//! `delima-media`: the DELIMA Media Player application entry point.

#![forbid(unsafe_code)]

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use gtk::gio;
use gtk::gio::prelude::*;
use gtk::glib;
use tupai::{ThemeManager, TupaiApplication};

use delima_media::{APP_ID, APP_NAME, CliOptions, ICON_NAME, MediaWindow, playlist, usage};

thread_local! {
    static WINDOW: RefCell<Option<Rc<MediaWindow>>> = const { RefCell::new(None) };
}

/// Builds the argument list forwarded to `GApplication`, keeping every path
/// supplied on the command line so `open` is emitted for the primary instance
/// instead of activating it without files.
fn application_run_args(program: &str, paths: &[PathBuf]) -> Vec<String> {
    let mut args = Vec::with_capacity(paths.len() + 1);
    args.push(program.to_string());
    for path in paths {
        args.push(path.to_string_lossy().into_owned());
    }
    args
}

fn paths_from_files(files: &[gio::File]) -> Vec<PathBuf> {
    files.iter().filter_map(|file| file.path()).collect()
}

fn activate(application: &gtk::Application, theme: &ThemeManager, paths: &[PathBuf]) {
    let existing = WINDOW.with(|slot| slot.borrow().clone());
    if let Some(window) = existing {
        window.open_paths(paths);
        window.window().present();
        return;
    }
    let window = MediaWindow::new(application, theme, paths);
    WINDOW.with(|slot| *slot.borrow_mut() = Some(Rc::clone(&window)));
    window.window().present();
}

/// Initializes GTK and the Tupai application, then sets the default icon.
fn initialize_application() -> TupaiApplication {
    let app = TupaiApplication::new(APP_ID);
    gtk::Window::set_default_icon_name(ICON_NAME);
    app
}

fn main() -> glib::ExitCode {
    glib::set_prgname(Some("delima-media"));
    glib::set_application_name(APP_NAME);

    let options = CliOptions::parse(std::env::args_os().skip(1));
    if options.help {
        print!("{}", usage());
        return glib::ExitCode::SUCCESS;
    }

    let app = initialize_application();
    let application = app.application().clone();
    application.set_flags(gio::ApplicationFlags::HANDLES_OPEN);

    let program = std::env::args_os()
        .next()
        .map(|argument| argument.to_string_lossy().into_owned())
        .unwrap_or_else(|| "delima-media".to_string());
    let run_args = application_run_args(&program, &options.paths);

    let pending_initial = Rc::new(RefCell::new(options.paths.clone()));
    {
        let weak = application.downgrade();
        let theme = app.theme().clone();
        let pending_initial = Rc::clone(&pending_initial);
        application.connect_open(move |_, files, _| {
            let Some(application) = weak.upgrade() else {
                return;
            };
            // The paths arrived through the `open` signal; do not replay them
            // from the activation fallback later.
            pending_initial.borrow_mut().clear();
            let raw = paths_from_files(files);
            let expanded = playlist::expand_inputs(&raw);
            activate(&application, &theme, &expanded);
        });
    }

    app.connect_activate(move |application, theme| {
        let pending = pending_initial.borrow_mut().split_off(0);
        let expanded = playlist::expand_inputs(&pending);
        activate(application, theme, &expanded);
    });

    app.application().run_with_args(&run_args)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn run_args_forward_all_supplied_paths() {
        assert_eq!(application_run_args("delima-media", &[]), vec!["delima-media"]);
        assert_eq!(
            application_run_args(
                "delima-media",
                &[PathBuf::from("/tmp/a.mp4"), PathBuf::from("/tmp/music")]
            ),
            vec![
                "delima-media".to_string(),
                "/tmp/a.mp4".to_string(),
                "/tmp/music".to_string(),
            ]
        );
        assert_eq!(Path::new("/tmp/a.mp4").extension().and_then(|ext| ext.to_str()), Some("mp4"));
    }
}
