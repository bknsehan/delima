//! `org.freedesktop.impl.portal.Wallpaper` backend.
//!
//! `SetWallpaperURI` validates that the caller passed a local `file://` URI
//! pointing at an existing image file, updates `appearance.wallpaper` in the
//! shared `appearance.conf` atomically via [`tupai::save_appearance`], and
//! optionally shows a Tupai preview confirmation dialog when `show-preview` is
//! requested.
//!
//! GTK is initialized lazily only for the preview path, so headless calls set
//! the wallpaper without touching GDK.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use gtk::gio;
use gtk::gio::prelude::FileExt;
use gtk::glib;
use gtk::glib::prelude::ToVariant;
use gtk::prelude::*;
use tupai::TupaiDialog;

use crate::portal::OBJECT_PATH as PORTAL_OBJECT_PATH;

/// Backend interface implemented here.
pub const INTERFACE: &str = "org.freedesktop.impl.portal.Wallpaper";
/// Request interface exported while a preview dialog waits for confirmation.
pub const REQUEST_INTERFACE: &str = "org.freedesktop.impl.portal.Request";
/// Response code: wallpaper updated (or preview confirmed).
pub const RESPONSE_SUCCESS: u32 = 0;
/// Response code: user cancelled or the request was closed.
pub const RESPONSE_CANCELLED: u32 = 1;
/// Response code: invalid URI or failure applying the wallpaper.
pub const RESPONSE_ERROR: u32 = 2;

/// Introspection data for `org.freedesktop.impl.portal.Wallpaper`.
pub const XML: &str = r#"<node>
  <interface name="org.freedesktop.impl.portal.Wallpaper">
    <method name="SetWallpaperURI">
      <arg type="o" name="handle" direction="in"/>
      <arg type="s" name="app_id" direction="in"/>
      <arg type="s" name="parent_window" direction="in"/>
      <arg type="s" name="uri" direction="in"/>
      <arg type="a{sv}" name="options" direction="in"/>
      <arg type="u" name="response" direction="out"/>
    </method>
  </interface>
</node>"#;

/// Introspection data for `org.freedesktop.impl.portal.Request`.
pub const REQUEST_XML: &str = r#"<node>
  <interface name="org.freedesktop.impl.portal.Request">
    <method name="Close"/>
  </interface>
</node>"#;

/// Parsed `SetWallpaperURI` options.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WallpaperOptions {
    /// `show-preview` option; defaults to `false`.
    pub show_preview: bool,
    /// `set-on` option: `background`, `lockscreen` or `both`.
    pub set_on: String,
}

impl WallpaperOptions {
    /// Parses the options vardict without failing on malformed entries.
    #[must_use]
    pub fn parse(options: &HashMap<String, glib::Variant>) -> Self {
        let show_preview = options
            .get("show-preview")
            .and_then(|value| value.get::<bool>())
            .unwrap_or(false);
        let set_on = options
            .get("set-on")
            .and_then(|value| value.get::<String>())
            .unwrap_or_else(|| "background".to_string());
        Self {
            show_preview,
            set_on,
        }
    }
}

fn has_image_extension(path: &Path) -> bool {
    let extension = path
        .extension()
        .and_then(OsStr::to_str)
        .map(str::to_ascii_lowercase);
    matches!(
        extension.as_deref(),
        Some(
            "png"
                | "jpg"
                | "jpeg"
                | "webp"
                | "gif"
                | "bmp"
                | "tif"
                | "tiff"
                | "svg"
                | "avif"
                | "heic"
                | "qoi"
                | "ico"
                | "ppm"
                | "pgm"
                | "pnm"
        )
    )
}

fn looks_like_image(path: &Path) -> bool {
    if has_image_extension(path) {
        return true;
    }
    let Ok(bytes) = std::fs::read(path) else {
        return false;
    };
    bytes.starts_with(b"\x89PNG\r\n\x1a\n")
        || bytes.starts_with(&[0xff, 0xd8, 0xff])
        || bytes.starts_with(b"GIF87a")
        || bytes.starts_with(b"GIF89a")
        || (bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP"))
        || bytes.starts_with(b"BM")
        || bytes.starts_with(b"II*\0")
        || bytes.starts_with(b"MM\0*")
        || bytes.starts_with(b"qoif")
        || (bytes.get(4..8) == Some(b"ftyp"))
        || std::str::from_utf8(&bytes[..bytes.len().min(512)])
            .is_ok_and(|head| head.to_ascii_lowercase().contains("<svg"))
}

/// Validates a local `file://` image URI and returns its canonical path.
///
/// Rejects non-`file` schemes, remote hosts, relative paths, directories,
/// missing files and files that do not look like images.
pub fn resolve_wallpaper_uri(uri: &str) -> Result<PathBuf, String> {
    let uri = uri.trim();
    if uri.is_empty() {
        return Err("wallpaper URI is empty".to_string());
    }
    let file = gio::File::for_uri(uri);
    if file.uri_scheme().as_deref() != Some("file") {
        return Err("wallpaper URI must use the file scheme".to_string());
    }
    let path = file
        .path()
        .ok_or_else(|| "wallpaper URI is not a local file path".to_string())?;
    if !path.is_absolute() {
        return Err("wallpaper path must be absolute".to_string());
    }
    let metadata = std::fs::metadata(&path)
        .map_err(|error| format!("wallpaper path {}: {error}", path.display()))?;
    if !metadata.is_file() {
        return Err(format!(
            "wallpaper path {} is not a regular file",
            path.display()
        ));
    }
    if !looks_like_image(&path) {
        return Err(format!("wallpaper path {} is not an image", path.display()));
    }
    std::fs::canonicalize(&path).map_err(|error| {
        format!(
            "could not resolve wallpaper path {}: {error}",
            path.display()
        )
    })
}

/// Updates `appearance.wallpaper` atomically in the appearance file.
pub fn apply_wallpaper(appearance_path: &Path, image_path: &Path) -> std::io::Result<()> {
    let mut appearance = tupai::load_appearance(appearance_path);
    appearance.wallpaper = Some(image_path.to_path_buf());
    tupai::save_appearance(appearance_path, appearance)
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
    appearance_path: PathBuf,
}

/// The exported `org.freedesktop.impl.portal.Wallpaper` object.
pub struct WallpaperService {
    connection: gio::DBusConnection,
    shared: Shared,
    _node: gio::DBusNodeInfo,
    _request_node: gio::DBusNodeInfo,
    registration: Option<gio::RegistrationId>,
}

impl WallpaperService {
    /// Registers the Wallpaper interface using the shared appearance file.
    pub fn register(connection: &gio::DBusConnection) -> Result<Self, glib::Error> {
        Self::register_with_appearance_path(connection, tupai::appearance_path())
    }

    /// Registers the Wallpaper interface against an explicit appearance path
    /// (used by isolated tests).
    pub fn register_with_appearance_path(
        connection: &gio::DBusConnection,
        appearance_path: PathBuf,
    ) -> Result<Self, glib::Error> {
        let node = gio::DBusNodeInfo::for_xml(XML)?;
        let interface = node
            .lookup_interface(INTERFACE)
            .expect("Wallpaper XML declares its own interface");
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
            appearance_path,
        };
        let callback = shared.clone();
        let registration = connection
            .register_object(PORTAL_OBJECT_PATH, &interface)
            .method_call(
                move |_connection, _sender, _path, _interface, method, parameters, invocation| {
                    callback.dispatch(method, parameters, invocation);
                },
            )
            .build()?;
        Ok(Self {
            connection: connection.clone(),
            shared,
            _node: node,
            _request_node: request_node,
            registration: Some(registration),
        })
    }

    /// Number of pending preview requests (for tests and diagnostics).
    #[must_use]
    pub fn request_count(&self) -> usize {
        self.shared.inner.borrow().requests.len()
    }

    /// Cancels every pending preview request.
    pub fn shutdown(&self) {
        self.shared.shutdown_all();
    }
}

impl Drop for WallpaperService {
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
            "SetWallpaperURI" => self.set_wallpaper(&parameters, invocation),
            other => invocation.return_dbus_error(
                "org.freedesktop.DBus.Error.UnknownMethod",
                &format!("{other} is not implemented"),
            ),
        }
    }

    fn reply(&self, invocation: gio::DBusMethodInvocation, response: u32) {
        invocation.return_value(Some(&(response,).to_variant()));
    }

    fn set_wallpaper(&self, parameters: &glib::Variant, invocation: gio::DBusMethodInvocation) {
        let handle = parameters
            .child_value(0)
            .get::<String>()
            .unwrap_or_default();
        let app_id = parameters
            .child_value(1)
            .get::<String>()
            .unwrap_or_default();
        let _parent_window = parameters.child_value(2).get::<String>();
        let uri = parameters
            .child_value(3)
            .get::<String>()
            .unwrap_or_default();
        let options = parameters
            .child_value(4)
            .get::<HashMap<String, glib::Variant>>()
            .unwrap_or_default();
        if !glib::Variant::is_object_path(&handle) {
            self.reply(invocation, RESPONSE_ERROR);
            return;
        }
        let path = match resolve_wallpaper_uri(&uri) {
            Ok(path) => path,
            Err(error) => {
                eprintln!("xdg-desktop-portal-delima: wallpaper rejected: {error}");
                self.reply(invocation, RESPONSE_ERROR);
                return;
            }
        };
        let parsed = WallpaperOptions::parse(&options);
        if !parsed.show_preview {
            match apply_wallpaper(&self.appearance_path, &path) {
                Ok(()) => self.reply(invocation, RESPONSE_SUCCESS),
                Err(error) => {
                    eprintln!("xdg-desktop-portal-delima: wallpaper save failed: {error}");
                    self.reply(invocation, RESPONSE_ERROR);
                }
            }
            return;
        }
        if self.inner.borrow().requests.contains_key(&handle) {
            self.reply(invocation, RESPONSE_ERROR);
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
        self.inner.borrow_mut().requests.insert(
            handle.clone(),
            RequestState {
                invocation: Some(invocation),
                registration,
                dialog: None,
            },
        );
        self.present_preview(&handle, &app_id, &path);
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

    fn present_preview(&self, request_path: &str, app_id: &str, path: &Path) {
        if !self.ensure_gtk() {
            self.finish_request(request_path, RESPONSE_ERROR, false);
            return;
        }
        let dialog = TupaiDialog::new(None::<&gtk::Window>, "Set Wallpaper", 560, 420);
        dialog.window().set_modal(true);
        dialog.set_min_size(340, 260);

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
        let picture = gtk::Picture::for_filename(path);
        picture.set_content_fit(gtk::ContentFit::Contain);
        picture.set_hexpand(true);
        picture.set_vexpand(true);
        picture.set_can_shrink(true);
        content.append(&picture);
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        let caption = gtk::Label::new(Some(&name));
        caption.add_css_class("tupai-caption");
        caption.set_halign(gtk::Align::Center);
        caption.set_wrap(true);
        content.append(&caption);
        dialog.content().append(&content);

        let cancel = gtk::Button::with_label("Cancel");
        cancel.add_css_class("tupai-secondary");
        let apply = gtk::Button::with_label("Set Wallpaper");
        apply.add_css_class("tupai-primary");
        dialog.add_action(&cancel);
        dialog.add_action(&apply);

        let cancel_callback = self.clone();
        let cancel_path = request_path.to_string();
        cancel.connect_clicked(move |_| {
            cancel_callback.finish_request(&cancel_path, RESPONSE_CANCELLED, true);
        });
        let apply_callback = self.clone();
        let apply_path = request_path.to_string();
        let apply_image = path.to_path_buf();
        apply.connect_clicked(move |_| {
            match apply_wallpaper(&apply_callback.appearance_path, &apply_image) {
                Ok(()) => {
                    apply_callback.finish_request(&apply_path, RESPONSE_SUCCESS, true);
                }
                Err(error) => {
                    eprintln!("xdg-desktop-portal-delima: wallpaper save failed: {error}");
                    apply_callback.finish_request(&apply_path, RESPONSE_ERROR, true);
                }
            }
        });
        let close_callback = self.clone();
        let close_path = request_path.to_string();
        dialog.window().connect_close_request(move |_| {
            close_callback.finish_request(&close_path, RESPONSE_CANCELLED, false);
            glib::Propagation::Proceed
        });
        let key_callback = self.clone();
        let key_path = request_path.to_string();
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        keys.connect_key_pressed(move |_controller, key, _code, _state| {
            if key == gtk::gdk::Key::Escape {
                key_callback.finish_request(&key_path, RESPONSE_CANCELLED, true);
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

    fn close_request(&self, request_path: &str) {
        self.finish_request(request_path, RESPONSE_CANCELLED, true);
    }

    fn finish_request(&self, request_path: &str, response: u32, close_ui: bool) {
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
            self.reply(invocation, response);
        }
    }

    fn shutdown_all(&self) {
        let requests: Vec<String> = self.inner.borrow().requests.keys().cloned().collect();
        for request in requests {
            self.finish_request(&request, RESPONSE_CANCELLED, true);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temporary_path(name: &str) -> PathBuf {
        static SERIAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        std::env::temp_dir().join(format!(
            "delima-wallpaper-test-{}-{name}-{}",
            std::process::id(),
            SERIAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ))
    }

    #[test]
    fn options_parse_preview_and_set_on() {
        let mut options = HashMap::new();
        options.insert("show-preview".to_string(), true.to_variant());
        options.insert("set-on".to_string(), "both".to_variant());
        let parsed = WallpaperOptions::parse(&options);
        assert!(parsed.show_preview);
        assert_eq!(parsed.set_on, "both");

        let defaults = WallpaperOptions::parse(&HashMap::new());
        assert!(!defaults.show_preview);
        assert_eq!(defaults.set_on, "background");
    }

    #[test]
    fn uri_validation_accepts_only_local_images() {
        let image = temporary_path("valid.png");
        std::fs::write(&image, b"\x89PNG\r\n\x1a\n").expect("write image");
        let uri = gio::File::for_path(&image).uri().to_string();
        let resolved = resolve_wallpaper_uri(&uri).expect("valid file uri");
        assert_eq!(resolved, std::fs::canonicalize(&image).expect("canonical"));

        assert!(resolve_wallpaper_uri("https://example.invalid/a.png").is_err());
        assert!(resolve_wallpaper_uri("").is_err());
        assert!(resolve_wallpaper_uri("file://remote-host/tmp/a.png").is_err());
        assert!(
            resolve_wallpaper_uri(&format!(
                "file://{}",
                temporary_path("missing.png").display()
            ))
            .is_err()
        );

        let text = temporary_path("not-image.txt");
        std::fs::write(&text, b"plain text").expect("write text");
        let text_uri = gio::File::for_path(&text).uri().to_string();
        assert!(resolve_wallpaper_uri(&text_uri).is_err());

        let _ = std::fs::remove_file(&image);
        let _ = std::fs::remove_file(&text);
    }

    #[test]
    fn apply_wallpaper_preserves_other_appearance_fields() {
        let appearance_path = temporary_path("appearance.conf");
        let image = temporary_path("wall.png");
        std::fs::write(&image, b"\x89PNG\r\n\x1a\n").expect("write image");
        let initial = tupai::Appearance {
            accent: tupai::AccentColor::VIOLET,
            color_scheme: tupai::ColorScheme::Light,
            ..tupai::Appearance::default()
        };
        tupai::save_appearance(&appearance_path, initial.clone()).expect("seed appearance");

        apply_wallpaper(&appearance_path, &image).expect("apply wallpaper");
        let updated = tupai::load_appearance(&appearance_path);
        assert_eq!(updated.wallpaper.as_deref(), Some(image.as_path()));
        assert_eq!(updated.accent, initial.accent);
        assert_eq!(updated.color_scheme, initial.color_scheme);

        let _ = std::fs::remove_file(&appearance_path);
        let _ = std::fs::remove_file(&image);
    }
}
