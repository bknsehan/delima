//! Live probe of the Account backend on a private `dbus-daemon` bus.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::rc::Rc;
use std::time::{Duration, Instant};

use delima_gtk_unity::account::{self, AccountService};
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

#[test]
fn account_returns_current_user_over_isolated_bus() {
    let Some(bus) = start_bus() else {
        eprintln!("dbus-daemon is not available; skipping the live account probe");
        return;
    };
    let server = connect(&bus.address);
    let service = AccountService::register(&server).expect("register account portal");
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

    // Without a reason, the identity is fulfilled directly.
    let parameters = (
        object_path("/org/freedesktop/portal/desktop/request/test/account"),
        "org.example.Test",
        "",
        HashMap::<String, glib::Variant>::new(),
    )
        .to_variant();
    let reply = call_path(
        &client,
        portal::OBJECT_PATH,
        account::INTERFACE,
        "GetUserInformation",
        Some(&parameters),
    )
    .expect("GetUserInformation");
    let (response, results) = reply
        .get::<(u32, HashMap<String, glib::Variant>)>()
        .expect("decode GetUserInformation");
    assert_eq!(response, account::RESPONSE_SUCCESS);
    let id = results
        .get("id")
        .and_then(|value| value.get::<String>())
        .expect("user id");
    assert!(!id.is_empty());
    assert_eq!(id, glib::user_name().to_string_lossy());
    let name = results
        .get("name")
        .and_then(|value| value.get::<String>())
        .expect("user name");
    assert!(!name.is_empty());
    assert_eq!(service.request_count(), 0);

    // With a reason, either a confirmation dialog opens (cancel via Close) or
    // a headless host fulfills directly.
    let reason_handle = "/org/freedesktop/portal/desktop/request/test/account_reason";
    let mut options = HashMap::new();
    options.insert(
        "reason".to_string(),
        "Allows your name to be attached to shared documents.".to_variant(),
    );
    let reply_slot: Rc<RefCell<Option<Result<glib::Variant, glib::Error>>>> =
        Rc::new(RefCell::new(None));
    let slot = reply_slot.clone();
    let parameters = (
        object_path(reason_handle),
        "org.example.Test",
        "",
        options,
    )
        .to_variant();
    client.call(
        Some(portal::BUS_NAME),
        portal::OBJECT_PATH,
        account::INTERFACE,
        "GetUserInformation",
        Some(&parameters),
        None,
        gio::DBusCallFlags::NONE,
        5_000,
        None::<&gio::Cancellable>,
        move |result| {
            *slot.borrow_mut() = Some(result);
        },
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut closed = false;
    while Instant::now() < deadline && reply_slot.borrow().is_none() && !closed {
        if call_path(
            &client,
            reason_handle,
            account::REQUEST_INTERFACE,
            "Close",
            None,
        )
        .is_ok()
        {
            closed = true;
        } else {
            while context.pending() {
                let _ = context.iteration(false);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    assert!(
        spin_until(&context, || reply_slot.borrow().is_some(), Duration::from_secs(5)),
        "reasoned GetUserInformation never answered"
    );
    let reply = reply_slot
        .borrow_mut()
        .take()
        .expect("reply slot")
        .expect("reasoned reply");
    let (response, results) = reply
        .get::<(u32, HashMap<String, glib::Variant>)>()
        .expect("decode reasoned");
    if closed {
        assert_eq!(response, account::RESPONSE_CANCELLED);
        assert!(results.is_empty());
    } else {
        assert_eq!(response, account::RESPONSE_SUCCESS);
        assert!(results.get("id").is_some());
        assert!(results.get("name").is_some());
    }
    assert_eq!(service.request_count(), 0);

    gio::bus_unown_name(owner);
}
