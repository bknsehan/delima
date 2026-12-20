//! Live probe of the Access backend on a private `dbus-daemon` bus.
//!
//! Mirrors the FileChooser probe: exercises the exported method, the Request
//! close path when a display can open the dialog, and the error response on a
//! headless host. Skipped when `dbus-daemon` is unavailable.

use std::cell::RefCell;
use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::rc::Rc;
use std::time::{Duration, Instant};

use delima_gtk_unity::access::{self, AccessService};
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
fn access_dialog_exports_and_cancels_request_over_isolated_bus() {
    let Some(bus) = start_bus() else {
        eprintln!("dbus-daemon is not available; skipping the live access probe");
        return;
    };

    let server = connect(&bus.address);
    let service = AccessService::register(&server).expect("register access portal");
    let acquired = Rc::new(std::cell::Cell::new(false));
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
    let handle = "/org/freedesktop/portal/desktop/request/test/access";
    let reply_slot: Rc<RefCell<Option<Result<glib::Variant, glib::Error>>>> =
        Rc::new(RefCell::new(None));
    let slot = reply_slot.clone();
    let mut options = HashMap::new();
    options.insert("deny_label".to_string(), "Not now".to_variant());
    options.insert("grant_label".to_string(), "Allow".to_variant());
    options.insert("icon".to_string(), "microphone-symbolic".to_variant());
    let choices: Vec<(String, String, Vec<(String, String)>, String)> = vec![
        (
            "encoding".to_string(),
            "Encoding".to_string(),
            vec![
                ("utf8".to_string(), "Unicode".to_string()),
                ("latin15".to_string(), "Western".to_string()),
            ],
            "utf8".to_string(),
        ),
        (
            "reencode".to_string(),
            "Reencode".to_string(),
            Vec::new(),
            "false".to_string(),
        ),
    ];
    options.insert("choices".to_string(), choices.to_variant());
    let parameters = (
        object_path(handle),
        "org.example.Test",
        "",
        "Microphone access",
        "Use your microphone",
        "Allow this application to record audio?",
        options,
    )
        .to_variant();
    client.call(
        Some(portal::BUS_NAME),
        portal::OBJECT_PATH,
        access::INTERFACE,
        "AccessDialog",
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
    let mut close_result: Option<()> = None;
    while Instant::now() < deadline
        && reply_slot.borrow().is_none()
        && close_result.is_none()
    {
        if call_path(
            &client,
            handle,
            access::REQUEST_INTERFACE,
            "Close",
            None,
        )
        .is_ok()
        {
            close_result = Some(());
        } else {
            while context.pending() {
                let _ = context.iteration(false);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    assert!(
        spin_until(&context, || reply_slot.borrow().is_some(), Duration::from_secs(5)),
        "AccessDialog never answered"
    );
    let reply = reply_slot
        .borrow_mut()
        .take()
        .expect("reply slot")
        .expect("AccessDialog reply");
    let (response, results) = reply
        .get::<(u32, HashMap<String, glib::Variant>)>()
        .expect("decode AccessDialog");
    if close_result.is_some() {
        assert_eq!(response, access::RESPONSE_DENIED);
        assert!(results.is_empty());
        let after = call_path(
            &client,
            handle,
            access::REQUEST_INTERFACE,
            "Close",
            None,
        );
        assert!(after.is_err(), "request object stayed exported after Close");
    } else {
        eprintln!("no display; AccessDialog answered the error response");
        assert_eq!(response, access::RESPONSE_ERROR);
    }
    assert_eq!(service.request_count(), 0);

    gio::bus_unown_name(owner);
}
