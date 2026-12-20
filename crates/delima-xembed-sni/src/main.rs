//! `delima-xembed-sni`: XEmbed to StatusNotifierItem bridge.
//!
//! Replaces `plasma-workspace`'s `xembedsniproxy` for DELIMA: legacy X11 and
//! XWayland tray clients stay real XEmbed clients of an offscreen tray manager,
//! and the bridge exports each one as `org.kde.StatusNotifierItem` so
//! `delima-shell` can draw them natively.

mod sni_export;
mod xembed;

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use gtk::glib;

use sni_export::SniExporter;
use xembed::{Notification, X11Event, X11Manager};

/// How long DAMAGE events are collected before the icon is captured once.
const ICON_REFRESH_DELAY: Duration = Duration::from_millis(60);

fn main() {
    if let Some(code) = handle_cli() {
        std::process::exit(code);
    }
    if std::env::var_os("DISPLAY").is_none() {
        eprintln!("delima-xembed-sni: DISPLAY is not set; no X11 tray manager to bridge");
        std::process::exit(1);
    }

    let manager = match X11Manager::connect() {
        Ok(manager) => manager,
        Err(error) => {
            eprintln!("delima-xembed-sni: unable to become the X11 system tray manager: {error}");
            std::process::exit(1);
        }
    };
    let exporter = match SniExporter::start() {
        Ok(exporter) => exporter,
        Err(error) => {
            eprintln!("delima-xembed-sni: unable to connect to the session bus: {error}");
            std::process::exit(1);
        }
    };
    let events = match manager.spawn_reader() {
        Ok(events) => events,
        Err(error) => {
            eprintln!("delima-xembed-sni: unable to start the X11 reader thread: {error}");
            std::process::exit(1);
        }
    };

    let main_loop = glib::MainLoop::new(None, false);
    let manager = Rc::new(RefCell::new(manager));
    let exporter = Rc::new(RefCell::new(exporter));
    let refresh_scheduled = Rc::new(Cell::new(false));
    let quit = main_loop.clone();

    glib::spawn_future_local(async move {
        while let Ok(event) = events.recv().await {
            let notifications = match event {
                X11Event::Event(event) => manager.borrow_mut().handle_event(event),
                X11Event::Closed(error) => {
                    eprintln!("delima-xembed-sni: X11 connection closed: {error}");
                    quit.quit();
                    break;
                }
            };
            for notification in notifications {
                match notification {
                    Notification::Docked(window) => {
                        let snapshot = manager.borrow().snapshot(window);
                        if let Some(snapshot) = snapshot {
                            exporter
                                .borrow_mut()
                                .add_item(window, snapshot, Rc::clone(&manager));
                        }
                    }
                    Notification::Undocked(window) => {
                        exporter.borrow_mut().remove_item(window);
                    }
                    Notification::MetadataChanged(window) => {
                        let snapshot = manager.borrow().snapshot(window);
                        if let Some(snapshot) = snapshot {
                            exporter.borrow_mut().update_metadata(window, &snapshot);
                        }
                    }
                    Notification::IconPending => {
                        schedule_icon_refresh(&manager, &exporter, &refresh_scheduled);
                    }
                    Notification::Quit(reason) => {
                        eprintln!("delima-xembed-sni: {reason}");
                        quit.quit();
                        break;
                    }
                }
            }
        }
    });

    main_loop.run();
}

/// Collects DAMAGE bursts into one capture. A capture already in flight is
/// left alone; the next DAMAGE schedules another pass.
fn schedule_icon_refresh(
    manager: &Rc<RefCell<X11Manager>>,
    exporter: &Rc<RefCell<SniExporter>>,
    scheduled: &Rc<Cell<bool>>,
) {
    if scheduled.replace(true) {
        return;
    }
    let manager = Rc::clone(manager);
    let exporter = Rc::clone(exporter);
    let scheduled = Rc::clone(scheduled);
    glib::timeout_add_local_once(ICON_REFRESH_DELAY, move || {
        scheduled.set(false);
        let icons = manager.borrow_mut().flush_pending_icons();
        let mut exporter = exporter.borrow_mut();
        for (window, icon) in icons {
            exporter.update_icon(window, icon);
        }
    });
}

/// Returns `Some(exit_code)` when the process should stop after a CLI request.
fn handle_cli() -> Option<i32> {
    for argument in std::env::args().skip(1) {
        match argument.as_str() {
            "--help" | "-h" => {
                println!(
                    "delima-xembed-sni {}\n\n\
                     XEmbed to StatusNotifierItem bridge for DELIMA.\n\n\
                     Usage: delima-xembed-sni [OPTIONS]\n\n\
                     Options:\n  \
                     -h, --help       Print this help\n  \
                     -V, --version    Print the version",
                    env!("CARGO_PKG_VERSION")
                );
                return Some(0);
            }
            "--version" | "-V" => {
                println!("delima-xembed-sni {}", env!("CARGO_PKG_VERSION"));
                return Some(0);
            }
            other => {
                eprintln!("delima-xembed-sni: unknown argument {other:?}");
                eprintln!("Try 'delima-xembed-sni --help'.");
                return Some(2);
            }
        }
    }
    None
}
