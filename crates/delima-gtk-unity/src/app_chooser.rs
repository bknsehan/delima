//! `org.freedesktop.impl.portal.AppChooser` backend.
//!
//! Resolves the desktop IDs supplied by the portal frontend from the standard
//! `applications` directories, then presents a searchable [`tupai::TupaiDialog`]
//! with one row per application. Selecting a row returns response `0` and the
//! chosen desktop ID; cancelling, closing the window or
//! `org.freedesktop.impl.portal.Request.Close` returns `1`.
//!
//! `gio` 0.22 no longer exposes `GDesktopAppInfo` (it moved to `gio-unix`), so
//! the desktop-entry reader here is a small, safe parser over the XDG data
//! directories. Missing entries fall back to the raw desktop ID so the dialog
//! still presents every choice the caller asked for.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use gtk::gio;
use gtk::glib;
use gtk::glib::prelude::ToVariant;
use gtk::prelude::*;
use tupai::TupaiDialog;

use crate::portal::OBJECT_PATH as PORTAL_OBJECT_PATH;

/// Backend interface implemented here.
pub const INTERFACE: &str = "org.freedesktop.impl.portal.AppChooser";
/// Request interface exported while the chooser dialog is open.
pub const REQUEST_INTERFACE: &str = "org.freedesktop.impl.portal.Request";
/// Interface version matching the AppChooser portal specification.
pub const VERSION: u32 = 1;

/// Response code: the user chose an application.
pub const RESPONSE_SUCCESS: u32 = 0;
/// Response code: the user cancelled or the request was closed.
pub const RESPONSE_CANCELLED: u32 = 1;
/// Response code: the chooser could not be presented.
pub const RESPONSE_ERROR: u32 = 2;

/// Introspection data for `org.freedesktop.impl.portal.AppChooser`.
pub const XML: &str = r#"<node>
  <interface name="org.freedesktop.impl.portal.AppChooser">
    <method name="ChooseApplication">
      <arg type="o" name="handle" direction="in"/>
      <arg type="s" name="app_id" direction="in"/>
      <arg type="s" name="parent_window" direction="in"/>
      <arg type="as" name="choices" direction="in"/>
      <arg type="a{sv}" name="options" direction="in"/>
      <arg type="u" name="response" direction="out"/>
      <arg type="a{sv}" name="results" direction="out"/>
    </method>
    <method name="UpdateChoices">
      <arg type="o" name="handle" direction="in"/>
      <arg type="as" name="choices" direction="in"/>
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

/// A desktop entry resolved for display.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ResolvedApplication {
    /// The desktop ID exactly as the caller supplied it.
    pub id: String,
    /// `Name` from the desktop entry, or the raw ID as a fallback.
    pub name: String,
    /// `GenericName` from the desktop entry.
    pub generic_name: String,
    /// `Comment` from the desktop entry.
    pub comment: String,
    /// `Icon` name or absolute path.
    pub icon: Option<String>,
    /// File the entry was read from, when one was found.
    pub desktop_file: Option<PathBuf>,
}

impl ResolvedApplication {
    /// Builds the fallback shown when no desktop file can be found.
    #[must_use]
    pub fn raw(id: &str) -> Self {
        Self {
            id: id.to_string(),
            name: id.to_string(),
            ..Self::default()
        }
    }

    /// Text matched by the chooser's search entry.
    #[must_use]
    pub fn search_text(&self) -> String {
        format!(
            "{} {} {} {}",
            self.id, self.name, self.generic_name, self.comment
        )
    }
}

/// Parses the `[Desktop Entry]` group of a desktop file.
///
/// Returns `None` when the group has no usable `Name` key.
#[must_use]
pub fn parse_desktop_entry(text: &str) -> Option<ResolvedApplication> {
    let mut in_entry = false;
    let mut name: Option<String> = None;
    let mut localized_name: Option<String> = None;
    let mut generic_name = String::new();
    let mut comment = String::new();
    let mut icon: Option<String> = None;

    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            in_entry = line == "[Desktop Entry]";
            continue;
        }
        if !in_entry {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let value = unescape_desktop_value(value.trim());
        match key {
            "Name" => name = Some(value),
            "GenericName" => generic_name = value,
            "Comment" => comment = value,
            "Icon" => icon = Some(value),
            other if other.starts_with("Name[") => {
                if localized_name.is_none() {
                    localized_name = Some(value);
                }
            }
            _ => {}
        }
    }

    let name = name.or(localized_name)?;
    if name.is_empty() {
        return None;
    }
    Some(ResolvedApplication {
        id: String::new(),
        name,
        generic_name,
        comment,
        icon,
        desktop_file: None,
    })
}

/// Decodes the backslash escapes allowed in desktop-entry string values.
fn unescape_desktop_value(value: &str) -> String {
    let mut decoded = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(character) = chars.next() {
        if character != '\\' {
            decoded.push(character);
            continue;
        }
        match chars.next() {
            Some('s') => decoded.push(' '),
            Some('n') => decoded.push('\n'),
            Some('t') => decoded.push('\t'),
            Some('r') => decoded.push('\r'),
            Some('\\') => decoded.push('\\'),
            Some(other) => {
                decoded.push('\\');
                decoded.push(other);
            }
            None => decoded.push('\\'),
        }
    }
    decoded
}

/// Directories searched for `applications` entries, in XDG precedence order.
#[must_use]
pub fn application_dirs() -> Vec<PathBuf> {
    let mut data_dirs: Vec<PathBuf> = Vec::new();
    match std::env::var_os("XDG_DATA_HOME") {
        Some(value) if !value.is_empty() => data_dirs.push(PathBuf::from(value)),
        _ => {
            if let Some(home) = std::env::var_os("HOME").filter(|home| !home.is_empty()) {
                data_dirs.push(PathBuf::from(home).join(".local/share"));
            }
        }
    }

    let mut system: Vec<PathBuf> = std::env::var_os("XDG_DATA_DIRS")
        .filter(|value| !value.is_empty())
        .map(|value| std::env::split_paths(&value).collect())
        .unwrap_or_default();
    if system.is_empty() {
        system = vec![
            PathBuf::from("/usr/local/share"),
            PathBuf::from("/usr/share"),
        ];
    }
    data_dirs.extend(system);
    data_dirs
        .into_iter()
        .map(|directory| directory.join("applications"))
        .collect()
}

/// Maps a desktop ID to a desktop-file name, rejecting path traversal.
fn desktop_file_name(id: &str) -> Option<String> {
    let trimmed = id.trim();
    if trimmed.is_empty()
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains('/')
        || trimmed.contains('\\')
    {
        return None;
    }
    if trimmed.ends_with(".desktop") {
        Some(trimmed.to_string())
    } else {
        Some(format!("{trimmed}.desktop"))
    }
}

/// Resolves `id` against an explicit `applications` directory list.
///
/// This is the testable core of [`resolve_application`].
#[must_use]
pub fn resolve_application_in(id: &str, application_dirs: &[PathBuf]) -> ResolvedApplication {
    let trimmed = id.trim();
    let Some(file_name) = desktop_file_name(trimmed) else {
        return ResolvedApplication::raw(trimmed);
    };
    let mut candidates = vec![file_name];
    if !trimmed.ends_with(".desktop") {
        candidates.push(trimmed.to_string());
    }
    for directory in application_dirs {
        for candidate in &candidates {
            let path = directory.join(candidate);
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            let Some(mut application) = parse_desktop_entry(&text) else {
                continue;
            };
            application.id = trimmed.to_string();
            application.desktop_file = Some(path);
            return application;
        }
    }
    ResolvedApplication::raw(trimmed)
}

/// Resolves every desktop ID supplied by the caller.
#[must_use]
pub fn resolve_applications(ids: &[String]) -> Vec<ResolvedApplication> {
    let directories = application_dirs();
    ids.iter()
        .map(|id| resolve_application_in(id, &directories))
        .collect()
}

/// Resolves a desktop ID from the process's XDG data directories.
#[must_use]
pub fn resolve_application(id: &str) -> ResolvedApplication {
    resolve_application_in(id, &application_dirs())
}

/// Returns the indices of applications matching `query`.
///
/// Matching is case-insensitive over the ID, name, generic name and comment.
#[must_use]
pub fn filter_indices(applications: &[ResolvedApplication], query: &str) -> Vec<usize> {
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        return (0..applications.len()).collect();
    }
    applications
        .iter()
        .enumerate()
        .filter(|(_, application)| application.search_text().to_lowercase().contains(&needle))
        .map(|(index, _)| index)
        .collect()
}

/// The chooser's current choice list.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ChoiceSet {
    /// Resolved applications in caller order.
    pub applications: Vec<ResolvedApplication>,
}

impl ChoiceSet {
    /// Resolves `ids` into a fresh set.
    #[must_use]
    pub fn new(ids: &[String]) -> Self {
        Self {
            applications: resolve_applications(ids),
        }
    }

    /// Replaces the current list, as `UpdateChoices` requires.
    pub fn update(&mut self, ids: &[String]) {
        self.applications = resolve_applications(ids);
    }

    /// Indices visible for `query`.
    #[must_use]
    pub fn filter(&self, query: &str) -> Vec<usize> {
        filter_indices(&self.applications, query)
    }
}

/// Parsed `ChooseApplication` options.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AppChooserOptions {
    /// `modal` option; defaults to `true`.
    pub modal: bool,
    /// `last_choice` option, highlighted when it is still offered.
    pub last_choice: Option<String>,
    /// `content_type` hint shown above the list.
    pub content_type: Option<String>,
    /// `filename` hint shown above the list.
    pub filename: Option<String>,
}

impl Default for AppChooserOptions {
    fn default() -> Self {
        Self {
            modal: true,
            last_choice: None,
            content_type: None,
            filename: None,
        }
    }
}

impl AppChooserOptions {
    /// Parses the options vardict without failing on malformed entries.
    #[must_use]
    pub fn parse(options: &HashMap<String, glib::Variant>) -> Self {
        let mut parsed = Self::default();
        if let Some(modal) = options.get("modal").and_then(|value| value.get::<bool>()) {
            parsed.modal = modal;
        }
        parsed.last_choice = option_string(options, "last_choice");
        parsed.content_type = option_string(options, "content_type");
        parsed.filename = option_string(options, "filename");
        parsed
    }
}

fn option_string(options: &HashMap<String, glib::Variant>, key: &str) -> Option<String> {
    options
        .get(key)
        .and_then(|value| value.get::<String>())
        .filter(|value| !value.is_empty())
}

// --------------------------------------------------------------- lifecycle

#[derive(Clone)]
struct ChooserUi {
    dialog: TupaiDialog,
    list: gtk::Box,
    search: gtk::SearchEntry,
    entries: Rc<RefCell<Vec<ResolvedApplication>>>,
    rows: Rc<RefCell<Vec<gtk::Button>>>,
}

struct RequestState {
    invocation: Option<gio::DBusMethodInvocation>,
    registration: gio::RegistrationId,
    entries: Rc<RefCell<Vec<ResolvedApplication>>>,
    options: AppChooserOptions,
    ui: Option<ChooserUi>,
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

/// The exported `org.freedesktop.impl.portal.AppChooser` object.
pub struct AppChooserService {
    connection: gio::DBusConnection,
    shared: Shared,
    _node: gio::DBusNodeInfo,
    _request_node: gio::DBusNodeInfo,
    registration: Option<gio::RegistrationId>,
}

impl AppChooserService {
    /// Registers the AppChooser interface on `connection` at
    /// `/org/freedesktop/portal/desktop`.
    pub fn register(connection: &gio::DBusConnection) -> Result<Self, glib::Error> {
        let node = gio::DBusNodeInfo::for_xml(XML)?;
        let interface = node
            .lookup_interface(INTERFACE)
            .expect("AppChooser XML declares its own interface");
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

    /// Number of pending chooser requests (for tests and diagnostics).
    #[must_use]
    pub fn request_count(&self) -> usize {
        self.shared.inner.borrow().requests.len()
    }

    /// Cancels every pending request and closes any open dialog.
    pub fn shutdown(&self) {
        self.shared.shutdown_all();
    }
}

impl Drop for AppChooserService {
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
            "ChooseApplication" => self.choose_application(&parameters, invocation),
            "UpdateChoices" => self.update_choices(&parameters, invocation),
            other => invocation.return_dbus_error(
                "org.freedesktop.DBus.Error.UnknownMethod",
                &format!("{other} is not implemented"),
            ),
        }
    }

    fn choose_application(
        &self,
        parameters: &glib::Variant,
        invocation: gio::DBusMethodInvocation,
    ) {
        let handle = parameters
            .child_value(0)
            .get::<String>()
            .unwrap_or_default();
        let _parent_window = parameters.child_value(2).get::<String>();
        let choices = parameters
            .child_value(3)
            .get::<Vec<String>>()
            .unwrap_or_default();
        let options = parameters
            .child_value(4)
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
        let entries = Rc::new(RefCell::new(resolve_applications(&choices)));
        let parsed = AppChooserOptions::parse(&options);
        {
            let mut inner = self.inner.borrow_mut();
            inner.requests.insert(
                handle.clone(),
                RequestState {
                    invocation: Some(invocation),
                    registration,
                    entries,
                    options: parsed,
                    ui: None,
                },
            );
        }
        let callback = self.clone();
        let path = handle;
        // Never build GTK widgets from inside a D-Bus method handler: let
        // GDBus dispatch unwind before GTK is initialized.
        glib::idle_add_local_once(move || callback.begin_dialog(&path));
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

    fn begin_dialog(&self, request_path: &str) {
        let (entries, options) = {
            let inner = self.inner.borrow();
            let Some(request) = inner.requests.get(request_path) else {
                return;
            };
            (request.entries.clone(), request.options.clone())
        };
        if !self.ensure_gtk() {
            self.finish_request(request_path, RESPONSE_ERROR, empty_results(), false);
            return;
        }

        let dialog = TupaiDialog::new(None::<&gtk::Window>, "Choose an Application", 480, 470);
        dialog.window().set_modal(options.modal);
        dialog.set_min_size(400, 320);

        let content = gtk::Box::new(gtk::Orientation::Vertical, 10);
        content.set_margin_top(16);
        content.set_margin_bottom(12);
        content.set_margin_start(16);
        content.set_margin_end(16);

        if let Some(filename) = &options.filename {
            let label = gtk::Label::new(Some(&format!("Open “{filename}” with")));
            label.set_halign(gtk::Align::Start);
            label.set_wrap(true);
            label.set_xalign(0.0);
            content.append(&label);
        }
        if let Some(content_type) = &options.content_type {
            content.append(&tupai::dialog_caption(&format!(
                "Content type: {content_type}"
            )));
        }

        let search = gtk::SearchEntry::new();
        search.set_placeholder_text(Some("Search applications"));
        search.set_hexpand(true);
        content.append(&search);

        let list = gtk::Box::new(gtk::Orientation::Vertical, 4);
        list.set_hexpand(true);
        let scroller = tupai::dialog_scrolled(&list);
        scroller.set_vexpand(true);
        content.append(&scroller);
        dialog.content().append(&content);

        let cancel = gtk::Button::with_label("Cancel");
        cancel.add_css_class("tupai-secondary");
        dialog.add_action(&cancel);

        let ui = ChooserUi {
            dialog: dialog.clone(),
            list,
            search,
            entries,
            rows: Rc::new(RefCell::new(Vec::new())),
        };

        let store = {
            let mut inner = self.inner.borrow_mut();
            if let Some(request) = inner.requests.get_mut(request_path) {
                request.ui = Some(ui.clone());
                true
            } else {
                false
            }
        };
        if !store {
            dialog.close();
            return;
        }

        self.rebuild_rows(request_path, &ui, &options);

        let filter_ui = ui.clone();
        ui.search
            .connect_search_changed(move |_| apply_filter(&filter_ui));

        let cancel_callback = self.clone();
        let cancel_path = request_path.to_string();
        cancel.connect_clicked(move |_| {
            cancel_callback.finish_request(&cancel_path, RESPONSE_CANCELLED, empty_results(), true);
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

        dialog.present();
    }

    fn rebuild_rows(&self, request_path: &str, ui: &ChooserUi, options: &AppChooserOptions) {
        while let Some(child) = ui.list.first_child() {
            ui.list.remove(&child);
        }
        ui.rows.borrow_mut().clear();

        let applications = ui.entries.borrow().clone();
        for application in &applications {
            let button = build_row(application);
            let callback = self.clone();
            let path = request_path.to_string();
            let id = application.id.clone();
            button.connect_clicked(move |_| {
                let mut results = HashMap::new();
                results.insert("choice".to_string(), id.to_variant());
                callback.finish_request(&path, RESPONSE_SUCCESS, results, true);
            });
            ui.list.append(&button);
            ui.rows.borrow_mut().push(button);
        }

        if let Some(last_choice) = &options.last_choice
            && let Some(index) = applications
                .iter()
                .position(|application| &application.id == last_choice)
            && let Some(row) = ui.rows.borrow().get(index)
        {
            row.add_css_class("tupai-selected");
            row.grab_focus();
        }
        apply_filter(ui);
    }

    fn update_choices(&self, parameters: &glib::Variant, invocation: gio::DBusMethodInvocation) {
        let handle = parameters
            .child_value(0)
            .get::<String>()
            .unwrap_or_default();
        let choices = parameters
            .child_value(1)
            .get::<Vec<String>>()
            .unwrap_or_default();
        // `UpdateChoices` has no reply payload; answer before touching GTK.
        invocation.return_value(None);

        let (entries, options) = {
            let inner = self.inner.borrow();
            let Some(request) = inner.requests.get(&handle) else {
                return;
            };
            (request.entries.clone(), request.options.clone())
        };
        *entries.borrow_mut() = resolve_applications(&choices);

        let ui = self
            .inner
            .borrow()
            .requests
            .get(&handle)
            .and_then(|request| request.ui.clone());
        if let Some(ui) = ui {
            self.rebuild_rows(&handle, &ui, &options);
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
        if close_ui && let Some(ui) = &request.ui {
            ui.dialog.close();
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

fn build_row(application: &ResolvedApplication) -> gtk::Button {
    let button = gtk::Button::new();
    button.add_css_class("flat");
    button.set_hexpand(true);

    let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    row.set_margin_top(6);
    row.set_margin_bottom(6);
    row.set_margin_start(8);
    row.set_margin_end(8);
    row.append(&application_image(application));

    let text = gtk::Box::new(gtk::Orientation::Vertical, 2);
    text.set_hexpand(true);
    text.set_valign(gtk::Align::Center);
    let name = gtk::Label::new(Some(if application.name.is_empty() {
        &application.id
    } else {
        &application.name
    }));
    name.set_halign(gtk::Align::Start);
    name.set_wrap(true);
    name.add_css_class("heading");
    text.append(&name);

    let secondary = if application.generic_name.is_empty() {
        application.comment.clone()
    } else {
        application.generic_name.clone()
    };
    if !secondary.is_empty() {
        let label = gtk::Label::new(Some(&secondary));
        label.set_halign(gtk::Align::Start);
        label.set_wrap(true);
        label.set_xalign(0.0);
        label.add_css_class("tupai-caption");
        text.append(&label);
    }
    row.append(&text);
    button.set_child(Some(&row));
    button
}

fn application_image(application: &ResolvedApplication) -> gtk::Image {
    let image = match application.icon.as_deref() {
        Some(icon) if Path::new(icon).is_absolute() => gtk::Image::from_file(icon),
        Some(icon) => gtk::Image::from_icon_name(icon),
        None => gtk::Image::from_icon_name("application-x-executable"),
    };
    image.set_pixel_size(32);
    image.set_halign(gtk::Align::Center);
    image.set_valign(gtk::Align::Center);
    image
}

fn apply_filter(ui: &ChooserUi) {
    let entries = ui.entries.borrow();
    let visible = filter_indices(&entries, &ui.search.text());
    let mut mask = vec![false; entries.len()];
    for index in visible {
        if let Some(slot) = mask.get_mut(index) {
            *slot = true;
        }
    }
    let rows = ui.rows.borrow();
    for (index, row) in rows.iter().enumerate() {
        row.set_visible(mask.get(index).copied().unwrap_or(false));
    }
}

fn empty_results() -> HashMap<String, glib::Variant> {
    HashMap::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    const ENTRY: &str = "\
[Desktop Entry]
Type=Application
Name=Image Viewer
GenericName=Image Viewer
Comment=Browse your images
Icon=org.example.Viewer
Exec=viewer %U
";

    #[test]
    fn desktop_entry_parses_name_generic_comment_and_icon() {
        let entry = parse_desktop_entry(ENTRY).expect("entry");
        assert_eq!(entry.name, "Image Viewer");
        assert_eq!(entry.generic_name, "Image Viewer");
        assert_eq!(entry.comment, "Browse your images");
        assert_eq!(entry.icon.as_deref(), Some("org.example.Viewer"));
    }

    #[test]
    fn desktop_entry_ignores_other_groups_and_unescapes_values() {
        let text = "\
[Other]
Name=Ignored
[Desktop Entry]
Name=Mail\\sClient
Comment=Read\\nand write
Icon=mail-client
[Desktop Action New]
Name=New Message
";
        let entry = parse_desktop_entry(text).expect("entry");
        assert_eq!(entry.name, "Mail Client");
        assert_eq!(entry.comment, "Read\nand write");
    }

    #[test]
    fn desktop_entry_falls_back_to_localized_name() {
        let text = "\
[Desktop Entry]
Name[de]=Bildbetrachter
Icon=viewer
";
        let entry = parse_desktop_entry(text).expect("entry");
        assert_eq!(entry.name, "Bildbetrachter");
    }

    #[test]
    fn desktop_entry_without_name_is_rejected() {
        assert!(parse_desktop_entry("[Desktop Entry]\nIcon=only\n").is_none());
        assert!(parse_desktop_entry("").is_none());
    }

    #[test]
    fn resolution_reads_the_desktop_file_and_falls_back_to_raw_id() {
        let root = std::env::temp_dir().join(format!(
            "delima-app-chooser-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).expect("scratch dir");
        std::fs::write(root.join("org.example.Viewer.desktop"), ENTRY).expect("desktop file");

        let resolved = resolve_application_in("org.example.Viewer", std::slice::from_ref(&root));
        assert_eq!(resolved.id, "org.example.Viewer");
        assert_eq!(resolved.name, "Image Viewer");
        assert_eq!(
            resolved.desktop_file.as_deref(),
            Some(root.join("org.example.Viewer.desktop").as_path())
        );

        // A caller that already passes the `.desktop` suffix resolves too.
        let suffixed =
            resolve_application_in("org.example.Viewer.desktop", std::slice::from_ref(&root));
        assert_eq!(suffixed.name, "Image Viewer");
        assert_eq!(suffixed.id, "org.example.Viewer.desktop");

        let missing = resolve_application_in("org.example.Missing", std::slice::from_ref(&root));
        assert_eq!(missing.id, "org.example.Missing");
        assert_eq!(missing.name, "org.example.Missing");
        assert!(missing.desktop_file.is_none());

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn path_traversal_ids_are_never_opened() {
        let root = std::env::temp_dir();
        let resolved = resolve_application_in("../../etc/passwd", std::slice::from_ref(&root));
        assert_eq!(resolved.name, "../../etc/passwd");
        assert!(resolved.desktop_file.is_none());
    }

    fn sample_choices() -> Vec<ResolvedApplication> {
        vec![
            ResolvedApplication {
                id: "org.example.Editor".to_string(),
                name: "Text Editor".to_string(),
                generic_name: "Editor".to_string(),
                comment: "Edit plain text".to_string(),
                icon: Some("text-editor".to_string()),
                desktop_file: None,
            },
            ResolvedApplication {
                id: "org.example.Viewer".to_string(),
                name: "Image Viewer".to_string(),
                generic_name: "Viewer".to_string(),
                comment: "Browse images".to_string(),
                icon: Some("image-viewer".to_string()),
                desktop_file: None,
            },
        ]
    }

    #[test]
    fn filtering_matches_id_name_generic_name_and_comment_case_insensitively() {
        let applications = sample_choices();
        assert_eq!(filter_indices(&applications, ""), vec![0, 1]);
        assert_eq!(filter_indices(&applications, "  "), vec![0, 1]);
        assert_eq!(filter_indices(&applications, "TEXT"), vec![0]);
        assert_eq!(filter_indices(&applications, "editor"), vec![0]);
        assert_eq!(filter_indices(&applications, "browse"), vec![1]);
        assert_eq!(filter_indices(&applications, "example"), vec![0, 1]);
        assert!(filter_indices(&applications, "missing").is_empty());
    }

    #[test]
    fn update_choices_replaces_the_visible_set() {
        let mut set = ChoiceSet {
            applications: sample_choices(),
        };
        set.update(&["org.example.Only".to_string()]);
        assert_eq!(set.applications.len(), 1);
        assert_eq!(set.applications[0].id, "org.example.Only");
        assert_eq!(set.applications[0].name, "org.example.Only");
    }

    #[test]
    fn options_parse_modal_and_hints() {
        let mut options = HashMap::new();
        options.insert("modal".to_string(), false.to_variant());
        options.insert("last_choice".to_string(), "org.example.Viewer".to_variant());
        options.insert("content_type".to_string(), "image/png".to_variant());
        options.insert("filename".to_string(), "photo.png".to_variant());
        let parsed = AppChooserOptions::parse(&options);
        assert!(!parsed.modal);
        assert_eq!(parsed.last_choice.as_deref(), Some("org.example.Viewer"));
        assert_eq!(parsed.content_type.as_deref(), Some("image/png"));
        assert_eq!(parsed.filename.as_deref(), Some("photo.png"));

        let defaults = AppChooserOptions::parse(&HashMap::new());
        assert!(defaults.modal);
        assert!(defaults.last_choice.is_none());
        assert!(defaults.content_type.is_none());
        assert!(defaults.filename.is_none());
    }

    #[test]
    fn empty_option_strings_are_dropped() {
        let mut options = HashMap::new();
        options.insert("last_choice".to_string(), String::new().to_variant());
        let parsed = AppChooserOptions::parse(&options);
        assert!(parsed.last_choice.is_none());
    }
}
