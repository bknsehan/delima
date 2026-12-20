//! `org.freedesktop.impl.portal.Access` backend.
//!
//! Presents a deny/grant question in a [`tupai::TupaiDialog`], with optional
//! combo-box or boolean choices. GTK is initialized lazily on the first
//! dialog so a headless Settings-only process never touches GDK.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use gtk::gio;
use gtk::glib;
use gtk::glib::prelude::ToVariant;
use gtk::prelude::*;
use tupai::{TupaiDialog, TupaiSwitch};

use crate::portal::OBJECT_PATH as PORTAL_OBJECT_PATH;

/// Backend interface implemented here.
pub const INTERFACE: &str = "org.freedesktop.impl.portal.Access";
/// Request interface exported while the dialog is open.
pub const REQUEST_INTERFACE: &str = "org.freedesktop.impl.portal.Request";

/// Response code: the user granted access.
pub const RESPONSE_GRANTED: u32 = 0;
/// Response code: the user denied access or cancelled.
pub const RESPONSE_DENIED: u32 = 1;
/// Response code: the dialog could not be presented.
pub const RESPONSE_ERROR: u32 = 2;

/// Introspection data for `org.freedesktop.impl.portal.Access`.
pub const XML: &str = r#"<node>
  <interface name="org.freedesktop.impl.portal.Access">
    <method name="AccessDialog">
      <arg type="o" name="handle" direction="in"/>
      <arg type="s" name="app_id" direction="in"/>
      <arg type="s" name="parent_window" direction="in"/>
      <arg type="s" name="title" direction="in"/>
      <arg type="s" name="subtitle" direction="in"/>
      <arg type="s" name="body" direction="in"/>
      <arg type="a{sv}" name="options" direction="in"/>
      <arg type="u" name="response" direction="out"/>
      <arg type="a{sv}" name="results" direction="out"/>
    </method>
  </interface>
</node>"#;

/// Introspection data for `org.freedesktop.impl.portal.Request`.
pub const REQUEST_XML: &str = r#"<node>
  <interface name="org.freedesktop.impl.portal.Request">
    <method name="Close"/>
  </interface>
</node>"#;

/// One serialized choice from the `choices` option.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PortalChoice {
    /// Identifier returned in the results.
    pub id: String,
    /// User-visible prompt label.
    pub label: String,
    /// `(id, label)` options; empty means a boolean choice.
    pub choices: Vec<(String, String)>,
    /// Initial selection id, or empty to let the backend decide.
    pub initial: String,
}

impl PortalChoice {
    /// Whether this choice renders as a boolean switch.
    #[must_use]
    pub fn is_boolean(&self) -> bool {
        self.choices.is_empty()
    }

    /// Whether a boolean choice starts enabled.
    #[must_use]
    pub fn initial_bool(&self) -> bool {
        self.initial.eq_ignore_ascii_case("true")
    }

    /// Index of the initial dropdown option, defaulting to the first.
    #[must_use]
    pub fn initial_index(&self) -> u32 {
        self.choices
            .iter()
            .position(|(id, _)| *id == self.initial)
            .and_then(|index| u32::try_from(index).ok())
            .unwrap_or(0)
    }
}

/// Parsed `AccessDialog` options.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AccessOptions {
    /// `modal` option; defaults to `true`.
    pub modal: bool,
    /// `deny_label` option.
    pub deny_label: Option<String>,
    /// `grant_label` option.
    pub grant_label: Option<String>,
    /// `icon` option (symbolic icon name).
    pub icon: Option<String>,
    /// `choices` option.
    pub choices: Vec<PortalChoice>,
}

impl AccessOptions {
    /// Parses the options vardict without failing on malformed entries.
    #[must_use]
    pub fn parse(options: &HashMap<String, glib::Variant>) -> Self {
        let modal = options
            .get("modal")
            .and_then(|value| value.get::<bool>())
            .unwrap_or(true);
        let deny_label = option_string(options, "deny_label").filter(|label| !label.is_empty());
        let grant_label = option_string(options, "grant_label").filter(|label| !label.is_empty());
        let icon = option_string(options, "icon").filter(|icon| !icon.is_empty());
        let choices = options
            .get("choices")
            .map(parse_choices)
            .unwrap_or_default();
        Self {
            modal,
            deny_label,
            grant_label,
            icon,
            choices,
        }
    }

    /// Deny button label with the portal fallback.
    #[must_use]
    pub fn deny_text(&self) -> &str {
        self.deny_label.as_deref().unwrap_or("Deny")
    }

    /// Grant button label with the portal fallback.
    #[must_use]
    pub fn grant_text(&self) -> &str {
        self.grant_label.as_deref().unwrap_or("Grant")
    }
}

fn option_string(options: &HashMap<String, glib::Variant>, key: &str) -> Option<String> {
    options.get(key).and_then(|value| value.get::<String>())
}

fn parse_choices(value: &glib::Variant) -> Vec<PortalChoice> {
    if !value.is_container() {
        return Vec::new();
    }
    let mut choices = Vec::new();
    for index in 0..value.n_children() {
        let Some(choice) = parse_choice(&value.child_value(index)) else {
            continue;
        };
        choices.push(choice);
    }
    choices
}

fn parse_choice(value: &glib::Variant) -> Option<PortalChoice> {
    if !value.is_container() || value.n_children() < 4 {
        return None;
    }
    let id = value.child_value(0).get::<String>()?;
    let label = value.child_value(1).get::<String>().unwrap_or_default();
    let raw_options = value.child_value(2);
    let mut options = Vec::new();
    if raw_options.is_container() {
        for index in 0..raw_options.n_children() {
            let option = raw_options.child_value(index);
            if !option.is_container() || option.n_children() < 2 {
                continue;
            }
            let Some(option_id) = option.child_value(0).get::<String>() else {
                continue;
            };
            let option_label = option.child_value(1).get::<String>().unwrap_or_default();
            options.push((option_id, option_label));
        }
    }
    let initial = value.child_value(3).get::<String>().unwrap_or_default();
    Some(PortalChoice {
        id,
        label,
        choices: options,
        initial,
    })
}

/// Serializes selected `choices` as the portal's `a(ss)` result.
#[must_use]
pub fn choices_to_variant(pairs: &[(String, String)]) -> glib::Variant {
    pairs.to_vec().to_variant()
}

/// Builds the `results` vardict carrying selected choices.
#[must_use]
pub fn choices_results(pairs: &[(String, String)]) -> HashMap<String, glib::Variant> {
    let mut results = HashMap::new();
    if !pairs.is_empty() {
        results.insert("choices".to_string(), choices_to_variant(pairs));
    }
    results
}

fn empty_results() -> HashMap<String, glib::Variant> {
    HashMap::new()
}

// --------------------------------------------------------------- lifecycle

enum ChoiceControl {
    Boolean {
        id: String,
        switch: TupaiSwitch,
    },
    Dropdown {
        id: String,
        dropdown: gtk::DropDown,
        option_ids: Vec<String>,
    },
}

impl ChoiceControl {
    fn id(&self) -> &str {
        match self {
            Self::Boolean { id, .. } | Self::Dropdown { id, .. } => id,
        }
    }

    fn selected(&self) -> String {
        match self {
            Self::Boolean { switch, .. } => {
                if switch.is_active() {
                    "true".to_string()
                } else {
                    "false".to_string()
                }
            }
            Self::Dropdown {
                dropdown,
                option_ids,
                ..
            } => option_ids
                .get(dropdown.selected() as usize)
                .cloned()
                .unwrap_or_default(),
        }
    }
}

fn selected_choices(controls: &[ChoiceControl]) -> Vec<(String, String)> {
    controls
        .iter()
        .map(|control| (control.id().to_string(), control.selected()))
        .collect()
}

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

/// The exported `org.freedesktop.impl.portal.Access` object.
pub struct AccessService {
    connection: gio::DBusConnection,
    shared: Shared,
    _node: gio::DBusNodeInfo,
    _request_node: gio::DBusNodeInfo,
    registration: Option<gio::RegistrationId>,
}

impl AccessService {
    /// Registers the Access interface on `connection` at
    /// `/org/freedesktop/portal/desktop`.
    pub fn register(connection: &gio::DBusConnection) -> Result<Self, glib::Error> {
        let node = gio::DBusNodeInfo::for_xml(XML)?;
        let interface = node
            .lookup_interface(INTERFACE)
            .expect("Access XML declares its own interface");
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
            .build()?;

        Ok(Self {
            connection: connection.clone(),
            shared,
            _node: node,
            _request_node: request_node,
            registration: Some(registration),
        })
    }

    /// Number of pending dialog requests (for tests and diagnostics).
    #[must_use]
    pub fn request_count(&self) -> usize {
        self.shared.inner.borrow().requests.len()
    }

    /// Cancels every pending request and closes any open dialog.
    pub fn shutdown(&self) {
        self.shared.shutdown_all();
    }
}

impl Drop for AccessService {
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
            "AccessDialog" => self.access_dialog(&parameters, invocation),
            other => invocation.return_dbus_error(
                "org.freedesktop.DBus.Error.UnknownMethod",
                &format!("{other} is not implemented"),
            ),
        }
    }

    fn access_dialog(&self, parameters: &glib::Variant, invocation: gio::DBusMethodInvocation) {
        let handle = parameters
            .child_value(0)
            .get::<String>()
            .unwrap_or_default();
        let app_id = parameters
            .child_value(1)
            .get::<String>()
            .unwrap_or_default();
        let _parent_window = parameters.child_value(2).get::<String>();
        let title = parameters
            .child_value(3)
            .get::<String>()
            .unwrap_or_default();
        let subtitle = parameters
            .child_value(4)
            .get::<String>()
            .unwrap_or_default();
        let body = parameters
            .child_value(5)
            .get::<String>()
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
                },
            );
        }
        self.present_dialog(&handle, &app_id, &title, &subtitle, &body, options);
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

    fn present_dialog(
        &self,
        request_path: &str,
        app_id: &str,
        title: &str,
        subtitle: &str,
        body: &str,
        options: HashMap<String, glib::Variant>,
    ) {
        if !self.ensure_gtk() {
            self.finish_request(request_path, RESPONSE_ERROR, empty_results(), false);
            return;
        }
        let parsed = AccessOptions::parse(&options);
        let dialog_title = if title.is_empty() {
            "Permission Request"
        } else {
            title
        };
        let dialog = TupaiDialog::new(None::<&gtk::Window>, dialog_title, 460, 300);
        dialog.window().set_modal(parsed.modal);
        dialog.set_min_size(380, 220);

        let content = gtk::Box::new(gtk::Orientation::Vertical, 10);
        content.set_margin_top(16);
        content.set_margin_bottom(16);
        content.set_margin_start(16);
        content.set_margin_end(16);

        if let Some(icon) = &parsed.icon {
            let image = gtk::Image::from_icon_name(icon);
            image.set_pixel_size(32);
            image.set_halign(gtk::Align::Start);
            content.append(&image);
        }
        if !subtitle.is_empty() {
            let heading = gtk::Label::new(Some(subtitle));
            heading.add_css_class("tupai-h2");
            heading.set_halign(gtk::Align::Start);
            heading.set_wrap(true);
            content.append(&heading);
        }
        if !app_id.is_empty() {
            let requesting = gtk::Label::new(Some(&format!("Requested by {app_id}")));
            requesting.add_css_class("tupai-caption");
            requesting.set_halign(gtk::Align::Start);
            requesting.set_wrap(true);
            requesting.set_selectable(true);
            content.append(&requesting);
        }
        if !body.is_empty() {
            let body_label = gtk::Label::new(Some(body));
            body_label.set_halign(gtk::Align::Start);
            body_label.set_wrap(true);
            body_label.set_selectable(true);
            content.append(&body_label);
        }

        let mut controls = Vec::with_capacity(parsed.choices.len());
        for choice in &parsed.choices {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
            let label_text = if choice.label.is_empty() {
                &choice.id
            } else {
                &choice.label
            };
            let label = gtk::Label::new(Some(label_text));
            label.set_halign(gtk::Align::Start);
            label.set_hexpand(true);
            label.set_wrap(true);
            row.append(&label);
            if choice.is_boolean() {
                let switch = TupaiSwitch::with_active(choice.initial_bool());
                row.append(switch.widget());
                controls.push(ChoiceControl::Boolean {
                    id: choice.id.clone(),
                    switch,
                });
            } else {
                let labels: Vec<String> = choice
                    .choices
                    .iter()
                    .map(|(id, label)| {
                        if label.is_empty() {
                            id.clone()
                        } else {
                            label.clone()
                        }
                    })
                    .collect();
                let label_refs: Vec<&str> = labels.iter().map(String::as_str).collect();
                let dropdown = gtk::DropDown::from_strings(&label_refs);
                dropdown.set_selected(choice.initial_index());
                row.append(&dropdown);
                controls.push(ChoiceControl::Dropdown {
                    id: choice.id.clone(),
                    dropdown,
                    option_ids: choice.choices.iter().map(|(id, _)| id.clone()).collect(),
                });
            }
            content.append(&row);
        }
        let controls = Rc::new(controls);

        let scroller = tupai::dialog_scrolled(&content);
        scroller.set_vexpand(true);
        dialog.content().append(&scroller);

        let deny = gtk::Button::with_label(parsed.deny_text());
        deny.add_css_class("tupai-secondary");
        let grant = gtk::Button::with_label(parsed.grant_text());
        grant.add_css_class("tupai-primary");
        dialog.add_action(&deny);
        dialog.add_action(&grant);

        let deny_callback = self.clone();
        let deny_path = request_path.to_string();
        let deny_controls = controls.clone();
        deny.connect_clicked(move |_| {
            let results = choices_results(&selected_choices(&deny_controls));
            deny_callback.finish_request(&deny_path, RESPONSE_DENIED, results, true);
        });
        let grant_callback = self.clone();
        let grant_path = request_path.to_string();
        let grant_controls = controls.clone();
        grant.connect_clicked(move |_| {
            let results = choices_results(&selected_choices(&grant_controls));
            grant_callback.finish_request(&grant_path, RESPONSE_GRANTED, results, true);
        });

        let close_callback = self.clone();
        let close_path = request_path.to_string();
        dialog.window().connect_close_request(move |_| {
            close_callback.finish_request(&close_path, RESPONSE_DENIED, empty_results(), false);
            glib::Propagation::Proceed
        });

        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let key_callback = self.clone();
        let key_path = request_path.to_string();
        keys.connect_key_pressed(move |_controller, key, _code, _state| {
            if key == gtk::gdk::Key::Escape {
                key_callback.finish_request(&key_path, RESPONSE_DENIED, empty_results(), true);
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
        self.finish_request(request_path, RESPONSE_DENIED, empty_results(), true);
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
            self.finish_request(&request, RESPONSE_DENIED, empty_results(), true);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn choices_variant(choices: &[(&str, &str, &[(&str, &str)], &str)]) -> glib::Variant {
        let converted: Vec<(String, String, Vec<(String, String)>, String)> = choices
            .iter()
            .map(|(id, label, options, initial)| {
                (
                    (*id).to_string(),
                    (*label).to_string(),
                    options
                        .iter()
                        .map(|(option_id, option_label)| {
                            ((*option_id).to_string(), (*option_label).to_string())
                        })
                        .collect(),
                    (*initial).to_string(),
                )
            })
            .collect();
        converted.to_variant()
    }

    #[test]
    fn access_options_parse_labels_modal_and_icon() {
        let mut options = HashMap::new();
        options.insert("modal".to_string(), false.to_variant());
        options.insert("deny_label".to_string(), "Not now".to_variant());
        options.insert("grant_label".to_string(), "Allow".to_variant());
        options.insert("icon".to_string(), "microphone-symbolic".to_variant());
        let parsed = AccessOptions::parse(&options);
        assert!(!parsed.modal);
        assert_eq!(parsed.deny_label.as_deref(), Some("Not now"));
        assert_eq!(parsed.grant_label.as_deref(), Some("Allow"));
        assert_eq!(parsed.icon.as_deref(), Some("microphone-symbolic"));
        assert_eq!(parsed.deny_text(), "Not now");
        assert_eq!(parsed.grant_text(), "Allow");
    }

    #[test]
    fn access_options_default_to_modal_with_standard_buttons() {
        let parsed = AccessOptions::parse(&HashMap::new());
        assert!(parsed.modal);
        assert_eq!(parsed.deny_text(), "Deny");
        assert_eq!(parsed.grant_text(), "Grant");
        assert!(parsed.choices.is_empty());
        assert!(parsed.icon.is_none());
    }

    #[test]
    fn choices_parse_dropdown_and_boolean_forms() {
        let mut options = HashMap::new();
        options.insert(
            "choices".to_string(),
            choices_variant(&[
                (
                    "encoding",
                    "Encoding",
                    &[("utf8", "Unicode"), ("latin15", "Western")],
                    "latin15",
                ),
                ("reencode", "Reencode", &[], "true"),
            ]),
        );
        let parsed = AccessOptions::parse(&options);
        assert_eq!(parsed.choices.len(), 2);
        let encoding = &parsed.choices[0];
        assert_eq!(encoding.id, "encoding");
        assert_eq!(encoding.label, "Encoding");
        assert!(!encoding.is_boolean());
        assert_eq!(encoding.initial_index(), 1);
        assert_eq!(
            encoding.choices,
            vec![
                ("utf8".to_string(), "Unicode".to_string()),
                ("latin15".to_string(), "Western".to_string()),
            ]
        );
        let reencode = &parsed.choices[1];
        assert!(reencode.is_boolean());
        assert!(reencode.initial_bool());
        assert_eq!(reencode.initial_index(), 0);
    }

    #[test]
    fn empty_initial_selection_defaults_to_first_or_false() {
        let choice = PortalChoice {
            id: "encoding".to_string(),
            label: "Encoding".to_string(),
            choices: vec![
                ("first".to_string(), "First".to_string()),
                ("second".to_string(), "Second".to_string()),
            ],
            initial: String::new(),
        };
        assert_eq!(choice.initial_index(), 0);

        let boolean = PortalChoice {
            id: "flag".to_string(),
            label: "Flag".to_string(),
            choices: Vec::new(),
            initial: String::new(),
        };
        assert!(!boolean.initial_bool());
    }

    #[test]
    fn malformed_choices_are_ignored() {
        let mut options = HashMap::new();
        options.insert("choices".to_string(), "not-choices".to_variant());
        let parsed = AccessOptions::parse(&options);
        assert!(parsed.choices.is_empty());

        // A choice missing its trailing initial field is ignored.
        let short: Vec<(String, String, Vec<(String, String)>)> =
            vec![("id".to_string(), "Label".to_string(), Vec::new())];
        options.insert("choices".to_string(), short.to_variant());
        let parsed = AccessOptions::parse(&options);
        assert!(parsed.choices.is_empty());
    }

    #[test]
    fn results_serialize_choices_as_string_pairs() {
        let pairs = vec![
            ("encoding".to_string(), "utf8".to_string()),
            ("reencode".to_string(), "true".to_string()),
        ];
        let results = choices_results(&pairs);
        let variant = &results["choices"];
        assert_eq!(variant.type_().as_str(), "a(ss)");
        let decoded = variant
            .get::<Vec<(String, String)>>()
            .expect("decode choices");
        assert_eq!(decoded, pairs);
        assert!(choices_results(&[]).is_empty());
    }
}
