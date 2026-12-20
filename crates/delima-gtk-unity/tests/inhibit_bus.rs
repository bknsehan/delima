//! Live probe of the Inhibit backend on a private `dbus-daemon` bus.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::rc::Rc;
use std::time::{Duration, Instant};

use delima_gtk_unity::inhibit::{self, InhibitService, SessionState};
use delima_gtk_unity::portal;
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

fn call_path(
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
    let reply = call_path(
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
        .expect("unbox property")
}

#[test]
fn inhibit_tracks_requests_and_monitor_sessions_over_isolated_bus() {
    let Some(bus) = start_bus() else {
        eprintln!("dbus-daemon is not available; skipping the live inhibit probe");
        return;
    };
    let server = connect(&bus.address);
    let service = InhibitService::register(&server).expect("register inhibit portal");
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

    // Inhibit exports a Request object; closing it drops the inhibitor.
    let handle = "/org/freedesktop/portal/desktop/request/test/inhibit";
    let flags = inhibit::INHIBIT_LOGOUT | inhibit::INHIBIT_IDLE;
    let mut options = HashMap::new();
    options.insert("reason".to_string(), "Playing a fullscreen game".to_variant());
    let parameters = (
        object_path(handle),
        "org.example.Test",
        "",
        flags,
        options,
    )
        .to_variant();
    call_path(
        &client,
        portal::OBJECT_PATH,
        inhibit::INTERFACE,
        "Inhibit",
        Some(&parameters),
    )
    .expect("Inhibit");
    assert_eq!(service.inhibitor_count(), 1);
    assert_eq!(service.inhibited_flags(), flags);
    let inhibitor = service.inhibitor(handle).expect("tracked inhibitor");
    assert_eq!(inhibitor.app_id, "org.example.Test");
    assert_eq!(inhibitor.flags, flags);
    assert_eq!(inhibitor.reason.as_deref(), Some("Playing a fullscreen game"));

    call_path(
        &client,
        handle,
        inhibit::REQUEST_INTERFACE,
        "Close",
        None,
    )
    .expect("Request.Close");
    assert_eq!(service.inhibitor_count(), 0);
    assert_eq!(service.inhibited_flags(), 0);
    let after = call_path(
        &client,
        handle,
        inhibit::REQUEST_INTERFACE,
        "Close",
        None,
    );
    assert!(after.is_err(), "closed inhibitor request stayed exported");

    // CreateMonitor exports a Session and receives StateChanged broadcasts.
    let session_handle = "/org/freedesktop/portal/desktop/session/test/monitor";
    let parameters = (
        object_path("/org/freedesktop/portal/desktop/request/test/monitor"),
        object_path(session_handle),
        "org.example.Test",
        "",
    )
        .to_variant();
    let reply = call_path(
        &client,
        portal::OBJECT_PATH,
        inhibit::INTERFACE,
        "CreateMonitor",
        Some(&parameters),
    )
    .expect("CreateMonitor");
    let response = reply
        .child_value(0)
        .get::<u32>()
        .or_else(|| reply.get::<u32>())
        .expect("CreateMonitor response");
    assert_eq!(response, inhibit::RESPONSE_SUCCESS);
    assert_eq!(service.monitor_count(), 1);
    assert_eq!(
        property(&client, session_handle, inhibit::SESSION_INTERFACE, "version").get::<u32>(),
        Some(1)
    );

    let signals: Rc<RefCell<Vec<(String, HashMap<String, glib::Variant>)>>> =
        Rc::new(RefCell::new(Vec::new()));
    let captured = signals.clone();
    let _subscription = client.subscribe_to_signal(
        Some(portal::BUS_NAME),
        Some(inhibit::INTERFACE),
        Some("StateChanged"),
        Some(portal::OBJECT_PATH),
        None,
        gio::DBusSignalFlags::NONE,
        move |signal| {
            let parameters = &signal.parameters;
            let session = parameters
                .child_value(0)
                .get::<String>()
                .unwrap_or_default();
            let state = parameters
                .child_value(1)
                .get::<HashMap<String, glib::Variant>>()
                .unwrap_or_default();
            captured.borrow_mut().push((session, state));
        },
    );

    assert!(service.set_session_state(SessionState::QueryEnd));
    assert!(
        spin_until(&context, || !signals.borrow().is_empty(), Duration::from_secs(5)),
        "StateChanged was not delivered"
    );
    {
        let signals = signals.borrow();
        let (session, state) = &signals[0];
        assert_eq!(session, session_handle);
        assert_eq!(
            state.get("session-state").and_then(|value| value.get::<u32>()),
            Some(SessionState::QueryEnd.as_u32())
        );
        assert_eq!(
            state
                .get("screensaver-active")
                .and_then(|value| value.get::<bool>()),
            Some(false)
        );
    }
    assert!(!service.query_end_acknowledged(session_handle));

    call_path(
        &client,
        portal::OBJECT_PATH,
        inhibit::INTERFACE,
        "QueryEndResponse",
        Some(&(object_path(session_handle),).to_variant()),
    )
    .expect("QueryEndResponse");
    assert!(service.query_end_acknowledged(session_handle));

    // Closing the monitor session unregisters its object.
    call_path(
        &client,
        session_handle,
        inhibit::SESSION_INTERFACE,
        "Close",
        None,
    )
    .expect("Session.Close");
    assert_eq!(service.monitor_count(), 0);
    let after = call_path(
        &client,
        session_handle,
        inhibit::SESSION_INTERFACE,
        "Close",
        None,
    );
    assert!(after.is_err(), "closed monitor session stayed exported");

    gio::bus_unown_name(owner);
}
