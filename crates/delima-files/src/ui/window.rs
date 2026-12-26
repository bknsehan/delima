//! The File Manager window: sidebar, tabs, toolbar, virtualized view, status bar.
//!
//! Navigation is asynchronous end to end. Every path change bumps a generation
//! counter and cancels the previous load, so a slow directory can never land on
//! top of a newer one; the model is replaced only by the snapshot whose
//! generation is still current.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use crate::archive::{self, ArchiveFormat};
use crate::bookmarks;
use crate::entry::{Entry, Kind, SortOrder};
use crate::loader::{Cancel, Snapshot, read_directory};
use crate::mounts::{self, Mount, load_aliases, save_aliases, usage_for};
use crate::ops::{self, Outcome};
use crate::path::{display_path, normalize, selection_parent};
use crate::tabs::{Tabs, session};
use tupai::{
    TupaiDialog, TupaiFilePicker, TupaiFilePickerMode, TupaiSidebar, TupaiWindow,
};
use gtk::gio::prelude::*;
use gtk::glib;
use gtk::prelude::*;
use gtk::{Box as GtkBox, Button, Label, Orientation, Popover, Separator};

use crate::ui::properties::{PropertiesDialog, open_device_alias};
use crate::ui::sidebar::{
    DeviceAction, Place, PlaceAction, PlacesSidebar, PopoverSlot, StatusBar, close_context_menu,
    context_menu_body, finish_context_menu, install_style, popover_coordinates, popover_slot,
    present_context_menu, standard_places,
};
use crate::ui::tabstrip::{TabAction, TabStrip};
use crate::ui::toolbar::Toolbar;
use crate::ui::view::{FileModel, FileView, ViewMode};

/// One row of the context menu: its label, optional shortcut caption and the
/// action it runs.
type MenuEntry = (String, Option<&'static str>, Box<dyn Fn()>);

/// A context-menu group; groups are separated by a rule.
type MenuGroup = Vec<MenuEntry>;

/// The shared rename/create prompt handler.
type NameHandler = Rc<dyn Fn(&Rc<FilesWindow>, String)>;
/// Live validation for a name prompt; `Err` is shown inline.
type NameValidator = Rc<dyn Fn(&str) -> Result<(), String>>;

/// Everything a window owns.
pub struct FilesWindow {
    window: TupaiWindow,
    tabs: RefCell<Tabs>,
    model: FileModel,
    view: FileView,
    toolbar: Toolbar,
    tabstrip: TabStrip,
    status: StatusBar,
    sidebar: PlacesSidebar,
    home: PathBuf,
    data_home: PathBuf,
    config_home: PathBuf,
    /// Bumped on every navigation; a snapshot from an older generation is dropped.
    generation: Rc<Cell<u64>>,
    /// Cancellation token of the in-flight load.
    cancel: RefCell<Cancel>,
    /// In-session undo stack for reversible renames and moves.
    undo: RefCell<ops::UndoStack>,
    /// Path that a pending `--select` should reveal once its folder loads.
    pending_select: Rc<RefCell<Option<PathBuf>>>,
    /// Live watcher for the active directory; replaced on navigation.
    monitor: RefCell<Option<gtk::gio::FileMonitor>>,
    /// Directory currently watched, so a reload does not rebuild the monitor.
    watched_path: RefCell<Option<PathBuf>>,
    /// Debounce token bumped by each filesystem event and navigation.
    monitor_generation: Rc<Cell<u64>>,
    /// Cancellation token shared by the current archive operation.
    archive_cancel: RefCell<Cancel>,
    /// Popover currently open over the file view, tracked so it can be closed
    /// and detached before the model or rows underneath it are replaced.
    context_popover: PopoverSlot,
    /// True while an archive child process is running, so live filesystem
    /// events are coalesced instead of reloading on every unpacked file.
    archive_busy: Cell<bool>,
    /// Bumped per archive operation; stale completions must not clear the busy
    /// flag of a newer operation.
    archive_generation: Cell<u64>,
    /// GIO volume monitor kept alive for the sidebar's hotplug signals.
    volume_monitor: gtk::gio::VolumeMonitor,
    /// Debounce token bumped by each hotplug event.
    sidebar_generation: Rc<Cell<u64>>,
    /// The toolbar's filter entry, kept so restored queries can be shown and
    /// query commits can be saved.
    filter_entry: Option<gtk::SearchEntry>,
    /// True while the filter entry is being updated from a tab's state.
    syncing_filter: Cell<bool>,
}

impl FilesWindow {
    /// Builds the window and loads `start`.
    pub fn new(application: &gtk::Application, start: PathBuf) -> Rc<Self> {
        let config_home = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| glib::home_dir().join(".config"));
        Self::new_with_config(application, start, config_home)
    }

    /// Builds the window using an explicit config home.
    fn new_with_config(
        application: &gtk::Application,
        start: PathBuf,
        config_home: PathBuf,
    ) -> Rc<Self> {
        install_style();
        let home = glib::home_dir();
        let data_home = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".local/share"));

        let window = TupaiWindow::new(application, crate::APP_NAME);
        window.window().set_default_size(1020, 620);
        window.window().set_size_request(760, 480);
        // The name already appears in the sidebar brand, so the header's
        // duplicate would only compete with the toolbar for width and clip the
        // window controls on launch.
        window.set_header_title_visible(false);
        window.content().set_spacing(0);

        let sidebar_widget = TupaiSidebar::new();
        sidebar_widget.add_brand(crate::APP_NAME, "Browse");
        let places = PlacesSidebar::new();
        // The places list owns the full column height: its own "Places"
        // heading sits under the brand with no spacer gap in between.
        sidebar_widget.set_body(places.widget());

        let model = FileModel::new();
        let view = FileView::new(&model);
        let toolbar = Toolbar::new();
        let filter_entry = find_filter_entry(toolbar.widget().upcast_ref());
        let tabstrip = TabStrip::new();
        let status = StatusBar::new();

        let start = normalize(&start);
        let tabs = session::restore_tabs(&config_home, &start, &home);

        window.header().pack_start(toolbar.widget());
        window.content().append(tabstrip.widget());
        window.content().append(view.widget());
        window
            .content()
            .append(&Separator::new(Orientation::Horizontal));
        window.content().append(status.widget());
        window.set_sidebar(&sidebar_widget);

        let volume_monitor = gtk::gio::VolumeMonitor::get();
        let this = Rc::new(Self {
            window,
            tabs: RefCell::new(tabs),
            model,
            view,
            toolbar,
            tabstrip,
            status,
            sidebar: places,
            home,
            data_home,
            config_home,
            generation: Rc::new(Cell::new(0)),
            cancel: RefCell::new(Cancel::new()),
            undo: RefCell::new(ops::UndoStack::new()),
            pending_select: Rc::new(RefCell::new(None)),
            monitor: RefCell::new(None),
            watched_path: RefCell::new(None),
            monitor_generation: Rc::new(Cell::new(0)),
            archive_cancel: RefCell::new(Cancel::new()),
            context_popover: popover_slot(),
            archive_busy: Cell::new(false),
            archive_generation: Cell::new(0),
            volume_monitor,
            sidebar_generation: Rc::new(Cell::new(0)),
            filter_entry,
            syncing_filter: Cell::new(false),
        });
        this.wire();
        this.render_sidebar();
        this.refresh_chrome();
        this.load();
        // Focus the file view, not the sidebar: GTK focuses the first
        // focusable child, which is a place button, and focuses it by
        // scrolling the sidebar so "Home" lands half off the top edge.
        this.view.widget().grab_focus();
        this
    }

    /// The Tupai window.
    pub fn window(&self) -> &TupaiWindow {
        &self.window
    }

    /// The current folder of the active tab.
    pub fn current_path(&self) -> PathBuf {
        self.tabs.borrow().active().path.clone()
    }

    /// Writes the current tab strip and per-tab view state to the session file.
    fn save_session(&self) {
        let session = session::Session::from_tabs(&self.tabs.borrow());
        if let Err(error) = session::save_session(&self.config_home, &session) {
            eprintln!("delima-files: could not save session: {error}");
        }
    }

    /// Shows a tab's saved query in the toolbar without treating it as an edit.
    fn sync_filter_entry(&self, query: &str) {
        let Some(entry) = &self.filter_entry else {
            return;
        };
        if entry.text() != query {
            self.syncing_filter.set(true);
            entry.set_text(query);
            self.syncing_filter.set(false);
        }
    }

    /// Wires every signal in the window.
    fn wire(self: &Rc<Self>) {
        // Navigation or closing cancels the active directory monitor, any
        // archive child process, and pending debounce timers.
        let weak = Rc::downgrade(self);
        self.window.window().connect_close_request(move |_| {
            if let Some(window) = weak.upgrade() {
                window.save_session();
                window.close_context_menus();
                window.stop_monitor();
                window.archive_cancel.borrow().cancel();
            }
            glib::Propagation::Proceed
        });
        let weak = Rc::downgrade(self);
        self.sidebar.connect_place_action(move |action, path| {
            if let Some(window) = weak.upgrade() {
                window.handle_place_action(action, path);
            }
        });
        let weak = Rc::downgrade(self);
        self.sidebar.connect_device_action(move |action, mount| {
            if let Some(window) = weak.upgrade() {
                window.handle_device_action(action, mount);
            }
        });
        let weak = Rc::downgrade(self);
        self.toolbar.connect_navigate(move |path: PathBuf| {
            if let Some(window) = weak.upgrade() {
                window.navigate(&path);
            }
        });
        let weak = Rc::downgrade(self);
        self.toolbar.connect_back(move || {
            if let Some(window) = weak.upgrade() {
                window.go_back();
            }
        });
        let weak = Rc::downgrade(self);
        self.toolbar.connect_forward(move || {
            if let Some(window) = weak.upgrade() {
                window.go_forward();
            }
        });
        let weak = Rc::downgrade(self);
        self.toolbar.connect_up(move || {
            if let Some(window) = weak.upgrade() {
                let path = window
                    .tabs
                    .borrow_mut()
                    .active_mut()
                    .up()
                    .map(Path::to_path_buf);
                if path.is_some() {
                    window.load();
                }
            }
        });
        let weak = Rc::downgrade(self);
        self.toolbar.connect_new_folder(move || {
            if let Some(window) = weak.upgrade() {
                window.new_folder();
            }
        });
        let weak = Rc::downgrade(self);
        self.toolbar.connect_empty_trash(move || {
            if let Some(window) = weak.upgrade() {
                window.empty_trash();
            }
        });
        let weak = Rc::downgrade(self);
        self.toolbar.connect_filter(move |text: String| {
            if let Some(window) = weak.upgrade() {
                window.apply_filter(text);
            }
        });
        // A filter query is committed on Enter or when focus leaves the entry,
        // never on every keystroke.
        if let Some(entry) = self.filter_entry.clone() {
            let weak = Rc::downgrade(self);
            entry.connect_activate(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.save_session();
                }
            });
            let focus = gtk::EventControllerFocus::new();
            let weak = Rc::downgrade(self);
            focus.connect_leave(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.save_session();
                }
            });
            entry.add_controller(focus);
        }
        let weak = Rc::downgrade(self);
        self.toolbar.connect_sort(move |order: SortOrder| {
            if let Some(window) = weak.upgrade() {
                window.model.set_order(order);
                window.tabs.borrow_mut().active_mut().sort = order;
                window.toolbar.set_sort_order(order);
                window.refresh_status();
                window.save_session();
            }
        });
        let weak = Rc::downgrade(self);
        self.toolbar.connect_toggle_hidden(move || {
            if let Some(window) = weak.upgrade() {
                window.toggle_hidden();
            }
        });
        let weak = Rc::downgrade(self);
        self.toolbar.connect_view_mode(move |grid: bool| {
            if let Some(window) = weak.upgrade() {
                window
                    .view
                    .set_mode(if grid { ViewMode::Grid } else { ViewMode::List });
            }
        });

        let weak = Rc::downgrade(self);
        self.tabstrip.connect_activate(move |index: usize| {
            if let Some(window) = weak.upgrade()
                && window.tabs.borrow_mut().activate(index)
            {
                window.load();
            }
        });
        let weak = Rc::downgrade(self);
        self.tabstrip.connect_close(move |index: usize| {
            if let Some(window) = weak.upgrade() {
                window.close_tab(index);
            }
        });
        let weak = Rc::downgrade(self);
        self.tabstrip.connect_new_folder(move || {
            if let Some(window) = weak.upgrade() {
                window.new_folder();
            }
        });
        let weak = Rc::downgrade(self);
        self.tabstrip.connect_action(move |action: TabAction, index: usize| {
            if let Some(window) = weak.upgrade() {
                window.handle_tab_action(action, index);
            }
        });

        let weak = Rc::downgrade(self);
        self.sidebar.connect_activated(move |path: &Path| {
            if let Some(window) = weak.upgrade() {
                window.navigate(path);
            }
        });

        // Zoom slider drives the icon size.
        let weak = Rc::downgrade(self);
        self.status.zoom().connect_value_changed(move |scale| {
            if let Some(window) = weak.upgrade() {
                window.view.set_zoom_step(scale.value().round() as i32);
            }
        });

        // Selection changes update the status bar and enable the actions.
        let weak = Rc::downgrade(self);
        self.model
            .selection_model()
            .connect_selection_changed(move |_, _, _| {
                if let Some(window) = weak.upgrade() {
                    window.refresh_status();
                }
            });

        self.wire_view_activation();
        self.wire_drop();
        self.wire_keys();
        self.wire_mouse_navigation();
        self.wire_context_menu();
        self.wire_folder_context_menu();
        self.wire_devices();
    }

    /// Subscribes to GIO hotplug events and debounces sidebar refreshes.
    fn wire_devices(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.volume_monitor.connect_volume_added(move |_, _| {
            if let Some(window) = weak.upgrade() {
                window.schedule_sidebar_refresh();
            }
        });
        let weak = Rc::downgrade(self);
        self.volume_monitor.connect_volume_removed(move |_, _| {
            if let Some(window) = weak.upgrade() {
                window.schedule_sidebar_refresh();
            }
        });
        let weak = Rc::downgrade(self);
        self.volume_monitor.connect_mount_added(move |_, _| {
            if let Some(window) = weak.upgrade() {
                window.schedule_sidebar_refresh();
            }
        });
        let weak = Rc::downgrade(self);
        self.volume_monitor.connect_mount_changed(move |_, _| {
            if let Some(window) = weak.upgrade() {
                window.schedule_sidebar_refresh();
            }
        });
        let weak = Rc::downgrade(self);
        self.volume_monitor.connect_mount_removed(move |_, _| {
            if let Some(window) = weak.upgrade() {
                window.schedule_sidebar_refresh();
            }
        });
    }

    /// Coalesces a burst of hotplug signals into one sidebar render.
    fn schedule_sidebar_refresh(self: &Rc<Self>) {
        let tick = self.sidebar_generation.get() + 1;
        self.sidebar_generation.set(tick);
        let weak = Rc::downgrade(self);
        glib::timeout_add_local_once(std::time::Duration::from_millis(80), move || {
            let Some(window) = weak.upgrade() else {
                return;
            };
            if window.sidebar_generation.get() != tick {
                return;
            }
            window.render_sidebar();
        });
    }

    /// GDK buttons 8 and 9 navigate the active tab's history.
    fn wire_mouse_navigation(self: &Rc<Self>) {
        for (button, forward) in [(8u32, false), (9u32, true)] {
            let gesture = gtk::GestureClick::new();
            gesture.set_button(button);
            let weak = Rc::downgrade(self);
            gesture.connect_pressed(move |gesture, _, _, _| {
                gesture.set_state(gtk::EventSequenceState::Claimed);
                let Some(window) = weak.upgrade() else {
                    return;
                };
                if forward {
                    window.go_forward();
                } else {
                    window.go_back();
                }
            });
            self.window.window().add_controller(gesture);
        }
    }

    /// Steps the active tab back in history when possible.
    fn go_back(self: &Rc<Self>) {
        let path = self
            .tabs
            .borrow_mut()
            .active_mut()
            .go_back()
            .map(Path::to_path_buf);
        if path.is_some() {
            self.load();
        }
    }

    /// Steps the active tab forward in history when possible.
    fn go_forward(self: &Rc<Self>) {
        let path = self
            .tabs
            .borrow_mut()
            .active_mut()
            .go_forward()
            .map(Path::to_path_buf);
        if path.is_some() {
            self.load();
        }
    }

    /// Moves the active tab to its parent folder.
    fn go_up(self: &Rc<Self>) {
        let path = self
            .tabs
            .borrow_mut()
            .active_mut()
            .up()
            .map(Path::to_path_buf);
        if path.is_some() {
            self.load();
        }
    }

    /// Whether keyboard focus sits in a text input, so Backspace should edit
    /// text instead of navigating to the parent folder.
    fn text_entry_focused(&self) -> bool {
        if self.toolbar.is_editing() {
            return true;
        }
        let Some(focus) = gtk::prelude::GtkWindowExt::focus(self.window.window()) else {
            return false;
        };
        focus.is::<gtk::Entry>()
            || focus.is::<gtk::SearchEntry>()
            || focus.is::<gtk::EditableLabel>()
            || focus.is::<gtk::SpinButton>()
            || focus.is::<gtk::TextView>()
    }

    /// Whether the active tab is showing the XDG trash `files/` directory.
    fn in_trash(&self) -> bool {
        let trash = crate::path::trash_dir(&self.data_home);
        normalize(&self.current_path()) == normalize(&trash)
    }

    /// Drops the cached tab snapshot and reloads the folder immediately.
    fn refresh(self: &Rc<Self>) {
        self.tabs.borrow_mut().active_mut().clear_snapshot();
        self.load();
    }

    /// Files dragged into the window are copied or moved into the target folder.
    fn wire_drop(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.view
            .connect_drop(Rc::new(move |paths, destination, cut| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                let destination = destination.unwrap_or_else(|| window.current_path());
                // Dropping a file back into its own folder must not duplicate it.
                let paths: Vec<PathBuf> = paths
                    .into_iter()
                    .filter(|path| {
                        !(cut && path.parent() == Some(destination.as_path()))
                            && path != &destination
                    })
                    .collect();
                if !paths.is_empty() {
                    window.transfer_to(destination, paths, cut);
                }
            }));
    }

    /// Double-click / Enter opens the selected entry.
    fn wire_view_activation(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.view.list().connect_activate(move |_, position: u32| {
            if let Some(window) = weak.upgrade() {
                window.activate_position(position);
            }
        });
        let weak = Rc::downgrade(self);
        self.view.grid().connect_activate(move |_, position: u32| {
            if let Some(window) = weak.upgrade() {
                window.activate_position(position);
            }
        });
    }

    /// Registers the keyboard shortcuts on the window.
    fn wire_keys(self: &Rc<Self>) {
        let key = gtk::EventControllerKey::new();
        let weak = Rc::downgrade(self);
        key.connect_key_pressed(move |_, keyval, _keycode, state| {
            let Some(window) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            let ctrl = state.contains(gtk::gdk::ModifierType::CONTROL_MASK);
            let shift = state.contains(gtk::gdk::ModifierType::SHIFT_MASK);
            let alt = state.contains(gtk::gdk::ModifierType::ALT_MASK);
            let typing = window.text_entry_focused();
            use gtk::gdk::Key;
            // While a text input has focus, global shortcuts must not steal
            // keys from the editor (Ctrl+Shift+C, Ctrl+A/X/V/Z, Delete, F2,
            // Alt+arrows, tab cycling…). Only location/filter/quit remain safe.
            let allow_while_typing =
                ctrl && !shift && !alt && matches!(keyval, Key::l | Key::f | Key::q);
            if typing && !allow_while_typing {
                return glib::Propagation::Proceed;
            }
            match (keyval, ctrl, shift, alt) {
                (Key::t, true, false, _) => window.new_tab(),
                (Key::w, true, false, _) => {
                    let index = window.tabs.borrow().active_index();
                    window.close_tab(index);
                }
                (Key::q, true, false, _) => window.quit(),
                (Key::Tab, true, false, _) => {
                    if window.tabs.borrow_mut().activate_next() {
                        window.load();
                    }
                }
                (Key::ISO_Left_Tab, true, false, _) | (Key::Tab, true, true, _) => {
                    if window.tabs.borrow_mut().activate_previous() {
                        window.load();
                    }
                }
                (Key::Page_Down, true, false, _) | (Key::KP_Page_Down, true, false, _) => {
                    if window.tabs.borrow_mut().activate_next() {
                        window.load();
                    }
                }
                (Key::Page_Up, true, false, _) | (Key::KP_Page_Up, true, false, _) => {
                    if window.tabs.borrow_mut().activate_previous() {
                        window.load();
                    }
                }
                (Key::_1, true, false, false) => window.switch_to_tab(0),
                (Key::_2, true, false, false) => window.switch_to_tab(1),
                (Key::_3, true, false, false) => window.switch_to_tab(2),
                (Key::_4, true, false, false) => window.switch_to_tab(3),
                (Key::_5, true, false, false) => window.switch_to_tab(4),
                (Key::_6, true, false, false) => window.switch_to_tab(5),
                (Key::_7, true, false, false) => window.switch_to_tab(6),
                (Key::_8, true, false, false) => window.switch_to_tab(7),
                (Key::_9, true, false, false) => window.switch_to_tab(8),
                (Key::l, true, false, _) => {
                    let path = window.current_path();
                    window.toolbar.begin_edit(&path);
                }
                (Key::f, true, false, _) => window.toolbar.focus_filter(),
                (Key::h, true, false, _) => window.toggle_hidden(),
                (Key::c, true, false, _) => window.copy_selection(false),
                // Shift makes GDK report the uppercase keyval (`Key::C`), so
                // every Ctrl+Shift shortcut matches both spellings.
                (Key::c | Key::C, true, true, _) => window.copy_path_selection(),
                (Key::x, true, false, _) => window.copy_selection(true),
                (Key::v, true, false, _) => window.paste(),
                (Key::z, true, false, _) => window.undo(),
                (Key::i, true, false, _) => window.open_properties(),
                (Key::d, true, false, _) => {
                    let path = window.current_path();
                    window.pin_bookmark(&path);
                }
                (Key::e | Key::E, true, true, _) => window.open_terminal(),
                (Key::n | Key::N, true, true, _) => window.new_folder(),
                (Key::m | Key::M, true, true, _) => window.new_file(),
                (Key::r, true, false, _) => window.refresh(),
                (Key::F5, false, false, _) => window.refresh(),
                (Key::BackSpace, false, false, _) => window.go_up(),
                (Key::a, true, false, _) => {
                    window.model.selection_model().select_all();
                }
                (Key::Delete, false, false, _) => window.trash_selection(),
                (Key::Delete, false, true, _) => window.delete_selection(),
                (Key::F2, false, false, _) => window.rename_selection(),
                (Key::Return, false, false, true) => window.open_properties(),
                (Key::Left, false, false, true) => window.go_back(),
                (Key::Right, false, false, true) => window.go_forward(),
                (Key::Up, false, false, true) => window.go_up(),
                _ => return glib::Propagation::Proceed,
            }
            glib::Propagation::Stop
        });
        self.window.window().add_controller(key);
    }

    /// Registers right-click on the view.
    fn wire_context_menu(self: &Rc<Self>) {
        let gesture = gtk::GestureClick::new();
        gesture.set_button(gtk::gdk::BUTTON_SECONDARY);
        let weak = Rc::downgrade(self);
        gesture.connect_pressed(move |gesture, _, x, y| {
            let Some(window) = weak.upgrade() else {
                return;
            };
            gesture.set_state(gtk::EventSequenceState::Claimed);
            // Row handlers claim their own right-clicks; reaching the view
            // means the pointer landed on empty space, so the empty-folder
            // menu is shown without a lingering selection.
            window.model.selection_model().unselect_all();
            let popover = window.build_context_popover();
            let body = popover
                .child()
                .and_then(|child| child.downcast::<GtkBox>().ok());
            let (px, py) = popover_coordinates(window.view.widget(), window.view.widget(), x, y);
            popover.set_pointing_to(Some(&gtk::gdk::Rectangle::new(px, py, 1, 1)));
            popover.set_parent(window.view.widget());
            if let Some(body) = body {
                present_context_menu(&popover, &body);
            } else {
                popover.popup();
            }
        });
        self.view.widget().add_controller(gesture);
    }

    /// Registers right-click on rows in the file view.
    fn wire_folder_context_menu(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.view.connect_context_menu(move |entry, widget, x, y| {
            let Some(window) = weak.upgrade() else {
                return;
            };
            // Standard desktop rule: right-clicking an unselected item selects
            // only it; right-clicking an already-selected item keeps the whole
            // multi-selection intact.
            if !window.model.is_selected_path(&entry.path) {
                window.model.select_only_path(&entry.path);
            }
            let selected = window.selected_entries();
            let single_folder =
                selected.len() == 1 && selected[0].kind.is_dir() && selected[0].path == entry.path;
            let popover = if single_folder {
                window.build_folder_context_popover(&entry.path)
            } else {
                window.build_context_popover()
            };
            let parent = window.view.widget().clone();
            let body = popover
                .child()
                .and_then(|child| child.downcast::<GtkBox>().ok());
            let (px, py) = popover_coordinates(&widget, &parent, x, y);
            popover.set_pointing_to(Some(&gtk::gdk::Rectangle::new(px, py, 1, 1)));
            popover.set_parent(&parent);
            if let Some(body) = body {
                present_context_menu(&popover, &body);
            } else {
                popover.popup();
            }
        });
    }

    /// Builds the right-click menu for a folder row.
    fn build_folder_context_popover(self: &Rc<Self>, folder: &Path) -> Popover {
        let popover = Popover::new();
        popover.set_has_arrow(false);
        let body = context_menu_body();
        let target = folder.to_path_buf();
        let weak = Rc::downgrade(self);
        let mut folder_group: MenuGroup = Vec::new();
        let weak_open = weak.clone();
        let open_target = target.clone();
        folder_group.push((
            "Open".to_string(),
            None,
            Box::new(move || {
                if let Some(window) = weak_open.upgrade() {
                    window.navigate(&open_target);
                }
            }),
        ));
        let weak_tab = weak.clone();
        let tab_target = target.clone();
        folder_group.push((
            "Open in New Tab".to_string(),
            None,
            Box::new(move || {
                if let Some(window) = weak_tab.upgrade() {
                    window.open_tab(tab_target.clone(), true);
                }
            }),
        ));
        let weak_pin = weak.clone();
        let pin_target = target.clone();
        folder_group.push((
            "Pin to Sidebar".to_string(),
            None,
            Box::new(move || {
                if let Some(window) = weak_pin.upgrade() {
                    window.pin_bookmark(&pin_target);
                }
            }),
        ));
        let weak_bg = weak.clone();
        let bg_target = target;
        folder_group.push((
            "Open in Background Tab".to_string(),
            None,
            Box::new(move || {
                if let Some(window) = weak_bg.upgrade() {
                    window.open_in_background(bg_target.clone());
                }
            }),
        ));
        let mut groups = vec![folder_group];
        let selected = self.selected_entries();
        groups.extend(self.selection_menu_groups(&selected, false));
        append_menu_groups(&popover, &body, groups);
        finish_context_menu(&popover, &body, &self.context_popover);
        popover.set_child(Some(&body));
        popover
    }

    /// Context-menu groups for a non-empty selection.
    fn selection_menu_groups(
        self: &Rc<Self>,
        selected: &[Entry],
        include_open: bool,
    ) -> Vec<MenuGroup> {
        let weak = Rc::downgrade(self);
        let count = selected.len();
        let in_trash = self.in_trash();
        let mut groups: Vec<MenuGroup> = Vec::new();

        let mut primary: MenuGroup = Vec::new();
        if include_open {
            let weak_open = weak.clone();
            primary.push((
                if count == 1 {
                    "Open".to_string()
                } else {
                    format!("Open {count} Items")
                },
                None,
                Box::new(move || {
                    if let Some(window) = weak_open.upgrade() {
                        window.open_selection();
                    }
                }),
            ));
        }
        if count == 1 {
            let weak_open_with = weak.clone();
            let open_with_target = selected[0].path.clone();
            primary.push((
                "Open With…".to_string(),
                None,
                Box::new(move || {
                    if let Some(window) = weak_open_with.upgrade() {
                        window.open_with_dialog(open_with_target.clone());
                    }
                }),
            ));
        }
        if in_trash {
            let weak_restore = weak.clone();
            primary.push((
                "Restore".to_string(),
                None,
                Box::new(move || {
                    if let Some(window) = weak_restore.upgrade() {
                        window.restore_selection();
                    }
                }),
            ));
        }
        let archives = archive_paths(selected);
        if !archives.is_empty() {
            let weak_here = weak.clone();
            let here_archives = archives.clone();
            primary.push((
                "Extract Here".to_string(),
                None,
                Box::new(move || {
                    if let Some(window) = weak_here.upgrade() {
                        window.extract_archives(here_archives.clone(), None);
                    }
                }),
            ));
            let weak_to = weak.clone();
            let to_archives = archives;
            primary.push((
                "Extract to…".to_string(),
                None,
                Box::new(move || {
                    if let Some(window) = weak_to.upgrade() {
                        window.extract_archives_dialog(to_archives.clone());
                    }
                }),
            ));
        }
        if !primary.is_empty() {
            groups.push(primary);
        }

        let mut clipboard: MenuGroup = Vec::new();
        let weak_copy = weak.clone();
        clipboard.push((
            if count == 1 {
                "Copy".to_string()
            } else {
                format!("Copy {count} items")
            },
            Some("Ctrl+C"),
            Box::new(move || {
                if let Some(window) = weak_copy.upgrade() {
                    window.copy_selection(false);
                }
            }),
        ));
        let weak_cut = weak.clone();
        clipboard.push((
            if count == 1 {
                "Cut".to_string()
            } else {
                format!("Cut {count} items")
            },
            Some("Ctrl+X"),
            Box::new(move || {
                if let Some(window) = weak_cut.upgrade() {
                    window.copy_selection(true);
                }
            }),
        ));
        let weak_copy_path = weak.clone();
        clipboard.push((
            if count == 1 {
                "Copy Path".to_string()
            } else {
                format!("Copy {count} Paths")
            },
            Some("Ctrl+Shift+C"),
            Box::new(move || {
                if let Some(window) = weak_copy_path.upgrade() {
                    window.copy_path_selection();
                }
            }),
        ));
        if count == 1 {
            let weak_rename = weak.clone();
            clipboard.push((
                "Rename…".to_string(),
                Some("F2"),
                Box::new(move || {
                    if let Some(window) = weak_rename.upgrade() {
                        window.rename_selection();
                    }
                }),
            ));
        }
        let weak_dup = weak.clone();
        clipboard.push((
            if count == 1 {
                "Duplicate".to_string()
            } else {
                format!("Duplicate {count} Items")
            },
            None,
            Box::new(move || {
                if let Some(window) = weak_dup.upgrade() {
                    window.duplicate_selection();
                }
            }),
        ));
        groups.push(clipboard);

        let mut actions: MenuGroup = Vec::new();
        let weak_compress = weak.clone();
        actions.push((
            "Compress…".to_string(),
            None,
            Box::new(move || {
                if let Some(window) = weak_compress.upgrade() {
                    window.prompt_compress();
                }
            }),
        ));
        let weak_props = weak.clone();
        actions.push((
            "Properties…".to_string(),
            Some("Alt+Enter"),
            Box::new(move || {
                if let Some(window) = weak_props.upgrade() {
                    window.open_properties();
                }
            }),
        ));
        if !in_trash {
            let weak_trash = weak;
            actions.push((
                if count == 1 {
                    "Move to Trash".to_string()
                } else {
                    format!("Move to Trash ({count})")
                },
                Some("Del"),
                Box::new(move || {
                    if let Some(window) = weak_trash.upgrade() {
                        window.trash_selection();
                    }
                }),
            ));
        }
        groups.push(actions);
        groups
    }

    /// Builds the context menu for the current selection.
    fn build_context_popover(self: &Rc<Self>) -> Popover {
        let popover = Popover::new();
        // A right-click menu has no arrow and no pointer triangle.
        popover.set_has_arrow(false);
        let body = context_menu_body();

        let selected = self.selected_entries();
        let groups = if selected.is_empty() {
            let weak = Rc::downgrade(self);
            let mut entries: MenuGroup = Vec::new();
            if gtk::gdk::Display::default()
                .is_some_and(|display| offers_files(&display.clipboard().formats()))
            {
                let weak_paste = weak.clone();
                entries.push((
                    "Paste".to_string(),
                    Some("Ctrl+V"),
                    Box::new(move || {
                        if let Some(window) = weak_paste.upgrade() {
                            window.paste();
                        }
                    }),
                ));
            }
            let weak_new = weak.clone();
            entries.push((
                "New Folder".to_string(),
                Some("Ctrl+Shift+N"),
                Box::new(move || {
                    if let Some(window) = weak_new.upgrade() {
                        window.new_folder();
                    }
                }),
            ));
            let weak_new_file = weak.clone();
            entries.push((
                "New File…".to_string(),
                Some("Ctrl+Shift+M"),
                Box::new(move || {
                    if let Some(window) = weak_new_file.upgrade() {
                        window.new_file();
                    }
                }),
            ));
            if self.in_trash() {
                let weak_empty = weak.clone();
                entries.push((
                    "Empty Trash".to_string(),
                    None,
                    Box::new(move || {
                        if let Some(window) = weak_empty.upgrade() {
                            window.empty_trash();
                        }
                    }),
                ));
            }
            let weak_term = weak.clone();
            entries.push((
                "Open Terminal Here".to_string(),
                None,
                Box::new(move || {
                    if let Some(window) = weak_term.upgrade() {
                        window.open_terminal();
                    }
                }),
            ));
            let weak_props = weak;
            entries.push((
                "Properties…".to_string(),
                Some("Alt+Enter"),
                Box::new(move || {
                    if let Some(window) = weak_props.upgrade() {
                        window.open_properties();
                    }
                }),
            ));
            vec![entries]
        } else {
            self.selection_menu_groups(&selected, true)
        };

        append_menu_groups(&popover, &body, groups);
        finish_context_menu(&popover, &body, &self.context_popover);
        popover.set_child(Some(&body));
        popover
    }

    /// Closes any open file-view or sidebar context menu cleanly.
    fn close_context_menus(&self) {
        close_context_menu(&self.context_popover);
        self.sidebar.close_menu();
    }

    /// Redraws the sidebar from the current places and mounts.
    fn render_sidebar(&self) {
        let mut places = standard_places(&self.home, &self.data_home);
        for path in bookmarks::load_bookmarks(&self.config_home).paths() {
            if places.iter().any(|place| &place.path == path) {
                continue;
            }
            places.push(Place {
                label: path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .filter(|name| !name.is_empty())
                    .unwrap_or_else(|| path.display().to_string()),
                icon: "folder-symbolic".to_string(),
                path: path.clone(),
                bookmarked: true,
                is_trash: false,
            });
        }
        let aliases = load_aliases(&self.config_home);
        let devices = mounts::read_devices(&aliases);
        self.sidebar.set_aliases(aliases);
        self.sidebar.render(&places, &devices);
        self.sidebar.set_selected(&self.current_path());
    }

    /// Applies a place row's context-menu action.
    fn handle_place_action(self: &Rc<Self>, action: PlaceAction, path: PathBuf) {
        match action {
            PlaceAction::Open => self.navigate(&path),
            PlaceAction::OpenInNewTab => self.open_tab(path, true),
            PlaceAction::OpenInBackgroundTab => self.open_in_background(path),
            PlaceAction::RemoveBookmark => self.remove_bookmark(&path),
            PlaceAction::EmptyTrash => self.empty_trash(),
        }
    }

    /// Applies a device row's context-menu action.
    fn handle_device_action(self: &Rc<Self>, action: DeviceAction, mount: Mount) {
        match action {
            DeviceAction::Open => {
                if !mount.mount_point.as_os_str().is_empty() {
                    self.navigate(&mount.mount_point);
                }
            }
            DeviceAction::OpenInNewTab => {
                if !mount.mount_point.as_os_str().is_empty() {
                    self.open_tab(mount.mount_point.clone(), true);
                }
            }
            DeviceAction::OpenInBackgroundTab => {
                if !mount.mount_point.as_os_str().is_empty() {
                    self.open_in_background(mount.mount_point.clone());
                }
            }
            DeviceAction::Mount => self.mount_device(&mount),
            DeviceAction::Unmount => self.unmount_device(&mount),
            DeviceAction::Eject => self.eject_device(&mount),
            // A device's Properties edits its *display name*: opening the
            // mount point as a folder would hide the alias entirely and block
            // renaming because a mount root is a protected path.
            DeviceAction::Properties => self.open_device_properties(&mount),
            DeviceAction::Rename => self.prompt_device_alias(&mount),
            DeviceAction::ResetName => self.set_device_alias(&mount.mount_point, ""),
        }
    }

    /// Mounts an unmounted GIO volume without blocking the UI.
    fn mount_device(self: &Rc<Self>, mount: &Mount) {
        let Some(volume) = mounts::find_volume_for(mount) else {
            self.toast("Could not mount", "The volume is no longer available");
            return;
        };
        let weak = Rc::downgrade(self);
        let label = mount.label.clone();
        volume.mount(
            gtk::gio::MountMountFlags::NONE,
            None::<&gtk::gio::MountOperation>,
            None::<&gtk::gio::Cancellable>,
            move |result| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                match result {
                    Ok(()) => {
                        window.schedule_sidebar_refresh();
                        window.toast("Mounted", &label);
                    }
                    Err(error) => {
                        window.toast("Could not mount", &format!("{label}: {error}"));
                    }
                }
            },
        );
    }

    /// Unmounts a mounted GIO filesystem without blocking the UI.
    fn unmount_device(self: &Rc<Self>, mount: &Mount) {
        let Some(gmount) = mounts::find_mount_for(mount) else {
            self.toast("Could not unmount", "The mount is no longer available");
            return;
        };
        let weak = Rc::downgrade(self);
        let label = mount.label.clone();
        gmount.unmount_with_operation(
            gtk::gio::MountUnmountFlags::NONE,
            None::<&gtk::gio::MountOperation>,
            None::<&gtk::gio::Cancellable>,
            move |result| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                match result {
                    Ok(()) => {
                        window.schedule_sidebar_refresh();
                        window.toast("Unmounted", &label);
                    }
                    Err(error) => {
                        window.toast("Could not unmount", &format!("{label}: {error}"));
                    }
                }
            },
        );
    }

    /// Ejects removable or optical media through GIO's volume/mount/drive API.
    fn eject_device(self: &Rc<Self>, mount: &Mount) {
        let label = mount.label.clone();
        let make_callback = || {
            let weak = Rc::downgrade(self);
            let label = label.clone();
            move |result: Result<(), glib::Error>| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                match result {
                    Ok(()) => {
                        window.schedule_sidebar_refresh();
                        window.toast("Ejected", &label);
                    }
                    Err(error) => {
                        window.toast("Could not eject", &format!("{label}: {error}"));
                    }
                }
            }
        };
        if let Some(volume) = mounts::find_volume_for(mount) {
            if volume.can_eject() {
                volume.eject_with_operation(
                    gtk::gio::MountUnmountFlags::NONE,
                    None::<&gtk::gio::MountOperation>,
                    None::<&gtk::gio::Cancellable>,
                    make_callback(),
                );
                return;
            }
            if let Some(drive) = volume.drive()
                && drive.can_eject()
            {
                drive.eject_with_operation(
                    gtk::gio::MountUnmountFlags::NONE,
                    None::<&gtk::gio::MountOperation>,
                    None::<&gtk::gio::Cancellable>,
                    make_callback(),
                );
                return;
            }
        }
        if let Some(gmount) = mounts::find_mount_for(mount)
            && gmount.can_eject()
        {
            gmount.eject_with_operation(
                gtk::gio::MountUnmountFlags::NONE,
                None::<&gtk::gio::MountOperation>,
                None::<&gtk::gio::Cancellable>,
                make_callback(),
            );
            return;
        }
        self.toast("Could not eject", &format!("{label}: cannot eject"));
    }

    /// Opens Properties in Device Alias mode and refreshes the sidebar on save.
    fn open_device_properties(self: &Rc<Self>, mount: &Mount) {
        let weak = Rc::downgrade(self);
        open_device_alias(self.window.window(), &self.config_home, mount, move || {
            if let Some(view) = weak.upgrade() {
                view.render_sidebar();
            }
        });
    }

    /// Prompts for a device display alias (never a filesystem rename).
    fn prompt_device_alias(self: &Rc<Self>, mount: &Mount) {
        let initial = load_aliases(&self.config_home)
            .get(&mount.mount_point)
            .unwrap_or(&mount.label)
            .to_string();
        let mount_point = mount.mount_point.clone();
        self.prompt_name_dialog(
            "Rename Device",
            "Rename",
            &initial,
            Some("Display name only — mount path and volume label on disk are unchanged"),
            None,
            Rc::new(|name| crate::mounts::validate_alias_name(name).map(|_| ())),
            Rc::new(move |window, name| {
                window.set_device_alias(&mount_point, &name);
            }),
        );
    }

    /// Stores (or clears, for an empty name) a device display alias.
    fn set_device_alias(&self, mount_point: &Path, name: &str) {
        let mut aliases = load_aliases(&self.config_home);
        aliases.set(mount_point, name);
        if let Err(error) = save_aliases(&self.config_home, &aliases) {
            eprintln!("delima-files: could not save device names: {error}");
        }
        self.render_sidebar();
    }

    /// Pins a folder to the sidebar and persists the bookmark list.
    fn pin_bookmark(&self, path: &Path) {
        let path = normalize(path);
        if standard_places(&self.home, &self.data_home)
            .iter()
            .any(|place| place.path == path)
        {
            self.toast("Already in sidebar", &path.display().to_string());
            return;
        }
        let mut bookmarks = bookmarks::load_bookmarks(&self.config_home);
        if !bookmarks.add(&path) {
            self.toast("Already pinned", &path.display().to_string());
            return;
        }
        match bookmarks::save_bookmarks(&self.config_home, &bookmarks) {
            Ok(()) => {
                self.render_sidebar();
                self.toast("Pinned to sidebar", &path.display().to_string());
            }
            Err(error) => self.toast("Could not save bookmark", &error.to_string()),
        }
    }

    /// Removes a pinned folder from the sidebar and persists the change.
    fn remove_bookmark(&self, path: &Path) {
        let path = normalize(path);
        let mut bookmarks = bookmarks::load_bookmarks(&self.config_home);
        if !bookmarks.remove(&path) {
            return;
        }
        match bookmarks::save_bookmarks(&self.config_home, &bookmarks) {
            Ok(()) => {
                self.render_sidebar();
                self.toast("Removed bookmark", &path.display().to_string());
            }
            Err(error) => self.toast("Could not save bookmark", &error.to_string()),
        }
    }

    /// Opens Properties for a bare path, using filesystem metadata so files
    /// and directories show the right type and size.
    ///
    /// Public so the binary's automation hook can drive the dialog in
    /// scripted runs without a pointer.
    pub fn open_properties_at(self: &Rc<Self>, path: &Path) {
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_else(|| path.display().to_string());
        let metadata = std::fs::metadata(path).ok();
        let is_dir = metadata.as_ref().is_some_and(|meta| meta.is_dir());
        let kind = if is_dir { Kind::Directory } else { Kind::File };
        let size = metadata.as_ref().map(|meta| meta.len()).unwrap_or(0);
        let modified = metadata
            .as_ref()
            .and_then(|meta| meta.modified().ok())
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|duration| duration.as_secs() as i64)
            .unwrap_or(0);
        let entry = Entry::new(name, path.to_path_buf(), kind, size, modified, false);
        let weak = Rc::downgrade(self);
        PropertiesDialog::open(self.window.window(), &entry, move |applied| {
            if let Some(view) = weak.upgrade() {
                view.refresh_after_apply(applied);
            }
        });
    }

    /// Reloads the folder and reselects `path` after Properties committed an
    /// edit, so a rename shows up immediately instead of a stale row.
    fn refresh_after_apply(self: &Rc<Self>, path: &Path) {
        let directory = self.current_path();
        if directory == path.parent().unwrap_or(directory.as_path()) {
            self.load();
        }
        self.select_path(path);
    }

    /// Refreshes breadcrumbs, tab strip and history buttons.
    fn refresh_chrome(&self) {
        let path = self.current_path();
        self.toolbar.set_path(&path);
        let tabs = self.tabs.borrow();
        let folders = tabs.folders();
        let active = tabs.active_index();
        let can_back = tabs.active().can_go_back();
        let can_forward = tabs.active().can_go_forward();
        drop(tabs);
        self.tabstrip.render(&folders, active);
        self.tabstrip.set_visible(folders.len() > 1);
        self.toolbar.set_history(can_back, can_forward);
        self.toolbar.set_hidden(self.model.filter().show_hidden);
        self.toolbar.set_trash_mode(self.in_trash());
        self.sidebar.set_selected(&path);
        // The OS title carries both the folder and the application name so the
        // compositor, taskbar and window switcher stay informative even though
        // the header's own title block is hidden in favour of the sidebar
        // brand.
        let label = display_path(&path, &self.home);
        self.window
            .set_title(&format!("{} — {}", folder_label(&path), crate::APP_NAME));
        self.window.header().set_subtitle(Some(&label));
    }

    /// Navigates the active tab to `target`.
    pub fn navigate(self: &Rc<Self>, target: &Path) {
        let target = normalize(target);
        if target == self.current_path() {
            return;
        }
        self.tabs.borrow_mut().active_mut().navigate(&target);
        self.load();
    }

    /// Starts or replaces the live directory monitor for `path`.
    fn sync_monitor(self: &Rc<Self>, path: &Path) {
        let normalized = normalize(path);
        if self.watched_path.borrow().as_deref() == Some(normalized.as_path()) {
            return;
        }
        if let Some(monitor) = self.monitor.borrow_mut().take() {
            monitor.cancel();
        }
        *self.watched_path.borrow_mut() = Some(normalized.clone());
        match crate::loader::monitor_directory(&normalized) {
            Ok(monitor) => {
                let weak = Rc::downgrade(self);
                monitor.connect_changed(move |_, _file, _other, event| {
                    if !crate::loader::event_triggers_reload(event) {
                        return;
                    }
                    if let Some(window) = weak.upgrade() {
                        // Archive tools create hundreds of entries in a burst;
                        // loading on every event races the still-running child
                        // and churns the model. The completion path reloads
                        // once after `archive_busy` clears.
                        if window.archive_busy.get() {
                            return;
                        }
                        window.schedule_live_reload();
                    }
                });
                *self.monitor.borrow_mut() = Some(monitor);
            }
            Err(error) => {
                eprintln!(
                    "delima-files: could not watch {}: {error}",
                    normalized.display()
                );
            }
        }
    }

    /// Cancels the active directory monitor and pending debounce timers.
    fn stop_monitor(&self) {
        self.monitor_generation
            .set(self.monitor_generation.get() + 1);
        if let Some(monitor) = self.monitor.borrow_mut().take() {
            monitor.cancel();
        }
        *self.watched_path.borrow_mut() = None;
    }

    /// Debounces a burst of filesystem events into one live refresh.
    fn schedule_live_reload(self: &Rc<Self>) {
        let tick = self.monitor_generation.get() + 1;
        self.monitor_generation.set(tick);
        let weak = Rc::downgrade(self);
        glib::timeout_add_local_once(std::time::Duration::from_millis(120), move || {
            let Some(window) = weak.upgrade() else {
                return;
            };
            if window.monitor_generation.get() != tick {
                return;
            }
            window.live_reload();
        });
    }

    /// Re-reads the visible directory without clearing selection or scroll.
    fn live_reload(self: &Rc<Self>) {
        self.close_context_menus();
        let path = self.current_path();
        self.cancel.borrow().cancel();
        let cancel = Cancel::new();
        *self.cancel.borrow_mut() = cancel.clone();
        let generation = self.generation.get() + 1;
        self.generation.set(generation);
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let snapshot = gtk::gio::spawn_blocking(move || read_directory(&path, &cancel)).await;
            let Ok(snapshot) = snapshot else {
                return;
            };
            let Some(window) = weak.upgrade() else {
                return;
            };
            if window.generation.get() != generation {
                return;
            }
            if normalize(&snapshot.path) != normalize(&window.current_path()) {
                return;
            }
            if window.tabs.borrow().active().cached_snapshot() == Some(&snapshot) {
                return;
            }
            window.apply_snapshot_preserving(snapshot);
        });
    }

    /// Shows the active tab's folder: replays its cached snapshot immediately
    /// (tab switches and history moves are instant), then refreshes it off the
    /// UI thread so the view still tracks on-disk changes.
    fn load(self: &Rc<Self>) {
        self.close_context_menus();
        let path = self.current_path();
        self.sync_monitor(&path);
        // Each tab remembers its own ordering and filter; apply them before
        // replaying the cached snapshot so rows never flash with the previous
        // tab's view.
        let (order, show_hidden, query) = {
            let tabs = self.tabs.borrow();
            let tab = tabs.active();
            (tab.sort, tab.show_hidden, tab.query.clone())
        };
        self.model.set_order(order);
        self.toolbar.set_sort_order(order);
        let mut filter = self.model.filter();
        filter.show_hidden = show_hidden;
        filter.query = query.clone();
        self.model.set_filter(filter);
        self.toolbar.set_hidden(show_hidden);
        self.sync_filter_entry(&query);
        // Cancel whatever was in flight: its result must never land.
        self.cancel.borrow().cancel();
        let cancel = Cancel::new();
        *self.cancel.borrow_mut() = cancel.clone();
        let generation = self.generation.get() + 1;
        self.generation.set(generation);

        self.refresh_chrome();
        self.refresh_status();

        // Instant path: replay the tab's last snapshot synchronously.
        let cached = self.tabs.borrow().active().cached_snapshot().cloned();
        if let Some(snapshot) = cached {
            self.apply_snapshot(snapshot);
        }

        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let snapshot = gtk::gio::spawn_blocking(move || read_directory(&path, &cancel)).await;
            let Ok(snapshot) = snapshot else {
                return;
            };
            let Some(window) = weak.upgrade() else {
                return;
            };
            // A newer navigation superseded this one.
            if window.generation.get() != generation {
                return;
            }
            // The cache already showed this exact read; re-applying would only
            // clear the selection the user may have made in the meantime.
            if window.tabs.borrow().active().cached_snapshot() == Some(&snapshot) {
                return;
            }
            window.apply_snapshot(snapshot);
        });
        self.save_session();
    }

    /// Swaps in a completed snapshot and caches it on the active tab.
    fn apply_snapshot(self: &Rc<Self>, snapshot: Snapshot) {
        self.apply_snapshot_inner(snapshot, false);
    }

    /// Swaps in a live-refresh snapshot while keeping the selected paths and
    /// scroll offset the user already has.
    fn apply_snapshot_preserving(self: &Rc<Self>, snapshot: Snapshot) {
        self.apply_snapshot_inner(snapshot, true);
    }

    fn apply_snapshot_inner(self: &Rc<Self>, snapshot: Snapshot, preserve: bool) {
        self.close_context_menus();
        let selected_paths = if preserve {
            self.model.selected_paths()
        } else {
            Vec::new()
        };
        let scroll = if preserve {
            Some(self.view.scroll_value())
        } else {
            None
        };
        self.tabs
            .borrow_mut()
            .active_mut()
            .cache_snapshot(snapshot.clone());
        self.model.set_entries(snapshot.entries);
        let filter = self.model.filter();
        self.model.set_filter(filter);
        if preserve {
            self.model.select_paths(&selected_paths);
            if let Some(offset) = scroll {
                self.view.restore_scroll(offset);
            }
        }
        if let Some(error) = snapshot.error {
            self.window.header().set_subtitle(Some(&error));
        }
        self.render_sidebar();
        self.refresh_chrome();
        self.refresh_status();
        // A `--select` that arrived before this folder finished loading.
        let pending = self.pending_select.borrow().clone();
        if let Some(target) = pending {
            let target = normalize(&target);
            let snapshot_path = normalize(&snapshot.path);
            if target == snapshot_path || target.is_dir() {
                // The reveal target was the folder itself: there is no row
                // named after it inside itself, so clear the request instead of
                // leaking it into every later load.
                *self.pending_select.borrow_mut() = None;
            } else if target.parent() == Some(snapshot_path.as_path()) {
                self.reveal(&target);
            }
        }
        // The reveal or tab switch may finish after `reveal_path` wrote its
        // immediate snapshot; report the settled selection and path too.
        self.write_probe();
    }

    /// Selects and scrolls to `target`, loading its folder first if needed.
    pub fn select_path(self: &Rc<Self>, target: &Path) {
        let target = normalize(target);
        let is_directory = target.is_dir() || selection_parent(&target) == target;
        if is_directory {
            // A directory selects itself: switch to a tab already showing it
            // or open a new tab there, and never leave a pending selection
            // that would search inside it for a row named after itself.
            *self.pending_select.borrow_mut() = None;
            let folder = selection_parent(&target);
            if normalize(&self.current_path()) != folder {
                let _ = self.tabs.borrow_mut().select_target(&folder);
                self.load();
            }
            return;
        }
        let folder = selection_parent(&target);
        *self.pending_select.borrow_mut() = Some(target.clone());
        if normalize(&self.current_path()) != folder {
            let _ = self.tabs.borrow_mut().select_target(&folder);
            self.load();
            return;
        }
        self.reveal(&target);
    }

    /// Selects the entry matching `target` in the loaded model.
    fn reveal(self: &Rc<Self>, target: &Path) {
        let name = target
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        if name.is_empty() {
            *self.pending_select.borrow_mut() = None;
            return;
        }
        // A hidden target needs hidden files shown, or it is filtered out.
        if name.starts_with('.') && !self.model.filter().show_hidden {
            let mut filter = self.model.filter();
            filter.show_hidden = true;
            self.model.set_filter(filter);
            self.toolbar.set_hidden(true);
            self.tabs.borrow_mut().active_mut().show_hidden = true;
            self.save_session();
        }
        if self.model.select_name(&name) {
            let position = self
                .model
                .visible_entries()
                .iter()
                .position(|entry| entry.name == name)
                .unwrap_or(0) as u32;
            self.view.scroll_to(position);
            *self.pending_select.borrow_mut() = None;
            self.refresh_status();
        }
    }

    /// Opens a new tab at the current folder.
    pub fn new_tab(self: &Rc<Self>) {
        let path = self.current_path();
        self.tabs.borrow_mut().open(path);
        self.load();
    }

    /// Activates tab `index` (0-based) when it exists.
    fn switch_to_tab(self: &Rc<Self>, index: usize) {
        if self.tabs.borrow_mut().activate(index) {
            self.load();
        }
    }

    /// Applies a tab context-menu action.
    fn handle_tab_action(self: &Rc<Self>, action: TabAction, index: usize) {
        let path = self
            .tabs
            .borrow()
            .all()
            .get(index)
            .map(|tab| tab.path.clone());
        match action {
            TabAction::CloseOthers => self.close_other_tabs(index),
            TabAction::CloseToRight => self.close_tabs_to_right(index),
            TabAction::Duplicate => {
                if let Some(path) = path {
                    self.open_tab(path, true);
                }
            }
            TabAction::OpenInNewTab => {
                if let Some(path) = path {
                    self.open_tab(path, true);
                }
            }
            TabAction::OpenInBackgroundTab => {
                if let Some(path) = path {
                    self.open_in_background(path);
                }
            }
        }
    }

    /// Closes every tab except `index`, keeping that tab's folder loaded.
    fn close_other_tabs(self: &Rc<Self>, index: usize) {
        let home = self.home.clone();
        {
            let mut tabs = self.tabs.borrow_mut();
            let len = tabs.len();
            if index >= len || len <= 1 {
                return;
            }
            tabs.activate(index);
            // Close the tabs before `index`; the active index shifts down with
            // each close until the target sits at 0.
            for i in (0..index).rev() {
                tabs.close(i, &home);
            }
            // The surviving target is now index 0; close the remainders above.
            while tabs.len() > 1 {
                let last = tabs.len() - 1;
                tabs.close(last, &home);
            }
        }
        self.load();
    }

    /// Closes every tab to the right of `index`.
    fn close_tabs_to_right(self: &Rc<Self>, index: usize) {
        let home = self.home.clone();
        {
            let mut tabs = self.tabs.borrow_mut();
            let len = tabs.len();
            if index + 1 >= len {
                return;
            }
            for i in (index + 1..len).rev() {
                tabs.close(i, &home);
            }
        }
        self.load();
    }

    /// Opens `path` in a new tab, focusing it when `focus` is true.
    pub fn open_tab(self: &Rc<Self>, path: PathBuf, focus: bool) {
        let path = normalize(&path);
        if focus {
            self.tabs.borrow_mut().open(path);
            self.load();
        } else {
            self.open_in_background(path);
        }
    }

    /// Opens `path` in a new background tab without moving focus.
    pub fn open_in_background(self: &Rc<Self>, path: PathBuf) {
        let path = normalize(&path);
        self.tabs.borrow_mut().open_in_background(path);
        // Keep the active tab's view and model untouched; only the tab strip
        // and chrome need to reflect the new background tab.
        self.refresh_chrome();
        self.save_session();
    }

    /// Closes tab `index`.
    pub fn close_tab(self: &Rc<Self>, index: usize) {
        let home = self.home.clone();
        if self.tabs.borrow_mut().close(index, &home).is_some() {
            self.load();
        }
    }

    /// Applies a filter query from the toolbar.
    ///
    /// The query is recorded on the active tab for persistence, but the session
    /// file is only written when the query is committed (Enter, focus loss, or
    /// any other save point), never per keystroke.
    fn apply_filter(self: &Rc<Self>, query: String) {
        if self.syncing_filter.get() {
            return;
        }
        let mut filter = self.model.filter();
        filter.query = query.clone();
        self.model.set_filter(filter);
        self.tabs.borrow_mut().active_mut().query = query;
        self.refresh_status();
    }

    /// Updates the status bar counts and free space.
    fn refresh_status(&self) {
        let total = self.model.visible_count();
        let selected = self.selected_entries();
        let refs: Vec<&Entry> = selected.iter().collect();
        self.status.set_counts(total, &refs);
        self.status.set_free(usage_for(&self.current_path()));
    }

    /// The entries currently selected in the view.
    fn selected_entries(&self) -> Vec<Entry> {
        self.model.selected_entries()
    }

    /// Activates the entry at model `position`.
    fn activate_position(self: &Rc<Self>, position: u32) {
        let visible = self.model.visible_entries();
        let Some(entry) = visible.get(position as usize) else {
            return;
        };
        if entry.kind == Kind::Directory {
            self.navigate(&entry.path);
            return;
        }
        self.open_entry(entry);
    }

    /// Check executable formats off the GTK thread, including on remote mounts.
    fn open_entry(self: &Rc<Self>, entry: &Entry) {
        let windows = entry.is_windows_installer();
        if !windows && !entry.executable {
            self.open_path_async(&entry.path);
            return;
        }
        let weak = Rc::downgrade(self);
        let path = entry.path.clone();
        glib::spawn_future_local(async move {
            let target = path.clone();
            let check = gtk::gio::spawn_blocking(move || {
                if windows {
                    let probe = delima_system::win::probe();
                    probe.has_wine() || probe.has_proton()
                } else {
                    crate::launch::is_native_program(&target)
                }
            })
            .await;
            let Some(window) = weak.upgrade() else { return };
            match check {
                Err(_) => window.toast("Could not check application", &path.display().to_string()),
                Ok(false) if windows => window.show_warning(
                    "Windows compatibility unavailable",
                    "No Windows compatibility support is installed. Install Wine or Proton, then check Windows Applications in Settings.",
                ),
                Ok(false) => window.open_path_async(&path),
                Ok(true) => {
                    let title = if windows { "Run Windows application?" } else { "Run application?" };
                    let body = format!("Run “{}”? Only run software you trust.", path.display());
                    window.confirm(title, &body, "Run", move |window| {
                        if windows {
                            window.open_windows_async(&path);
                        } else if let Err(error) = crate::launch::launch_native(&path) {
                            window.toast("Could not run application", &error.to_string());
                        }
                    });
                }
            }
        });
    }

    /// Launches a Windows application through `delima-win.desktop` (or the
    /// `delima-win` binary when the entry is not installed) without blocking.
    fn open_windows_async(self: &Rc<Self>, path: &Path) {
        let weak = Rc::downgrade(self);
        crate::launch::launch_windows_async(path, move |error| {
            if let Some(window) = weak.upgrade() {
                window.toast("Could not open the Windows application", &error.to_string());
            }
        });
    }

    /// Launches a path with the default application for its content type
    /// without blocking GTK. Context-menu Open, double-click and Enter all
    /// reach this method.
    fn open_path_async(self: &Rc<Self>, path: &Path) {
        let weak = Rc::downgrade(self);
        crate::launch::launch_default_async(path, move |error| {
            if let Some(window) = weak.upgrade() {
                window.toast("Could not open the file", &error.to_string());
            }
        });
    }

    /// Opens the selected entries.
    fn open_selection(self: &Rc<Self>) {
        let entries = self.selected_entries();
        if entries.len() == 1 && entries[0].kind == Kind::Directory {
            self.navigate(&entries[0].path);
            return;
        }
        for entry in entries {
            if entry.kind == Kind::Directory {
                self.open_tab(entry.path.clone(), true);
            } else {
                self.open_entry(&entry);
            }
        }
    }

    /// Lists applications registered for a file's content type and launches the
    /// chosen one asynchronously.
    fn open_with_dialog(self: &Rc<Self>, path: PathBuf) {
        let file = gtk::gio::File::for_path(&path);
        let content_type = file
            .query_info(
                "standard::content-type",
                gtk::gio::FileQueryInfoFlags::NONE,
                gtk::gio::Cancellable::NONE,
            )
            .ok()
            .and_then(|info| info.content_type())
            .map(|content_type| content_type.to_string())
            .unwrap_or_else(|| "application/octet-stream".to_string());
        let mut apps = gtk::gio::AppInfo::all_for_type(&content_type);
        if content_type == "inode/directory" {
            let mut seen: std::collections::HashSet<String> = apps
                .iter()
                .filter_map(|app| app.id().map(|id| id.to_string()))
                .collect();
            // Include apps that handle plain text (such as DELIMA Text Editor
            // and code editors) so folders can be opened as projects even when
            // their .desktop file does not claim inode/directory.
            for app in gtk::gio::AppInfo::all_for_type("text/plain") {
                if !app.should_show() {
                    continue;
                }
                let id = app.id().map(|id| id.to_string()).unwrap_or_default();
                if seen.insert(id) {
                    apps.push(app);
                }
            }
        }
        apps.retain(|app| app.should_show());
        if apps.is_empty() {
            self.toast(
                "No compatible applications",
                &format!("Nothing is registered to open `{}`", path.display()),
            );
            return;
        }
        let file_name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        let dialog = TupaiDialog::new(
            Some(self.window.window()),
            &format!("Open With — {file_name}"),
            440,
            420,
        );
        dialog.set_min_size(380, 300);
        dialog.window().set_modal(true);

        let body = GtkBox::new(Orientation::Vertical, 10);
        body.set_margin_top(12);
        body.set_margin_bottom(8);
        body.set_margin_start(12);
        body.set_margin_end(12);
        let intro = Label::new(Some(&format!(
            "Choose an application to open `{file_name}`"
        )));
        intro.set_halign(gtk::Align::Start);
        intro.set_wrap(true);
        body.append(&intro);

        let list = GtkBox::new(Orientation::Vertical, 4);
        let scroller = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vscrollbar_policy(gtk::PolicyType::Automatic)
            .propagate_natural_height(true)
            .max_content_height(240)
            .vexpand(true)
            .child(&list)
            .build();
        body.append(&scroller);

        let default_check = gtk::CheckButton::with_label("Set as default for this file type");
        default_check.set_halign(gtk::Align::Start);
        body.append(&default_check);
        dialog.content().append(&body);

        let weak = Rc::downgrade(self);
        for app in apps {
            let row = Button::new();
            row.add_css_class("tupai-popover-row");
            row.add_css_class("tupai-flat");
            row.set_halign(gtk::Align::Fill);
            let line = GtkBox::new(Orientation::Horizontal, 10);
            if let Some(icon) = app.icon() {
                let image = gtk::Image::from_gicon(&icon);
                image.set_pixel_size(20);
                line.append(&image);
            } else {
                let image = gtk::Image::from_icon_name("application-x-executable-symbolic");
                image.set_pixel_size(20);
                line.append(&image);
            }
            let name = Label::new(Some(&app.name().to_string()));
            name.set_halign(gtk::Align::Start);
            name.set_hexpand(true);
            name.set_ellipsize(gtk::pango::EllipsizeMode::End);
            line.append(&name);
            row.set_child(Some(&line));

            let dialog = dialog.clone();
            let check = default_check.clone();
            let file = file.clone();
            let content_type = content_type.clone();
            let weak = weak.clone();
            row.connect_clicked(move |_| {
                let set_default = check.is_active();
                let app = app.clone();
                let file = file.clone();
                let content_type = content_type.clone();
                dialog.close();
                let weak = weak.clone();
                glib::idle_add_local_once(move || {
                    if set_default && let Err(error) = app.set_as_default_for_type(&content_type) {
                        if let Some(window) = weak.upgrade() {
                            window.toast(
                                "Could not open the file",
                                &format!("Setting default application: {error}"),
                            );
                        }
                        return;
                    }
                    let uri = file.uri();
                    let app_name = app.name().to_string();
                    let weak = weak.clone();
                    app.launch_uris_async(
                        &[uri.as_str()],
                        gtk::gio::AppLaunchContext::NONE,
                        gtk::gio::Cancellable::NONE,
                        move |result| {
                            if let Err(error) = result
                                && let Some(window) = weak.upgrade()
                            {
                                window.toast(
                                    "Could not open the file",
                                    &format!("Launching {app_name}: {error}"),
                                );
                            }
                        },
                    );
                });
            });
            list.append(&row);
        }

        let cancel = Button::with_label("Cancel");
        cancel.add_css_class("tupai-secondary");
        {
            let dialog = dialog.clone();
            cancel.connect_clicked(move |_| dialog.close());
        }
        let key_dialog = dialog.clone();
        let key = gtk::EventControllerKey::new();
        key.set_propagation_phase(gtk::PropagationPhase::Capture);
        key.connect_key_pressed(move |_, keyval, _, _| {
            if keyval == gtk::gdk::Key::Escape {
                key_dialog.close();
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        dialog.window().add_controller(key);
        dialog.add_action(&cancel);
        dialog.present();
    }

    /// Copies the selection to the system clipboard in every flavour that
    /// file managers, terminals and toolkits understand.
    fn copy_selection(self: &Rc<Self>, cut: bool) {
        let paths: Vec<PathBuf> = self
            .selected_entries()
            .iter()
            .map(|entry| entry.path.clone())
            .collect();
        if paths.is_empty() {
            self.toast("Nothing selected", "Select an item to copy");
            return;
        }
        if let Some(display) = gtk::gdk::Display::default() {
            let bytes = |text: String| glib::Bytes::from_owned(text.into_bytes());
            let files: Vec<gtk::gio::File> = paths.iter().map(gtk::gio::File::for_path).collect();
            let list = gtk::gdk::FileList::from_array(&files);
            let provider = gtk::gdk::ContentProvider::new_union(&[
                gtk::gdk::ContentProvider::for_bytes(
                    "x-special/gnome-copied-files",
                    &bytes(ops::gnome_copied_files(&paths, cut)),
                ),
                gtk::gdk::ContentProvider::for_bytes(
                    "text/uri-list",
                    &bytes(ops::uri_list(&paths)),
                ),
                gtk::gdk::ContentProvider::for_value(&list.to_value()),
                gtk::gdk::ContentProvider::for_bytes(
                    "text/plain;charset=utf-8",
                    &bytes(ops::plain_paths(&paths)),
                ),
            ]);
            if let Err(error) = display.clipboard().set_content(Some(&provider)) {
                self.toast("Could not copy", &error.to_string());
            }
        }
    }

    /// Copies the selected absolute path(s) to the clipboard as text.
    fn copy_path_selection(self: &Rc<Self>) {
        let paths: Vec<PathBuf> = self
            .selected_entries()
            .iter()
            .map(|entry| entry.path.clone())
            .collect();
        if paths.is_empty() {
            self.toast("Nothing selected", "Select an item to copy its path");
            return;
        }
        // Relative entries resolve against the active tab, never process cwd.
        let base = self.current_path();
        let Some(payload) = ops::copy_path_payload(&paths, &base) else {
            self.toast("Nothing selected", "Select an item to copy its path");
            return;
        };
        let Some(display) = gtk::gdk::Display::default() else {
            self.toast("Could not copy path", "No display clipboard is available");
            return;
        };
        let build_provider = |payload: &ops::CopyPathPayload| {
            let bytes = glib::Bytes::from_owned(payload.text.clone().into_bytes());
            let parts: Vec<gtk::gdk::ContentProvider> = payload
                .mime_types
                .iter()
                .map(|mime| gtk::gdk::ContentProvider::for_bytes(*mime, &bytes))
                .collect();
            gtk::gdk::ContentProvider::new_union(&parts)
        };
        let provider = build_provider(&payload);
        if let Err(error) = display.clipboard().set_content(Some(&provider)) {
            self.toast("Could not copy path", &error.to_string());
            return;
        }
        // Middle-click paste reads PRIMARY, so publish the same text there.
        let primary_provider = build_provider(&payload);
        let _ = display
            .primary_clipboard()
            .set_content(Some(&primary_provider));

        if paths.len() == 1 {
            self.toast("Copied path", &payload.text);
        } else {
            self.toast("Copied paths", &format!("{} paths", paths.len()));
        }
    }

    /// Always read the current offer, including copies from other Files windows.
    fn paste(self: &Rc<Self>) {
        let Some(display) = gtk::gdk::Display::default() else {
            return;
        };
        let system = display.clipboard();
        let destination = self.current_path();
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let found = read_system_files(&system).await;
            let Some(window) = weak.upgrade() else {
                return;
            };
            match found {
                Some((cut, paths)) => window.transfer_to(destination, paths, cut),
                None => window.toast("Nothing to paste", "Copy files or folders first."),
            }
        });
    }

    /// Runs a copy or move in the background and reloads on completion.
    fn transfer_to(self: &Rc<Self>, destination: PathBuf, paths: Vec<PathBuf>, cut: bool) {
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let destination = destination.clone();
            let outcome = gtk::gio::spawn_blocking(move || {
                let mut failures = Vec::new();
                let mut moves = Vec::new();
                for path in &paths {
                    if cut {
                        match ops::move_into(path, &destination) {
                            Ok(target) => {
                                moves.push(ops::UndoOp::move_item(path.to_path_buf(), target))
                            }
                            Err(error) => failures.push(error),
                        }
                    } else if let Err(error) = ops::copy_into(path, &destination) {
                        failures.push(error);
                    }
                }
                let outcome = if failures.is_empty() {
                    Outcome::Done(format!(
                        "{} {} {}",
                        paths.len(),
                        if cut { "moved" } else { "copied" },
                        if paths.len() == 1 { "item" } else { "items" }
                    ))
                } else {
                    Outcome::Failed(failures.join("; "))
                };
                (outcome, moves)
            })
            .await;
            let Some(window) = weak.upgrade() else {
                return;
            };
            match outcome {
                Ok((outcome, moves)) => {
                    for op in moves {
                        window.undo.borrow_mut().push(op);
                    }
                    window.report(&outcome);
                    window.load();
                }
                Err(_) => window.toast("Operation failed", "The operation did not complete"),
            }
        });
    }

    /// Asks for a folder name, validating live against the current directory.
    fn new_folder(self: &Rc<Self>) {
        let directory = self.current_path();
        let validate_directory = directory.clone();
        self.prompt_name_dialog(
            "New Folder",
            "Create",
            "New Folder",
            Some("Create a folder in this directory"),
            None,
            Rc::new(move |name| ops::validate_new_name(&validate_directory, name)),
            Rc::new(move |window, name| {
                window.create_named_folder(directory.clone(), name);
            }),
        );
    }

    /// Asks for a file name, validating live against the current directory.
    fn new_file(self: &Rc<Self>) {
        let directory = self.current_path();
        let validate_directory = directory.clone();
        self.prompt_name_dialog(
            "New File",
            "Create",
            "New File",
            Some("Create an empty file in this directory"),
            None,
            Rc::new(move |name| ops::validate_new_name(&validate_directory, name)),
            Rc::new(move |window, name| {
                window.create_named_file(directory.clone(), name);
            }),
        );
    }

    /// Creates an empty file whose name was already validated, then selects it.
    fn create_named_file(self: &Rc<Self>, directory: PathBuf, name: String) {
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let result =
                gtk::gio::spawn_blocking(move || match ops::create_file(&directory, &name) {
                    Ok(path) => {
                        let label = path
                            .file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .into_owned();
                        (Outcome::Done(format!("Created `{label}`")), Some(path))
                    }
                    Err(error) => (Outcome::Failed(error), None),
                })
                .await;
            let Some(window) = weak.upgrade() else {
                return;
            };
            match result {
                Ok((outcome, created)) => {
                    window.report(&outcome);
                    if let Some(path) = created {
                        window.load();
                        window.select_path(&path);
                    }
                }
                Err(_) => {
                    window.toast(
                        "Could not create the file",
                        "The operation did not complete",
                    );
                }
            }
        });
    }

    /// Creates a folder whose name was already validated in the prompt.
    fn create_named_folder(self: &Rc<Self>, directory: PathBuf, name: String) {
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let outcome =
                gtk::gio::spawn_blocking(move || match ops::create_folder(&directory, &name) {
                    Ok(path) => Outcome::Done(format!(
                        "Created `{}`",
                        path.file_name().unwrap_or_default().to_string_lossy()
                    )),
                    Err(error) => Outcome::Failed(error),
                })
                .await;
            let Some(window) = weak.upgrade() else {
                return;
            };
            match outcome {
                Ok(outcome) => {
                    window.report(&outcome);
                    window.load();
                }
                Err(_) => window.toast(
                    "Could not create the folder",
                    "The operation did not complete",
                ),
            }
        });
    }

    /// Flips hidden-file visibility and keeps the toolbar toggle in sync.
    fn toggle_hidden(&self) {
        let mut filter = self.model.filter();
        let show_hidden = !filter.show_hidden;
        filter.show_hidden = show_hidden;
        self.model.set_filter(filter);
        self.tabs.borrow_mut().active_mut().show_hidden = show_hidden;
        self.toolbar.set_hidden(show_hidden);
        self.refresh_status();
        self.save_session();
    }

    /// Renames the selection through a small prompt.
    fn rename_selection(self: &Rc<Self>) {
        let selected = self.selected_entries();
        if selected.len() != 1 {
            return;
        }
        let Some(entry) = selected.into_iter().next() else {
            return;
        };
        if let Err(reason) = ops::check_rename_allowed(&entry.path) {
            self.toast("Cannot rename item", &reason);
            self.show_warning("Cannot rename item", &reason);
            return;
        }
        // Pre-select the stem without the extension for files; folders and
        // extensionless entries select their whole name.
        let select_chars = if entry.kind.is_dir() || entry.extension.is_empty() {
            None
        } else {
            entry
                .name
                .rsplit_once('.')
                .map(|(stem, _)| stem.chars().count())
        };
        let path = entry.path.clone();
        let validate_path = entry.path.clone();
        self.prompt_name_dialog(
            "Rename",
            "Rename",
            &entry.name,
            None,
            select_chars,
            Rc::new(move |name| ops::validate_rename(&validate_path, name)),
            Rc::new(move |window, name| {
                window.run_rename(path.clone(), name);
            }),
        );
    }

    /// Applies a rename in the background.
    fn run_rename(self: &Rc<Self>, path: PathBuf, name: String) {
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let outcome = gtk::gio::spawn_blocking(move || {
                let from = path.clone();
                match ops::rename(&path, &name) {
                    Ok(target) => (
                        Outcome::Done(format!("Renamed to `{name}`")),
                        Some(ops::UndoOp::rename(from, target)),
                    ),
                    Err(error) => (Outcome::Failed(error), None),
                }
            })
            .await;
            let Some(window) = weak.upgrade() else {
                return;
            };
            match outcome {
                Ok((outcome, undo)) => {
                    if let Some(op) = undo {
                        window.undo.borrow_mut().push(op);
                    }
                    window.report(&outcome);
                    if let Outcome::Failed(error) = &outcome {
                        window.show_warning("Could not rename item", error);
                    }
                    window.load();
                }
                Err(_) => {
                    window.toast("Rename failed", "The operation did not complete");
                    window.show_warning("Rename failed", "The operation did not complete");
                }
            }
        });
    }

    /// Duplicates the selection.
    fn duplicate_selection(self: &Rc<Self>) {
        let paths: Vec<PathBuf> = self
            .selected_entries()
            .iter()
            .map(|entry| entry.path.clone())
            .collect();
        if paths.is_empty() {
            return;
        }
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let outcome = gtk::gio::spawn_blocking(move || {
                let mut failures = Vec::new();
                for path in &paths {
                    if let Err(error) = ops::duplicate(path) {
                        failures.push(error);
                    }
                }
                if failures.is_empty() {
                    Outcome::Done("Duplicated".to_string())
                } else {
                    Outcome::Failed(failures.join("; "))
                }
            })
            .await;
            let Some(window) = weak.upgrade() else {
                return;
            };
            match outcome {
                Ok(outcome) => {
                    window.report(&outcome);
                    window.load();
                }
                Err(_) => window.toast("Duplicate failed", "The operation did not complete"),
            }
        });
    }

    /// Moves the selection to the trash.
    fn trash_selection(self: &Rc<Self>) {
        let paths: Vec<PathBuf> = self
            .selected_entries()
            .iter()
            .map(|entry| entry.path.clone())
            .collect();
        if paths.is_empty() {
            return;
        }
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let outcome = gtk::gio::spawn_blocking(move || {
                let mut failures = Vec::new();
                for path in &paths {
                    if let Err(error) = ops::trash(path) {
                        failures.push(error);
                    }
                }
                if failures.is_empty() {
                    Outcome::Done(format!(
                        "Moved {} {} to Trash",
                        paths.len(),
                        if paths.len() == 1 { "item" } else { "items" }
                    ))
                } else {
                    Outcome::Failed(failures.join("; "))
                }
            })
            .await;
            let Some(window) = weak.upgrade() else {
                return;
            };
            match outcome {
                Ok(outcome) => {
                    window.report(&outcome);
                    window.load();
                }
                Err(_) => window.toast("Could not move to Trash", "The operation did not complete"),
            }
        });
    }

    /// Restores the selected items from the Trash back to their original folders.
    fn restore_selection(self: &Rc<Self>) {
        let paths: Vec<PathBuf> = self
            .selected_entries()
            .iter()
            .map(|entry| entry.path.clone())
            .collect();
        if paths.is_empty() {
            return;
        }
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let outcome = gtk::gio::spawn_blocking(move || {
                let mut failures = Vec::new();
                let mut restored = 0usize;
                for path in &paths {
                    match ops::restore(path) {
                        Ok(_) => restored += 1,
                        Err(error) => failures.push(error),
                    }
                }
                if failures.is_empty() {
                    Outcome::Done(format!(
                        "Restored {restored} {}",
                        if restored == 1 { "item" } else { "items" }
                    ))
                } else {
                    Outcome::Failed(failures.join("; "))
                }
            })
            .await;
            let Some(window) = weak.upgrade() else {
                return;
            };
            match outcome {
                Ok(outcome) => {
                    window.report(&outcome);
                    window.load();
                }
                Err(_) => window.toast("Restore failed", "The operation did not complete"),
            }
        });
    }

    /// Confirms and permanently clears the Trash.
    ///
    /// Available from anywhere: the toolbar/folder menu only offers it while
    /// browsing Trash, while the sidebar's Trash context menu offers it from
    /// any folder.
    fn empty_trash(self: &Rc<Self>) {
        let files_dir = crate::path::trash_dir(&self.data_home);
        self.confirm(
            "Empty Trash?",
            "All items in the Trash will be permanently deleted and cannot be recovered.",
            "Empty Trash",
            move |window| {
                let weak = Rc::downgrade(window);
                let files_dir = files_dir.clone();
                glib::spawn_future_local(async move {
                    let outcome =
                        gtk::gio::spawn_blocking(move || ops::empty_trash(&files_dir)).await;
                    let Some(window) = weak.upgrade() else {
                        return;
                    };
                    match outcome {
                        Ok(Ok(0)) => {
                            window.report(&Outcome::Done("Trash is already empty".to_string()));
                            if window.in_trash() {
                                window.load();
                            }
                        }
                        Ok(Ok(count)) => {
                            window.report(&Outcome::Done(format!(
                                "Emptied Trash ({count} {})",
                                if count == 1 { "item" } else { "items" }
                            )));
                            if window.in_trash() {
                                window.load();
                            }
                        }
                        Ok(Err(error)) => {
                            window.report(&Outcome::Failed(error));
                        }
                        Err(_) => {
                            window.toast("Could not empty Trash", "The operation did not complete");
                        }
                    }
                });
            },
        );
    }

    /// Reverses the latest recorded rename or move and reports the outcome.
    fn undo(self: &Rc<Self>) {
        let Some(op) = self.undo.borrow_mut().pop() else {
            self.toast("Nothing to undo", "No recent rename or move to reverse");
            return;
        };
        let kind = op.kind;
        let restored_path = op.from.clone();
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let outcome = gtk::gio::spawn_blocking(move || match ops::undo(&op) {
                Ok(_) => Outcome::Done(String::new()),
                Err(error) => Outcome::Failed(error),
            })
            .await;
            let Some(window) = weak.upgrade() else {
                return;
            };
            match outcome {
                Ok(Outcome::Done(_)) => {
                    let title = match kind {
                        ops::UndoKind::Rename => "Rename undone",
                        ops::UndoKind::Move => "Move undone",
                    };
                    let name = restored_path
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_else(|| restored_path.display().to_string());
                    window.toast(title, &format!("Restored `{name}`"));
                    window.load();
                }
                Ok(Outcome::Failed(error)) => window.toast("Undo failed", &error),
                Err(_) => window.toast("Undo failed", "The operation did not complete"),
            }
        });
    }

    /// Permanently deletes the selection after confirmation.
    fn delete_selection(self: &Rc<Self>) {
        let selected = self.selected_entries();
        if selected.is_empty() {
            return;
        }
        let paths: Vec<PathBuf> = selected.iter().map(|entry| entry.path.clone()).collect();
        let count = paths.len();
        self.confirm(
            "Delete permanently?",
            &format!(
                "{count} {} will be deleted and cannot be recovered.",
                if count == 1 { "item" } else { "items" }
            ),
            "Delete",
            move |window| {
                let paths = paths.clone();
                let weak = Rc::downgrade(window);
                glib::spawn_future_local(async move {
                    let outcome = gtk::gio::spawn_blocking(move || {
                        let mut failures = Vec::new();
                        for path in &paths {
                            if let Err(error) = ops::delete(path) {
                                failures.push(error);
                            }
                        }
                        if failures.is_empty() {
                            Outcome::Done(format!("Deleted {count} items"))
                        } else {
                            Outcome::Failed(failures.join("; "))
                        }
                    })
                    .await;
                    let Some(window) = weak.upgrade() else {
                        return;
                    };
                    match outcome {
                        Ok(outcome) => {
                            window.report(&outcome);
                            window.load();
                        }
                        Err(_) => window.toast("Delete failed", "The operation did not complete"),
                    }
                });
            },
        );
    }

    /// Opens Properties for the selection (or the current folder).
    fn open_properties(self: &Rc<Self>) {
        let selected = self.selected_entries();
        if selected.len() > 1 {
            PropertiesDialog::open_multi(self.window.window(), &selected);
            return;
        }
        let entry = match selected.into_iter().next() {
            Some(entry) => entry,
            None => {
                let path = self.current_path();
                let name = path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| path.display().to_string());
                Entry::new(name, path, crate::Kind::Directory, 0, 0, false)
            }
        };
        let weak = Rc::downgrade(self);
        PropertiesDialog::open(self.window.window(), &entry, move |applied| {
            if let Some(view) = weak.upgrade() {
                view.refresh_after_apply(applied);
            }
        });
    }

    /// Extracts each archive into a fresh `<stem>` folder under `chosen_parent`,
    /// or under its own folder when `chosen_parent` is `None` ("Extract Here").
    fn extract_archives(self: &Rc<Self>, archives: Vec<PathBuf>, chosen_parent: Option<PathBuf>) {
        if archives.is_empty() {
            return;
        }
        self.close_context_menus();
        let previous = self.archive_cancel.borrow().clone();
        previous.cancel();
        let cancel = Cancel::new();
        *self.archive_cancel.borrow_mut() = cancel.clone();
        let generation = self.archive_generation.get() + 1;
        self.archive_generation.set(generation);
        self.archive_busy.set(true);
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let mut destinations = Vec::new();
            let mut errors = Vec::new();
            let mut cancelled = false;
            for archive in &archives {
                match archive::extract_archive(archive, chosen_parent.as_deref(), cancel.clone())
                    .await
                {
                    Ok(destination) => destinations.push(destination),
                    Err(error) => {
                        if error == "Cancelled" {
                            cancelled = true;
                            break;
                        }
                        errors.push(error);
                    }
                }
            }
            let Some(window) = weak.upgrade() else {
                return;
            };
            if window.archive_generation.get() != generation {
                return;
            }
            window.archive_busy.set(false);
            if !errors.is_empty() {
                window.toast("Extraction failed", &errors.join("; "));
            } else if !cancelled && !destinations.is_empty() {
                let message = if destinations.len() == 1 {
                    format!(
                        "Extracted to `{}`",
                        destinations[0]
                            .file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                    )
                } else {
                    format!("Extracted {} archives", destinations.len())
                };
                window.toast("Extraction complete", &message);
            }
            if !destinations.is_empty() {
                window.load();
            } else {
                // Filesystem events raised while the child was extracting were
                // coalesced into the busy flag; pick them up once now.
                window.schedule_live_reload();
            }
        });
    }

    /// Asks for a destination folder, then extracts the selected archives into
    /// a fresh `<stem>` folder inside it.
    fn extract_archives_dialog(self: &Rc<Self>, archives: Vec<PathBuf>) {
        let current_path = self.current_path();
        let weak = Rc::downgrade(self);
        TupaiFilePicker::new(Some(self.window.window()), TupaiFilePickerMode::OpenFolders)
            .set_title("Extract to…")
            .set_initial_folder(&current_path)
            .connect_accept(move |paths| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                let Some(path) = paths.first().cloned() else {
                    return;
                };
                window.extract_archives(archives.clone(), Some(path));
            })
            .connect_cancel(move || {})
            .present();
    }

    /// Opens the Tupai-styled modal Compress dialog for the current selection.
    fn prompt_compress(self: &Rc<Self>) {
        let selected = self.selected_entries();
        if selected.is_empty() {
            return;
        }
        let paths: Vec<PathBuf> = selected.iter().map(|entry| entry.path.clone()).collect();
        let default_base = if selected.len() == 1 {
            let entry = &selected[0];
            if entry.kind.is_dir() || entry.extension.is_empty() {
                entry.name.clone()
            } else {
                entry
                    .name
                    .rsplit_once('.')
                    .map(|(stem, _)| stem.to_string())
                    .filter(|stem| !stem.is_empty())
                    .unwrap_or_else(|| entry.name.clone())
            }
        } else {
            self.current_path()
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| "archive".to_string())
        };
        let directory = self.current_path();
        let dialog = TupaiDialog::new(Some(self.window.window()), "Compress", 420, 250);
        dialog.set_min_size(380, 225);
        dialog.window().set_modal(true);

        let body = GtkBox::new(Orientation::Vertical, 8);
        body.set_margin_top(12);
        body.set_margin_bottom(8);
        body.set_margin_start(12);
        body.set_margin_end(12);

        let name_label = Label::new(Some("Archive name"));
        name_label.add_css_class("tupai-caption");
        name_label.set_halign(gtk::Align::Start);
        body.append(&name_label);
        let entry = gtk::Entry::new();
        entry.set_text(&default_base);
        entry.set_hexpand(true);
        entry.add_css_class("tupai-property-name");
        body.append(&entry);

        let format_label = Label::new(Some("Format"));
        format_label.add_css_class("tupai-caption");
        format_label.set_halign(gtk::Align::Start);
        body.append(&format_label);
        let format_labels: Vec<&str> = ArchiveFormat::COMPRESS_FORMATS
            .iter()
            .map(|format| format.label())
            .collect();
        let dropdown = gtk::DropDown::from_strings(&format_labels);
        body.append(&dropdown);

        let preview = Label::new(None);
        preview.add_css_class("tupai-caption");
        preview.set_halign(gtk::Align::Start);
        body.append(&preview);
        let warning = Label::new(None);
        warning.add_css_class("tupai-inline-warning");
        warning.set_halign(gtk::Align::Start);
        warning.set_visible(false);
        body.append(&warning);
        dialog.content().append(&body);

        let cancel = Button::with_label("Cancel");
        cancel.add_css_class("tupai-secondary");
        let accept = Button::with_label("Compress");
        accept.add_css_class("tupai-primary");

        let refresh = {
            let entry = entry.clone();
            let dropdown = dropdown.clone();
            let warning = warning.clone();
            let accept = accept.clone();
            let preview = preview.clone();
            Rc::new(move || {
                let index = dropdown.selected() as usize;
                let format = ArchiveFormat::COMPRESS_FORMATS
                    .get(index)
                    .copied()
                    .unwrap_or(ArchiveFormat::Zip);
                match archive::validate_archive_name(&entry.text()) {
                    Ok(base) => {
                        warning.set_visible(false);
                        accept.set_sensitive(true);
                        let name = archive::archive_file_name(&base, format);
                        preview.set_text(&format!("Creates `{name}` here"));
                    }
                    Err(reason) => {
                        warning.set_text(&reason);
                        warning.set_visible(true);
                        accept.set_sensitive(false);
                        preview.set_text("");
                    }
                }
            })
        };
        {
            let refresh = refresh.clone();
            entry.connect_changed(move |_| refresh());
        }
        {
            let refresh = refresh.clone();
            dropdown.connect_selected_notify(move |_| refresh());
        }
        refresh();

        let submit: Rc<dyn Fn()> = {
            let dialog = dialog.clone();
            let entry = entry.clone();
            let dropdown = dropdown.clone();
            let weak = Rc::downgrade(self);
            let paths = paths.clone();
            let directory = directory.clone();
            Rc::new(move || {
                let Ok(base) = archive::validate_archive_name(&entry.text()) else {
                    return;
                };
                let index = dropdown.selected() as usize;
                let format = ArchiveFormat::COMPRESS_FORMATS
                    .get(index)
                    .copied()
                    .unwrap_or(ArchiveFormat::Zip);
                dialog.close();
                if let Some(window) = weak.upgrade() {
                    window.compress_paths(directory.clone(), paths.clone(), base, format);
                }
            })
        };
        {
            let submit = submit.clone();
            accept.connect_clicked(move |_| submit());
        }
        {
            let submit = submit.clone();
            entry.connect_activate(move |_| submit());
        }
        {
            let dialog = dialog.clone();
            cancel.connect_clicked(move |_| dialog.close());
        }
        {
            let key_dialog = dialog.clone();
            let key = gtk::EventControllerKey::new();
            key.set_propagation_phase(gtk::PropagationPhase::Capture);
            key.connect_key_pressed(move |_, keyval, _, _| {
                if keyval == gtk::gdk::Key::Escape {
                    key_dialog.close();
                    glib::Propagation::Stop
                } else {
                    glib::Propagation::Proceed
                }
            });
            dialog.window().add_controller(key);
        }
        dialog.add_action(&cancel);
        dialog.add_action(&accept);
        dialog.present();
        entry.grab_focus();
        entry.select_region(0, -1);
    }

    /// Creates a uniquely named archive in `directory` from `paths`.
    fn compress_paths(
        self: &Rc<Self>,
        directory: PathBuf,
        paths: Vec<PathBuf>,
        base: String,
        format: ArchiveFormat,
    ) {
        self.close_context_menus();
        let archive_path = archive::unique_archive_path(&directory, &base, format);
        let previous = self.archive_cancel.borrow().clone();
        previous.cancel();
        let cancel = Cancel::new();
        *self.archive_cancel.borrow_mut() = cancel.clone();
        let generation = self.archive_generation.get() + 1;
        self.archive_generation.set(generation);
        self.archive_busy.set(true);
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let result =
                archive::create_archive(format, &archive_path, &paths, &directory, cancel).await;
            let Some(window) = weak.upgrade() else {
                return;
            };
            if window.archive_generation.get() != generation {
                return;
            }
            window.archive_busy.set(false);
            match result {
                Ok(path) => {
                    let name = path
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_else(|| path.display().to_string());
                    window.toast("Archive created", &format!("`{name}`"));
                    window.load();
                }
                Err(error) => {
                    if error != "Cancelled" {
                        window.toast("Compression failed", &error);
                    }
                    window.schedule_live_reload();
                }
            }
        });
    }

    /// Opens a terminal in the current folder.
    fn open_terminal(self: &Rc<Self>) {
        let directory = self.current_path();
        let Some(terminal) = self.resolve_terminal() else {
            self.toast(
                "No terminal found",
                "Install a terminal emulator to use this.",
            );
            return;
        };
        let launch = build_terminal_launch(&terminal, &directory);
        let launcher = gtk::gio::SubprocessLauncher::new(gtk::gio::SubprocessFlags::STDOUT_SILENCE);
        // `delima-files` is already a live Wayland/GTK client: its own
        // environment is the correct session for a child, so the live
        // WAYLAND_DISPLAY/DISPLAY/XDG_* and PATH are inherited untouched.
        for variable in &launch.environment.clear {
            launcher.unsetenv(variable);
        }
        for (name, value) in &launch.environment.set {
            launcher.setenv(name, value, true);
        }
        launcher.set_cwd(&launch.cwd);
        let argv = launch.argv();
        match launcher.spawn(&argv) {
            Ok(process) => {
                let program = launch.program.clone();
                let weak = Rc::downgrade(self);
                glib::spawn_future_local(async move {
                    if let Err(error) = process.wait_check_future().await {
                        let message = format!(
                            "terminal `{}` exited with an error: {error}",
                            program.display()
                        );
                        eprintln!("delima-files: {message}");
                        if let Some(window) = weak.upgrade() {
                            window.toast("Terminal closed with an error", &message);
                        }
                    }
                });
            }
            Err(error) => {
                let message = format!(
                    "could not spawn terminal `{}`: {error}",
                    launch.program.display()
                );
                eprintln!("delima-files: {message}");
                self.toast("Could not open a terminal", &message);
            }
        }
    }

    /// Picks the terminal: DELIMA default apps, `xdg-terminals.list`,
    /// `$TERMINAL`, then a built-in candidate list.
    fn resolve_terminal(&self) -> Option<PathBuf> {
        let config = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .unwrap_or_else(|| self.home.join(".config"));
        let default_apps = std::fs::read_to_string(config.join("delima/default-apps.conf")).ok();
        let xdg_list = std::fs::read_to_string(config.join("xdg-terminals.list")).ok();
        let env = std::env::var("TERMINAL").ok();
        let exe = std::env::current_exe().ok();
        let path_env = std::env::var_os("PATH");
        terminal_candidates(default_apps.as_deref(), xdg_list.as_deref(), env.as_deref())
            .into_iter()
            .find_map(|name| resolve_terminal_program(&name, exe.as_deref(), path_env.as_deref()))
    }

    /// Compact centered name dialog used by Rename, New Folder and device
    /// aliases.
    ///
    /// Non-blocking (the window stays usable), pre-selects the filename stem
    /// where sensible, validates live and only submits a valid name.
    #[allow(clippy::too_many_arguments)]
    fn prompt_name_dialog(
        self: &Rc<Self>,
        title: &str,
        accept_label: &str,
        initial: &str,
        caption: Option<&str>,
        select_chars: Option<usize>,
        validate: NameValidator,
        on_accept: NameHandler,
    ) {
        let height = if caption.is_some() { 195 } else { 170 };
        let dialog = TupaiDialog::new(Some(self.window.window()), title, 380, height);
        dialog.set_min_size(340, 150);
        dialog.window().set_modal(false);

        let body = GtkBox::new(Orientation::Vertical, 6);
        body.set_margin_top(12);
        body.set_margin_bottom(6);
        body.set_margin_start(12);
        body.set_margin_end(12);
        let entry = gtk::Entry::new();
        entry.set_text(initial);
        entry.set_hexpand(true);
        entry.add_css_class("tupai-property-name");
        body.append(&entry);
        if let Some(caption) = caption {
            let note = Label::new(Some(caption));
            note.add_css_class("tupai-caption");
            note.set_halign(gtk::Align::Start);
            note.set_wrap(true);
            body.append(&note);
        }
        let warning = Label::new(None);
        warning.add_css_class("tupai-inline-warning");
        warning.set_halign(gtk::Align::Start);
        warning.set_visible(false);
        body.append(&warning);
        dialog.content().append(&body);

        let cancel = Button::with_label("Cancel");
        cancel.add_css_class("tupai-secondary");
        let accept = Button::with_label(accept_label);
        accept.add_css_class("tupai-primary");

        // Live validation: the accept button is disabled and the reason shown
        // as soon as the candidate is invalid or already exists.
        let refresh = {
            let entry = entry.clone();
            let warning = warning.clone();
            let accept = accept.clone();
            let validate = Rc::clone(&validate);
            Rc::new(move || match validate(&entry.text()) {
                Ok(()) => {
                    warning.set_visible(false);
                    accept.set_sensitive(true);
                }
                Err(reason) => {
                    warning.set_text(&reason);
                    warning.set_visible(true);
                    accept.set_sensitive(false);
                }
            })
        };
        {
            let refresh = refresh.clone();
            entry.connect_changed(move |_| refresh());
        }
        refresh();

        let submit: Rc<dyn Fn()> = {
            let dialog = dialog.clone();
            let entry = entry.clone();
            let validate = Rc::clone(&validate);
            let on_accept = Rc::clone(&on_accept);
            let weak = Rc::downgrade(self);
            Rc::new(move || {
                if validate(&entry.text()).is_err() {
                    return;
                }
                let name = entry.text().to_string();
                dialog.close();
                if let Some(window) = weak.upgrade() {
                    on_accept(&window, name);
                }
            })
        };
        {
            let submit = submit.clone();
            accept.connect_clicked(move |_| submit());
        }
        {
            let submit = submit.clone();
            entry.connect_activate(move |_| submit());
        }
        {
            let dialog = dialog.clone();
            cancel.connect_clicked(move |_| dialog.close());
        }
        // Escape dismisses; Enter submits only while the name is valid.
        {
            let key_dialog = dialog.clone();
            let key = gtk::EventControllerKey::new();
            key.set_propagation_phase(gtk::PropagationPhase::Capture);
            key.connect_key_pressed(move |_, keyval, _, _| {
                if keyval == gtk::gdk::Key::Escape {
                    key_dialog.close();
                    gtk::glib::Propagation::Stop
                } else {
                    gtk::glib::Propagation::Proceed
                }
            });
            dialog.window().add_controller(key);
        }
        dialog.add_action(&cancel);
        dialog.add_action(&accept);
        dialog.present();
        entry.grab_focus();
        entry.select_region(0, select_chars.map_or(-1, |chars| chars as i32));
    }

    /// Shows a centered confirmation in Tupai chrome.
    fn confirm(
        self: &Rc<Self>,
        title: &str,
        body_text: &str,
        accept_label: &str,
        on_accept: impl Fn(&Rc<Self>) + 'static,
    ) {
        let dialog = TupaiDialog::new(Some(self.window.window()), title, 420, 210);
        dialog.set_min_size(380, 180);
        dialog.window().set_modal(true);

        let body = GtkBox::new(Orientation::Vertical, 12);
        body.set_margin_top(8);
        body.set_margin_bottom(8);
        body.set_margin_start(12);
        body.set_margin_end(12);
        let label = Label::new(Some(body_text));
        label.set_wrap(true);
        label.set_halign(gtk::Align::Start);
        label.set_xalign(0.0);
        body.append(&label);
        dialog.content().append(&body);

        let cancel = Button::with_label("Cancel");
        cancel.add_css_class("tupai-secondary");
        let accept = Button::with_label(accept_label);
        accept.add_css_class("tupai-destructive");
        {
            let dialog = dialog.clone();
            cancel.connect_clicked(move |_| dialog.close());
        }
        {
            let dialog = dialog.clone();
            let weak = Rc::downgrade(self);
            accept.connect_clicked(move |_| {
                dialog.close();
                if let Some(window) = weak.upgrade() {
                    on_accept(&window);
                }
            });
        }
        {
            let key_dialog = dialog.clone();
            let key = gtk::EventControllerKey::new();
            key.set_propagation_phase(gtk::PropagationPhase::Capture);
            key.connect_key_pressed(move |_, keyval, _, _| {
                if keyval == gtk::gdk::Key::Escape {
                    key_dialog.close();
                    gtk::glib::Propagation::Stop
                } else {
                    gtk::glib::Propagation::Proceed
                }
            });
            dialog.window().add_controller(key);
        }
        dialog.add_action(&cancel);
        dialog.add_action(&accept);
        dialog.present();
    }

    /// Reports an operation outcome in the header subtitle.
    fn report(&self, outcome: &Outcome) {
        self.window.header().set_subtitle(Some(outcome.message()));
    }

    /// Shows a transient message.
    fn toast(&self, title: &str, body: &str) {
        self.window
            .header()
            .set_subtitle(Some(&format!("{title}: {body}")));
    }

    /// Shows a clear warning dialog when an operation is blocked or fails.
    fn show_warning(&self, title: &str, message: &str) {
        let dialog = TupaiDialog::new(Some(self.window.window()), title, 420, 200);
        dialog.set_min_size(360, 170);
        dialog.window().set_modal(true);
        let body = GtkBox::new(Orientation::Vertical, 8);
        body.set_margin_top(4);
        body.set_margin_bottom(4);
        body.set_margin_start(2);
        body.set_margin_end(2);
        let label = Label::new(Some(message));
        label.set_wrap(true);
        label.set_halign(gtk::Align::Start);
        label.set_xalign(0.0);
        body.append(&label);
        dialog.content().append(&body);
        let close = Button::with_label("Close");
        close.add_css_class("tupai-primary");
        {
            let dialog = dialog.clone();
            close.connect_clicked(move |_| dialog.close());
        }
        dialog.add_action(&close);
        dialog.present();
    }

    /// Presents the window.
    pub fn present(&self) {
        self.window.present();
    }

    /// Quits through the window's close path, which tears down monitors and
    /// popovers first.
    fn quit(self: &Rc<Self>) {
        self.close_context_menus();
        self.window.window().close();
    }

    /// Handles `--select` / `ShowItems` for this window.
    pub fn reveal_path(self: &Rc<Self>, target: &Path) {
        self.select_path(target);
        self.present();
        self.write_probe();
    }

    /// Handles `ShowFolders`: switch to an existing tab already showing
    /// `folder`, or open a new tab there. A folder target opens itself and is
    /// never selected as a row inside its own listing.
    pub fn reveal_folder(self: &Rc<Self>, folder: &Path) {
        let folder = normalize(folder);
        *self.pending_select.borrow_mut() = None;
        if normalize(&self.current_path()) != folder {
            let _ = self.tabs.borrow_mut().select_target(&folder);
            self.load();
        }
        self.present();
        self.write_probe();
    }

    /// Tab count of the open window.
    pub fn tab_count(&self) -> usize {
        self.tabs.borrow().len()
    }

    /// Name of the selected entry, if any.
    pub fn selected_name(&self) -> Option<String> {
        self.selected_entries()
            .first()
            .map(|entry| entry.name.clone())
    }

    /// Writes a machine-readable state report when `DELIMA_FILES_PROBE` names a
    /// file.
    ///
    /// The verify harness cannot read a client's widgets, so the client reports
    /// the two facts that matter for the reveal contract: how many tabs are open
    /// and which entry is selected.
    fn write_probe(&self) {
        let Some(path) = std::env::var_os("DELIMA_FILES_PROBE") else {
            return;
        };
        let selected = self.selected_name().unwrap_or_default();
        // Preserve the bus name the application published at startup: the probe
        // file is the only channel back to the harness, so it must hold both.
        let existing = std::fs::read_to_string(&path).unwrap_or_default();
        let bus = existing
            .lines()
            .find(|line| line.starts_with("bus="))
            .unwrap_or("bus=");
        let tabs = self.tabs.borrow();
        let mut line = format!(
            "{bus}\ntabs={}\nselected={}\npath={}\nactive={}\n",
            tabs.len(),
            selected,
            self.current_path().display(),
            tabs.active_index()
        );
        for (index, tab) in tabs.all().iter().enumerate() {
            line.push_str(&format!(
                "tab{index}.path={}\ntab{index}.sort={:?}\ntab{index}.hidden={}\ntab{index}.query={}\n",
                tab.path.display(),
                tab.sort,
                tab.show_hidden,
                tab.query
            ));
        }
        let _ = std::fs::write(path, line);
    }
}


/// Finds the toolbar's filter search entry without coupling the window to the
/// toolbar's private widget layout.
fn find_filter_entry(widget: &gtk::Widget) -> Option<gtk::SearchEntry> {
    if let Some(entry) = widget.downcast_ref::<gtk::SearchEntry>() {
        return Some(entry.clone());
    }
    let mut child = widget.first_child();
    while let Some(next) = child {
        if let Some(found) = find_filter_entry(&next) {
            return Some(found);
        }
        child = next.next_sibling();
    }
    None
}

/// Appends groups of context-menu items, inserting separators between groups.
fn append_menu_groups(popover: &Popover, body: &GtkBox, groups: Vec<MenuGroup>) {
    for group in groups {
        if group.is_empty() {
            continue;
        }
        if body.first_child().is_some() {
            body.append(&Separator::new(Orientation::Horizontal));
        }
        for (label, accel, action) in group {
            let button = crate::ui::sidebar::context_item(&label, accel);
            let popover = popover.clone();
            // Wayland checks keyboard focus when setting the selection. Popping
            // down first can leave GDK with only a process-local clipboard.
            // Accelerators stay the same for singular and plural menu labels.
            let publishes = matches!(accel, Some("Ctrl+C" | "Ctrl+X" | "Ctrl+Shift+C"));
            button.connect_clicked(move |_| {
                if publishes {
                    action();
                    popover.popdown();
                } else {
                    popover.popdown();
                    action();
                }
            });
            body.append(&button);
        }
    }
}

/// Local archive paths among a selection.
fn archive_paths(entries: &[Entry]) -> Vec<PathBuf> {
    entries
        .iter()
        .filter(|entry| !entry.kind.is_dir() && ArchiveFormat::detect(&entry.path).is_some())
        .map(|entry| entry.path.clone())
        .collect()
}

/// The folder name for the window title.
fn folder_label(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "/".to_string())
}

/// The start folder for a launch, honouring `--select`.
pub fn initial_path(select: Option<&Path>) -> PathBuf {
    match select {
        Some(target) => selection_parent(target),
        None => glib::home_dir(),
    }
}

/// Parses the command line without extra dependencies.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Options {
    /// Folder to open.
    pub path: Option<PathBuf>,
    /// Item to select after opening its folder.
    pub select: Option<PathBuf>,
    /// Print usage and exit.
    pub help: bool,
}

impl Options {
    /// Parses arguments (without the program name).
    pub fn parse(args: impl IntoIterator<Item = String>) -> Self {
        let mut options = Self::default();
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--select" => options.select = args.next().map(PathBuf::from),
                "--path" => options.path = args.next().map(PathBuf::from),
                "--help" | "-h" => options.help = true,
                other if other.starts_with("--select=") => {
                    options.select = Some(PathBuf::from(&other["--select=".len()..]));
                }
                other if other.starts_with("--path=") => {
                    options.path = Some(PathBuf::from(&other["--path=".len()..]));
                }
                other if !other.starts_with('-') => {
                    options.path = Some(PathBuf::from(other));
                }
                _ => {}
            }
        }
        options
    }

    /// The folder to open first.
    pub fn start_path(&self) -> PathBuf {
        match (&self.select, &self.path) {
            (Some(target), _) => selection_parent(target),
            (None, Some(path)) => normalize(path),
            (None, None) => glib::home_dir(),
        }
    }
}

/// The usage line.
pub fn usage() -> &'static str {
    "\
File Manager

USAGE:
    delima-files [OPTIONS] [PATH]

OPTIONS:
    --select <PATH>   Open the folder containing PATH and select it
    --path <PATH>     Open PATH
    -h, --help        Show this help
"
}

fn offers_files(formats: &gtk::gdk::ContentFormats) -> bool {
    formats.contain_mime_type("x-special/gnome-copied-files")
        || formats.contain_mime_type("text/uri-list")
        || formats.contains_type(gtk::gdk::FileList::static_type())
}

/// Reads copied files from the system clipboard as `(cut, paths)`.
async fn read_system_files(clipboard: &gtk::gdk::Clipboard) -> Option<(bool, Vec<PathBuf>)> {
    let formats = clipboard.formats();
    if formats.contain_mime_type("x-special/gnome-copied-files")
        && let Some(text) = read_mime(clipboard, "x-special/gnome-copied-files").await
        && let Some(found) = ops::parse_gnome_copied_files(&text)
    {
        return Some(found);
    }
    if formats.contain_mime_type("text/uri-list")
        && let Some(text) = read_mime(clipboard, "text/uri-list").await
    {
        let paths = ops::parse_uri_list(&text);
        if !paths.is_empty() {
            return Some((false, paths));
        }
    }
    if formats.contains_type(gtk::gdk::FileList::static_type())
        && let Ok(value) = clipboard
            .read_value_future(gtk::gdk::FileList::static_type(), glib::Priority::DEFAULT)
            .await
        && let Ok(list) = value.get::<gtk::gdk::FileList>()
    {
        let paths: Vec<PathBuf> = list.files().iter().filter_map(FileExt::path).collect();
        if !paths.is_empty() {
            return Some((false, paths));
        }
    }
    let text = clipboard.read_text_future().await.ok()??;
    let paths = ops::parse_uri_list(&text);
    if !paths.is_empty() {
        return Some((false, paths));
    }
    // Copy Path publishes plain absolute paths with no file flavour. Paste
    // them as a COPY (never cut), but only when every line names an existing
    // absolute local path.
    let paths = ops::parse_existing_plain_paths(&text);
    (!paths.is_empty()).then_some((false, paths))
}

/// Reads one MIME flavour of the clipboard as UTF-8 text.
async fn read_mime(clipboard: &gtk::gdk::Clipboard, mime: &str) -> Option<String> {
    let (stream, _) = clipboard
        .read_future(&[mime], glib::Priority::DEFAULT)
        .await
        .ok()?;
    let mut data = Vec::new();
    loop {
        let chunk = stream
            .read_bytes_future(64 * 1024, glib::Priority::DEFAULT)
            .await
            .ok()?;
        if chunk.is_empty() || data.len() > 16 * 1024 * 1024 {
            break;
        }
        data.extend_from_slice(&chunk);
    }
    String::from_utf8(data).ok()
}

/// Environment changes applied to a spawned terminal.
///
/// `delima-files` is already a live GTK/Wayland client, so the child must
/// inherit its session unchanged: the lists stay empty and no display or
/// config variable is cleared or rewritten.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct LaunchEnvironment {
    clear: Vec<&'static str>,
    set: Vec<(&'static str, std::ffi::OsString)>,
}

/// The resolved program, argv, working directory and environment for opening a
/// terminal in a folder.
#[derive(Clone, Debug, PartialEq, Eq)]
struct TerminalLaunch {
    program: PathBuf,
    args: Vec<std::ffi::OsString>,
    cwd: PathBuf,
    environment: LaunchEnvironment,
}

impl TerminalLaunch {
    /// Program plus arguments, in spawn order.
    fn argv(&self) -> Vec<&std::ffi::OsStr> {
        let mut argv = Vec::with_capacity(self.args.len() + 1);
        argv.push(self.program.as_os_str());
        argv.extend(self.args.iter().map(std::ffi::OsString::as_os_str));
        argv
    }
}

/// Builds the launch for `program` opening in `directory`.
fn build_terminal_launch(program: &Path, directory: &Path) -> TerminalLaunch {
    let name = program
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| program.display().to_string());
    let arguments = terminal_arguments(&name, directory.as_os_str());
    TerminalLaunch {
        program: program.to_path_buf(),
        args: arguments
            .into_iter()
            .map(std::ffi::OsString::from)
            .collect(),
        cwd: directory.to_path_buf(),
        environment: LaunchEnvironment::default(),
    }
}

/// Resolves a terminal candidate: absolute paths must be files, bare names go
/// through the running binary's sibling directory, then `PATH`, then the build
/// tree.
fn resolve_terminal_program(
    name: &str,
    exe: Option<&Path>,
    paths: Option<&std::ffi::OsStr>,
) -> Option<PathBuf> {
    let name = name.trim().trim_matches(['"', '\'']);
    if name.is_empty() {
        return None;
    }
    if name.contains('/') {
        let path = PathBuf::from(name);
        let path = if path.is_absolute() {
            path
        } else {
            std::env::current_dir().ok()?.join(path)
        };
        return path.is_file().then_some(path);
    }
    if let Some(sibling) = exe
        .and_then(Path::parent)
        .map(|directory| directory.join(name))
        .filter(|candidate| candidate.is_file())
    {
        return Some(sibling);
    }
    if let Some(found) = paths.and_then(|paths| {
        std::env::split_paths(paths)
            .map(|directory| directory.join(name))
            .find(|candidate| candidate.is_file())
    }) {
        return Some(found);
    }
    ["./target/release", "./target/debug"]
        .into_iter()
        .map(|directory| PathBuf::from(directory).join(name))
        .find(|candidate| candidate.is_file())
}

/// Arguments that tell `terminal` to start in `directory`.
///
/// Each terminal has its own flag for this. `delima-terminal` uses
/// `--working-directory` like the GNOME-family terminals (its parser also
/// accepts a positional DIRECTORY as a fallback).
fn terminal_arguments<'a>(
    terminal: &str,
    directory: &'a std::ffi::OsStr,
) -> Vec<&'a std::ffi::OsStr> {
    match terminal {
        "delima-terminal" | "gnome-terminal" | "ptyxis" | "kgx" | "alacritty" | "foot" => {
            vec![std::ffi::OsStr::new("--working-directory"), directory]
        }
        "konsole" => vec![std::ffi::OsStr::new("--workdir"), directory],
        "kitty" => vec![std::ffi::OsStr::new("--directory"), directory],
        _ => Vec::new(),
    }
}

/// Maps a `.desktop` id or command to the terminal program it launches.
fn terminal_program(entry: &str) -> Option<String> {
    let entry = entry.trim().trim_matches(['"', '\'']);
    let word = entry.split_whitespace().next()?.trim_matches(['"', '\'']);
    if word.is_empty() {
        return None;
    }
    let stem = word.strip_suffix(".desktop").unwrap_or(word);
    let program = match stem {
        "delima-terminal" => "delima-terminal",
        "org.gnome.Ptyxis" => "ptyxis",
        "org.gnome.Console" => "kgx",
        "org.gnome.Terminal" => "gnome-terminal",
        "org.kde.konsole" => "konsole",
        "Alacritty" => "alacritty",
        "foot" => "foot",
        "kitty" => "kitty",
        other => other.rsplit('.').next().unwrap_or(other),
    };
    let program = program.to_ascii_lowercase();
    (!program.is_empty()).then_some(program)
}

/// The `terminal=` value of `default-apps.conf`.
fn parse_default_terminal(conf: &str) -> Option<String> {
    conf.lines()
        .map(str::trim)
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| line.split_once('='))
        .find(|(key, _)| key.trim() == "terminal")
        .and_then(|(_, value)| terminal_program(value.trim()))
}

/// Entries of `xdg-terminals.list`, in order (`-` marks a disabled entry).
fn parse_xdg_terminals(list: &str) -> Vec<String> {
    list.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#') && !line.starts_with('-'))
        .filter_map(terminal_program)
        .collect()
}

/// Terminal programs to try, most preferred first.
fn terminal_candidates(
    default_apps: Option<&str>,
    xdg_list: Option<&str>,
    env: Option<&str>,
) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    out.extend(default_apps.and_then(parse_default_terminal));
    out.extend(xdg_list.map(parse_xdg_terminals).unwrap_or_default());
    out.extend(env.and_then(terminal_program));
    out.extend(
        [
            "delima-terminal",
            "ptyxis",
            "kgx",
            "gnome-terminal",
            "konsole",
            "alacritty",
            "foot",
            "kitty",
            "xterm",
        ]
        .map(String::from),
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Options {
        Options::parse(args.iter().map(|arg| arg.to_string()))
    }

    #[test]
    fn parses_select_in_both_forms() {
        assert_eq!(
            parse(&["--select", "/tmp/a.txt"]).select,
            Some(PathBuf::from("/tmp/a.txt"))
        );
        assert_eq!(
            parse(&["--select=/tmp/a.txt"]).select,
            Some(PathBuf::from("/tmp/a.txt"))
        );
    }

    #[test]
    fn positional_argument_is_a_path() {
        assert_eq!(
            parse(&["/usr/share"]).path,
            Some(PathBuf::from("/usr/share"))
        );
        assert_eq!(parse(&["--path", "/etc"]).path, Some(PathBuf::from("/etc")));
    }

    #[test]
    fn help_is_recognised() {
        assert!(parse(&["--help"]).help);
        assert!(parse(&["-h"]).help);
    }

    #[test]
    fn select_wins_over_path_for_the_start_folder() {
        let options = parse(&["--path", "/etc", "--select", "/tmp/a.txt"]);
        assert_eq!(options.start_path(), PathBuf::from("/tmp"));
    }

    #[test]
    fn folder_label_handles_root() {
        assert_eq!(folder_label(Path::new("/")), "/");
        assert_eq!(folder_label(Path::new("/home/tester")), "tester");
    }

    #[test]
    fn initial_path_follows_the_select_target() {
        let target = Path::new("/tmp/delima-files-missing/report.pdf");
        assert_eq!(
            initial_path(Some(target)),
            PathBuf::from("/tmp/delima-files-missing")
        );
    }

    /// A scratch directory removed on drop.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "delima-files-{name}-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("scratch directory");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Pumps the default GLib main context until `predicate` is true or the
    /// deadline elapses.
    fn pump_until(mut predicate: impl FnMut() -> bool, timeout: std::time::Duration) -> bool {
        let context = glib::MainContext::default();
        let deadline = std::time::Instant::now() + timeout;
        loop {
            while context.pending() {
                let _ = context.iteration(false);
            }
            if predicate() {
                return true;
            }
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// Set DELIMA_TERMINAL_TEST to the delima-terminal library test executable.
    #[gtk::test]
    #[ignore = "requires an isolated Wayland display and DELIMA_TERMINAL_TEST"]
    fn copy_path_menu_reaches_terminal() {
        use std::time::Duration;
        let terminal = std::env::var_os("DELIMA_TERMINAL_TEST").unwrap();
        let dir = Scratch::new("clipboard");
        let config = Scratch::new("clipboard-config");
        let path = dir.path().join("test path.txt");
        std::fs::write(&path, []).unwrap();
        let app = gtk::Application::builder()
            .application_id("io.delima.FilesClipboardTest")
            .flags(gtk::gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(gtk::gio::Cancellable::NONE).unwrap();
        let window = FilesWindow::new_with_config(
            &app,
            dir.path().to_path_buf(),
            config.path().to_path_buf(),
        );
        window.present();
        let timeout = Duration::from_secs(5);
        assert!(pump_until(|| model_has_name(&window, "test path.txt"), timeout));
        assert!(window.model.select_only_path(&path));
        let popover = window.build_context_popover();
        let body = popover.child().unwrap().downcast::<GtkBox>().unwrap();
        popover.set_parent(window.view.widget());
        popover.set_pointing_to(Some(&gtk::gdk::Rectangle::new(8, 8, 1, 1)));
        present_context_menu(&popover, &body);
        assert!(pump_until(|| popover.is_mapped() && body.has_focus(), timeout));
        let mut child = body.first_child();
        let button = loop {
            let widget = child.expect("Copy Path menu item");
            if let Some(button) = widget.downcast_ref::<Button>()
                && let Some(label) = button.child().and_then(|row| row.first_child())
                && label.downcast_ref::<gtk::Label>().is_some_and(|l| l.text() == "Copy Path")
            {
                break button.clone();
            }
            child = widget.next_sibling();
        };
        button.emit_clicked();
        let mut peer = std::process::Command::new(terminal)
            .args(["--ignored", "--exact", "pane::tests::paste_from_files_menu", "--nocapture"])
            .env("DELIMA_EXPECTED_PATH", &path)
            .spawn()
            .unwrap();
        assert!(pump_until(|| peer.try_wait().unwrap().is_some(), timeout));
        assert!(peer.wait().unwrap().success());
        window.window().window().close();
    }

    #[gtk::test]
    fn paste_menu_requires_a_file_offer() {
        use gtk::gdk::ContentFormats;
        assert!(!offers_files(&ContentFormats::new(&[
            "text/plain",
            "text/plain;charset=utf-8"
        ])));
        assert!(offers_files(&ContentFormats::new(&["text/uri-list"])));
        assert!(offers_files(&ContentFormats::new(&[
            "x-special/gnome-copied-files"
        ])));
        assert!(offers_files(&ContentFormats::for_type(
            gtk::gdk::FileList::static_type()
        )));
    }

    #[test]
    fn native_program_requires_format_and_permission_and_runs_in_parent() {
        use std::os::unix::fs::PermissionsExt;
        let scratch = Scratch::new("launch");
        let path = scratch.path().join("Test app");
        std::fs::write(&path, b"#!/bin/sh\ntouch ran\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(!crate::launch::is_native_program(&path));
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(crate::launch::is_native_program(&path));
        crate::launch::launch_native(&path).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while !scratch.path().join("ran").exists() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        std::fs::write(&path, b"plain text").unwrap();
        assert!(!crate::launch::is_native_program(&path));
        assert!(crate::launch::is_native_program(
            &std::env::current_exe().unwrap()
        ));
    }

    #[gtk::test]
    fn native_open_waits_for_run_and_honours_cancel() {
        use std::os::unix::fs::PermissionsExt;
        use std::time::Duration;

        let scratch = Scratch::new("confirm");
        let path = scratch.path().join("test program");
        let marker = scratch.path().join("ran");
        std::fs::write(&path, b"#!/bin/sh\ntouch ran\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        let app = gtk::Application::builder()
            .application_id("io.delima.DelimaFilesRunTest")
            .flags(gtk::gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(gtk::gio::Cancellable::NONE).unwrap();
        let config = Scratch::new("confirm-config");
        let window = FilesWindow::new_with_config(
            &app,
            scratch.path().to_path_buf(),
            config.path().to_path_buf(),
        );
        window.present();
        let timeout = Duration::from_secs(3);
        assert!(pump_until(
            || model_has_name(&window, "test program"),
            timeout
        ));
        for action in ["Cancel", "Run"] {
            window.activate_position(0);
            let mut target = None;
            assert!(pump_until(
                || {
                    for dialog in app.windows() {
                        if dialog.transient_for().as_ref()
                            != Some(window.window.window().upcast_ref())
                            || !dialog.is_visible()
                        {
                            continue;
                        }
                        let mut children = vec![dialog.upcast::<gtk::Widget>()];
                        while let Some(child) = children.pop() {
                            if let Some(button) = child.downcast_ref::<Button>()
                                && button.label().as_deref() == Some(action)
                            {
                                target = Some(button.clone());
                                return true;
                            }
                            let mut next = child.first_child();
                            while let Some(widget) = next {
                                next = widget.next_sibling();
                                children.push(widget);
                            }
                        }
                    }
                    false
                },
                timeout
            ));
            assert!(!marker.exists());
            target.unwrap().emit_clicked();
        }
        assert!(pump_until(|| marker.exists(), timeout));
        window.quit();
    }

    #[gtk::test]
    fn open_entry_reports_async_launch_errors_without_blocking() {
        use std::sync::mpsc;
        use std::time::{Duration, Instant};

        let scratch = Scratch::new("window-open-error");
        let missing = scratch.path().join("missing file ü.txt");
        let (tx, rx) = mpsc::channel();
        let started = Instant::now();
        crate::launch::launch_default_async(&missing, move |error| {
            let _ = tx.send(error.to_string());
        });
        assert!(
            started.elapsed() < Duration::from_millis(100),
            "launching a file must not block the GTK thread"
        );
        let mut message = None;
        assert!(
            pump_until(
                || match rx.try_recv() {
                    Ok(error) => {
                        message = Some(error);
                        true
                    }
                    Err(mpsc::TryRecvError::Empty) => false,
                    Err(mpsc::TryRecvError::Disconnected) => true,
                },
                Duration::from_secs(2)
            ),
            "the async launch callback must settle"
        );
        let message = message.expect("a missing file must report an error");
        assert!(message.contains("missing file ü.txt"), "{message}");
    }

    fn model_has_name(window: &FilesWindow, name: &str) -> bool {
        window
            .model
            .visible_entries()
            .iter()
            .any(|entry| entry.name == name)
    }

    /// Real archives extracted while a `FilesWindow` owns an active file
    /// monitor and has just used a row context popover: the popover must be
    /// detached cleanly, extraction must not crash the window, and the
    /// monitor must keep delivering live updates afterwards.
    #[gtk::test]
    fn extraction_with_open_popover_and_monitor_keeps_window_healthy() {
        use std::process::Command;
        use std::time::Duration;

        let scratch = Scratch::new("window-extract");
        let root = scratch.path();
        let source = root.join("source");
        std::fs::create_dir(&source).expect("source directory");
        std::fs::write(source.join("payload.txt"), b"hello from archive").unwrap();
        std::fs::write(source.join("second.txt"), b"second file").unwrap();

        let zip_path = root.join("photos.zip");
        let status = Command::new("zip")
            .arg("-q")
            .arg("-r")
            .arg(&zip_path)
            .arg("payload.txt")
            .arg("second.txt")
            .current_dir(&source)
            .status()
            .expect("zip must be installed for the extraction test");
        assert!(status.success(), "fixture zip creation failed");

        let tar_path = root.join("docs.tar.gz");
        let status = Command::new("tar")
            .arg("-czf")
            .arg(&tar_path)
            .arg("-C")
            .arg(&source)
            .arg("payload.txt")
            .status()
            .expect("tar must be installed for the extraction test");
        assert!(status.success(), "fixture tar.gz creation failed");

        let application = gtk::Application::builder()
            .application_id("io.delima.DelimaFilesWindowTest")
            .flags(gtk::gio::ApplicationFlags::NON_UNIQUE)
            .build();
        let registered = application.register(None::<&gtk::gio::Cancellable>);
        assert!(registered.is_ok(), "test application must register");

        let config = Scratch::new("window-extract-config");
        let window = FilesWindow::new_with_config(
            &application,
            root.to_path_buf(),
            config.path().to_path_buf(),
        );
        window.present();
        assert!(
            pump_until(
                || model_has_name(&window, "photos.zip") && model_has_name(&window, "docs.tar.gz"),
                Duration::from_secs(5)
            ),
            "the initial directory load must list the archive fixtures"
        );
        // The window's live monitor is installed for the current folder.
        assert!(window.monitor.borrow().is_some(), "monitor must be active");

        // Right-click on a row: select the archive and open its context menu,
        // parented to the stable view stack rather than the row widget.
        assert!(window.model.select_only_path(&zip_path));
        let popover = window.build_context_popover();
        assert!(popover.default_widget().is_none());
        let body = popover
            .child()
            .and_then(|child| child.downcast::<GtkBox>().ok())
            .expect("context popover must carry its body");
        assert!(body.is_focusable() && body.can_focus());
        let mut menu_rows = 0;
        let mut child = body.first_child();
        while let Some(widget) = child {
            if let Ok(button) = widget.clone().downcast::<Button>() {
                menu_rows += 1;
                assert!(
                    !button.is_focusable() && !button.can_focus() && !button.gets_focus_on_click(),
                    "context menu rows must never take focus"
                );
            }
            child = widget.next_sibling();
        }
        assert!(menu_rows > 0);
        popover.set_parent(window.view.widget());
        popover.set_pointing_to(Some(&gtk::gdk::Rectangle::new(8, 8, 1, 1)));
        present_context_menu(&popover, &body);
        assert!(
            pump_until(|| popover.is_mapped(), Duration::from_secs(2)),
            "the context popover must map"
        );
        assert!(
            pump_until(|| body.has_focus(), Duration::from_secs(2)),
            "the context menu body must own initial focus"
        );
        assert!(popover.parent().is_some());

        // Extract both real archives through the same path as "Extract Here".
        // `extract_archives` must close the active popover before unpacking.
        window.extract_archives(vec![zip_path.clone(), tar_path.clone()], None);
        assert!(
            pump_until(
                || model_has_name(&window, "photos") && model_has_name(&window, "docs"),
                Duration::from_secs(15)
            ),
            "the extracted folders must appear in the window"
        );
        assert!(
            root.join("photos").join("payload.txt").is_file(),
            "zip contents must be extracted"
        );
        assert!(
            root.join("docs").join("payload.txt").is_file(),
            "tar.gz contents must be extracted"
        );
        assert!(
            popover.parent().is_none(),
            "popover must detach after close"
        );
        assert!(
            window.context_popover.borrow().is_none(),
            "the active popover slot must clear"
        );
        assert!(
            window.window().window().is_visible(),
            "the file manager window must remain open"
        );

        // The monitor skipped events while extraction was running; after the
        // operation settles it must still reload a fresh filesystem change.
        std::fs::write(root.join("after.txt"), b"x").unwrap();
        assert!(
            pump_until(
                || model_has_name(&window, "after.txt"),
                Duration::from_secs(5)
            ),
            "the live monitor must still reload after extraction"
        );

        // Compression through the window follows the same lifecycle.
        window.compress_paths(
            root.to_path_buf(),
            vec![source.clone()],
            "bundle".to_string(),
            ArchiveFormat::TarGz,
        );
        assert!(
            pump_until(
                || model_has_name(&window, "bundle.tar.gz"),
                Duration::from_secs(10)
            ),
            "compressed archive must appear in the window"
        );
        assert!(root.join("bundle.tar.gz").is_file());
        assert!(
            window.window().window().is_visible(),
            "the window must survive compression as well"
        );

        // Let any queued monitor events settle while the window is alive.
        pump_until(|| false, Duration::from_millis(250));
        assert!(window.window().window().is_visible());
        window.window().window().close();
    }

    /// Tabs, order, active index and per-tab view flags survive a window
    /// close/relaunch; a folder deleted between launches drops only its tab.
    #[gtk::test]
    fn session_restores_tabs_flags_and_skips_deleted_folder() {
        use crate::entry::{SortDirection, SortKey};

        let scratch = Scratch::new("window-session");
        let config = Scratch::new("window-session-config");
        let folders: Vec<PathBuf> = ["alpha", "beta", "gamma", "delta"]
            .iter()
            .map(|name| {
                let folder = scratch.path().join(name);
                std::fs::create_dir_all(&folder).unwrap();
                folder
            })
            .collect();

        let application = gtk::Application::builder()
            .application_id("io.delima.DelimaFilesSessionTest")
            .flags(gtk::gio::ApplicationFlags::NON_UNIQUE)
            .build();
        application
            .register(gtk::gio::Cancellable::NONE)
            .expect("test application must register");

        let mut size_desc = SortOrder::name_ascending();
        size_desc.set_key_direction(SortKey::Size, SortDirection::Reversed);

        {
            let window = FilesWindow::new_with_config(
                &application,
                folders[0].clone(),
                config.path().to_path_buf(),
            );
            for folder in &folders[1..] {
                window.open_tab(folder.clone(), true);
            }
            // beta: hidden files on, size-descending.
            window.switch_to_tab(1);
            window.toggle_hidden();
            window.tabs.borrow_mut().active_mut().sort = size_desc;
            window.save_session();
            // gamma: filter query.
            window.switch_to_tab(2);
            window.apply_filter("report".to_string());
            window.save_session();
            // delta: hidden files on and a query.
            window.switch_to_tab(3);
            window.toggle_hidden();
            window.apply_filter("keep".to_string());
            window.save_session();
            // Active tab is gamma.
            window.switch_to_tab(2);
            window.quit();
        }

        let session_file = session::session_path(config.path());
        assert!(session_file.is_file(), "window close must save the session");
        let saved = session::load_session(config.path()).expect("saved session");
        assert_eq!(saved.tabs.len(), 4);
        assert_eq!(saved.active, 2);

        {
            let window = FilesWindow::new_with_config(
                &application,
                folders[0].clone(),
                config.path().to_path_buf(),
            );
            let tabs = window.tabs.borrow();
            assert_eq!(tabs.len(), 4);
            assert_eq!(tabs.active_index(), 2);
            let paths: Vec<PathBuf> = tabs.all().iter().map(|tab| tab.path.clone()).collect();
            assert_eq!(paths, folders);
            assert_eq!(tabs.all()[1].sort, size_desc);
            assert!(tabs.all()[1].show_hidden);
            assert_eq!(tabs.all()[2].query, "report");
            assert!(tabs.all()[3].show_hidden);
            assert_eq!(tabs.all()[3].query, "keep");
            drop(tabs);
            assert_eq!(
                window.model.filter(),
                crate::entry::Filter {
                    show_hidden: false,
                    query: "report".to_string(),
                }
            );
            assert_eq!(window.toolbar.filter_text(), "report");
            window.quit();
        }

        // Delete gamma between launches; its tab is skipped and the rest stay.
        std::fs::remove_dir_all(&folders[2]).unwrap();
        let window = FilesWindow::new_with_config(
            &application,
            folders[0].clone(),
            config.path().to_path_buf(),
        );
        let tabs = window.tabs.borrow();
        assert_eq!(tabs.len(), 3);
        let paths: Vec<PathBuf> = tabs.all().iter().map(|tab| tab.path.clone()).collect();
        assert_eq!(paths, vec![folders[0].clone(), folders[1].clone(), folders[3].clone()]);
        // Active index 2 pointed at the deleted gamma tab; clamping lands on delta.
        assert_eq!(tabs.active_index(), 2);
        assert_eq!(tabs.active().path, folders[3]);
        assert_eq!(tabs.all()[1].sort, size_desc);
        assert!(tabs.all()[1].show_hidden);
        assert!(tabs.all()[2].show_hidden);
        assert_eq!(tabs.all()[2].query, "keep");
        drop(tabs);
        window.quit();
    }
}

#[cfg(test)]
mod terminal_tests {
    use super::*;

    #[test]
    fn default_apps_conf_picks_terminal() {
        let conf = "# c\nbrowser=x.desktop\nterminal = delima-terminal.desktop\n";
        assert_eq!(
            parse_default_terminal(conf).as_deref(),
            Some("delima-terminal")
        );
        assert_eq!(
            parse_default_terminal("terminal=org.gnome.Ptyxis.desktop").as_deref(),
            Some("ptyxis")
        );
        assert_eq!(parse_default_terminal("browser=a"), None);
    }

    #[test]
    fn xdg_terminals_list_skips_comments_and_disabled() {
        let list = "# x\n-foo.desktop\n\norg.gnome.Console.desktop\nAlacritty.desktop\n";
        assert_eq!(parse_xdg_terminals(list), ["kgx", "alacritty"]);
    }

    #[test]
    fn delima_terminal_is_told_the_working_directory_by_flag() {
        let dir = std::ffi::OsStr::new("/tmp/space dir");
        assert_eq!(
            terminal_arguments("delima-terminal", dir),
            vec![std::ffi::OsStr::new("--working-directory"), dir]
        );
        assert_eq!(
            terminal_arguments("konsole", dir),
            vec![std::ffi::OsStr::new("--workdir"), dir]
        );
        assert!(terminal_arguments("xterm", dir).is_empty());
    }

    #[test]
    fn candidates_follow_priority() {
        let all = terminal_candidates(
            Some("terminal=kitty.desktop"),
            Some("foot.desktop"),
            Some("xfce4-terminal --x"),
        );
        assert_eq!(&all[..3], ["kitty", "foot", "xfce4-terminal"]);
        assert_eq!(all[3], "delima-terminal");
        assert_eq!(terminal_candidates(None, None, None)[0], "delima-terminal");
    }

    #[test]
    fn terminal_launch_keeps_the_live_session_environment() {
        let directory = Path::new("/tmp/space dir");
        let launch = build_terminal_launch(Path::new("/usr/bin/delima-terminal"), directory);
        assert_eq!(launch.program, PathBuf::from("/usr/bin/delima-terminal"));
        assert_eq!(
            launch.argv(),
            vec![
                std::ffi::OsStr::new("/usr/bin/delima-terminal"),
                std::ffi::OsStr::new("--working-directory"),
                std::ffi::OsStr::new("/tmp/space dir"),
            ]
        );
        assert_eq!(launch.cwd, PathBuf::from("/tmp/space dir"));
        // delima-files is already a live Wayland/GTK client: never clear
        // WAYLAND_DISPLAY/DISPLAY or rewrite XDG_*/PATH for the child.
        assert!(launch.environment.clear.is_empty());
        assert!(launch.environment.set.is_empty());
    }

    #[test]
    fn terminal_launch_supports_configured_terminals() {
        let directory = Path::new("/srv/data");
        let konsole = build_terminal_launch(Path::new("/usr/bin/konsole"), directory);
        assert_eq!(
            konsole.argv(),
            vec![
                std::ffi::OsStr::new("/usr/bin/konsole"),
                std::ffi::OsStr::new("--workdir"),
                std::ffi::OsStr::new("/srv/data"),
            ]
        );
        let xterm = build_terminal_launch(Path::new("/usr/bin/xterm"), directory);
        assert_eq!(xterm.argv(), vec![std::ffi::OsStr::new("/usr/bin/xterm")]);
        assert_eq!(xterm.cwd, PathBuf::from("/srv/data"));
    }

    #[test]
    fn terminal_resolution_prefers_the_running_binary_sibling() {
        let scratch = std::env::temp_dir().join(format!(
            "delima-files-terminal-resolve-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&scratch);
        std::fs::create_dir_all(&scratch).expect("scratch directory");
        let sibling = scratch.join("delima-terminal");
        std::fs::write(&sibling, b"#!/bin/sh\n").expect("sibling stub");
        let exe = scratch.join("delima-files");
        let resolved = resolve_terminal_program(
            "delima-terminal",
            Some(exe.as_path()),
            Some(std::ffi::OsStr::new("/nonexistent")),
        );
        assert_eq!(resolved.as_deref(), Some(sibling.as_path()));
        let missing = resolve_terminal_program(
            "not-a-terminal-xyz",
            Some(exe.as_path()),
            Some(std::ffi::OsStr::new("/nonexistent")),
        );
        assert_eq!(missing, None);
        let _ = std::fs::remove_dir_all(&scratch);
    }
}
