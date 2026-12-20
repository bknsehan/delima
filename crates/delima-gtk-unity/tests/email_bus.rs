//! Live probe of the Email backend on a private `dbus-daemon` bus.
//!
//! An injected launcher records the composed `mailto:` URI, so the test never
//! starts a real mail client. Covers the exported version, successful
//! composition, escaping and rejection of control characters. Skipped when
//! `dbus-daemon` is unavailable.

use std::cell::RefCell;
use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::rc::Rc;
use std::time::{Duration, Instant};

use delima_gtk_unity::email::{self, EmailService, MailtoLauncher};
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

#[derive(Default)]
struct FakeMailtoLauncher {
    uris: RefCell<Vec<String>>,
}

impl MailtoLauncher for FakeMailtoLauncher {
    fn launch(&self, uri: &str) -> Result<(), String> {
        self.uris.borrow_mut().push(uri.to_string());
        Ok(())
    }
}

fn compose(
    client: &gio::DBusConnection,
    handle: &str,
    options: HashMap<String, glib::Variant>,
) -> Result<(u32, HashMap<String, glib::Variant>), glib::Error> {
    let parameters = (object_path(handle), "org.example.Test", "", options).to_variant();
    let context = glib::MainContext::default();
    let reply_slot: Rc<RefCell<Option<Result<glib::Variant, glib::Error>>>> =
        Rc::new(RefCell::new(None));
    let slot = reply_slot.clone();
    client.call(
        Some(portal::BUS_NAME),
        portal::OBJECT_PATH,
        email::INTERFACE,
        "ComposeEmail",
        Some(&parameters),
        None,
        gio::DBusCallFlags::NONE,
        5_000,
        None::<&gio::Cancellable>,
        move |result| {
            *slot.borrow_mut() = Some(result);
        },
    );
    assert!(
        spin_until(
            &context,
            || reply_slot.borrow().is_some(),
            Duration::from_secs(5)
        ),
        "ComposeEmail never answered"
    );
    let reply = reply_slot
        .borrow_mut()
        .take()
        .expect("reply slot")
        .expect("ComposeEmail reply");
    reply
        .get::<(u32, HashMap<String, glib::Variant>)>()
        .ok_or_else(|| {
            glib::Error::new(
                gio::IOErrorEnum::InvalidData,
                "ComposeEmail did not answer (u, a{sv})",
            )
        })
}

#[test]
fn email_exports_version_and_launches_without_touching_a_mail_client() {
    let Some(bus) = start_bus() else {
        eprintln!("dbus-daemon is not available; skipping the live email probe");
        return;
    };

    let server = connect(&bus.address);
    let launcher = Rc::new(FakeMailtoLauncher::default());
    let launcher_handle: Rc<dyn MailtoLauncher> = launcher.clone();
    let service =
        EmailService::register_with_launcher(&server, launcher_handle).expect("register email");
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
        property(&client, email::INTERFACE, "version").get::<u32>(),
        Some(email::VERSION)
    );

    let mut options = HashMap::new();
    options.insert("address".to_string(), "alice@example.com".to_variant());
    options.insert(
        "addresses".to_string(),
        vec!["bob@example.com".to_string()].to_variant(),
    );
    options.insert(
        "cc".to_string(),
        vec!["carol@example.com".to_string()].to_variant(),
    );
    options.insert(
        "bcc".to_string(),
        vec!["dave@example.com".to_string()].to_variant(),
    );
    options.insert("subject".to_string(), "Lunch & learn".to_variant());
    options.insert("body".to_string(), "Hello world".to_variant());
    options.insert("activation_token".to_string(), "focus-token".to_variant());
    let (response, results) = compose(
        &client,
        "/org/freedesktop/portal/desktop/request/test/email",
        options,
    )
    .expect("decode ComposeEmail");
    assert_eq!(response, email::RESPONSE_SUCCESS);
    assert!(results.is_empty());
    let uris = launcher.uris.borrow();
    assert_eq!(uris.len(), 1);
    assert_eq!(
        uris[0],
        "mailto:alice@example.com,bob@example.com?cc=carol@example.com\
         &bcc=dave@example.com&subject=Lunch%20%26%20learn&body=Hello%20world"
    );
    assert!(!uris[0].contains("focus-token"));
    drop(uris);
    assert_eq!(service.pending_count(), 0);

    // Control characters must be rejected before the launcher is consulted.
    let mut unsafe_options = HashMap::new();
    unsafe_options.insert(
        "address".to_string(),
        "alice@example.com\r\nBcc: attacker@example.com".to_variant(),
    );
    let (response, results) = compose(
        &client,
        "/org/freedesktop/portal/desktop/request/test/email_unsafe",
        unsafe_options,
    )
    .expect("decode unsafe ComposeEmail");
    assert_eq!(response, email::RESPONSE_ERROR);
    assert!(results.is_empty());
    assert_eq!(
        launcher.uris.borrow().len(),
        1,
        "launcher ran for unsafe input"
    );

    gio::bus_unown_name(owner);
}
