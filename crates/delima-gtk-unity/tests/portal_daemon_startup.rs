//! Daemon startup probe on a private bus.
//!
//! Spawns the real `xdg-desktop-portal-delima` binary with an unwritable
//! appearance directory (as under greetd's `greeter` user) and a fake,
//! deliberately unresponsive `org.freedesktop.portal.Settings` service. The
//! backend must stay alive and answer its own `Settings.ReadAll` without
//! initializing GTK (which would block on the fake portal name).
//! Skipped when `dbus-daemon` is unavailable.

use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use delima_gtk_unity::portal;
use gtk::gio;
use gtk::glib;
use gtk::glib::prelude::ToVariant;

const FAKE_PORTAL_SETTINGS_NAME: &str = "org.freedesktop.portal.Settings";

const EXPECTED_INTERFACES: &[&str] = &[
    "org.freedesktop.impl.portal.Settings",
    "org.freedesktop.impl.portal.ScreenCast",
    "org.freedesktop.impl.portal.FileChooser",
    "org.freedesktop.impl.portal.Access",
    "org.freedesktop.impl.portal.Notification",
    "org.freedesktop.impl.portal.Screenshot",
    "org.freedesktop.impl.portal.Wallpaper",
    "org.freedesktop.impl.portal.Account",
    "org.freedesktop.impl.portal.Inhibit",
    "org.freedesktop.impl.portal.AppChooser",
    "org.freedesktop.impl.portal.Email",
    "org.freedesktop.impl.portal.DynamicLauncher",
    "org.freedesktop.impl.portal.Print",
];

const FAKE_PORTAL_SETTINGS_XML: &str = r#"<node>
  <interface name="org.freedesktop.portal.Settings">
    <method name="ReadAll">
      <arg type="as" name="namespaces" direction="in"/>
      <arg type="a{sa{sv}}" name="value" direction="out"/>
    </method>
    <method name="ReadOne">
      <arg type="s" name="namespace" direction="in"/>
      <arg type="s" name="key" direction="in"/>
      <arg type="v" name="value" direction="out"/>
    </method>
    <method name="Read">
      <arg type="s" name="namespace" direction="in"/>
      <arg type="s" name="key" direction="in"/>
      <arg type="v" name="value" direction="out"/>
    </method>
    <signal name="SettingChanged">
      <arg type="s" name="namespace"/>
      <arg type="s" name="key"/>
      <arg type="v" name="value"/>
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

struct Daemon {
    child: Child,
}

impl Daemon {
    fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        self.kill();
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

fn temporary_root(name: &str) -> PathBuf {
    static SERIAL: AtomicU64 = AtomicU64::new(0);
    let path = std::env::temp_dir().join(format!(
        "delima-portal-startup-{}-{name}-{}",
        std::process::id(),
        SERIAL.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&path);
    path
}

// Probe only the child we spawned. Auto-activation can start the installed
// portal on this private bus before the test binary acquires its name.
fn introspect(client: &gio::DBusConnection) -> Result<String, glib::Error> {
    client
        .call_sync(
            Some(portal::BUS_NAME),
            portal::OBJECT_PATH,
            "org.freedesktop.DBus.Introspectable",
            "Introspect",
            None,
            None,
            gio::DBusCallFlags::NO_AUTO_START,
            1_000,
            None::<&gio::Cancellable>,
        )
        .map(|reply| reply.child_value(0).get::<String>().unwrap_or_default())
}

fn read_all(client: &gio::DBusConnection) -> Result<glib::Variant, glib::Error> {
    client.call_sync(
        Some(portal::BUS_NAME),
        portal::OBJECT_PATH,
        portal::INTERFACE,
        "ReadAll",
        Some(&(Vec::<String>::new(),).to_variant()),
        None,
        gio::DBusCallFlags::NO_AUTO_START,
        1_000,
        None::<&gio::Cancellable>,
    )
}

#[test]
fn daemon_starts_when_config_dir_is_unwritable_and_serves_settings_without_gtk() {
    let Some(bus) = start_bus() else {
        eprintln!("dbus-daemon is not available; skipping the portal daemon startup probe");
        return;
    };

    // Own the portal Settings name and never reply to method calls. If the
    // daemon initialized GTK, GTK's synchronous portal lookup would block here
    // and the backend would never answer its own Settings interface.
    let fake_portal = connect(&bus.address);
    let reply = fake_portal
        .call_sync(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "RequestName",
            Some(&(FAKE_PORTAL_SETTINGS_NAME, 0u32).to_variant()),
            None,
            gio::DBusCallFlags::NONE,
            5_000,
            None::<&gio::Cancellable>,
        )
        .expect("acquire fake portal Settings name");
    assert_eq!(
        reply.child_value(0).get::<u32>(),
        Some(1),
        "fake portal Settings name must be the primary owner"
    );
    let fake_node = gio::DBusNodeInfo::for_xml(FAKE_PORTAL_SETTINGS_XML).expect("fake XML");
    let fake_interface = fake_node
        .lookup_interface(FAKE_PORTAL_SETTINGS_NAME)
        .expect("fake interface");
    let _fake_registration = fake_portal
        .register_object("/org/freedesktop/portal/desktop", &fake_interface)
        .method_call(
            |_connection, _sender, _path, _interface, _method, _parameters, _invocation| {
                // Intentionally never reply.
            },
        )
        .build()
        .expect("register fake portal Settings");

    let root = temporary_root("unwritable");
    fs::create_dir_all(&root).expect("scratch root");
    let blocker = root.join("blocker");
    fs::write(&blocker, b"not a directory").expect("blocker file");
    let appearance = blocker.join("delima").join("appearance.conf");

    let mut child = Command::new(env!("CARGO_BIN_EXE_xdg-desktop-portal-delima"))
        .env("DBUS_SESSION_BUS_ADDRESS", &bus.address)
        .env("DELIMA_APPEARANCE_FILE", &appearance)
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("WAYLAND_SOCKET")
        .env_remove("DISPLAY")
        .env_remove("GDK_DEBUG")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn xdg-desktop-portal-delima");
    let stderr_pipe = child.stderr.take().expect("daemon stderr");
    let stderr_reader = std::thread::spawn(move || {
        let mut text = String::new();
        let mut pipe = stderr_pipe;
        let _ = pipe.read_to_string(&mut text);
        text
    });
    let mut daemon = Daemon { child };

    let client = connect(&bus.address);
    let started = Instant::now();
    let reply = loop {
        match read_all(&client) {
            Ok(reply) => break reply,
            Err(error) => {
                if started.elapsed() >= Duration::from_secs(15) {
                    panic!("portal Settings never became responsive: {error}");
                }
                std::thread::sleep(Duration::from_millis(25));
            }
        }
    };
    let all = reply
        .child_value(0)
        .get::<HashMap<String, HashMap<String, glib::Variant>>>()
        .expect("decode ReadAll");
    assert_eq!(all[portal::APPEARANCE_NAMESPACE].len(), 3);
    assert_eq!(all[portal::GNOME_NAMESPACE].len(), 2);

    // Every backend must be exported on the shared object path. GDBus
    // aggregates the per-interface registrations in its introspection XML.
    let started = Instant::now();
    let mut xml = introspect(&client).unwrap_or_default();
    loop {
        if EXPECTED_INTERFACES
            .iter()
            .all(|interface| xml.contains(interface))
        {
            break;
        }
        if started.elapsed() >= Duration::from_secs(15) {
            panic!("portal backend did not export every interface; introspection: {xml}");
        }
        std::thread::sleep(Duration::from_millis(25));
        xml = introspect(&client).unwrap_or_default();
    }

    let alive = daemon.child.try_wait().expect("poll daemon").is_none();
    daemon.kill();
    let stderr = stderr_reader.join().expect("join stderr reader");
    let _ = fs::remove_dir_all(root);

    assert!(alive, "portal daemon exited early; stderr: {stderr}");
    assert!(
        stderr.contains("watch failed"),
        "expected a non-fatal watch warning, got: {stderr}"
    );
}
