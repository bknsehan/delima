//! `org.freedesktop.impl.portal.FileChooser` backend.
//!
//! The portal frontend owns the public `org.freedesktop.portal.FileChooser`
//! interface; this backend presents the Tupai file picker and answers the
//! `OpenFile`, `SaveFile` and `SaveFiles` calls. GTK is initialized lazily on
//! the first picker request so a headless Settings-only run never touches GDK.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use gtk::gio;
use gtk::gio::prelude::FileExt;
use gtk::glib;
use gtk::glib::prelude::ToVariant;
use tupai::{TupaiFileFilter, TupaiFilePicker, TupaiFilePickerMode};

use crate::portal::OBJECT_PATH as PORTAL_OBJECT_PATH;

/// Backend interface implemented here.
pub const INTERFACE: &str = "org.freedesktop.impl.portal.FileChooser";
/// Request interface exported for each in-flight chooser call.
pub const REQUEST_INTERFACE: &str = "org.freedesktop.impl.portal.Request";
/// Interface version matching the FileChooser portal specification.
pub const VERSION: u32 = 4;

/// Response code: the user picked a file or folder.
pub const RESPONSE_SUCCESS: u32 = 0;
/// Response code: the user cancelled or the request was closed.
pub const RESPONSE_CANCELLED: u32 = 1;
/// Response code: the dialog could not be presented.
pub const RESPONSE_ERROR: u32 = 2;

/// Introspection data for `org.freedesktop.impl.portal.FileChooser`.
pub const XML: &str = r#"<node>
  <interface name="org.freedesktop.impl.portal.FileChooser">
    <method name="OpenFile">
      <arg type="o" name="handle" direction="in"/>
      <arg type="s" name="app_id" direction="in"/>
      <arg type="s" name="parent_window" direction="in"/>
      <arg type="s" name="title" direction="in"/>
      <arg type="a{sv}" name="options" direction="in"/>
      <arg type="u" name="response" direction="out"/>
      <arg type="a{sv}" name="results" direction="out"/>
    </method>
    <method name="SaveFile">
      <arg type="o" name="handle" direction="in"/>
      <arg type="s" name="app_id" direction="in"/>
      <arg type="s" name="parent_window" direction="in"/>
      <arg type="s" name="title" direction="in"/>
      <arg type="a{sv}" name="options" direction="in"/>
      <arg type="u" name="response" direction="out"/>
      <arg type="a{sv}" name="results" direction="out"/>
    </method>
    <method name="SaveFiles">
      <arg type="o" name="handle" direction="in"/>
      <arg type="s" name="app_id" direction="in"/>
      <arg type="s" name="parent_window" direction="in"/>
      <arg type="s" name="title" direction="in"/>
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

/// Which chooser method is being served.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ChooserMode {
    /// `OpenFile`: pick one or more existing files, or folders.
    Open,
    /// `SaveFile`: pick one destination file.
    Save,
    /// `SaveFiles`: pick a destination folder for named files.
    SaveFiles,
}

/// One portal filter: `(label, [(kind, value)])`.
///
/// `kind == 0` is a glob pattern; `kind == 1` is a MIME type.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PortalFilter {
    /// Human-readable filter label.
    pub label: String,
    /// `(kind, value)` filter entries in portal order.
    pub entries: Vec<(u32, String)>,
}

impl PortalFilter {
    /// Converts the portal filter into the picker's glob representation.
    ///
    /// MIME entries are mapped to common extension globs; a filter that yields
    /// no usable pattern admits every file, matching the portal rule that
    /// filters are advisory.
    #[must_use]
    pub fn to_tupai(&self) -> TupaiFileFilter {
        let mut patterns: Vec<String> = Vec::new();
        for (kind, value) in &self.entries {
            match kind {
                0 => {
                    let pattern = value.trim();
                    if !pattern.is_empty()
                        && !patterns.iter().any(|existing| existing.as_str() == pattern)
                    {
                        patterns.push(pattern.to_string());
                    }
                }
                1 => {
                    for pattern in mime_patterns(value) {
                        if !patterns.iter().any(|existing| *existing == pattern) {
                            patterns.push(pattern);
                        }
                    }
                }
                _ => {}
            }
        }
        if patterns.is_empty() {
            patterns.push("*".to_string());
        }
        TupaiFileFilter {
            label: self.label.clone(),
            patterns,
        }
    }

    /// Serializes back to the portal's `(sa(us))` shape.
    #[must_use]
    pub fn to_variant(&self) -> glib::Variant {
        (self.label.clone(), self.entries.clone()).to_variant()
    }
}

/// Maps a portal MIME type to the glob patterns Tupai can match.
fn mime_patterns(mime: &str) -> Vec<String> {
    let normalized = mime.trim().to_ascii_lowercase();
    let concrete: &[&str] = match normalized.as_str() {
        "image/png" => &["*.png"],
        "image/jpeg" | "image/jpg" => &["*.jpg", "*.jpeg"],
        "image/gif" => &["*.gif"],
        "image/webp" => &["*.webp"],
        "image/svg+xml" => &["*.svg"],
        "image/bmp" => &["*.bmp"],
        "image/tiff" => &["*.tif", "*.tiff"],
        "image/*" => &[
            "*.png", "*.jpg", "*.jpeg", "*.gif", "*.webp", "*.svg", "*.bmp", "*.tif", "*.tiff",
        ],
        "text/plain" => &["*.txt", "*.text", "*.log", "*.md", "*.rst"],
        "text/markdown" => &["*.md", "*.markdown"],
        "text/html" => &["*.html", "*.htm"],
        "text/css" => &["*.css"],
        "text/*" => &[
            "*.txt", "*.md", "*.rst", "*.log", "*.csv", "*.json", "*.xml", "*.html", "*.css",
        ],
        "application/pdf" => &["*.pdf"],
        "application/json" => &["*.json"],
        "application/xml" | "text/xml" => &["*.xml"],
        "application/zip" => &["*.zip"],
        "application/x-tar"
        | "application/x-compressed-tar"
        | "application/gzip"
        | "application/x-gzip" => &["*.tar", "*.gz", "*.tgz"],
        "audio/mpeg" => &["*.mp3"],
        "audio/flac" => &["*.flac"],
        "audio/ogg" | "audio/opus" => &["*.ogg", "*.opus"],
        "audio/wav" | "audio/x-wav" => &["*.wav"],
        "audio/mp4" => &["*.m4a"],
        "audio/*" => &["*.mp3", "*.flac", "*.ogg", "*.wav", "*.m4a", "*.opus"],
        "video/mp4" => &["*.mp4"],
        "video/x-matroska" => &["*.mkv"],
        "video/webm" => &["*.webm"],
        "video/quicktime" => &["*.mov"],
        "video/*" => &["*.mp4", "*.mkv", "*.webm", "*.avi", "*.mov"],
        _ => &[],
    };
    concrete
        .iter()
        .map(|pattern| (*pattern).to_string())
        .collect()
}

/// Decodes a NUL-terminated filesystem path byte array.
///
/// Non-UTF-8 bytes are preserved; a leading NUL (or an empty array) is
/// rejected rather than producing an empty path.
#[must_use]
pub fn bytes_to_path(bytes: &[u8]) -> Option<PathBuf> {
    bytes_to_name(bytes).map(PathBuf::from)
}

fn bytes_to_name(bytes: &[u8]) -> Option<OsString> {
    let end = bytes
        .iter()
        .position(|&byte| byte == 0)
        .unwrap_or(bytes.len());
    if end == 0 {
        return None;
    }
    Some(OsString::from_vec(bytes[..end].to_vec()))
}

/// Encodes a local path as a `file://` URI through GIO.
#[must_use]
pub fn path_to_uri(path: &Path) -> Option<String> {
    let uri = gio::File::for_path(path).uri();
    let uri = uri.as_str();
    (!uri.is_empty()).then(|| uri.to_string())
}

/// Decodes a `file://` URI back to a local path.
#[must_use]
pub fn uri_to_path(uri: &str) -> Option<PathBuf> {
    let file = gio::File::for_uri(uri);
    if file.uri_scheme().as_deref() != Some("file") {
        return None;
    }
    file.path()
}

/// Parsed options shared by `OpenFile`, `SaveFile` and `SaveFiles`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ChooserOptions {
    /// `accept_label` option.
    pub accept_label: Option<String>,
    /// `modal` option; defaults to `true`.
    pub modal: bool,
    /// `multiple` option; defaults to `false`.
    pub multiple: bool,
    /// `directory` option; defaults to `false`.
    pub directory: bool,
    /// `current_folder` decoded path.
    pub current_folder: Option<PathBuf>,
    /// `current_name` suggested save filename.
    pub current_name: Option<String>,
    /// `current_file` decoded path.
    pub current_file: Option<PathBuf>,
    /// `files` names for `SaveFiles`.
    pub files: Vec<OsString>,
    /// `filters` option.
    pub filters: Vec<PortalFilter>,
    /// `current_filter` option.
    pub current_filter: Option<PortalFilter>,
}

impl ChooserOptions {
    /// Parses the portal options vardict without failing on malformed entries.
    #[must_use]
    pub fn parse(options: &HashMap<String, glib::Variant>, mode: ChooserMode) -> Self {
        let _ = mode;
        let accept_label = option_string(options, "accept_label").filter(|label| !label.is_empty());
        let modal = option_bool(options, "modal", true);
        let multiple = option_bool(options, "multiple", false);
        let directory = option_bool(options, "directory", false);
        let current_folder = options
            .get("current_folder")
            .and_then(|value| value.get::<Vec<u8>>())
            .and_then(|bytes| bytes_to_path(&bytes));
        let current_name = option_string(options, "current_name").filter(|name| !name.is_empty());
        let current_file = options
            .get("current_file")
            .and_then(|value| value.get::<Vec<u8>>())
            .and_then(|bytes| bytes_to_path(&bytes));
        let filters = options
            .get("filters")
            .map(parse_filter_list)
            .unwrap_or_default();
        let current_filter = options.get("current_filter").and_then(parse_filter);
        let files = options.get("files").map(parse_files).unwrap_or_default();
        Self {
            accept_label,
            modal,
            multiple,
            directory,
            current_folder,
            current_name,
            current_file,
            files,
            filters,
            current_filter,
        }
    }

    /// Folder the picker should open on first presentation.
    #[must_use]
    pub fn initial_folder(&self, mode: ChooserMode) -> Option<PathBuf> {
        if mode == ChooserMode::Save
            && let Some(file) = &self.current_file
            && let Some(parent) = file.parent()
            && !parent.as_os_str().is_empty()
        {
            return Some(parent.to_path_buf());
        }
        self.current_folder.clone()
    }

    /// Prefilled save name, when saving a file.
    #[must_use]
    pub fn initial_name(&self, mode: ChooserMode) -> Option<String> {
        if mode != ChooserMode::Save {
            return None;
        }
        if let Some(name) = &self.current_name {
            return Some(name.clone());
        }
        self.current_file
            .as_ref()
            .and_then(|path| path.file_name())
            .map(|name| name.to_string_lossy().into_owned())
    }

    /// Effective filter list and active index.
    ///
    /// When `filters` is empty but `current_filter` was provided, the latter
    /// applies unconditionally. Otherwise the matching listed filter is
    /// selected, defaulting to the first one.
    #[must_use]
    pub fn resolved_filters(&self) -> (Vec<PortalFilter>, Option<usize>) {
        if !self.filters.is_empty() {
            let index = self
                .current_filter
                .as_ref()
                .and_then(|current| {
                    self.filters
                        .iter()
                        .position(|filter| filter == current)
                        .or_else(|| {
                            self.filters
                                .iter()
                                .position(|filter| filter.label == current.label)
                        })
                })
                .or(Some(0));
            (self.filters.clone(), index)
        } else if let Some(current) = &self.current_filter {
            (vec![current.clone()], Some(0))
        } else {
            (Vec::new(), None)
        }
    }
}

fn option_string(options: &HashMap<String, glib::Variant>, key: &str) -> Option<String> {
    options.get(key).and_then(|value| value.get::<String>())
}

fn option_bool(options: &HashMap<String, glib::Variant>, key: &str, default: bool) -> bool {
    options
        .get(key)
        .and_then(|value| value.get::<bool>())
        .unwrap_or(default)
}

fn parse_filter(value: &glib::Variant) -> Option<PortalFilter> {
    if !value.is_container() || value.n_children() < 2 {
        return None;
    }
    let label = value.child_value(0).get::<String>()?;
    let raw_entries = value.child_value(1);
    if !raw_entries.is_container() {
        return None;
    }
    let mut entries = Vec::new();
    for index in 0..raw_entries.n_children() {
        let entry = raw_entries.child_value(index);
        if !entry.is_container() || entry.n_children() < 2 {
            continue;
        }
        let Some(kind) = entry.child_value(0).get::<u32>() else {
            continue;
        };
        let Some(entry_value) = entry.child_value(1).get::<String>() else {
            continue;
        };
        entries.push((kind, entry_value));
    }
    Some(PortalFilter { label, entries })
}

fn parse_filter_list(value: &glib::Variant) -> Vec<PortalFilter> {
    if !value.is_container() {
        return Vec::new();
    }
    (0..value.n_children())
        .filter_map(|index| parse_filter(&value.child_value(index)))
        .collect()
}

fn parse_files(value: &glib::Variant) -> Vec<OsString> {
    if !value.is_container() {
        return Vec::new();
    }
    (0..value.n_children())
        .filter_map(|index| value.child_value(index).get::<Vec<u8>>())
        .filter_map(|bytes| bytes_to_name(&bytes))
        .collect()
}

/// Joins `SaveFiles` names to the chosen folder in order.
#[must_use]
pub fn save_files_paths(folder: &Path, files: &[OsString]) -> Vec<PathBuf> {
    if files.is_empty() {
        return vec![folder.to_path_buf()];
    }
    files.iter().map(|name| folder.join(name)).collect()
}

/// Builds the portal `results` vardict for selected paths.
#[must_use]
pub fn results_for_paths(
    paths: &[PathBuf],
    current_filter: Option<&PortalFilter>,
) -> Option<HashMap<String, glib::Variant>> {
    let uris: Vec<String> = paths.iter().filter_map(|path| path_to_uri(path)).collect();
    if uris.is_empty() {
        return None;
    }
    let mut results = HashMap::new();
    results.insert("uris".to_string(), uris.to_variant());
    if let Some(filter) = current_filter {
        results.insert("current_filter".to_string(), filter.to_variant());
    }
    Some(results)
}

fn empty_results() -> HashMap<String, glib::Variant> {
    HashMap::new()
}

// --------------------------------------------------------------- lifecycle

struct RequestState {
    invocation: Option<gio::DBusMethodInvocation>,
    registration: gio::RegistrationId,
    picker: Option<TupaiFilePicker>,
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

/// The exported `org.freedesktop.impl.portal.FileChooser` object.
pub struct FileChooserService {
    connection: gio::DBusConnection,
    shared: Shared,
    _node: gio::DBusNodeInfo,
    _request_node: gio::DBusNodeInfo,
    registration: Option<gio::RegistrationId>,
}

impl FileChooserService {
    /// Registers the FileChooser interface on `connection` at
    /// `/org/freedesktop/portal/desktop`.
    pub fn register(connection: &gio::DBusConnection) -> Result<Self, glib::Error> {
        let node = gio::DBusNodeInfo::for_xml(XML)?;
        let interface = node
            .lookup_interface(INTERFACE)
            .expect("FileChooser XML declares its own interface");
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

    /// Cancels every pending request and closes any open picker.
    pub fn shutdown(&self) {
        self.shared.shutdown_all();
    }
}

impl Drop for FileChooserService {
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
            "OpenFile" => self.open(&parameters, invocation, ChooserMode::Open),
            "SaveFile" => self.open(&parameters, invocation, ChooserMode::Save),
            "SaveFiles" => self.open(&parameters, invocation, ChooserMode::SaveFiles),
            other => invocation.return_dbus_error(
                "org.freedesktop.DBus.Error.UnknownMethod",
                &format!("{other} is not implemented"),
            ),
        }
    }

    fn open(
        &self,
        parameters: &glib::Variant,
        invocation: gio::DBusMethodInvocation,
        mode: ChooserMode,
    ) {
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
        {
            let mut inner = self.inner.borrow_mut();
            inner.requests.insert(
                handle.clone(),
                RequestState {
                    invocation: Some(invocation),
                    registration,
                    picker: None,
                },
            );
        }
        self.present_chooser(&handle, mode, &title, options);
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

    fn present_chooser(
        &self,
        request_path: &str,
        mode: ChooserMode,
        title: &str,
        options: HashMap<String, glib::Variant>,
    ) {
        let callback = self.clone();
        let request_path = request_path.to_string();
        let title = title.to_string();
        // Never build GTK widgets or touch the display from inside a D-Bus
        // method handler: let GDBus dispatch unwind first.
        glib::idle_add_local_once(move || {
            callback.begin_present_chooser(&request_path, mode, &title, options);
        });
    }

    fn begin_present_chooser(
        &self,
        request_path: &str,
        mode: ChooserMode,
        title: &str,
        options: HashMap<String, glib::Variant>,
    ) {
        if !self.inner.borrow().requests.contains_key(request_path) {
            return;
        }
        if !self.ensure_gtk() {
            self.finish_request(request_path, RESPONSE_ERROR, empty_results(), false);
            return;
        }
        let parsed = ChooserOptions::parse(&options, mode);
        let picker_mode = match (mode, parsed.directory) {
            (ChooserMode::Save, _) => TupaiFilePickerMode::SaveFile,
            (ChooserMode::SaveFiles, _) => TupaiFilePickerMode::OpenFolders,
            (ChooserMode::Open, true) => TupaiFilePickerMode::OpenFolders,
            (ChooserMode::Open, false) => TupaiFilePickerMode::OpenFiles,
        };
        let picker = TupaiFilePicker::new(None::<&gtk::Window>, picker_mode);
        if !title.is_empty() {
            picker.set_title(title);
        }
        if let Some(label) = &parsed.accept_label {
            picker.set_accept_label(label);
        }
        // Unparented modal toplevel: compositor focus/raising is handled by P6.
        picker.set_modal(parsed.modal);
        if parsed.multiple && !matches!(mode, ChooserMode::Save | ChooserMode::SaveFiles) {
            picker.set_select_multiple(true);
        }
        if let Some(folder) = parsed.initial_folder(mode) {
            picker.set_initial_folder(&folder);
        }
        if let Some(name) = parsed.initial_name(mode) {
            picker.set_initial_name(&name);
        }
        let (filters, active_index) = parsed.resolved_filters();
        if !filters.is_empty() {
            let tupai_filters: Vec<TupaiFileFilter> =
                filters.iter().map(PortalFilter::to_tupai).collect();
            picker.set_filters(&tupai_filters);
            picker.set_current_filter(active_index);
        }
        let selected_filter = active_index.and_then(|index| filters.get(index).cloned());
        let files = parsed.files.clone();

        let accept_callback = self.clone();
        let accept_path = request_path.to_string();
        picker.connect_accept(move |paths| {
            let selected = match mode {
                ChooserMode::Save => paths.into_iter().take(1).collect::<Vec<_>>(),
                ChooserMode::SaveFiles => {
                    let Some(folder) = paths.first() else {
                        accept_callback.finish_request(
                            &accept_path,
                            RESPONSE_ERROR,
                            empty_results(),
                            false,
                        );
                        return;
                    };
                    save_files_paths(folder, &files)
                }
                ChooserMode::Open => paths,
            };
            match results_for_paths(&selected, selected_filter.as_ref()) {
                Some(results) => {
                    accept_callback.finish_request(&accept_path, RESPONSE_SUCCESS, results, false)
                }
                None => accept_callback.finish_request(
                    &accept_path,
                    RESPONSE_ERROR,
                    empty_results(),
                    false,
                ),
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
        if close_ui && let Some(picker) = &request.picker {
            picker.close();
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

    fn byte_array(bytes: &[u8]) -> glib::Variant {
        bytes.to_vec().to_variant()
    }

    fn filter_list(filters: &[(&str, &[(u32, &str)])]) -> glib::Variant {
        let converted: Vec<(String, Vec<(u32, String)>)> = filters
            .iter()
            .map(|(label, entries)| {
                (
                    (*label).to_string(),
                    entries
                        .iter()
                        .map(|(kind, value)| (*kind, (*value).to_string()))
                        .collect(),
                )
            })
            .collect();
        converted.to_variant()
    }

    fn single_filter(label: &str, entries: &[(u32, &str)]) -> glib::Variant {
        (
            label.to_string(),
            entries
                .iter()
                .map(|(kind, value)| (*kind, (*value).to_string()))
                .collect::<Vec<_>>(),
        )
            .to_variant()
    }

    #[test]
    fn open_options_parse_flags_and_byte_paths() {
        let mut options = HashMap::new();
        options.insert("accept_label".to_string(), "Select".to_variant());
        options.insert("modal".to_string(), false.to_variant());
        options.insert("multiple".to_string(), true.to_variant());
        options.insert("directory".to_string(), false.to_variant());
        options.insert("current_folder".to_string(), byte_array(b"/tmp/docs\0"));
        let parsed = ChooserOptions::parse(&options, ChooserMode::Open);
        assert_eq!(parsed.accept_label.as_deref(), Some("Select"));
        assert!(!parsed.modal);
        assert!(parsed.multiple);
        assert!(!parsed.directory);
        assert_eq!(parsed.current_folder, Some(PathBuf::from("/tmp/docs")));
        assert_eq!(
            parsed.initial_folder(ChooserMode::Open),
            Some(PathBuf::from("/tmp/docs"))
        );
        assert!(parsed.initial_name(ChooserMode::Open).is_none());
    }

    #[test]
    fn options_default_to_modal_single_file() {
        let parsed = ChooserOptions::parse(&HashMap::new(), ChooserMode::Open);
        assert!(parsed.modal);
        assert!(!parsed.multiple);
        assert!(!parsed.directory);
        assert!(parsed.filters.is_empty());
        assert!(parsed.current_filter.is_none());
    }

    #[test]
    fn current_folder_preserves_non_utf8_and_stops_at_nul() {
        let raw = b"/tmp/na\xffme\0ignored";
        let parsed_path = bytes_to_path(raw).expect("path");
        use std::os::unix::ffi::OsStrExt;
        assert_eq!(parsed_path.as_os_str().as_bytes(), b"/tmp/na\xffme");
        assert!(bytes_to_path(b"\0").is_none());
        assert!(bytes_to_path(b"").is_none());
    }

    #[test]
    fn save_options_prefer_current_file_folder_and_name() {
        let mut options = HashMap::new();
        options.insert("current_folder".to_string(), byte_array(b"/tmp/fallback\0"));
        options.insert(
            "current_file".to_string(),
            byte_array(b"/home/user/old.txt\0"),
        );
        options.insert("current_name".to_string(), "new.txt".to_variant());
        let parsed = ChooserOptions::parse(&options, ChooserMode::Save);
        assert_eq!(
            parsed.initial_folder(ChooserMode::Save),
            Some(PathBuf::from("/home/user"))
        );
        assert_eq!(
            parsed.initial_name(ChooserMode::Save).as_deref(),
            Some("new.txt")
        );

        options.remove("current_name");
        let parsed = ChooserOptions::parse(&options, ChooserMode::Save);
        assert_eq!(
            parsed.initial_name(ChooserMode::Save).as_deref(),
            Some("old.txt")
        );
    }

    #[test]
    fn save_file_without_current_file_falls_back_to_current_folder() {
        let mut options = HashMap::new();
        options.insert("current_folder".to_string(), byte_array(b"/tmp/out\0"));
        let parsed = ChooserOptions::parse(&options, ChooserMode::Save);
        assert_eq!(
            parsed.initial_folder(ChooserMode::Save),
            Some(PathBuf::from("/tmp/out"))
        );
        assert!(parsed.initial_name(ChooserMode::Save).is_none());
    }

    #[test]
    fn save_files_decodes_names_in_order() {
        let files = vec![b"one.txt\0".to_vec(), b"two \xff.bin\0".to_vec()];
        let mut options = HashMap::new();
        options.insert("files".to_string(), files.to_variant());
        let parsed = ChooserOptions::parse(&options, ChooserMode::SaveFiles);
        assert_eq!(parsed.files.len(), 2);
        let paths = save_files_paths(Path::new("/tmp/dest"), &parsed.files);
        use std::os::unix::ffi::OsStrExt;
        assert_eq!(paths.len(), 2);
        assert_eq!(paths[0], PathBuf::from("/tmp/dest/one.txt"));
        assert_eq!(paths[1].as_os_str().as_bytes(), b"/tmp/dest/two \xff.bin");
        let fallback = save_files_paths(Path::new("/tmp/dest"), &[]);
        assert_eq!(fallback, vec![PathBuf::from("/tmp/dest")]);
    }

    #[test]
    fn filters_convert_globs_and_mime_types() {
        let mut options = HashMap::new();
        options.insert(
            "filters".to_string(),
            filter_list(&[
                ("Images", &[(0, "*.png"), (1, "image/jpeg"), (0, "*.png")]),
                ("Audio", &[(1, "audio/*")]),
                ("Unknown", &[(1, "application/x-unknown")]),
            ]),
        );
        let parsed = ChooserOptions::parse(&options, ChooserMode::Open);
        assert_eq!(parsed.filters.len(), 3);
        let images = parsed.filters[0].to_tupai();
        assert_eq!(images.label, "Images");
        assert_eq!(images.patterns, vec!["*.png", "*.jpg", "*.jpeg"]);
        let audio = parsed.filters[1].to_tupai();
        assert!(audio.patterns.contains(&"*.mp3".to_string()));
        assert!(audio.patterns.contains(&"*.flac".to_string()));
        // Unconvertible MIME filters still admit everything (advisory filter).
        assert_eq!(parsed.filters[2].to_tupai().patterns, vec!["*"]);
    }

    #[test]
    fn current_filter_matches_listed_filter_or_applies_alone() {
        let mut options = HashMap::new();
        options.insert(
            "filters".to_string(),
            filter_list(&[("Images", &[(0, "*.png")]), ("Text", &[(0, "*.txt")])]),
        );
        options.insert(
            "current_filter".to_string(),
            single_filter("Text", &[(0, "*.txt")]),
        );
        let parsed = ChooserOptions::parse(&options, ChooserMode::Open);
        let (filters, index) = parsed.resolved_filters();
        assert_eq!(filters.len(), 2);
        assert_eq!(index, Some(1));

        // Without current_filter the first filter is active.
        options.remove("current_filter");
        let parsed = ChooserOptions::parse(&options, ChooserMode::Open);
        assert_eq!(parsed.resolved_filters().1, Some(0));

        // With no filters list, current_filter applies unconditionally.
        let mut alone = HashMap::new();
        alone.insert(
            "current_filter".to_string(),
            single_filter("Markdown", &[(0, "*.md")]),
        );
        let parsed = ChooserOptions::parse(&alone, ChooserMode::Open);
        let (filters, index) = parsed.resolved_filters();
        assert_eq!(filters.len(), 1);
        assert_eq!(filters[0].label, "Markdown");
        assert_eq!(index, Some(0));
    }

    #[test]
    fn portal_filter_variant_round_trips_as_tuple() {
        let filter = PortalFilter {
            label: "Docs".to_string(),
            entries: vec![(0, "*.md".to_string()), (1, "text/plain".to_string())],
        };
        let variant = filter.to_variant();
        assert_eq!(variant.type_().as_str(), "(sa(us))");
        let decoded = parse_filter(&variant).expect("round trip");
        assert_eq!(decoded, filter);
    }

    #[test]
    fn file_uris_encode_and_decode() {
        let paths = [
            PathBuf::from("/tmp/plain.txt"),
            PathBuf::from("/tmp/with space/naïve.md"),
            PathBuf::from("/tmp/percent%#?.txt"),
        ];
        for path in paths {
            let uri = path_to_uri(&path).expect("uri");
            assert!(uri.starts_with("file://"), "unexpected URI {uri}");
            assert_eq!(uri_to_path(&uri), Some(path));
        }
        assert!(uri_to_path("https://example.invalid/x").is_none());
    }

    #[test]
    fn non_utf8_path_uri_round_trips() {
        let path = bytes_to_path(b"/tmp/na\xffme\0").expect("non-utf8 path");
        let uri = path_to_uri(&path).expect("uri");
        assert!(uri.starts_with("file://"));
        assert_eq!(uri_to_path(&uri), Some(path));
    }

    #[test]
    fn results_carry_uris_and_optional_current_filter() {
        let filter = PortalFilter {
            label: "Text".to_string(),
            entries: vec![(0, "*.txt".to_string())],
        };
        let paths = vec![PathBuf::from("/tmp/a.txt"), PathBuf::from("/tmp/b.txt")];
        let results = results_for_paths(&paths, Some(&filter)).expect("results");
        let uris = results["uris"].get::<Vec<String>>().expect("uris array");
        assert_eq!(uris.len(), 2);
        assert!(uris.iter().all(|uri| uri.starts_with("file://")));
        assert_eq!(results["current_filter"].type_().as_str(), "(sa(us))");
        let without_filter = results_for_paths(&paths[..1], None).expect("results");
        assert!(!without_filter.contains_key("current_filter"));
        assert!(results_for_paths(&[], Some(&filter)).is_none());
    }

    #[test]
    fn malformed_filters_are_ignored() {
        let mut options = HashMap::new();
        options.insert("filters".to_string(), "not-a-filter".to_variant());
        options.insert("current_filter".to_string(), 42u32.to_variant());
        options.insert("current_folder".to_string(), "not-bytes".to_variant());
        let parsed = ChooserOptions::parse(&options, ChooserMode::Open);
        assert!(parsed.filters.is_empty());
        assert!(parsed.current_filter.is_none());
        assert!(parsed.current_folder.is_none());
    }
}
