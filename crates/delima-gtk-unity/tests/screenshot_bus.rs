//! Live probe of the Screenshot backend on a private `dbus-daemon` bus.
//!
//! A fake compositor capture socket serves synthetic RGBA frames; the test
//! verifies non-interactive capture + PNG file URI, `PickColor` `(ddd)` results
//! and interactive request cancellation/error handling.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::rc::Rc;
use std::thread;
use std::time::{Duration, Instant};

use delima_gtk_unity::portal;
use delima_gtk_unity::screenshot::{self, ScreenshotService};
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

fn property(
    client: &gio::DBusConnection,
    interface: &str,
    name: &str,
) -> glib::Variant {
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
        .expect("unbox property")
}

fn object_path(path: &str) -> ObjectPath {
    ObjectPath::try_from(path).expect("valid object path")
}

fn temporary_root(name: &str) -> PathBuf {
    static SERIAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let path = std::env::temp_dir().join(format!(
        "delima-screenshot-it-{}-{name}-{}",
        std::process::id(),
        SERIAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).expect("temp root");
    path
}

fn read_request_line(stream: &mut std::os::unix::net::UnixStream) -> String {
    let mut bytes = Vec::new();
    loop {
        let mut byte = [0u8; 1];
        match stream.read(&mut byte) {
            Ok(0) => break,
            Ok(_) => {
                if byte[0] == b'\n' {
                    break;
                }
                bytes.push(byte[0]);
            }
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

fn serve_frames(
    socket_path: &Path,
    frames: Vec<(u32, u32, Vec<u8>)>,
) -> thread::JoinHandle<()> {
    let listener = UnixListener::bind(socket_path).expect("bind fake capture socket");
    thread::spawn(move || {
        for (width, height, pixels) in frames {
            let (mut stream, _) = listener.accept().expect("accept capture client");
            let request = read_request_line(&mut stream);
            assert!(
                request.starts_with("STREAM output=primary region=full"),
                "unexpected capture request: {request}"
            );
            write!(stream, "OK {width} {height} rgba8 1\n").expect("write OK");
            let mut header = [0u8; 16];
            header[..4].copy_from_slice(b"CHFR");
            header[4..8].copy_from_slice(&width.to_le_bytes());
            header[8..12].copy_from_slice(&height.to_le_bytes());
            stream.write_all(&header).expect("write header");
            stream.write_all(&pixels).expect("write pixels");
            stream.flush().expect("flush frame");
        }
    })
}

fn option_map(entries: &[(&str, glib::Variant)]) -> HashMap<String, glib::Variant> {
    entries
        .iter()
        .map(|(key, value)| ((*key).to_string(), value.clone()))
        .collect()
}

#[test]
fn screenshot_captures_and_picks_color_over_isolated_bus() {
    let Some(bus) = start_bus() else {
        eprintln!("dbus-daemon is not available; skipping the live screenshot probe");
        return;
    };
    let root = temporary_root("bus");
    let socket_path = root.join("delima-capture.sock");
    let output_dir = root.join("shots");

    let frame_pixels = vec![
        10, 20, 30, 255, 40, 50, 60, 255, 70, 80, 90, 255, 100, 110, 120, 255,
    ];
    let server_handle = serve_frames(
        &socket_path,
        vec![
            (2, 2, frame_pixels.clone()),
            (2, 2, frame_pixels.clone()),
            (2, 2, frame_pixels),
        ],
    );

    let server = connect(&bus.address);
    let service = ScreenshotService::register_with_paths(
        &server,
        socket_path.clone(),
        output_dir.clone(),
    )
    .expect("register screenshot portal");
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
        property(&client, screenshot::INTERFACE, "AvailableTargets").get::<u32>(),
        Some(screenshot::AVAILABLE_TARGETS)
    );
    assert_eq!(
        property(&client, screenshot::INTERFACE, "version").get::<u32>(),
        Some(screenshot::VERSION)
    );

    // Non-interactive Screenshot writes a PNG and returns its file URI.
    let handle = "/org/freedesktop/portal/desktop/request/test/screenshot";
    let options = option_map(&[
        ("interactive", false.to_variant()),
        ("permission_store_checked", true.to_variant()),
    ]);
    let parameters = (
        object_path(handle),
        "org.example.Test",
        "",
        options,
    )
        .to_variant();
    let reply = call_path(
        &client,
        portal::OBJECT_PATH,
        screenshot::INTERFACE,
        "Screenshot",
        Some(&parameters),
    )
    .expect("Screenshot");
    let (response, results) = reply
        .get::<(u32, HashMap<String, glib::Variant>)>()
        .expect("decode Screenshot");
    assert_eq!(response, screenshot::RESPONSE_SUCCESS);
    let uri = results
        .get("uri")
        .and_then(|value| value.get::<String>())
        .expect("screenshot uri");
    assert!(uri.starts_with("file://"), "unexpected uri {uri}");
    let saved = gio::File::for_uri(&uri).path().expect("local file uri");
    assert!(saved.is_file(), "screenshot file missing: {}", saved.display());
    let bytes = std::fs::read(&saved).expect("read png");
    assert!(bytes.starts_with(b"\x89PNG\r\n\x1a\n"), "saved file is not a PNG");
    assert_eq!(service.request_count(), 0);

    // Unsupported target returns the error response without touching capture.
    let bad_options = option_map(&[("target", screenshot::TARGET_AREA.to_variant())]);
    let parameters = (
        object_path("/org/freedesktop/portal/desktop/request/test/bad_target"),
        "org.example.Test",
        "",
        bad_options,
    )
        .to_variant();
    let reply = call_path(
        &client,
        portal::OBJECT_PATH,
        screenshot::INTERFACE,
        "Screenshot",
        Some(&parameters),
    )
    .expect("Screenshot bad target");
    let (response, _) = reply
        .get::<(u32, HashMap<String, glib::Variant>)>()
        .expect("decode bad target");
    assert_eq!(response, screenshot::RESPONSE_ERROR);

    // PickColor (headless/sample path) returns the centre pixel as `(ddd)`.
    let color_options = option_map(&[("interactive", false.to_variant())]);
    let parameters = (
        object_path("/org/freedesktop/portal/desktop/request/test/pick"),
        "org.example.Test",
        "",
        color_options,
    )
        .to_variant();
    let reply = call_path(
        &client,
        portal::OBJECT_PATH,
        screenshot::INTERFACE,
        "PickColor",
        Some(&parameters),
    )
    .expect("PickColor");
    let (response, results) = reply
        .get::<(u32, HashMap<String, glib::Variant>)>()
        .expect("decode PickColor");
    assert_eq!(response, screenshot::RESPONSE_SUCCESS);
    let color = results.get("color").expect("color result");
    assert_eq!(color.type_().as_str(), "(ddd)");
    let (r, g, b) = color.get::<(f64, f64, f64)>().expect("color tuple");
    // Centre of the 2x2 frame is pixel (1,1) = (100, 110, 120).
    assert!((r - 100.0 / 255.0).abs() < f64::EPSILON);
    assert!((g - 110.0 / 255.0).abs() < f64::EPSILON);
    assert!((b - 120.0 / 255.0).abs() < f64::EPSILON);

    // Interactive Screenshot either opens the dialog (cancel via Request.Close)
    // or answers the error response on a headless host.
    let interactive_handle = "/org/freedesktop/portal/desktop/request/test/interactive";
    let reply_slot: Rc<RefCell<Option<Result<glib::Variant, glib::Error>>>> =
        Rc::new(RefCell::new(None));
    let slot = reply_slot.clone();
    let options = option_map(&[("interactive", true.to_variant())]);
    let parameters = (
        object_path(interactive_handle),
        "org.example.Test",
        "",
        options,
    )
        .to_variant();
    client.call(
        Some(portal::BUS_NAME),
        portal::OBJECT_PATH,
        screenshot::INTERFACE,
        "Screenshot",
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
            interactive_handle,
            screenshot::REQUEST_INTERFACE,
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
        "interactive Screenshot never answered"
    );
    let reply = reply_slot
        .borrow_mut()
        .take()
        .expect("reply slot")
        .expect("Screenshot reply");
    let (response, _) = reply
        .get::<(u32, HashMap<String, glib::Variant>)>()
        .expect("decode interactive");
    if closed {
        assert_eq!(response, screenshot::RESPONSE_CANCELLED);
    } else {
        assert_eq!(response, screenshot::RESPONSE_ERROR);
    }
    assert_eq!(service.request_count(), 0);

    gio::bus_unown_name(owner);
    let _ = server_handle.join();
    let _ = std::fs::remove_dir_all(&root);
}
