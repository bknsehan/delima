//! Fast, fully Tupai-styled file picker.
//!
//! Built on [`TupaiDialog`] so a picker opens with the same rounded chrome,
//! glass header and opaque footer as every other Tupai dialog, without ever
//! touching `gtk::FileDialog` or the `xdg-desktop-portal` FileChooser.
//!
//! Directory reads happen on GIO's blocking pool and are guarded by a
//! generation token plus a cancellable; the GTK thread only ever swaps a
//! completed listing into the `ListView`. A debounced `gio::FileMonitor` keeps
//! the visible folder live.

use std::cell::{Cell, RefCell};
use std::cmp::Ordering;
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gtk::gio;
use gtk::gio::prelude::*;
use gtk::glib::{self, BoxedAnyObject};
use gtk::prelude::*;
use gtk::{
    Box as GtkBox, Button, Entry, EventControllerKey, Image, Label, ListItem, ListView,
    MultiSelection, Orientation, SearchEntry, SignalListItemFactory, Stack, ToggleButton, Window,
    pango,
};

use crate::dialog::{TupaiDialog, scrolled};
use crate::mounts;
use crate::sidebar::{SidebarItem, TupaiSidebar};

/// What the picker returns.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TupaiFilePickerMode {
    /// Select one or more files.
    OpenFiles,
    /// Select one or more directories (or the current directory).
    OpenFolders,
    /// Return one path: the typed name joined to the current directory.
    SaveFile,
}

/// A named collection of glob patterns.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TupaiFileFilter {
    /// Human-readable filter label.
    pub label: String,
    /// Glob patterns such as `["*.png", "*.jpg"]`.
    pub patterns: Vec<String>,
}

/// A fast, Tupai-styled file picker dialog.
#[derive(Clone)]
pub struct TupaiFilePicker {
    inner: Rc<Inner>,
}

type AcceptCallback = Rc<dyn Fn(Vec<PathBuf>)>;
type CancelCallback = Rc<dyn Fn()>;

/// Unlike the widgets it drives, the callback-once guard is pure Rust so it
/// can be exercised without a display.
struct Callbacks {
    accept: RefCell<Option<AcceptCallback>>,
    cancel: RefCell<Option<CancelCallback>>,
    fired: Cell<bool>,
}

impl Callbacks {
    fn new() -> Self {
        Self {
            accept: RefCell::new(None),
            cancel: RefCell::new(None),
            fired: Cell::new(false),
        }
    }

    fn set_accept<F: Fn(Vec<PathBuf>) + 'static>(&self, callback: F) {
        *self.accept.borrow_mut() = Some(Rc::new(callback));
    }

    fn set_cancel<F: Fn() + 'static>(&self, callback: F) {
        *self.cancel.borrow_mut() = Some(Rc::new(callback));
    }

    fn reset(&self) {
        self.fired.set(false);
    }

    /// Returns true when the accept callback was actually delivered.
    fn fire_accept(&self, paths: Vec<PathBuf>) -> bool {
        if self.fired.replace(true) {
            return false;
        }
        let callback = self.accept.borrow().clone();
        if let Some(callback) = callback {
            callback(paths);
        }
        true
    }

    /// Returns true when the cancel callback was actually delivered.
    fn fire_cancel(&self) -> bool {
        if self.fired.replace(true) {
            return false;
        }
        let callback = self.cancel.borrow().clone();
        if let Some(callback) = callback {
            callback();
        }
        true
    }
}

/// One row in the picker's listing.
#[derive(Clone, Debug)]
struct FileEntry {
    name: String,
    path: PathBuf,
    is_dir: bool,
    size: u64,
    modified: i64,
    extension: String,
    content_type: Option<glib::GString>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum HistoryAction {
    Push,
    Replace,
    Keep,
}

/// A single selectable row of the dialog's 224px sidebar.
struct Inner {
    dialog: TupaiDialog,
    window: Window,
    mode: TupaiFilePickerMode,

    back_button: Button,
    forward_button: Button,
    up_button: Button,
    crumbs_box: GtkBox,
    path_stack: Stack,
    location_entry: Entry,
    search_entry: SearchEntry,
    hidden_toggle: ToggleButton,
    list: ListView,
    store: gio::ListStore,
    selection: MultiSelection,
    status_label: Label,
    name_entry: Entry,
    accept_button: Button,
    cancel_button: Button,
    places: Vec<(PathBuf, SidebarItem)>,
    sidebar: TupaiSidebar,
    devices: RefCell<Vec<(PathBuf, SidebarItem)>>,
    volumes: gio::VolumeMonitor,
    volume_handlers: RefCell<Vec<glib::SignalHandlerId>>,

    current_dir: RefCell<PathBuf>,
    history: RefCell<Vec<PathBuf>>,
    history_index: Cell<usize>,
    entries: RefCell<Vec<FileEntry>>,
    filters: RefCell<Vec<TupaiFileFilter>>,
    native_filters: RefCell<Vec<gtk::FileFilter>>,
    filter_picker: gtk::DropDown,
    active_filter: Cell<Option<usize>>,
    query: RefCell<String>,
    initial_folder: RefCell<Option<PathBuf>>,
    initialized: Cell<bool>,
    show_hidden: Cell<bool>,
    select_multiple: Cell<bool>,
    location_mode: Cell<bool>,
    updating_hidden: Cell<bool>,
    selection_guard: Cell<bool>,

    generation: Cell<u64>,
    cancellable: RefCell<Option<gio::Cancellable>>,
    monitor: RefCell<Option<gio::FileMonitor>>,
    monitor_generation: Cell<u64>,

    callbacks: Callbacks,
    /// Keeps the dialog alive between `present()` and close: callers build a
    /// local picker, register callbacks, call `present()` and drop it.
    self_hold: RefCell<Option<Rc<Inner>>>,
}

impl TupaiFilePicker {
    /// Builds a picker owned by `parent` (optional) in `mode`.
    pub fn new(parent: Option<&impl IsA<Window>>, mode: TupaiFilePickerMode) -> Self {
        let title = match mode {
            TupaiFilePickerMode::OpenFiles => "Open File",
            TupaiFilePickerMode::OpenFolders => "Select Folder",
            TupaiFilePickerMode::SaveFile => "Save File",
        };
        let dialog = TupaiDialog::new(parent, title, 880, 640);
        dialog.window().set_modal(true);
        dialog.set_min_size(640, 420);

        let sidebar = TupaiSidebar::new();
        sidebar.add_brand("Files", "Browse");
        sidebar.add_heading("Places");
        let home = glib::home_dir();
        let place_data: [(&str, &str, PathBuf); 8] = [
            ("Home", "user-home-symbolic", home.clone()),
            ("Desktop", "user-desktop-symbolic", home.join("Desktop")),
            (
                "Documents",
                "folder-documents-symbolic",
                home.join("Documents"),
            ),
            (
                "Downloads",
                "folder-download-symbolic",
                home.join("Downloads"),
            ),
            ("Projects", "folder-code-symbolic", home.join("Projects")),
            (
                "Pictures",
                "folder-pictures-symbolic",
                home.join("Pictures"),
            ),
            ("Music", "folder-music-symbolic", home.join("Music")),
            ("Videos", "folder-videos-symbolic", home.join("Videos")),
        ];
        let mut places = Vec::with_capacity(place_data.len());
        for (label, icon, path) in place_data {
            let item = sidebar.add_item(icon, label);
            places.push((path, item));
        }
        sidebar.add_heading("Devices");
        sidebar.widget().set_vexpand(true);

        // Main column: toolbar, column headings, listing, status, save name.
        let main = GtkBox::new(Orientation::Vertical, 0);
        main.set_hexpand(true);
        main.set_vexpand(true);

        let toolbar = GtkBox::new(Orientation::Horizontal, 4);
        toolbar.add_css_class("tupai-toolbar");
        toolbar.add_css_class("tupai-picker-toolbar");

        let back_button = nav_button("go-previous-symbolic", "Back");
        let forward_button = nav_button("go-next-symbolic", "Forward");
        let up_button = nav_button("go-up-symbolic", "Up");

        let crumbs_box = GtkBox::new(Orientation::Horizontal, 0);
        crumbs_box.add_css_class("tupai-breadcrumbs");
        crumbs_box.set_halign(gtk::Align::Start);
        let crumb_scroller = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vscrollbar_policy(gtk::PolicyType::Never)
            .min_content_width(96)
            .hexpand(true)
            .child(&crumbs_box)
            .build();
        crumb_scroller.set_propagate_natural_height(true);

        let location_entry = Entry::new();
        location_entry.add_css_class("tupai-location");
        location_entry.set_hexpand(true);
        location_entry.set_placeholder_text(Some("Type a path and press Enter"));

        let path_stack = Stack::new();
        path_stack.set_hexpand(true);
        path_stack.set_transition_type(gtk::StackTransitionType::None);
        path_stack.add_named(&crumb_scroller, Some("crumbs"));
        path_stack.add_named(&location_entry, Some("entry"));
        path_stack.set_visible_child_name("crumbs");

        let search_entry = SearchEntry::new();
        search_entry.add_css_class("tupai-filter");
        search_entry.set_placeholder_text(Some("Filter files"));
        search_entry.set_width_chars(14);
        search_entry.set_max_width_chars(24);

        let hidden_toggle = ToggleButton::builder()
            .icon_name(hidden_icon(false))
            .tooltip_text(hidden_tooltip(false))
            .has_frame(false)
            .build();
        hidden_toggle.add_css_class("tupai-flat");

        toolbar.append(&back_button);
        toolbar.append(&forward_button);
        toolbar.append(&up_button);
        toolbar.append(&path_stack);
        toolbar.append(&search_entry);
        let new_folder = nav_button("folder-new-symbolic", "New Folder (Ctrl+Shift+N)");
        toolbar.append(&new_folder);
        toolbar.append(&hidden_toggle);

        let column_header = GtkBox::new(Orientation::Horizontal, 10);
        column_header.add_css_class("tupai-picker-header");
        let icon_spacer = GtkBox::new(Orientation::Horizontal, 0);
        icon_spacer.set_size_request(16, -1);
        let name_heading = Label::new(Some("Name"));
        name_heading.add_css_class("tupai-caption");
        name_heading.set_hexpand(true);
        name_heading.set_halign(gtk::Align::Start);
        let size_heading = Label::new(Some("Size"));
        size_heading.add_css_class("tupai-caption");
        size_heading.set_width_chars(9);
        size_heading.set_halign(gtk::Align::End);
        let modified_heading = Label::new(Some("Modified"));
        modified_heading.add_css_class("tupai-caption");
        modified_heading.set_width_chars(17);
        modified_heading.set_halign(gtk::Align::End);
        column_header.append(&icon_spacer);
        column_header.append(&name_heading);
        column_header.append(&size_heading);
        column_header.append(&modified_heading);

        let store = gio::ListStore::new::<BoxedAnyObject>();
        let selection = MultiSelection::new(Some(store.clone()));
        let list = ListView::new(Some(selection.clone()), None::<SignalListItemFactory>);
        list.add_css_class("tupai-file-list");
        list.set_single_click_activate(false);
        list.set_factory(Some(&list_factory()));

        let list_scroller = scrolled(&list);
        list_scroller.add_css_class("tupai-picker-scroll");
        list_scroller.set_min_content_height(160);

        let status_label = Label::new(None);
        status_label.add_css_class("tupai-caption");
        status_label.set_halign(gtk::Align::Start);
        status_label.set_wrap(true);
        status_label.set_margin_start(10);
        status_label.set_margin_end(10);
        status_label.set_margin_top(4);
        status_label.set_margin_bottom(4);
        status_label.set_visible(false);

        let name_bar = GtkBox::new(Orientation::Horizontal, 8);
        name_bar.add_css_class("tupai-picker-name-bar");
        name_bar.set_visible(mode == TupaiFilePickerMode::SaveFile);
        let name_label = Label::new(Some("Name"));
        name_label.add_css_class("tupai-caption");
        let name_entry = Entry::new();
        name_entry.set_hexpand(true);
        name_entry.set_placeholder_text(Some("File name"));
        name_bar.append(&name_label);
        name_bar.append(&name_entry);

        main.append(&toolbar);
        main.append(&column_header);
        main.append(&list_scroller);
        main.append(&status_label);
        main.append(&name_bar);
        let filter_picker = gtk::DropDown::from_strings(&[]);
        filter_picker.set_visible(false);
        filter_picker.update_property(&[gtk::accessible::Property::Label("File type")]);
        main.append(&filter_picker);

        let split = GtkBox::new(Orientation::Horizontal, 0);
        split.set_vexpand(true);
        split.append(sidebar.widget());
        split.append(&main);
        dialog.content().append(&split);

        let cancel_button = Button::with_label("Cancel");
        cancel_button.add_css_class("tupai-secondary");
        let accept_button = Button::with_label(match mode {
            TupaiFilePickerMode::SaveFile => "Save",
            _ => "Open",
        });
        accept_button.add_css_class("tupai-primary");
        dialog.add_action(&cancel_button);
        dialog.add_action(&accept_button);

        let window = dialog.window().clone();
        let inner = Rc::new(Inner {
            dialog,
            window,
            mode,
            back_button,
            forward_button,
            up_button,
            crumbs_box,
            path_stack,
            location_entry,
            search_entry,
            hidden_toggle,
            list,
            store,
            selection,
            status_label,
            name_entry,
            accept_button,
            cancel_button,
            places,
            sidebar,
            devices: RefCell::new(Vec::new()),
            volumes: gio::VolumeMonitor::get(),
            volume_handlers: RefCell::new(Vec::new()),
            current_dir: RefCell::new(PathBuf::new()),
            history: RefCell::new(Vec::new()),
            history_index: Cell::new(0),
            entries: RefCell::new(Vec::new()),
            filters: RefCell::new(Vec::new()),
            native_filters: RefCell::new(Vec::new()),
            filter_picker,
            active_filter: Cell::new(None),
            query: RefCell::new(String::new()),
            initial_folder: RefCell::new(None),
            initialized: Cell::new(false),
            show_hidden: Cell::new(false),
            select_multiple: Cell::new(false),
            location_mode: Cell::new(false),
            updating_hidden: Cell::new(false),
            selection_guard: Cell::new(false),
            generation: Cell::new(0),
            cancellable: RefCell::new(None),
            monitor: RefCell::new(None),
            monitor_generation: Cell::new(0),
            callbacks: Callbacks::new(),
            self_hold: RefCell::new(None),
        });
        inner.wire();
        let weak = Rc::downgrade(&inner);
        new_folder.connect_clicked(move |_| {
            if let Some(inner) = weak.upgrade() {
                inner.new_folder();
            }
        });
        inner.refresh_devices();
        for signal in [
            "volume-added",
            "volume-removed",
            "mount-added",
            "mount-changed",
            "mount-removed",
        ] {
            let weak = Rc::downgrade(&inner);
            let id = inner.volumes.connect_local(signal, false, move |_| {
                if let Some(inner) = weak.upgrade() {
                    inner.refresh_devices();
                }
                None
            });
            inner.volume_handlers.borrow_mut().push(id);
        }
        Self { inner }
    }

    /// Overrides the dialog title.
    pub fn set_title(&self, title: &str) -> &Self {
        self.inner.dialog.set_title(title);
        self
    }

    /// Sets the folder shown on first open.
    pub fn set_initial_folder(&self, path: &Path) -> &Self {
        *self.inner.initial_folder.borrow_mut() = Some(path.to_path_buf());
        self
    }

    /// Sets the prefilled save name.
    pub fn set_initial_name(&self, name: &str) -> &Self {
        self.inner.name_entry.set_text(name);
        self
    }

    /// Replaces the glob filter set. Folders always remain visible.
    pub fn set_filters(&self, filters: &[TupaiFileFilter]) -> &Self {
        *self.inner.filters.borrow_mut() = filters.to_vec();
        if self
            .inner
            .active_filter
            .get()
            .is_some_and(|index| index >= filters.len())
        {
            self.inner.active_filter.set(None);
        }
        self.inner.refresh_view();
        self
    }

    /// Adds a file type picker for portal filters. The last row admits all files.
    pub fn set_native_filters(&self, filters: Vec<gtk::FileFilter>, active: Option<usize>) {
        let labels: Vec<_> = filters.iter().map(|filter| filter.name().unwrap_or_default()).collect();
        let mut labels: Vec<_> = labels.iter().map(glib::GString::as_str).collect();
        labels.push("All files");
        let active = active.filter(|index| *index < filters.len());
        let selected = active.unwrap_or(0);
        let picker = &self.inner.filter_picker;
        picker.set_visible(!filters.is_empty());
        *self.inner.native_filters.borrow_mut() = filters;
        picker.set_model(Some(&gtk::StringList::new(&labels)));
        picker.set_selected(selected as u32);
        self.inner.active_filter.set(Some(selected));
        self.inner.refresh_view();
    }

    /// Calls the handler with the accepted paths and the current file type.
    pub fn connect_accept_with_filter<F: Fn(Vec<PathBuf>, Option<usize>) + 'static>(&self, callback: F) {
        let weak = Rc::downgrade(&self.inner);
        self.connect_accept(move |paths| {
            if let Some(inner) = weak.upgrade() {
                callback(paths, inner.active_filter.get());
            }
        });
    }

    /// Limits the listing to the filter at `index`.
    ///
    /// Without a selected filter every configured filter is active together.
    /// Out-of-range indexes clear the selection.
    pub fn set_current_filter(&self, index: Option<usize>) -> &Self {
        let valid = index.filter(|index| *index < self.inner.filters.borrow().len());
        self.inner.active_filter.set(valid);
        self.inner.refresh_view();
        self
    }

    /// Index of the filter currently selected, if any.
    #[must_use]
    pub fn current_filter(&self) -> Option<usize> {
        self.inner.active_filter.get()
    }

    /// Overrides the accept button label.
    pub fn set_accept_label(&self, label: &str) -> &Self {
        self.inner.accept_button.set_label(label);
        self
    }

    /// Sets whether the picker window is modal.
    pub fn set_modal(&self, modal: bool) -> &Self {
        self.inner.window.set_modal(modal);
        self
    }

    /// Allows more than one selection in open modes.
    pub fn set_select_multiple(&self, multiple: bool) -> &Self {
        self.inner.select_multiple.set(multiple);
        if !multiple {
            self.inner.collapse_selection();
        }
        self
    }

    /// Shows or hides dotfiles.
    pub fn set_show_hidden(&self, show: bool) -> &Self {
        self.inner.set_show_hidden_state(show);
        self
    }

    /// Registers the accept callback.
    pub fn connect_accept<F: Fn(Vec<PathBuf>) + 'static>(&self, callback: F) -> &Self {
        self.inner.callbacks.set_accept(callback);
        self
    }

    /// Registers the cancel callback.
    pub fn connect_cancel<F: Fn() + 'static>(&self, callback: F) -> &Self {
        self.inner.callbacks.set_cancel(callback);
        self
    }

    /// The picker's toplevel window, for callers that need to reassert its
    /// size after presentation under X11 window managers.
    #[must_use]
    pub fn window(&self) -> &Window {
        &self.inner.window
    }

    /// Shows the picker, applying the initial folder on first presentation.
    pub fn present(&self) {
        self.inner.present();
    }

    /// Closes the picker (firing cancel if nothing has fired yet).
    pub fn close(&self) {
        self.inner.request_close();
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        for id in self.volume_handlers.get_mut().drain(..) {
            self.volumes.disconnect(id);
        }
    }
}

impl Inner {
    fn wire(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.filter_picker.connect_selected_notify(move |picker| {
            if let Some(inner) = weak.upgrade() {
                inner.active_filter.set(Some(picker.selected() as usize));
                inner.refresh_view();
            }
        });
        {
            let weak = Rc::downgrade(self);
            self.window.connect_close_request(move |_| {
                if let Some(inner) = weak.upgrade() {
                    inner.callbacks.fire_cancel();
                    inner.self_hold.borrow_mut().take();
                }
                glib::Propagation::Proceed
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.back_button.connect_clicked(move |_| {
                if let Some(inner) = weak.upgrade() {
                    inner.go_back();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.forward_button.connect_clicked(move |_| {
                if let Some(inner) = weak.upgrade() {
                    inner.go_forward();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.up_button.connect_clicked(move |_| {
                if let Some(inner) = weak.upgrade() {
                    inner.go_up();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.cancel_button.connect_clicked(move |_| {
                if let Some(inner) = weak.upgrade() {
                    inner.request_close();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.accept_button.connect_clicked(move |_| {
                if let Some(inner) = weak.upgrade() {
                    inner.accept_action();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.location_entry.connect_activate(move |_| {
                if let Some(inner) = weak.upgrade() {
                    inner.navigate_from_location();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.search_entry.connect_search_changed(move |entry| {
                if let Some(inner) = weak.upgrade() {
                    let text = entry.text().to_string();
                    *inner.query.borrow_mut() = text;
                    inner.refresh_view();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.hidden_toggle.connect_toggled(move |toggle| {
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                if inner.updating_hidden.get() {
                    return;
                }
                let active = toggle.is_active();
                inner.show_hidden.set(active);
                toggle.set_icon_name(hidden_icon(active));
                toggle.set_tooltip_text(Some(hidden_tooltip(active)));
                inner.refresh_view();
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.selection
                .connect_selection_changed(move |selection, position, n_items| {
                    let Some(inner) = weak.upgrade() else {
                        return;
                    };
                    if inner.selection_guard.get() || inner.select_multiple.get() {
                        return;
                    }
                    if n_items > 0
                        && selection.selection().size() > 1
                        && selection.is_selected(position)
                    {
                        inner.selection_guard.set(true);
                        selection.select_item(position, true);
                        inner.selection_guard.set(false);
                    }
                });
        }
        {
            let weak = Rc::downgrade(self);
            self.list.connect_activate(move |_, position| {
                if let Some(inner) = weak.upgrade() {
                    inner.activate_row(position);
                }
            });
        }
        {
            let items: Vec<(PathBuf, SidebarItem)> = self
                .places
                .iter()
                .map(|(path, item)| (path.clone(), item.clone()))
                .collect();
            for (path, item) in items {
                let weak = Rc::downgrade(self);
                item.connect_activated(move || {
                    if let Some(inner) = weak.upgrade() {
                        inner.open_dir(path.clone(), HistoryAction::Push);
                    }
                });
            }
        }
        {
            let keys = EventControllerKey::new();
            keys.set_propagation_phase(gtk::PropagationPhase::Capture);
            let weak = Rc::downgrade(self);
            keys.connect_key_pressed(move |_, keyval, _, state| {
                let Some(inner) = weak.upgrade() else {
                    return glib::Propagation::Proceed;
                };
                let ctrl = state.contains(gtk::gdk::ModifierType::CONTROL_MASK);
                let alt = state.contains(gtk::gdk::ModifierType::ALT_MASK);
                use gtk::gdk::Key;
                if keyval == Key::Escape {
                    inner.request_close();
                    return glib::Propagation::Stop;
                }
                if ctrl
                    && !alt
                    && state.contains(gtk::gdk::ModifierType::SHIFT_MASK)
                    && matches!(keyval, Key::n | Key::N)
                {
                    inner.new_folder();
                    return glib::Propagation::Stop;
                }
                if ctrl && !alt && keyval == Key::l {
                    inner.toggle_location();
                    return glib::Propagation::Stop;
                }
                if ctrl && !alt && keyval == Key::h {
                    let next = !inner.show_hidden.get();
                    inner.set_show_hidden_state(next);
                    return glib::Propagation::Stop;
                }
                if alt && !ctrl && keyval == Key::Left {
                    inner.go_back();
                    return glib::Propagation::Stop;
                }
                if alt && !ctrl && keyval == Key::Right {
                    inner.go_forward();
                    return glib::Propagation::Stop;
                }
                if alt && !ctrl && keyval == Key::Up {
                    inner.go_up();
                    return glib::Propagation::Stop;
                }
                if matches!(keyval, Key::Return | Key::ISO_Enter | Key::KP_Enter) {
                    if gtk::prelude::GtkWindowExt::focus(&inner.window)
                        .is_some_and(|widget| widget.is::<Button>())
                    {
                        return glib::Propagation::Proceed;
                    }
                    inner.handle_enter();
                    return glib::Propagation::Stop;
                }
                glib::Propagation::Proceed
            });
            self.window.add_controller(keys);
        }
    }

    fn present(self: &Rc<Self>) {
        if !self.window.is_visible() {
            self.callbacks.reset();
        }
        if !self.initialized.get() {
            self.initialized.set(true);
            let start = self
                .initial_folder
                .borrow()
                .clone()
                .unwrap_or_else(glib::home_dir);
            self.open_dir(start, HistoryAction::Replace);
        }
        // Callers present a stack-local picker and let it drop; hold a strong
        // reference from the window until its close request releases it.
        *self.self_hold.borrow_mut() = Some(Rc::clone(self));
        self.dialog.present();
    }

    fn request_close(self: &Rc<Self>) {
        self.callbacks.fire_cancel();
        self.dialog.close();
    }

    fn open_dir(self: &Rc<Self>, path: PathBuf, action: HistoryAction) {
        let path = lexical_normalize(&path);
        match action {
            HistoryAction::Push => {
                let mut history = self.history.borrow_mut();
                let idx = self.history_index.get();
                if history.is_empty() {
                    history.push(path.clone());
                    self.history_index.set(0);
                } else if history.get(idx) != Some(&path) {
                    history.truncate(idx + 1);
                    history.push(path.clone());
                    self.history_index.set(history.len() - 1);
                }
            }
            HistoryAction::Replace => {
                let mut history = self.history.borrow_mut();
                let idx = self.history_index.get();
                if history.is_empty() {
                    history.push(path.clone());
                    self.history_index.set(0);
                } else if idx < history.len() {
                    history[idx] = path.clone();
                } else {
                    history.push(path.clone());
                    self.history_index.set(history.len() - 1);
                }
            }
            HistoryAction::Keep => {}
        }
        *self.current_dir.borrow_mut() = path.clone();
        self.location_mode.set(false);
        self.update_path_bar();
        self.update_nav_buttons();
        self.load_directory(path);
    }

    fn refresh_devices(self: &Rc<Self>) {
        let aliases = mounts::load_aliases(&glib::user_config_dir());
        let devices = mounts::list_devices(&aliases);
        let mut rows = self.devices.borrow_mut();
        for (_, item) in rows.drain(..) {
            self.sidebar.remove_item(&item);
        }
        // Keep Root accessible even when / is an overlay filtered out of Devices.
        if !devices
            .iter()
            .any(|device| device.mount.mount_point == Path::new("/"))
        {
            let item = self.sidebar.add_item("drive-harddisk-symbolic", "Root");
            let weak = Rc::downgrade(self);
            item.connect_activated(move || {
                if let Some(inner) = weak.upgrade() {
                    inner.open_dir(PathBuf::from("/"), HistoryAction::Push);
                }
            });
            rows.push((PathBuf::from("/"), item));
        }
        for device in devices {
            let mount = device.mount;
            let item = self.sidebar.add_item(
                mounts::device_icon_for(device.kind, &mount.filesystem),
                aliases.display_label(&mount),
            );
            let path = mount.mount_point.clone();
            let weak = Rc::downgrade(self);
            if device.mounted {
                item.widget()
                    .set_tooltip_text(Some(&path.to_string_lossy()));
                item.set_selected(path == *self.current_dir.borrow());
                item.connect_activated(move || {
                    if let Some(inner) = weak.upgrade() {
                        inner.open_dir(mount.mount_point.clone(), HistoryAction::Push);
                    }
                });
            } else {
                item.widget().set_tooltip_text(Some("Mount and open"));
                item.connect_activated(move || {
                    if let Some(inner) = weak.upgrade() {
                        inner.open_volume(&mount);
                    }
                });
            }
            rows.push((path, item));
        }
    }

    fn open_volume(self: &Rc<Self>, mount: &mounts::Mount) {
        let Some(volume) = mounts::find_volume_for(mount) else {
            self.status_label
                .set_text("This volume is no longer available.");
            self.status_label.set_visible(true);
            return;
        };
        if let Some(path) = volume.get_mount().and_then(|m| m.root().path()) {
            self.open_dir(path, HistoryAction::Push);
            return;
        }
        let weak = Rc::downgrade(self);
        let target = volume.clone();
        volume.mount(
            gio::MountMountFlags::NONE,
            Some(&gtk::MountOperation::new(Some(&self.window))),
            gio::Cancellable::NONE,
            move |result| {
                let Some(inner) = weak.upgrade() else { return };
                if let Some(path) = target.get_mount().and_then(|m| m.root().path()) {
                    inner.open_dir(path, HistoryAction::Push);
                } else {
                    let message = result
                        .err()
                        .map(|e| e.to_string())
                        .unwrap_or_else(|| "Could not open this volume.".into());
                    inner.status_label.set_text(&message);
                    inner.status_label.set_visible(true);
                }
            },
        );
    }

    fn new_folder(self: &Rc<Self>) {
        let dialog = TupaiDialog::new(Some(&self.window), "New Folder", 380, 190);
        dialog.window().set_modal(true);
        dialog.window().set_destroy_with_parent(true);
        let name = Entry::new();
        name.set_placeholder_text(Some("Folder name"));
        name.set_activates_default(true);
        let error = Label::new(None);
        error.set_wrap(true);
        error.set_visible(false);
        let body = GtkBox::new(Orientation::Vertical, 8);
        body.set_margin_top(12);
        body.set_margin_start(12);
        body.set_margin_end(12);
        body.append(&name);
        body.append(&error);
        dialog.content().append(&body);
        let cancel = Button::with_label("Cancel");
        let create = Button::with_label("Create");
        create.add_css_class("tupai-primary");
        dialog.add_action(&cancel);
        dialog.add_action(&create);
        dialog.window().set_default_widget(Some(&create));
        let keys = EventControllerKey::new();
        let close = dialog.window().downgrade();
        keys.connect_key_pressed(move |_, key, _, _| {
            if key == gtk::gdk::Key::Escape
                && let Some(window) = close.upgrade()
            {
                window.close();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        dialog.window().add_controller(keys);
        let window = dialog.window().downgrade();
        cancel.connect_clicked(move |_| {
            if let Some(window) = window.upgrade() {
                window.close();
            }
        });
        let weak = Rc::downgrade(self);
        let window = dialog.window().downgrade();
        let parent = self.current_dir.borrow().clone();
        name.grab_focus();
        create.connect_clicked(move |_| {
            let (Some(inner), Some(window)) = (weak.upgrade(), window.upgrade()) else {
                return;
            };
            match create_folder(&parent, &name.text()) {
                Ok(path) => {
                    window.close();
                    inner.search_entry.set_text("");
                    inner.query.borrow_mut().clear();
                    inner.open_dir(path, HistoryAction::Push);
                }
                Err(message) => {
                    error.set_text(&message);
                    error.set_visible(true);
                    name.grab_focus();
                }
            }
        });
        dialog.present();
    }

    fn go_back(self: &Rc<Self>) {
        let idx = self.history_index.get();
        if idx == 0 {
            return;
        }
        let next = idx - 1;
        let path = self.history.borrow().get(next).cloned();
        if let Some(path) = path {
            self.history_index.set(next);
            self.open_dir(path, HistoryAction::Keep);
        }
    }

    fn go_forward(self: &Rc<Self>) {
        let idx = self.history_index.get();
        let next = idx + 1;
        let path = self.history.borrow().get(next).cloned();
        if let Some(path) = path {
            self.history_index.set(next);
            self.open_dir(path, HistoryAction::Keep);
        }
    }

    fn go_up(self: &Rc<Self>) {
        let current = self.current_dir.borrow().clone();
        if let Some(parent) = current.parent() {
            let parent = parent.to_path_buf();
            if parent != current {
                self.open_dir(parent, HistoryAction::Push);
            }
        }
    }

    fn toggle_location(self: &Rc<Self>) {
        if self.location_mode.get() {
            self.location_mode.set(false);
            self.update_path_bar();
        } else {
            self.location_mode.set(true);
            let current = self.current_dir.borrow().display().to_string();
            self.location_entry.set_text(&current);
            self.path_stack.set_visible_child_name("entry");
            self.location_entry.grab_focus();
            self.location_entry.select_region(0, -1);
        }
    }

    fn navigate_from_location(self: &Rc<Self>) {
        let text = self.location_entry.text().to_string();
        let base = self.current_dir.borrow().clone();
        if let Some(path) = resolve_typed_path(&base, &text) {
            self.open_dir(path, HistoryAction::Push);
        } else {
            self.location_entry.grab_focus();
        }
    }

    fn update_nav_buttons(self: &Rc<Self>) {
        let idx = self.history_index.get();
        let len = self.history.borrow().len();
        self.back_button.set_sensitive(idx > 0);
        self.forward_button.set_sensitive(idx + 1 < len);
        let current = self.current_dir.borrow();
        let has_parent = current
            .parent()
            .is_some_and(|parent| parent != current.as_path());
        self.up_button.set_sensitive(has_parent);
    }

    fn update_path_bar(self: &Rc<Self>) {
        if self.location_mode.get() {
            self.path_stack.set_visible_child_name("entry");
            return;
        }
        while let Some(child) = self.crumbs_box.first_child() {
            self.crumbs_box.remove(&child);
        }
        let path = self.current_dir.borrow().clone();
        let mut prefix = PathBuf::new();
        let mut first = true;
        for component in path.components() {
            match component {
                Component::RootDir => {
                    prefix.push("/");
                    self.append_crumb("/", prefix.clone(), &mut first);
                }
                Component::Prefix(part) => {
                    prefix.push(part.as_os_str());
                }
                Component::Normal(part) => {
                    prefix.push(part);
                    self.append_crumb(&part.to_string_lossy(), prefix.clone(), &mut first);
                }
                _ => {}
            }
        }
        if first {
            self.append_crumb("/", PathBuf::from("/"), &mut first);
        }
        self.path_stack.set_visible_child_name("crumbs");
        for (place_path, item) in self.places.iter().chain(self.devices.borrow().iter()) {
            item.set_selected(place_path == &path);
        }
    }

    fn append_crumb(self: &Rc<Self>, label: &str, target: PathBuf, first: &mut bool) {
        if !*first {
            let separator = Image::from_icon_name("go-next-symbolic");
            separator.add_css_class("tupai-crumb-separator");
            self.crumbs_box.append(&separator);
        }
        *first = false;
        let button = Button::with_label(label);
        button.add_css_class("tupai-flat");
        button.add_css_class("tupai-crumb");
        let weak = Rc::downgrade(self);
        button.connect_clicked(move |_| {
            if let Some(inner) = weak.upgrade() {
                inner.open_dir(target.clone(), HistoryAction::Push);
            }
        });
        self.crumbs_box.append(&button);
    }

    fn load_directory(self: &Rc<Self>, path: PathBuf) {
        let cancel = gio::Cancellable::new();
        if let Some(previous) = self.cancellable.replace(Some(cancel.clone())) {
            previous.cancel();
        }
        let generation = self.generation.get() + 1;
        self.generation.set(generation);
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let dir_for_read = path.clone();
            let dir_for_monitor = path;
            let result = gio::spawn_blocking(move || read_directory(&dir_for_read, &cancel)).await;
            let Ok(result) = result else {
                return;
            };
            let Some(inner) = weak.upgrade() else {
                return;
            };
            if inner.generation.get() != generation {
                return;
            }
            match result {
                Ok(entries) => {
                    *inner.entries.borrow_mut() = entries;
                    inner.status_label.set_visible(false);
                    inner.refresh_view();
                    inner.install_monitor(&dir_for_monitor);
                }
                Err(message) => {
                    inner.entries.borrow_mut().clear();
                    inner.refresh_view();
                    inner.status_label.set_label(&message);
                    inner.status_label.set_visible(true);
                    if let Some(old) = inner.monitor.borrow_mut().take() {
                        old.cancel();
                    }
                }
            }
        });
    }

    fn install_monitor(self: &Rc<Self>, dir: &Path) {
        if let Some(old) = self.monitor.borrow_mut().take() {
            old.cancel();
        }
        let Ok(monitor) = gio::File::for_path(dir)
            .monitor_directory(gio::FileMonitorFlags::WATCH_MOVES, gio::Cancellable::NONE)
        else {
            return;
        };
        let weak = Rc::downgrade(self);
        monitor.connect_changed(move |_, _, _, event| {
            if !event_triggers_reload(event) {
                return;
            }
            let Some(inner) = weak.upgrade() else {
                return;
            };
            let token = inner.monitor_generation.get() + 1;
            inner.monitor_generation.set(token);
            let weak = Rc::downgrade(&inner);
            glib::timeout_add_local_once(Duration::from_millis(120), move || {
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                if inner.monitor_generation.get() != token {
                    return;
                }
                let path = inner.current_dir.borrow().clone();
                inner.load_directory(path);
            });
        });
        *self.monitor.borrow_mut() = Some(monitor);
    }

    fn refresh_view(self: &Rc<Self>) {
        let visible = {
            let entries = self.entries.borrow();
            let query = self.query.borrow();
            let filters = self.filters.borrow();
            let active = selected_filter(&filters, self.active_filter.get());
            let mut visible = build_visible(&entries, self.show_hidden.get(), &query, active);
            if let Some(filter) = self.active_filter.get().and_then(|index| {
                self.native_filters.borrow().get(index).cloned()
            }) {
                visible.retain(|entry| native_filter_matches(&filter, entry));
            }
            visible
        };
        self.selection_guard.set(true);
        self.selection.unselect_all();
        self.store.remove_all();
        for entry in visible {
            self.store.append(&BoxedAnyObject::new(entry));
        }
        self.selection_guard.set(false);
    }

    fn set_show_hidden_state(self: &Rc<Self>, show: bool) {
        self.show_hidden.set(show);
        self.updating_hidden.set(true);
        self.hidden_toggle.set_active(show);
        self.hidden_toggle.set_icon_name(hidden_icon(show));
        self.hidden_toggle
            .set_tooltip_text(Some(hidden_tooltip(show)));
        self.updating_hidden.set(false);
        self.refresh_view();
    }

    fn collapse_selection(&self) {
        let bits = self.selection.selection();
        if bits.size() <= 1 {
            return;
        }
        self.selection_guard.set(true);
        if let Some((_, first)) = gtk::BitsetIter::init_first(&bits) {
            self.selection.select_item(first, true);
        }
        self.selection_guard.set(false);
    }

    fn selected_entries(&self) -> Vec<FileEntry> {
        let bits = self.selection.selection();
        let mut entries = Vec::new();
        if let Some((mut iter, first)) = gtk::BitsetIter::init_first(&bits) {
            if let Some(entry) = self.entry_at(first) {
                entries.push(entry);
            }
            while let Some(position) = iter.next() {
                if let Some(entry) = self.entry_at(position) {
                    entries.push(entry);
                }
            }
        }
        if !self.select_multiple.get() {
            entries.truncate(1);
        }
        entries
    }

    fn entry_at(&self, position: u32) -> Option<FileEntry> {
        let object = self.store.item(position)?;
        let row = object.downcast_ref::<BoxedAnyObject>()?;
        Some(row.borrow::<FileEntry>().clone())
    }

    fn accept_paths(self: &Rc<Self>, paths: Vec<PathBuf>) {
        if paths.is_empty() {
            return;
        }
        if self.callbacks.fire_accept(paths) {
            self.dialog.close();
        }
    }

    fn accept_action(self: &Rc<Self>) {
        match self.mode {
            TupaiFilePickerMode::SaveFile => self.accept_save(),
            TupaiFilePickerMode::OpenFiles => {
                let paths: Vec<PathBuf> = self
                    .selected_entries()
                    .into_iter()
                    .filter(|entry| !entry.is_dir)
                    .map(|entry| entry.path)
                    .collect();
                if !paths.is_empty() {
                    self.accept_paths(paths);
                }
            }
            TupaiFilePickerMode::OpenFolders => {
                let mut dirs: Vec<PathBuf> = self
                    .selected_entries()
                    .into_iter()
                    .filter(|entry| entry.is_dir)
                    .map(|entry| entry.path)
                    .collect();
                if dirs.is_empty() {
                    dirs.push(self.current_dir.borrow().clone());
                }
                self.accept_paths(dirs);
            }
        }
    }

    fn accept_save(self: &Rc<Self>) {
        let folder = self.current_dir.borrow().clone();
        let name = self.name_entry.text().to_string();
        if let Some(path) = compose_save_path(&folder, &name) {
            self.accept_paths(vec![path]);
        } else {
            self.name_entry.grab_focus();
        }
    }

    fn handle_enter(self: &Rc<Self>) {
        if self.location_mode.get() || self.location_entry.has_focus() {
            self.navigate_from_location();
            return;
        }
        if self.name_entry.has_focus() {
            self.accept_action();
            return;
        }
        let selected = self.selected_entries();
        if !selected.is_empty() {
            if selected.len() == 1 && selected[0].is_dir {
                self.open_dir(selected[0].path.clone(), HistoryAction::Push);
            } else if self.mode == TupaiFilePickerMode::SaveFile && selected.len() == 1 {
                self.name_entry.set_text(&selected[0].name);
                self.accept_save();
            } else {
                self.accept_action();
            }
            return;
        }
        match self.mode {
            TupaiFilePickerMode::SaveFile | TupaiFilePickerMode::OpenFolders => {
                self.accept_action();
            }
            TupaiFilePickerMode::OpenFiles => {}
        }
    }

    fn activate_row(self: &Rc<Self>, position: u32) {
        let Some(entry) = self.entry_at(position) else {
            return;
        };
        if entry.is_dir {
            self.open_dir(entry.path.clone(), HistoryAction::Push);
            return;
        }
        match self.mode {
            TupaiFilePickerMode::SaveFile => {
                self.name_entry.set_text(&entry.name);
                self.accept_save();
            }
            TupaiFilePickerMode::OpenFiles => {
                let selected = self.selected_entries();
                let paths: Vec<PathBuf> = if selected.iter().any(|e| e.path == entry.path) {
                    selected
                        .into_iter()
                        .filter(|e| !e.is_dir)
                        .map(|e| e.path)
                        .collect()
                } else {
                    vec![entry.path.clone()]
                };
                if !paths.is_empty() {
                    self.accept_paths(paths);
                }
            }
            TupaiFilePickerMode::OpenFolders => {}
        }
    }
}

/// Icon button in the path toolbar.
fn nav_button(icon_name: &str, tooltip: &str) -> Button {
    let button = Button::new();
    let image = Image::from_icon_name(icon_name);
    button.set_child(Some(&image));
    button.set_tooltip_text(Some(tooltip));
    button.add_css_class("tupai-flat");
    button
}

fn hidden_icon(shown: bool) -> &'static str {
    if shown {
        "view-reveal-symbolic"
    } else {
        "view-conceal-symbolic"
    }
}

fn hidden_tooltip(shown: bool) -> &'static str {
    if shown {
        "Hide hidden files (Ctrl+H)"
    } else {
        "Show hidden files (Ctrl+H)"
    }
}

/// The list row factory: icon, name, size, modified.
fn list_factory() -> SignalListItemFactory {
    let factory = SignalListItemFactory::new();
    factory.connect_setup(|_, item| {
        let Some(item) = item.downcast_ref::<ListItem>() else {
            return;
        };
        let row = GtkBox::new(Orientation::Horizontal, 10);
        row.add_css_class("tupai-file-row");
        row.set_margin_start(8);
        row.set_margin_end(8);
        row.set_margin_top(2);
        row.set_margin_bottom(2);

        let icon = Image::from_icon_name("text-x-generic-symbolic");
        icon.add_css_class("tupai-file-icon");
        icon.set_pixel_size(16);
        icon.set_valign(gtk::Align::Center);

        let name = Label::new(None);
        name.add_css_class("tupai-file-name");
        name.set_halign(gtk::Align::Start);
        name.set_hexpand(true);
        name.set_ellipsize(pango::EllipsizeMode::End);

        let size = Label::new(None);
        size.add_css_class("tupai-caption");
        size.set_halign(gtk::Align::End);
        size.set_width_chars(9);

        let modified = Label::new(None);
        modified.add_css_class("tupai-caption");
        modified.set_halign(gtk::Align::End);
        modified.set_width_chars(17);

        row.append(&icon);
        row.append(&name);
        row.append(&size);
        row.append(&modified);
        item.set_child(Some(&row));
    });
    factory.connect_bind(|_, item| {
        let Some(item) = item.downcast_ref::<ListItem>() else {
            return;
        };
        let Some(object) = item.item() else {
            return;
        };
        let Some(row) = object.downcast_ref::<BoxedAnyObject>() else {
            return;
        };
        let entry = row.borrow::<FileEntry>().clone();
        let Some(child) = item.child().and_then(|c| c.downcast::<GtkBox>().ok()) else {
            return;
        };
        let mut next = child.first_child();
        let mut index = 0;
        while let Some(widget) = next {
            match index {
                0 => {
                    if let Some(image) = widget.downcast_ref::<Image>() {
                        image.set_icon_name(Some(icon_for_entry(&entry)));
                    }
                }
                1 => {
                    if let Some(label) = widget.downcast_ref::<Label>() {
                        label.set_label(&entry.name);
                        label.set_tooltip_text(Some(&entry.name));
                    }
                }
                2 => {
                    if let Some(label) = widget.downcast_ref::<Label>() {
                        let text = if entry.is_dir {
                            String::new()
                        } else {
                            format_size(entry.size)
                        };
                        label.set_label(&text);
                    }
                }
                3 => {
                    if let Some(label) = widget.downcast_ref::<Label>() {
                        label.set_label(&format_modified(entry.modified));
                    }
                }
                _ => {}
            }
            next = widget.next_sibling();
            index += 1;
        }
    });
    factory
}

/// Reads a directory on a worker thread using GIO's enumerator.
fn read_directory(dir: &Path, cancel: &gio::Cancellable) -> Result<Vec<FileEntry>, String> {
    if cancel.is_cancelled() {
        return Ok(Vec::new());
    }
    let file = gio::File::for_path(dir);
    let enumerator = file
        .enumerate_children(
            "standard::*,time::modified",
            gio::FileQueryInfoFlags::NONE,
            Some(cancel),
        )
        .map_err(|error| format!("Could not read this folder: {error}"))?;
    let mut entries = Vec::new();
    loop {
        if cancel.is_cancelled() {
            return Ok(entries);
        }
        match enumerator.next_file(Some(cancel)) {
            Ok(Some(info)) => {
                let name = info.name().to_string_lossy().into_owned();
                if name.is_empty() {
                    continue;
                }
                let is_dir = info.file_type() == gio::FileType::Directory;
                let size = if is_dir { 0 } else { info.size().max(0) as u64 };
                let modified = info
                    .modification_date_time()
                    .map(|time| time.to_unix())
                    .unwrap_or(0);
                let extension = if is_dir {
                    String::new()
                } else {
                    Path::new(&name)
                        .extension()
                        .map(|ext| ext.to_string_lossy().to_lowercase())
                        .unwrap_or_default()
                };
                entries.push(FileEntry {
                    path: dir.join(info.name()),
                    content_type: info.content_type(),
                    name,
                    is_dir,
                    size,
                    modified,
                    extension,
                });
            }
            Ok(None) => break,
            Err(error) => {
                if cancel.is_cancelled() {
                    return Ok(entries);
                }
                return Err(format!("Could not read this folder: {error}"));
            }
        }
    }
    Ok(entries)
}

fn event_triggers_reload(event: gio::FileMonitorEvent) -> bool {
    use gio::FileMonitorEvent as Event;
    matches!(
        event,
        Event::Changed
            | Event::ChangesDoneHint
            | Event::Created
            | Event::Deleted
            | Event::AttributeChanged
            | Event::Moved
            | Event::Renamed
            | Event::MovedIn
            | Event::MovedOut
    )
}

/// Symbolic icon for a listing row.
fn icon_for_entry(entry: &FileEntry) -> &'static str {
    if entry.is_dir {
        return "folder-symbolic";
    }
    match entry.extension.as_str() {
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "svg" | "bmp" | "tiff" => {
            "image-x-generic-symbolic"
        }
        "mp3" | "flac" | "ogg" | "wav" | "m4a" | "opus" => "audio-x-generic-symbolic",
        "mp4" | "mkv" | "webm" | "avi" | "mov" => "video-x-generic-symbolic",
        "pdf" => "x-office-document-symbolic",
        "txt" | "md" | "rst" | "log" => "text-x-generic-symbolic",
        "zip" | "tar" | "gz" | "xz" | "zst" | "7z" | "rar" => "package-x-generic-symbolic",
        "rs" | "c" | "h" | "cpp" | "py" | "js" | "ts" | "sh" => "text-x-script-symbolic",
        _ => "text-x-generic-symbolic",
    }
}

fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KB", "MB", "GB", "TB", "PB"];
    if bytes < 1000 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1000.0 && unit + 1 < UNITS.len() {
        value /= 1000.0;
        unit += 1;
    }
    if value < 10.0 {
        format!("{value:.1} {}", UNITS[unit])
    } else {
        format!("{value:.0} {}", UNITS[unit])
    }
}

fn format_modified(timestamp: i64) -> String {
    if timestamp <= 0 {
        return String::new();
    }
    let Ok(stamp) = glib::DateTime::from_unix_local(timestamp) else {
        return String::new();
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let Ok(now_dt) = glib::DateTime::from_unix_local(now) else {
        return String::new();
    };
    let same_day = stamp.year() == now_dt.year()
        && stamp.month() == now_dt.month()
        && stamp.day_of_month() == now_dt.day_of_month();
    if same_day {
        let hour = stamp.hour().rem_euclid(24);
        let display = match hour % 12 {
            0 => 12,
            other => other,
        };
        let meridiem = if hour < 12 { "AM" } else { "PM" };
        return format!("Today, {display}:{:02} {meridiem}", stamp.minute());
    }
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let month = MONTHS
        .get((stamp.month() - 1).clamp(0, 11) as usize)
        .copied()
        .unwrap_or("");
    format!("{month} {}, {}", stamp.day_of_month(), stamp.year())
}

// ------------------------------------------------------- pure filter/sort API

/// Case-insensitive glob match supporting `*` and `?`.
fn glob_match(pattern: &str, name: &str) -> bool {
    let pattern: Vec<char> = pattern.to_lowercase().chars().collect();
    let name: Vec<char> = name.to_lowercase().chars().collect();
    let (mut pi, mut ni) = (0usize, 0usize);
    let mut star: Option<usize> = None;
    let mut retry = 0usize;
    while ni < name.len() {
        if pi < pattern.len() && (pattern[pi] == '?' || pattern[pi] == name[ni]) {
            pi += 1;
            ni += 1;
        } else if pi < pattern.len() && pattern[pi] == '*' {
            star = Some(pi);
            pi += 1;
            retry = ni;
        } else if let Some(star_pos) = star {
            pi = star_pos + 1;
            retry += 1;
            ni = retry;
        } else {
            return false;
        }
    }
    while pi < pattern.len() && pattern[pi] == '*' {
        pi += 1;
    }
    pi == pattern.len()
}

fn is_hidden_name(name: &str) -> bool {
    name.starts_with('.')
}

/// The filter slice consulted for a listing: one selected filter or all of
/// them together.
fn selected_filter(filters: &[TupaiFileFilter], active: Option<usize>) -> &[TupaiFileFilter] {
    active
        .and_then(|index| filters.get(index))
        .map_or(filters, std::slice::from_ref)
}

fn native_filter_matches(filter: &gtk::FileFilter, entry: &FileEntry) -> bool {
    if entry.is_dir {
        return true;
    }
    let info = gio::FileInfo::new();
    info.set_display_name(&entry.name);
    if let Some(content_type) = entry.content_type.as_deref() {
        info.set_content_type(content_type);
    }
    filter.match_(&info)
}

fn matches_filters(name: &str, filters: &[TupaiFileFilter]) -> bool {
    if filters.is_empty() {
        return true;
    }
    filters.iter().any(|filter| {
        filter
            .patterns
            .iter()
            .map(|pattern| pattern.trim())
            .filter(|pattern| !pattern.is_empty())
            .any(|pattern| glob_match(pattern, name))
    })
}

fn entry_visible(
    entry: &FileEntry,
    show_hidden: bool,
    query: &str,
    filters: &[TupaiFileFilter],
) -> bool {
    if !show_hidden && is_hidden_name(&entry.name) {
        return false;
    }
    let query = query.trim().to_lowercase();
    if !query.is_empty() && !entry.name.to_lowercase().contains(&query) {
        return false;
    }
    if entry.is_dir {
        return true;
    }
    matches_filters(&entry.name, filters)
}

fn sort_entries(entries: &mut [FileEntry]) {
    entries.sort_by(sort_compare);
}

fn sort_compare(a: &FileEntry, b: &FileEntry) -> Ordering {
    let folder_order = b.is_dir.cmp(&a.is_dir);
    if folder_order != Ordering::Equal {
        return folder_order;
    }
    a.name
        .to_lowercase()
        .cmp(&b.name.to_lowercase())
        .then_with(|| a.name.cmp(&b.name))
}

fn build_visible(
    entries: &[FileEntry],
    show_hidden: bool,
    query: &str,
    filters: &[TupaiFileFilter],
) -> Vec<FileEntry> {
    let mut visible: Vec<FileEntry> = entries
        .iter()
        .filter(|entry| entry_visible(entry, show_hidden, query, filters))
        .cloned()
        .collect();
    sort_entries(&mut visible);
    visible
}

fn create_folder(parent: &Path, name: &str) -> Result<PathBuf, String> {
    let name = name.trim();
    if name.is_empty() || matches!(name, "." | "..") || name.contains('/') {
        return Err("Enter a folder name without slashes.".into());
    }
    let path = parent.join(name);
    std::fs::create_dir(&path).map_err(|error| error.to_string())?;
    Ok(path)
}

/// Joins the typed name to the current folder for SaveFile.
fn compose_save_path(folder: &Path, name: &str) -> Option<PathBuf> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(folder.join(trimmed))
}

/// Resolves a typed location (with `~` expansion and lexical `.`/`..` cleanup).
fn resolve_typed_path(base: &Path, input: &str) -> Option<PathBuf> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    let expanded = if trimmed == "~" {
        glib::home_dir()
    } else if let Some(rest) = trimmed.strip_prefix("~/") {
        glib::home_dir().join(rest)
    } else {
        PathBuf::from(trimmed)
    };
    let joined = if expanded.is_absolute() {
        expanded
    } else {
        base.join(expanded)
    };
    Some(lexical_normalize(&joined))
}

pub(crate) fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    // Relative `..` components that cannot pop a normal component must be
    // preserved (`../a` must not collapse to `a`). On an absolute path the
    // leading root already popped them away.
    let mut leading_parents = 0usize;
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if out.pop() {
                    continue;
                }
                if out.as_os_str().is_empty() && !path.is_absolute() {
                    leading_parents += 1;
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    if leading_parents > 0 {
        let mut rebuilt = PathBuf::new();
        for _ in 0..leading_parents {
            rebuilt.push("..");
        }
        rebuilt.push(&out);
        out = rebuilt;
    }
    if out.as_os_str().is_empty() {
        // An absolute path that collapsed to its root stays `/`; a relative
        // path that collapsed to nothing means the current directory.
        out.push(if path.is_absolute() { "/" } else { "." });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, is_dir: bool) -> FileEntry {
        FileEntry {
            name: name.to_string(),
            path: PathBuf::from("/tmp").join(name),
            is_dir,
            size: if is_dir { 0 } else { 42 },
            modified: 0,
            content_type: None,
            extension: if is_dir {
                String::new()
            } else {
                Path::new(name)
                    .extension()
                    .map(|ext| ext.to_string_lossy().to_lowercase())
                    .unwrap_or_default()
            },
        }
    }

    fn png_jpg_filter() -> TupaiFileFilter {
        TupaiFileFilter {
            label: "Images".to_string(),
            patterns: vec!["*.png".to_string(), "*.jpg".to_string()],
        }
    }

    #[test]
    fn glob_matching_is_case_insensitive_and_supports_wildcards() {
        assert!(glob_match("*.png", "Photo.PNG"));
        assert!(glob_match("*.jpg", "pic.jpg"));
        assert!(!glob_match("*.png", "photo.jpg"));
        assert!(glob_match("file?.txt", "file1.txt"));
        assert!(glob_match("file?.txt", "FileA.TXT"));
        assert!(!glob_match("file?.txt", "file10.txt"));
        assert!(glob_match("*.RS", "main.rs"));
        assert!(glob_match("*", "anything"));
    }

    #[test]
    fn selected_filter_narrows_to_one_or_keeps_all() {
        let images = TupaiFileFilter {
            label: "Images".to_string(),
            patterns: vec!["*.png".to_string()],
        };
        let text = TupaiFileFilter {
            label: "Text".to_string(),
            patterns: vec!["*.txt".to_string()],
        };
        let filters = [images, text];
        assert_eq!(selected_filter(&filters, None).len(), 2);
        assert_eq!(selected_filter(&filters, Some(1))[0].label, "Text");
        assert_eq!(selected_filter(&filters, Some(9)).len(), 2);
        assert!(selected_filter(&[], Some(0)).is_empty());
    }

    #[test]
    fn filter_combines_substring_and_glob_patterns() {
        let filters = [png_jpg_filter()];
        let png = entry("cat.png", false);
        let jpg = entry("dog.JPG", false);
        let txt = entry("notes.txt", false);
        let folder = entry("folder.txt", true);

        assert!(entry_visible(&png, false, "", &filters));
        assert!(entry_visible(&jpg, false, "", &filters));
        assert!(!entry_visible(&txt, false, "", &filters));
        // Folders stay visible even if their name matches a file filter.
        assert!(entry_visible(&folder, false, "", &filters));

        // Substring is case-insensitive.
        assert!(entry_visible(&png, false, "CAT", &filters));
        assert!(!entry_visible(&jpg, false, "cat", &filters));
        // Empty filter list admits every file.
        assert!(entry_visible(&txt, false, "", &[]));
    }

    #[test]
    fn sorting_puts_folders_first_then_case_insensitive_name() {
        let mut entries = vec![
            entry("zeta.txt", false),
            entry("Beta", true),
            entry("alpha", true),
            entry("apple.txt", false),
        ];
        sort_entries(&mut entries);
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["alpha", "Beta", "apple.txt", "zeta.txt"]);
    }

    #[test]
    fn hidden_entries_respect_the_toggle() {
        let hidden_file = entry(".secret.txt", false);
        let hidden_dir = entry(".config", true);
        assert!(!entry_visible(&hidden_file, false, "", &[]));
        assert!(!entry_visible(&hidden_dir, false, "", &[]));
        assert!(entry_visible(&hidden_file, true, "", &[]));
        assert!(entry_visible(&hidden_dir, true, "", &[]));
    }

    #[test]
    fn create_folder_accepts_only_a_new_child() {
        let parent =
            std::env::temp_dir().join(format!("tupai-folder-{}", glib::uuid_string_random()));
        std::fs::create_dir(&parent).unwrap();
        for invalid in ["", "  ", ".", "..", "../other", "a/b", "/"] {
            assert!(create_folder(&parent, invalid).is_err());
        }
        let child = create_folder(&parent, "New folder").unwrap();
        assert_eq!(child, parent.join("New folder"));
        assert!(child.is_dir());
        assert!(create_folder(&parent, "New folder").is_err());
        std::fs::remove_dir_all(parent).unwrap();
    }

    #[test]
    fn savefile_joins_the_typed_name_to_the_current_folder() {
        let folder = Path::new("/tmp/out");
        assert_eq!(
            compose_save_path(folder, "notes.txt"),
            Some(PathBuf::from("/tmp/out/notes.txt"))
        );
        // Nonexistent names are still returned as-is.
        assert_eq!(
            compose_save_path(folder, "new-file.md"),
            Some(PathBuf::from("/tmp/out/new-file.md"))
        );
        // Whitespace is trimmed and empty names are rejected.
        assert_eq!(
            compose_save_path(folder, "  spaced name.txt  "),
            Some(PathBuf::from("/tmp/out/spaced name.txt"))
        );
        assert_eq!(compose_save_path(folder, "   "), None);
        assert_eq!(compose_save_path(folder, ""), None);
        // An absolute typed path replaces the folder.
        assert_eq!(
            compose_save_path(folder, "/elsewhere/file.txt"),
            Some(PathBuf::from("/elsewhere/file.txt"))
        );
    }

    #[test]
    fn callbacks_fire_exactly_once() {
        let callbacks = Callbacks::new();
        let accepts = Rc::new(Cell::new(0u32));
        let cancels = Rc::new(Cell::new(0u32));
        let accepted_paths = Rc::new(RefCell::new(Vec::new()));

        {
            let accepts = accepts.clone();
            let accepted_paths = accepted_paths.clone();
            callbacks.set_accept(move |paths| {
                accepts.set(accepts.get() + 1);
                *accepted_paths.borrow_mut() = paths;
            });
        }
        {
            let cancels = cancels.clone();
            callbacks.set_cancel(move || cancels.set(cancels.get() + 1));
        }

        // Accept fires once; a duplicate accept and a following cancel are no-ops.
        assert!(callbacks.fire_accept(vec![PathBuf::from("/tmp/a")]));
        assert!(!callbacks.fire_accept(vec![PathBuf::from("/tmp/b")]));
        assert!(!callbacks.fire_cancel());
        assert_eq!(accepts.get(), 1);
        assert_eq!(cancels.get(), 0);
        assert_eq!(*accepted_paths.borrow(), vec![PathBuf::from("/tmp/a")]);

        // Reset allows the next presentation; cancel also fires exactly once.
        callbacks.reset();
        assert!(callbacks.fire_cancel());
        assert!(!callbacks.fire_cancel());
        assert!(!callbacks.fire_accept(vec![PathBuf::from("/tmp/c")]));
        assert_eq!(cancels.get(), 1);
        assert_eq!(accepts.get(), 1);
    }

    #[gtk::test]
    fn picker_creates_and_enters_folder_without_losing_save_name() {
        let parent =
            std::env::temp_dir().join(format!("tupai-save-{}", glib::uuid_string_random()));
        std::fs::create_dir(&parent).unwrap();
        let picker = TupaiFilePicker::new(None::<&Window>, TupaiFilePickerMode::SaveFile);
        picker
            .set_initial_folder(&parent)
            .set_initial_name("notes.txt");
        picker.present();
        assert!(
            picker
                .inner
                .places
                .iter()
                .any(|(path, _)| path == &glib::home_dir().join("Projects"))
        );
        picker.inner.new_folder();
        let prompt = Window::list_toplevels()
            .into_iter()
            .filter_map(|widget| widget.downcast::<Window>().ok())
            .find(|window| window.transient_for().as_ref() == Some(picker.window()))
            .unwrap();
        let entry = gtk::prelude::GtkWindowExt::focus(&prompt)
            .unwrap()
            .ancestor(Entry::static_type())
            .unwrap()
            .downcast::<Entry>()
            .unwrap();
        entry.set_text("Drafts");
        prompt
            .default_widget()
            .unwrap()
            .downcast::<Button>()
            .unwrap()
            .emit_clicked();
        assert_eq!(*picker.inner.current_dir.borrow(), parent.join("Drafts"));
        assert_eq!(picker.inner.name_entry.text(), "notes.txt");
        picker.close();
        std::fs::remove_dir_all(parent).unwrap();
    }

    #[gtk::test]
    fn presented_picker_stays_alive_after_the_caller_drops_it() {
        if gtk::init().is_err() || gtk::gdk::Display::default().is_none() {
            return;
        }
        let picker = TupaiFilePicker::new(None::<&gtk::Window>, TupaiFilePickerMode::OpenFiles);
        let window = picker.inner.window.clone();
        picker.present();
        drop(picker);
        assert!(
            window.is_visible(),
            "a presented picker must survive its creator"
        );
        window.close();
        assert!(!window.is_visible());
    }

    #[test]
    fn typed_paths_are_resolved_lexically() {
        let base = Path::new("/home/user/docs");
        assert_eq!(
            resolve_typed_path(base, "sub/../pics"),
            Some(PathBuf::from("/home/user/docs/pics"))
        );
        assert_eq!(
            resolve_typed_path(base, "/etc/./hosts"),
            Some(PathBuf::from("/etc/hosts"))
        );
        assert_eq!(resolve_typed_path(base, "   "), None);
        // Relative parent components survive normalization instead of
        // collapsing onto a sibling name.
        assert_eq!(
            lexical_normalize(Path::new("../pics")),
            PathBuf::from("../pics")
        );
        assert_eq!(
            lexical_normalize(Path::new("a/../../b")),
            PathBuf::from("../b")
        );
        assert_eq!(
            lexical_normalize(Path::new("/a/../../b")),
            PathBuf::from("/b")
        );
        assert_eq!(lexical_normalize(Path::new("a/..")), PathBuf::from("."));
        assert_eq!(lexical_normalize(Path::new("/a/..")), PathBuf::from("/"));
    }

    /// Rendered proof for every picker mode in light/dark and both surface
    /// modes, including a live resize. Catches the body/footer seam notches
    /// from inherited `.tupai-content` / `.tupai-sidebar` radii.
    #[gtk::test]
    fn rendered_picker_modes_keep_square_seams_and_rounded_silhouette() {
        use crate::test_support::{install_theme, pump_until, settle, verify_dialog_chrome};
        use crate::theme::SurfaceMode;
        use std::time::{Duration, SystemTime, UNIX_EPOCH};

        if gtk::gdk::Display::default().is_none() {
            eprintln!("no display; skipping rendered picker test");
            return;
        }
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default();
        let scratch = std::env::temp_dir().join(format!(
            "tupai-picker-render-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(&scratch).expect("scratch folder");
        std::fs::write(scratch.join("note.md"), b"# note").expect("fixture file");

        for dark in [false, true] {
            for surface in SurfaceMode::ALL {
                install_theme(dark, surface);
                for mode in [
                    TupaiFilePickerMode::OpenFiles,
                    TupaiFilePickerMode::OpenFolders,
                    TupaiFilePickerMode::SaveFile,
                ] {
                    let picker = TupaiFilePicker::new(None::<&gtk::Window>, mode);
                    picker.set_initial_folder(&scratch);
                    picker.present();
                    let window = picker.inner.window.clone();
                    let body = picker.inner.dialog.content().clone();
                    assert!(
                        pump_until(
                            || window.is_mapped() && body.height() > 0,
                            Duration::from_secs(3),
                        ),
                        "picker {mode:?} did not map"
                    );
                    verify_dialog_chrome(
                        &picker.inner.dialog,
                        dark,
                        surface,
                        true,
                        &format!("picker {mode:?}"),
                    );

                    if dark && surface == SurfaceMode::Transparent {
                        let shell = window.child().expect("dialog shell");
                        let (before_w, before_h) = (shell.width(), shell.height());
                        window.set_default_size(1280, 640);
                        assert!(
                            pump_until(
                                || shell.width() >= before_w + 60
                                    && shell.height() >= before_h + 60,
                                Duration::from_secs(2),
                            ),
                            "picker {mode:?} did not resize (was {before_w}x{before_h}, now {}x{})",
                            shell.width(),
                            shell.height()
                        );
                        settle();
                        verify_dialog_chrome(
                            &picker.inner.dialog,
                            dark,
                            surface,
                            true,
                            &format!("picker {mode:?} resized"),
                        );
                    }

                    picker.close();
                    let _ = pump_until(|| !window.is_visible(), Duration::from_secs(2));
                    window.destroy();
                    settle();
                }
            }
        }
        let _ = std::fs::remove_dir_all(&scratch);
    }
}
