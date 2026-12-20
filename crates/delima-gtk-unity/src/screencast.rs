//! `org.freedesktop.impl.portal.ScreenCast` backend.
//!
//! The portal frontend ([`xdg-desktop-portal`]) owns the public
//! `org.freedesktop.portal.ScreenCast` interface and the PipeWire remote
//! remote; this backend only implements the implementation interface:
//!
//! 1. `CreateSession` exports a `Session` object at the portal's handle.
//! 2. `SelectSources` records the requested source/cursor/persist options.
//! 3. `Start` opens a Tupai monitor picker asynchronously and, once the user
//!    confirms, starts the native `ext-image-copy-capture-v1` -> PipeWire
//!    backend. When the compositor does not advertise that protocol, the
//!    legacy CHFR socket + `gst-launch-1.0 pipewiresink` bridge is used.
//!
//! Everything that needs GTK is initialized lazily on the first `Start`, so a
//! headless run of the Settings backend never touches GDK.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use gtk::gio;
use gtk::gio::prelude::ListModelExt;
use gtk::glib;
use gtk::glib::prelude::ToVariant;
use gtk::prelude::*;

use crate::portal::OBJECT_PATH as PORTAL_OBJECT_PATH;

/// Backend interface implemented here.
pub const INTERFACE: &str = "org.freedesktop.impl.portal.ScreenCast";
/// Session interface exported for each `CreateSession` handle.
pub const SESSION_INTERFACE: &str = "org.freedesktop.impl.portal.Session";
/// Request interface exported while `Start` is waiting for the user.
pub const REQUEST_INTERFACE: &str = "org.freedesktop.impl.portal.Request";

/// `AvailableSourceTypes`: monitor only (`1`).
pub const AVAILABLE_SOURCE_TYPES: u32 = 1;
/// `AvailableCursorModes`: Hidden (`1`) | Embedded (`2`).
pub const AVAILABLE_CURSOR_MODES: u32 = 3;
/// Interface version. Version 4 adds `persist_mode`/`restore_data`; the
/// `pipewire-serial` result property is emitted too.
pub const VERSION: u32 = 5;

/// Source type value for a monitor stream.
pub const SOURCE_TYPE_MONITOR: u32 = 1;
/// Cursor mode `Hidden`.
pub const CURSOR_HIDDEN: u32 = 1;
/// Cursor mode `Embedded`.
pub const CURSOR_EMBEDDED: u32 = 2;

/// Vendor tag used in `restore_data`.
pub const RESTORE_VENDOR: &str = "DELIMA";
/// Version of the private restore-data payload.
pub const RESTORE_VERSION: u32 = 1;

/// Filename of the compositor capture socket.
pub const CAPTURE_SOCKET_NAME: &str = "delima-capture.sock";

/// Introspection data for `org.freedesktop.impl.portal.ScreenCast`.
pub const XML: &str = r#"<node>
  <interface name="org.freedesktop.impl.portal.ScreenCast">
    <method name="CreateSession">
      <arg type="o" name="handle" direction="in"/>
      <arg type="o" name="session_handle" direction="in"/>
      <arg type="s" name="app_id" direction="in"/>
      <arg type="a{sv}" name="options" direction="in"/>
      <arg type="u" name="response" direction="out"/>
      <arg type="a{sv}" name="results" direction="out"/>
    </method>
    <method name="SelectSources">
      <arg type="o" name="handle" direction="in"/>
      <arg type="o" name="session_handle" direction="in"/>
      <arg type="s" name="app_id" direction="in"/>
      <arg type="a{sv}" name="options" direction="in"/>
      <arg type="u" name="response" direction="out"/>
      <arg type="a{sv}" name="results" direction="out"/>
    </method>
    <method name="Start">
      <arg type="o" name="handle" direction="in"/>
      <arg type="o" name="session_handle" direction="in"/>
      <arg type="s" name="app_id" direction="in"/>
      <arg type="s" name="parent_window" direction="in"/>
      <arg type="a{sv}" name="options" direction="in"/>
      <arg type="u" name="response" direction="out"/>
      <arg type="a{sv}" name="results" direction="out"/>
    </method>
    <property name="AvailableSourceTypes" type="u" access="read"/>
    <property name="AvailableCursorModes" type="u" access="read"/>
    <property name="version" type="u" access="read"/>
  </interface>
</node>"#;

/// Introspection data for `org.freedesktop.impl.portal.Session`.
pub const SESSION_XML: &str = r#"<node>
  <interface name="org.freedesktop.impl.portal.Session">
    <method name="Close"/>
    <signal name="Closed"/>
    <property name="version" type="u" access="read"/>
  </interface>
</node>"#;

/// Introspection data for `org.freedesktop.impl.portal.Request`.
pub const REQUEST_XML: &str = r#"<node>
  <interface name="org.freedesktop.impl.portal.Request">
    <method name="Close"/>
  </interface>
</node>"#;

/// One monitor advertised by the compositor capture socket.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CaptureMonitor {
    /// Connector/output name.
    pub name: String,
    /// X position in compositor coordinates.
    pub x: i32,
    /// Y position in compositor coordinates.
    pub y: i32,
    /// Physical width in pixels.
    pub physical_width: u32,
    /// Physical height in pixels.
    pub physical_height: u32,
    /// Logical width in compositor coordinates.
    pub logical_width: i32,
    /// Logical height in compositor coordinates.
    pub logical_height: i32,
    /// Refresh rate in millihertz.
    pub refresh_mhz: u32,
    /// Whether this is the primary output.
    pub primary: bool,
}

/// Successful response to `STREAM ...`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StreamOk {
    /// Frame width in pixels.
    pub width: u32,
    /// Frame height in pixels.
    pub height: u32,
    /// Pixel format token (normally `rgba8`).
    pub format: String,
    /// Frame rate requested for the stream.
    pub fps: u32,
}

impl StreamOk {
    /// Packed RGBA frame size in bytes.
    pub fn frame_bytes(&self) -> Option<usize> {
        usize::try_from(self.width)
            .ok()?
            .checked_mul(usize::try_from(self.height).ok()?)?
            .checked_mul(4)
    }
}

/// Parsed `restore_data` accepted from the portal frontend.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RestoreData {
    /// Vendor tag.
    pub vendor: String,
    /// Vendor payload version.
    pub version: u32,
    /// Saved output name.
    pub output: String,
}

/// Node id and serial extracted from a `pw-dump` document.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PwNode {
    /// PipeWire node id.
    pub node_id: u32,
    /// PipeWire `object.serial`.
    pub serial: u64,
}

/// Resolves the capture socket path from the runtime directory.
#[must_use]
pub fn resolve_capture_socket(
    xdg_runtime_dir: Option<&OsStr>,
    proc_status: Option<&str>,
) -> PathBuf {
    crate::gtk_runtime::resolve_runtime_dir(xdg_runtime_dir, proc_status).join(CAPTURE_SOCKET_NAME)
}

/// Socket path for this process.
#[must_use]
pub fn capture_socket_path() -> PathBuf {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR");
    let status = std::fs::read_to_string("/proc/self/status").ok();
    resolve_capture_socket(runtime.as_deref(), status.as_deref())
}

/// Parses one `OUTPUT <name> <x> <y> <phys_w> <phys_h> <logical_w> <logical_h>
/// <refresh_mhz> <primary>` line.
#[must_use]
pub fn parse_output_line(line: &str) -> Option<CaptureMonitor> {
    let mut parts = line.split_whitespace();
    if parts.next()? != "OUTPUT" {
        return None;
    }
    let name = parts.next()?.to_string();
    let x = parts.next()?.parse::<i32>().ok()?;
    let y = parts.next()?.parse::<i32>().ok()?;
    let physical_width = parts.next()?.parse::<u32>().ok()?;
    let physical_height = parts.next()?.parse::<u32>().ok()?;
    let logical_width = parts.next()?.parse::<i32>().ok()?;
    let logical_height = parts.next()?.parse::<i32>().ok()?;
    let refresh_mhz = parts.next()?.parse::<u32>().ok()?;
    let primary = match parts.next()? {
        "1" | "true" | "yes" => true,
        "0" | "false" | "no" => false,
        _ => return None,
    };
    if parts.next().is_some() {
        return None;
    }
    Some(CaptureMonitor {
        name,
        x,
        y,
        physical_width,
        physical_height,
        logical_width,
        logical_height,
        refresh_mhz,
        primary,
    })
}

/// Parses the full response to `LIST`.
#[must_use]
pub fn parse_list_response(text: &str) -> Vec<CaptureMonitor> {
    text.lines().filter_map(parse_output_line).collect()
}

/// Parses the `OK <w> <h> rgba8 <fps>` response to `STREAM`.
#[must_use]
pub fn parse_stream_ok(line: &str) -> Option<StreamOk> {
    let mut parts = line.split_whitespace();
    if parts.next()? != "OK" {
        return None;
    }
    let width = parts.next()?.parse::<u32>().ok()?;
    let height = parts.next()?.parse::<u32>().ok()?;
    let format = parts.next()?;
    if !format.eq_ignore_ascii_case("rgba8") {
        return None;
    }
    let fps = parts.next()?.parse::<u32>().ok()?;
    if parts.next().is_some() || width == 0 || height == 0 || fps == 0 {
        return None;
    }
    Some(StreamOk {
        width,
        height,
        format: format.to_string(),
        fps,
    })
}

/// Encodes `restore_data` as a `(suv)` variant with vendor `DELIMA`.
#[must_use]
pub fn encode_restore_data(output: &str) -> glib::Variant {
    (RESTORE_VENDOR, RESTORE_VERSION, output.to_variant()).to_variant()
}

/// Decodes and validates a `(suv)` restore-data variant.
///
/// Anything from another vendor/version, or with an empty output name, is
/// ignored so a stale permission token never breaks `Start`.
#[must_use]
pub fn decode_restore_data(variant: &glib::Variant) -> Option<RestoreData> {
    if variant.type_().as_str() != "(suv)" {
        return None;
    }
    let (vendor, version, payload) = variant.get::<(String, u32, glib::Variant)>()?;
    if vendor != RESTORE_VENDOR || version != RESTORE_VERSION {
        return None;
    }
    let output = payload.get::<String>()?;
    if output.is_empty() {
        return None;
    }
    Some(RestoreData {
        vendor,
        version,
        output,
    })
}

/// Picks the monitor to pre-select in the picker.
///
/// A valid saved output wins when it still exists; otherwise the primary
/// monitor is used, then the first one.
#[must_use]
pub fn select_initial_monitor(
    monitors: &[CaptureMonitor],
    restore: Option<&RestoreData>,
) -> Option<usize> {
    if monitors.is_empty() {
        return None;
    }
    if let Some(restore) = restore
        && let Some(index) = monitors
            .iter()
            .position(|monitor| monitor.name == restore.output)
    {
        return Some(index);
    }
    monitors
        .iter()
        .position(|monitor| monitor.primary)
        .or(Some(0))
}

/// Reads the monitor list from the capture socket.
pub fn fetch_monitors(path: &Path) -> io::Result<Vec<CaptureMonitor>> {
    let mut stream = UnixStream::connect(path)?;
    stream.set_write_timeout(Some(Duration::from_millis(300)))?;
    stream.set_read_timeout(Some(Duration::from_millis(400)))?;
    stream.write_all(b"LIST\n")?;
    stream.flush()?;
    let mut reader = BufReader::new(stream);
    let mut monitors = Vec::new();
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {
                if let Some(monitor) = parse_output_line(&line) {
                    monitors.push(monitor);
                    // A server that keeps the connection open after the last
                    // OUTPUT line must not stall the picker: after data has
                    // arrived, a short idle timeout means "end of list".
                    let _ = reader
                        .get_ref()
                        .set_read_timeout(Some(Duration::from_millis(120)));
                }
            }
            Err(error)
                if error.kind() == io::ErrorKind::WouldBlock
                    || error.kind() == io::ErrorKind::TimedOut =>
            {
                if monitors.is_empty() {
                    return Err(error);
                }
                break;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => {
                if monitors.is_empty() {
                    return Err(error);
                }
                break;
            }
        }
    }
    Ok(monitors)
}

/// Fetches the monitor list on a worker thread so a stale compositor socket
/// can never stall the portal's GLib main loop (and Settings.ReadAll).
fn fetch_monitors_async(
    path: &Path,
) -> io::Result<mpsc::Receiver<io::Result<Vec<CaptureMonitor>>>> {
    let path = path.to_path_buf();
    let (sender, receiver) = mpsc::channel();
    std::thread::Builder::new()
        .name("delima-screencast-list".to_string())
        .spawn(move || {
            let _ = sender.send(fetch_monitors(&path));
        })?;
    Ok(receiver)
}

/// GDK monitor fallback when the compositor socket is unavailable.
fn fallback_monitors() -> Vec<CaptureMonitor> {
    let Some(display) = gtk::gdk::Display::default() else {
        return Vec::new();
    };
    let model = display.monitors();
    let mut monitors = Vec::new();
    for index in 0..model.n_items() {
        let Some(object) = model.item(index) else {
            continue;
        };
        let Ok(monitor) = object.downcast::<gtk::gdk::Monitor>() else {
            continue;
        };
        if !monitor.is_valid() {
            continue;
        }
        let geometry = monitor.geometry();
        let scale = monitor.scale_factor().max(1);
        let width = geometry.width().max(0);
        let height = geometry.height().max(0);
        let physical_width = u32::try_from(width.saturating_mul(scale)).unwrap_or(0);
        let physical_height = u32::try_from(height.saturating_mul(scale)).unwrap_or(0);
        let refresh = monitor.refresh_rate();
        let refresh_mhz = if refresh > 0 {
            u32::try_from(refresh).unwrap_or(60_000)
        } else {
            60_000
        };
        let name = monitor
            .connector()
            .map(|connector| connector.to_string())
            .filter(|connector| !connector.is_empty())
            .unwrap_or_else(|| format!("monitor-{index}"));
        monitors.push(CaptureMonitor {
            name,
            x: geometry.x(),
            y: geometry.y(),
            physical_width,
            physical_height,
            logical_width: width,
            logical_height: height,
            refresh_mhz,
            primary: index == 0,
        });
    }
    monitors
}

// ---------------------------------------------------------------- JSON parser

#[derive(Clone, Debug, PartialEq)]
enum Json {
    Null,
    Bool(bool),
    Number(String),
    String(String),
    Array(Vec<Json>),
    Object(Vec<(String, Json)>),
}

impl Json {
    fn as_object(&self) -> Option<&[(String, Json)]> {
        match self {
            Self::Object(entries) => Some(entries),
            _ => None,
        }
    }

    fn as_u64(&self) -> Option<u64> {
        match self {
            Self::Number(raw) => raw.parse::<u64>().ok(),
            Self::String(text) => text.parse::<u64>().ok(),
            _ => None,
        }
    }
}

fn object_get<'a>(entries: &'a [(String, Json)], key: &str) -> Option<&'a Json> {
    entries
        .iter()
        .find_map(|(candidate, value)| (candidate == key).then_some(value))
}

fn string_prop<'a>(entries: &'a [(String, Json)], key: &str) -> Option<&'a str> {
    match object_get(entries, key)? {
        Json::String(text) => Some(text.as_str()),
        _ => None,
    }
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    position: usize,
}

impl<'a> JsonParser<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            bytes: text.as_bytes(),
            position: 0,
        }
    }

    fn skip_whitespace(&mut self) {
        while self
            .bytes
            .get(self.position)
            .is_some_and(|byte| matches!(byte, b' ' | b'\n' | b'\r' | b'\t'))
        {
            self.position += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.position).copied()
    }

    fn parse_value(&mut self) -> Option<Json> {
        self.skip_whitespace();
        match self.peek()? {
            b'{' => self.parse_object(),
            b'[' => self.parse_array(),
            b'"' => self.parse_string().map(Json::String),
            b't' => {
                self.expect_literal(b"true")?;
                Some(Json::Bool(true))
            }
            b'f' => {
                self.expect_literal(b"false")?;
                Some(Json::Bool(false))
            }
            b'n' => {
                self.expect_literal(b"null")?;
                Some(Json::Null)
            }
            b'-' | b'0'..=b'9' => self.parse_number(),
            _ => None,
        }
    }

    fn expect_literal(&mut self, literal: &[u8]) -> Option<()> {
        let end = self.position.checked_add(literal.len())?;
        if self.bytes.get(self.position..end) == Some(literal) {
            self.position = end;
            Some(())
        } else {
            None
        }
    }

    fn parse_object(&mut self) -> Option<Json> {
        self.position += 1; // {
        let mut entries = Vec::new();
        self.skip_whitespace();
        if self.peek() == Some(b'}') {
            self.position += 1;
            return Some(Json::Object(entries));
        }
        loop {
            self.skip_whitespace();
            let key = self.parse_string()?;
            self.skip_whitespace();
            if self.peek() != Some(b':') {
                return None;
            }
            self.position += 1;
            let value = self.parse_value()?;
            entries.push((key, value));
            self.skip_whitespace();
            match self.peek()? {
                b',' => self.position += 1,
                b'}' => {
                    self.position += 1;
                    return Some(Json::Object(entries));
                }
                _ => return None,
            }
        }
    }

    fn parse_array(&mut self) -> Option<Json> {
        self.position += 1; // [
        let mut items = Vec::new();
        self.skip_whitespace();
        if self.peek() == Some(b']') {
            self.position += 1;
            return Some(Json::Array(items));
        }
        loop {
            items.push(self.parse_value()?);
            self.skip_whitespace();
            match self.peek()? {
                b',' => self.position += 1,
                b']' => {
                    self.position += 1;
                    return Some(Json::Array(items));
                }
                _ => return None,
            }
        }
    }

    fn parse_string(&mut self) -> Option<String> {
        if self.peek() != Some(b'"') {
            return None;
        }
        self.position += 1;
        let mut output = String::new();
        loop {
            let byte = *self.bytes.get(self.position)?;
            self.position += 1;
            match byte {
                b'"' => return Some(output),
                b'\\' => {
                    let escape = *self.bytes.get(self.position)?;
                    self.position += 1;
                    match escape {
                        b'"' => output.push('"'),
                        b'\\' => output.push('\\'),
                        b'/' => output.push('/'),
                        b'b' => output.push('\u{0008}'),
                        b'f' => output.push('\u{000c}'),
                        b'n' => output.push('\n'),
                        b'r' => output.push('\r'),
                        b't' => output.push('\t'),
                        b'u' => {
                            let first = self.parse_hex4()?;
                            let code = if (0xd800..=0xdbff).contains(&first) {
                                if self.bytes.get(self.position..self.position + 2) != Some(b"\\u")
                                {
                                    return None;
                                }
                                self.position += 2;
                                let second = self.parse_hex4()?;
                                if !(0xdc00..=0xdfff).contains(&second) {
                                    return None;
                                }
                                0x10000 + ((first - 0xd800) << 10) + (second - 0xdc00)
                            } else {
                                first
                            };
                            output.push(char::from_u32(code)?);
                        }
                        _ => return None,
                    }
                }
                byte if byte < 0x20 => return None,
                byte => {
                    // Keep UTF-8 sequence bytes together.
                    let start = self.position - 1;
                    let width = if byte < 0x80 {
                        1
                    } else if byte & 0xe0 == 0xc0 {
                        2
                    } else if byte & 0xf0 == 0xe0 {
                        3
                    } else if byte & 0xf8 == 0xf0 {
                        4
                    } else {
                        return None;
                    };
                    let end = start.checked_add(width)?;
                    let slice = self.bytes.get(start..end)?;
                    self.position = end;
                    output.push_str(std::str::from_utf8(slice).ok()?);
                }
            }
        }
    }

    fn parse_hex4(&mut self) -> Option<u32> {
        let bytes = self.bytes.get(self.position..self.position + 4)?;
        self.position += 4;
        let text = std::str::from_utf8(bytes).ok()?;
        u32::from_str_radix(text, 16).ok()
    }

    fn parse_number(&mut self) -> Option<Json> {
        let start = self.position;
        if self.peek() == Some(b'-') {
            self.position += 1;
        }
        let digits_start = self.position;
        while self.peek().is_some_and(|byte| byte.is_ascii_digit()) {
            self.position += 1;
        }
        if self.position == digits_start {
            return None;
        }
        if self.peek() == Some(b'.') {
            self.position += 1;
            let fraction_start = self.position;
            while self.peek().is_some_and(|byte| byte.is_ascii_digit()) {
                self.position += 1;
            }
            if self.position == fraction_start {
                return None;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.position += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.position += 1;
            }
            let exponent_start = self.position;
            while self.peek().is_some_and(|byte| byte.is_ascii_digit()) {
                self.position += 1;
            }
            if self.position == exponent_start {
                return None;
            }
        }
        let raw = std::str::from_utf8(self.bytes.get(start..self.position)?).ok()?;
        Some(Json::Number(raw.to_string()))
    }

    fn parse_document(&mut self) -> Option<Json> {
        let value = self.parse_value()?;
        self.skip_whitespace();
        (self.position == self.bytes.len()).then_some(value)
    }
}

/// Extracts the PipeWire node owned by `process_id` from `pw-dump` output.
///
/// Matches a top-level node with `"type": "PipeWire:Interface:Node"` whose
/// `info.props["application.process.id"]` equals `process_id` directly, or
/// whose `info.props["client.id"]` points at a `PipeWire:Interface:Client`
/// carrying that process id. Real pipewiresink nodes only carry `client.id`,
/// while some synthetic/test dumps inline the process id on the node itself.
/// Returns the node `id` and `info.props["object.serial"]`, preferring a
/// `media.class == "Video/Source"` node when the process exports several.
#[must_use]
pub fn extract_pw_dump_node(text: &str, process_id: u32) -> Option<PwNode> {
    let root = JsonParser::new(text).parse_document()?;
    let nodes: &[Json] = match &root {
        Json::Array(items) => items,
        Json::Object(_) => std::slice::from_ref(&root),
        _ => return None,
    };
    let wanted = u64::from(process_id);
    let mut client_pids: HashMap<u64, u64> = HashMap::new();
    for entry in nodes {
        let Some(entries) = entry.as_object() else {
            continue;
        };
        if string_prop(entries, "type") != Some("PipeWire:Interface:Client") {
            continue;
        }
        let Some(client_id) = object_get(entries, "id").and_then(Json::as_u64) else {
            continue;
        };
        let Some(props) = object_get(entries, "info")
            .and_then(Json::as_object)
            .and_then(|info| object_get(info, "props"))
            .and_then(Json::as_object)
        else {
            continue;
        };
        if let Some(pid) = object_get(props, "application.process.id").and_then(Json::as_u64) {
            client_pids.insert(client_id, pid);
        }
    }
    let mut fallback = None;
    for node in nodes {
        let Some(entries) = node.as_object() else {
            continue;
        };
        if string_prop(entries, "type") != Some("PipeWire:Interface:Node") {
            continue;
        }
        let Some(node_id) = object_get(entries, "id")
            .and_then(Json::as_u64)
            .and_then(|id| u32::try_from(id).ok())
        else {
            continue;
        };
        let Some(info) = object_get(entries, "info").and_then(Json::as_object) else {
            continue;
        };
        let Some(props) = object_get(info, "props").and_then(Json::as_object) else {
            continue;
        };
        let direct_pid = object_get(props, "application.process.id").and_then(Json::as_u64);
        let client_pid = object_get(props, "client.id")
            .and_then(Json::as_u64)
            .and_then(|client_id| client_pids.get(&client_id).copied());
        if direct_pid != Some(wanted) && client_pid != Some(wanted) {
            continue;
        }
        let Some(serial) = object_get(props, "object.serial").and_then(Json::as_u64) else {
            continue;
        };
        let candidate = PwNode { node_id, serial };
        if string_prop(props, "media.class") == Some("Video/Source") {
            return Some(candidate);
        }
        if fallback.is_none() {
            fallback = Some(candidate);
        }
    }
    fallback
}

// --------------------------------------------------------------- lifecycle

#[derive(Debug, Default)]
struct Tracker {
    sessions: HashSet<String>,
    /// request path -> session path
    requests: HashMap<String, String>,
    /// session path -> active request path
    session_request: HashMap<String, String>,
}

impl Tracker {
    fn add_session(&mut self, session: &str) -> bool {
        self.sessions.insert(session.to_string())
    }

    fn add_request(&mut self, request: &str, session: &str) -> bool {
        if !self.sessions.contains(session)
            || self.requests.contains_key(request)
            || self.session_request.contains_key(session)
        {
            return false;
        }
        self.requests
            .insert(request.to_string(), session.to_string());
        self.session_request
            .insert(session.to_string(), request.to_string());
        true
    }

    fn remove_request(&mut self, request: &str) -> Option<String> {
        let session = self.requests.remove(request)?;
        if self
            .session_request
            .get(&session)
            .is_some_and(|candidate| candidate == request)
        {
            self.session_request.remove(&session);
        }
        Some(session)
    }

    fn remove_session(&mut self, session: &str) -> Option<String> {
        if !self.sessions.remove(session) {
            return None;
        }
        let pending = self.session_request.remove(session);
        if let Some(request) = &pending {
            if self
                .requests
                .get(request)
                .is_some_and(|candidate| candidate == session)
            {
                self.requests.remove(request);
            }
        }
        self.requests.retain(|_, candidate| candidate != session);
        pending
    }
}

#[allow(dead_code)]
struct SessionState {
    app_id: String,
    session_id: String,
    source_types: u32,
    multiple: bool,
    cursor_mode: u32,
    persist_mode: u32,
    restore_data: Option<RestoreData>,
    started: bool,
    stream: Option<ActiveStream>,
    registration: gio::RegistrationId,
}

struct PickerDialog {
    dialog: tupai::TupaiDialog,
    suppress_close: Rc<Cell<bool>>,
}

impl PickerDialog {
    fn close(&self) {
        self.suppress_close.set(true);
        self.dialog.close();
    }
}

struct RequestState {
    invocation: Option<gio::DBusMethodInvocation>,
    registration: gio::RegistrationId,
    dialog: Option<Rc<PickerDialog>>,
    cancel_flag: Option<Arc<AtomicBool>>,
}

struct Inner {
    tracker: Tracker,
    next_session: u64,
    sessions: HashMap<String, SessionState>,
    requests: HashMap<String, RequestState>,
    theme: Option<tupai::ThemeManager>,
    picker_css: Option<gtk::CssProvider>,
}

#[derive(Clone)]
struct Shared {
    inner: Rc<RefCell<Inner>>,
    connection: gio::DBusConnection,
    session_interface: gio::DBusInterfaceInfo,
    request_interface: gio::DBusInterfaceInfo,
}

/// The exported `org.freedesktop.impl.portal.ScreenCast` object.
pub struct ScreenCastService {
    connection: gio::DBusConnection,
    shared: Shared,
    _screen_node: gio::DBusNodeInfo,
    _session_node: gio::DBusNodeInfo,
    _request_node: gio::DBusNodeInfo,
    registration: Option<gio::RegistrationId>,
}

impl ScreenCastService {
    /// Registers the ScreenCast interface on `connection` at
    /// `/org/freedesktop/portal/desktop`.
    pub fn register(connection: &gio::DBusConnection) -> Result<Self, glib::Error> {
        let screen_node = gio::DBusNodeInfo::for_xml(XML)?;
        let screen_interface = screen_node
            .lookup_interface(INTERFACE)
            .expect("ScreenCast XML declares its own interface");
        let session_node = gio::DBusNodeInfo::for_xml(SESSION_XML)?;
        let session_interface = session_node
            .lookup_interface(SESSION_INTERFACE)
            .expect("Session XML declares its own interface");
        let request_node = gio::DBusNodeInfo::for_xml(REQUEST_XML)?;
        let request_interface = request_node
            .lookup_interface(REQUEST_INTERFACE)
            .expect("Request XML declares its own interface");

        let shared = Shared {
            inner: Rc::new(RefCell::new(Inner {
                tracker: Tracker::default(),
                next_session: 1,
                sessions: HashMap::new(),
                requests: HashMap::new(),
                theme: None,
                picker_css: None,
            })),
            connection: connection.clone(),
            session_interface,
            request_interface,
        };

        let callback = shared.clone();
        let registration = connection
            .register_object(PORTAL_OBJECT_PATH, &screen_interface)
            .method_call(
                move |_connection, _sender, _path, _interface, method, parameters, invocation| {
                    callback.dispatch(method, parameters, invocation);
                },
            )
            .property(|_connection, _sender, _path, _interface, name| match name {
                "AvailableSourceTypes" => AVAILABLE_SOURCE_TYPES.to_variant(),
                "AvailableCursorModes" => AVAILABLE_CURSOR_MODES.to_variant(),
                "version" => VERSION.to_variant(),
                _ => 0u32.to_variant(),
            })
            .build()?;

        Ok(Self {
            connection: connection.clone(),
            shared,
            _screen_node: screen_node,
            _session_node: session_node,
            _request_node: request_node,
            registration: Some(registration),
        })
    }

    /// Number of live sessions (for tests and diagnostics).
    #[must_use]
    pub fn session_count(&self) -> usize {
        self.shared.inner.borrow().sessions.len()
    }

    /// Number of pending `Start` requests (for tests and diagnostics).
    #[must_use]
    pub fn request_count(&self) -> usize {
        self.shared.inner.borrow().requests.len()
    }

    /// Closes every session and request, stopping any capture worker.
    pub fn shutdown(&self) {
        self.shared.shutdown_all();
    }
}

impl Drop for ScreenCastService {
    fn drop(&mut self) {
        self.shared.shutdown_all();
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
            "CreateSession" => self.create_session(&parameters, invocation),
            "SelectSources" => self.select_sources(&parameters, invocation),
            "Start" => self.start(&parameters, invocation),
            other => invocation.return_dbus_error(
                "org.freedesktop.DBus.Error.UnknownMethod",
                &format!("{other} is not implemented"),
            ),
        }
    }

    fn create_session(&self, parameters: &glib::Variant, invocation: gio::DBusMethodInvocation) {
        let _handle = parameters.child_value(0).get::<String>();
        let session_handle = parameters
            .child_value(1)
            .get::<String>()
            .unwrap_or_default();
        let app_id = parameters
            .child_value(2)
            .get::<String>()
            .unwrap_or_default();
        if !glib::Variant::is_object_path(&session_handle) {
            invocation.return_value(Some(&(2u32, empty_results()).to_variant()));
            return;
        }
        {
            let inner = self.inner.borrow();
            if inner.tracker.sessions.contains(&session_handle) {
                drop(inner);
                invocation.return_value(Some(&(2u32, empty_results()).to_variant()));
                return;
            }
        }
        let registration = match self.register_session_object(&session_handle) {
            Ok(registration) => registration,
            Err(error) => {
                invocation.return_dbus_error(
                    "org.freedesktop.portal.Error.Failed",
                    &format!("could not export session: {error}"),
                );
                return;
            }
        };
        let session_id = {
            let mut inner = self.inner.borrow_mut();
            let serial = inner.next_session;
            inner.next_session = serial.saturating_add(1).max(1);
            inner.tracker.add_session(&session_handle);
            inner.sessions.insert(
                session_handle.clone(),
                SessionState {
                    app_id,
                    session_id: format!("delima-screencast-{serial}"),
                    source_types: AVAILABLE_SOURCE_TYPES,
                    multiple: false,
                    cursor_mode: CURSOR_HIDDEN,
                    persist_mode: 0,
                    restore_data: None,
                    started: false,
                    stream: None,
                    registration,
                },
            );
            format!("delima-screencast-{serial}")
        };
        let mut results = HashMap::new();
        results.insert("session_id".to_string(), session_id.to_variant());
        invocation.return_value(Some(&(0u32, results).to_variant()));
    }

    fn select_sources(&self, parameters: &glib::Variant, invocation: gio::DBusMethodInvocation) {
        let _handle = parameters.child_value(0).get::<String>();
        let session_handle = parameters
            .child_value(1)
            .get::<String>()
            .unwrap_or_default();
        let _app_id = parameters.child_value(2).get::<String>();
        let options = parameters
            .child_value(3)
            .get::<HashMap<String, glib::Variant>>()
            .unwrap_or_default();
        let mut inner = self.inner.borrow_mut();
        let Some(session) = inner.sessions.get_mut(&session_handle) else {
            drop(inner);
            invocation.return_value(Some(&(2u32, empty_results()).to_variant()));
            return;
        };
        session.source_types = option_u32(&options, "types", AVAILABLE_SOURCE_TYPES);
        session.multiple = option_bool(&options, "multiple", false);
        session.cursor_mode = option_u32(&options, "cursor_mode", CURSOR_HIDDEN);
        session.persist_mode = option_u32(&options, "persist_mode", 0);
        session.restore_data = options.get("restore_data").and_then(decode_restore_data);
        drop(inner);
        invocation.return_value(Some(&(0u32, empty_results()).to_variant()));
    }

    fn start(&self, parameters: &glib::Variant, invocation: gio::DBusMethodInvocation) {
        let request_path = parameters
            .child_value(0)
            .get::<String>()
            .unwrap_or_default();
        let session_handle = parameters
            .child_value(1)
            .get::<String>()
            .unwrap_or_default();
        let app_id = parameters
            .child_value(2)
            .get::<String>()
            .unwrap_or_default();
        let _parent_window = parameters.child_value(3).get::<String>();
        let _options = parameters
            .child_value(4)
            .get::<HashMap<String, glib::Variant>>()
            .unwrap_or_default();

        if !glib::Variant::is_object_path(&request_path) {
            invocation.return_value(Some(&(2u32, empty_results()).to_variant()));
            return;
        }
        {
            let inner = self.inner.borrow();
            let Some(session) = inner.sessions.get(&session_handle) else {
                drop(inner);
                invocation.return_value(Some(&(2u32, empty_results()).to_variant()));
                return;
            };
            if session.started || inner.tracker.session_request.contains_key(&session_handle) {
                drop(inner);
                invocation.return_value(Some(&(2u32, empty_results()).to_variant()));
                return;
            }
        }

        let registration = match self.register_request_object(&request_path) {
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
            if !inner.tracker.add_request(&request_path, &session_handle) {
                drop(inner);
                let _ = self.connection.unregister_object(registration);
                invocation.return_value(Some(&(2u32, empty_results()).to_variant()));
                return;
            }
            inner.requests.insert(
                request_path.clone(),
                RequestState {
                    invocation: Some(invocation),
                    registration,
                    dialog: None,
                    cancel_flag: None,
                },
            );
        }
        self.present_picker(&request_path, &session_handle, &app_id);
    }

    fn register_session_object(
        &self,
        session_path: &str,
    ) -> Result<gio::RegistrationId, glib::Error> {
        let callback = self.clone();
        let path = session_path.to_string();
        self.connection
            .register_object(session_path, &self.session_interface)
            .method_call(
                move |_connection, _sender, _path, _interface, method, _parameters, invocation| {
                    match method {
                        "Close" => {
                            invocation.return_value(None);
                            callback.close_session(&path);
                        }
                        other => invocation.return_dbus_error(
                            "org.freedesktop.DBus.Error.UnknownMethod",
                            &format!("{other} is not implemented"),
                        ),
                    }
                },
            )
            .property(|_connection, _sender, _path, _interface, name| match name {
                "version" => 1u32.to_variant(),
                _ => 0u32.to_variant(),
            })
            .build()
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

    fn cleanup_request_resource(&self, request_path: &str, response: u32) {
        let request = {
            let mut inner = self.inner.borrow_mut();
            inner.requests.remove(request_path)
        };
        let Some(request) = request else {
            return;
        };
        if let Some(flag) = &request.cancel_flag {
            flag.store(true, Ordering::SeqCst);
        }
        if let Some(dialog) = request.dialog {
            dialog.close();
        }
        if let Some(invocation) = request.invocation {
            invocation.return_value(Some(&(response, empty_results()).to_variant()));
        }
        let _ = self.connection.unregister_object(request.registration);
    }

    fn close_session(&self, session_path: &str) {
        let (session, pending_request) = {
            let mut inner = self.inner.borrow_mut();
            let pending_request = inner.tracker.remove_session(session_path);
            let session = inner.sessions.remove(session_path);
            (session, pending_request)
        };
        if let Some(request_path) = pending_request {
            self.cleanup_request_resource(&request_path, 1);
        }
        let Some(mut session) = session else {
            return;
        };
        if let Some(mut stream) = session.stream.take() {
            stream.stop();
        }
        let _ = self
            .connection
            .emit_signal(None, session_path, SESSION_INTERFACE, "Closed", None);
        let _ = self.connection.unregister_object(session.registration);
    }

    fn close_request(&self, request_path: &str) {
        let session_path = {
            let mut inner = self.inner.borrow_mut();
            inner.tracker.remove_request(request_path)
        };
        self.cleanup_request_resource(request_path, 1);
        if let Some(session_path) = session_path {
            self.close_session(&session_path);
        }
    }

    /// User pressed Cancel / Escape / closed the picker.
    fn cancel_ui_request(&self, request_path: &str) {
        {
            let mut inner = self.inner.borrow_mut();
            inner.tracker.remove_request(request_path);
        }
        self.cleanup_request_resource(request_path, 1);
    }

    fn finish_start_success(
        &self,
        request_path: &str,
        started: StartedStream,
        monitor: &CaptureMonitor,
    ) {
        let (session_path, request) = {
            let mut inner = self.inner.borrow_mut();
            let session_path = inner.tracker.remove_request(request_path);
            let request = inner.requests.remove(request_path);
            (session_path, request)
        };
        let StartedStream {
            active,
            node_id,
            serial,
        } = started;
        let Some(request) = request else {
            let mut active = active;
            active.stop();
            return;
        };
        let canceled = request
            .cancel_flag
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::SeqCst));
        let invocation = request.invocation;
        let dialog = request.dialog;
        if let Some(dialog) = dialog {
            dialog.close();
        }
        let _ = self.connection.unregister_object(request.registration);
        if canceled {
            let mut active = active;
            active.stop();
            if let Some(invocation) = invocation {
                invocation.return_value(Some(&(1u32, empty_results()).to_variant()));
            }
            return;
        }
        let Some(session_path) = session_path else {
            let mut active = active;
            active.stop();
            if let Some(invocation) = invocation {
                invocation.return_value(Some(&(2u32, empty_results()).to_variant()));
            }
            return;
        };
        let persist_mode = {
            let mut inner = self.inner.borrow_mut();
            match inner.sessions.get_mut(&session_path) {
                Some(session) if !session.started => {
                    session.started = true;
                    let persist_mode = session.persist_mode;
                    session.stream = Some(active);
                    Some(persist_mode)
                }
                _ => None,
            }
        };
        let Some(persist_mode) = persist_mode else {
            // The session vanished; the stream was not installed. Clean it if
            // the borrow above rejected it (active is still owned only on None).
            if let Some(invocation) = invocation {
                invocation.return_value(Some(&(2u32, empty_results()).to_variant()));
            }
            return;
        };
        let results = start_results(monitor, node_id, serial, persist_mode);
        if let Some(invocation) = invocation {
            invocation.return_value(Some(&(0u32, results).to_variant()));
        }
        self.watch_stream_failure(session_path);
    }

    fn finish_start_failure(&self, request_path: &str, message: &str) {
        if message == "cancelled" {
            eprintln!("xdg-desktop-portal-delima: screencast start cancelled");
        } else {
            eprintln!("xdg-desktop-portal-delima: screencast failed: {message}");
        }
        let session_path = {
            let mut inner = self.inner.borrow_mut();
            inner.tracker.remove_request(request_path)
        };
        self.cleanup_request_resource(request_path, 2);
        if let Some(session_path) = session_path {
            self.close_session(&session_path);
        }
    }

    fn watch_stream_failure(&self, session_path: String) {
        let callback = self.clone();
        glib::timeout_add_local(Duration::from_millis(250), move || {
            let failed = {
                let mut inner = callback.inner.borrow_mut();
                let Some(session) = inner.sessions.get_mut(&session_path) else {
                    return glib::ControlFlow::Break;
                };
                session.stream.as_mut().is_some_and(ActiveStream::is_failed)
            };
            if failed {
                callback.close_session(&session_path);
                glib::ControlFlow::Break
            } else {
                glib::ControlFlow::Continue
            }
        });
    }

    fn shutdown_all(&self) {
        let sessions: Vec<String> = {
            let inner = self.inner.borrow();
            inner.sessions.keys().cloned().collect()
        };
        for session in sessions {
            self.close_session(&session);
        }
        let requests: Vec<String> = {
            let mut inner = self.inner.borrow_mut();
            let requests: Vec<String> = inner.requests.keys().cloned().collect();
            for request in &requests {
                inner.tracker.remove_request(request);
            }
            requests
        };
        for request in requests {
            self.cleanup_request_resource(&request, 1);
        }
    }

    fn ensure_gtk(&self) -> Result<(), String> {
        if self.inner.borrow().theme.is_none() {
            let theme = crate::gtk_runtime::ensure_theme()?;
            let mut inner = self.inner.borrow_mut();
            if inner.theme.is_none() {
                inner.theme = Some(theme);
            }
        }
        if gtk::gdk::Display::default().is_some() {
            Ok(())
        } else {
            Err("GTK display unavailable: no default display after initialization".to_owned())
        }
    }

    fn install_picker_css(&self) {
        let appearance = tupai::load_appearance(&tupai::appearance_path());
        // The shared theme has already applied the resolved dark state to
        // GtkSettings; avoid another GIO/system probe on the main loop.
        let dark = gtk::Settings::default()
            .map(|settings| {
                settings.gtk_interface_color_scheme() == gtk::InterfaceColorScheme::Dark
            })
            .unwrap_or_else(|| crate::palette::resolve_dark(&appearance));
        let palette = crate::palette::Palette::resolve_with_system(&appearance, dark);
        let css = format!(
            ".monitor-card {{ padding: 12px 14px; }}\n\
             .monitor-card:checked {{ border-color: {accent}; background-color: {soft}; }}\n\
             .monitor-card:checked:hover {{ background-color: {soft}; }}\n\
             .primary-badge {{ padding: 1px 6px; border-radius: 4px; background-color: {soft}; color: {accent}; font-size: 10px; font-weight: bold; }}\n",
            accent = palette.accent,
            soft = palette.accent_soft,
        );
        let mut inner = self.inner.borrow_mut();
        if let Some(provider) = inner.picker_css.as_ref() {
            provider.load_from_string(&css);
            return;
        }
        let Some(display) = gtk::gdk::Display::default() else {
            return;
        };
        let provider = gtk::CssProvider::new();
        provider.load_from_string(&css);
        gtk::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk::STYLE_PROVIDER_PRIORITY_USER + 20,
        );
        inner.picker_css = Some(provider);
    }

    fn present_picker(&self, request_path: &str, session_path: &str, app_id: &str) {
        let callback = self.clone();
        let request_path = request_path.to_string();
        let session_path = session_path.to_string();
        let app_id = app_id.to_string();
        // Never build GTK widgets or touch the display from inside a D-Bus
        // method handler: let GDBus dispatch unwind first.
        glib::idle_add_local_once(move || {
            callback.begin_present_picker(&request_path, &session_path, &app_id);
        });
    }

    fn begin_present_picker(&self, request_path: &str, session_path: &str, app_id: &str) {
        if !self.inner.borrow().requests.contains_key(request_path) {
            return;
        }
        if let Err(message) = self.ensure_gtk() {
            self.finish_start_failure(request_path, &message);
            return;
        }
        let (cursor_mode, restore_data) = {
            let inner = self.inner.borrow();
            let Some(session) = inner.sessions.get(session_path) else {
                drop(inner);
                self.finish_start_failure(request_path, "session vanished");
                return;
            };
            (session.cursor_mode, session.restore_data.clone())
        };

        // The capture socket probe can block on a stale compositor; keep it
        // off the GLib main loop so Settings.ReadAll stays responsive.
        let receiver = match fetch_monitors_async(&capture_socket_path()) {
            Ok(receiver) => receiver,
            Err(error) => {
                eprintln!("xdg-desktop-portal-delima: monitor probe thread failed: {error}");
                let monitors = fallback_monitors();
                self.show_picker(request_path, app_id, monitors, restore_data, cursor_mode);
                return;
            }
        };
        let callback = self.clone();
        let poll_path = request_path.to_string();
        let poll_app_id = app_id.to_string();
        glib::timeout_add_local(Duration::from_millis(10), move || {
            let monitors = match receiver.try_recv() {
                Ok(Ok(monitors)) if !monitors.is_empty() => monitors,
                Ok(_) => fallback_monitors(),
                Err(mpsc::TryRecvError::Empty) => return glib::ControlFlow::Continue,
                Err(mpsc::TryRecvError::Disconnected) => fallback_monitors(),
            };
            callback.show_picker(
                &poll_path,
                &poll_app_id,
                monitors,
                restore_data.clone(),
                cursor_mode,
            );
            glib::ControlFlow::Break
        });
    }

    fn show_picker(
        &self,
        request_path: &str,
        app_id: &str,
        monitors: Vec<CaptureMonitor>,
        restore_data: Option<RestoreData>,
        cursor_mode: u32,
    ) {
        if !self.inner.borrow().requests.contains_key(request_path) {
            return;
        }
        self.install_picker_css();
        let initial = select_initial_monitor(&monitors, restore_data.as_ref());

        let title = if app_id.is_empty() {
            "Screen Share".to_string()
        } else {
            format!("Screen Share — {app_id}")
        };
        let dialog = tupai::TupaiDialog::new(None::<&gtk::Window>, &title, 520, 440);
        // Unparented modal toplevel: compositor focus/raising is handled by P6.
        dialog.window().set_modal(true);
        dialog.set_min_size(420, 320);

        let body = gtk::Box::new(gtk::Orientation::Vertical, 12);
        body.set_margin_top(16);
        body.set_margin_bottom(16);
        body.set_margin_start(16);
        body.set_margin_end(16);
        body.set_vexpand(true);

        let heading = gtk::Label::new(Some(if app_id.is_empty() {
            "Share your screen"
        } else {
            "Share your screen with this application"
        }));
        heading.add_css_class("tupai-h2");
        heading.set_halign(gtk::Align::Start);
        heading.set_wrap(true);
        body.append(&heading);

        if !app_id.is_empty() {
            let requesting = gtk::Label::new(Some(&format!("Requested by {app_id}")));
            requesting.add_css_class("tupai-caption");
            requesting.set_halign(gtk::Align::Start);
            requesting.set_wrap(true);
            requesting.set_selectable(true);
            body.append(&requesting);
        }

        let list = gtk::Box::new(gtk::Orientation::Vertical, 8);
        let selected: Rc<Cell<Option<usize>>> = Rc::new(Cell::new(initial));
        let mut first_button: Option<gtk::ToggleButton> = None;
        let mut buttons: Vec<gtk::ToggleButton> = Vec::with_capacity(monitors.len());
        for (index, monitor) in monitors.iter().enumerate() {
            let button = gtk::ToggleButton::new();
            button.add_css_class("tupai-card");
            button.add_css_class("monitor-card");
            button.set_hexpand(true);

            let card = gtk::Box::new(gtk::Orientation::Vertical, 4);
            let title_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            let name = gtk::Label::new(Some(&monitor.name));
            name.add_css_class("tupai-card-title");
            name.set_halign(gtk::Align::Start);
            title_row.append(&name);
            if monitor.primary {
                let badge = gtk::Label::new(Some("Primary"));
                badge.add_css_class("primary-badge");
                title_row.append(&badge);
            }
            card.append(&title_row);

            let mut details = format!(
                "{} × {} · {}",
                monitor.logical_width.max(0),
                monitor.logical_height.max(0),
                format_refresh_hz(monitor.refresh_mhz)
            );
            if monitor.physical_width > 0
                && monitor.physical_height > 0
                && (monitor.physical_width as i32 != monitor.logical_width
                    || monitor.physical_height as i32 != monitor.logical_height)
            {
                details.push_str(&format!(
                    " · {} × {} px",
                    monitor.physical_width, monitor.physical_height
                ));
            }
            let detail_label = gtk::Label::new(Some(&details));
            detail_label.add_css_class("tupai-dim");
            detail_label.set_halign(gtk::Align::Start);
            card.append(&detail_label);
            button.set_child(Some(&card));

            if let Some(first) = &first_button {
                button.set_group(Some(first));
            } else {
                first_button = Some(button.clone());
            }
            let selected_for_button = selected.clone();
            button.connect_toggled(move |btn| {
                if btn.is_active() {
                    selected_for_button.set(Some(index));
                }
            });
            buttons.push(button.clone());
            list.append(&button);
        }
        if let Some(index) = initial
            && let Some(button) = buttons.get(index)
        {
            button.set_active(true);
        }
        if monitors.is_empty() {
            let empty = gtk::Label::new(Some("No monitors found to share."));
            empty.add_css_class("tupai-dim");
            empty.set_halign(gtk::Align::Start);
            list.append(&empty);
        }
        let scroller = tupai::dialog_scrolled(&list);
        scroller.set_vexpand(true);
        body.append(&scroller);

        let cursor_row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        let cursor_label = gtk::Label::new(Some("Include mouse cursor"));
        cursor_label.set_halign(gtk::Align::Start);
        cursor_label.set_hexpand(true);
        cursor_row.append(&cursor_label);
        let include_cursor = Rc::new(Cell::new(cursor_mode == CURSOR_EMBEDDED));
        let cursor_switch = tupai::TupaiSwitch::with_active(include_cursor.get());
        let include_for_switch = include_cursor.clone();
        cursor_switch.connect_toggled(move |active| include_for_switch.set(active));
        cursor_row.append(cursor_switch.widget());
        body.append(&cursor_row);
        dialog.content().append(&body);

        let cancel = gtk::Button::with_label("Cancel");
        cancel.add_css_class("tupai-secondary");
        let share = gtk::Button::with_label("Share");
        share.add_css_class("tupai-primary");
        share.set_sensitive(!monitors.is_empty());
        dialog.add_action(&cancel);
        dialog.add_action(&share);

        let cancel_callback = self.clone();
        let cancel_path = request_path.to_string();
        cancel.connect_clicked(move |_| cancel_callback.cancel_ui_request(&cancel_path));

        let monitors = Rc::new(monitors);
        let share_callback = self.clone();
        let share_path = request_path.to_string();
        let share_monitors = monitors.clone();
        let share_selected = selected.clone();
        let share_cursor = include_cursor.clone();
        share.connect_clicked(move |_| {
            let Some(index) = share_selected.get() else {
                return;
            };
            let Some(monitor) = share_monitors.get(index) else {
                return;
            };
            share_callback.confirm_request(&share_path, monitor, share_cursor.get());
        });

        let suppress_close = Rc::new(Cell::new(false));
        let close_callback = self.clone();
        let close_path = request_path.to_string();
        let suppress_window = suppress_close.clone();
        dialog.window().connect_close_request(move |_| {
            if !suppress_window.replace(true) {
                close_callback.cancel_ui_request(&close_path);
            }
            glib::Propagation::Proceed
        });

        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let key_callback = self.clone();
        let key_path = request_path.to_string();
        keys.connect_key_pressed(move |_controller, key, _code, _state| {
            if key == gtk::gdk::Key::Escape {
                key_callback.cancel_ui_request(&key_path);
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        dialog.window().add_controller(keys);

        let picker = Rc::new(PickerDialog {
            dialog: dialog.clone(),
            suppress_close,
        });
        let stored = {
            let mut inner = self.inner.borrow_mut();
            if let Some(request) = inner.requests.get_mut(request_path) {
                request.dialog = Some(picker);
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

    fn confirm_request(&self, request_path: &str, monitor: &CaptureMonitor, include_cursor: bool) {
        let stop_flag = Arc::new(AtomicBool::new(false));
        let picker = {
            let mut inner = self.inner.borrow_mut();
            let Some(request) = inner.requests.get_mut(request_path) else {
                return;
            };
            if request.cancel_flag.is_some() || request.dialog.is_none() {
                return;
            }
            request.cancel_flag = Some(stop_flag.clone());
            request.dialog.take()
        };
        if let Some(picker) = picker {
            picker.close();
        }
        let socket_path = capture_socket_path();
        let worker_monitor = monitor.clone();
        let worker_stop = stop_flag.clone();
        let (sender, receiver) = mpsc::channel::<Result<StartedStream, String>>();
        let spawn = std::thread::Builder::new()
            .name("delima-screencast-start".to_string())
            .spawn(move || {
                let result =
                    start_stream_worker(&socket_path, &worker_monitor, include_cursor, worker_stop);
                let _ = sender.send(result);
            });
        if let Err(error) = spawn {
            self.finish_start_failure(request_path, &format!("spawn failed: {error}"));
            return;
        }
        let callback = self.clone();
        let poll_path = request_path.to_string();
        let poll_monitor = monitor.clone();
        glib::timeout_add_local(Duration::from_millis(20), move || {
            match receiver.try_recv() {
                Ok(Ok(started)) => {
                    callback.finish_start_success(&poll_path, started, &poll_monitor);
                    glib::ControlFlow::Break
                }
                Ok(Err(message)) => {
                    callback.finish_start_failure(&poll_path, &message);
                    glib::ControlFlow::Break
                }
                Err(mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
                Err(mpsc::TryRecvError::Disconnected) => {
                    callback.finish_start_failure(&poll_path, "stream worker stopped unexpectedly");
                    glib::ControlFlow::Break
                }
            }
        });
    }
}

fn option_u32(options: &HashMap<String, glib::Variant>, key: &str, default: u32) -> u32 {
    options
        .get(key)
        .and_then(|value| value.get::<u32>())
        .unwrap_or(default)
}

fn option_bool(options: &HashMap<String, glib::Variant>, key: &str, default: bool) -> bool {
    options
        .get(key)
        .and_then(|value| value.get::<bool>())
        .unwrap_or(default)
}

fn empty_results() -> HashMap<String, glib::Variant> {
    HashMap::new()
}

fn format_refresh_hz(refresh_mhz: u32) -> String {
    if refresh_mhz == 0 {
        "refresh unknown".to_string()
    } else if refresh_mhz % 1000 == 0 {
        format!("{} Hz", refresh_mhz / 1000)
    } else {
        format!("{:.1} Hz", f64::from(refresh_mhz) / 1000.0)
    }
}

fn start_results(
    monitor: &CaptureMonitor,
    node_id: u32,
    serial: u64,
    persist_mode: u32,
) -> HashMap<String, glib::Variant> {
    let mut properties = HashMap::new();
    properties.insert("position".to_string(), (monitor.x, monitor.y).to_variant());
    properties.insert(
        "size".to_string(),
        (monitor.logical_width, monitor.logical_height).to_variant(),
    );
    properties.insert("source_type".to_string(), SOURCE_TYPE_MONITOR.to_variant());
    properties.insert("pipewire-serial".to_string(), serial.to_variant());
    let streams = vec![(node_id, properties)];

    let mut results = HashMap::new();
    results.insert("streams".to_string(), streams.to_variant());
    results.insert("persist_mode".to_string(), persist_mode.to_variant());
    results.insert(
        "restore_data".to_string(),
        encode_restore_data(&monitor.name),
    );
    results
}

// ----------------------------------------------------------- PipeWire bridge

struct LegacyStream {
    child: Child,
    socket_control: UnixStream,
    feeder: Option<std::thread::JoinHandle<()>>,
    feeder_failed: Arc<AtomicBool>,
}

enum BackendStream {
    Legacy(LegacyStream),
    PipeWire(crate::screencast_pw::PipeWireSession),
}

struct ActiveStream {
    stop: Arc<AtomicBool>,
    backend: BackendStream,
    stopped: bool,
}

impl ActiveStream {
    fn is_failed(&mut self) -> bool {
        if self.stop.load(Ordering::Relaxed) {
            return false;
        }
        match &mut self.backend {
            BackendStream::Legacy(legacy) => {
                if legacy.feeder_failed.load(Ordering::Relaxed) {
                    return true;
                }
                if legacy
                    .feeder
                    .as_ref()
                    .is_some_and(std::thread::JoinHandle::is_finished)
                {
                    return true;
                }
                match legacy.child.try_wait() {
                    Ok(Some(_)) => true,
                    Ok(None) => false,
                    Err(_) => true,
                }
            }
            BackendStream::PipeWire(session) => session.is_failed(),
        }
    }

    fn stop(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;
        self.stop.store(true, Ordering::SeqCst);
        match &mut self.backend {
            BackendStream::Legacy(legacy) => {
                let _ = legacy.socket_control.shutdown(Shutdown::Both);
                let _ = legacy.child.kill();
                let _ = legacy.child.wait();
                if let Some(feeder) = legacy.feeder.take() {
                    let _ = feeder.join();
                }
            }
            BackendStream::PipeWire(session) => session.stop(),
        }
    }
}

impl Drop for ActiveStream {
    fn drop(&mut self) {
        self.stop();
    }
}

struct StartedStream {
    active: ActiveStream,
    node_id: u32,
    serial: u64,
}

/// Complete `gst-launch-1.0` argument list for the Screencast PipeWire node.
///
/// OBS (`linux-pipewire.so`) consumes a `Video/Source` node and negotiates
/// `BGRx`/`BGRA`; advertising both formats after `videoconvert` avoids a caps
/// stall when the consumer prefers `BGRA`. `media.class` is required for the
/// node to show up as a screen-cast source next to the portal's own nodes.
fn screencast_gst_args(width: u32, height: u32, fps: u32) -> Vec<String> {
    vec![
        "-q".to_string(),
        "fdsrc".to_string(),
        "fd=0".to_string(),
        "do-timestamp=true".to_string(),
        "!".to_string(),
        "rawvideoparse".to_string(),
        "format=rgba".to_string(),
        format!("width={width}"),
        format!("height={height}"),
        format!("framerate={fps}/1"),
        "!".to_string(),
        "videoconvert".to_string(),
        "!".to_string(),
        "video/x-raw,format={BGRx,BGRA}".to_string(),
        "!".to_string(),
        "pipewiresink".to_string(),
        "mode=provide".to_string(),
        "client-name=delima-screencast".to_string(),
        // gst-launch joins argv into one pipeline string and splits an
        // unescaped space inside a GstStructure property, failing the whole
        // pipeline before Start can return a node. Backslash-escape the two
        // spaces inside the quoted description.
        "stream-properties=props,media.class=Video/Source,node.description=\"DELIMA\\ Screen\\ Share\""
            .to_string(),
    ]
}

/// Forwards `gst-launch-1.0` stderr to the portal log instead of discarding it.
fn log_gst_stderr(stderr: std::process::ChildStderr) {
    let _ = std::thread::Builder::new()
        .name("delima-screencast-gst-log".to_string())
        .spawn(move || {
            let reader = BufReader::new(stderr);
            for line in reader.lines().map_while(Result::ok) {
                let line = line.trim();
                if !line.is_empty() {
                    eprintln!("xdg-desktop-portal-delima: gst-launch-1.0: {line}");
                }
            }
        });
}

fn start_stream_worker(
    socket_path: &Path,
    monitor: &CaptureMonitor,
    include_cursor: bool,
    stop: Arc<AtomicBool>,
) -> Result<StartedStream, String> {
    if stop.load(Ordering::SeqCst) {
        return Err("cancelled".to_string());
    }
    match crate::screencast_pw::start(
        &monitor.name,
        monitor.refresh_mhz,
        include_cursor,
        stop.clone(),
    ) {
        Ok(session) => {
            let info = session.info().clone();
            eprintln!(
                "xdg-desktop-portal-delima: screencast started (backend={}, node={}, serial={}, output={}, {}x{})",
                info.backend.as_str(),
                info.node_id,
                info.serial,
                monitor.name,
                info.width,
                info.height
            );
            return Ok(StartedStream {
                active: ActiveStream {
                    stop,
                    backend: BackendStream::PipeWire(session),
                    stopped: false,
                },
                node_id: info.node_id,
                serial: info.serial,
            });
        }
        Err(crate::screencast_pw::StartError::Cancelled) => {
            return Err("cancelled".to_string());
        }
        Err(crate::screencast_pw::StartError::Unsupported(reason)) => {
            if stop.load(Ordering::SeqCst) {
                return Err("cancelled".to_string());
            }
            eprintln!(
                "xdg-desktop-portal-delima: native capture unavailable ({reason}); using legacy-chfr"
            );
        }
        Err(crate::screencast_pw::StartError::StartupFailed(message)) => {
            // The native worker was joined and its capture session and
            // PipeWire stream are gone, so the CHFR socket can be opened
            // without competing with a half-started native stream.
            if stop.load(Ordering::SeqCst) {
                return Err("cancelled".to_string());
            }
            eprintln!(
                "xdg-desktop-portal-delima: native screencast startup failed ({message}); using legacy-chfr"
            );
        }
        Err(crate::screencast_pw::StartError::Failed(message)) => {
            return Err(format!("native screencast failed: {message}"));
        }
    }
    if stop.load(Ordering::SeqCst) {
        return Err("cancelled".to_string());
    }

    let mut socket = UnixStream::connect(socket_path)
        .map_err(|error| format!("connect {}: {error}", socket_path.display()))?;
    socket
        .set_write_timeout(Some(Duration::from_secs(2)))
        .map_err(|error| format!("set write timeout: {error}"))?;
    socket
        .set_read_timeout(Some(Duration::from_secs(2)))
        .map_err(|error| format!("set read timeout: {error}"))?;
    let command = format!(
        "STREAM output={} region=full cursor={} fps=60\n",
        monitor.name,
        if include_cursor { 1 } else { 0 }
    );
    socket
        .write_all(command.as_bytes())
        .and_then(|_| socket.flush())
        .map_err(|error| format!("send STREAM: {error}"))?;
    let line = read_line_raw(&mut socket, 256)
        .map_err(|error| format!("read STREAM response: {error}"))?;
    let stream = parse_stream_ok(&line)
        .ok_or_else(|| format!("unexpected STREAM response: {}", line.trim()))?;
    let frame_width = stream.width;
    let frame_height = stream.height;
    let frame_bytes = stream
        .frame_bytes()
        .ok_or_else(|| "invalid stream dimensions".to_string())?;

    let mut child = Command::new("gst-launch-1.0")
        .args(screencast_gst_args(stream.width, stream.height, stream.fps))
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("spawn gst-launch-1.0: {error}"))?;
    let process_id = child.id();
    if let Some(stderr) = child.stderr.take() {
        log_gst_stderr(stderr);
    }
    let Some(stdin) = child.stdin.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err("gst-launch-1.0 has no stdin".to_string());
    };
    let socket_control = socket
        .try_clone()
        .map_err(|error| format!("clone capture socket: {error}"));
    let socket_control = match socket_control {
        Ok(control) => control,
        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(error);
        }
    };
    if let Err(error) = socket.set_read_timeout(Some(Duration::from_millis(200))) {
        let _ = child.kill();
        let _ = child.wait();
        return Err(format!("set feeder timeout: {error}"));
    }

    let feeder_failed = Arc::new(AtomicBool::new(false));
    let feeder_stop = stop.clone();
    let feeder_failed_thread = feeder_failed.clone();
    let feeder = std::thread::Builder::new()
        .name("delima-screencast-feed".to_string())
        .spawn(move || {
            feed_frames(
                socket,
                stdin,
                frame_width,
                frame_height,
                frame_bytes,
                feeder_stop,
                feeder_failed_thread,
            );
        })
        .map_err(|error| format!("spawn feeder: {error}"));
    let feeder = match feeder {
        Ok(feeder) => feeder,
        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(error);
        }
    };

    let mut active = ActiveStream {
        stop,
        backend: BackendStream::Legacy(LegacyStream {
            child,
            socket_control,
            feeder: Some(feeder),
            feeder_failed,
        }),
        stopped: false,
    };
    let started_at = Instant::now();
    let deadline = Duration::from_millis(2500);
    loop {
        if active.stop.load(Ordering::SeqCst) {
            active.stop();
            return Err("cancelled".to_string());
        }
        let exited = match &mut active.backend {
            BackendStream::Legacy(legacy) => match legacy.child.try_wait() {
                Ok(Some(status)) => Some(Ok(status)),
                Ok(None) => None,
                Err(error) => Some(Err(error)),
            },
            BackendStream::PipeWire(_) => None,
        };
        if let Some(Ok(status)) = exited {
            active.stop();
            return Err(format!("gst-launch-1.0 exited early: {status}"));
        }
        if let Some(Err(error)) = exited {
            active.stop();
            return Err(format!("wait gst-launch-1.0: {error}"));
        }
        if let Ok(output) = Command::new("pw-dump").output() {
            let text = String::from_utf8_lossy(&output.stdout);
            if let Some(node) = extract_pw_dump_node(&text, process_id) {
                eprintln!(
                    "xdg-desktop-portal-delima: screencast started (backend={}, node={}, output={}, {}x{})",
                    crate::screencast_pw::Backend::LegacyChfr.as_str(),
                    node.node_id,
                    monitor.name,
                    stream.width,
                    stream.height
                );
                return Ok(StartedStream {
                    active,
                    node_id: node.node_id,
                    serial: node.serial,
                });
            }
        }
        if started_at.elapsed() >= deadline {
            active.stop();
            return Err("timed out waiting for PipeWire node".to_string());
        }
        std::thread::sleep(Duration::from_millis(40));
    }
}

/// Validates one 16-byte `CHFR` header against the negotiated stream size and
/// returns its sequence number.
fn parse_chfr_frame_header(header: &[u8; 16], width: u32, height: u32) -> Option<u32> {
    if &header[..4] != b"CHFR" {
        return None;
    }
    let header_width = u32::from_le_bytes([header[4], header[5], header[6], header[7]]);
    let header_height = u32::from_le_bytes([header[8], header[9], header[10], header[11]]);
    if header_width != width || header_height != height {
        return None;
    }
    Some(u32::from_le_bytes([
        header[12], header[13], header[14], header[15],
    ]))
}

fn feed_frames<W: Write>(
    mut socket: UnixStream,
    mut stdin: W,
    width: u32,
    height: u32,
    frame_bytes: usize,
    stop: Arc<AtomicBool>,
    failed: Arc<AtomicBool>,
) {
    let mut header = [0u8; 16];
    let mut header_pos = 0usize;
    let mut frame = vec![0u8; frame_bytes];
    let mut frame_pos = 0usize;
    let mut reading_frame = false;
    let mut cached: Option<Vec<u8>> = None;

    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        if !reading_frame {
            match socket.read(&mut header[header_pos..]) {
                Ok(0) => {
                    if !stop.load(Ordering::Relaxed) {
                        eprintln!(
                            "xdg-desktop-portal-delima: capture socket closed while reading frame header"
                        );
                        failed.store(true, Ordering::Relaxed);
                    }
                    break;
                }
                Ok(read) => {
                    header_pos += read;
                    if header_pos == header.len() {
                        if parse_chfr_frame_header(&header, width, height).is_none() {
                            if !stop.load(Ordering::Relaxed) {
                                eprintln!(
                                    "xdg-desktop-portal-delima: capture stream sent an invalid CHFR header"
                                );
                                failed.store(true, Ordering::Relaxed);
                            }
                            break;
                        }
                        header_pos = 0;
                        frame_pos = 0;
                        reading_frame = true;
                    }
                }
                Err(error)
                    if error.kind() == io::ErrorKind::WouldBlock
                        || error.kind() == io::ErrorKind::TimedOut =>
                {
                    if header_pos == 0
                        && !stop.load(Ordering::Relaxed)
                        && let Some(last) = &cached
                        && stdin.write_all(last).and_then(|_| stdin.flush()).is_err()
                    {
                        if !stop.load(Ordering::Relaxed) {
                            eprintln!(
                                "xdg-desktop-portal-delima: gst-launch-1.0 pipe closed while feeding frames"
                            );
                            failed.store(true, Ordering::Relaxed);
                        }
                        break;
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    if !stop.load(Ordering::Relaxed) {
                        eprintln!(
                            "xdg-desktop-portal-delima: capture socket read failed while reading a frame header: {error}"
                        );
                        failed.store(true, Ordering::Relaxed);
                    }
                    break;
                }
            }
        } else {
            match socket.read(&mut frame[frame_pos..]) {
                Ok(0) => {
                    if !stop.load(Ordering::Relaxed) {
                        eprintln!(
                            "xdg-desktop-portal-delima: capture socket closed while reading frame payload"
                        );
                        failed.store(true, Ordering::Relaxed);
                    }
                    break;
                }
                Ok(read) => {
                    frame_pos += read;
                    if frame_pos == frame_bytes {
                        if stdin.write_all(&frame).and_then(|_| stdin.flush()).is_err() {
                            if !stop.load(Ordering::Relaxed) {
                                eprintln!(
                                    "xdg-desktop-portal-delima: gst-launch-1.0 pipe closed while feeding a frame"
                                );
                                failed.store(true, Ordering::Relaxed);
                            }
                            break;
                        }
                        cached = Some(frame.clone());
                        frame_pos = 0;
                        reading_frame = false;
                    }
                }
                Err(error)
                    if error.kind() == io::ErrorKind::WouldBlock
                        || error.kind() == io::ErrorKind::TimedOut =>
                {
                    continue;
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    if !stop.load(Ordering::Relaxed) {
                        eprintln!(
                            "xdg-desktop-portal-delima: capture socket read failed while reading frame payload: {error}"
                        );
                        failed.store(true, Ordering::Relaxed);
                    }
                    break;
                }
            }
        }
    }
}

fn read_line_raw(stream: &mut UnixStream, max_len: usize) -> io::Result<String> {
    let mut bytes = Vec::with_capacity(64);
    loop {
        let mut byte = [0u8; 1];
        match stream.read(&mut byte) {
            Ok(0) => break,
            Ok(_) => {
                bytes.push(byte[0]);
                if byte[0] == b'\n' || bytes.len() >= max_len {
                    break;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    if bytes.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "capture socket closed before responding",
        ));
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn monitor(name: &str, primary: bool) -> CaptureMonitor {
        CaptureMonitor {
            name: name.to_string(),
            x: 0,
            y: 0,
            physical_width: 1920,
            physical_height: 1080,
            logical_width: 1920,
            logical_height: 1080,
            refresh_mhz: 60_000,
            primary,
        }
    }

    #[test]
    fn parses_list_lines_and_stream_ok() {
        let text = "OUTPUT DP-1 0 0 2560 1440 1280 720 59940 1\n\
                    OUTPUT HDMI-A-1 -1280 0 1920 1080 1920 1080 60000 0\n";
        let monitors = parse_list_response(text);
        assert_eq!(monitors.len(), 2);
        assert_eq!(monitors[0].name, "DP-1");
        assert_eq!(monitors[0].physical_width, 2560);
        assert_eq!(monitors[0].logical_width, 1280);
        assert_eq!(monitors[0].refresh_mhz, 59_940);
        assert!(monitors[0].primary);
        assert_eq!(monitors[1].name, "HDMI-A-1");
        assert_eq!(monitors[1].x, -1280);
        assert!(!monitors[1].primary);
        assert!(parse_output_line("OUTPUT DP-1 0 0 100 100 100 100 60000").is_none());

        let stream = parse_stream_ok("OK 2560 1440 rgba8 60\n").expect("valid STREAM reply");
        assert_eq!(stream.width, 2560);
        assert_eq!(stream.height, 1440);
        assert_eq!(stream.format, "rgba8");
        assert_eq!(stream.fps, 60);
        assert_eq!(stream.frame_bytes(), Some(2560 * 1440 * 4));
        assert!(parse_stream_ok("OK 0 1440 rgba8 60").is_none());
        assert!(parse_stream_ok("OK 1280 720 rgb8 60").is_none());
    }

    #[test]
    fn monitor_fetch_is_offloaded_and_does_not_wait_for_socket() {
        let directory = std::env::temp_dir().join(format!(
            "delima-monitor-probe-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&directory).expect("scratch directory");
        let path = directory.join("capture.sock");
        let listener = std::os::unix::net::UnixListener::bind(&path).expect("bind capture socket");
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept LIST");

            let mut request = [0u8; 32];
            let read = stream.read(&mut request).expect("read LIST");
            assert!(
                String::from_utf8_lossy(&request[..read]).starts_with("LIST"),
                "unexpected request"
            );
            // Delay the reply so a synchronous probe would block the caller.
            std::thread::sleep(Duration::from_millis(250));
            stream
                .write_all(b"OUTPUT DP-1 0 0 1920 1080 1920 1080 60000 1\n")
                .expect("write OUTPUT");
        });

        let started = Instant::now();
        let receiver = fetch_monitors_async(&path).expect("spawn monitor probe");
        assert!(
            started.elapsed() < Duration::from_millis(100),
            "fetch_monitors_async waited on the socket"
        );
        assert!(
            matches!(receiver.try_recv(), Err(mpsc::TryRecvError::Empty)),
            "monitor result arrived synchronously"
        );

        let deadline = Instant::now() + Duration::from_secs(2);
        let monitors = loop {
            match receiver.try_recv() {
                Ok(result) => break result.expect("LIST response"),
                Err(mpsc::TryRecvError::Empty) => {
                    assert!(Instant::now() < deadline, "monitor probe never completed");
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    panic!("monitor probe thread ended without a result")
                }
            }
        };
        assert_eq!(monitors.len(), 1);
        assert_eq!(monitors[0].name, "DP-1");
        server.join().expect("server thread");
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn resolves_capture_socket_with_runtime_dir_or_proc_uid() {
        assert_eq!(
            resolve_capture_socket(Some(OsStr::new("/run/user/1000")), None),
            PathBuf::from("/run/user/1000/delima-capture.sock")
        );
        let status = "Name:\tfoo\nUid:\t1001\t1001\t1001\t1001\n";
        assert_eq!(
            resolve_capture_socket(None, Some(status)),
            PathBuf::from("/run/user/1001/delima-capture.sock")
        );
        assert_eq!(
            resolve_capture_socket(Some(OsStr::new("")), Some(status)),
            PathBuf::from("/run/user/1001/delima-capture.sock")
        );
    }

    #[test]
    fn extracts_pw_dump_node_by_process_id() {
        let text = r#"[
            {
                "id": 40,
                "type": "PipeWire:Interface:Node",
                "info": {
                    "props": {
                        "application.process.id": "111",
                        "object.serial": "12"
                    }
                }
            },
            {
                "id": 41,
                "type": "PipeWire:Interface:Node",
                "info": {
                    "props": {
                        "application.process.id": "222",
                        "object.serial": "77",
                        "node.description": "DELIMA Screen Share"
                    }
                }
            },
            {"id": 42, "type": "PipeWire:Interface:Port"}
        ]"#;
        assert_eq!(
            extract_pw_dump_node(text, 222),
            Some(PwNode {
                node_id: 41,
                serial: 77
            })
        );
        assert!(extract_pw_dump_node(text, 333).is_none());
        // Numeric props and escapes are accepted too.
        let numeric = r#"[{"type":"PipeWire:Interface:Node","id":9,"info":{"props":{"application.process.id":7,"object.serial":9001,"node.description":"a \"quoted\" \u00e9 node"}}}]"#;
        assert_eq!(
            extract_pw_dump_node(numeric, 7),
            Some(PwNode {
                node_id: 9,
                serial: 9001
            })
        );
    }

    #[test]
    fn extracts_pipewiresink_node_linked_through_its_client() {
        let text = r#"[
            {
                "id": 92,
                "type": "PipeWire:Interface:Node",
                "info": {
                    "props": {
                        "client.id": 93,
                        "media.class": "Video/Source",
                        "media.name": "delima-screencast",
                        "node.description": "DELIMA Screen Share",
                        "object.serial": 266
                    }
                }
            },
            {
                "id": 93,
                "type": "PipeWire:Interface:Client",
                "info": {
                    "props": {
                        "application.process.id": 41145
                    }
                }
            }
        ]"#;
        assert_eq!(
            extract_pw_dump_node(text, 41145),
            Some(PwNode {
                node_id: 92,
                serial: 266
            })
        );
        assert!(extract_pw_dump_node(text, 99999).is_none());
    }

    #[test]
    fn restore_data_round_trips_and_validates_vendor_and_output() {
        let encoded = encode_restore_data("DP-1");
        assert_eq!(encoded.type_().as_str(), "(suv)");
        let decoded = decode_restore_data(&encoded).expect("DELIMA restore data");
        assert_eq!(decoded.vendor, "DELIMA");
        assert_eq!(decoded.version, 1);
        assert_eq!(decoded.output, "DP-1");

        // The same round-trip through an `a{sv}` options map.
        let mut option_map = HashMap::new();
        option_map.insert("restore_data".to_string(), encoded.clone());
        let encoded_options = option_map.to_variant();
        let decoded_options = encoded_options
            .get::<HashMap<String, glib::Variant>>()
            .expect("decode options");
        assert_eq!(
            decode_restore_data(&decoded_options["restore_data"]).map(|data| data.output),
            Some("DP-1".to_string())
        );

        let wrong_vendor = ("GNOME", 1u32, "DP-1".to_variant()).to_variant();
        assert!(decode_restore_data(&wrong_vendor).is_none());
        let wrong_version = ("DELIMA", 2u32, "DP-1".to_variant()).to_variant();
        assert!(decode_restore_data(&wrong_version).is_none());
        let wrong_payload = ("DELIMA", 1u32, 42u32.to_variant()).to_variant();
        assert!(decode_restore_data(&wrong_payload).is_none());

        let monitors = [monitor("eDP-1", false), monitor("HDMI-A-1", true)];
        let restore = RestoreData {
            vendor: RESTORE_VENDOR.to_string(),
            version: RESTORE_VERSION,
            output: "eDP-1".to_string(),
        };
        assert_eq!(select_initial_monitor(&monitors, Some(&restore)), Some(0));
        assert_eq!(select_initial_monitor(&monitors, None), Some(1));
        let missing = RestoreData {
            output: "DP-9".to_string(),
            ..restore
        };
        assert_eq!(select_initial_monitor(&monitors, Some(&missing)), Some(1));
        assert_eq!(select_initial_monitor(&[], None), None);
    }

    #[test]
    fn screencast_introspection_xml_is_valid_and_omits_open_pipewire_remote() {
        let node = gio::DBusNodeInfo::for_xml(XML).expect("ScreenCast XML");
        let iface = node
            .lookup_interface(INTERFACE)
            .expect("ScreenCast interface");
        for method in ["CreateSession", "SelectSources", "Start"] {
            assert!(iface.lookup_method(method).is_some(), "missing {method}");
        }
        assert!(
            iface.lookup_method("OpenPipeWireRemote").is_none(),
            "OpenPipeWireRemote belongs to the frontend interface"
        );
        assert!(XML.contains("<arg type=\"o\" name=\"handle\" direction=\"in\"/>"));
        assert!(!XML.contains("OpenPipeWireRemote"));
        for property in ["AvailableSourceTypes", "AvailableCursorModes", "version"] {
            assert!(
                iface.lookup_property(property).is_some(),
                "missing {property}"
            );
        }

        let session_node = gio::DBusNodeInfo::for_xml(SESSION_XML).expect("Session XML");
        let session = session_node
            .lookup_interface(SESSION_INTERFACE)
            .expect("Session interface");
        assert!(session.lookup_method("Close").is_some());
        assert!(session.lookup_signal("Closed").is_some());
        assert!(session.lookup_property("version").is_some());

        let request_node = gio::DBusNodeInfo::for_xml(REQUEST_XML).expect("Request XML");
        let request = request_node
            .lookup_interface(REQUEST_INTERFACE)
            .expect("Request interface");
        assert!(request.lookup_method("Close").is_some());
    }

    #[test]
    fn start_results_have_portal_variant_shape() {
        let monitor = CaptureMonitor {
            name: "DP-1".to_string(),
            x: 1920,
            y: 0,
            physical_width: 1920,
            physical_height: 1080,
            logical_width: 1280,
            logical_height: 720,
            refresh_mhz: 60_000,
            primary: true,
        };
        let results = start_results(&monitor, 77, 1234, 2);
        let reply = (0u32, results).to_variant();
        assert_eq!(reply.type_().as_str(), "(ua{sv})");
        let (response, mut map) = reply
            .get::<(u32, HashMap<String, glib::Variant>)>()
            .expect("decode Start reply");
        assert_eq!(response, 0);
        assert_eq!(map["persist_mode"].get::<u32>(), Some(2));

        let streams = map
            .remove("streams")
            .expect("streams")
            .get::<Vec<(u32, HashMap<String, glib::Variant>)>>()
            .expect("decode streams");
        assert_eq!(streams.len(), 1);
        assert_eq!(streams[0].0, 77);
        let props = &streams[0].1;
        assert_eq!(props["position"].get::<(i32, i32)>(), Some((1920, 0)));
        assert_eq!(props["size"].get::<(i32, i32)>(), Some((1280, 720)));
        assert_eq!(props["source_type"].get::<u32>(), Some(1));
        assert_eq!(props["pipewire-serial"].get::<u64>(), Some(1234));

        let restore = map.remove("restore_data").expect("restore_data");
        assert_eq!(restore.type_().as_str(), "(suv)");
        assert_eq!(
            decode_restore_data(&restore).map(|data| data.output),
            Some("DP-1".to_string())
        );
    }

    struct SharedWriter(Arc<std::sync::Mutex<Vec<u8>>>);

    impl Write for SharedWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn gst_pipeline_advertises_screencast_source_and_negotiates_bgrx_or_bgra() {
        let args = screencast_gst_args(1280, 720, 60);
        let joined = args.join(" ");
        assert!(joined.contains("rawvideoparse format=rgba width=1280 height=720 framerate=60/1"));
        assert!(
            args.iter()
                .any(|arg| arg == "video/x-raw,format={BGRx,BGRA}"),
            "caps must accept both PipeWire consumer formats: {args:?}"
        );
        assert!(args.iter().any(|arg| arg == "pipewiresink"));
        assert!(args.iter().any(|arg| arg == "mode=provide"));
        let props = args
            .iter()
            .find(|arg| arg.starts_with("stream-properties="))
            .expect("stream-properties argument");
        assert!(
            props.contains("media.class=Video/Source"),
            "OBS only sees nodes with media.class=Video/Source: {props}"
        );
        assert_eq!(
            props,
            r#"stream-properties=props,media.class=Video/Source,node.description="DELIMA\ Screen\ Share""#,
            "spaces in a gst-launch structure value must be escaped or pipewiresink rejects the property"
        );
    }

    #[test]
    fn feed_frames_skips_chfr_header_and_forwards_only_pixels() {
        let (socket, mut peer) = UnixStream::pair().expect("socket pair");
        socket
            .set_read_timeout(Some(Duration::from_millis(50)))
            .expect("read timeout");
        let width = 4_u32;
        let height = 2_u32;
        let frame_bytes = width as usize * height as usize * 4;
        let pixels: Vec<u8> = (0..frame_bytes).map(|index| index as u8 + 1).collect();
        let output = Arc::new(std::sync::Mutex::new(Vec::new()));
        let writer = SharedWriter(output.clone());
        let stop = Arc::new(AtomicBool::new(false));
        let failed = Arc::new(AtomicBool::new(false));
        let feeder_stop = stop.clone();
        let feeder_failed = failed.clone();
        let feeder = std::thread::spawn(move || {
            feed_frames(
                socket,
                writer,
                width,
                height,
                frame_bytes,
                feeder_stop,
                feeder_failed,
            );
        });

        let mut packet = Vec::with_capacity(16 + frame_bytes);
        packet.extend_from_slice(b"CHFR");
        packet.extend_from_slice(&width.to_le_bytes());
        packet.extend_from_slice(&height.to_le_bytes());
        packet.extend_from_slice(&60_u32.to_le_bytes());
        packet.extend_from_slice(&pixels);
        peer.write_all(&packet).expect("write frame");

        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let len = output
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .len();
            if len >= frame_bytes {
                break;
            }
            assert!(Instant::now() < deadline, "timed out waiting for pixels");
            std::thread::sleep(Duration::from_millis(5));
        }
        stop.store(true, Ordering::SeqCst);
        let _ = peer.shutdown(Shutdown::Both);
        feeder.join().expect("feeder thread");
        assert!(!failed.load(Ordering::SeqCst));
        let forwarded = output
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        assert_eq!(
            forwarded, pixels,
            "CHFR metadata must not be forwarded to gst-launch"
        );
    }

    #[test]
    fn tracker_cleans_up_requests_and_sessions() {
        let mut tracker = Tracker::default();
        assert!(tracker.add_session("/s/1"));
        assert!(!tracker.add_session("/s/1"));
        assert!(tracker.add_request("/r/1", "/s/1"));
        assert!(!tracker.add_request("/r/1", "/s/1"));
        assert!(!tracker.add_request("/r/2", "/s/1"));
        assert!(!tracker.add_request("/r/3", "/s/missing"));

        // Finishing the request leaves the session alive and clears the link.
        assert_eq!(tracker.remove_request("/r/1").as_deref(), Some("/s/1"));
        assert!(tracker.remove_request("/r/1").is_none());
        assert!(tracker.sessions.contains("/s/1"));
        assert!(tracker.add_request("/r/2", "/s/1"));

        // Removing the session reports its pending request for cleanup.
        assert_eq!(tracker.remove_session("/s/1").as_deref(), Some("/r/2"));
        assert!(!tracker.sessions.contains("/s/1"));
        assert!(!tracker.requests.contains_key("/r/2"));
        assert!(tracker.session_request.is_empty());
        assert!(tracker.remove_session("/s/1").is_none());
    }
}
