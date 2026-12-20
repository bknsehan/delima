//! Live probe of the Print backend on a private `dbus-daemon` bus.
//!
//! Exercises the exported version, `PreparePrint` + `Request.Close`, the
//! `PreparePrint` introspection, and `Print` with real `h` descriptors for both
//! a CUPS destination (recorded by an injected executor) and an atomic local
//! PDF destination. Skipped when `dbus-daemon` is unavailable.

use std::cell::RefCell;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::rc::Rc;
use std::time::{Duration, Instant};

use delima_gtk_unity::portal;
use delima_gtk_unity::print::{
    self, Orientation, PrintDestination, PrintExecutor, PrintJob, PrintService, PrintSettings,
};
use gtk::gio;
use gtk::gio::prelude::UnixFDListExtManual;
use gtk::glib;
use gtk::glib::prelude::ToVariant;
use gtk::glib::variant::{Handle, ObjectPath};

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
struct RecordingExecutor {
    calls: RefCell<Vec<(String, PrintSettings, Vec<u8>)>>,
}

impl PrintExecutor for RecordingExecutor {
    fn print(
        &self,
        printer: &str,
        settings: &PrintSettings,
        _title: &str,
        data: &[u8],
    ) -> Result<(), String> {
        self.calls
            .borrow_mut()
            .push((printer.to_string(), settings.clone(), data.to_vec()));
        Ok(())
    }
}

fn scratch_file(name: &str, data: &[u8]) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "delima-print-bus-{}-{}-{name}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos()
    ));
    let mut file = std::fs::File::create(&path).expect("scratch file");
    file.write_all(data).expect("write scratch file");
    file.sync_all().expect("sync scratch file");
    path
}

fn call_print(
    client: &gio::DBusConnection,
    handle: &str,
    source: &std::fs::File,
    options: HashMap<String, glib::Variant>,
) -> Result<(u32, HashMap<String, glib::Variant>), glib::Error> {
    let fds = gio::UnixFDList::new();
    let index = fds.append(source).expect("append descriptor");
    let parameters = (
        object_path(handle),
        "org.example.Test",
        "",
        "Print test",
        Handle(index),
        options,
    )
        .to_variant();
    let (reply, _reply_fds) =
        glib::MainContext::default().block_on(client.call_with_unix_fd_list_future(
            Some(portal::BUS_NAME),
            portal::OBJECT_PATH,
            print::INTERFACE,
            "Print",
            Some(&parameters),
            None,
            gio::DBusCallFlags::NONE,
            5_000,
            Some(&fds),
        ))?;
    reply
        .get::<(u32, HashMap<String, glib::Variant>)>()
        .ok_or_else(|| {
            glib::Error::new(
                gio::IOErrorEnum::InvalidData,
                "Print did not answer (u, a{sv})",
            )
        })
}

#[test]
fn print_exports_prepare_and_delivers_prepared_jobs_over_an_isolated_bus() {
    let Some(bus) = start_bus() else {
        eprintln!("dbus-daemon is not available; skipping the live print probe");
        return;
    };

    let server = connect(&bus.address);
    let executor = Rc::new(RecordingExecutor::default());
    let executor_handle: Rc<dyn PrintExecutor> = executor.clone();
    let service = PrintService::register_with_executor(&server, executor_handle)
        .expect("register print portal");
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
        property(&client, print::INTERFACE, "version").get::<u32>(),
        Some(print::VERSION)
    );

    let discovered =
        print::parse_lpstat("printer Test is idle.\nsystem default destination: Test\n");
    assert_eq!(discovered.default.as_deref(), Some("Test"));
    assert_eq!(discovered.printers.len(), 1);
    assert!(discovered.printers[0].is_default);

    // PreparePrint either cancels through the Request object or answers the
    // headless error response; both paths are asserted.
    let handle = "/org/freedesktop/portal/desktop/request/test/prepare_print";
    let reply_slot: Rc<RefCell<Option<Result<glib::Variant, glib::Error>>>> =
        Rc::new(RefCell::new(None));
    let slot = reply_slot.clone();
    let mut settings = HashMap::new();
    settings.insert("n-copies".to_string(), 2i32.to_variant());
    settings.insert("orientation".to_string(), "landscape".to_variant());
    settings.insert("page-ranges".to_string(), "1-2".to_variant());
    let mut page_setup = HashMap::new();
    page_setup.insert("page-size".to_string(), "A4".to_variant());
    let mut options = HashMap::new();
    options.insert("modal".to_string(), true.to_variant());
    options.insert("accept_label".to_string(), "Print".to_variant());
    let parameters = (
        object_path(handle),
        "org.example.Test",
        "",
        "Print test",
        settings,
        page_setup,
        options,
    )
        .to_variant();
    client.call(
        Some(portal::BUS_NAME),
        portal::OBJECT_PATH,
        print::INTERFACE,
        "PreparePrint",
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
        if call_path(&client, handle, print::REQUEST_INTERFACE, "Close", None).is_ok() {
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
        "PreparePrint never answered"
    );
    let reply = reply_slot
        .borrow_mut()
        .take()
        .expect("reply slot")
        .expect("PreparePrint reply");
    let (response, results) = reply
        .get::<(u32, HashMap<String, glib::Variant>)>()
        .expect("decode PreparePrint");
    if close_result.is_some() {
        assert_eq!(response, print::RESPONSE_CANCELLED);
        assert!(results.is_empty());
        let after = call_path(&client, handle, print::REQUEST_INTERFACE, "Close", None);
        assert!(after.is_err(), "request object stayed exported after Close");
    } else {
        eprintln!("no display; PreparePrint answered the error response");
        assert_eq!(response, print::RESPONSE_ERROR);
    }
    assert_eq!(service.request_count(), 0);

    // A prepared CUPS job reaches the injected executor with its settings.
    let printer_data = b"%PDF-1.7 printer payload";
    let printer_source = scratch_file("printer.pdf", printer_data);
    service.store_token(
        "printer-token",
        PrintJob {
            destination: PrintDestination::Printer("Unit-Test".to_string()),
            settings: PrintSettings {
                copies: 2,
                orientation: Orientation::Landscape,
                page_range: "1-2".to_string(),
            },
            title: "Print test".to_string(),
        },
    );
    let mut print_options = HashMap::new();
    print_options.insert("token".to_string(), "printer-token".to_variant());
    let printer_source_file = std::fs::File::open(&printer_source).expect("open printer source");
    let (response, results) = call_print(
        &client,
        "/org/freedesktop/portal/desktop/request/test/print_cups",
        &printer_source_file,
        print_options,
    )
    .expect("decode Print to printer");
    assert_eq!(response, print::RESPONSE_SUCCESS);
    assert!(results.is_empty());
    {
        let calls = executor.calls.borrow();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "Unit-Test");
        assert_eq!(
            calls[0].1,
            PrintSettings {
                copies: 2,
                orientation: Orientation::Landscape,
                page_range: "1-2".to_string(),
            }
        );
        assert_eq!(calls[0].2, printer_data);
    }

    // A prepared PDF job is written atomically at the stored path.
    let pdf_data = b"%PDF-1.7 local payload";
    let pdf_source = scratch_file("pdf-source.pdf", pdf_data);
    let destination = std::env::temp_dir().join(format!(
        "delima-print-bus-out-{}-{}.pdf",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos()
    ));
    service.store_token(
        "pdf-token",
        PrintJob {
            destination: PrintDestination::Pdf {
                path: Some(destination.clone()),
                suggested_name: "Print test.pdf".to_string(),
            },
            settings: PrintSettings::default(),
            title: "Print test".to_string(),
        },
    );
    let mut print_options = HashMap::new();
    print_options.insert("token".to_string(), "pdf-token".to_variant());
    let pdf_source_file = std::fs::File::open(&pdf_source).expect("open pdf source");
    let (response, results) = call_print(
        &client,
        "/org/freedesktop/portal/desktop/request/test/print_pdf",
        &pdf_source_file,
        print_options,
    )
    .expect("decode Print to PDF");
    assert_eq!(response, print::RESPONSE_SUCCESS);
    assert!(results.is_empty());
    assert_eq!(
        std::fs::read(&destination).expect("read saved PDF"),
        pdf_data
    );
    let temporary_prefix = format!(
        ".{}.delima-print-",
        destination
            .file_name()
            .expect("destination file name")
            .to_string_lossy()
    );
    assert_eq!(
        std::fs::read_dir(destination.parent().expect("parent"))
            .expect("read output directory")
            .filter_map(|entry| entry.ok())
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(&temporary_prefix)
            })
            .count(),
        0,
        "temporary print file leaked"
    );
    assert_eq!(service.token_count(), 0);

    // A missing descriptor index must be refused instead of panicking.
    let bad_fds = gio::UnixFDList::new();
    let bad_index = bad_fds
        .append(&printer_source_file)
        .expect("append descriptor");
    let bad_parameters = (
        object_path("/org/freedesktop/portal/desktop/request/test/print_bad_fd"),
        "org.example.Test",
        "",
        "Print test",
        Handle(bad_index + 99),
        HashMap::<String, glib::Variant>::new(),
    )
        .to_variant();
    let (bad_reply, _) = glib::MainContext::default()
        .block_on(client.call_with_unix_fd_list_future(
            Some(portal::BUS_NAME),
            portal::OBJECT_PATH,
            print::INTERFACE,
            "Print",
            Some(&bad_parameters),
            None,
            gio::DBusCallFlags::NONE,
            5_000,
            Some(&bad_fds),
        ))
        .expect("Print bad fd reply");
    let (bad_response, _) = bad_reply
        .get::<(u32, HashMap<String, glib::Variant>)>()
        .expect("decode bad fd reply");
    assert_eq!(bad_response, print::RESPONSE_ERROR);
    assert_eq!(service.request_count(), 0);

    let _ = std::fs::remove_file(&printer_source);
    let _ = std::fs::remove_file(&pdf_source);
    let _ = std::fs::remove_file(&destination);
    gio::bus_unown_name(owner);
}
