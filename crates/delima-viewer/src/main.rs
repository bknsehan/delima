//! `delima-viewer`: the DELIMA Image Viewer application entry point.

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

use ui::window::ViewerWindow;

thread_local! {
    static WINDOW: RefCell<Option<Rc<ViewerWindow>>> = const { RefCell::new(None) };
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
    "Usage: delima-viewer [FILE]\n\nView images with DELIMA Image Viewer.\n\nOptions:\n  -h, --help    Show this help\n"
}

/// Builds the argument list forwarded to `GApplication`, keeping any image
/// path supplied on the command line so `open` is emitted for the primary
/// instance instead of activating it without a file.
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
            window.open_path(path);
        }
        window.present();
        return;
    }
    let window = ViewerWindow::new(application, theme, path);
    WINDOW.with(|slot| *slot.borrow_mut() = Some(Rc::clone(&window)));
    window.present();
}

/// Initializes GTK and the Tupai application, then sets the default icon.
///
/// GTK must be initialized before any `gtk::` display/window helper runs;
/// `TupaiApplication::new` performs that initialization.
fn initialize_application() -> TupaiApplication {
    let app = TupaiApplication::new(delima_viewer::APP_ID);
    gtk::Window::set_default_icon_name(delima_viewer::ICON_NAME);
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
        .unwrap_or_else(|| "delima-viewer".to_string());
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
            // The path arrived through the `open` signal; do not replay it
            // from the activation fallback later.
            pending_initial.borrow_mut().take();
            let path = files.first().and_then(|file| file.path());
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
    use std::any::Any;
    use std::process::Command;

    const STARTUP_PROBE_ENV: &str = "DELIMA_VIEWER_STARTUP_PROBE";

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
    fn application_run_args_forwards_image_path() {
        assert_eq!(
            application_run_args("delima-viewer", None),
            vec!["delima-viewer".to_string()]
        );
        assert_eq!(
            application_run_args("delima-viewer", Some(Path::new("/tmp/photo.png"))),
            vec!["delima-viewer".to_string(), "/tmp/photo.png".to_string()]
        );
    }

    #[gtk::test]
    fn activate_overrides_existing_empty_window_with_new_path() {
        if gtk::init().is_err() || gtk::gdk::Display::default().is_none() {
            return;
        }
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let dir =
            std::env::temp_dir().join(format!("delima-viewer-main-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create fixture dir");
        let pixbuf = gtk::gdk_pixbuf::Pixbuf::new(gtk::gdk_pixbuf::Colorspace::Rgb, true, 8, 3, 2)
            .expect("create pixbuf");
        pixbuf.fill(0x3366ccff);
        let bytes = pixbuf
            .save_to_bufferv("png", &[])
            .expect("encode fixture png");
        let image = dir.join("opened.png");
        std::fs::write(&image, bytes).expect("write fixture png");

        let theme = ThemeManager::install_with_path(dir.join("appearance.conf"));
        let application = gtk::Application::builder()
            .application_id(format!(
                "io.delima.DelimaViewerMainTest{}-{nanos}",
                std::process::id()
            ))
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        let _ = application.register(gio::Cancellable::NONE);

        let empty = ViewerWindow::new(&application, &theme, None);
        WINDOW.with(|slot| *slot.borrow_mut() = Some(Rc::clone(&empty)));
        activate(&application, &theme, Some(&image));
        let current = WINDOW
            .with(|slot| slot.borrow().clone())
            .expect("existing window");
        assert!(Rc::ptr_eq(&empty, &current));
        assert_eq!(current.current_path(), Some(image.clone()));
        WINDOW.with(|slot| *slot.borrow_mut() = None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn startup_initializes_gtk_before_setting_icon() {
        if std::env::var_os(STARTUP_PROBE_ENV).is_some() {
            // Fresh process: GTK has not been initialized yet.
            match std::panic::catch_unwind(initialize_application) {
                Ok(app) => {
                    assert_eq!(
                        app.application().application_id().as_deref(),
                        Some(delima_viewer::APP_ID)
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

    #[test]
    fn parses_help_and_first_file_argument() {
        let help = Options::parse([OsString::from("--help")]);
        assert!(help.help);
        assert_eq!(help.path, None);

        let file = Options::parse([
            OsString::from("--unknown"),
            OsString::from("photo.png"),
            OsString::from("ignored.png"),
        ]);
        assert!(!file.help);
        assert_eq!(file.path, Some(PathBuf::from("photo.png")));

        let after_marker =
            Options::parse([OsString::from("--"), OsString::from("-strange-name.png")]);
        assert_eq!(after_marker.path, Some(PathBuf::from("-strange-name.png")));
    }
}
