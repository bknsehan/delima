//! `xdg-desktop-portal-delima` — the portal backend service.
//!
//! Owns `org.freedesktop.impl.portal.desktop.delima` and exports the Settings,
//! ScreenCast, FileChooser, Access, Notification, Screenshot, Wallpaper,
//! Account, Inhibit, AppChooser, Email, DynamicLauncher and Print backends on
//! `/org/freedesktop/portal/desktop`. Every appearance change re-syncs the
//! GTK3/GTK4 files and emits `SettingChanged` so sandboxed applications repaint
//! without polling.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::mpsc;
use std::thread;

use delima_gtk_unity::access::{self, AccessService};
use delima_gtk_unity::account::{self, AccountService};
use delima_gtk_unity::app_chooser::{self, AppChooserService};
use delima_gtk_unity::dynamic_launcher::{self, DynamicLauncherService};
use delima_gtk_unity::email::{self, EmailService};
use delima_gtk_unity::file_chooser::{self, FileChooserService};
use delima_gtk_unity::inhibit::{self, InhibitService};
use delima_gtk_unity::notification::{self, NotificationService};
use delima_gtk_unity::portal::{self, PortalService};
use delima_gtk_unity::print::{self, PrintService};
use delima_gtk_unity::screencast::{self, ScreenCastService};
use delima_gtk_unity::screenshot::{self, ScreenshotService};
use delima_gtk_unity::wallpaper::{self, WallpaperService};
use delima_gtk_unity::{SyncOutcome, palette, sync_from_appearance, watch};
use gtk::gio;
use gtk::glib;

struct Services {
    settings: PortalService,
    _screencast: ScreenCastService,
    _file_chooser: FileChooserService,
    _access: AccessService,
    _notification: NotificationService,
    _screenshot: ScreenshotService,
    _wallpaper: WallpaperService,
    _account: AccountService,
    _inhibit: InhibitService,
    _app_chooser: AppChooserService,
    _email: EmailService,
    _dynamic_launcher: DynamicLauncherService,
    _print: PrintService,
}

fn main() -> glib::ExitCode {
    // Own the bus name and start serving D-Bus before any GTK work. GTK is
    // initialized lazily by gtk_runtime::ensure_theme() only when a UI portal
    // dialog is requested; Settings never touches GTK, so startup cannot
    // deadlock on org.freedesktop.portal.Settings.
    let main_loop = glib::MainLoop::new(None, false);
    let service: Rc<RefCell<Option<Services>>> = Rc::new(RefCell::new(None));

    let acquired = service.clone();
    let lost_loop = main_loop.clone();
    let owner = gio::bus_own_name(
        gio::BusType::Session,
        portal::BUS_NAME,
        gio::BusNameOwnerFlags::NONE,
        move |connection, _name| {
            let settings = match PortalService::register(&connection) {
                Ok(settings) => settings,
                Err(error) => {
                    eprintln!(
                        "xdg-desktop-portal-delima: could not export {}: {error}",
                        portal::INTERFACE
                    );
                    return;
                }
            };
            let appearance = tupai::load_appearance(&tupai::appearance_path());
            let dark = palette::resolve_dark(&appearance);
            settings.apply(&appearance, dark);

            let screencast = match ScreenCastService::register(&connection) {
                Ok(screencast) => screencast,
                Err(error) => {
                    eprintln!(
                        "xdg-desktop-portal-delima: could not export {}: {error}",
                        screencast::INTERFACE
                    );
                    return;
                }
            };
            let file_chooser = match FileChooserService::register(&connection) {
                Ok(file_chooser) => file_chooser,
                Err(error) => {
                    eprintln!(
                        "xdg-desktop-portal-delima: could not export {}: {error}",
                        file_chooser::INTERFACE
                    );
                    return;
                }
            };
            let access = match AccessService::register(&connection) {
                Ok(access) => access,
                Err(error) => {
                    eprintln!(
                        "xdg-desktop-portal-delima: could not export {}: {error}",
                        access::INTERFACE
                    );
                    return;
                }
            };
            let notification = match NotificationService::register(&connection) {
                Ok(notification) => notification,
                Err(error) => {
                    eprintln!(
                        "xdg-desktop-portal-delima: could not export {}: {error}",
                        notification::INTERFACE
                    );
                    return;
                }
            };
            let screenshot = match ScreenshotService::register(&connection) {
                Ok(screenshot) => screenshot,
                Err(error) => {
                    eprintln!(
                        "xdg-desktop-portal-delima: could not export {}: {error}",
                        screenshot::INTERFACE
                    );
                    return;
                }
            };
            let wallpaper = match WallpaperService::register(&connection) {
                Ok(wallpaper) => wallpaper,
                Err(error) => {
                    eprintln!(
                        "xdg-desktop-portal-delima: could not export {}: {error}",
                        wallpaper::INTERFACE
                    );
                    return;
                }
            };
            let account = match AccountService::register(&connection) {
                Ok(account) => account,
                Err(error) => {
                    eprintln!(
                        "xdg-desktop-portal-delima: could not export {}: {error}",
                        account::INTERFACE
                    );
                    return;
                }
            };
            let inhibit = match InhibitService::register(&connection) {
                Ok(inhibit) => inhibit,
                Err(error) => {
                    eprintln!(
                        "xdg-desktop-portal-delima: could not export {}: {error}",
                        inhibit::INTERFACE
                    );
                    return;
                }
            };
            let app_chooser = match AppChooserService::register(&connection) {
                Ok(app_chooser) => app_chooser,
                Err(error) => {
                    eprintln!(
                        "xdg-desktop-portal-delima: could not export {}: {error}",
                        app_chooser::INTERFACE
                    );
                    return;
                }
            };
            let email = match EmailService::register(&connection) {
                Ok(email) => email,
                Err(error) => {
                    eprintln!(
                        "xdg-desktop-portal-delima: could not export {}: {error}",
                        email::INTERFACE
                    );
                    return;
                }
            };
            let dynamic_launcher = match DynamicLauncherService::register(&connection) {
                Ok(dynamic_launcher) => dynamic_launcher,
                Err(error) => {
                    eprintln!(
                        "xdg-desktop-portal-delima: could not export {}: {error}",
                        dynamic_launcher::INTERFACE
                    );
                    return;
                }
            };
            let print = match PrintService::register(&connection) {
                Ok(print) => print,
                Err(error) => {
                    eprintln!(
                        "xdg-desktop-portal-delima: could not export {}: {error}",
                        print::INTERFACE
                    );
                    return;
                }
            };
            *acquired.borrow_mut() = Some(Services {
                settings,
                _screencast: screencast,
                _file_chooser: file_chooser,
                _access: access,
                _notification: notification,
                _screenshot: screenshot,
                _wallpaper: wallpaper,
                _account: account,
                _inhibit: inhibit,
                _app_chooser: app_chooser,
                _email: email,
                _dynamic_launcher: dynamic_launcher,
                _print: print,
            });
        },
        |_, _| {},
        move |_, _| lost_loop.quit(),
    );

    let (sync_sender, sync_receiver) = mpsc::channel::<tupai::Appearance>();
    if let Err(error) = thread::Builder::new()
        .name("delima-gtk-sync".to_string())
        .spawn(move || {
            while let Ok(appearance) = sync_receiver.recv() {
                match sync_from_appearance(&appearance) {
                    Ok(SyncOutcome::Applied(report)) => {
                        eprintln!(
                            "xdg-desktop-portal-delima: synced {} ({}), accent {}{}",
                            report.config_home.display(),
                            if report.dark { "dark" } else { "light" },
                            report.accent,
                            if report.unity_enabled {
                                ""
                            } else {
                                " (external GTK theme off: blocks stripped)"
                            }
                        );
                    }
                    Ok(SyncOutcome::Skipped(reason)) => {
                        eprintln!("xdg-desktop-portal-delima: skipped: {reason}");
                    }
                    Err(error) => {
                        eprintln!("xdg-desktop-portal-delima: sync failed: {error}");
                    }
                }
            }
        })
    {
        eprintln!("xdg-desktop-portal-delima: could not start sync worker: {error}");
    }

    let followed = service.clone();
    let watcher = match watch::Watcher::install(move |appearance| {
        // Keep Settings answers and signal emission on the main loop, and move
        // file/gsettings sync off it so a slow dconf or fsync cannot stall
        // D-Bus dispatch.
        let dark = palette::resolve_dark(appearance);
        if let Some(services) = followed.borrow().as_ref() {
            services.settings.apply(appearance, dark);
        }
        let _ = sync_sender.send(appearance.clone());
    }) {
        Ok(watcher) => Some(watcher),
        Err(error) => {
            // greetd's `greeter` user cannot write the session config dir;
            // keep the portal bus name alive and responsive without live
            // appearance updates instead of exiting with status 1.
            eprintln!(
                "xdg-desktop-portal-delima: watch failed ({error}); continuing without live updates"
            );
            None
        }
    };

    main_loop.run();
    drop(watcher);
    gio::bus_unown_name(owner);
    glib::ExitCode::SUCCESS
}
