#![forbid(unsafe_code)]
//! `delima-files`: the File Manager application entry point.
//!
//! Single instance: the first launch owns the window and exports
//! `org.freedesktop.FileManager1` on its own connection; later launches forward
//! their request over D-Bus and exit, so `--select` always lands in the window
//! the user already has. The well-known `org.freedesktop.FileManager1` name is
//! claimed only when nobody owns it, and never replaces an existing owner such
//! as Nautilus. `--gapplication-service` still exports the interface and waits
//! in a GLib main loop without creating a window; DELIMA deliberately does not
//! install a `FileManager1` `.service` file, so D-Bus cold activation of
//! `delima-files` is not provided by the package.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use tupai::TupaiApplication;
use gtk::gio::prelude::*;
use gtk::{gio, glib};

use delima_files::filemanager1::{
    DispatchPlan, FILE_MANAGER1_XML, Request, WindowAction,
};
use delima_files::ops::uri_to_path;
use delima_files::path::normalize;
use delima_files::ui::window::{FilesWindow, Options, usage};

thread_local! {
    /// The exported `org.freedesktop.FileManager1` registration.
    static REGISTRATION: RefCell<Option<gtk::gio::RegistrationId>> = const { RefCell::new(None) };
    /// The bus connection the registration lives on.
    static CONNECTION: RefCell<Option<gtk::gio::DBusConnection>> = const { RefCell::new(None) };
    /// The parsed interface description the registration borrows for the
    /// lifetime of the process.
    static NODE: RefCell<Option<gio::DBusNodeInfo>> = const { RefCell::new(None) };
    /// The running window, if the application has activated yet.
    static WINDOW: RefCell<Option<Rc<FilesWindow>>> = const { RefCell::new(None) };
}

fn main() -> glib::ExitCode {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    let service_mode = raw_args.iter().any(|arg| arg == "--gapplication-service");
    let args = decode_args(
        raw_args
            .into_iter()
            .filter(|arg| arg != "--gapplication-service"),
    );
    let options = Options::parse(args);
    if options.help {
        print!("{}", usage());
        return glib::ExitCode::SUCCESS;
    }

    // Forward a reveal/open request to an instance that already owns our
    // application name. `--select`, `--path`, and a plain path argument all
    // travel this path so a second invocation never drops what it was asked to
    // show.
    if !service_mode
        && let Some((method, target)) = forward_target(&options)
    {
        match forward_to_running_instance(method, &target) {
            Ok(true) => return glib::ExitCode::SUCCESS,
            Ok(false) => {}
            Err(error) => {
                eprintln!(
                    "delima-files: could not forward {method} for {}: {error}",
                    target.display()
                );
                return glib::ExitCode::FAILURE;
            }
        }
    }

    let start = options.start_path();
    let select = options.select.clone();

    let app = TupaiApplication::new(delima_files::APP_ID);
    let application = app.application().clone();
    // `HANDLES_OPEN` lets a desktop entry or `gio open` hand us a path; the
    // command line itself is parsed above, so `HANDLES_COMMAND_LINE` is not
    // claimed (claiming it without a handler makes GApplication warn).
    application.set_flags(gio::ApplicationFlags::HANDLES_OPEN);
    {
        let weak_app = application.downgrade();
        application.connect_open(move |_, files, _| {
            let Some(application) = weak_app.upgrade() else {
                return;
            };
            let Some(path) = files.first().and_then(|file| file.path()) else {
                return;
            };
            let start = delima_files::path::selection_parent(&path);
            activate(&application, &start, Some(&path));
        });
    }

    {
        let select = select.clone();
        let start = start.clone();
        app.connect_activate(move |application, _theme| {
            activate(application, &start, select.as_deref());
        });
    }

    // Export and claim the names before any window exists: a D-Bus client may
    // activate `--gapplication-service` and call us before the first window is
    // created, so the object must already be registered on the bus.
    export_file_manager1(&application);

    let program = std::env::args()
        .next()
        .unwrap_or_else(|| "delima-files".to_string());
    if service_mode {
        // GApplication's built-in service mode registers on the session bus,
        // runs its main loop, and does not emit `activate` until a client
        // activates the application.
        app.application()
            .run_with_args(&[program.as_str(), "--gapplication-service"])
    } else {
        app.application().run_with_args(&[program.as_str()])
    }
}

/// Rewrites `file://` URI arguments into local paths before parsing and
/// normalising them.
fn decode_arg(arg: String) -> String {
    if arg.starts_with("file://")
        && let Some(path) = uri_to_path(&arg)
    {
        return path.to_string_lossy().into_owned();
    }
    arg
}

/// Decodes `file://` URI arguments, including the value after `--select` /
/// `--path` and their `=` forms.
fn decode_args(args: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut out = Vec::new();
    let mut decode_next = false;
    for arg in args {
        if decode_next {
            out.push(decode_arg(arg));
            decode_next = false;
            continue;
        }
        match arg.as_str() {
            "--select" | "--path" => {
                out.push(arg);
                decode_next = true;
            }
            other => {
                if let Some(rest) = other.strip_prefix("--select=") {
                    out.push(format!("--select={}", decode_arg(rest.to_string())));
                } else if let Some(rest) = other.strip_prefix("--path=") {
                    out.push(format!("--path={}", decode_arg(rest.to_string())));
                } else {
                    out.push(decode_arg(arg));
                }
            }
        }
    }
    out
}

/// The method and target a launch should forward to an already-running window.
fn forward_target(options: &Options) -> Option<(&'static str, PathBuf)> {
    if let Some(target) = options.select.as_ref() {
        return Some(("ShowItems", normalize(target)));
    }
    let target = options.path.as_ref()?;
    let target = normalize(target);
    let method = if target.is_dir() {
        "ShowFolders"
    } else {
        "ShowItems"
    };
    Some((method, target))
}

/// Shows the window, creating it on first activation.
fn activate(application: &gtk::Application, start: &Path, select: Option<&Path>) {
    let existing = WINDOW.with(|slot| slot.borrow().clone());
    if let Some(window) = existing {
        if let Some(target) = select {
            window.reveal_path(target);
        }
        window.present();
        return;
    }

    let window = FilesWindow::new(application, normalize(start));
    WINDOW.with(|slot| *slot.borrow_mut() = Some(Rc::clone(&window)));
    if let Some(target) = select {
        window.reveal_path(target);
    }
    window.present();

    // Automated runs open the Properties dialog without pointer automation.
    // Test infrastructure only: nothing happens unless the variable is set.
    if let Some(target) = std::env::var_os("DELIMA_FILES_AUTO_PROPERTIES") {
        let target = std::path::PathBuf::from(target);
        let view = Rc::clone(&window);
        gtk::glib::timeout_add_local_once(std::time::Duration::from_millis(200), move || {
            view.open_properties_at(&target);
        });
    }
}

/// Makes sure the window exists, activating the GApplication if needed.
fn ensure_window(application: &gtk::Application) -> Option<Rc<FilesWindow>> {
    if let Some(window) = WINDOW.with(|slot| slot.borrow().clone()) {
        return Some(window);
    }
    // In `--gapplication-service` mode no window exists yet; activating the
    // application emits `activate`, which creates the window through the
    // handler installed in `main`.
    application.activate();
    WINDOW.with(|slot| slot.borrow().clone())
}

/// Executes a planned FileManager1 call using only the public window API.
fn apply_plan(window: &Rc<FilesWindow>, plan: &DispatchPlan) {
    for action in &plan.actions {
        match action {
            WindowAction::Reveal(path) => {
                window.reveal_path(path);
            }
            WindowAction::RevealFolder(path) => {
                window.reveal_folder(path);
            }
            WindowAction::Properties(path) => {
                window.open_properties_at(path);
            }
        }
    }
    if plan.present {
        window.present();
    }
}

/// Exports `org.freedesktop.FileManager1` on the session bus.
///
/// Never fatal: another file manager may own the name, which is normal on a
/// mixed desktop, and the window keeps working either way.
fn export_file_manager1(application: &gtk::Application) {
    let Some(connection) =
        gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE).ok()
    else {
        return;
    };
    let Ok(node) = gio::DBusNodeInfo::for_xml(FILE_MANAGER1_XML) else {
        return;
    };
    let Some(interface) = node.lookup_interface(delima_files::FILE_MANAGER1_NAME) else {
        return;
    };
    // Keep the node alive for the whole process: the registration borrows the
    // interface description derived from it.
    NODE.with(|slot| *slot.borrow_mut() = Some(node));

    let unique = connection
        .unique_name()
        .map(|name| name.to_string())
        .unwrap_or_default();

    let app = application.clone();
    // Register the object before requesting the name: a client that sees the
    // name appear must find the interface already exported.
    let Ok(registration) = connection
        .register_object(delima_files::FILE_MANAGER1_PATH, &interface)
        .method_call(
            move |_connection, _sender, _path, _interface, method, parameters, invocation| {
                // `Notify`-style argument lists arrive as an `(as s)` tuple; read
                // the first member and tolerate a malformed payload.
                let uris: Vec<String> = parameters
                    .get::<(Vec<String>, String)>()
                    .map(|(uris, _)| uris)
                    .unwrap_or_default();
                let Some(request) = Request::from_call(method, uris) else {
                    invocation.return_error(
                        gio::IOErrorEnum::NotSupported,
                        &format!("{method} is not implemented"),
                    );
                    return;
                };
                let plan = match DispatchPlan::from_request(&request) {
                    Ok(plan) => plan,
                    Err(error) => {
                        eprintln!("delima-files: {method}: {}", error.message());
                        invocation.return_gerror(error);
                        return;
                    }
                };
                let Some(window) = ensure_window(&app) else {
                    invocation.return_error(
                        gio::IOErrorEnum::Failed,
                        "The File Manager window could not be activated",
                    );
                    return;
                };
                apply_plan(&window, &plan);
                invocation.return_value(Some(&().to_variant()));
            },
        )
        .build()
    else {
        return;
    };

    // Claim `org.freedesktop.FileManager1` only when it is free. `DO_NOT_QUEUE`
    // keeps us out of a queue behind an existing owner (for example Nautilus)
    // and the absence of `REPLACE` guarantees we never take the name away from
    // another file manager. `ALLOW_REPLACEMENT` still lets a desktop file
    // manager explicitly reclaim the name if it starts later. Our own reveal
    // callers use `delima-files --select` and the unique `io.delima.DelimaFiles`
    // instance, so they keep working even when another owner holds this name.
    let flags =
        gio::BusNameOwnerFlags::ALLOW_REPLACEMENT | gio::BusNameOwnerFlags::DO_NOT_QUEUE;
    gio::bus_own_name_on_connection(
        &connection,
        delima_files::FILE_MANAGER1_NAME,
        flags,
        |_connection, _name| {},
        |_connection, _name| {},
    );
    // Our own application name is what single-instance behaviour keys on, so it
    // is always claimed. A second launch then finds this instance and forwards
    // its request instead of opening a duplicate window.
    gio::bus_own_name_on_connection(
        &connection,
        delima_files::APP_ID,
        gio::BusNameOwnerFlags::NONE,
        |_connection, _name| {},
        |_connection, _name| {},
    );
    // Publish the unique name so a client can address this instance directly.
    if let Some(path) = std::env::var_os("DELIMA_FILES_PROBE") {
        let line = format!("bus={unique}\n");
        let _ = std::fs::write(path, line);
    }

    // The export must outlive this function for as long as the process runs.
    // `RegistrationId` has no `Drop`, so keeping it in a `static` is exactly the
    // lifetime the interface needs; the connection is kept the same way because
    // dropping it would unexport the object.
    REGISTRATION.with(|slot| *slot.borrow_mut() = Some(registration));
    CONNECTION.with(|slot| *slot.borrow_mut() = Some(connection));
}

/// Sends a reveal/open request to an instance already owning our bus name.
///
/// Returns `Ok(true)` when a running instance accepted it and this process
/// should exit without opening a second window, `Ok(false)` when no instance
/// owns the name, and an error only when an owner exists but rejected the call.
fn forward_to_running_instance(method: &str, target: &Path) -> Result<bool, glib::Error> {
    let Ok(connection) = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE)
    else {
        return Ok(false);
    };
    // Forward only to *our* instance. The well-known
    // `org.freedesktop.FileManager1` name may be owned by another desktop file
    // manager on a mixed desktop, so key the check on our application id.
    // This path is what keeps Open Folder/Reveal in DELIMA independent of the
    // well-known name's owner.
    let owner = connection
        .call_sync(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "GetNameOwner",
            Some(&(delima_files::APP_ID,).to_variant()),
            None,
            gio::DBusCallFlags::NONE,
            -1,
            gio::Cancellable::NONE,
        )
        .ok()
        .and_then(|reply| reply.get::<(String,)>())
        .map(|(owner,)| owner);
    let Some(owner) = owner else {
        return Ok(false);
    };
    // Address the owner's unique name, which is where we exported the object.
    let uri = delima_files::ops::file_uri(&normalize(target));
    connection
        .call_sync(
            Some(owner.as_str()),
            delima_files::FILE_MANAGER1_PATH,
            delima_files::FILE_MANAGER1_NAME,
            method,
            Some(&((vec![uri]), String::new()).to_variant()),
            None,
            gio::DBusCallFlags::NONE,
            -1,
            gio::Cancellable::NONE,
        )
        .map(|_| true)
}

/// The folder a launch should open, for tests.
pub fn start_folder(options: &Options) -> PathBuf {
    options.start_path()
}

/// Parses `--select` targets the way `main` does, exposed for tests.
pub fn select_target(options: &Options) -> Option<PathBuf> {
    options.select.clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_folder_follows_select() {
        let options = Options::parse(
            ["--select", "/tmp/example/dir/file.txt"]
                .iter()
                .map(|arg| arg.to_string()),
        );
        assert_eq!(start_folder(&options), PathBuf::from("/tmp/example/dir"));
        assert_eq!(
            select_target(&options),
            Some(PathBuf::from("/tmp/example/dir/file.txt"))
        );
    }

    #[test]
    fn start_folder_defaults_to_home() {
        let options = Options::default();
        assert_eq!(start_folder(&options), glib::home_dir());
    }

    #[test]
    fn decode_args_turns_file_uris_into_paths_in_every_position() {
        assert_eq!(
            decode_args(
                [
                    "--select",
                    "file:///tmp/my%20file.txt",
                    "--path=file:///tmp/other%20dir",
                    "file:///tmp/third%20item",
                ]
                .iter()
                .map(|arg| (*arg).to_string())
            ),
            vec![
                "--select".to_string(),
                "/tmp/my file.txt".to_string(),
                "--path=/tmp/other dir".to_string(),
                "/tmp/third item".to_string(),
            ]
        );
        // Non-`file://` arguments pass through untouched.
        assert_eq!(
            decode_args(["--select", "/tmp/plain path"].iter().map(|arg| (*arg).to_string())),
            vec!["--select".to_string(), "/tmp/plain path".to_string()]
        );
    }

    #[test]
    fn plain_paths_and_path_flag_are_forwarded() {
        let scratch = std::env::temp_dir().join(format!(
            "delima-files-forward-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&scratch);
        std::fs::create_dir_all(&scratch).expect("scratch directory");
        let file = scratch.join("item.txt");
        std::fs::write(&file, "").expect("scratch file");

        let folder = Options::parse([scratch.display().to_string()]);
        assert_eq!(
            forward_target(&folder),
            Some(("ShowFolders", normalize(&scratch)))
        );

        let via_path = Options::parse(["--path".to_string(), scratch.display().to_string()]);
        assert_eq!(
            forward_target(&via_path),
            Some(("ShowFolders", normalize(&scratch)))
        );

        let via_file = Options::parse([file.display().to_string()]);
        assert_eq!(
            forward_target(&via_file),
            Some(("ShowItems", normalize(&file)))
        );

        let selected = Options::parse(["--select".to_string(), file.display().to_string()]);
        assert_eq!(
            forward_target(&selected),
            Some(("ShowItems", normalize(&file)))
        );

        let _ = std::fs::remove_dir_all(&scratch);
    }
}
