//! Live probe of the DynamicLauncher backend on a private `dbus-daemon` bus.
//!
//! Covers the `SupportedLauncherTypes`/`version` properties, token minting and
//! the `PrepareInstall` + `Request.Close` path. A headless host answers the
//! error response instead of presenting the dialog. Skipped when `dbus-daemon`
//! is unavailable.

use std::cell::RefCell;
use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::rc::Rc;
use std::time::{Duration, Instant};

use delima_gtk_unity::dynamic_launcher::{self, DynamicLauncherService};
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

fn property(client: &gio::DBusConnection, interface: &str, name: &str) -> glib::Variant {
    let reply = call_path(
        client,
        portal::OBJECT_PATH,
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

#[test]
fn dynamic_launcher_exports_properties_tokens_and_cancels_install() {
    let Some(bus) = start_bus() else {
        eprintln!("dbus-daemon is not available; skipping the live dynamic launcher probe");
        return;
    };

    let server = connect(&bus.address);
    let service =
        DynamicLauncherService::register(&server).expect("register dynamic launcher portal");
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
            dynamic_launcher::INTERFACE,
            "SupportedLauncherTypes"
        )
        .get::<u32>(),
        Some(dynamic_launcher::SUPPORTED_LAUNCHER_TYPES)
    );
    assert_eq!(
        property(&client, dynamic_launcher::INTERFACE, "version").get::<u32>(),
        Some(1)
    );

    let icon = ("themed", vec!["org.example.Icon".to_string()].to_variant()).to_variant();
    assert_eq!(icon.type_().as_str(), "(sv)");

    let token_reply = call_path(
        &client,
        portal::OBJECT_PATH,
        dynamic_launcher::INTERFACE,
        "RequestInstallToken",
        Some(
            &(
                "Token Launcher",
                icon.clone(),
                HashMap::<String, glib::Variant>::new(),
            )
                .to_variant(),
        ),
    )
    .expect("RequestInstallToken");
    let token = token_reply
        .child_value(0)
        .get::<String>()
        .expect("token string");
    assert!(!token.is_empty());

    let handle = "/org/freedesktop/portal/desktop/request/test/dynamic_launcher";
    let reply_slot: Rc<RefCell<Option<Result<glib::Variant, glib::Error>>>> =
        Rc::new(RefCell::new(None));
    let slot = reply_slot.clone();
    let mut options = HashMap::new();
    options.insert("editable_name".to_string(), true.to_variant());
    options.insert("launcher_type".to_string(), 1u32.to_variant());
    options.insert("target".to_string(), "https://example.com".to_variant());
    let parameters = (
        object_path(handle),
        "org.example.Test",
        "",
        "Example Launcher",
        icon,
        options,
    )
        .to_variant();
    client.call(
        Some(portal::BUS_NAME),
        portal::OBJECT_PATH,
        dynamic_launcher::INTERFACE,
        "PrepareInstall",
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
    while Instant::now() < deadline && reply_slot.borrow().is_none() && close_result.is_none() {
        if call_path(
            &client,
            handle,
            dynamic_launcher::REQUEST_INTERFACE,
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
        spin_until(
            &context,
            || reply_slot.borrow().is_some(),
            Duration::from_secs(5)
        ),
        "PrepareInstall never answered"
    );
    let reply = reply_slot
        .borrow_mut()
        .take()
        .expect("reply slot")
        .expect("PrepareInstall reply");
    let (response, results) = reply
        .get::<(u32, HashMap<String, glib::Variant>)>()
        .expect("decode PrepareInstall");
    if close_result.is_some() {
        assert_eq!(response, dynamic_launcher::RESPONSE_CANCELLED);
        assert!(results.is_empty());
        let after = call_path(
            &client,
            handle,
            dynamic_launcher::REQUEST_INTERFACE,
            "Close",
            None,
        );
        assert!(after.is_err(), "request object stayed exported after Close");
    } else {
        eprintln!("no display; PrepareInstall answered the error response");
        assert_eq!(response, dynamic_launcher::RESPONSE_ERROR);
    }
    assert_eq!(service.request_count(), 0);

    gio::bus_unown_name(owner);
}
