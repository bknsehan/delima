//! `delima-reader`: the Reader application entry point.

#![forbid(unsafe_code)]

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;

use delima_reader::ui::{ReaderWindow, install_style};
use delima_reader::{APP_ID, APP_NAME, ICON_NAME, CliOptions, application_run_args, usage};
use gtk::gio;
use gtk::gio::prelude::*;
use gtk::glib;
use tupai::{TupaiApplication, ThemeManager};

thread_local! {
    static WINDOW: RefCell<Option<Rc<ReaderWindow>>> = const { RefCell::new(None) };
}

fn activate(application: &gtk::Application, theme: &ThemeManager, path: Option<&Path>) {
    let existing = WINDOW.with(|slot| slot.borrow().clone());
    if let Some(window) = existing {
        if let Some(path) = path {
            window.open_path(path.to_path_buf());
        }
        window.present();
        return;
    }
    let window = ReaderWindow::new(application, theme, path);
    WINDOW.with(|slot| *slot.borrow_mut() = Some(Rc::clone(&window)));
    window.present();
}

fn initialize_application() -> TupaiApplication {
    let application = TupaiApplication::new(APP_ID);
    gtk::Window::set_default_icon_name(ICON_NAME);
    application
}

fn main() -> glib::ExitCode {
    let options = CliOptions::parse(std::env::args_os().skip(1));
    if options.help {
        print!("{}", usage());
        return glib::ExitCode::SUCCESS;
    }

    glib::set_prgname(Some("delima-reader"));
    glib::set_application_name(APP_NAME);

    let app = initialize_application();
    let application = app.application().clone();
    application.set_flags(gio::ApplicationFlags::HANDLES_OPEN);

    let program = std::env::args_os()
        .next()
        .map(|argument| argument.to_string_lossy().into_owned())
        .unwrap_or_else(|| "delima-reader".to_string());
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
            // `open` carried the path; do not replay it from activation later.
            pending_initial.borrow_mut().take();
            let path = files.iter().filter_map(|file| file.path()).next();
            activate(&application, &theme, path.as_deref());
        });
    }

    app.connect_activate(move |application, theme| {
        let path = pending_initial.borrow_mut().take();
        activate(application, theme, path.as_deref());
    });

    install_style();
    app.application().run_with_args(&run_args)
}
