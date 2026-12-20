//! `org.freedesktop.impl.portal.Screenshot` backend.
//!
//! `Screenshot` captures the primary output through DELIMA's compositor
//! capture socket (`delima-capture.sock`) and writes a timestamped PNG under
//! `<Pictures>/Screenshots`. Interactive requests present a lightweight Tupai
//! confirmation dialog with a preview; non-interactive requests return the
//! saved `file://` URI directly.
//!
//! `PickColor` samples the captured frame's centre pixel and presents a Tupai
//! color wheel seeded with that pixel. When no display is available it returns
//! the sampled colour directly (`(ddd)` in `0.0..=1.0`).
//!
//! GTK is initialized lazily on the first interactive request so a headless
//! Settings-only portal process never touches GDK.

use std::cell::RefCell;
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use gtk::gio;
use gtk::gio::prelude::FileExt;
use gtk::glib;
use gtk::glib::prelude::ToVariant;
use gtk::prelude::*;
use tupai::{AccentColor, TupaiColorWheelDialog, TupaiDialog};

use crate::portal::OBJECT_PATH as PORTAL_OBJECT_PATH;
use crate::screencast::{capture_socket_path, parse_stream_ok};

/// Backend interface implemented here.
pub const INTERFACE: &str = "org.freedesktop.impl.portal.Screenshot";
/// Request interface exported for each in-flight call.
pub const REQUEST_INTERFACE: &str = "org.freedesktop.impl.portal.Request";
/// Interface version. Version 3 adds `target` and `AvailableTargets`.
pub const VERSION: u32 = 3;
/// Available screenshot targets bitmask: screen (`1`) only.
pub const AVAILABLE_TARGETS: u32 = 1;
/// Target value for the whole screen.
pub const TARGET_SCREEN: u32 = 1;
/// Target value for a window selected by the user.
pub const TARGET_WINDOW: u32 = 2;
/// Target value for an area selected by the user.
pub const TARGET_AREA: u32 = 4;
/// Target value for the active window.
pub const TARGET_ACTIVE_WINDOW: u32 = 8;
/// Response code: success.
pub const RESPONSE_SUCCESS: u32 = 0;
/// Response code: user cancelled or the request was closed.
pub const RESPONSE_CANCELLED: u32 = 1;
/// Response code: the screenshot could not be produced.
pub const RESPONSE_ERROR: u32 = 2;

/// Binary frame header magic used by the capture socket.
const FRAME_MAGIC: &[u8; 4] = b"CHFR";
/// Header bytes before the RGBA8 payload.
const FRAME_HEADER_LEN: usize = 16;

/// Introspection data for `org.freedesktop.impl.portal.Screenshot`.
pub const XML: &str = r#"<node>
  <interface name="org.freedesktop.impl.portal.Screenshot">
    <method name="Screenshot">
      <arg type="o" name="handle" direction="in"/>
      <arg type="s" name="app_id" direction="in"/>
      <arg type="s" name="parent_window" direction="in"/>
      <arg type="a{sv}" name="options" direction="in"/>
      <arg type="u" name="response" direction="out"/>
      <arg type="a{sv}" name="results" direction="out"/>
    </method>
    <method name="PickColor">
      <arg type="o" name="handle" direction="in"/>
      <arg type="s" name="app_id" direction="in"/>
      <arg type="s" name="parent_window" direction="in"/>
      <arg type="a{sv}" name="options" direction="in"/>
      <arg type="u" name="response" direction="out"/>
      <arg type="a{sv}" name="results" direction="out"/>
    </method>
    <property name="AvailableTargets" type="u" access="read"/>
    <property name="version" type="u" access="read"/>
  </interface>
</node>"#;

/// Introspection data for `org.freedesktop.impl.portal.Request`.
pub const REQUEST_XML: &str = r#"<node>
  <interface name="org.freedesktop.impl.portal.Request">
    <method name="Close"/>
  </interface>
</node>"#;

/// Parsed `Screenshot` options.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScreenshotOptions {
    /// `modal` option; defaults to `true`.
    pub modal: bool,
    /// `interactive` option; defaults to `false`.
    pub interactive: bool,
    /// `target` option; `0` means unspecified.
    pub target: u32,
    /// `permission_store_checked` option; defaults to `false`.
    pub permission_store_checked: bool,
}

impl ScreenshotOptions {
    /// Parses the options vardict without failing on malformed entries.
    #[must_use]
    pub fn parse(options: &HashMap<String, glib::Variant>) -> Self {
        Self {
            modal: options
                .get("modal")
                .and_then(|value| value.get::<bool>())
                .unwrap_or(true),
            interactive: options
                .get("interactive")
                .and_then(|value| value.get::<bool>())
                .unwrap_or(false),
            target: options
                .get("target")
                .and_then(|value| value.get::<u32>())
                .unwrap_or(0),
            permission_store_checked: options
                .get("permission_store_checked")
                .and_then(|value| value.get::<bool>())
                .unwrap_or(false),
        }
    }

    /// Whether this backend supports the requested target.
    #[must_use]
    pub fn accepts_target(&self) -> bool {
        self.target == 0 || self.target == TARGET_SCREEN
    }
}

/// One RGBA8 frame captured from the compositor.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CapturedFrame {
    /// Frame width in physical pixels.
    pub width: u32,
    /// Frame height in physical pixels.
    pub height: u32,
    /// Top-down packed RGBA8 pixels.
    pub pixels: Vec<u8>,
}

impl CapturedFrame {
    /// Validates and wraps an RGBA8 pixel buffer.
    pub fn new(width: u32, height: u32, pixels: Vec<u8>) -> Result<Self, String> {
        if width == 0 || height == 0 {
            return Err("capture has zero dimensions".to_string());
        }
        let expected = (width as usize)
            .checked_mul(height as usize)
            .and_then(|px| px.checked_mul(4))
            .ok_or_else(|| "capture dimensions overflow".to_string())?;
        if pixels.len() < expected {
            return Err(format!(
                "capture is truncated ({} of {expected} bytes)",
                pixels.len()
            ));
        }
        Ok(Self {
            width,
            height,
            pixels,
        })
    }

    /// Reads one pixel as RGB channels.
    #[must_use]
    pub fn pixel_at(&self, x: u32, y: u32) -> Option<(u8, u8, u8)> {
        if x >= self.width || y >= self.height {
            return None;
        }
        let offset = (y as usize)
            .checked_mul(self.width as usize)?
            .checked_add(x as usize)?
            .checked_mul(4)?;
        let pixel = self.pixels.get(offset..offset.checked_add(4)?)?;
        Some((pixel[0], pixel[1], pixel[2]))
    }

    /// Reads the centre pixel as RGB channels.
    #[must_use]
    pub fn center_pixel(&self) -> Option<(u8, u8, u8)> {
        self.pixel_at(self.width / 2, self.height / 2)
    }

    /// Builds a GDK texture from the captured pixels.
    pub fn to_texture(&self) -> Result<gtk::gdk::Texture, String> {
        let width = i32::try_from(self.width)
            .map_err(|_| "capture width is too large for GTK".to_string())?;
        let height = i32::try_from(self.height)
            .map_err(|_| "capture height is too large for GTK".to_string())?;
        let stride = (self.width as usize)
            .checked_mul(4)
            .ok_or_else(|| "capture row stride overflows".to_string())?;
        let length = stride
            .checked_mul(self.height as usize)
            .ok_or_else(|| "capture buffer overflows".to_string())?;
        let pixels = self
            .pixels
            .get(..length)
            .ok_or_else(|| "capture buffer is incomplete".to_string())?
            .to_vec();
        let bytes = glib::Bytes::from_owned(pixels);
        let texture: gtk::gdk::Texture = gtk::gdk::MemoryTexture::new(
            width,
            height,
            gtk::gdk::MemoryFormat::R8g8b8a8,
            &bytes,
            stride,
        )
        .upcast();
        Ok(texture)
    }
}

/// Normalizes 8-bit RGB channels to the portal's `0.0..=1.0` tuple.
#[must_use]
pub fn normalize_rgb(rgb: (u8, u8, u8)) -> (f64, f64, f64) {
    (
        f64::from(rgb.0) / 255.0,
        f64::from(rgb.1) / 255.0,
        f64::from(rgb.2) / 255.0,
    )
}

/// Builds the `PickColor` results vardict carrying `color` `(ddd)`.
#[must_use]
pub fn color_results(rgb: (u8, u8, u8)) -> HashMap<String, glib::Variant> {
    let mut results = HashMap::new();
    results.insert("color".to_string(), normalize_rgb(rgb).to_variant());
    results
}

fn empty_results() -> HashMap<String, glib::Variant> {
    HashMap::new()
}

fn uri_results(path: &Path) -> HashMap<String, glib::Variant> {
    let mut results = HashMap::new();
    let uri = gio::File::for_path(path).uri();
    if !uri.is_empty() {
        results.insert("uri".to_string(), uri.to_string().to_variant());
    }
    results
}

fn read_line_raw(stream: &mut UnixStream, max_len: usize) -> io::Result<String> {
    let mut bytes = Vec::with_capacity(64);
    loop {
        let mut byte = [0u8; 1];
        match stream.read(&mut byte) {
            Ok(0) => break,
            Ok(_) => {
                if byte[0] == b'\n' {
                    break;
                }
                if bytes.len() >= max_len {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "capture response line is too long",
                    ));
                }
                if byte[0] != b'\r' {
                    bytes.push(byte[0]);
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    if bytes.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "capture socket closed before replying",
        ));
    }
    String::from_utf8(bytes)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "capture response is not UTF-8"))
}

/// Captures one frame of the primary output from the compositor socket.
pub fn capture_primary_frame(
    socket_path: &Path,
    include_cursor: bool,
) -> Result<CapturedFrame, String> {
    let mut stream = UnixStream::connect(socket_path)
        .map_err(|error| format!("connect {}: {error}", socket_path.display()))?;
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .map_err(|error| format!("set capture write timeout: {error}"))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .map_err(|error| format!("set capture read timeout: {error}"))?;
    let command = format!(
        "STREAM output=primary region=full cursor={} fps=1\n",
        u8::from(include_cursor)
    );
    stream
        .write_all(command.as_bytes())
        .and_then(|()| stream.flush())
        .map_err(|error| format!("send STREAM request: {error}"))?;
    let line = read_line_raw(&mut stream, 256)
        .map_err(|error| format!("read STREAM response: {error}"))?;
    let stream_ok = parse_stream_ok(&line)
        .ok_or_else(|| format!("unexpected STREAM response: {}", line.trim()))?;
    let mut header = [0u8; FRAME_HEADER_LEN];
    stream
        .read_exact(&mut header)
        .map_err(|error| format!("read capture frame header: {error}"))?;
    if &header[..4] != FRAME_MAGIC {
        return Err("capture frame header has bad magic".to_string());
    }
    let width = u32::from_le_bytes([header[4], header[5], header[6], header[7]]);
    let height = u32::from_le_bytes([header[8], header[9], header[10], header[11]]);
    if width != stream_ok.width || height != stream_ok.height {
        return Err(format!(
            "capture frame dimensions {width}x{height} do not match {}x{}",
            stream_ok.width, stream_ok.height
        ));
    }
    let length = stream_ok
        .frame_bytes()
        .ok_or_else(|| "capture frame dimensions overflow".to_string())?;
    let mut pixels = vec![0u8; length];
    stream
        .read_exact(&mut pixels)
        .map_err(|error| format!("read capture frame pixels: {error}"))?;
    CapturedFrame::new(width, height, pixels)
}

/// Resolves `<Pictures>/Screenshots`, falling back to `$HOME/Pictures`.
#[must_use]
pub fn screenshot_dir_from(pictures: Option<PathBuf>, home: Option<PathBuf>) -> PathBuf {
    let base = pictures
        .filter(|path| !path.as_os_str().is_empty())
        .or_else(|| {
            home.filter(|path| !path.as_os_str().is_empty())
                .map(|path| path.join("Pictures"))
        })
        .unwrap_or_else(|| PathBuf::from("Pictures"));
    base.join("Screenshots")
}

/// Default screenshot output directory on this system.
#[must_use]
pub fn screenshot_dir() -> PathBuf {
    let pictures = glib::user_special_dir(glib::UserDirectory::Pictures);
    let home = std::env::var_os("HOME").map(PathBuf::from);
    screenshot_dir_from(pictures, home)
}

/// Formats `Screenshot_YYYY-MM-DD_HH-MM-SS.png` for the current local time.
#[must_use]
pub fn screenshot_filename_now() -> String {
    let format = |year: i32, month: i32, day: i32, hour: i32, minute: i32, second: i32| {
        format!("Screenshot_{year:04}-{month:02}-{day:02}_{hour:02}-{minute:02}-{second:02}.png")
    };
    if let Ok(now) = glib::DateTime::now_local() {
        return format(
            now.year(),
            now.month(),
            now.day_of_month(),
            now.hour(),
            now.minute(),
            now.second(),
        );
    }
    if let Ok(now) = glib::DateTime::now_utc() {
        return format(
            now.year(),
            now.month(),
            now.day_of_month(),
            now.hour(),
            now.minute(),
            now.second(),
        );
    }
    "Screenshot.png".to_string()
}

/// Writes `texture` as a uniquely named PNG under `dir`.
pub fn save_texture_to_dir(texture: &gtk::gdk::Texture, dir: &Path) -> Result<PathBuf, String> {
    std::fs::create_dir_all(dir)
        .map_err(|error| format!("could not create {}: {error}", dir.display()))?;
    let base = screenshot_filename_now();
    let stem = base.strip_suffix(".png").unwrap_or(&base);
    for suffix in 0..1000u32 {
        let name = if suffix == 0 {
            base.clone()
        } else {
            format!("{stem}-{suffix}.png")
        };
        let path = dir.join(name);
        if path.exists() {
            continue;
        }
        texture
            .save_to_png(&path)
            .map_err(|error| format!("could not save {}: {error}", path.display()))?;
        return Ok(path);
    }
    Err("could not allocate a unique screenshot filename".to_string())
}

// --------------------------------------------------------------- lifecycle

struct RequestState {
    invocation: Option<gio::DBusMethodInvocation>,
    registration: gio::RegistrationId,
    dialog: Option<TupaiDialog>,
}

struct Inner {
    requests: HashMap<String, RequestState>,
    theme: Option<tupai::ThemeManager>,
}

#[derive(Clone)]
struct Shared {
    inner: Rc<RefCell<Inner>>,
    connection: gio::DBusConnection,
    request_interface: gio::DBusInterfaceInfo,
    capture_socket: PathBuf,
    output_dir: PathBuf,
}

/// The exported `org.freedesktop.impl.portal.Screenshot` object.
pub struct ScreenshotService {
    connection: gio::DBusConnection,
    shared: Shared,
    _node: gio::DBusNodeInfo,
    _request_node: gio::DBusNodeInfo,
    registration: Option<gio::RegistrationId>,
}

impl ScreenshotService {
    /// Registers the Screenshot interface with default capture/output paths.
    pub fn register(connection: &gio::DBusConnection) -> Result<Self, glib::Error> {
        Self::register_with_paths(connection, capture_socket_path(), screenshot_dir())
    }

    /// Registers the Screenshot interface with explicit capture socket and
    /// output directory (used by isolated tests).
    pub fn register_with_paths(
        connection: &gio::DBusConnection,
        capture_socket: PathBuf,
        output_dir: PathBuf,
    ) -> Result<Self, glib::Error> {
        let node = gio::DBusNodeInfo::for_xml(XML)?;
        let interface = node
            .lookup_interface(INTERFACE)
            .expect("Screenshot XML declares its own interface");
        let request_node = gio::DBusNodeInfo::for_xml(REQUEST_XML)?;
        let request_interface = request_node
            .lookup_interface(REQUEST_INTERFACE)
            .expect("Request XML declares its own interface");
        let shared = Shared {
            inner: Rc::new(RefCell::new(Inner {
                requests: HashMap::new(),
                theme: None,
            })),
            connection: connection.clone(),
            request_interface,
            capture_socket,
            output_dir,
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
                "AvailableTargets" => AVAILABLE_TARGETS.to_variant(),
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

    /// Number of pending requests (for tests and diagnostics).
    #[must_use]
    pub fn request_count(&self) -> usize {
        self.shared.inner.borrow().requests.len()
    }

    /// Cancels every pending request and closes any open dialog.
    pub fn shutdown(&self) {
        self.shared.shutdown_all();
    }
}

impl Drop for ScreenshotService {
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
            "Screenshot" => self.screenshot(&parameters, invocation),
            "PickColor" => self.pick_color(&parameters, invocation),
            other => invocation.return_dbus_error(
                "org.freedesktop.DBus.Error.UnknownMethod",
                &format!("{other} is not implemented"),
            ),
        }
    }

    fn begin_request(
        &self,
        parameters: &glib::Variant,
        invocation: gio::DBusMethodInvocation,
    ) -> Option<(String, String, HashMap<String, glib::Variant>)> {
        let handle = parameters
            .child_value(0)
            .get::<String>()
            .unwrap_or_default();
        let app_id = parameters
            .child_value(1)
            .get::<String>()
            .unwrap_or_default();
        let _parent_window = parameters.child_value(2).get::<String>();
        let options = parameters
            .child_value(3)
            .get::<HashMap<String, glib::Variant>>()
            .unwrap_or_default();
        if !glib::Variant::is_object_path(&handle)
            || self.inner.borrow().requests.contains_key(&handle)
        {
            invocation.return_value(Some(&(RESPONSE_ERROR, empty_results()).to_variant()));
            return None;
        }
        let registration = match self.register_request_object(&handle) {
            Ok(registration) => registration,
            Err(error) => {
                invocation.return_dbus_error(
                    "org.freedesktop.portal.Error.Failed",
                    &format!("could not export request: {error}"),
                );
                return None;
            }
        };
        self.inner.borrow_mut().requests.insert(
            handle.clone(),
            RequestState {
                invocation: Some(invocation),
                registration,
                dialog: None,
            },
        );
        Some((handle, app_id, options))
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

    fn screenshot(&self, parameters: &glib::Variant, invocation: gio::DBusMethodInvocation) {
        let Some((request_path, app_id, options)) = self.begin_request(parameters, invocation)
        else {
            return;
        };
        let parsed = ScreenshotOptions::parse(&options);
        if !parsed.accepts_target() {
            self.finish_request(&request_path, RESPONSE_ERROR, empty_results(), false);
            return;
        }
        match capture_primary_frame(&self.capture_socket, true) {
            Err(error) => {
                eprintln!("xdg-desktop-portal-delima: screenshot capture failed: {error}");
                self.finish_request(&request_path, RESPONSE_ERROR, empty_results(), false);
            }
            Ok(frame) if parsed.interactive => {
                self.present_screenshot_dialog(&request_path, &app_id, &parsed, frame);
            }
            Ok(frame) => match self.save_captured_frame(&frame) {
                Ok(path) => {
                    let results = uri_results(&path);
                    self.finish_request(&request_path, RESPONSE_SUCCESS, results, false);
                }
                Err(error) => {
                    eprintln!("xdg-desktop-portal-delima: screenshot save failed: {error}");
                    self.finish_request(&request_path, RESPONSE_ERROR, empty_results(), false);
                }
            },
        }
    }

    fn save_captured_frame(&self, frame: &CapturedFrame) -> Result<PathBuf, String> {
        let texture = frame.to_texture()?;
        save_texture_to_dir(&texture, &self.output_dir)
    }

    fn present_screenshot_dialog(
        &self,
        request_path: &str,
        app_id: &str,
        options: &ScreenshotOptions,
        frame: CapturedFrame,
    ) {
        if !self.ensure_gtk() {
            self.finish_request(request_path, RESPONSE_ERROR, empty_results(), false);
            return;
        }
        let texture = match frame.to_texture() {
            Ok(texture) => texture,
            Err(error) => {
                eprintln!("xdg-desktop-portal-delima: screenshot preview failed: {error}");
                self.finish_request(request_path, RESPONSE_ERROR, empty_results(), false);
                return;
            }
        };
        let dialog = TupaiDialog::new(None::<&gtk::Window>, "Take Screenshot", 640, 460);
        dialog.window().set_modal(options.modal);
        dialog.set_min_size(360, 260);

        let content = gtk::Box::new(gtk::Orientation::Vertical, 10);
        content.set_margin_top(12);
        content.set_margin_bottom(12);
        content.set_margin_start(12);
        content.set_margin_end(12);
        if !app_id.is_empty() {
            let label = gtk::Label::new(Some(&format!("Requested by {app_id}")));
            label.add_css_class("tupai-caption");
            label.set_halign(gtk::Align::Start);
            label.set_wrap(true);
            content.append(&label);
        }
        let picture = gtk::Picture::for_paintable(&texture);
        picture.set_content_fit(gtk::ContentFit::Contain);
        picture.set_hexpand(true);
        picture.set_vexpand(true);
        picture.set_can_shrink(true);
        content.append(&picture);
        dialog.content().append(&content);

        let cancel = gtk::Button::with_label("Cancel");
        cancel.add_css_class("tupai-secondary");
        let capture = gtk::Button::with_label("Capture");
        capture.add_css_class("tupai-primary");
        dialog.add_action(&cancel);
        dialog.add_action(&capture);

        let cancel_callback = self.clone();
        let cancel_path = request_path.to_string();
        cancel.connect_clicked(move |_| {
            cancel_callback.finish_request(&cancel_path, RESPONSE_CANCELLED, empty_results(), true);
        });
        let capture_callback = self.clone();
        let capture_path = request_path.to_string();
        capture.connect_clicked(move |_| {
            let texture = texture.clone();
            match save_texture_to_dir(&texture, &capture_callback.output_dir) {
                Ok(path) => {
                    let results = uri_results(&path);
                    capture_callback.finish_request(&capture_path, RESPONSE_SUCCESS, results, true);
                }
                Err(error) => {
                    eprintln!("xdg-desktop-portal-delima: screenshot save failed: {error}");
                    capture_callback.finish_request(
                        &capture_path,
                        RESPONSE_ERROR,
                        empty_results(),
                        true,
                    );
                }
            }
        });
        let close_callback = self.clone();
        let close_path = request_path.to_string();
        dialog.window().connect_close_request(move |_| {
            close_callback.finish_request(&close_path, RESPONSE_CANCELLED, empty_results(), false);
            glib::Propagation::Proceed
        });
        let key_callback = self.clone();
        let key_path = request_path.to_string();
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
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

    fn pick_color(&self, parameters: &glib::Variant, invocation: gio::DBusMethodInvocation) {
        let Some((request_path, app_id, options)) = self.begin_request(parameters, invocation)
        else {
            return;
        };
        let modal = options
            .get("modal")
            .and_then(|value| value.get::<bool>())
            .unwrap_or(true);
        let force_sample = options
            .get("interactive")
            .and_then(|value| value.get::<bool>())
            .is_some_and(|interactive| !interactive);
        let captured = capture_primary_frame(&self.capture_socket, true);
        let sampled = match &captured {
            Ok(frame) => frame.center_pixel(),
            Err(error) => {
                eprintln!("xdg-desktop-portal-delima: colour sample capture failed: {error}");
                None
            }
        };
        if force_sample || !self.ensure_gtk() {
            match sampled {
                Some(rgb) => {
                    self.finish_request(&request_path, RESPONSE_SUCCESS, color_results(rgb), false);
                }
                None => {
                    self.finish_request(&request_path, RESPONSE_ERROR, empty_results(), false);
                }
            }
            return;
        }
        let initial = match sampled {
            Some(rgb) => AccentColor::from_rgb(rgb.0, rgb.1, rgb.2),
            None => tupai::load_appearance(&tupai::appearance_path()).accent,
        };
        let picker = TupaiColorWheelDialog::new(None::<&gtk::Window>, initial);
        picker.dialog().set_title("Pick a Color");
        picker.dialog().window().set_modal(modal);
        if !app_id.is_empty() {
            picker
                .dialog()
                .set_title(&format!("Pick a Color — {app_id}"));
        }

        let applied_callback = self.clone();
        let applied_path = request_path.to_string();
        picker.connect_applied(move |color| {
            let rgb = (color.r, color.g, color.b);
            applied_callback.finish_request(
                &applied_path,
                RESPONSE_SUCCESS,
                color_results(rgb),
                false,
            );
        });
        let close_callback = self.clone();
        let close_path = request_path.to_string();
        picker.dialog().window().connect_close_request(move |_| {
            close_callback.finish_request(&close_path, RESPONSE_CANCELLED, empty_results(), false);
            glib::Propagation::Proceed
        });
        let key_callback = self.clone();
        let key_path = request_path.to_string();
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        keys.connect_key_pressed(move |_controller, key, _code, _state| {
            if key == gtk::gdk::Key::Escape {
                key_callback.finish_request(&key_path, RESPONSE_CANCELLED, empty_results(), true);
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        picker.dialog().window().add_controller(keys);

        let stored = {
            let mut inner = self.inner.borrow_mut();
            if let Some(request) = inner.requests.get_mut(&request_path) {
                request.dialog = Some(picker.dialog().clone());
                true
            } else {
                false
            }
        };
        if stored {
            picker.present();
        } else {
            picker.dialog().close();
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
        if close_ui && let Some(dialog) = &request.dialog {
            dialog.close();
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_parse_and_validate_targets() {
        let mut options = HashMap::new();
        options.insert("modal".to_string(), false.to_variant());
        options.insert("interactive".to_string(), true.to_variant());
        options.insert("target".to_string(), TARGET_SCREEN.to_variant());
        options.insert("permission_store_checked".to_string(), true.to_variant());
        let parsed = ScreenshotOptions::parse(&options);
        assert!(!parsed.modal);
        assert!(parsed.interactive);
        assert_eq!(parsed.target, TARGET_SCREEN);
        assert!(parsed.permission_store_checked);
        assert!(parsed.accepts_target());

        let default = ScreenshotOptions::parse(&HashMap::new());
        assert!(default.modal);
        assert!(!default.interactive);
        assert_eq!(default.target, 0);
        assert!(default.accepts_target());

        let mut unsupported = options;
        unsupported.insert("target".to_string(), TARGET_AREA.to_variant());
        assert!(!ScreenshotOptions::parse(&unsupported).accepts_target());
        unsupported.insert("target".to_string(), TARGET_ACTIVE_WINDOW.to_variant());
        assert!(!ScreenshotOptions::parse(&unsupported).accepts_target());
    }

    #[test]
    fn pixel_sampling_and_normalization() {
        let frame = CapturedFrame::new(
            2,
            2,
            vec![
                10, 20, 30, 255, 40, 50, 60, 255, 70, 80, 90, 255, 100, 110, 120, 255,
            ],
        )
        .expect("frame");
        assert_eq!(frame.pixel_at(0, 0), Some((10, 20, 30)));
        assert_eq!(frame.pixel_at(1, 1), Some((100, 110, 120)));
        assert_eq!(frame.pixel_at(2, 0), None);
        assert_eq!(frame.center_pixel(), Some((100, 110, 120)));

        let (r, g, b) = normalize_rgb((255, 128, 0));
        assert!((r - 1.0).abs() < f64::EPSILON);
        assert!((g - 128.0 / 255.0).abs() < f64::EPSILON);
        assert!((b - 0.0).abs() < f64::EPSILON);
        assert!((0.0..=1.0).contains(&r));

        let results = color_results((255, 0, 128));
        let color = results.get("color").expect("color result");
        assert_eq!(color.type_().as_str(), "(ddd)");
        let decoded = color.get::<(f64, f64, f64)>().expect("tuple");
        assert!((decoded.0 - 1.0).abs() < f64::EPSILON);
        assert!((decoded.1).abs() < f64::EPSILON);
        assert!((decoded.2 - 128.0 / 255.0).abs() < f64::EPSILON);
    }

    #[test]
    fn invalid_frame_buffers_are_rejected() {
        assert!(CapturedFrame::new(0, 1, Vec::new()).is_err());
        assert!(CapturedFrame::new(2, 2, vec![0; 4]).is_err());
        assert!(CapturedFrame::new(2, 2, vec![0; 16]).is_ok());
    }

    #[test]
    fn screenshot_directory_follows_pictures_or_home() {
        assert_eq!(
            screenshot_dir_from(Some(PathBuf::from("/tmp/pics")), None),
            PathBuf::from("/tmp/pics/Screenshots")
        );
        assert_eq!(
            screenshot_dir_from(None, Some(PathBuf::from("/home/u"))),
            PathBuf::from("/home/u/Pictures/Screenshots")
        );
        assert_eq!(
            screenshot_dir_from(Some(PathBuf::from("")), Some(PathBuf::from("/home/u"))),
            PathBuf::from("/home/u/Pictures/Screenshots")
        );
    }
}
