//! Live probe of the ScreenCast backend on a private `dbus-daemon` session bus.
//!
//! Spawns its own daemon and opens connections by address, so it never
//! mutates `DBUS_SESSION_BUS_ADDRESS` or touches the user's bus. Skipped when
//! `dbus-daemon` is unavailable.

use std::cell::Cell;
use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::rc::Rc;
use std::time::{Duration, Instant};

use delima_gtk_unity::portal::{self, PortalService};
use delima_gtk_unity::screencast::{self, ScreenCastService};
use gtk::gio;
use gtk::glib;
use gtk::glib::prelude::ToVariant;
use gtk::glib::variant::ObjectPath;

struct Bus {
    child: Child,
    address: String,
}

impl Drop for Bus {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start_bus() -> Option<Bus> {
    let mut child = Command::new("dbus-daemon")
        .args(["--session", "--print-address", "--nofork"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let stdout = child.stdout.take()?;
    let mut reader = BufReader::new(stdout);
    let mut address = String::new();
    reader.read_line(&mut address).ok()?;
    let address = address.trim().to_string();
    if address.is_empty() {
        let _ = child.kill();
        return None;
    }
    Some(Bus { child, address })
}

fn connect(address: &str) -> gio::DBusConnection {
    gio::DBusConnection::for_address_sync(
        address,
        gio::DBusConnectionFlags::AUTHENTICATION_CLIENT
            | gio::DBusConnectionFlags::MESSAGE_BUS_CONNECTION,
        None,
        None::<&gio::Cancellable>,
    )
    .expect("connect to the private bus")
}

fn spin_until(
    context: &glib::MainContext,
    predicate: impl Fn() -> bool,
    timeout: Duration,
) -> bool {
    let started = Instant::now();
    while !predicate() && started.elapsed() < timeout {
        while context.pending() {
            let _ = context.iteration(false);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    predicate()
}

fn call(
    client: &gio::DBusConnection,
    path: &str,
    interface: &str,
    method: &str,
    parameters: Option<&glib::Variant>,
) -> Result<glib::Variant, glib::Error> {
    glib::MainContext::default().block_on(client.call_future(
        Some(portal::BUS_NAME),
        path,
        interface,
        method,
        parameters,
        None,
        gio::DBusCallFlags::NONE,
        5_000,
    ))
}

fn object_path(path: &str) -> ObjectPath {
    ObjectPath::try_from(path).expect("valid object path")
}

fn property(
    client: &gio::DBusConnection,
    path: &str,
    interface: &str,
    name: &str,
) -> glib::Variant {
    let reply = call(
        client,
        path,
        "org.freedesktop.DBus.Properties",
        "Get",
        Some(&(interface, name).to_variant()),
    )
    .unwrap_or_else(|error| panic!("Get {interface}.{name}: {error}"));
    reply
        .child_value(0)
        .get::<glib::Variant>()
        .expect("unbox property variant")
}

#[test]
fn screencast_exports_and_session_lifecycle_over_an_isolated_bus() {
    let Some(bus) = start_bus() else {
        eprintln!("dbus-daemon is not available; skipping the live screencast probe");
        return;
    };

    let server = connect(&bus.address);
    // Both interfaces share `/org/freedesktop/portal/desktop` on one connection.
    let _settings = PortalService::register(&server).expect("register settings portal");
    let screencast = ScreenCastService::register(&server).expect("register screencast portal");

    let acquired = Rc::new(Cell::new(false));
    let acquired_flag = acquired.clone();
    let owner = gio::bus_own_name_on_connection(
        &server,
        portal::BUS_NAME,
        gio::BusNameOwnerFlags::NONE,
        move |_, _| acquired_flag.set(true),
        |_, _| {},
    );
    let context = glib::MainContext::default();
    assert!(
        spin_until(&context, || acquired.get(), Duration::from_secs(5)),
        "the portal backend never acquired {}",
        portal::BUS_NAME
    );

    let client = connect(&bus.address);

    assert_eq!(
        property(
            &client,
            portal::OBJECT_PATH,
            screencast::INTERFACE,
            "AvailableSourceTypes"
        )
        .get::<u32>(),
        Some(screencast::AVAILABLE_SOURCE_TYPES)
    );
    assert_eq!(
        property(
            &client,
            portal::OBJECT_PATH,
            screencast::INTERFACE,
            "AvailableCursorModes"
        )
        .get::<u32>(),
        Some(screencast::AVAILABLE_CURSOR_MODES)
    );
    assert_eq!(
        property(
            &client,
            portal::OBJECT_PATH,
            screencast::INTERFACE,
            "version"
        )
        .get::<u32>(),
        Some(screencast::VERSION)
    );

    // CreateSession exports a Session object and returns its id.
    let session_handle = "/org/freedesktop/portal/desktop/session/test/s1";
    let reply = call(
        &client,
        portal::OBJECT_PATH,
        screencast::INTERFACE,
        "CreateSession",
        Some(
            &(
                object_path("/org/freedesktop/portal/desktop/request/test/create"),
                object_path(session_handle),
                "org.example.Test",
                HashMap::<String, glib::Variant>::new(),
            )
                .to_variant(),
        ),
    )
    .expect("CreateSession");
    let (response, results) = reply
        .get::<(u32, HashMap<String, glib::Variant>)>()
        .expect("decode CreateSession");
    assert_eq!(response, 0);
    assert!(
        results["session_id"]
            .get::<String>()
            .is_some_and(|id| !id.is_empty())
    );
    assert_eq!(
        property(
            &client,
            session_handle,
            screencast::SESSION_INTERFACE,
            "version"
        )
        .get::<u32>(),
        Some(1)
    );
    assert_eq!(screencast.session_count(), 1);

    // SelectSources stores the options; a missing session answers 2.
    let restore = screencast::encode_restore_data("DP-1");
    let mut options = HashMap::new();
    options.insert("types".to_string(), 1u32.to_variant());
    options.insert("multiple".to_string(), false.to_variant());
    options.insert("cursor_mode".to_string(), 2u32.to_variant());
    options.insert("persist_mode".to_string(), 2u32.to_variant());
    options.insert("restore_data".to_string(), restore);
    let reply = call(
        &client,
        portal::OBJECT_PATH,
        screencast::INTERFACE,
        "SelectSources",
        Some(
            &(
                object_path("/org/freedesktop/portal/desktop/request/test/select"),
                object_path(session_handle),
                "org.example.Test",
                options,
            )
                .to_variant(),
        ),
    )
    .expect("SelectSources");
    assert_eq!(reply.child_value(0).get::<u32>(), Some(0));

    let reply = call(
        &client,
        portal::OBJECT_PATH,
        screencast::INTERFACE,
        "SelectSources",
        Some(
            &(
                object_path("/org/freedesktop/portal/desktop/request/test/select2"),
                object_path("/org/freedesktop/portal/desktop/session/test/missing"),
                "org.example.Test",
                HashMap::<String, glib::Variant>::new(),
            )
                .to_variant(),
        ),
    )
    .expect("SelectSources missing session");
    assert_eq!(reply.child_value(0).get::<u32>(), Some(2));

    // Session.Close emits Closed and unregisters the session object.
    let closed = Rc::new(Cell::new(false));
    let closed_signal = closed.clone();
    let _subscription = client.subscribe_to_signal(
        Some(portal::BUS_NAME),
        Some(screencast::SESSION_INTERFACE),
        Some("Closed"),
        Some(session_handle),
        None,
        gio::DBusSignalFlags::NONE,
        move |_signal| {
            closed_signal.set(true);
        },
    );
    let reply = call(
        &client,
        session_handle,
        screencast::SESSION_INTERFACE,
        "Close",
        None,
    );
    assert!(reply.is_ok(), "Session.Close failed: {reply:?}");
    assert!(
        spin_until(&context, || closed.get(), Duration::from_secs(5)),
        "Session.Closed signal never arrived"
    );
    assert_eq!(screencast.session_count(), 0);
    assert_eq!(screencast.request_count(), 0);
    let after = call(
        &client,
        session_handle,
        screencast::SESSION_INTERFACE,
        "Close",
        None,
    );
    assert!(
        after.is_err(),
        "session object stayed registered after Close"
    );

    gio::bus_unown_name(owner);
}

