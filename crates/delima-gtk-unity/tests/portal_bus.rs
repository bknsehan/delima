//! Live probe of the portal backend on a private `dbus-daemon` session bus.
//!
//! The daemon is spawned directly and the connections are opened by address,
//! so the test never mutates `DBUS_SESSION_BUS_ADDRESS` and never touches the
//! user's real session bus. When `dbus-daemon` is not installed the test
//! reports the skip and passes: headless build containers commonly lack it.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::rc::Rc;
use std::time::{Duration, Instant};

use tupai::{AccentColor, Appearance, ColorScheme};
use delima_gtk_unity::portal::{self, PortalService};
use gtk::gio;
use gtk::glib;
use gtk::glib::prelude::ToVariant;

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
    method: &str,
    parameters: Option<&glib::Variant>,
) -> Result<glib::Variant, glib::Error> {
    glib::MainContext::default().block_on(client.call_future(
        Some(portal::BUS_NAME),
        portal::OBJECT_PATH,
        portal::INTERFACE,
        method,
        parameters,
        None,
        gio::DBusCallFlags::NONE,
        5_000,
    ))
}

fn inner_variant(reply: &glib::Variant) -> glib::Variant {
    let wrapper = reply.child_value(0);
    assert_eq!(wrapper.type_().as_str(), "v", "out argument is `v`");
    wrapper.get::<glib::Variant>().expect("unbox `v`")
}

#[test]
fn portal_settings_answers_over_an_isolated_bus() {
    let Some(bus) = start_bus() else {
        eprintln!("dbus-daemon is not available; skipping the live portal probe");
        return;
    };

    let server = connect(&bus.address);
    let service = PortalService::register(&server).expect("register portal object");
    let dark = Appearance {
        accent: AccentColor::DELIMA,
        color_scheme: ColorScheme::Dark,
        ..Appearance::default()
    };
    service.apply(&dark, true);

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

    // ReadAll: both namespaces, portal-shaped map.
    let reply = call(
        &client,
        "ReadAll",
        Some(&(Vec::<String>::new(),).to_variant()),
    )
    .expect("ReadAll");
    assert_eq!(reply.type_().as_str(), "(a{sa{sv}})");
    let all = reply
        .child_value(0)
        .get::<HashMap<String, HashMap<String, glib::Variant>>>()
        .expect("decode ReadAll");
    assert_eq!(all[portal::APPEARANCE_NAMESPACE].len(), 3);
    assert_eq!(all[portal::GNOME_NAMESPACE].len(), 2);
    assert_eq!(
        all[portal::APPEARANCE_NAMESPACE]["color-scheme"].get::<u32>(),
        Some(1),
        "dark is 1 in org.freedesktop.appearance"
    );
    assert_eq!(
        all[portal::APPEARANCE_NAMESPACE]["contrast"].get::<u32>(),
        Some(0)
    );
    let accent = all[portal::APPEARANCE_NAMESPACE]["accent-color"]
        .get::<(f64, f64, f64)>()
        .expect("accent tuple");
    assert!((accent.0 - f64::from(0xe1) / 255.0).abs() < f64::EPSILON);
    assert_eq!(
        all[portal::GNOME_NAMESPACE]["accent-color"]
            .get::<String>()
            .as_deref(),
        Some(AccentColor::DELIMA.to_hex().as_str())
    );

    // ReadAll with a namespace filter.
    let reply = call(
        &client,
        "ReadAll",
        Some(&(vec![portal::GNOME_NAMESPACE.to_string()],).to_variant()),
    )
    .expect("filtered ReadAll");
    let filtered = reply
        .child_value(0)
        .get::<HashMap<String, HashMap<String, glib::Variant>>>()
        .expect("decode filtered");
    assert_eq!(filtered.len(), 1);
    assert!(filtered.contains_key(portal::GNOME_NAMESPACE));

    // ReadOne: portal enum.
    let reply = call(
        &client,
        "ReadOne",
        Some(&(portal::APPEARANCE_NAMESPACE, "color-scheme").to_variant()),
    )
    .expect("ReadOne color-scheme");
    let value = inner_variant(&reply);
    assert_eq!(value.type_().as_str(), "u");
    assert_eq!(value.get::<u32>(), Some(1));

    // Read: deprecated alias with identical behavior.
    let reply = call(
        &client,
        "Read",
        Some(&(portal::APPEARANCE_NAMESPACE, "color-scheme").to_variant()),
    )
    .expect("Read color-scheme");
    assert_eq!(inner_variant(&reply).get::<u32>(), Some(1));

    // ReadOne: GNOME string mirror.
    let reply = call(
        &client,
        "ReadOne",
        Some(&(portal::GNOME_NAMESPACE, "color-scheme").to_variant()),
    )
    .expect("ReadOne gnome color-scheme");
    let value = inner_variant(&reply);
    assert_eq!(value.type_().as_str(), "s");
    assert_eq!(value.get::<String>().as_deref(), Some("prefer-dark"));

    // Unknown keys produce a portal NotFound error, not a silent zero.
    let missing = call(
        &client,
        "ReadOne",
        Some(&(portal::APPEARANCE_NAMESPACE, "nonsense").to_variant()),
    );
    assert!(missing.is_err(), "unknown keys must fail");

    // SettingChanged: flip to light and expect the signal on the bus.
    let received: Rc<RefCell<Vec<(String, String, String)>>> = Rc::new(RefCell::new(Vec::new()));
    let received_signal = received.clone();
    let _subscription = client.subscribe_to_signal(
        Some(portal::BUS_NAME),
        Some(portal::INTERFACE),
        Some("SettingChanged"),
        Some(portal::OBJECT_PATH),
        None,
        gio::DBusSignalFlags::NONE,
        move |signal| {
            let parameters = signal.parameters;
            let namespace = parameters
                .child_value(0)
                .get::<String>()
                .unwrap_or_default();
            let key = parameters
                .child_value(1)
                .get::<String>()
                .unwrap_or_default();
            let value = parameters
                .child_value(2)
                .get::<glib::Variant>()
                .map(|value| value.type_().to_string())
                .unwrap_or_default();
            received_signal.borrow_mut().push((namespace, key, value));
        },
    );

    let light = Appearance {
        accent: AccentColor::DELIMA,
        color_scheme: ColorScheme::Light,
        ..Appearance::default()
    };
    let changed = service.apply(&light, false);
    assert!(
        changed.iter().any(|(namespace, key)| {
            namespace == portal::APPEARANCE_NAMESPACE && key == "color-scheme"
        }),
        "apply reported no color-scheme change: {changed:?}"
    );
    assert!(
        spin_until(
            &context,
            || !received.borrow().is_empty(),
            Duration::from_secs(5)
        ),
        "SettingChanged never arrived"
    );
    let signals = received.borrow().clone();
    let (_, _, value_type) = signals
        .iter()
        .find(|(namespace, key, _)| {
            namespace == portal::APPEARANCE_NAMESPACE && key == "color-scheme"
        })
        .unwrap_or_else(|| panic!("no appearance color-scheme signal in {signals:?}"));
    assert_eq!(value_type, "u");
    assert!(
        signals.iter().any(|(namespace, key, _)| {
            namespace == portal::GNOME_NAMESPACE && key == "color-scheme"
        }),
        "the GNOME mirror must emit too: {signals:?}"
    );

    let reply = call(
        &client,
        "ReadOne",
        Some(&(portal::APPEARANCE_NAMESPACE, "color-scheme").to_variant()),
    )
    .expect("ReadOne after flip");
    assert_eq!(inner_variant(&reply).get::<u32>(), Some(2));

    gio::bus_unown_name(owner);
}
