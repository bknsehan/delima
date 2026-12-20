//! `org.freedesktop.impl.portal.Print` backend.
//!
//! `PreparePrint` shows a Tupai dialog with the CUPS printers discovered by
//! `lpstat -p -d` plus an always-available **Save as PDF** destination, then
//! stores a short-lived in-memory token for the chosen destination and print
//! settings. `Print` consumes that token, reads the PDF/PostScript stream from
//! the `h` file descriptor and either pipes it to `lp` or writes it to disk.
//!
//! The descriptor is duplicated out of the D-Bus message with
//! [`gio::UnixFDListExtManual::get`] while the invocation is still alive, so
//! all descriptor handling stays in safe Rust. Nothing is ever passed through
//! a shell: `lp` receives argv entries built from validated printer names.

use std::cell::RefCell;
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::time::{Duration, Instant};

use gtk::gio;
use gtk::glib;
use gtk::glib::prelude::ToVariant;
use gtk::glib::variant::Handle;
use gtk::prelude::*;
use tupai::{TupaiDialog, TupaiFileFilter, TupaiFilePicker, TupaiFilePickerMode};

use crate::portal::OBJECT_PATH as PORTAL_OBJECT_PATH;

/// Backend interface implemented here.
pub const INTERFACE: &str = "org.freedesktop.impl.portal.Print";
/// Request interface exported while a print request is in flight.
pub const REQUEST_INTERFACE: &str = "org.freedesktop.impl.portal.Request";
/// Interface version matching the Print portal specification.
pub const VERSION: u32 = 3;

/// Response code: the print job was accepted or saved.
pub const RESPONSE_SUCCESS: u32 = 0;
/// Response code: the user cancelled or the request was closed.
pub const RESPONSE_CANCELLED: u32 = 1;
/// Response code: the job could not be prepared or delivered.
pub const RESPONSE_ERROR: u32 = 2;

/// Label used for the local PDF destination.
pub const SAVE_AS_PDF: &str = "Save as PDF";

/// How long a prepared print token stays valid.
pub const TOKEN_TTL: Duration = Duration::from_secs(600);

/// Introspection data for `org.freedesktop.impl.portal.Print`.
pub const XML: &str = r#"<node>
  <interface name="org.freedesktop.impl.portal.Print">
    <method name="PreparePrint">
      <arg type="o" name="handle" direction="in"/>
      <arg type="s" name="app_id" direction="in"/>
      <arg type="s" name="parent_window" direction="in"/>
      <arg type="s" name="title" direction="in"/>
      <arg type="a{sv}" name="settings" direction="in"/>
      <arg type="a{sv}" name="page_setup" direction="in"/>
      <arg type="a{sv}" name="options" direction="in"/>
      <arg type="u" name="response" direction="out"/>
      <arg type="a{sv}" name="results" direction="out"/>
    </method>
    <method name="Print">
      <arg type="o" name="handle" direction="in"/>
      <arg type="s" name="app_id" direction="in"/>
      <arg type="s" name="parent_window" direction="in"/>
      <arg type="s" name="title" direction="in"/>
      <arg type="h" name="fd" direction="in"/>
      <arg type="a{sv}" name="options" direction="in"/>
      <arg type="u" name="response" direction="out"/>
      <arg type="a{sv}" name="results" direction="out"/>
    </method>
    <property name="version" type="u" access="read"/>
  </interface>
</node>"#;

/// Introspection data for `org.freedesktop.impl.portal.Request`.
pub const REQUEST_XML: &str = r#"<node>
  <interface name="org.freedesktop.impl.portal.Request">
    <method name="Close"/>
  </interface>
</node>"#;

/// A CUPS destination discovered from `lpstat`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Printer {
    /// Queue name passed to `lp -d`.
    pub name: String,
    /// Whether `lpstat` reports it as the system default.
    pub is_default: bool,
    /// Remaining `lpstat` status text.
    pub status: String,
}

/// The parsed result of `lpstat -p -d`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PrinterList {
    /// Printers in `lpstat` order.
    pub printers: Vec<Printer>,
    /// System default destination, when one is configured.
    pub default: Option<String>,
}

impl PrinterList {
    /// Whether no CUPS queue was discovered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.printers.is_empty()
    }
}

/// Parses `lpstat -p -d` output.
#[must_use]
pub fn parse_lpstat(output: &str) -> PrinterList {
    let mut list = PrinterList::default();
    for line in output.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("printer ") {
            let mut parts = rest.splitn(2, char::is_whitespace);
            let Some(name) = parts.next().filter(|name| !name.is_empty()) else {
                continue;
            };
            if list.printers.iter().any(|printer| printer.name == name) {
                continue;
            }
            let status = parts.next().unwrap_or("").trim().to_string();
            list.printers.push(Printer {
                name: name.to_string(),
                is_default: false,
                status,
            });
        } else if let Some(rest) = line.strip_prefix("system default destination:") {
            let name = rest.trim();
            if !name.is_empty() {
                list.default = Some(name.to_string());
            }
        }
    }
    if let Some(default) = &list.default {
        for printer in &mut list.printers {
            printer.is_default = &printer.name == default;
        }
    }
    list
}

/// Runs `lpstat -p -d` and parses it, returning an empty list on any failure.
#[must_use]
pub fn discover_printers() -> PrinterList {
    let output = match Command::new("lpstat").args(["-p", "-d"]).output() {
        Ok(output) => output,
        Err(_) => return PrinterList::default(),
    };
    if !output.status.success() {
        return PrinterList::default();
    }
    parse_lpstat(&String::from_utf8_lossy(&output.stdout))
}

/// Paper orientation exposed by the print dialog.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Orientation {
    /// Portrait (CUPS `orientation-requested=3`).
    #[default]
    Portrait,
    /// Landscape (CUPS `orientation-requested=4`).
    Landscape,
}

impl Orientation {
    /// Portal/GtkPrintSettings spelling.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Portrait => "portrait",
            Self::Landscape => "landscape",
        }
    }

    /// CUPS `orientation-requested` value.
    #[must_use]
    pub fn cups_code(self) -> u32 {
        match self {
            Self::Portrait => 3,
            Self::Landscape => 4,
        }
    }

    /// Dialog dropdown index.
    #[must_use]
    pub fn index(self) -> u32 {
        match self {
            Self::Portrait => 0,
            Self::Landscape => 1,
        }
    }

    fn from_index(index: u32) -> Self {
        match index {
            1 => Self::Landscape,
            _ => Self::Portrait,
        }
    }
}

/// Copied settings offered by the print dialog.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PrintSettings {
    /// Number of copies, at least 1.
    pub copies: u32,
    /// Page orientation.
    pub orientation: Orientation,
    /// CUPS page range (`1-3,5`), empty for every page.
    pub page_range: String,
}

impl Default for PrintSettings {
    fn default() -> Self {
        Self {
            copies: 1,
            orientation: Orientation::Portrait,
            page_range: String::new(),
        }
    }
}

impl PrintSettings {
    /// Reads the settings accepted from the portal frontend.
    #[must_use]
    pub fn parse(settings: &HashMap<String, glib::Variant>) -> Self {
        let copies = settings
            .get("n-copies")
            .and_then(variant_u32)
            .filter(|copies| *copies > 0)
            .unwrap_or(1);
        let orientation = settings
            .get("orientation")
            .and_then(parse_orientation)
            .unwrap_or_default();
        let page_range = settings
            .get("page-ranges")
            .and_then(|value| value.get::<String>())
            .map(|range| range.trim().to_string())
            .unwrap_or_default();
        Self {
            copies,
            orientation,
            page_range,
        }
    }

    /// Serializes back into the portal's `a{sv}` settings shape.
    #[must_use]
    pub fn to_variant_map(&self) -> HashMap<String, glib::Variant> {
        let mut settings = HashMap::new();
        settings.insert(
            "n-copies".to_string(),
            i32::try_from(self.copies).unwrap_or(i32::MAX).to_variant(),
        );
        settings.insert(
            "orientation".to_string(),
            self.orientation.as_str().to_variant(),
        );
        if !self.page_range.is_empty() {
            settings.insert(
                "page-ranges".to_string(),
                self.page_range.clone().to_variant(),
            );
        }
        settings
    }
}

fn variant_u32(value: &glib::Variant) -> Option<u32> {
    value
        .get::<u32>()
        .or_else(|| {
            value
                .get::<i32>()
                .and_then(|value| u32::try_from(value).ok())
        })
        .or_else(|| {
            value
                .get::<i64>()
                .and_then(|value| u32::try_from(value).ok())
        })
}

fn parse_orientation(value: &glib::Variant) -> Option<Orientation> {
    if let Some(text) = value.get::<String>() {
        return match text.trim().to_ascii_lowercase().as_str() {
            "portrait" => Some(Orientation::Portrait),
            "landscape" => Some(Orientation::Landscape),
            _ => None,
        };
    }
    match variant_u32(value)? {
        3 => Some(Orientation::Portrait),
        4 => Some(Orientation::Landscape),
        _ => None,
    }
}

/// Where a prepared print job is delivered.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PrintDestination {
    /// An existing CUPS queue.
    Printer(String),
    /// A local PDF file. `None` asks the user at delivery time.
    Pdf {
        /// Pre-selected output path, when one is already known.
        path: Option<PathBuf>,
        /// Suggested file name for the picker.
        suggested_name: String,
    },
}

/// A prepared print job behind an in-memory token.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PrintJob {
    /// Selected destination.
    pub destination: PrintDestination,
    /// Chosen print settings.
    pub settings: PrintSettings,
    /// Document title.
    pub title: String,
}

/// Delivers print data to a CUPS queue.
///
/// Implemented by [`CupsPrintExecutor`] in production and by recording stubs
/// in tests, which keeps the live `lp` binary out of the test suite.
pub trait PrintExecutor {
    /// Sends `data` to `printer`.
    fn print(
        &self,
        printer: &str,
        settings: &PrintSettings,
        title: &str,
        data: &[u8],
    ) -> Result<(), String>;
}

/// The production executor, running `lp` with argv arguments (never a shell).
pub struct CupsPrintExecutor;

impl PrintExecutor for CupsPrintExecutor {
    fn print(
        &self,
        printer: &str,
        settings: &PrintSettings,
        title: &str,
        data: &[u8],
    ) -> Result<(), String> {
        cups_print(printer, settings, title, data)
    }
}

fn cups_print(
    printer: &str,
    settings: &PrintSettings,
    title: &str,
    data: &[u8],
) -> Result<(), String> {
    if printer.is_empty() {
        return Err("no printer was selected".to_string());
    }
    let mut command = Command::new("lp");
    command.args(["-d", printer]);
    if !title.trim().is_empty() {
        command.args(["-t", title]);
    }
    if settings.copies > 1 {
        command.args(["-n", &settings.copies.to_string()]);
    }
    command.args([
        "-o",
        &format!("orientation-requested={}", settings.orientation.cups_code()),
    ]);
    if let Some(page_range) = valid_page_ranges(&settings.page_range) {
        command.args(["-o", &format!("page-ranges={page_range}")]);
    }
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = command
        .spawn()
        .map_err(|error| format!("could not run lp: {error}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        if let Err(error) = stdin.write_all(data) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("could not send print data to lp: {error}"));
        }
    }
    let output = child
        .wait_with_output()
        .map_err(|error| format!("could not wait for lp: {error}"))?;
    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        Err(if !stderr.is_empty() {
            format!("lp failed: {stderr}")
        } else if !stdout.is_empty() {
            format!("lp failed: {stdout}")
        } else {
            "lp failed".to_string()
        })
    }
}

/// Validates a CUPS page range: digits, commas and hyphens only.
#[must_use]
pub fn valid_page_ranges(range: &str) -> Option<&str> {
    let range = range.trim();
    if range.is_empty() {
        return None;
    }
    let mut has_digit = false;
    for character in range.chars() {
        match character {
            '0'..='9' => has_digit = true,
            ',' | '-' => {}
            _ => return None,
        }
    }
    if !has_digit
        || range.starts_with(',')
        || range.ends_with(',')
        || range.starts_with('-')
        || range.ends_with('-')
    {
        return None;
    }
    Some(range)
}

/// Suggested `.pdf` file name derived from the document title.
#[must_use]
pub fn suggested_pdf_name(title: &str) -> String {
    let title = title.trim();
    let base = if title.is_empty() {
        "Print Output"
    } else {
        title
    };
    let sanitized: String = base
        .chars()
        .map(|character| {
            if character.is_control() || matches!(character, '/' | '\\' | ':') {
                '_'
            } else {
                character
            }
        })
        .collect();
    let sanitized = sanitized.trim_matches('.').trim();
    let base = if sanitized.is_empty() {
        "Print Output"
    } else {
        sanitized
    };
    if base.to_ascii_lowercase().ends_with(".pdf") {
        base.to_string()
    } else {
        format!("{base}.pdf")
    }
}

fn read_fd(fd: OwnedFd) -> std::io::Result<Vec<u8>> {
    let mut file = File::from(fd);
    let mut data = Vec::new();
    file.read_to_end(&mut data)?;
    Ok(data)
}

/// Writes `data` to `path` via a sibling temporary file and an atomic rename.
pub fn write_pdf_atomically(path: &Path, data: &[u8]) -> Result<(), String> {
    let file_name = path
        .file_name()
        .ok_or_else(|| format!("{} has no file name", path.display()))?;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut temporary_name = std::ffi::OsString::from(".");
    temporary_name.push(file_name);
    temporary_name.push(format!(".delima-print-{}.tmp", gio::dbus_generate_guid()));
    let temporary = parent.join(temporary_name);

    let result = (|| -> std::io::Result<()> {
        let mut file = File::create(&temporary)?;
        file.write_all(data)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temporary, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result.map_err(|error| format!("could not write {}: {error}", path.display()))
}

/// Generates a fresh print token.
#[must_use]
pub fn generate_token() -> String {
    gio::dbus_generate_guid().to_string()
}

/// Builds the `PreparePrint` results dictionary.
#[must_use]
pub fn prepare_results(
    settings: &PrintSettings,
    page_setup: &HashMap<String, glib::Variant>,
    token: &str,
) -> HashMap<String, glib::Variant> {
    let mut results = HashMap::new();
    results.insert(
        "settings".to_string(),
        settings.to_variant_map().to_variant(),
    );
    results.insert("page-setup".to_string(), page_setup.to_variant());
    results.insert("token".to_string(), token.to_variant());
    results
}

fn option_string(options: &HashMap<String, glib::Variant>, key: &str) -> Option<String> {
    options
        .get(key)
        .and_then(|value| value.get::<String>())
        .filter(|value| !value.is_empty())
}

// --------------------------------------------------------------- lifecycle

struct StoredJob {
    job: PrintJob,
    created: Instant,
}

struct RequestState {
    invocation: Option<gio::DBusMethodInvocation>,
    registration: gio::RegistrationId,
    dialog: Option<TupaiDialog>,
    picker: Option<TupaiFilePicker>,
}

struct Inner {
    requests: HashMap<String, RequestState>,
    tokens: HashMap<String, StoredJob>,
    theme: Option<tupai::ThemeManager>,
}

#[derive(Clone)]
struct Shared {
    inner: Rc<RefCell<Inner>>,
    connection: gio::DBusConnection,
    request_interface: gio::DBusInterfaceInfo,
    executor: Rc<dyn PrintExecutor>,
}

/// The exported `org.freedesktop.impl.portal.Print` object.
pub struct PrintService {
    connection: gio::DBusConnection,
    shared: Shared,
    _node: gio::DBusNodeInfo,
    _request_node: gio::DBusNodeInfo,
    registration: Option<gio::RegistrationId>,
}

impl PrintService {
    /// Registers the Print interface with the real CUPS executor.
    pub fn register(connection: &gio::DBusConnection) -> Result<Self, glib::Error> {
        Self::register_with_executor(connection, Rc::new(CupsPrintExecutor))
    }

    /// Registers the Print interface with an injected executor.
    ///
    /// Bus tests use this so they never run `lp`.
    pub fn register_with_executor(
        connection: &gio::DBusConnection,
        executor: Rc<dyn PrintExecutor>,
    ) -> Result<Self, glib::Error> {
        let node = gio::DBusNodeInfo::for_xml(XML)?;
        let interface = node
            .lookup_interface(INTERFACE)
            .expect("Print XML declares its own interface");
        let request_node = gio::DBusNodeInfo::for_xml(REQUEST_XML)?;
        let request_interface = request_node
            .lookup_interface(REQUEST_INTERFACE)
            .expect("Request XML declares its own interface");

        let shared = Shared {
            inner: Rc::new(RefCell::new(Inner {
                requests: HashMap::new(),
                tokens: HashMap::new(),
                theme: None,
            })),
            connection: connection.clone(),
            request_interface,
            executor,
        };

        let callback = shared.clone();
        let registration = connection
            .register_object(PORTAL_OBJECT_PATH, &interface)
            .method_call(
                move |_connection, _sender, _path, _interface, method, parameters, invocation| {
                    callback.dispatch(method, parameters, invocation);
                },
            )
            .property(|_connection, _sender, _path, _interface, name| match name {
                "version" => VERSION.to_variant(),
                _ => 0u32.to_variant(),
            })
            .build()?;

        Ok(Self {
            connection: connection.clone(),
            shared,
            _node: node,
            _request_node: request_node,
            registration: Some(registration),
        })
    }

    /// Stores a prepared job under `token`.
    ///
    /// `PreparePrint` uses this internally; bus tests seed a deterministic job
    /// so they can exercise `Print` without a display.
    pub fn store_token(&self, token: &str, job: PrintJob) {
        self.shared.store_token(token, job);
    }

    /// Number of pending print requests (for tests and diagnostics).
    #[must_use]
    pub fn request_count(&self) -> usize {
        self.shared.inner.borrow().requests.len()
    }

    /// Number of live print tokens.
    #[must_use]
    pub fn token_count(&self) -> usize {
        self.shared.inner.borrow().tokens.len()
    }

    /// Cancels every pending request and closes any open picker.
    pub fn shutdown(&self) {
        self.shared.shutdown_all();
    }
}

impl Drop for PrintService {
    fn drop(&mut self) {
        self.shared.shutdown_all();
        self.shared.inner.borrow_mut().tokens.clear();
        if let Some(registration) = self.registration.take() {
            let _ = self.connection.unregister_object(registration);
        }
    }
}

impl Shared {
    fn dispatch(
        &self,
        method: &str,
        parameters: glib::Variant,
        invocation: gio::DBusMethodInvocation,
    ) {
        match method {
            "PreparePrint" => self.prepare_print(&parameters, invocation),
            "Print" => self.print(&parameters, invocation),
            other => invocation.return_dbus_error(
                "org.freedesktop.DBus.Error.UnknownMethod",
                &format!("{other} is not implemented"),
            ),
        }
    }

    fn prepare_print(&self, parameters: &glib::Variant, invocation: gio::DBusMethodInvocation) {
        let handle = parameters
            .child_value(0)
            .get::<String>()
            .unwrap_or_default();
        let _app_id = parameters.child_value(1).get::<String>();
        let _parent_window = parameters.child_value(2).get::<String>();
        let title = parameters
            .child_value(3)
            .get::<String>()
            .unwrap_or_default();
        let settings = parameters
            .child_value(4)
            .get::<HashMap<String, glib::Variant>>()
            .unwrap_or_default();
        let page_setup = parameters
            .child_value(5)
            .get::<HashMap<String, glib::Variant>>()
            .unwrap_or_default();
        let options = parameters
            .child_value(6)
            .get::<HashMap<String, glib::Variant>>()
            .unwrap_or_default();

        if !glib::Variant::is_object_path(&handle) {
            invocation.return_value(Some(&(RESPONSE_ERROR, empty_results()).to_variant()));
            return;
        }
        if self.inner.borrow().requests.contains_key(&handle) {
            invocation.return_value(Some(&(RESPONSE_ERROR, empty_results()).to_variant()));
            return;
        }
        let registration = match self.register_request_object(&handle) {
            Ok(registration) => registration,
            Err(error) => {
                invocation.return_dbus_error(
                    "org.freedesktop.portal.Error.Failed",
                    &format!("could not export request: {error}"),
                );
                return;
            }
        };
        {
            let mut inner = self.inner.borrow_mut();
            inner.requests.insert(
                handle.clone(),
                RequestState {
                    invocation: Some(invocation),
                    registration,
                    dialog: None,
                    picker: None,
                },
            );
        }
        let callback = self.clone();
        let path = handle;
        glib::idle_add_local_once(move || {
            callback.begin_prepare(&path, &title, settings, page_setup, options);
        });
    }

    fn print(&self, parameters: &glib::Variant, invocation: gio::DBusMethodInvocation) {
        let handle = parameters
            .child_value(0)
            .get::<String>()
            .unwrap_or_default();
        let _app_id = parameters.child_value(1).get::<String>();
        let _parent_window = parameters.child_value(2).get::<String>();
        let title = parameters
            .child_value(3)
            .get::<String>()
            .unwrap_or_default();
        let fd = parameters.child_value(4).get::<Handle>().and_then(|index| {
            if index.0 < 0 {
                return None;
            }
            invocation.message().unix_fd_list().and_then(|fds| {
                // `g_unix_fd_list_get` raises a GLib critical and hands
                // back -1 for an out-of-range index; reject it first.
                if index.0 >= fds.length() {
                    return None;
                }
                fds.get(index.0).ok()
            })
        });
        let options = parameters
            .child_value(5)
            .get::<HashMap<String, glib::Variant>>()
            .unwrap_or_default();

        if !glib::Variant::is_object_path(&handle) {
            invocation.return_value(Some(&(RESPONSE_ERROR, empty_results()).to_variant()));
            return;
        }
        if self.inner.borrow().requests.contains_key(&handle) {
            invocation.return_value(Some(&(RESPONSE_ERROR, empty_results()).to_variant()));
            return;
        }
        let Some(fd) = fd else {
            invocation.return_value(Some(&(RESPONSE_ERROR, empty_results()).to_variant()));
            return;
        };
        let token = option_string(&options, "token");
        let job = token
            .and_then(|token| self.take_job(&token))
            .unwrap_or_else(|| PrintJob {
                destination: PrintDestination::Pdf {
                    path: None,
                    suggested_name: suggested_pdf_name(&title),
                },
                settings: PrintSettings::default(),
                title: title.clone(),
            });
        let registration = match self.register_request_object(&handle) {
            Ok(registration) => registration,
            Err(error) => {
                invocation.return_dbus_error(
                    "org.freedesktop.portal.Error.Failed",
                    &format!("could not export request: {error}"),
                );
                return;
            }
        };
        {
            let mut inner = self.inner.borrow_mut();
            inner.requests.insert(
                handle.clone(),
                RequestState {
                    invocation: Some(invocation),
                    registration,
                    dialog: None,
                    picker: None,
                },
            );
        }
        let callback = self.clone();
        let path = handle;
        glib::idle_add_local_once(move || {
            callback.run_print(&path, job, fd, title);
        });
    }

    fn store_token(&self, token: &str, job: PrintJob) {
        self.inner.borrow_mut().tokens.insert(
            token.to_string(),
            StoredJob {
                job,
                created: Instant::now(),
            },
        );
    }

    fn take_job(&self, token: &str) -> Option<PrintJob> {
        let stored = self.inner.borrow_mut().tokens.remove(token)?;
        if stored.created.elapsed() > TOKEN_TTL {
            return None;
        }
        Some(stored.job)
    }

    fn register_request_object(
        &self,
        request_path: &str,
    ) -> Result<gio::RegistrationId, glib::Error> {
        let callback = self.clone();
        let path = request_path.to_string();
        self.connection
            .register_object(request_path, &self.request_interface)
            .method_call(
                move |_connection, _sender, _path, _interface, method, _parameters, invocation| {
                    match method {
                        "Close" => {
                            invocation.return_value(None);
                            callback.close_request(&path);
                        }
                        other => invocation.return_dbus_error(
                            "org.freedesktop.DBus.Error.UnknownMethod",
                            &format!("{other} is not implemented"),
                        ),
                    }
                },
            )
            .build()
    }

    fn ensure_gtk(&self) -> bool {
        if self.inner.borrow().theme.is_none() {
            let Ok(theme) = crate::gtk_runtime::ensure_theme() else {
                return false;
            };
            let mut inner = self.inner.borrow_mut();
            if inner.theme.is_none() {
                inner.theme = Some(theme);
            }
        }
        gtk::gdk::Display::default().is_some()
    }

    fn begin_prepare(
        &self,
        request_path: &str,
        title: &str,
        settings: HashMap<String, glib::Variant>,
        page_setup: HashMap<String, glib::Variant>,
        options: HashMap<String, glib::Variant>,
    ) {
        if !self.inner.borrow().requests.contains_key(request_path) {
            return;
        }
        let title = title.to_string();
        if !self.ensure_gtk() {
            self.finish_request(request_path, RESPONSE_ERROR, empty_results(), false);
            return;
        }

        let parsed = PrintSettings::parse(&settings);
        let modal = options
            .get("modal")
            .and_then(|value| value.get::<bool>())
            .unwrap_or(true);
        let accept_label =
            option_string(&options, "accept_label").unwrap_or_else(|| "Print".into());
        let printers = discover_printers();

        let dialog = TupaiDialog::new(None::<&gtk::Window>, "Print", 500, 430);
        dialog.window().set_modal(modal);
        dialog.set_min_size(420, 320);

        let content = gtk::Box::new(gtk::Orientation::Vertical, 10);
        content.set_margin_top(16);
        content.set_margin_bottom(12);
        content.set_margin_start(16);
        content.set_margin_end(16);

        let heading = gtk::Label::new(Some(if title.trim().is_empty() {
            "Print document"
        } else {
            &title
        }));
        heading.set_halign(gtk::Align::Start);
        heading.set_wrap(true);
        heading.set_xalign(0.0);
        heading.add_css_class("heading");
        content.append(&heading);

        content.append(&tupai::dialog_caption("Destination"));
        let mut labels: Vec<String> = printers
            .printers
            .iter()
            .map(|printer| printer.name.clone())
            .collect();
        labels.push(SAVE_AS_PDF.to_string());
        let label_refs: Vec<&str> = labels.iter().map(String::as_str).collect();
        let destination = gtk::DropDown::from_strings(&label_refs);
        let default_index = printers
            .printers
            .iter()
            .position(|printer| printer.is_default)
            .or_else(|| (!printers.printers.is_empty()).then_some(0))
            .unwrap_or_else(|| printers.printers.len());
        destination.set_selected(u32::try_from(default_index).unwrap_or(0));
        content.append(&destination);

        let details = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        let copies_box = gtk::Box::new(gtk::Orientation::Vertical, 4);
        copies_box.append(&tupai::dialog_caption("Copies"));
        let copies = gtk::SpinButton::with_range(1.0, 99.0, 1.0);
        copies.set_value(f64::from(parsed.copies.max(1)));
        copies_box.append(&copies);
        details.append(&copies_box);

        let orientation_box = gtk::Box::new(gtk::Orientation::Vertical, 4);
        orientation_box.append(&tupai::dialog_caption("Orientation"));
        let orientation = gtk::DropDown::from_strings(&["Portrait", "Landscape"]);
        orientation.set_selected(parsed.orientation.index());
        orientation_box.append(&orientation);
        details.append(&orientation_box);
        content.append(&details);

        content.append(&tupai::dialog_caption("Pages (for example 1-3,5)"));
        let page_range = gtk::Entry::new();
        page_range.set_text(&parsed.page_range);
        page_range.set_placeholder_text(Some("All pages"));
        page_range.set_hexpand(true);
        content.append(&page_range);
        dialog.content().append(&content);

        let cancel = gtk::Button::with_label("Cancel");
        cancel.add_css_class("tupai-secondary");
        let confirm = gtk::Button::with_label(&accept_label);
        confirm.add_css_class("tupai-primary");
        dialog.add_action(&cancel);
        dialog.add_action(&confirm);

        let cancel_callback = self.clone();
        let cancel_path = request_path.to_string();
        cancel.connect_clicked(move |_| {
            cancel_callback.finish_request(&cancel_path, RESPONSE_CANCELLED, empty_results(), true);
        });

        let confirm_callback = self.clone();
        let confirm_path = request_path.to_string();
        let allowed_printers: Vec<String> = printers
            .printers
            .iter()
            .map(|printer| printer.name.clone())
            .collect();
        let page_setup_result = page_setup;
        let confirm_title = title.clone();
        confirm.connect_clicked(move |_| {
            let selected = destination.selected() as usize;
            let destination_value = match allowed_printers.get(selected) {
                Some(printer) => PrintDestination::Printer(printer.clone()),
                None => PrintDestination::Pdf {
                    path: None,
                    suggested_name: suggested_pdf_name(&confirm_title),
                },
            };
            let chosen = PrintSettings {
                copies: u32::try_from(copies.value_as_int().max(1)).unwrap_or(1),
                orientation: Orientation::from_index(orientation.selected()),
                page_range: page_range.text().trim().to_string(),
            };
            let token = generate_token();
            confirm_callback.store_token(
                &token,
                PrintJob {
                    destination: destination_value,
                    settings: chosen.clone(),
                    title: confirm_title.clone(),
                },
            );
            confirm_callback.finish_request(
                &confirm_path,
                RESPONSE_SUCCESS,
                prepare_results(&chosen, &page_setup_result, &token),
                true,
            );
        });

        let close_callback = self.clone();
        let close_path = request_path.to_string();
        dialog.window().connect_close_request(move |_| {
            close_callback.finish_request(&close_path, RESPONSE_CANCELLED, empty_results(), false);
            glib::Propagation::Proceed
        });

        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let key_callback = self.clone();
        let key_path = request_path.to_string();
        keys.connect_key_pressed(move |_controller, key, _code, _state| {
            if key == gtk::gdk::Key::Escape {
                key_callback.finish_request(&key_path, RESPONSE_CANCELLED, empty_results(), true);
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        dialog.window().add_controller(keys);

        let stored = {
            let mut inner = self.inner.borrow_mut();
            if let Some(request) = inner.requests.get_mut(request_path) {
                request.dialog = Some(dialog.clone());
                true
            } else {
                false
            }
        };
        if stored {
            dialog.present();
        } else {
            dialog.close();
        }
    }

    fn run_print(&self, request_path: &str, job: PrintJob, fd: OwnedFd, title: String) {
        if !self.inner.borrow().requests.contains_key(request_path) {
            return;
        }
        let data = match read_fd(fd) {
            Ok(data) => data,
            Err(error) => {
                eprintln!("xdg-desktop-portal-delima: could not read print stream: {error}");
                self.finish_request(request_path, RESPONSE_ERROR, empty_results(), false);
                return;
            }
        };
        match job.destination {
            PrintDestination::Printer(printer) => {
                match self.executor.print(&printer, &job.settings, &title, &data) {
                    Ok(()) => {
                        self.finish_request(request_path, RESPONSE_SUCCESS, empty_results(), false)
                    }
                    Err(error) => {
                        eprintln!("xdg-desktop-portal-delima: print to {printer} failed: {error}");
                        self.finish_request(request_path, RESPONSE_ERROR, empty_results(), false);
                    }
                }
            }
            PrintDestination::Pdf {
                path: Some(path), ..
            } => match write_pdf_atomically(&path, &data) {
                Ok(()) => {
                    self.finish_request(request_path, RESPONSE_SUCCESS, empty_results(), false)
                }
                Err(error) => {
                    eprintln!("xdg-desktop-portal-delima: save-as-PDF failed: {error}");
                    self.finish_request(request_path, RESPONSE_ERROR, empty_results(), false);
                }
            },
            PrintDestination::Pdf {
                path: None,
                suggested_name,
            } => self.prompt_pdf(request_path, &suggested_name, &data),
        }
    }

    fn prompt_pdf(&self, request_path: &str, suggested_name: &str, data: &[u8]) {
        if !self.ensure_gtk() {
            self.finish_request(request_path, RESPONSE_ERROR, empty_results(), false);
            return;
        }
        let picker = TupaiFilePicker::new(None::<&gtk::Window>, TupaiFilePickerMode::SaveFile);
        picker.set_title("Save Print Output");
        picker.set_accept_label("Save");
        picker.set_initial_name(suggested_name);
        picker.set_filters(&[TupaiFileFilter {
            label: "PDF".to_string(),
            patterns: vec!["*.pdf".to_string()],
        }]);
        picker.set_modal(true);

        let data = Rc::new(data.to_vec());
        let accept_callback = self.clone();
        let accept_path = request_path.to_string();
        let accept_data = data.clone();
        picker.connect_accept(move |paths| {
            let Some(path) = paths.first() else {
                accept_callback.finish_request(
                    &accept_path,
                    RESPONSE_ERROR,
                    empty_results(),
                    false,
                );
                return;
            };
            match write_pdf_atomically(path, &accept_data) {
                Ok(()) => accept_callback.finish_request(
                    &accept_path,
                    RESPONSE_SUCCESS,
                    empty_results(),
                    false,
                ),
                Err(error) => {
                    eprintln!("xdg-desktop-portal-delima: save-as-PDF failed: {error}");
                    accept_callback.finish_request(
                        &accept_path,
                        RESPONSE_ERROR,
                        empty_results(),
                        false,
                    );
                }
            }
        });
        let cancel_callback = self.clone();
        let cancel_path = request_path.to_string();
        picker.connect_cancel(move || {
            cancel_callback.finish_request(
                &cancel_path,
                RESPONSE_CANCELLED,
                empty_results(),
                false,
            );
        });

        let stored = {
            let mut inner = self.inner.borrow_mut();
            if let Some(request) = inner.requests.get_mut(request_path) {
                request.picker = Some(picker.clone());
                true
            } else {
                false
            }
        };
        if stored {
            picker.present();
        } else {
            picker.close();
        }
    }

    fn close_request(&self, request_path: &str) {
        self.finish_request(request_path, RESPONSE_CANCELLED, empty_results(), true);
    }

    fn finish_request(
        &self,
        request_path: &str,
        response: u32,
        results: HashMap<String, glib::Variant>,
        close_ui: bool,
    ) {
        let request = {
            let mut inner = self.inner.borrow_mut();
            inner.requests.remove(request_path)
        };
        let Some(request) = request else {
            return;
        };
        if close_ui {
            if let Some(dialog) = &request.dialog {
                dialog.close();
            }
            if let Some(picker) = &request.picker {
                picker.close();
            }
        }
        let _ = self.connection.unregister_object(request.registration);
        if let Some(invocation) = request.invocation {
            invocation.return_value(Some(&(response, results).to_variant()));
        }
    }

    fn shutdown_all(&self) {
        let requests: Vec<String> = self.inner.borrow().requests.keys().cloned().collect();
        for request in requests {
            self.finish_request(&request, RESPONSE_CANCELLED, empty_results(), true);
        }
    }
}

fn empty_results() -> HashMap<String, glib::Variant> {
    HashMap::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lpstat_parses_printers_and_the_default_destination() {
        let output = "\
printer Office is idle.  enabled since Mon 12 Dec 2026
printer Photos disabled since Tue 13 Dec 2026 -
\treason: paused
system default destination: Office
";
        let list = parse_lpstat(output);
        assert_eq!(list.printers.len(), 2);
        assert_eq!(list.printers[0].name, "Office");
        assert!(list.printers[0].is_default);
        assert_eq!(list.printers[1].name, "Photos");
        assert!(!list.printers[1].is_default);
        assert_eq!(list.default.as_deref(), Some("Office"));
    }

    #[test]
    fn lpstat_without_printers_is_empty() {
        let list = parse_lpstat("");
        assert!(list.is_empty());
        assert!(list.default.is_none());
        let list = parse_lpstat("no system default destination\n");
        assert!(list.is_empty());
        assert!(list.default.is_none());
    }

    #[test]
    fn lpstat_ignores_duplicate_and_malformed_lines() {
        let output = "\
printer A is idle.
printer A is idle.
printer
something else
";
        let list = parse_lpstat(output);
        assert_eq!(list.printers.len(), 1);
        assert_eq!(list.printers[0].name, "A");
    }

    #[test]
    fn settings_parse_copies_orientation_and_page_range() {
        let mut settings = HashMap::new();
        settings.insert("n-copies".to_string(), 4i32.to_variant());
        settings.insert("orientation".to_string(), "landscape".to_variant());
        settings.insert("page-ranges".to_string(), " 1-3,5 ".to_variant());
        let parsed = PrintSettings::parse(&settings);
        assert_eq!(parsed.copies, 4);
        assert_eq!(parsed.orientation, Orientation::Landscape);
        assert_eq!(parsed.page_range, "1-3,5");

        let mut numeric = HashMap::new();
        numeric.insert("n-copies".to_string(), 2u32.to_variant());
        numeric.insert("orientation".to_string(), 4u32.to_variant());
        let parsed = PrintSettings::parse(&numeric);
        assert_eq!(parsed.copies, 2);
        assert_eq!(parsed.orientation, Orientation::Landscape);
    }

    #[test]
    fn settings_default_and_serialize_back() {
        let parsed = PrintSettings::parse(&HashMap::new());
        assert_eq!(parsed, PrintSettings::default());
        assert_eq!(parsed.copies, 1);
        assert_eq!(parsed.orientation, Orientation::Portrait);
        assert!(parsed.page_range.is_empty());

        let map = parsed.to_variant_map();
        assert_eq!(map["n-copies"].get::<i32>(), Some(1));
        assert_eq!(
            map["orientation"].get::<String>().as_deref(),
            Some("portrait")
        );
        assert!(!map.contains_key("page-ranges"));

        let with_range = PrintSettings {
            page_range: "2".to_string(),
            ..PrintSettings::default()
        };
        assert_eq!(
            with_range.to_variant_map()["page-ranges"]
                .get::<String>()
                .as_deref(),
            Some("2")
        );
    }

    #[test]
    fn copies_never_drop_below_one() {
        let mut settings = HashMap::new();
        settings.insert("n-copies".to_string(), 0i32.to_variant());
        assert_eq!(PrintSettings::parse(&settings).copies, 1);
        settings.insert("n-copies".to_string(), (-3i32).to_variant());
        assert_eq!(PrintSettings::parse(&settings).copies, 1);
    }

    #[test]
    fn page_ranges_are_restricted_to_digits_commas_and_hyphens() {
        assert_eq!(valid_page_ranges("1"), Some("1"));
        assert_eq!(valid_page_ranges("1-3,5"), Some("1-3,5"));
        assert_eq!(valid_page_ranges(" 2-4 "), Some("2-4"));
        assert_eq!(valid_page_ranges(""), None);
        assert_eq!(valid_page_ranges("all"), None);
        assert_eq!(valid_page_ranges("1; rm -rf /"), None);
        assert_eq!(valid_page_ranges("-3"), None);
        assert_eq!(valid_page_ranges("3-"), None);
        assert_eq!(valid_page_ranges(",3"), None);
    }

    #[test]
    fn suggested_names_are_single_pdf_file_names() {
        assert_eq!(suggested_pdf_name(""), "Print Output.pdf");
        assert_eq!(suggested_pdf_name("   "), "Print Output.pdf");
        assert_eq!(suggested_pdf_name("Report"), "Report.pdf");
        assert_eq!(suggested_pdf_name("Report.PDF"), "Report.PDF");
        assert_eq!(suggested_pdf_name("../../etc/passwd"), "_.._etc_passwd.pdf");
        assert_eq!(suggested_pdf_name("a\nb"), "a_b.pdf");
    }

    #[test]
    fn atomic_write_replaces_the_destination() {
        let root = std::env::temp_dir().join(format!(
            "delima-print-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).expect("scratch dir");
        let path = root.join("output.pdf");
        write_pdf_atomically(&path, b"%PDF-1.7 first").expect("first write");
        write_pdf_atomically(&path, b"%PDF-1.7 second").expect("second write");
        assert_eq!(
            std::fs::read(&path).expect("read output"),
            b"%PDF-1.7 second"
        );
        let leftovers: Vec<_> = std::fs::read_dir(&root)
            .expect("read dir")
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_name() != "output.pdf")
            .collect();
        assert!(leftovers.is_empty(), "temporary file leaked");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn prepare_results_carry_settings_page_setup_and_token() {
        let settings = PrintSettings {
            copies: 2,
            orientation: Orientation::Landscape,
            page_range: "1-2".to_string(),
        };
        let mut page_setup = HashMap::new();
        page_setup.insert("page-size".to_string(), "A4".to_variant());
        let results = prepare_results(&settings, &page_setup, "token-123");
        assert_eq!(
            results["token"].get::<String>().as_deref(),
            Some("token-123")
        );
        let returned = results["settings"]
            .get::<HashMap<String, glib::Variant>>()
            .expect("settings dictionary");
        assert_eq!(returned["n-copies"].get::<i32>(), Some(2));
        assert_eq!(
            returned["orientation"].get::<String>().as_deref(),
            Some("landscape")
        );
        let returned_setup = results["page-setup"]
            .get::<HashMap<String, glib::Variant>>()
            .expect("page setup dictionary");
        assert_eq!(
            returned_setup["page-size"].get::<String>().as_deref(),
            Some("A4")
        );
    }

    #[test]
    fn orientation_maps_to_cups_codes_and_indices() {
        assert_eq!(Orientation::Portrait.cups_code(), 3);
        assert_eq!(Orientation::Landscape.cups_code(), 4);
        assert_eq!(Orientation::from_index(0), Orientation::Portrait);
        assert_eq!(Orientation::from_index(1), Orientation::Landscape);
        assert_eq!(Orientation::from_index(9), Orientation::Portrait);
    }
}
