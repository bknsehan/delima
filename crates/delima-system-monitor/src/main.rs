//! `delima-system-monitor`: the System Monitor application entry point.

#![forbid(unsafe_code)]

use std::cell::RefCell;
use std::rc::Rc;

use tupai::TupaiApplication;
use gtk::glib;

use delima_system_monitor::ui::{SysmonWindow, install_style};

thread_local! {
    static WINDOW: RefCell<Option<Rc<SysmonWindow>>> = const { RefCell::new(None) };
}

/// Initializes GTK and the Tupai application, then sets the default icon.
///
/// GTK must be initialized before any `gtk::` display/window helper runs;
/// `TupaiApplication::new` performs that initialization.
fn initialize_application() -> TupaiApplication {
    let app = TupaiApplication::new(delima_system_monitor::APP_ID);
    gtk::Window::set_default_icon_name(delima_system_monitor::APP_ICON);
    app
}

fn main() -> glib::ExitCode {
    let app = initialize_application();
    install_style();
    app.connect_activate(move |application, theme| {
        let existing = WINDOW.with(|slot| slot.borrow().clone());
        if let Some(window) = existing {
            window.present();
            return;
        }
        let window = SysmonWindow::new(application, theme);
        WINDOW.with(|slot| *slot.borrow_mut() = Some(Rc::clone(&window)));
        window.present();
    });
    app.run()
}

#[cfg(test)]
mod tests {
    use super::*;
    use gtk::prelude::ApplicationExt;
    use std::any::Any;
    use std::process::Command;

    const STARTUP_PROBE_ENV: &str = "DELIMA_SYSTEM_MONITOR_STARTUP_PROBE";

    fn payload_message(payload: &(dyn Any + Send)) -> String {
        if let Some(message) = payload.downcast_ref::<String>() {
            return message.clone();
        }
        if let Some(message) = payload.downcast_ref::<&str>() {
            return (*message).to_string();
        }
        String::new()
    }

    #[test]
    fn startup_initializes_gtk_before_setting_icon() {
        if std::env::var_os(STARTUP_PROBE_ENV).is_some() {
            // Fresh process: GTK has not been initialized yet.
            match std::panic::catch_unwind(initialize_application) {
                Ok(app) => {
                    assert_eq!(
                        app.application().application_id().as_deref(),
                        Some(delima_system_monitor::APP_ID)
                    );
                }
                Err(payload) => {
                    let message = payload_message(payload.as_ref());
                    if message.contains("GTK has not been initialized") {
                        panic!("startup touched GTK before initializing it: {message}");
                    }
                    if message.contains("failed to initialize GTK") {
                        eprintln!("skipping GTK startup check: no display available");
                        return;
                    }
                    std::panic::resume_unwind(payload);
                }
            }
            return;
        }

        let exe = std::env::current_exe().expect("locate test executable");
        let output = Command::new(exe)
            .args([
                "--exact",
                "tests::startup_initializes_gtk_before_setting_icon",
                "--nocapture",
            ])
            .env(STARTUP_PROBE_ENV, "1")
            .output()
            .expect("run startup probe");
        assert!(
            output.status.success(),
            "startup probe failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
