//! `org.freedesktop.Notifications` server for the shell.
//!
//! The shell owns the session bus name and exports the interface, so any
//! application that calls `Notify` reaches the desktop's own feed instead of a
//! separate daemon. Everything is event-driven: GLib dispatches method calls
//! and the replies are written straight back on the connection — no polling and
//! no thread.
//!
//! Protocol data (capabilities, hint parsing, action pairing, the file-manager
//! fallback) lives in [`delima_system::notifications`] and is unit-tested there.
//! This module only wires it to the bus.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gtk::gio;
use gtk::glib;
use gtk::prelude::*;

use delima_system::notifications::{
    self as protocol, FileOpen, IncomingNotification, close_reason,
};

/// The D-Bus description of the interface this server exports.
///
/// Written as XML because `DBusInterfaceInfo` has no builder binding; the
/// signatures must match `Notify`/`CloseNotification` exactly or clients get a
/// marshalling error instead of a notification.
const INTERFACE_XML: &str = r#"
<node>
  <interface name="org.freedesktop.Notifications">
    <method name="GetCapabilities">
      <arg type="as" direction="out"/>
    </method>
    <method name="GetServerInformation">
      <arg type="s" direction="out"/>
      <arg type="s" direction="out"/>
      <arg type="s" direction="out"/>
      <arg type="s" direction="out"/>
    </method>
    <method name="Notify">
      <arg type="s" direction="in"/>
      <arg type="u" direction="in"/>
      <arg type="s" direction="in"/>
      <arg type="s" direction="in"/>
      <arg type="s" direction="in"/>
      <arg type="as" direction="in"/>
      <arg type="a{sv}" direction="in"/>
      <arg type="i" direction="in"/>
      <arg type="u" direction="out"/>
    </method>
    <method name="CloseNotification">
      <arg type="u" direction="in"/>
    </method>
    <signal name="NotificationClosed">
      <arg type="u"/>
      <arg type="u"/>
    </signal>
    <signal name="ActionInvoked">
      <arg type="u"/>
      <arg type="s"/>
    </signal>
  </interface>
</node>
"#;

/// What the server reports back to the shell when the bus delivers something.
///
/// The shell turns these into UI updates; the server itself never touches a
/// widget, so it can be driven in a test without a window.
#[derive(Clone, Debug)]
pub enum Event {
    /// A `Notify` call arrived and was accepted under `id`.
    Received {
        /// Id assigned to (or reused for) the notification.
        id: u32,
        /// The unpacked call.
        notification: IncomingNotification,
    },
    /// `CloseNotification` asked for `id` to be removed.
    Closed {
        /// Id that was closed.
        id: u32,
        /// Why it closed (a [`close_reason`] value).
        reason: u32,
    },
    /// The user activated `action` on `id`.
    Action {
        /// Id the action belongs to.
        id: u32,
        /// The action key, e.g. `open` or `default`.
        action: String,
    },
}

/// Shared state between the D-Bus callbacks and the shell.
struct Shared {
    /// Next id to hand out when `replaces_id` is 0.
    next_id: Cell<u32>,
    /// Ids currently known to the server, newest last.
    live: RefCell<Vec<u32>>,
    /// Set once the well-known name is owned by someone else.
    ///
    /// This only reports the state; it must never gate the object. Another
    /// daemon holding `org.freedesktop.Notifications` (the normal case in a
    /// nested session) means *our* name request lost, not that the exported
    /// object stopped answering on this connection's unique name.
    lost: Cell<bool>,
}

/// A running notification server.
///
/// Dropping it unregisters the object and releases the bus name, so a second
/// shell instance (or a test) can own `org.freedesktop.notifications` again.
pub struct Server {
    connection: gio::DBusConnection,
    /// Kept alive: the registration borrows the interface info derived from it.
    _node: gio::DBusNodeInfo,
    shared: Rc<Shared>,
    /// Event sink shared with the method-call handler.
    on_event: Option<Rc<dyn Fn(Event)>>,
    /// Object registration; unregistered on drop by `unregister_object`.
    ///
    /// `Option` because the ids are not `Clone` and `Drop` must consume them.
    registration: Option<gio::RegistrationId>,
    /// Name owner; released on drop by `bus_unown_name`.
    owner: Option<gio::OwnerId>,
}

impl Server {
    /// Starts the server, reporting every event to `on_event`.
    ///
    /// Returns `None` when the shell must not serve notifications: under the
    /// mock/self-test/verify harnesses, when no session bus is reachable, or
    /// when another daemon already owns the name. None of those is an error —
    /// the desktop simply keeps whatever daemon it had.
    pub fn start(on_event: impl Fn(Event) + 'static) -> Option<Self> {
        if !Self::should_serve() {
            return None;
        }
        let connection = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE).ok()?;

        // `lookup_interface` returns a reference-counted wrapper that keeps the
        // node alive, so the registration may outlive this scope.
        let node = gio::DBusNodeInfo::for_xml(INTERFACE_XML).ok()?;
        let interface = node.lookup_interface(protocol::INTERFACE)?;

        let shared = Rc::new(Shared {
            next_id: Cell::new(1),
            live: RefCell::new(Vec::new()),
            lost: Cell::new(false),
        });
        let on_event: Rc<dyn Fn(Event)> = Rc::new(on_event);

        // The object is exported before the name is requested: a client that
        // sees the name appear must find the interface already there.
        let callback_shared = shared.clone();
        let callback_events = on_event.clone();
        let callback_connection = connection.clone();
        let registration = connection
            .register_object(protocol::OBJECT_PATH, &interface)
            .method_call(
                move |_connection, _sender, _path, _interface, method, params, invocation| {
                    match method {
                        "GetCapabilities" => {
                            let capabilities: Vec<&str> = protocol::CAPABILITIES.to_vec();
                            invocation.return_value(Some(&(capabilities,).to_variant()));
                        }
                        "GetServerInformation" => {
                            let (name, vendor, version, spec) = protocol::SERVER_INFORMATION;
                            invocation
                                .return_value(Some(&(name, vendor, version, spec).to_variant()));
                        }
                        "Notify" => {
                            let Some(notification) = parse_notify(&params) else {
                                invocation.return_error(
                                    gio::IOErrorEnum::InvalidArgument,
                                    "Notify arguments did not match the specification",
                                );
                                return;
                            };
                            let id = callback_shared.resolve_id(notification.replaces_id);
                            callback_shared.remember(id);
                            invocation.return_value(Some(&(id,).to_variant()));
                            callback_events(Event::Received { id, notification });
                        }
                        "CloseNotification" => {
                            let Some(id) = params.child_value(0).get::<u32>() else {
                                invocation.return_error(
                                    gio::IOErrorEnum::InvalidArgument,
                                    "CloseNotification expects a single u32",
                                );
                                return;
                            };
                            callback_shared.forget(id);
                            invocation.return_value(None);
                            // The specification asks for the signal even when the
                            // id was unknown, so a client can stop tracking it.
                            emit_closed(&callback_connection, id, close_reason::CLOSED_BY_CALL);
                            callback_events(Event::Closed {
                                id,
                                reason: close_reason::CLOSED_BY_CALL,
                            });
                        }
                        other => {
                            invocation.return_error(
                                gio::IOErrorEnum::NotSupported,
                                &format!("{other} is not implemented"),
                            );
                        }
                    }
                },
            )
            .build()
            .ok()?;

        // Own the name last. `NameLost` is not a failure worth logging: in a
        // nested session the host's daemon usually keeps it.
        let lost_shared = shared.clone();
        let owner = gio::bus_own_name_on_connection(
            &connection,
            protocol::BUS_NAME,
            gio::BusNameOwnerFlags::NONE,
            |_connection, _name| {},
            move |_connection, _name| lost_shared.lost.set(true),
        );

        Some(Self {
            connection,
            _node: node,
            shared,
            on_event: Some(on_event),
            registration: Some(registration),
            owner: Some(owner),
        })
    }

    /// Whether this process should serve notifications at all.
    ///
    /// The harnesses must not take the desktop's notification name: a verify
    /// run that owned it would swallow the user's real notifications. The
    /// `DELIMA_NOTIFY_DBUS` override is the one way to ask for the server
    /// anyway, which is how a verification run exercises the real bus path
    /// without touching the desktop's daemon.
    #[must_use]
    pub fn should_serve() -> bool {
        match std::env::var("DELIMA_NOTIFY_DBUS").ok().as_deref() {
            // Explicit opt-out, and the default for every harness.
            Some("0") | Some("off") | Some("false") => false,
            // Explicit opt-in: the server runs even under a harness, which is
            // what a verification run needs to reach the real interface.
            Some("1") | Some("on") | Some("true") => true,
            Some(_) => true,
            // No override: serve normally, but never inside a harness.
            None => !delima_system::mock(),
        }
    }

    /// Whether the name was taken away from us.
    ///
    /// Reported by the verify harness: a nested session is expected to lose it.
    #[must_use]
    pub fn lost(&self) -> bool {
        self.shared.lost.get()
    }

    /// Ids the server believes are live.
    #[must_use]
    pub fn live_ids(&self) -> Vec<u32> {
        self.shared.live.borrow().clone()
    }

    /// Emits `NotificationClosed(id, reason)`.
    pub fn close(&self, id: u32, reason: u32) {
        self.shared.forget(id);
        emit_closed(&self.connection, id, reason);
    }

    /// Emits `ActionInvoked(id, action)` and reports the action to the shell.
    ///
    /// The UI click and a client-initiated action end up on the same path, so
    /// "open in file manager" behaves identically either way.
    pub fn invoke_action(&self, id: u32, action: &str) {
        emit_action(&self.connection, id, action);
        if let Some(on_event) = self.on_event.as_ref() {
            on_event(Event::Action {
                id,
                action: action.to_string(),
            });
        }
    }

    /// The session bus this server is bound to.
    #[must_use]
    pub fn connection(&self) -> &gio::DBusConnection {
        &self.connection
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        // Release the name before the object so no client can call an
        // interface that is already gone.
        if let Some(owner) = self.owner.take() {
            gio::bus_unown_name(owner);
        }
        if let Some(registration) = self.registration.take() {
            let _ = self.connection.unregister_object(registration);
        }
    }
}

impl Shared {
    /// The id to use for an incoming notification.
    ///
    /// A `replaces_id` we still hold is reused, which is how a client updates a
    /// progress notification in place. Anything else gets a fresh id.
    fn resolve_id(&self, replaces_id: u32) -> u32 {
        if replaces_id != 0 && self.live.borrow().contains(&replaces_id) {
            return replaces_id;
        }
        let id = self.next_id.get();
        self.next_id.set(id.wrapping_add(1).max(1));
        id
    }

    fn remember(&self, id: u32) {
        let mut live = self.live.borrow_mut();
        if !live.contains(&id) {
            live.push(id);
        }
        // The specification caps nothing, but a runaway client should not grow
        // this forever; the shell's store keeps the visible history.
        if live.len() > 256 {
            live.remove(0);
        }
    }

    fn forget(&self, id: u32) {
        self.live.borrow_mut().retain(|live| *live != id);
    }
}

/// Unpacks a `Notify` parameter tuple into [`IncomingNotification`].
///
/// Kept separate from the bus callback so the exact argument order and the hint
/// names can be tested without a connection.
#[must_use]
pub fn parse_notify(params: &glib::Variant) -> Option<IncomingNotification> {
    // `child_value` asserts on a non-container, so a malformed call must be
    // rejected here rather than panicking inside glib.
    if !params.is_container() || params.n_children() < 8 {
        return None;
    }
    let app_name: String = params.child_value(0).get()?;
    let replaces_id: u32 = params.child_value(1).get()?;
    let app_icon: String = params.child_value(2).get()?;
    let summary: String = params.child_value(3).get()?;
    let body: String = params.child_value(4).get()?;
    let actions: Vec<String> = params.child_value(5).get()?;
    let hints = params.child_value(6);
    let expire_timeout: i32 = params.child_value(7).get()?;

    // Hints are `a{sv}`: the payload sits one level below the `v`, so a plain
    // `get::<String>` on the raw entry fails. `VariantDict::lookup_value`
    // unwraps it.
    let dict = glib::VariantDict::new(Some(&hints));
    let hint = |name: &str| -> Option<String> {
        dict.lookup_value(name, None)
            .and_then(|value| value.get::<String>())
    };

    let file = protocol::file_from_hints(hint("x-delima-file").as_deref(), &body, &app_icon);

    Some(IncomingNotification {
        app_name,
        replaces_id,
        app_icon,
        summary,
        body,
        actions: protocol::parse_actions(&actions),
        expire_timeout,
        file,
        desktop_entry: hint("desktop-entry"),
        urgency: protocol::Urgency::parse(urgency_hint(&dict)),
    })
}

/// Reads the `urgency` hint, which clients send as a `y` (byte).
///
/// A missing or mistyped hint is routine: an urgency byte is a courtesy, not a
/// contract, so a client that sends a string must not silence its own cue.
fn urgency_hint(dict: &glib::VariantDict) -> u8 {
    dict.lookup_value("urgency", None)
        .and_then(|value| value.get::<u8>())
        .unwrap_or(1)
}

fn emit_closed(connection: &gio::DBusConnection, id: u32, reason: u32) {
    let _ = connection.emit_signal(
        None,
        protocol::OBJECT_PATH,
        protocol::INTERFACE,
        "NotificationClosed",
        Some(&(id, reason).to_variant()),
    );
}

fn emit_action(connection: &gio::DBusConnection, id: u32, action: &str) {
    let _ = connection.emit_signal(
        None,
        protocol::OBJECT_PATH,
        protocol::INTERFACE,
        "ActionInvoked",
        Some(&(id, action).to_variant()),
    );
}

/// Picks how "Open in File Manager" should reveal `path`.
///
/// Kept as a named step so the exact target (the saved PNG, not just its
/// parent folder) and the fallback order remain unit-testable without a bus.
#[must_use]
pub(crate) fn file_open_plan(path: &str, has_file_manager: bool, delima_files: bool) -> FileOpen {
    protocol::open_in_file_manager(path, has_file_manager, delima_files)
}

/// Carries out "Open in File Manager" for `path` without blocking the UI.
///
/// Asks the session bus asynchronously whether
/// `org.freedesktop.FileManager1` is present, then either calls `ShowItems`
/// async so a real file manager highlights the item or spawns
/// `delima-files --select` / `xdg-open` as a subprocess. Every failure falls
/// back to a direct command rather than blocking or losing the click.
/// Picks how to reveal `path`, preferring `delima-files --select` when our
/// own file manager is installed even if a generic bus service exists.
fn preferred_file_open_plan(path: &str, has_file_manager: bool, delima_files: bool) -> FileOpen {
    if delima_files {
        file_open_plan(path, false, true)
    } else {
        file_open_plan(path, has_file_manager, false)
    }
}

/// The portable last-resort command for revealing `path`: `xdg-open` on its
/// containing directory.
pub(crate) fn parent_open_command(path: &str) -> delima_system::Command {
    delima_system::Command::new("xdg-open", [protocol::parent_directory(path)])
}

/// The command to try when `failed` could not open the file manager.
///
/// An `xdg-open` failure has no further fallback; otherwise open the parent
/// directory with `xdg-open`.
pub(crate) fn failed_launch_fallback(
    path: &str,
    failed: &delima_system::Command,
) -> Option<delima_system::Command> {
    if failed.program == "xdg-open" {
        None
    } else {
        Some(parent_open_command(path))
    }
}

fn apply_file_open_plan(
    connection: gio::DBusConnection,
    path: String,
    has_file_manager: bool,
    delima_files: bool,
) {
    match preferred_file_open_plan(&path, has_file_manager, delima_files) {
        FileOpen::ShowItems(item) => {
            let (items, startup) = protocol::show_items_arguments(&item);
            connection.call(
                Some(protocol::FILE_MANAGER_INTERFACE),
                protocol::FILE_MANAGER_PATH,
                protocol::FILE_MANAGER_INTERFACE,
                "ShowItems",
                Some(&(items, startup).to_variant()),
                None,
                // Allow D-Bus activation: `org.freedesktop.FileManager1` is
                // backed by delima-files' .service file, so NO_AUTO_START
                // would fail whenever no instance is running yet.
                gio::DBusCallFlags::NONE,
                -1,
                gio::Cancellable::NONE,
                move |result| match result {
                    Ok(_) => {
                        eprintln!("delima-shell: opened {item} via ShowItems");
                    }
                    Err(error) => {
                        eprintln!("delima-shell: ShowItems({item}) failed: {error}");
                        let fallback = parent_open_command(&item);
                        eprintln!("delima-shell: falling back to {}", fallback.display());
                        spawn_command(fallback, &item);
                    }
                },
            );
        }
        FileOpen::Run(command) => {
            let display = spawn_command(command, &path);
            eprintln!("delima-shell: opening {path} via {display}");
        }
    }
}

pub fn open_in_file_manager(connection: &gio::DBusConnection, path: &str) {
    let connection = connection.clone();
    let query_connection = connection.clone();
    let path = path.to_string();
    let delima_files = delima_system::tool_available("delima-files");
    connection.call(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
        "NameHasOwner",
        Some(&(protocol::FILE_MANAGER_INTERFACE,).to_variant()),
        Some(glib::VariantTy::new("(b)").expect("valid type")),
        gio::DBusCallFlags::NONE,
        500,
        gio::Cancellable::NONE,
        move |result| {
            let has_owner = match result {
                Ok(reply) => reply.child_value(0).get::<bool>().unwrap_or(false),
                Err(error) => {
                    eprintln!(
                        "delima-shell: could not query {}.NameHasOwner: {error}",
                        protocol::FILE_MANAGER_INTERFACE
                    );
                    false
                }
            };
            if has_owner {
                apply_file_open_plan(query_connection.clone(), path.clone(), true, delima_files);
                return;
            }
            // No live owner yet. The well-known name is still usable when a
            // service file (delima-files --gapplication-service) advertises
            // it, because ShowItems below is allowed to auto-start the service.
            let callback_connection = query_connection.clone();
            let callback_path = path.clone();
            query_connection.call(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                "org.freedesktop.DBus",
                "ListActivatableNames",
                None,
                Some(glib::VariantTy::new("(as)").expect("valid type")),
                gio::DBusCallFlags::NONE,
                500,
                gio::Cancellable::NONE,
                move |result| {
                    let activatable = match result {
                        Ok(reply) => reply
                            .child_value(0)
                            .get::<Vec<String>>()
                            .map(|names| {
                                names
                                    .iter()
                                    .any(|name| name == protocol::FILE_MANAGER_INTERFACE)
                            })
                            .unwrap_or(false),
                        Err(error) => {
                            eprintln!(
                                "delima-shell: could not query org.freedesktop.DBus.ListActivatableNames: {error}"
                            );
                            false
                        }
                    };
                    apply_file_open_plan(
                        callback_connection,
                        callback_path,
                        activatable,
                        delima_files,
                    );
                },
            );
        },
    );
}

/// Spawns a detached file-manager command, falling back to `xdg-open` on the
/// parent directory if the primary launcher cannot run or exits non-zero.
///
/// Returns the display string of the primary command for logging.
pub(crate) fn spawn_command(command: delima_system::Command, path: &str) -> String {
    let display = command.display();
    let fallback = failed_launch_fallback(path, &command);
    let path_text = path.to_string();
    let argv: Vec<std::ffi::OsString> = std::iter::once(std::ffi::OsString::from(command.program))
        .chain(command.args)
        .collect();
    let borrowed: Vec<&std::ffi::OsStr> = argv.iter().map(std::ffi::OsString::as_os_str).collect();
    let launcher = gio::SubprocessLauncher::new(
        gio::SubprocessFlags::STDOUT_SILENCE | gio::SubprocessFlags::STDERR_SILENCE,
    );
    crate::layer_preload::sanitize_gio_launcher(&launcher);
    match launcher.spawn(&borrowed) {
        Ok(process) => {
            let label = display.clone();
            process.wait_check_async(gio::Cancellable::NONE, move |result| {
                if let Err(error) = result {
                    eprintln!("delima-shell: {label} failed to open {path_text}: {error}");
                    if let Some(fallback) = fallback {
                        eprintln!("delima-shell: falling back to {}", fallback.display());
                        spawn_command(fallback, &path_text);
                    } else {
                        eprintln!("delima-shell: no further file-manager fallback for {path_text}");
                    }
                }
            });
        }
        Err(error) => {
            eprintln!("delima-shell: could not run {display} to open {path}: {error}");
            if let Some(fallback) = fallback {
                eprintln!("delima-shell: falling back to {}", fallback.display());
                spawn_command(fallback, path);
            } else {
                eprintln!("delima-shell: no further file-manager fallback for {path}");
            }
        }
    }
    display
}

/// Launches a planned `Open Folder` command with the standard failure fallback.
pub(crate) fn launch_open_command(command: delima_system::Command, path: &str) {
    let display = spawn_command(command, path);
    eprintln!("delima-shell: launching {display} for {path}");
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds a `Notify` argument tuple the way a client marshals it.
    ///
    /// One argument per `Notify` parameter, so the call sites read like the
    /// specification.
    #[allow(clippy::too_many_arguments)]
    fn notify_params(
        app_name: &str,
        replaces_id: u32,
        icon: &str,
        summary: &str,
        body: &str,
        actions: &[&str],
        hints: &[(&str, glib::Variant)],
        expire_timeout: i32,
    ) -> glib::Variant {
        let actions: Vec<String> = actions.iter().map(|value| (*value).to_string()).collect();
        let dict = glib::VariantDict::new(None);
        for (name, value) in hints {
            dict.insert_value(name, value);
        }
        let hints = dict.end();
        // `(susssasa{sv}i)` exactly: building this from a tuple would wrap the
        // hints in a `v`, which no client sends.
        glib::Variant::tuple_from_iter([
            app_name.to_variant(),
            replaces_id.to_variant(),
            icon.to_variant(),
            summary.to_variant(),
            body.to_variant(),
            actions.to_variant(),
            hints,
            expire_timeout.to_variant(),
        ])
    }

    #[test]
    fn a_notify_call_is_unpacked_in_specification_order() {
        let params = notify_params(
            "Files",
            0,
            "folder-symbolic",
            "Copied 3 files",
            "to /home/user/Documents",
            &["open", "Open in File Manager", "default", ""],
            &[("x-delima-file", "/home/user/Documents/a.txt".to_variant())],
            4000,
        );
        let notification = parse_notify(&params).expect("parsed");
        assert_eq!(notification.app_name, "Files");
        assert_eq!(notification.summary, "Copied 3 files");
        assert_eq!(notification.expire_timeout, 4000);
        // `default` is dropped from the buttons but still reachable.
        assert_eq!(notification.default_action(), Some("default"));
        assert_eq!(
            notification.buttons(),
            vec![("open".to_string(), "Open in File Manager".to_string())]
        );
        assert_eq!(
            notification.file.as_deref(),
            Some("/home/user/Documents/a.txt")
        );
    }

    #[test]
    fn a_short_argument_list_is_rejected_rather_than_panicking() {
        // A malformed call must be answered with an error, not a crash: this is
        // the case a fuzzing client or a bad binding produces.
        assert!(parse_notify(&(1, 2).to_variant()).is_none());
        assert!(parse_notify(&glib::Variant::from(0u32)).is_none());
    }

    #[test]
    fn a_file_is_found_from_the_body_when_no_hint_is_sent() {
        let params = notify_params(
            "Archive Manager",
            0,
            "",
            "Extracted",
            "Created /tmp/out/report.pdf",
            &[],
            &[],
            -1,
        );
        let notification = parse_notify(&params).expect("parsed");
        assert_eq!(notification.file.as_deref(), Some("/tmp/out/report.pdf"));
        // `-1` means the server decides.
        assert_eq!(notification.toast_timeout_ms(), 5_000);
    }

    #[test]
    fn hints_survive_the_variant_wrapper() {
        // Hints are `a{sv}`: the payload sits one level below the `v`. A
        // `lookup::<String>` on the raw dict value silently fails here, which is
        // exactly how the MPRIS metadata bug looked.
        let params = notify_params(
            "Files",
            0,
            "",
            "Ready",
            "",
            &[],
            &[
                ("desktop-entry", "org.gnome.Nautilus".to_variant()),
                ("x-delima-file", "/tmp/item".to_variant()),
            ],
            0,
        );
        let notification = parse_notify(&params).expect("parsed");
        assert_eq!(
            notification.desktop_entry.as_deref(),
            Some("org.gnome.Nautilus")
        );
        assert_eq!(notification.file.as_deref(), Some("/tmp/item"));
    }

    #[test]
    fn the_harness_stays_out_of_the_way_unless_asked() {
        // A verify run that took the name would swallow the user's real
        // notifications, so the default under a harness is "do not serve".
        // The explicit override is what lets a verification run reach the real
        // interface on purpose.
        if delima_system::mock() && std::env::var_os("DELIMA_NOTIFY_DBUS").is_none() {
            assert!(!Server::should_serve());
        }
        if std::env::var("DELIMA_NOTIFY_DBUS").ok().as_deref() == Some("0") {
            assert!(!Server::should_serve());
        }
    }

    /// Calls one method asynchronously and runs the loop until it answers.
    ///
    /// `call_sync` cannot be used: the server is registered on this very
    /// connection, so blocking the thread would stop the loop from ever
    /// dispatching the incoming call.
    fn call(
        connection: &gio::DBusConnection,
        destination: &str,
        method: &str,
        parameters: Option<&glib::Variant>,
        reply_type: &str,
    ) -> Result<glib::Variant, glib::Error> {
        let slot: Rc<RefCell<Option<Result<glib::Variant, glib::Error>>>> =
            Rc::new(RefCell::new(None));
        let sink = slot.clone();
        connection.call(
            Some(destination),
            protocol::OBJECT_PATH,
            protocol::INTERFACE,
            method,
            parameters,
            Some(glib::VariantTy::new(reply_type).expect("valid type")),
            gio::DBusCallFlags::NONE,
            5000,
            gio::Cancellable::NONE,
            move |result| {
                *sink.borrow_mut() = Some(result);
            },
        );
        let context = glib::MainContext::default();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while slot.borrow().is_none() && std::time::Instant::now() < deadline {
            while context.pending() {
                let _ = context.iteration(false);
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        slot.borrow_mut()
            .take()
            .unwrap_or_else(|| Err(glib::Error::new(gio::IOErrorEnum::TimedOut, method)))
    }

    /// Runs the loop until `done` returns true or the deadline passes.
    fn pump(done: impl Fn() -> bool) -> bool {
        let context = glib::MainContext::default();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !done() && std::time::Instant::now() < deadline {
            while context.pending() {
                let _ = context.iteration(false);
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        done()
    }

    /// A full round trip over a real session bus.
    ///
    /// This is the only test that proves the interface XML, the argument
    /// marshalling and the signals agree with each other; a client library
    /// rejects a wrong signature before our code ever runs.
    #[gtk::test]
    fn notify_close_and_action_round_trip_over_the_session_bus() {
        // `gtk::init()` is process-global; another GTK test running in parallel
        // would race it and panic.
        let _gtk = crate::gtk_test_lock::lock();
        // Never take the desktop's name: the harness env forces this off, so
        // the test opts in explicitly and skips when it cannot own the name.
        if delima_system::mock() {
            eprintln!("mock harness; skipping the D-Bus round trip");
            return;
        }
        let events: Rc<RefCell<Vec<Event>>> = Rc::new(RefCell::new(Vec::new()));
        let sink = events.clone();
        let Some(server) = Server::start(move |event| sink.borrow_mut().push(event)) else {
            eprintln!("no session bus or the name is taken; skipping");
            return;
        };
        let connection = server.connection().clone();
        // A private well-known name would need its own registration, so the
        // call goes straight to the server's own unique name.
        let Some(destination) = connection.unique_name().map(|name| name.to_string()) else {
            eprintln!("no unique name; skipping");
            return;
        };

        let reply = call(&connection, &destination, "GetCapabilities", None, "(as)")
            .expect("GetCapabilities answered");
        let capabilities: Vec<String> = reply.child_value(0).get().expect("capabilities");
        assert!(capabilities.iter().any(|value| value == "body"));
        assert!(capabilities.iter().any(|value| value == "actions"));

        let reply = call(
            &connection,
            &destination,
            "GetServerInformation",
            None,
            "(ssss)",
        )
        .expect("GetServerInformation answered");
        assert_eq!(
            reply.child_value(0).get::<String>().expect("name"),
            "delima-shell"
        );
        assert_eq!(reply.child_value(3).get::<String>().expect("spec"), "1.2");

        // Notify: the id comes back and the event carries the parsed payload.
        let params = notify_params(
            "Files",
            0,
            "folder-symbolic",
            "Copied 2 files",
            "to /home/user/Documents",
            &["open", "Open in File Manager"],
            &[("x-delima-file", "/home/user/Documents".to_variant())],
            4000,
        );
        let reply = call(&connection, &destination, "Notify", Some(&params), "(u)")
            .expect("Notify answered");
        let id: u32 = reply.child_value(0).get().expect("id");
        assert!(id > 0, "Notify must return a usable id");
        assert_eq!(server.live_ids(), vec![id]);
        assert!(
            pump(|| !events.borrow().is_empty()),
            "the shell is told about the incoming notification"
        );
        let received = events.borrow().iter().find_map(|event| match event {
            Event::Received { id, notification } => Some((*id, notification.clone())),
            _ => None,
        });
        let (received_id, notification) = received.expect("a Received event");
        assert_eq!(received_id, id);
        assert_eq!(notification.summary, "Copied 2 files");
        assert_eq!(notification.file.as_deref(), Some("/home/user/Documents"));

        // A replacement reuses the id instead of allocating a second one.
        let replaced = call(
            &connection,
            &destination,
            "Notify",
            Some(&notify_params(
                "Files",
                id,
                "",
                "Copied 4 files",
                "",
                &[],
                &[],
                -1,
            )),
            "(u)",
        )
        .expect("Notify answered");
        assert_eq!(
            replaced.child_value(0).get::<u32>(),
            Some(id),
            "replaces_id must reuse the id"
        );

        // CloseNotification: answered, and the event reports the call reason.
        call(
            &connection,
            &destination,
            "CloseNotification",
            Some(&(id,).to_variant()),
            "()",
        )
        .expect("CloseNotification answered");
        assert!(server.live_ids().is_empty(), "a closed id is forgotten");
        assert!(
            pump(|| {
                events
                .borrow()
                .iter()
                .any(|event| matches!(event, Event::Closed { reason, .. } if *reason == close_reason::CLOSED_BY_CALL))
            }),
            "the shell is told about CloseNotification"
        );

        // Signals reach a subscriber: this is what a client listens for.
        let signals: Rc<RefCell<Vec<(String, u32)>>> = Rc::new(RefCell::new(Vec::new()));
        let seen = signals.clone();
        let subscription = connection.subscribe_to_signal(
            None,
            Some(protocol::INTERFACE),
            None,
            None,
            None,
            gio::DBusSignalFlags::NONE,
            move |signal| {
                let id = signal
                    .parameters
                    .child_value(0)
                    .get::<u32>()
                    .unwrap_or_default();
                seen.borrow_mut().push((signal.signal_name.to_string(), id));
            },
        );
        let reply = call(
            &connection,
            &destination,
            "Notify",
            Some(&notify_params("Files", 0, "", "Second", "", &[], &[], -1)),
            "(u)",
        )
        .expect("Notify answered");
        let fresh: u32 = reply.child_value(0).get().expect("id");
        server.invoke_action(fresh, "open");
        server.close(fresh, close_reason::DISMISSED);
        let both = pump(|| signals.borrow().len() >= 2);
        drop(subscription);

        let seen = signals.borrow();
        assert!(
            both && seen
                .iter()
                .any(|(member, id)| member == "ActionInvoked" && *id == fresh),
            "ActionInvoked must reach the client: {seen:?}"
        );
        assert!(
            seen.iter()
                .any(|(member, id)| member == "NotificationClosed" && *id == fresh),
            "NotificationClosed must reach the client: {seen:?}"
        );
    }

    #[test]
    fn file_open_plan_reveals_the_saved_file_and_falls_back() {
        use std::ffi::OsString;

        let saved = "/home/user/Pictures/Screenshots/Screenshot_2026-12-15_09-05-07.png";
        assert_eq!(
            file_open_plan(saved, true, true),
            FileOpen::ShowItems(saved.to_string()),
            "a bus file manager must receive the actual screenshot file"
        );

        match file_open_plan(saved, false, true) {
            FileOpen::Run(command) => {
                assert_eq!(command.program, "delima-files");
                assert_eq!(
                    command.args,
                    vec![OsString::from("--select"), OsString::from(saved)]
                );
            }
            other => panic!("expected delima-files fallback, got {other:?}"),
        }

        match file_open_plan(saved, false, false) {
            FileOpen::Run(command) => {
                assert_eq!(command.program, "xdg-open");
                assert_eq!(
                    command.args,
                    vec![OsString::from("/home/user/Pictures/Screenshots")]
                );
            }
            other => panic!("expected xdg-open parent fallback, got {other:?}"),
        }
    }

    #[test]
    fn delima_files_is_preferred_and_failures_fall_back_to_xdg_open_parent() {
        use std::ffi::OsString;

        let saved = "/home/user/Pictures/Screenshots/Screenshot_2026-12-15_09-05-07.png";
        let plan = preferred_file_open_plan(saved, true, true);
        match &plan {
            FileOpen::Run(command) => {
                assert_eq!(command.program, "delima-files");
                assert_eq!(
                    command.args,
                    vec![OsString::from("--select"), OsString::from(saved)],
                    "installed delima-files must highlight the saved PNG even when ShowItems exists"
                );
                let fallback = failed_launch_fallback(saved, command)
                    .expect("a failed delima-files launch must fall back");
                assert_eq!(fallback.program, "xdg-open");
                assert_eq!(
                    fallback.args,
                    vec![OsString::from("/home/user/Pictures/Screenshots")],
                    "fallback must open the parent directory"
                );
                assert!(
                    failed_launch_fallback(saved, &fallback).is_none(),
                    "xdg-open itself has no further fallback"
                );
            }
            other => panic!("expected delima-files plan, got {other:?}"),
        }

        match preferred_file_open_plan(saved, true, false) {
            FileOpen::ShowItems(item) => {
                assert_eq!(item, saved);
                let fallback = parent_open_command(&item);
                assert_eq!(fallback.program, "xdg-open");
                assert_eq!(
                    fallback.args,
                    vec![OsString::from("/home/user/Pictures/Screenshots")]
                );
            }
            other => panic!("expected ShowItems without delima-files, got {other:?}"),
        }
    }

    #[test]
    fn ids_are_assigned_and_reused_for_replacement() {
        let shared = Shared {
            next_id: Cell::new(1),
            live: RefCell::new(Vec::new()),
            lost: Cell::new(false),
        };
        let first = shared.resolve_id(0);
        shared.remember(first);
        assert_eq!(first, 1);

        // A fresh call gets the next id.
        let second = shared.resolve_id(0);
        shared.remember(second);
        assert_eq!(second, 2);

        // A replacement reuses the id the client still holds.
        assert_eq!(shared.resolve_id(first), first);
        // Replacing an id we no longer know allocates a new one.
        shared.forget(first);
        assert_ne!(shared.resolve_id(first), first);
    }
}
