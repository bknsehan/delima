//! Live probe of the Wallpaper backend on a private `dbus-daemon` bus.
//!
//! The test validates URI rejection, atomic `appearance.conf` updates without
//! a preview, and the preview cancel/error path.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::rc::Rc;
use std::time::{Duration, Instant};

use delima_gtk_unity::portal;
use delima_gtk_unity::wallpaper::{self, WallpaperService};
use gtk::gio;
use gtk::gio::prelude::FileExt;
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

fn response_of(reply: &glib::Variant) -> u32 {
    reply
        .child_value(0)
        .get::<u32>()
        .unwrap_or_else(|| reply.get::<u32>().unwrap_or(999))
}

fn object_path(path: &str) -> ObjectPath {
    ObjectPath::try_from(path).expect("valid object path")
}

fn temporary_root(name: &str) -> PathBuf {
    static SERIAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let path = std::env::temp_dir().join(format!(
        "delima-wallpaper-it-{}-{name}-{}",
        std::process::id(),
        SERIAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).expect("temp root");
    path
}

#[test]
fn wallpaper_validates_uri_and_updates_appearance_over_isolated_bus() {
    let Some(bus) = start_bus() else {
        eprintln!("dbus-daemon is not available; skipping the live wallpaper probe");
        return;
    };
    let root = temporary_root("bus");
    let appearance_path = root.join("appearance.conf");
    let image_path = root.join("wall.png");
    let second_image = root.join("wall2.png");
    std::fs::write(&image_path, b"\x89PNG\r\n\x1a\n").expect("write image");
    std::fs::write(&second_image, b"\x89PNG\r\n\x1a\n").expect("write second image");

    let server = connect(&bus.address);
    let service = WallpaperService::register_with_appearance_path(
        &server,
        appearance_path.clone(),
    )
    .expect("register wallpaper portal");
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

    // Reject remote and non-existent URIs with response 2.
    for uri in [
        "https://example.invalid/wall.png".to_string(),
        format!("file://{}", root.join("missing.png").display()),
    ] {
        let parameters = (
            object_path("/org/freedesktop/portal/desktop/request/test/bad_uri"),
            "org.example.Test",
            "",
            uri,
            HashMap::<String, glib::Variant>::new(),
        )
            .to_variant();
        let reply = call_path(
            &client,
            portal::OBJECT_PATH,
            wallpaper::INTERFACE,
            "SetWallpaperURI",
            Some(&parameters),
        )
        .expect("SetWallpaperURI invalid");
        assert_eq!(response_of(&reply), wallpaper::RESPONSE_ERROR);
        assert!(!appearance_path.exists());
    }

    // Apply a valid local image without preview.
    let uri = gio::File::for_path(&image_path).uri().to_string();
    let mut options = HashMap::new();
    options.insert("set-on".to_string(), "background".to_variant());
    let parameters = (
        object_path("/org/freedesktop/portal/desktop/request/test/set"),
        "org.example.Test",
        "",
        uri,
        options,
    )
        .to_variant();
    let reply = call_path(
        &client,
        portal::OBJECT_PATH,
        wallpaper::INTERFACE,
        "SetWallpaperURI",
        Some(&parameters),
    )
    .expect("SetWallpaperURI");
    assert_eq!(response_of(&reply), wallpaper::RESPONSE_SUCCESS);
    let appearance = tupai::load_appearance(&appearance_path);
    assert_eq!(
        appearance.wallpaper.as_deref(),
        Some(std::fs::canonicalize(&image_path).expect("canonical").as_path())
    );

    // Preview path: cancel via Request.Close when a display exists, or answer
    // the error response on a headless host.
    let preview_handle = "/org/freedesktop/portal/desktop/request/test/preview";
    let second_uri = gio::File::for_path(&second_image).uri().to_string();
    let mut options = HashMap::new();
    options.insert("show-preview".to_string(), true.to_variant());
    let reply_slot: Rc<RefCell<Option<Result<glib::Variant, glib::Error>>>> =
        Rc::new(RefCell::new(None));
    let slot = reply_slot.clone();
    let parameters = (
        object_path(preview_handle),
        "org.example.Test",
        "",
        second_uri,
        options,
    )
        .to_variant();
    client.call(
        Some(portal::BUS_NAME),
        portal::OBJECT_PATH,
        wallpaper::INTERFACE,
        "SetWallpaperURI",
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
            preview_handle,
            wallpaper::REQUEST_INTERFACE,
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
        "preview SetWallpaperURI never answered"
    );
    let reply = reply_slot
        .borrow_mut()
        .take()
        .expect("reply slot")
        .expect("preview reply");
    let response = response_of(&reply);
    if closed {
        assert_eq!(response, wallpaper::RESPONSE_CANCELLED);
    } else {
        assert_eq!(response, wallpaper::RESPONSE_ERROR);
    }
    // Cancellation/error must leave the previously applied wallpaper intact.
    assert_eq!(
        tupai::load_appearance(&appearance_path).wallpaper,
        Some(std::fs::canonicalize(&image_path).expect("canonical"))
    );
    assert_eq!(service.request_count(), 0);

    gio::bus_unown_name(owner);
    let _ = std::fs::remove_dir_all(&root);
}
