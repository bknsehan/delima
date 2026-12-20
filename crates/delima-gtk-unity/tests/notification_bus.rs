//! Live probe of the Notification backend on a private `dbus-daemon` bus.
//!
//! A fake `org.freedesktop.Notifications` server records `Notify` and
//! `CloseNotification` calls, so the test verifies the portal-to-daemon
//! translation (actions, urgency, replacement ids and `ActionInvoked`
//! forwarding) without touching the user's notification daemon.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::rc::Rc;
use std::time::{Duration, Instant};

use delima_gtk_unity::notification::{self, NotificationService};
use delima_gtk_unity::portal;
use gtk::gio;
use gtk::glib;
use gtk::glib::prelude::ToVariant;

const DAEMON_XML: &str = r#"<node>
  <interface name="org.freedesktop.Notifications">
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
    <signal name="ActionInvoked">
      <arg type="u"/>
      <arg type="s"/>
    </signal>
    <signal name="NotificationClosed">
      <arg type="u"/>
      <arg type="u"/>
    </signal>
  </interface>
</node>"#;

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

struct FakeDaemon {
    connection: gio::DBusConnection,
    received: Rc<RefCell<Vec<glib::Variant>>>,
    closed: Rc<RefCell<Vec<u32>>>,
    _node: gio::DBusNodeInfo,
    registration: Option<gio::RegistrationId>,
    owner: Option<gio::OwnerId>,
}

impl Drop for FakeDaemon {
    fn drop(&mut self) {
        if let Some(owner) = self.owner.take() {
            gio::bus_unown_name(owner);
        }
        if let Some(registration) = self.registration.take() {
            let _ = self.connection.unregister_object(registration);
        }
    }
}

fn start_fake_daemon(connection: &gio::DBusConnection) -> FakeDaemon {
    let node = gio::DBusNodeInfo::for_xml(DAEMON_XML).expect("daemon XML");
    let interface = node
        .lookup_interface(notification::DAEMON_INTERFACE)
        .expect("daemon interface");
    let received: Rc<RefCell<Vec<glib::Variant>>> = Rc::new(RefCell::new(Vec::new()));
    let closed: Rc<RefCell<Vec<u32>>> = Rc::new(RefCell::new(Vec::new()));
    let received_cb = received.clone();
    let closed_cb = closed.clone();
    let registration = connection
        .register_object(notification::DAEMON_OBJECT_PATH, &interface)
        .method_call(
            move |_connection, _sender, _path, _interface, method, params, invocation| {
                match method {
                    "Notify" => {
                        received_cb.borrow_mut().push(params);
                        invocation.return_value(Some(&(42u32,).to_variant()));
                    }
                    "CloseNotification" => {
                        let id = params.child_value(0).get::<u32>().unwrap_or(0);
                        closed_cb.borrow_mut().push(id);
                        invocation.return_value(None);
                    }
                    other => invocation.return_dbus_error(
                        "org.freedesktop.DBus.Error.UnknownMethod",
                        other,
                    ),
                }
            },
        )
        .build()
        .expect("export fake notification daemon");

    let acquired = Rc::new(Cell::new(false));
    let acquired_flag = acquired.clone();
    let owner = gio::bus_own_name_on_connection(
        connection,
        notification::DAEMON_BUS_NAME,
        gio::BusNameOwnerFlags::NONE,
        move |_, _| acquired_flag.set(true),
        |_, _| {},
    );
    let context = glib::MainContext::default();
    assert!(
        spin_until(&context, || acquired.get(), Duration::from_secs(5)),
        "fake notification daemon never acquired {}",
        notification::DAEMON_BUS_NAME
    );
    FakeDaemon {
        connection: connection.clone(),
        received,
        closed,
        _node: node,
        registration: Some(registration),
        owner: Some(owner),
    }
}

fn button_dict(action: &str, label: &str) -> HashMap<String, glib::Variant> {
    let mut map = HashMap::new();
    map.insert("action".to_string(), action.to_variant());
    map.insert("label".to_string(), label.to_variant());
    map
}

fn notification_fields() -> HashMap<String, glib::Variant> {
    let mut fields = HashMap::new();
    fields.insert("title".to_string(), "Transfer complete".to_variant());
    fields.insert("body".to_string(), "3 files copied".to_variant());
    fields.insert("priority".to_string(), "urgent".to_variant());
    fields.insert("icon".to_string(), "dialog-information-symbolic".to_variant());
    fields.insert("default-action".to_string(), "open-transfer".to_variant());
    fields.insert(
        "buttons".to_string(),
        vec![
            button_dict("show", "Show"),
            button_dict("dismiss", "Dismiss"),
        ]
        .to_variant(),
    );
    fields
}

fn notification_forwards_to_daemon_and_relays_actions_over_isolated_bus() {
    let Some(bus) = start_bus() else {
        eprintln!("dbus-daemon is not available; skipping the live notification probe");
        return;
    };

    // The fake daemon owns org.freedesktop.Notifications first so the backend's
    // signal subscription sees a live owner.
    let daemon_connection = connect(&bus.address);
    let daemon = start_fake_daemon(&daemon_connection);

    let server = connect(&bus.address);
    let service = NotificationService::register(&server).expect("register notification portal");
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
            notification::INTERFACE,
            "version"
        )
        .get::<u32>(),
        Some(notification::VERSION)
    );
    let supported = property(
        &client,
        portal::OBJECT_PATH,
        notification::INTERFACE,
        "SupportedOptions",
    );
    assert_eq!(supported.type_().as_str(), "a{sv}");

    let app_id = "org.example.Files";
    let portal_id = "transfer-1";
    let add = (
        app_id,
        portal_id,
        notification_fields(),
    )
        .to_variant();
    call(
        &client,
        portal::OBJECT_PATH,
        notification::INTERFACE,
        "AddNotification",
        Some(&add),
    )
    .expect("AddNotification");
    // The AddNotification reply is sent after the daemon answers Notify.
    assert_eq!(daemon.received.borrow().len(), 1);
    let notify = daemon.received.borrow()[0].clone();
    assert_eq!(notify.type_().as_str(), "(susssasa{sv}i)");
    assert_eq!(notify.child_value(0).get::<String>().as_deref(), Some(app_id));
    assert_eq!(notify.child_value(1).get::<u32>(), Some(0));
    assert_eq!(
        notify.child_value(2).get::<String>().as_deref(),
        Some("dialog-information-symbolic")
    );
    assert_eq!(
        notify.child_value(3).get::<String>().as_deref(),
        Some("Transfer complete")
    );
    assert_eq!(
        notify.child_value(4).get::<String>().as_deref(),
        Some("3 files copied")
    );
    assert_eq!(
        notify.child_value(5).get::<Vec<String>>(),
        Some(vec![
            "show".to_string(),
            "Show".to_string(),
            "dismiss".to_string(),
            "Dismiss".to_string(),
            "default".to_string(),
            String::new(),
        ])
    );
    assert_eq!(notify.child_value(7).get::<i32>(), Some(-1));
    let hints = notify.child_value(6);
    let dict = glib::VariantDict::new(Some(&hints));
    assert_eq!(
        dict.lookup_value("urgency", None)
            .and_then(|value| value.get::<u8>()),
        Some(2)
    );
    assert_eq!(
        dict.lookup_value("desktop-entry", None)
            .and_then(|value| value.get::<String>())
            .as_deref(),
        Some(app_id)
    );
    assert_eq!(service.tracked_count(), 1);

    // Reusing the same portal id replaces the daemon notification in place.
    call(
        &client,
        portal::OBJECT_PATH,
        notification::INTERFACE,
        "AddNotification",
        Some(&(app_id, portal_id, notification_fields()).to_variant()),
    )
    .expect("AddNotification update");
    assert_eq!(daemon.received.borrow().len(), 2);
    assert_eq!(
        daemon.received.borrow()[1].child_value(1).get::<u32>(),
        Some(42)
    );

    // Fake daemon action: "default" is translated back to default-action.
    let actions: Rc<RefCell<Vec<(String, String, String, Vec<glib::Variant>)>>> =
        Rc::new(RefCell::new(Vec::new()));
    let actions_signal = actions.clone();
    let _subscription = client.subscribe_to_signal(
        Some(portal::BUS_NAME),
        Some(notification::INTERFACE),
        Some("ActionInvoked"),
        Some(portal::OBJECT_PATH),
        None,
        gio::DBusSignalFlags::NONE,
        move |signal| {
            let parameters = &signal.parameters;
            actions_signal.borrow_mut().push((
                parameters.child_value(0).get::<String>().unwrap_or_default(),
                parameters.child_value(1).get::<String>().unwrap_or_default(),
                parameters.child_value(2).get::<String>().unwrap_or_default(),
                parameters
                    .child_value(3)
                    .get::<Vec<glib::Variant>>()
                    .unwrap_or_default(),
            ));
        },
    );
    daemon
        .connection
        .emit_signal(
            None,
            notification::DAEMON_OBJECT_PATH,
            notification::DAEMON_INTERFACE,
            "ActionInvoked",
            Some(&(42u32, "default").to_variant()),
        )
        .expect("emit default action");
    assert!(
        spin_until(&context, || !actions.borrow().is_empty(), Duration::from_secs(5)),
        "default ActionInvoked never reached the portal signal"
    );
    {
        let events = actions.borrow();
        assert_eq!(events[0].0, app_id);
        assert_eq!(events[0].1, portal_id);
        assert_eq!(events[0].2, "open-transfer");
        assert!(events[0].3.is_empty());
    }
    daemon
        .connection
        .emit_signal(
            None,
            notification::DAEMON_OBJECT_PATH,
            notification::DAEMON_INTERFACE,
            "ActionInvoked",
            Some(&(42u32, "show").to_variant()),
        )
        .expect("emit button action");
    assert!(spin_until(
        &context,
        || actions.borrow().len() >= 2,
        Duration::from_secs(5)
    ));
    assert_eq!(actions.borrow()[1].2, "show");

    // RemoveNotification withdraws the daemon notification and forgets the id.
    call(
        &client,
        portal::OBJECT_PATH,
        notification::INTERFACE,
        "RemoveNotification",
        Some(&(app_id, portal_id).to_variant()),
    )
    .expect("RemoveNotification");
    assert_eq!(*daemon.closed.borrow(), vec![42u32]);
    assert_eq!(service.tracked_count(), 0);
    call(
        &client,
        portal::OBJECT_PATH,
        notification::INTERFACE,
        "RemoveNotification",
        Some(&(app_id, portal_id).to_variant()),
    )
    .expect("RemoveNotification unknown id");
    assert_eq!(*daemon.closed.borrow(), vec![42u32]);

    gio::bus_unown_name(owner);
    drop(daemon);
}

fn notification_without_daemon_accepts_calls_gracefully() {
    let Some(bus) = start_bus() else {
        eprintln!("dbus-daemon is not available; skipping the headless notification probe");
        return;
    };
    let server = connect(&bus.address);
    let service = NotificationService::register(&server).expect("register notification portal");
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
    assert!(spin_until(
        &context,
        || acquired.get(),
        Duration::from_secs(5)
    ));

    let client = connect(&bus.address);
    let mut fields = HashMap::new();
    fields.insert("title".to_string(), "No daemon".to_variant());
    call(
        &client,
        portal::OBJECT_PATH,
        notification::INTERFACE,
        "AddNotification",
        Some(&("org.example.Test", "only", fields).to_variant()),
    )
    .expect("AddNotification without a daemon returns gracefully");
    assert_eq!(service.tracked_count(), 0);
    call(
        &client,
        portal::OBJECT_PATH,
        notification::INTERFACE,
        "RemoveNotification",
        Some(&("org.example.Test", "only").to_variant()),
    )
    .expect("RemoveNotification without a daemon returns gracefully");

    gio::bus_unown_name(owner);
}

#[test]
fn notification_portal_over_isolated_bus() {
    notification_without_daemon_accepts_calls_gracefully();
    notification_forwards_to_daemon_and_relays_actions_over_isolated_bus();
}
