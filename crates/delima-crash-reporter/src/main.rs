//! `delima-crash-reporter`: the DELIMA Crash Reporter application entry point.

#![forbid(unsafe_code)]

use std::cell::RefCell;
use std::rc::Rc;

use delima_crash_reporter::cli::{USAGE, parse_cli};
use delima_crash_reporter::ui::{CrashReporterWindow, StartupOptions, install_style};
use delima_crash_reporter::{APP_ID, ICON_NAME};
use gtk::glib;
use tupai::TupaiApplication;

thread_local! {
    static WINDOW: RefCell<Option<Rc<CrashReporterWindow>>> = const { RefCell::new(None) };
}

/// Initializes GTK and the Tupai application, then sets the default icon.
fn initialize_application() -> TupaiApplication {
    let app = TupaiApplication::new(APP_ID);
    gtk::Window::set_default_icon_name(ICON_NAME);
    app
}

fn main() -> glib::ExitCode {
    let options = match parse_cli(std::env::args_os().skip(1)) {
        Ok(options) => options,
        Err(error) => {
            eprintln!("error: {error}\n\n{USAGE}");
            return glib::ExitCode::from(2);
        }
    };
    if options.help {
        print!("{USAGE}");
        return glib::ExitCode::SUCCESS;
    }
    let startup = StartupOptions::from_cli(&options);
    let app = initialize_application();
    install_style();
    app.connect_activate(move |application, _theme| {
        let existing = WINDOW.with(|slot| slot.borrow().clone());
        if let Some(window) = existing {
            window.present();
            return;
        }
        let window = Rc::new(CrashReporterWindow::new(application, &startup));
        WINDOW.with(|slot| *slot.borrow_mut() = Some(Rc::clone(&window)));
        window.present();
    });
    app.run()
}
