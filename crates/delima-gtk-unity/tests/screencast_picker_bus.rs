//! Live probe that `ScreenCast.Start` never blocks `Settings.ReadAll`.
//!
//! Spawns its own `dbus-daemon`, so it never touches the user's session bus.
//! Skipped when `dbus-daemon` is unavailable.

use std::cell::{Cell, RefCell};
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

#[test]
fn start_request_cancels_cleanly_and_read_all_stays_responsive() {
    let Some(bus) = start_bus() else {
        eprintln!("dbus-daemon is not available; skipping the live screencast probe");
        return;
    };

    let server = connect(&bus.address);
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
    let session_handle = "/org/freedesktop/portal/desktop/session/test/picker";
    let reply = call(
        &client,
        portal::OBJECT_PATH,
        screencast::INTERFACE,
        "CreateSession",
        Some(
            &(
                object_path("/org/freedesktop/portal/desktop/request/test/create_picker"),
                object_path(session_handle),
                "org.example.Test",
                HashMap::<String, glib::Variant>::new(),
            )
                .to_variant(),
        ),
    )
    .expect("CreateSession");
    assert_eq!(reply.child_value(0).get::<u32>(), Some(0));

    // Start is asynchronous: it exports the Request and waits for the picker.
    let request_path = "/org/freedesktop/portal/desktop/request/test/start_picker";
    let reply_slot: Rc<RefCell<Option<Result<glib::Variant, glib::Error>>>> =
        Rc::new(RefCell::new(None));
    let slot = reply_slot.clone();
    let parameters = (
        object_path(request_path),
        object_path(session_handle),
        "org.example.Test",
        "",
        HashMap::<String, glib::Variant>::new(),
    )
        .to_variant();
    client.call(
        Some(portal::BUS_NAME),
        portal::OBJECT_PATH,
        screencast::INTERFACE,
        "Start",
        Some(&parameters),
        None,
        gio::DBusCallFlags::NONE,
        10_000,
        None::<&gio::Cancellable>,
        move |result| {
            *slot.borrow_mut() = Some(result);
        },
    );

    // Let Start dispatch and the idle picker setup run: on a headless session
    // Start answers 2 immediately; on a live display the request stays pending.
    let setup_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < setup_deadline && reply_slot.borrow().is_none() {
        while context.pending() {
            let _ = context.iteration(false);
        }
        if screencast.request_count() > 0 && !context.pending() {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let pending = screencast.request_count() > 0 && reply_slot.borrow().is_none();

    // Settings.ReadAll must answer while ScreenCast.Start is waiting.
    let started = Instant::now();
    let read_all = glib::MainContext::default().block_on(client.call_future(
        Some(portal::BUS_NAME),
        portal::OBJECT_PATH,
        portal::INTERFACE,
        "ReadAll",
        Some(&(Vec::<String>::new(),).to_variant()),
        None,
        gio::DBusCallFlags::NONE,
        1_000,
    ));
    let read_all = read_all.expect("ReadAll blocked behind ScreenCast.Start");
    assert_eq!(read_all.type_().as_str(), "(a{sa{sv}})");
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "ReadAll took {:?} during a pending picker",
        started.elapsed()
    );

    if pending {
        assert_eq!(screencast.request_count(), 1);
        let closed = call(
            &client,
            request_path,
            screencast::REQUEST_INTERFACE,
            "Close",
            None,
        );
        assert!(closed.is_ok(), "Request.Close failed: {closed:?}");
        assert!(
            spin_until(
                &context,
                || reply_slot.borrow().is_some(),
                Duration::from_secs(5)
            ),
            "Start never answered after Request.Close"
        );
        let reply = reply_slot
            .borrow_mut()
            .take()
            .expect("reply slot")
            .expect("Start reply");
        let (response, results) = reply
            .get::<(u32, HashMap<String, glib::Variant>)>()
            .expect("decode Start");
        assert_eq!(response, 1, "cancelled Start should answer 1");
        assert!(results.is_empty());
        assert_eq!(screencast.request_count(), 0);
        assert_eq!(screencast.session_count(), 0);
    } else {
        let reply = reply_slot
            .borrow_mut()
            .take()
            .expect("reply slot")
            .expect("Start reply");
        let (response, _) = reply
            .get::<(u32, HashMap<String, glib::Variant>)>()
            .expect("decode Start");
        assert_eq!(response, 2, "headless Start should fail fast");
        assert_eq!(screencast.request_count(), 0);
    }

    gio::bus_unown_name(owner);
}
