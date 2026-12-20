//! `org.freedesktop.impl.portal.DynamicLauncher` backend.
//!
//! `PrepareInstall` decodes the serialized `GIcon` (`(sv)` produced by
//! `GIcon::serialize()`), previews it beside an optional editable name entry
//! and the launcher type/target, and returns the final name, icon variant and
//! a fresh install token on confirmation. `RequestInstallToken` mints a token
//! without showing any UI. `SupportedLauncherTypes` advertises both
//! applications and web apps (`1 | 2`).

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::Path;
use std::rc::Rc;

use gtk::gio;
use gtk::glib;
use gtk::glib::prelude::ToVariant;
use gtk::prelude::*;
use tupai::TupaiDialog;

use crate::portal::OBJECT_PATH as PORTAL_OBJECT_PATH;

/// Backend interface implemented here.
pub const INTERFACE: &str = "org.freedesktop.impl.portal.DynamicLauncher";
/// Request interface exported while the install dialog is open.
pub const REQUEST_INTERFACE: &str = "org.freedesktop.impl.portal.Request";

/// Response code: the user confirmed the installation.
pub const RESPONSE_SUCCESS: u32 = 0;
/// Response code: the user cancelled or the request was closed.
pub const RESPONSE_CANCELLED: u32 = 1;
/// Response code: the dialog could not be presented.
pub const RESPONSE_ERROR: u32 = 2;

/// Launcher type flag: native application.
pub const LAUNCHER_TYPE_APPLICATION: u32 = 1;
/// Launcher type flag: web application.
pub const LAUNCHER_TYPE_WEBAPP: u32 = 2;
/// `SupportedLauncherTypes` property value: applications and web apps.
pub const SUPPORTED_LAUNCHER_TYPES: u32 = LAUNCHER_TYPE_APPLICATION | LAUNCHER_TYPE_WEBAPP;

/// Introspection data for `org.freedesktop.impl.portal.DynamicLauncher`.
pub const XML: &str = r#"<node>
  <interface name="org.freedesktop.impl.portal.DynamicLauncher">
    <method name="PrepareInstall">
      <arg type="o" name="handle" direction="in"/>
      <arg type="s" name="app_id" direction="in"/>
      <arg type="s" name="parent_window" direction="in"/>
      <arg type="s" name="name" direction="in"/>
      <arg type="v" name="icon" direction="in"/>
      <arg type="a{sv}" name="options" direction="in"/>
      <arg type="u" name="response" direction="out"/>
      <arg type="a{sv}" name="results" direction="out"/>
    </method>
    <method name="RequestInstallToken">
      <arg type="s" name="name" direction="in"/>
      <arg type="v" name="icon" direction="in"/>
      <arg type="a{sv}" name="options" direction="in"/>
      <arg type="s" name="token" direction="out"/>
    </method>
    <property name="SupportedLauncherTypes" type="u" access="read"/>
    <property name="version" type="u" access="read"/>
  </interface>
</node>"#;

/// Introspection data for `org.freedesktop.impl.portal.Request`.
pub const REQUEST_XML: &str = r#"<node>
  <interface name="org.freedesktop.impl.portal.Request">
    <method name="Close"/>
  </interface>
</node>"#;

/// Decoded `GIcon` serialization.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LauncherIcon {
    /// `GThemedIcon`: candidate icon names.
    Themed(Vec<String>),
    /// `GBytesIcon`: raw image bytes.
    Bytes(Vec<u8>),
    /// `GFileIcon`: path on disk.
    File(String),
    /// Unrecognized or malformed serialization.
    Unknown,
}

impl LauncherIcon {
    /// Decodes the icon variant without trusting its structure.
    #[must_use]
    pub fn decode(value: &glib::Variant) -> Self {
        let value = unbox_variant(value);
        let type_name = value.type_().as_str();
        if type_name == "s"
            && let Some(name) = value.get::<String>()
        {
            return Self::Themed(vec![name]);
        }
        if type_name == "as"
            && let Some(names) = value.get::<Vec<String>>()
        {
            return Self::Themed(names);
        }
        if type_name == "ay"
            && let Some(bytes) = value.get::<Vec<u8>>()
        {
            return Self::Bytes(bytes);
        }
        if type_name != "(sv)" {
            return Self::Unknown;
        }
        let Some(kind) = value.child_value(0).get::<String>() else {
            return Self::Unknown;
        };
        let payload = unbox_variant(&value.child_value(1));
        match kind.as_str() {
            "bytes" => payload
                .get::<Vec<u8>>()
                .map(Self::Bytes)
                .unwrap_or(Self::Unknown),
            "themed" => payload
                .get::<Vec<String>>()
                .map(Self::Themed)
                .unwrap_or(Self::Unknown),
            "file" => payload
                .get::<String>()
                .map(Self::File)
                .unwrap_or(Self::Unknown),
            _ => Self::Unknown,
        }
    }

    /// Whether the icon carries anything that can be previewed.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        match self {
            Self::Themed(names) => names.is_empty(),
            Self::Bytes(bytes) => bytes.is_empty(),
            Self::File(path) => path.is_empty(),
            Self::Unknown => true,
        }
    }
}

fn unbox_variant(value: &glib::Variant) -> glib::Variant {
    if value.type_().as_str() == "v" {
        value
            .get::<glib::Variant>()
            .unwrap_or_else(|| value.clone())
    } else {
        value.clone()
    }
}

/// Parsed `PrepareInstall` / `RequestInstallToken` options.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LauncherOptions {
    /// `editable_name` option; defaults to `false`.
    pub editable_name: bool,
    /// `launcher_type` option (`0` application, `1` web app).
    pub launcher_type: u32,
    /// `target` option, shown for web apps.
    pub target: Option<String>,
}

impl Default for LauncherOptions {
    fn default() -> Self {
        Self {
            editable_name: false,
            launcher_type: 0,
            target: None,
        }
    }
}

impl LauncherOptions {
    /// Parses the options vardict without failing on malformed entries.
    #[must_use]
    pub fn parse(options: &HashMap<String, glib::Variant>) -> Self {
        let editable_name = options
            .get("editable_name")
            .and_then(|value| value.get::<bool>())
            .unwrap_or(false);
        let launcher_type = options
            .get("launcher_type")
            .and_then(|value| value.get::<u32>())
            .unwrap_or(0);
        let target = options
            .get("target")
            .and_then(|value| value.get::<String>())
            .filter(|target| !target.is_empty());
        Self {
            editable_name,
            launcher_type,
            target,
        }
    }

    /// Human-readable launcher type.
    #[must_use]
    pub fn type_label(&self) -> &'static str {
        match self.launcher_type {
            0 => "Application",
            1 => "Web Application",
            _ => "Launcher",
        }
    }
}

/// Generates a fresh install token.
#[must_use]
pub fn generate_token() -> String {
    gio::dbus_generate_guid().to_string()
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
}

/// The exported `org.freedesktop.impl.portal.DynamicLauncher` object.
pub struct DynamicLauncherService {
    connection: gio::DBusConnection,
    shared: Shared,
    _node: gio::DBusNodeInfo,
    _request_node: gio::DBusNodeInfo,
    registration: Option<gio::RegistrationId>,
}

impl DynamicLauncherService {
    /// Registers the DynamicLauncher interface on `connection` at
    /// `/org/freedesktop/portal/desktop`.
    pub fn register(connection: &gio::DBusConnection) -> Result<Self, glib::Error> {
        let node = gio::DBusNodeInfo::for_xml(XML)?;
        let interface = node
            .lookup_interface(INTERFACE)
            .expect("DynamicLauncher XML declares its own interface");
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
                "SupportedLauncherTypes" => SUPPORTED_LAUNCHER_TYPES.to_variant(),
                "version" => 1u32.to_variant(),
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

    /// Number of pending install dialogs (for tests and diagnostics).
    #[must_use]
    pub fn request_count(&self) -> usize {
        self.shared.inner.borrow().requests.len()
    }

    /// Cancels every pending request and closes any open dialog.
    pub fn shutdown(&self) {
        self.shared.shutdown_all();
    }
}

impl Drop for DynamicLauncherService {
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
            "PrepareInstall" => self.prepare_install(&parameters, invocation),
            "RequestInstallToken" => self.request_install_token(&parameters, invocation),
            other => invocation.return_dbus_error(
                "org.freedesktop.DBus.Error.UnknownMethod",
                &format!("{other} is not implemented"),
            ),
        }
    }

    fn prepare_install(&self, parameters: &glib::Variant, invocation: gio::DBusMethodInvocation) {
        let handle = parameters
            .child_value(0)
            .get::<String>()
            .unwrap_or_default();
        let _app_id = parameters.child_value(1).get::<String>();
        let _parent_window = parameters.child_value(2).get::<String>();
        let name = parameters
            .child_value(3)
            .get::<String>()
            .unwrap_or_default();
        let icon = unbox_variant(&parameters.child_value(4));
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
                },
            );
        }
        let callback = self.clone();
        let path = handle;
        let parsed = LauncherOptions::parse(&options);
        glib::idle_add_local_once(move || {
            callback.begin_dialog(&path, &name, &icon, &parsed);
        });
    }

    fn request_install_token(
        &self,
        parameters: &glib::Variant,
        invocation: gio::DBusMethodInvocation,
    ) {
        // Validate that the arguments decode; the token itself is independent
        // of the launcher metadata.
        let _name = parameters.child_value(0).get::<String>();
        let _icon = unbox_variant(&parameters.child_value(1));
        let _options = parameters
            .child_value(2)
            .get::<HashMap<String, glib::Variant>>()
            .unwrap_or_default();
        let token = generate_token();
        invocation.return_value(Some(&(token,).to_variant()));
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

    fn begin_dialog(
        &self,
        request_path: &str,
        name: &str,
        icon_variant: &glib::Variant,
        options: &LauncherOptions,
    ) {
        if !self.inner.borrow().requests.contains_key(request_path) {
            return;
        }
        if !self.ensure_gtk() {
            self.finish_request(request_path, RESPONSE_ERROR, empty_results(), false);
            return;
        }

        let decoded_icon = LauncherIcon::decode(icon_variant);
        let dialog = TupaiDialog::new(None::<&gtk::Window>, "Install Launcher", 460, 360);
        dialog.window().set_modal(true);
        dialog.set_min_size(380, 260);

        let content = gtk::Box::new(gtk::Orientation::Vertical, 12);
        content.set_margin_top(16);
        content.set_margin_bottom(16);
        content.set_margin_start(16);
        content.set_margin_end(16);

        let header = gtk::Box::new(gtk::Orientation::Horizontal, 14);
        let preview = icon_preview(&decoded_icon);
        header.append(&preview);

        let summary = gtk::Box::new(gtk::Orientation::Vertical, 4);
        summary.set_hexpand(true);
        let type_label = gtk::Label::new(Some(options.type_label()));
        type_label.set_halign(gtk::Align::Start);
        type_label.add_css_class("heading");
        summary.append(&type_label);
        if let Some(target) = &options.target {
            let target_label = gtk::Label::new(Some(target));
            target_label.set_halign(gtk::Align::Start);
            target_label.set_wrap(true);
            target_label.set_xalign(0.0);
            target_label.set_selectable(true);
            target_label.add_css_class("tupai-caption");
            summary.append(&target_label);
        }
        header.append(&summary);
        content.append(&header);

        let name_caption = tupai::dialog_caption("Launcher name");
        content.append(&name_caption);
        let name_entry = gtk::Entry::new();
        name_entry.set_text(name);
        name_entry.set_editable(options.editable_name);
        name_entry.set_can_focus(options.editable_name);
        name_entry.set_hexpand(true);
        content.append(&name_entry);
        if !options.editable_name {
            content.append(&tupai::dialog_caption("The application chose this name."));
        }
        dialog.content().append(&content);

        let cancel = gtk::Button::with_label("Cancel");
        cancel.add_css_class("tupai-secondary");
        let install = gtk::Button::with_label("Install");
        install.add_css_class("tupai-primary");
        dialog.add_action(&cancel);
        dialog.add_action(&install);

        let cancel_callback = self.clone();
        let cancel_path = request_path.to_string();
        cancel.connect_clicked(move |_| {
            cancel_callback.finish_request(&cancel_path, RESPONSE_CANCELLED, empty_results(), true);
        });

        let install_callback = self.clone();
        let install_path = request_path.to_string();
        let fallback_name = name.to_string();
        let icon_result = icon_variant.clone();
        install.connect_clicked(move |_| {
            let mut final_name = name_entry.text().trim().to_string();
            if final_name.is_empty() {
                final_name = fallback_name.clone();
            }
            let mut results = HashMap::new();
            results.insert("name".to_string(), final_name.to_variant());
            results.insert("icon".to_string(), icon_result.clone());
            results.insert("token".to_string(), generate_token().to_variant());
            install_callback.finish_request(&install_path, RESPONSE_SUCCESS, results, true);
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

fn icon_preview(icon: &LauncherIcon) -> gtk::Image {
    let image = match icon {
        LauncherIcon::Themed(names) => match names.first() {
            Some(name) if Path::new(name).is_absolute() => gtk::Image::from_file(name),
            Some(name) => gtk::Image::from_icon_name(name),
            None => gtk::Image::from_icon_name("application-x-executable"),
        },
        LauncherIcon::Bytes(bytes) => {
            let bytes = glib::Bytes::from(bytes.as_slice());
            let icon = gio::BytesIcon::new(&bytes);
            gtk::Image::from_gicon(&icon)
        }
        LauncherIcon::File(path) => gtk::Image::from_file(path),
        LauncherIcon::Unknown => gtk::Image::from_icon_name("application-x-executable"),
    };
    image.set_pixel_size(64);
    image.set_halign(gtk::Align::Center);
    image.set_valign(gtk::Align::Center);
    image
}

fn empty_results() -> HashMap<String, glib::Variant> {
    HashMap::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_themed_icon_serialization() {
        let serialized = (
            "themed",
            vec!["org.example.Icon".to_string(), "fallback".to_string()].to_variant(),
        )
            .to_variant();
        assert_eq!(serialized.type_().as_str(), "(sv)");
        assert_eq!(
            LauncherIcon::decode(&serialized),
            LauncherIcon::Themed(vec!["org.example.Icon".to_string(), "fallback".to_string()])
        );
    }

    #[test]
    fn decodes_bytes_icon_serialization() {
        let serialized = ("bytes", vec![1u8, 2, 3, 4].to_variant()).to_variant();
        assert_eq!(
            LauncherIcon::decode(&serialized),
            LauncherIcon::Bytes(vec![1, 2, 3, 4])
        );
    }

    #[test]
    fn decodes_file_and_plain_icon_forms() {
        let file = ("file", "/tmp/icon.png".to_string().to_variant()).to_variant();
        assert_eq!(
            LauncherIcon::decode(&file),
            LauncherIcon::File("/tmp/icon.png".to_string())
        );
        assert_eq!(
            LauncherIcon::decode(&"utilities-terminal".to_variant()),
            LauncherIcon::Themed(vec!["utilities-terminal".to_string()])
        );
        assert_eq!(
            LauncherIcon::decode(&42u32.to_variant()),
            LauncherIcon::Unknown
        );
    }

    #[test]
    fn malformed_serialized_icons_decode_to_unknown() {
        let wrong_payload = ("themed", 7u32.to_variant()).to_variant();
        assert_eq!(LauncherIcon::decode(&wrong_payload), LauncherIcon::Unknown);
        let missing_kind = (7u32, "value".to_variant()).to_variant();
        assert_eq!(LauncherIcon::decode(&missing_kind), LauncherIcon::Unknown);
        let not_tuple = "not-a-tuple".to_variant();
        assert_eq!(
            LauncherIcon::decode(&not_tuple),
            LauncherIcon::Themed(vec!["not-a-tuple".to_string()])
        );
    }

    #[test]
    fn options_parse_editable_name_type_and_target() {
        let mut options = HashMap::new();
        options.insert("editable_name".to_string(), true.to_variant());
        options.insert("launcher_type".to_string(), 1u32.to_variant());
        options.insert("target".to_string(), "https://example.com".to_variant());
        let parsed = LauncherOptions::parse(&options);
        assert!(parsed.editable_name);
        assert_eq!(parsed.launcher_type, 1);
        assert_eq!(parsed.target.as_deref(), Some("https://example.com"));
        assert_eq!(parsed.type_label(), "Web Application");

        let defaults = LauncherOptions::parse(&HashMap::new());
        assert!(!defaults.editable_name);
        assert_eq!(defaults.launcher_type, 0);
        assert!(defaults.target.is_none());
        assert_eq!(defaults.type_label(), "Application");
    }

    #[test]
    fn supported_launcher_types_cover_application_and_webapp() {
        assert_eq!(SUPPORTED_LAUNCHER_TYPES, 3);
        assert_ne!(SUPPORTED_LAUNCHER_TYPES & LAUNCHER_TYPE_APPLICATION, 0);
        assert_ne!(SUPPORTED_LAUNCHER_TYPES & LAUNCHER_TYPE_WEBAPP, 0);
    }

    #[test]
    fn generated_tokens_are_non_empty_and_unique() {
        let first = generate_token();
        let second = generate_token();
        assert!(!first.is_empty());
        assert!(!second.is_empty());
        assert_ne!(first, second);
    }
}
