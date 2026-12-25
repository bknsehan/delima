//! `delima-win`: the DELIMA Windows compatibility application entry point.

#![forbid(unsafe_code)]

use std::cell::RefCell;
use std::rc::Rc;

use std::path::PathBuf;

use delima_system::{mock, win};
use delima_win::runner;
use delima_win::ui::WinWindow;
use delima_win::{
    APP_ID, APP_NAME, ICON_NAME, CliOptions, LaunchRequest, application_run_args, usage,
};
use gtk::gio;
use gtk::gio::prelude::*;
use gtk::glib;
use tupai::TupaiApplication;

thread_local! {
    static WINDOW: RefCell<Option<Rc<WinWindow>>> = const { RefCell::new(None) };
}

fn activate(application: &gtk::Application, request: Option<LaunchRequest>) {
    let existing = WINDOW.with(|slot| slot.borrow().clone());
    if let Some(window) = existing {
        if let Some(request) = request {
            window.handle_request(request);
        }
        window.present();
        return;
    }
    let window = WinWindow::new(application, request);
    WINDOW.with(|slot| *slot.borrow_mut() = Some(Rc::clone(&window)));
    window.present();
}

fn try_direct_launch(request: &LaunchRequest) -> bool {
    if mock() {
        return false;
    }
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(glib::home_dir);
    let xdg = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from);
    let paths = win::paths_with(xdg.as_deref(), Some(&home)).unwrap_or_else(|| {
        let root = home.join(".local/share/delima-win");
        win::WinPaths {
            prefixes: root.join("prefixes"),
            config: root.join("config.conf"),
            root,
        }
    });
    let config = runner::load_config(&paths.config);
    let app_path = runner::normalize_app_path(&request.path);
    let Some(profile) = config.profile(&app_path) else {
        return false;
    };
    let prefix_matches = request
        .prefix
        .as_deref()
        .is_none_or(|prefix| prefix == profile.prefix);
    let runner_matches = request
        .runner
        .as_deref()
        .is_none_or(|runner_id| runner_id == profile.runner);
    if !prefix_matches || !runner_matches {
        return false;
    }
    let probe = win::probe();
    if runner::resolve_runner(&probe, &profile.runner).is_none() {
        return false;
    }
    if runner::ensure_prefix(&paths, &profile.prefix).is_err() {
        return false;
    }
    runner::spawn_profile_detached(profile, &probe, &paths, Some(&home)).is_ok()
}

fn main() -> glib::ExitCode {
    let options = CliOptions::parse(std::env::args_os().skip(1));
    if options.help {
        print!("{}", usage());
        return glib::ExitCode::SUCCESS;
    }

    // Launching a saved game/app shortcut starts the process directly without
    // opening the Windows Apps manager window.
    if let Some(request) = options.request()
        && try_direct_launch(&request)
    {
        return glib::ExitCode::SUCCESS;
    }

    glib::set_prgname(Some("delima-win"));
    glib::set_application_name(APP_NAME);

    let app = TupaiApplication::new(APP_ID);
    gtk::Window::set_default_icon_name(ICON_NAME);
    let application = app.application().clone();
    application.set_flags(gio::ApplicationFlags::HANDLES_OPEN);

    let program = std::env::args_os()
        .next()
        .map(|argument| argument.to_string_lossy().into_owned())
        .unwrap_or_else(|| "delima-win".to_string());
    let run_args = application_run_args(&program, options.path.as_deref());

    let pending_initial = Rc::new(RefCell::new(options.request()));
    {
        let weak_app = application.downgrade();
        let pending_initial = Rc::clone(&pending_initial);
        application.connect_open(move |_, files, _| {
            let Some(application) = weak_app.upgrade() else {
                return;
            };
            // The initial process already carries prefix/runner overrides; a
            // secondary open only receives the file path from GApplication.
            let pending = pending_initial.borrow_mut().take();
            let request = pending.or_else(|| {
                files
                    .iter()
                    .filter_map(|file| file.path())
                    .next()
                    .map(|path| LaunchRequest {
                        path,
                        prefix: None,
                        runner: None,
                    })
            });
            activate(&application, request);
        });
    }

    app.connect_activate(move |application, _theme| {
        let request = pending_initial.borrow_mut().take();
        activate(application, request);
    });

    app.application().run_with_args(&run_args)
}
