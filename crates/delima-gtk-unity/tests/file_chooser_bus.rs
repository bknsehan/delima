//! Live probe of the FileChooser backend on a private `dbus-daemon` bus.
//!
//! Spawns its own daemon and opens connections by address, so it never touches
//! the user's session bus. When a display is available the test opens a picker
//! and cancels it through `org.freedesktop.impl.portal.Request.Close`; a
//! headless run exercises the error response instead. Skipped when
//! `dbus-daemon` is unavailable.

use std::cell::RefCell;
use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::rc::Rc;
use std::time::{Duration, Instant};

use delima_gtk_unity::file_chooser::{self, FileChooserService};
use delima_gtk_unity::portal::{self, PortalService};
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
        .expect("unbox property variant")
}

fn object_path(path: &str) -> ObjectPath {
    ObjectPath::try_from(path).expect("valid object path")
}

fn filter_list() -> Vec<(String, Vec<(u32, String)>)> {
    vec![
        ("Text".to_string(), vec![(0u32, "*.txt".to_string())]),
        (
            "Images".to_string(),
            vec![(1u32, "image/png".to_string())],
        ),
    ]
}

#[test]
fn file_chooser_exports_version_and_cancels_request_over_isolated_bus() {
    let Some(bus) = start_bus() else {
        eprintln!("dbus-daemon is not available; skipping the live file chooser probe");
        return;
    };

    let server = connect(&bus.address);
    let _settings = PortalService::register(&server).expect("register settings portal");
    let service = FileChooserService::register(&server).expect("register file chooser");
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
    assert_eq!(
        property(
            &client,
            portal::OBJECT_PATH,
            file_chooser::INTERFACE,
            "version"
        )
        .get::<u32>(),
        Some(file_chooser::VERSION)
    );

    let handle = "/org/freedesktop/portal/desktop/request/test/open_file";
    let reply_slot: Rc<RefCell<Option<Result<glib::Variant, glib::Error>>>> =
        Rc::new(RefCell::new(None));
    let slot = reply_slot.clone();
    let mut options = HashMap::new();
    options.insert("accept_label".to_string(), "Choose".to_variant());
    options.insert("modal".to_string(), true.to_variant());
    options.insert("multiple".to_string(), false.to_variant());
    options.insert("filters".to_string(), filter_list().to_variant());
    options.insert(
        "current_filter".to_string(),
        ("Images".to_string(), vec![(1u32, "image/png".to_string())]).to_variant(),
    );
    options.insert(
        "current_folder".to_string(),
        b"/tmp\0".to_vec().to_variant(),
    );
    let parameters = (
        object_path(handle),
        "org.example.Test",
        "",
        "Pick a file",
        options,
    )
        .to_variant();
    client.call(
        Some(portal::BUS_NAME),
        portal::OBJECT_PATH,
        file_chooser::INTERFACE,
        "OpenFile",
        Some(&parameters),
        None,
        gio::DBusCallFlags::NONE,
        5_000,
        None::<&gio::Cancellable>,
        move |result| {
            *slot.borrow_mut() = Some(result);
        },
    );

    // Wait for `OpenFile` to export the Request (or answer the headless error)
    // before cancelling. Retrying covers the async call not being flushed yet.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut close_result: Option<()> = None;
    let mut checked_read_all = false;
    while Instant::now() < deadline
        && reply_slot.borrow().is_none()
        && close_result.is_none()
    {
        if call_path(
            &client,
            handle,
            file_chooser::REQUEST_INTERFACE,
            "Close",
            None,
        )
        .is_ok()
        {
            close_result = Some(());
        } else {
            if !checked_read_all {
                checked_read_all = true;
                let reply = glib::MainContext::default()
                    .block_on(client.call_future(
                        Some(portal::BUS_NAME),
                        portal::OBJECT_PATH,
                        portal::INTERFACE,
                        "ReadAll",
                        Some(&(Vec::<String>::new(),).to_variant()),
                        None,
                        gio::DBusCallFlags::NONE,
                        1_000,
                    ))
                    .expect("ReadAll blocked behind FileChooser");
                assert_eq!(reply.type_().as_str(), "(a{sa{sv}})");
            }
            while context.pending() {
                let _ = context.iteration(false);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    assert!(
        spin_until(&context, || reply_slot.borrow().is_some(), Duration::from_secs(5)),
        "OpenFile never answered"
    );
    let reply = reply_slot
        .borrow_mut()
        .take()
        .expect("reply slot")
        .expect("OpenFile reply");
    let (response, results) = reply
        .get::<(u32, HashMap<String, glib::Variant>)>()
        .expect("decode OpenFile");
    if close_result.is_some() {
        assert_eq!(response, file_chooser::RESPONSE_CANCELLED);
        assert!(results.is_empty());
        let after = call_path(
            &client,
            handle,
            file_chooser::REQUEST_INTERFACE,
            "Close",
            None,
        );
        assert!(after.is_err(), "request object stayed exported after Close");
    } else {
        eprintln!("no display; OpenFile answered the error response");
        assert_eq!(response, file_chooser::RESPONSE_ERROR);
    }
    assert_eq!(service.request_count(), 0);

    gio::bus_unown_name(owner);
}
