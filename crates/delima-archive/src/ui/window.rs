//! The 7-Zip-style Archive Manager window.
//!
//! Layout: structured action toolbar, archive breadcrumb row, multi-column
//! entry list with sortable headers and multi-selection, and a status bar with
//! busy spinner and toast overlay. All subprocess work runs asynchronously via
//! `gio::Subprocess`; encrypted archives trigger a Tupai password dialog and
//! retry the failed action.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::time::Duration;

use tupai::{
    TupaiFileFilter, TupaiFilePicker, TupaiFilePickerMode, TupaiWindow, ThemeManager, style,
};
use gtk::gdk;
use gtk::gio;
use gtk::glib;
use gtk::prelude::*;
use gtk::{
    Align, Box as GtkBox, Button, Grid, Image, Label, ListBox, ListBoxRow, Orientation, Overlay,
    PolicyType, Popover, Revealer, RevealerTransitionType, ScrolledWindow, SearchEntry,
    SelectionMode, Spinner, Stack, StackTransitionType,
};

use crate::backend::{
    ArchiveEntry, ArchiveFormat, ArchiveStats, ArchiveTree, Tools, add_command,
    archive_output_path, cleanup_preview_directories, command_error, create_command,
    create_preview_directory, delete_command, extract_command, extract_here_destination,
    format_size, list_command, normalize_archive_path, parent_of, parse_listing, prepare_sources,
    remove_preview_directory, requires_password, run_command, search_entries, test_command,
};
use crate::recent;
use crate::ui::dialogs::{self, CreateRequest};

const SIZE_COLUMN_WIDTH: i32 = 92;
const PACKED_COLUMN_WIDTH: i32 = 92;
const MODIFIED_COLUMN_WIDTH: i32 = 144;
const TYPE_COLUMN_WIDTH: i32 = 104;
const COLUMN_SPACING: u32 = 12;
const COLUMN_HEADERS: [&str; 5] = ["Name", "Size", "Packed", "Modified", "Type"];

/// Which column the entry list is sorted by.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SortColumn {
    Name,
    Size,
    Packed,
    Modified,
    Type,
}

impl SortColumn {
    const ALL: [SortColumn; 5] = [
        SortColumn::Name,
        SortColumn::Size,
        SortColumn::Packed,
        SortColumn::Modified,
        SortColumn::Type,
    ];

    fn header(self) -> &'static str {
        match self {
            SortColumn::Name => "Name",
            SortColumn::Size => "Size",
            SortColumn::Packed => "Packed",
            SortColumn::Modified => "Modified",
            SortColumn::Type => "Type",
        }
    }
}

type MenuSlot = Rc<RefCell<Option<Popover>>>;

/// The Archive Manager window state and widgets.
pub struct ArchiveWindow {
    window: TupaiWindow,
    tools: Tools,
    stack: Stack,
    list: ListBox,
    recent_box: GtkBox,
    crumbs: GtkBox,
    search_entry: SearchEntry,
    empty_label: Label,
    add_button: Button,
    extract_button: Button,
    extract_here_button: Button,
    info_button: Button,
    test_button: Button,
    open_button: Button,
    new_button: Button,
    delete_button: Button,
    up_button: Button,
    welcome_open_button: Button,
    welcome_new_button: Button,
    column_buttons: Vec<Button>,
    column_labels: Vec<Label>,
    status_label: Label,
    selection_label: Label,
    busy_spinner: Spinner,
    busy_label: Label,
    toast_revealer: Revealer,
    toast_label: Label,
    toast_timer: RefCell<Option<glib::SourceId>>,
    archive_path: RefCell<Option<PathBuf>>,
    format: RefCell<Option<ArchiveFormat>>,
    tree: RefCell<ArchiveTree>,
    current_folder: RefCell<String>,
    password: RefCell<Option<String>>,
    visible_entries: RefCell<Vec<ArchiveEntry>>,
    sort_column: Cell<SortColumn>,
    sort_ascending: Cell<bool>,
    busy: Cell<bool>,
    generation: Cell<u64>,
    rebuilding: Cell<bool>,
    recent: RefCell<Vec<PathBuf>>,
    search_query: RefCell<String>,
    preview_dirs: RefCell<Vec<PathBuf>>,
    active_menu: MenuSlot,
}

impl ArchiveWindow {
    /// Builds the main window. `initial_archive` is opened immediately when
    /// supplied (CLI launch with an archive path).
    pub fn new(
        application: &gtk::Application,
        _theme: &ThemeManager,
        initial_archive: Option<PathBuf>,
    ) -> Rc<Self> {
        let window = TupaiWindow::new(application, crate::APP_NAME);
        window.window().set_default_size(1060, 700);
        window.window().set_size_request(780, 520);
        window.window().add_css_class("archive-window");
        window.content().set_spacing(0);
        window
            .header()
            .set_subtitle(Some("Open or create an archive"));

        let overlay = Overlay::new();
        overlay.set_vexpand(true);
        overlay.set_hexpand(true);

        let root = GtkBox::new(Orientation::Vertical, 0);
        root.add_css_class("archive-root");
        root.set_vexpand(true);
        root.set_hexpand(true);

        // --- Action toolbar -------------------------------------------------
        let toolbar = GtkBox::new(Orientation::Horizontal, 6);
        toolbar.add_css_class("archive-toolbar");
        let add_button = tool_button("Add", "Add files to this ZIP or 7Z archive");
        let extract_button = tool_button(
            "Extract To…",
            "Extract selected entries or the full archive",
        );
        let extract_here_button = tool_button(
            "Extract Here",
            "Extract beside the archive into a conflict-safe folder",
        );
        let info_button = tool_button("Info", "Show archive properties (Alt+Enter)");
        let test_button = tool_button("Test", "Test the archive's integrity");
        let open_button = tool_button("Open", "Open an archive");
        let new_button = tool_button("New Archive", "Create a new archive");
        let delete_button = tool_button(
            "Delete",
            "Delete selected entries from this ZIP or 7Z archive",
        );
        delete_button.add_css_class(style::DESTRUCTIVE);

        toolbar.append(&add_button);
        toolbar.append(&extract_button);
        toolbar.append(&extract_here_button);
        toolbar.append(&info_button);
        toolbar.append(&test_button);
        toolbar.append(&vertical_separator());
        toolbar.append(&open_button);
        toolbar.append(&new_button);
        toolbar.append(&vertical_separator());
        toolbar.append(&delete_button);

        // --- Stack: welcome / archive page ----------------------------------
        let stack = Stack::new();
        stack.set_transition_type(StackTransitionType::Crossfade);
        stack.set_transition_duration(120);
        stack.set_vexpand(true);
        stack.set_hexpand(true);

        // Welcome page
        let welcome = GtkBox::new(Orientation::Vertical, 12);
        welcome.add_css_class("archive-welcome");
        welcome.set_halign(Align::Center);
        welcome.set_valign(Align::Center);
        welcome.set_vexpand(true);

        let card = tupai::TupaiCard::new();
        card.widget().add_css_class("archive-welcome-card");
        card.widget().set_size_request(560, -1);
        let icon = Image::from_icon_name("delima-archive");
        icon.set_pixel_size(64);
        icon.set_halign(Align::Center);
        icon.add_css_class("archive-welcome-icon");
        card.add(&icon);

        let heading = Label::new(Some("Archive Manager"));
        heading.add_css_class("tupai-h1");
        heading.set_halign(Align::Center);
        card.add(&heading);

        let description = Label::new(Some(
            "Open an archive, create a new one, or drop archives and files here.",
        ));
        description.add_css_class("tupai-dim");
        description.set_wrap(true);
        description.set_justify(gtk::Justification::Center);
        description.set_halign(Align::Center);
        card.add(&description);

        let welcome_actions = GtkBox::new(Orientation::Horizontal, 8);
        welcome_actions.set_halign(Align::Center);
        let welcome_open_button = Button::with_label("Open Archive…");
        welcome_open_button.add_css_class(style::PRIMARY);
        let welcome_new_button = Button::with_label("New Archive…");
        welcome_actions.append(&welcome_open_button);
        welcome_actions.append(&welcome_new_button);
        card.add(&welcome_actions);

        let recent_heading = Label::new(Some("Recent Archives"));
        recent_heading.add_css_class("tupai-h2");
        recent_heading.set_halign(Align::Start);
        card.add(&recent_heading);
        let recent_box = GtkBox::new(Orientation::Vertical, 4);
        recent_box.set_hexpand(true);
        recent_box.set_halign(Align::Fill);
        card.add(&recent_box);

        let supported = Label::new(Some(
            "Supported formats: ZIP, 7Z, TAR, TAR.GZ, TAR.XZ, TAR.ZST, TAR.BZ2, RAR",
        ));
        supported.add_css_class("tupai-caption");
        supported.set_halign(Align::Center);
        card.add(&supported);

        welcome.append(card.widget());
        stack.add_named(&welcome, Some("welcome"));

        // Archive page
        let archive_page = GtkBox::new(Orientation::Vertical, 0);
        archive_page.set_vexpand(true);
        archive_page.set_hexpand(true);

        let breadcrumb_bar = GtkBox::new(Orientation::Horizontal, 6);
        breadcrumb_bar.add_css_class("archive-breadcrumb-bar");
        let up_button = Button::with_label("Up");
        up_button.set_tooltip_text(Some("Go to the parent folder inside the archive"));
        let crumbs = GtkBox::new(Orientation::Horizontal, 0);
        crumbs.set_valign(Align::Center);
        let crumb_scroller = ScrolledWindow::new();
        crumb_scroller.add_css_class("archive-crumb-scroller");
        crumb_scroller.set_policy(PolicyType::Automatic, PolicyType::Never);
        crumb_scroller.set_propagate_natural_width(false);
        crumb_scroller.set_hexpand(true);
        crumb_scroller.set_child(Some(&crumbs));
        let search_entry = SearchEntry::builder()
            .placeholder_text("Search archive…")
            .width_chars(18)
            .max_width_chars(26)
            .build();
        search_entry.add_css_class("archive-search");
        search_entry.set_tooltip_text(Some("Search entries in this archive (Ctrl+F)"));
        breadcrumb_bar.append(&up_button);
        breadcrumb_bar.append(&crumb_scroller);
        breadcrumb_bar.append(&search_entry);
        archive_page.append(&breadcrumb_bar);

        let columns = Grid::new();
        columns.add_css_class("archive-columns");
        columns.set_column_spacing(COLUMN_SPACING);
        columns.set_hexpand(true);
        let widths = [
            0,
            SIZE_COLUMN_WIDTH,
            PACKED_COLUMN_WIDTH,
            MODIFIED_COLUMN_WIDTH,
            TYPE_COLUMN_WIDTH,
        ];
        let mut column_buttons = Vec::with_capacity(5);
        let mut column_labels = Vec::with_capacity(5);
        for (index, header) in COLUMN_HEADERS.iter().enumerate() {
            let label = Label::new(Some(header));
            let right_aligned = index == 1 || index == 2;
            label.set_halign(if right_aligned {
                Align::End
            } else {
                Align::Start
            });
            label.set_xalign(if right_aligned { 1.0 } else { 0.0 });
            label.set_ellipsize(gtk::pango::EllipsizeMode::End);
            let button = Button::new();
            button.set_child(Some(&label));
            button.add_css_class("archive-col-button");
            button.set_hexpand(index == 0);
            button.set_halign(if index == 0 {
                Align::Fill
            } else if right_aligned {
                Align::End
            } else {
                Align::Start
            });
            if index > 0 {
                button.set_size_request(widths[index], -1);
            }
            button.set_tooltip_text(Some(&format!("Sort by {header}")));
            columns.attach(&button, index as i32, 0, 1, 1);
            column_buttons.push(button);
            column_labels.push(label);
        }
        archive_page.append(&columns);

        let list = ListBox::new();
        list.add_css_class("archive-list");
        list.set_selection_mode(SelectionMode::Multiple);
        list.set_activate_on_single_click(false);
        list.set_vexpand(true);
        list.set_hexpand(true);
        let empty_label = Label::new(Some("This folder is empty."));
        empty_label.add_css_class("archive-empty");
        list.set_placeholder(Some(&empty_label));

        let list_scroller = ScrolledWindow::new();
        list_scroller.add_css_class("archive-list-scroller");
        list_scroller.set_policy(PolicyType::Never, PolicyType::Automatic);
        list_scroller.set_vexpand(true);
        list_scroller.set_hexpand(true);
        list_scroller.set_child(Some(&list));
        archive_page.append(&list_scroller);

        stack.add_named(&archive_page, Some("archive"));
        stack.set_visible_child_name("welcome");

        // --- Status bar -----------------------------------------------------
        let statusbar = GtkBox::new(Orientation::Horizontal, 10);
        statusbar.add_css_class("archive-statusbar");
        let status_label = Label::new(Some("No archive open"));
        status_label.add_css_class("archive-status-label");
        status_label.set_halign(Align::Start);
        status_label.set_hexpand(true);
        status_label.set_ellipsize(gtk::pango::EllipsizeMode::End);
        let selection_label = Label::new(Some(""));
        selection_label.add_css_class("archive-selection-label");
        let busy_spinner = Spinner::new();
        busy_spinner.set_size_request(16, 16);
        busy_spinner.set_visible(false);
        let busy_label = Label::new(Some(""));
        busy_label.add_css_class("archive-busy-label");
        busy_label.set_visible(false);
        statusbar.append(&status_label);
        statusbar.append(&selection_label);
        statusbar.append(&busy_spinner);
        statusbar.append(&busy_label);

        root.append(&toolbar);
        root.append(&stack);
        root.append(&statusbar);

        // --- Toast overlay --------------------------------------------------
        let toast_revealer = Revealer::new();
        toast_revealer.set_transition_type(RevealerTransitionType::SlideUp);
        toast_revealer.set_transition_duration(160);
        toast_revealer.set_halign(Align::Center);
        toast_revealer.set_valign(Align::End);
        toast_revealer.set_reveal_child(false);
        let toast_box = GtkBox::new(Orientation::Horizontal, 0);
        toast_box.add_css_class("archive-toast");
        let toast_label = Label::new(Some(""));
        toast_label.add_css_class("archive-toast-label");
        toast_box.append(&toast_label);
        toast_revealer.set_child(Some(&toast_box));

        overlay.set_child(Some(&root));
        overlay.add_overlay(&toast_revealer);
        window.content().append(&overlay);

        let recent_paths = recent::recent_file_path()
            .map(|path| recent::load_recent_from(&path))
            .unwrap_or_default();

        let this = Rc::new(Self {
            window,
            tools: Tools::discover(),
            stack,
            list,
            recent_box,
            crumbs,
            search_entry,
            empty_label,
            add_button,
            extract_button,
            extract_here_button,
            info_button,
            test_button,
            open_button,
            new_button,
            delete_button,
            up_button,
            welcome_open_button,
            welcome_new_button,
            column_buttons,
            column_labels,
            status_label,
            selection_label,
            busy_spinner,
            busy_label,
            toast_revealer,
            toast_label,
            toast_timer: RefCell::new(None),
            archive_path: RefCell::new(None),
            format: RefCell::new(None),
            tree: RefCell::new(ArchiveTree::default()),
            current_folder: RefCell::new(String::new()),
            password: RefCell::new(None),
            visible_entries: RefCell::new(Vec::new()),
            sort_column: Cell::new(SortColumn::Name),
            sort_ascending: Cell::new(true),
            busy: Cell::new(false),
            generation: Cell::new(0),
            rebuilding: Cell::new(false),
            recent: RefCell::new(recent_paths),
            search_query: RefCell::new(String::new()),
            preview_dirs: RefCell::new(Vec::new()),
            active_menu: Rc::new(RefCell::new(None)),
        });

        this.wire();
        this.refresh_recent();
        this.update_column_headers();
        this.update_action_sensitivity();
        this.update_status();

        if let Some(path) = initial_archive {
            this.open_archive(path);
        }
        this
    }

    /// Shows the window.
    pub fn present(&self) {
        self.window.present();
    }

    fn next_generation(&self) -> u64 {
        let next = self.generation.get().wrapping_add(1);
        self.generation.set(next);
        next
    }

    fn wire(self: &Rc<Self>) {
        {
            let weak = Rc::downgrade(self);
            self.add_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.request_add();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.extract_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.request_extract();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.extract_here_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.request_extract_here();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.info_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.show_properties();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.test_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.start_test();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.delete_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.request_delete();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.open_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.choose_open_archive();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.new_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.request_new_archive(Vec::new());
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.welcome_open_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.choose_open_archive();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.welcome_new_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.request_new_archive(Vec::new());
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.up_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.go_up();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.search_entry.connect_search_changed(move |entry| {
                if let Some(window) = weak.upgrade() {
                    window.search_query.replace(entry.text().to_string());
                    window.render_view();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.search_entry.connect_stop_search(move |entry| {
                if let Some(window) = weak.upgrade() {
                    entry.set_text("");
                    window.list.grab_focus();
                }
            });
        }

        for (index, button) in self.column_buttons.iter().enumerate() {
            let weak = Rc::downgrade(self);
            let column = SortColumn::ALL[index];
            button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.set_sort(column);
                }
            });
        }

        {
            let weak = Rc::downgrade(self);
            self.list.connect_row_activated(move |_, row| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                let index = row.index();
                if index < 0 {
                    return;
                }
                let entry = window.visible_entries.borrow().get(index as usize).cloned();
                if let Some(entry) = entry {
                    window.open_entry(&entry);
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.list.connect_selected_rows_changed(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.on_selection_changed();
                }
            });
        }

        // Keyboard shortcuts: Ctrl+F/A/O/N, Alt+Up/Enter, Backspace, Enter,
        // Delete and Escape.
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        {
            let weak = Rc::downgrade(self);
            keys.connect_key_pressed(move |_, keyval, _, state| {
                let Some(window) = weak.upgrade() else {
                    return glib::Propagation::Proceed;
                };
                let ctrl = state.contains(gdk::ModifierType::CONTROL_MASK);
                let alt = state.contains(gdk::ModifierType::ALT_MASK);
                let shift = state.contains(gdk::ModifierType::SHIFT_MASK);
                let focus = gtk::prelude::GtkWindowExt::focus(window.window.window());
                let editing = focus.as_ref().is_some_and(|widget| {
                    widget.is::<gtk::Text>()
                        || widget.is::<gtk::Entry>()
                        || widget.is::<gtk::SearchEntry>()
                        || widget.is_ancestor(&window.search_entry)
                });

                if ctrl && !alt && !shift && keyval == gdk::Key::f {
                    window.focus_search();
                    return glib::Propagation::Stop;
                }
                if editing {
                    return glib::Propagation::Proceed;
                }
                if ctrl && !alt && !shift {
                    match keyval {
                        gdk::Key::a => window.select_all(),
                        gdk::Key::o => window.choose_open_archive(),
                        gdk::Key::n => window.request_new_archive(Vec::new()),
                        _ => return glib::Propagation::Proceed,
                    }
                    return glib::Propagation::Stop;
                }
                if alt && !ctrl && !shift {
                    match keyval {
                        gdk::Key::Up => window.go_up(),
                        gdk::Key::Return | gdk::Key::KP_Enter => window.show_properties(),
                        _ => return glib::Propagation::Proceed,
                    }
                    return glib::Propagation::Stop;
                }
                if !ctrl && !alt && !shift {
                    match keyval {
                        gdk::Key::BackSpace => window.go_up(),
                        gdk::Key::Return | gdk::Key::KP_Enter => window.activate_selected(),
                        gdk::Key::Delete => window.request_delete(),
                        gdk::Key::Escape => {
                            if window.search_query.borrow().is_empty()
                                && window.search_entry.text().is_empty()
                            {
                                return glib::Propagation::Proceed;
                            }
                            window.clear_search();
                        }
                        _ => return glib::Propagation::Proceed,
                    }
                    return glib::Propagation::Stop;
                }
                glib::Propagation::Proceed
            });
        }
        self.window.window().add_controller(keys);

        {
            let weak = Rc::downgrade(self);
            self.window.window().connect_close_request(move |_| {
                if let Some(window) = weak.upgrade() {
                    close_context_menu(&window.active_menu);
                    window.cleanup_previews();
                }
                glib::Propagation::Proceed
            });
        }

        // Drag and drop onto the window: open archives, add to mutable
        // archives, or open the Create Archive dialog prefilled with sources.
        let drop = gtk::DropTarget::new(gdk::FileList::static_type(), gdk::DragAction::COPY);
        {
            let weak = Rc::downgrade(self);
            drop.connect_drop(move |_, value, _, _| {
                let Ok(list) = value.get::<gdk::FileList>() else {
                    return false;
                };
                let paths: Vec<PathBuf> =
                    list.files().iter().filter_map(|file| file.path()).collect();
                if paths.is_empty() {
                    return false;
                }
                if let Some(window) = weak.upgrade() {
                    window.handle_dropped(paths);
                    return true;
                }
                false
            });
        }
        self.window.window().add_controller(drop);
    }

    fn set_busy(&self, busy: bool, message: &str) {
        self.busy.set(busy);
        if busy {
            self.busy_label.set_label(message);
            self.busy_label.set_visible(!message.is_empty());
            self.busy_spinner.set_visible(true);
            self.busy_spinner.start();
        } else {
            self.busy_spinner.stop();
            self.busy_spinner.set_visible(false);
            self.busy_label.set_visible(false);
            self.busy_label.set_label("");
        }
        self.update_action_sensitivity();
    }

    fn update_action_sensitivity(&self) {
        let has_archive = self.archive_path.borrow().is_some();
        let can_modify = self.format.borrow().is_some_and(ArchiveFormat::can_modify);
        let busy = self.busy.get();
        let has_selection = !self.list.selected_rows().is_empty();
        let in_folder = !self.current_folder.borrow().is_empty();

        self.open_button.set_sensitive(!busy);
        self.new_button.set_sensitive(!busy);
        self.welcome_open_button.set_sensitive(!busy);
        self.welcome_new_button.set_sensitive(!busy);
        self.add_button
            .set_sensitive(has_archive && can_modify && !busy);
        self.extract_button.set_sensitive(has_archive && !busy);
        self.extract_here_button.set_sensitive(has_archive && !busy);
        self.info_button.set_sensitive(has_archive && !busy);
        self.test_button.set_sensitive(has_archive && !busy);
        self.delete_button
            .set_sensitive(has_archive && can_modify && !busy && has_selection);
        self.up_button
            .set_sensitive(has_archive && !busy && in_folder);
        self.search_entry.set_sensitive(has_archive && !busy);
    }

    fn update_column_headers(&self) {
        let active = self.sort_column.get();
        let ascending = self.sort_ascending.get();
        for (index, label) in self.column_labels.iter().enumerate() {
            let column = SortColumn::ALL[index];
            let text = if column == active {
                format!("{} {}", column.header(), if ascending { "▲" } else { "▼" })
            } else {
                column.header().to_string()
            };
            label.set_label(&text);
            let button = &self.column_buttons[index];
            if column == active {
                button.add_css_class("archive-col-active");
            } else {
                button.remove_css_class("archive-col-active");
            }
        }
    }

    fn set_sort(self: &Rc<Self>, column: SortColumn) {
        if self.sort_column.get() == column {
            self.sort_ascending.set(!self.sort_ascending.get());
        } else {
            self.sort_column.set(column);
            self.sort_ascending.set(true);
        }
        self.update_column_headers();
        self.render_view();
    }

    fn on_selection_changed(&self) {
        if self.rebuilding.get() {
            return;
        }
        self.update_selection_status();
        self.update_action_sensitivity();
    }

    fn update_selection_status(&self) {
        let count = self.list.selected_rows().len();
        if count == 0 {
            self.selection_label.set_label("");
        } else {
            self.selection_label.set_label(&format!("{count} selected"));
        }
    }

    fn update_status(&self) {
        let archive = self.archive_path.borrow().clone();
        let format = *self.format.borrow();
        let text = match (archive, format) {
            (Some(path), Some(format)) => {
                let tree = self.tree.borrow();
                let folders = tree.folder_count();
                let folder_word = if folders == 1 { "folder" } else { "folders" };
                format!(
                    "{} · {} · {} files, {} {} · {}",
                    file_name(&path),
                    format.short_name(),
                    tree.file_count(),
                    folders,
                    folder_word,
                    format_size(tree.total_size())
                )
            }
            _ => "No archive open".to_string(),
        };
        self.status_label.set_label(&text);
        self.update_selection_status();
    }

    fn render_view(self: &Rc<Self>) {
        close_context_menu(&self.active_menu);
        let query = self.search_query.borrow().clone();
        let searching = !query.trim().is_empty();
        let mut entries: Vec<ArchiveEntry> = if searching {
            search_entries(&self.tree.borrow(), &query)
        } else {
            let folder = self.current_folder.borrow().clone();
            self.tree
                .borrow()
                .children(&folder)
                .into_iter()
                .cloned()
                .collect()
        };
        sort_entries(
            &mut entries,
            self.sort_column.get(),
            self.sort_ascending.get(),
        );
        self.visible_entries.replace(entries);
        self.empty_label.set_label(if searching {
            "No matching entries."
        } else {
            "This folder is empty."
        });

        self.rebuilding.set(true);
        self.list.remove_all();
        let entries_to_render = self.visible_entries.borrow().clone();
        for entry in &entries_to_render {
            let subtitle = if searching {
                let parent = parent_of(&entry.archive_path);
                (!parent.is_empty()).then(|| parent.to_string())
            } else {
                None
            };
            let row = build_row(entry, subtitle.as_deref());
            self.attach_row_menu(&row, entry);
            self.list.append(&row);
        }
        self.rebuilding.set(false);
        self.list.unselect_all();

        self.render_breadcrumb();
        self.update_status();
        self.update_action_sensitivity();
    }

    fn focus_search(&self) {
        self.search_entry.grab_focus();
    }

    fn clear_search(self: &Rc<Self>) {
        let had_text = !self.search_entry.text().is_empty();
        self.search_query.replace(String::new());
        if had_text {
            self.search_entry.set_text("");
        } else {
            self.render_view();
        }
    }

    fn render_breadcrumb(self: &Rc<Self>) {
        while let Some(child) = self.crumbs.first_child() {
            self.crumbs.remove(&child);
        }
        let Some(path) = self.archive_path.borrow().clone() else {
            return;
        };
        let folder = self.current_folder.borrow().clone();
        let segments: Vec<&str> = if folder.is_empty() {
            Vec::new()
        } else {
            folder.split('/').collect()
        };
        let root_name = file_name(&path);
        self.append_crumb(&root_name, "", segments.is_empty());
        let mut prefix = String::new();
        for (index, segment) in segments.iter().enumerate() {
            let separator = Label::new(Some("/"));
            separator.add_css_class("archive-crumb-sep");
            self.crumbs.append(&separator);
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(segment);
            let current = index + 1 == segments.len();
            self.append_crumb(segment, &prefix, current);
        }
    }

    fn append_crumb(self: &Rc<Self>, label: &str, target: &str, current: bool) {
        let button = Button::with_label(label);
        button.add_css_class(style::FLAT);
        button.add_css_class("archive-crumb");
        if current {
            button.add_css_class("archive-crumb-current");
        }
        let tooltip = if target.is_empty() {
            "Archive root".to_string()
        } else {
            format!("Open /{target}")
        };
        button.set_tooltip_text(Some(&tooltip));
        let weak = Rc::downgrade(self);
        let target = target.to_string();
        button.connect_clicked(move |_| {
            if let Some(window) = weak.upgrade() {
                window.navigate_to(&target);
            }
        });
        self.crumbs.append(&button);
    }

    fn navigate_to(self: &Rc<Self>, folder: &str) {
        let normalized = normalize_archive_path(folder);
        if !self.tree.borrow().folder_exists(&normalized) {
            return;
        }
        self.current_folder.replace(normalized);
        let had_text = !self.search_entry.text().is_empty();
        self.search_query.replace(String::new());
        if had_text {
            self.search_entry.set_text("");
        } else {
            self.render_view();
        }
    }

    fn go_up(self: &Rc<Self>) {
        let folder = self.current_folder.borrow().clone();
        if folder.is_empty() {
            return;
        }
        let parent = parent_of(&folder).to_string();
        self.navigate_to(&parent);
    }

    fn select_all(&self) {
        self.list.select_all();
    }

    fn selected_archive_paths(&self) -> Vec<String> {
        let entries = self.visible_entries.borrow();
        let mut paths = Vec::new();
        for row in self.list.selected_rows() {
            let index = row.index();
            if index >= 0
                && let Some(entry) = entries.get(index as usize)
            {
                paths.push(entry.archive_path.clone());
            }
        }
        paths
    }

    fn toast(&self, message: &str) {
        self.toast_label.set_label(message);
        self.toast_revealer.set_reveal_child(true);
        if let Some(timer) = self.toast_timer.borrow_mut().take() {
            timer.remove();
        }
        let revealer = self.toast_revealer.clone();
        let id = glib::timeout_add_local_once(Duration::from_secs(3), move || {
            revealer.set_reveal_child(false);
        });
        *self.toast_timer.borrow_mut() = Some(id);
    }

    fn show_error(&self, title: &str, message: &str) {
        let parent: gtk::Window = self.window.window().clone().upcast();
        dialogs::show_message(&parent, title, message);
    }

    fn ask_password<F>(self: &Rc<Self>, title: &str, message: &str, on_password: F)
    where
        F: Fn(&Rc<Self>, String) + 'static,
    {
        let weak = Rc::downgrade(self);
        let parent: gtk::Window = self.window.window().clone().upcast();
        dialogs::prompt_password(&parent, title, message, move |password| {
            if let Some(window) = weak.upgrade() {
                on_password(&window, password);
            }
        });
    }

    fn remember_recent(self: &Rc<Self>, path: &Path) {
        {
            let mut recent = self.recent.borrow_mut();
            recent::push_recent(&mut recent, path);
            if let Some(file) = recent::recent_file_path() {
                recent::save_recent_to(&file, &recent);
            }
        }
        self.refresh_recent();
    }

    fn refresh_recent(self: &Rc<Self>) {
        while let Some(child) = self.recent_box.first_child() {
            self.recent_box.remove(&child);
        }
        let entries = self.recent.borrow().clone();
        if entries.is_empty() {
            let empty = Label::new(Some("No recent archives yet."));
            empty.add_css_class("tupai-dim");
            empty.set_halign(Align::Start);
            empty.set_xalign(0.0);
            self.recent_box.append(&empty);
            return;
        }
        for path in entries.into_iter().take(5) {
            let button = Button::new();
            button.add_css_class(style::FLAT);
            button.add_css_class("archive-recent-button");
            button.set_hexpand(true);
            let content = GtkBox::new(Orientation::Horizontal, 8);
            let icon = Image::from_icon_name("package-x-generic-symbolic");
            icon.set_pixel_size(16);
            let text = GtkBox::new(Orientation::Vertical, 0);
            text.set_hexpand(true);
            let name_label = Label::new(Some(&file_name(&path)));
            name_label.add_css_class("archive-name");
            name_label.set_halign(Align::Start);
            name_label.set_xalign(0.0);
            name_label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
            let folder = path
                .parent()
                .map(|parent| parent.display().to_string())
                .unwrap_or_default();
            let folder_label = Label::new(Some(&folder));
            folder_label.add_css_class("tupai-caption");
            folder_label.set_halign(Align::Start);
            folder_label.set_xalign(0.0);
            folder_label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
            text.append(&name_label);
            text.append(&folder_label);
            content.append(&icon);
            content.append(&text);
            button.set_child(Some(&content));
            button.set_tooltip_text(Some(&path.display().to_string()));
            let weak = Rc::downgrade(self);
            let target = path.clone();
            button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.open_archive(target.clone());
                }
            });
            self.recent_box.append(&button);
        }
    }

    fn choose_open_archive(self: &Rc<Self>) {
        if self.busy.get() {
            return;
        }
        let picker = TupaiFilePicker::new(
            Some(self.window.window()),
            TupaiFilePickerMode::OpenFiles,
        );
        picker.set_title("Open Archive");
        let filters = archive_filters();
        picker.set_filters(&filters);
        if let Some(dir) = self
            .archive_path
            .borrow()
            .as_ref()
            .and_then(|path| path.parent())
            .map(Path::to_path_buf)
        {
            picker.set_initial_folder(&dir);
        }
        let weak = Rc::downgrade(self);
        picker.connect_accept(move |paths| {
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            if let Some(window) = weak.upgrade() {
                window.open_archive(path);
            }
        });
        picker.present();
    }

    /// Opens an archive and lists it; used by the CLI entry point and the UI.
    pub fn open_archive(self: &Rc<Self>, path: PathBuf) {
        if self.busy.get() {
            return;
        }
        let path = if path.is_absolute() {
            path
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(&path))
                .unwrap_or(path)
        };
        let Some(format) = ArchiveFormat::detect(&path) else {
            self.show_error(
                "Unsupported Archive",
                &format!(
                    "`{}` is not a supported archive.\n\nSupported formats: ZIP, 7Z, TAR, TAR.GZ, TAR.XZ, TAR.ZST, TAR.BZ2 and RAR.",
                    path.display()
                ),
            );
            return;
        };
        self.begin_list(path, format, None);
    }

    fn begin_list(
        self: &Rc<Self>,
        archive: PathBuf,
        format: ArchiveFormat,
        password: Option<String>,
    ) {
        let generation = self.next_generation();
        self.set_busy(true, &format!("Listing {}…", file_name(&archive)));
        let command = match list_command(&self.tools, &archive, password.as_deref()) {
            Ok(spec) => spec,
            Err(message) => {
                self.set_busy(false, "");
                self.show_error("Could Not Open Archive", &message);
                return;
            }
        };
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let spec_for_error = command.clone();
            let tool = command.tool;
            let result = run_command(command).await;
            let Some(window) = weak.upgrade() else {
                return;
            };
            if window.generation.get() != generation {
                return;
            }
            match result {
                Ok(output) if output.success => {
                    let entries = parse_listing(tool, &output.stdout);
                    let tree = ArchiveTree::from_entries(entries);
                    let count = tree.len();
                    window.apply_archive(archive.clone(), format, password, tree);
                    window.remember_recent(&archive);
                    window.toast(&format!(
                        "Opened {} ({} entries)",
                        file_name(&archive),
                        count
                    ));
                }
                Ok(output) => {
                    let message = command_error(&spec_for_error, &output);
                    window.set_busy(false, "");
                    if requires_password(&message) {
                        let retry_archive = archive.clone();
                        window.ask_password(
                            &format!("Password Required — {}", file_name(&archive)),
                            "This archive is encrypted. Enter its password to list its contents.",
                            move |window, entered| {
                                window.begin_list(retry_archive.clone(), format, Some(entered));
                            },
                        );
                    } else {
                        window.show_error("Could Not Open Archive", &message);
                    }
                }
                Err(message) => {
                    window.set_busy(false, "");
                    window.show_error("Could Not Open Archive", &message);
                }
            }
        });
    }

    fn apply_archive(
        self: &Rc<Self>,
        path: PathBuf,
        format: ArchiveFormat,
        password: Option<String>,
        tree: ArchiveTree,
    ) {
        let switching = self.archive_path.borrow().as_deref() != Some(path.as_path());
        if switching {
            self.cleanup_previews();
        }
        close_context_menu(&self.active_menu);
        self.archive_path.replace(Some(path.clone()));
        self.format.replace(Some(format));
        self.password.replace(password);
        self.tree.replace(tree);
        self.current_folder.replace(String::new());
        self.search_query.replace(String::new());
        if !self.search_entry.text().is_empty() {
            self.search_entry.set_text("");
        }
        self.set_busy(false, "");
        self.window.header().set_subtitle(Some(&file_name(&path)));
        self.window.window().set_title(Some(&format!(
            "{} — {}",
            crate::APP_NAME,
            file_name(&path)
        )));
        self.stack.set_visible_child_name("archive");
        self.render_view();
    }

    fn cleanup_previews(&self) {
        cleanup_preview_directories(&mut self.preview_dirs.borrow_mut());
    }

    fn discard_preview(&self, directory: &Path) {
        self.preview_dirs
            .borrow_mut()
            .retain(|tracked| tracked.as_path() != directory);
        remove_preview_directory(directory);
    }

    fn request_extract(self: &Rc<Self>) {
        if self.busy.get() {
            return;
        }
        let Some(archive) = self.archive_path.borrow().clone() else {
            return;
        };
        let name = file_name(&archive);
        let selected = self.selected_archive_paths();
        let summary = if selected.is_empty() {
            let count = self.tree.borrow().file_count();
            format!("Extract all entries from “{name}” ({count} files)?")
        } else {
            format!(
                "Extract {} selected item{} from “{name}”?",
                selected.len(),
                if selected.len() == 1 { "" } else { "s" }
            )
        };
        let here = extract_here_destination(&archive);
        let parent: gtk::Window = self.window.window().clone().upcast();
        let weak = Rc::downgrade(self);
        dialogs::prompt_extract(&parent, here, &summary, move |destination| {
            if let Some(window) = weak.upgrade() {
                window.start_extract(destination, selected.clone());
            }
        });
    }

    fn request_extract_here(self: &Rc<Self>) {
        if self.busy.get() {
            return;
        }
        let Some(archive) = self.archive_path.borrow().clone() else {
            return;
        };
        let destination = extract_here_destination(&archive);
        let selected = self.selected_archive_paths();
        self.start_extract(destination, selected);
    }

    fn start_extract(self: &Rc<Self>, destination: PathBuf, selection: Vec<String>) {
        if self.busy.get() {
            return;
        }
        let Some(archive) = self.archive_path.borrow().clone() else {
            return;
        };
        let password = self.password.borrow().clone();
        let spec = match extract_command(
            &self.tools,
            &archive,
            &destination,
            &selection,
            password.as_deref(),
        ) {
            Ok(spec) => spec,
            Err(message) => {
                self.show_error("Could Not Extract", &message);
                return;
            }
        };
        let generation = self.next_generation();
        self.set_busy(
            true,
            &format!("Extracting to {}…", display_path(&destination)),
        );
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            if let Err(error) = std::fs::create_dir_all(&destination) {
                if let Some(window) = weak.upgrade()
                    && window.generation.get() == generation
                {
                    window.set_busy(false, "");
                    window.show_error(
                        "Could Not Extract",
                        &format!("Creating `{}`: {error}", destination.display()),
                    );
                }
                return;
            }
            let spec_for_error = spec.clone();
            let result = run_command(spec).await;
            let Some(window) = weak.upgrade() else {
                return;
            };
            if window.generation.get() != generation {
                return;
            }
            match result {
                Ok(output) if output.success => {
                    window.set_busy(false, "");
                    let what = if selection.is_empty() {
                        "the archive".to_string()
                    } else {
                        format!(
                            "{} item{}",
                            selection.len(),
                            if selection.len() == 1 { "" } else { "s" }
                        )
                    };
                    window.toast(&format!("Extracted {what} to {}", destination.display()));
                }
                Ok(output) => {
                    let message = command_error(&spec_for_error, &output);
                    window.set_busy(false, "");
                    if requires_password(&message) {
                        let retry_destination = destination.clone();
                        let retry_selection = selection.clone();
                        window.ask_password(
                            "Password Required",
                            "This archive is encrypted. Enter its password to extract its contents.",
                            move |window, entered| {
                                window.password.replace(Some(entered));
                                window.start_extract(
                                    retry_destination.clone(),
                                    retry_selection.clone(),
                                );
                            },
                        );
                    } else {
                        window.show_error("Extraction Failed", &message);
                    }
                }
                Err(message) => {
                    window.set_busy(false, "");
                    window.show_error("Extraction Failed", &message);
                }
            }
        });
    }

    fn request_add(self: &Rc<Self>) {
        if self.busy.get() {
            return;
        }
        let Some(archive) = self.archive_path.borrow().clone() else {
            return;
        };
        if !self.format.borrow().is_some_and(ArchiveFormat::can_modify) {
            return;
        }
        let picker = TupaiFilePicker::new(
            Some(self.window.window()),
            TupaiFilePickerMode::OpenFiles,
        );
        picker.set_title("Add Files to Archive");
        picker.set_select_multiple(true);
        if let Some(dir) = archive.parent() {
            picker.set_initial_folder(dir);
        }
        let weak = Rc::downgrade(self);
        picker.connect_accept(move |paths| {
            if let Some(window) = weak.upgrade()
                && !paths.is_empty()
            {
                window.perform_add(paths);
            }
        });
        picker.present();
    }

    fn perform_add(self: &Rc<Self>, sources: Vec<PathBuf>) {
        if self.busy.get() {
            return;
        }
        let Some(archive) = self.archive_path.borrow().clone() else {
            return;
        };
        let Some(format) = *self.format.borrow() else {
            return;
        };
        if !format.can_modify() {
            self.show_error(
                "Cannot Modify Archive",
                "Only ZIP and 7Z archives support adding files.",
            );
            return;
        }
        let (cwd, relative) = match prepare_sources(&sources) {
            Ok(result) => result,
            Err(message) => {
                self.show_error("Cannot Add Files", &message);
                return;
            }
        };
        let password = self.password.borrow().clone();
        let spec = match add_command(
            &self.tools,
            format,
            &archive,
            &relative,
            &cwd,
            password.as_deref(),
        ) {
            Ok(spec) => spec,
            Err(message) => {
                self.show_error("Cannot Add Files", &message);
                return;
            }
        };
        let count = relative.len();
        let generation = self.next_generation();
        self.set_busy(
            true,
            &format!("Adding {count} item{}…", if count == 1 { "" } else { "s" }),
        );
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let spec_for_error = spec.clone();
            let result = run_command(spec).await;
            let Some(window) = weak.upgrade() else {
                return;
            };
            if window.generation.get() != generation {
                return;
            }
            match result {
                Ok(output) if output.success => {
                    window.toast(&format!(
                        "Added {count} item{}",
                        if count == 1 { "" } else { "s" }
                    ));
                    let password = window.password.borrow().clone();
                    window.begin_list(archive.clone(), format, password);
                }
                Ok(output) => {
                    let message = command_error(&spec_for_error, &output);
                    window.set_busy(false, "");
                    if requires_password(&message) {
                        let retry_sources = sources.clone();
                        window.ask_password(
                            "Password Required",
                            "This archive is encrypted. Enter its password to add files.",
                            move |window, entered| {
                                window.password.replace(Some(entered));
                                window.perform_add(retry_sources.clone());
                            },
                        );
                    } else {
                        window.show_error("Could Not Add Files", &message);
                    }
                }
                Err(message) => {
                    window.set_busy(false, "");
                    window.show_error("Could Not Add Files", &message);
                }
            }
        });
    }

    fn request_delete(self: &Rc<Self>) {
        if self.busy.get() {
            return;
        }
        let Some(archive) = self.archive_path.borrow().clone() else {
            return;
        };
        if !self.format.borrow().is_some_and(ArchiveFormat::can_modify) {
            return;
        }
        let selected = self.selected_archive_paths();
        if selected.is_empty() {
            return;
        }
        let count = selected.len();
        let mut preview = String::new();
        for entry in selected.iter().take(5) {
            preview.push_str(&format!("\n  • {entry}"));
        }
        if count > 5 {
            preview.push_str(&format!("\n  … and {} more", count - 5));
        }
        let message = format!(
            "Delete {count} item{} from “{}”? This cannot be undone.{preview}",
            if count == 1 { "" } else { "s" },
            file_name(&archive)
        );
        let parent: gtk::Window = self.window.window().clone().upcast();
        let weak = Rc::downgrade(self);
        dialogs::prompt_confirm(
            &parent,
            "Delete Entries",
            &message,
            "Delete",
            true,
            move || {
                if let Some(window) = weak.upgrade() {
                    window.perform_delete(selected.clone());
                }
            },
        );
    }

    fn perform_delete(self: &Rc<Self>, entries: Vec<String>) {
        if self.busy.get() {
            return;
        }
        let Some(archive) = self.archive_path.borrow().clone() else {
            return;
        };
        let Some(format) = *self.format.borrow() else {
            return;
        };
        if !format.can_modify() {
            return;
        }
        let password = self.password.borrow().clone();
        let spec = match delete_command(&self.tools, &archive, &entries, password.as_deref()) {
            Ok(spec) => spec,
            Err(message) => {
                self.show_error("Could Not Delete Entries", &message);
                return;
            }
        };
        let count = entries.len();
        let generation = self.next_generation();
        self.set_busy(
            true,
            &format!(
                "Deleting {count} item{}…",
                if count == 1 { "" } else { "s" }
            ),
        );
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let spec_for_error = spec.clone();
            let result = run_command(spec).await;
            let Some(window) = weak.upgrade() else {
                return;
            };
            if window.generation.get() != generation {
                return;
            }
            match result {
                Ok(output) if output.success => {
                    window.toast(&format!(
                        "Deleted {count} item{}",
                        if count == 1 { "" } else { "s" }
                    ));
                    let password = window.password.borrow().clone();
                    window.begin_list(archive.clone(), format, password);
                }
                Ok(output) => {
                    let message = command_error(&spec_for_error, &output);
                    window.set_busy(false, "");
                    if requires_password(&message) {
                        let retry_entries = entries.clone();
                        window.ask_password(
                            "Password Required",
                            "This archive is encrypted. Enter its password to delete entries.",
                            move |window, entered| {
                                window.password.replace(Some(entered));
                                window.perform_delete(retry_entries.clone());
                            },
                        );
                    } else {
                        window.show_error("Could Not Delete Entries", &message);
                    }
                }
                Err(message) => {
                    window.set_busy(false, "");
                    window.show_error("Could Not Delete Entries", &message);
                }
            }
        });
    }

    fn start_test(self: &Rc<Self>) {
        if self.busy.get() {
            return;
        }
        let Some(archive) = self.archive_path.borrow().clone() else {
            return;
        };
        let password = self.password.borrow().clone();
        let spec = match test_command(&self.tools, &archive, password.as_deref()) {
            Ok(spec) => spec,
            Err(message) => {
                self.show_error("Could Not Test Archive", &message);
                return;
            }
        };
        let generation = self.next_generation();
        self.set_busy(true, "Testing archive integrity…");
        let parent: gtk::Window = self.window.window().clone().upcast();
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let spec_for_error = spec.clone();
            let result = run_command(spec).await;
            let Some(window) = weak.upgrade() else {
                return;
            };
            if window.generation.get() != generation {
                return;
            }
            match result {
                Ok(output) if output.success => {
                    window.set_busy(false, "");
                    window.toast(&format!("Integrity test passed: {}", file_name(&archive)));
                    dialogs::show_message(
                        &parent,
                        "Integrity Test Passed",
                        &format!(
                            "Integrity test passed for “{}”.\n\nThe archive structure and checksums are valid.",
                            file_name(&archive)
                        ),
                    );
                }
                Ok(output) => {
                    let message = command_error(&spec_for_error, &output);
                    window.set_busy(false, "");
                    if requires_password(&message) {
                        window.ask_password(
                            "Password Required",
                            "This archive is encrypted. Enter its password to test its integrity.",
                            move |window, entered| {
                                window.password.replace(Some(entered));
                                window.start_test();
                            },
                        );
                    } else {
                        dialogs::show_message(
                            &parent,
                            "Integrity Test Failed",
                            &format!(
                                "Integrity test failed for “{}”.\n\n{}",
                                file_name(&archive),
                                message
                            ),
                        );
                    }
                }
                Err(message) => {
                    window.set_busy(false, "");
                    window.show_error("Integrity Test Failed", &message);
                }
            }
        });
    }

    fn open_entry(self: &Rc<Self>, entry: &ArchiveEntry) {
        if entry.is_dir {
            self.navigate_to(&entry.archive_path);
        } else {
            self.preview_entry(entry.clone());
        }
    }

    fn activate_selected(self: &Rc<Self>) {
        let rows = self.list.selected_rows();
        let Some(row) = rows.first() else {
            return;
        };
        let index = row.index();
        if index < 0 {
            return;
        }
        let entry = self.visible_entries.borrow().get(index as usize).cloned();
        if let Some(entry) = entry {
            self.open_entry(&entry);
        }
    }

    fn preview_entry(self: &Rc<Self>, entry: ArchiveEntry) {
        if self.busy.get() || entry.is_dir {
            return;
        }
        let Some(archive) = self.archive_path.borrow().clone() else {
            return;
        };
        let password = self.password.borrow().clone();
        let directory = match create_preview_directory() {
            Ok(directory) => directory,
            Err(error) => {
                self.show_error(
                    "Could Not Preview",
                    &format!("Creating a temporary preview folder: {error}"),
                );
                return;
            }
        };
        self.preview_dirs.borrow_mut().push(directory.clone());
        let selection = vec![entry.archive_path.clone()];
        let spec = match extract_command(
            &self.tools,
            &archive,
            &directory,
            &selection,
            password.as_deref(),
        ) {
            Ok(spec) => spec,
            Err(message) => {
                self.discard_preview(&directory);
                self.show_error("Could Not Preview", &message);
                return;
            }
        };
        let generation = self.next_generation();
        self.set_busy(true, &format!("Preparing preview of {}…", entry.name));
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let spec_for_error = spec.clone();
            let result = run_command(spec).await;
            let Some(window) = weak.upgrade() else {
                remove_preview_directory(&directory);
                return;
            };
            if window.generation.get() != generation {
                window.discard_preview(&directory);
                return;
            }
            match result {
                Ok(output) if output.success => {
                    let extracted = extracted_entry_path(&directory, &entry.archive_path);
                    window.set_busy(false, "");
                    if !extracted.exists() {
                        window.discard_preview(&directory);
                        window.show_error(
                            "Could Not Preview",
                            &format!(
                                "The extracted preview file `{}` was not found.",
                                extracted.display()
                            ),
                        );
                        return;
                    }
                    match launch_preview(&extracted) {
                        Ok(()) => window.toast(&format!("Opened preview of {}", entry.name)),
                        Err(message) => {
                            window.discard_preview(&directory);
                            window.show_error("Could Not Open Preview", &message);
                        }
                    }
                }
                Ok(output) => {
                    let message = command_error(&spec_for_error, &output);
                    window.set_busy(false, "");
                    window.discard_preview(&directory);
                    if requires_password(&message) {
                        window.ask_password(
                            &format!("Password Required — {}", file_name(&archive)),
                            "This archive is encrypted. Enter its password to preview this entry.",
                            move |window, entered| {
                                window.password.replace(Some(entered));
                                window.preview_entry(entry.clone());
                            },
                        );
                    } else {
                        window.show_error("Could Not Preview", &message);
                    }
                }
                Err(message) => {
                    window.set_busy(false, "");
                    window.discard_preview(&directory);
                    window.show_error("Could Not Preview", &message);
                }
            }
        });
    }

    fn show_properties(self: &Rc<Self>) {
        if self.busy.get() {
            return;
        }
        let Some(archive) = self.archive_path.borrow().clone() else {
            return;
        };
        let Some(format) = *self.format.borrow() else {
            return;
        };
        let (stats, encrypted_entries) = {
            let tree = self.tree.borrow();
            let encrypted_entries = tree
                .entries()
                .iter()
                .filter(|entry| entry.encrypted)
                .count();
            (ArchiveStats::from_tree(&tree), encrypted_entries)
        };
        let encrypted = encrypted_entries > 0 || self.password.borrow().is_some();
        let parent: gtk::Window = self.window.window().clone().upcast();
        dialogs::show_archive_properties(
            &parent,
            &archive,
            format,
            encrypted,
            encrypted_entries,
            stats,
        );
    }

    fn copy_archive_path(&self) {
        let Some(archive) = self.archive_path.borrow().clone() else {
            return;
        };
        let text = archive.display().to_string();
        if let Some(display) = gdk::Display::default() {
            display.clipboard().set_text(&text);
            self.toast(&format!("Copied archive path: {text}"));
        }
    }

    fn attach_row_menu(self: &Rc<Self>, row: &ListBoxRow, entry: &ArchiveEntry) {
        let gesture = gtk::GestureClick::new();
        gesture.set_button(gdk::BUTTON_SECONDARY);
        let weak = Rc::downgrade(self);
        let row_clone = row.clone();
        let entry = entry.clone();
        gesture.connect_pressed(move |gesture, _, x, y| {
            gesture.set_state(gtk::EventSequenceState::Claimed);
            let Some(window) = weak.upgrade() else {
                return;
            };
            if !row_clone.is_selected() {
                window.list.unselect_all();
                window.list.select_row(Some(&row_clone));
            }
            window.show_entry_menu(&row_clone, x, y, &entry);
        });
        row.add_controller(gesture);
    }

    fn show_entry_menu(self: &Rc<Self>, row: &ListBoxRow, x: f64, y: f64, entry: &ArchiveEntry) {
        close_context_menu(&self.active_menu);
        let has_archive = self.archive_path.borrow().is_some();
        let can_modify = self.format.borrow().is_some_and(ArchiveFormat::can_modify);
        let busy = self.busy.get();
        let popover = Popover::new();
        popover.set_has_arrow(false);
        let body = tupai::context_menu::body();
        let weak = Rc::downgrade(self);
        let slot = Rc::clone(&self.active_menu);

        if entry.is_dir {
            let target = entry.archive_path.clone();
            append_menu_item(
                &body,
                &popover,
                &slot,
                &weak,
                "Open Folder",
                Some("Enter"),
                true,
                move |window| window.navigate_to(&target),
            );
        } else {
            let target = entry.clone();
            append_menu_item(
                &body,
                &popover,
                &slot,
                &weak,
                "Open / Preview",
                Some("Enter"),
                true,
                move |window| window.preview_entry(target.clone()),
            );
        }
        append_menu_item(
            &body,
            &popover,
            &slot,
            &weak,
            "Extract Selected…",
            None,
            has_archive && !busy,
            |window| window.request_extract(),
        );
        append_menu_item(
            &body,
            &popover,
            &slot,
            &weak,
            "Extract Here",
            None,
            has_archive && !busy,
            |window| window.request_extract_here(),
        );
        body.append(&gtk::Separator::new(Orientation::Horizontal));
        append_menu_item(
            &body,
            &popover,
            &slot,
            &weak,
            "Copy Archive Path",
            None,
            has_archive,
            |window| window.copy_archive_path(),
        );
        append_menu_item(
            &body,
            &popover,
            &slot,
            &weak,
            "Delete",
            Some("Del"),
            has_archive && can_modify && !busy,
            |window| window.request_delete(),
        );

        finish_context_menu(&popover, &body, &slot);
        popover.set_child(Some(&body));
        popover.set_parent(&self.list);
        let (px, py) = popover_coordinates(row, &self.list, x, y);
        popover.set_pointing_to(Some(&gdk::Rectangle::new(px, py, 1, 1)));
        tupai::context_menu::present(&popover, &body);
    }

    fn request_new_archive(self: &Rc<Self>, initial_sources: Vec<PathBuf>) {
        if self.busy.get() {
            return;
        }
        let default_directory = self
            .archive_path
            .borrow()
            .as_ref()
            .and_then(|path| path.parent())
            .map(Path::to_path_buf)
            .or_else(|| std::env::current_dir().ok())
            .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
            .unwrap_or_else(|| PathBuf::from("/"));
        let parent: gtk::Window = self.window.window().clone().upcast();
        let weak = Rc::downgrade(self);
        dialogs::prompt_create_archive(
            &parent,
            initial_sources,
            default_directory,
            move |request| {
                if let Some(window) = weak.upgrade() {
                    window.start_create(request);
                }
            },
        );
    }

    fn start_create(self: &Rc<Self>, request: CreateRequest) {
        if self.busy.get() {
            return;
        }
        let archive_path = archive_output_path(&request.directory, &request.name, request.format);
        let (cwd, relative) = match prepare_sources(&request.sources) {
            Ok(result) => result,
            Err(message) => {
                self.show_error("Could Not Create Archive", &message);
                return;
            }
        };
        let password = if request.format.supports_password() {
            request.password.clone()
        } else {
            None
        };
        let spec = match create_command(
            &self.tools,
            request.format,
            &archive_path,
            &relative,
            &cwd,
            password.as_deref(),
        ) {
            Ok(spec) => spec,
            Err(message) => {
                self.show_error("Could Not Create Archive", &message);
                return;
            }
        };
        let generation = self.next_generation();
        self.set_busy(true, &format!("Creating {}…", file_name(&archive_path)));
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            if let Err(error) = std::fs::create_dir_all(&request.directory) {
                if let Some(window) = weak.upgrade()
                    && window.generation.get() == generation
                {
                    window.set_busy(false, "");
                    window.show_error(
                        "Could Not Create Archive",
                        &format!("Creating `{}`: {error}", request.directory.display()),
                    );
                }
                return;
            }
            let spec_for_error = spec.clone();
            let result = run_command(spec).await;
            let Some(window) = weak.upgrade() else {
                return;
            };
            if window.generation.get() != generation {
                return;
            }
            match result {
                Ok(output) if output.success => {
                    window.begin_list(archive_path.clone(), request.format, password);
                }
                Ok(output) => {
                    let message = command_error(&spec_for_error, &output);
                    window.set_busy(false, "");
                    window.show_error("Could Not Create Archive", &message);
                }
                Err(message) => {
                    window.set_busy(false, "");
                    window.show_error("Could Not Create Archive", &message);
                }
            }
        });
    }

    fn handle_dropped(self: &Rc<Self>, paths: Vec<PathBuf>) {
        if self.busy.get() || paths.is_empty() {
            return;
        }
        if paths.len() == 1 && ArchiveFormat::detect(&paths[0]).is_some() {
            self.open_archive(paths[0].clone());
            return;
        }
        let archive_open = self.archive_path.borrow().is_some();
        let mutable = self.format.borrow().is_some_and(ArchiveFormat::can_modify);
        if archive_open && mutable {
            let archive_name = self
                .archive_path
                .borrow()
                .as_ref()
                .map(|path| file_name(path))
                .unwrap_or_default();
            let mut message = format!(
                "Add {} item{} to “{archive_name}”?",
                paths.len(),
                if paths.len() == 1 { "" } else { "s" }
            );
            for path in paths.iter().take(5) {
                message.push_str(&format!("\n  • {}", file_name(path)));
            }
            if paths.len() > 5 {
                message.push_str(&format!("\n  … and {} more", paths.len() - 5));
            }
            let parent: gtk::Window = self.window.window().clone().upcast();
            let weak = Rc::downgrade(self);
            let dropped = paths.clone();
            dialogs::prompt_confirm(
                &parent,
                "Add to Archive",
                &message,
                "Add",
                false,
                move || {
                    if let Some(window) = weak.upgrade() {
                        window.perform_add(dropped.clone());
                    }
                },
            );
        } else {
            self.request_new_archive(paths);
        }
    }
}

impl Drop for ArchiveWindow {
    fn drop(&mut self) {
        cleanup_preview_directories(&mut self.preview_dirs.borrow_mut());
    }
}

fn context_item(label: &str, accel: Option<&str>) -> Button {
    let row = GtkBox::new(Orientation::Horizontal, 0);
    row.set_can_target(false);
    let text = Label::new(Some(label));
    text.set_halign(Align::Start);
    text.set_hexpand(true);
    text.set_focusable(false);
    text.set_can_target(false);
    row.append(&text);
    if let Some(accel) = accel {
        let hint = Label::new(Some(accel));
        hint.add_css_class("tupai-menu-accel");
        hint.set_halign(Align::End);
        hint.set_focusable(false);
        hint.set_can_target(false);
        row.append(&hint);
    }
    tupai::context_menu::item(&row)
}

fn append_menu_item<F>(
    body: &GtkBox,
    popover: &Popover,
    slot: &MenuSlot,
    weak: &Weak<ArchiveWindow>,
    label: &str,
    accel: Option<&str>,
    sensitive: bool,
    action: F,
) where
    F: Fn(&Rc<ArchiveWindow>) + 'static,
{
    let row = context_item(label, accel);
    row.set_sensitive(sensitive);
    let popover = popover.clone();
    let slot = Rc::clone(slot);
    let weak = weak.clone();
    row.connect_clicked(move |_| {
        close_context_menu(&slot);
        popover.popdown();
        if let Some(window) = weak.upgrade() {
            action(&window);
        }
    });
    body.append(&row);
}

fn close_context_menu(slot: &MenuSlot) {
    let active = slot.borrow_mut().take();
    if let Some(popover) = active {
        popover.popdown();
        if popover.parent().is_some() && !popover.is_mapped() {
            popover.unparent();
        }
    }
}

fn popover_coordinates(
    anchor: &impl IsA<gtk::Widget>,
    parent: &impl IsA<gtk::Widget>,
    x: f64,
    y: f64,
) -> (i32, i32) {
    anchor
        .compute_point(parent, &gtk::graphene::Point::new(x as f32, y as f32))
        .map(|point| (point.x().round() as i32, point.y().round() as i32))
        .unwrap_or_else(|| (x.round() as i32, y.round() as i32))
}

fn finish_context_menu(popover: &Popover, body: &GtkBox, slot: &MenuSlot) {
    tupai::context_menu::install(popover, body);
    close_context_menu(slot);
    *slot.borrow_mut() = Some(popover.clone());

    let slot_for_closed = Rc::clone(slot);
    popover.connect_closed(move |popover| {
        let ours = slot_for_closed
            .borrow()
            .as_ref()
            .is_some_and(|active| active == popover);
        if ours {
            slot_for_closed.borrow_mut().take();
        }
        if popover.parent().is_some() {
            popover.unparent();
        }
    });
}

fn extracted_entry_path(directory: &Path, archive_path: &str) -> PathBuf {
    let mut path = directory.to_path_buf();
    for component in archive_path.split('/') {
        if !component.is_empty() {
            path.push(component);
        }
    }
    path
}

fn launch_preview(path: &Path) -> Result<(), String> {
    let uri = gio::File::for_path(path).uri();
    if gio::AppInfo::launch_default_for_uri(&uri, gio::AppLaunchContext::NONE).is_ok() {
        return Ok(());
    }
    match std::process::Command::new("xdg-open")
        .arg(path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        Ok(_) => Ok(()),
        Err(error) => Err(format!(
            "No application could open `{}` and xdg-open failed: {error}",
            path.display()
        )),
    }
}

fn tool_button(label: &str, tooltip: &str) -> Button {
    let button = Button::with_label(label);
    button.add_css_class("archive-tool");
    button.set_tooltip_text(Some(tooltip));
    button
}

fn vertical_separator() -> gtk::Separator {
    let separator = gtk::Separator::new(Orientation::Vertical);
    separator.set_margin_top(2);
    separator.set_margin_bottom(2);
    separator
}

fn archive_filters() -> Vec<TupaiFileFilter> {
    vec![TupaiFileFilter {
        label: "Archive files".to_string(),
        patterns: [
            ".zip", ".7z", ".tar", ".tgz", ".tar.gz", ".txz", ".tar.xz", ".tzst", ".tar.zst",
            ".tar.bz2", ".tbz2", ".rar",
        ]
        .into_iter()
        .map(|suffix| format!("*{suffix}"))
        .collect(),
    }]
}

fn build_row(entry: &ArchiveEntry, subtitle: Option<&str>) -> ListBoxRow {
    let row = ListBoxRow::new();
    row.set_hexpand(true);
    let grid = Grid::new();
    grid.add_css_class("archive-row-grid");
    grid.set_column_spacing(COLUMN_SPACING);
    grid.set_hexpand(true);

    let name_box = GtkBox::new(Orientation::Horizontal, 8);
    name_box.set_hexpand(true);
    name_box.set_valign(Align::Center);
    let icon = Image::from_icon_name(if entry.is_dir {
        "folder-symbolic"
    } else {
        "text-x-generic-symbolic"
    });
    icon.set_pixel_size(16);
    name_box.append(&icon);
    let name_column = GtkBox::new(Orientation::Vertical, 0);
    name_column.set_hexpand(true);
    let name_label = Label::new(Some(&entry.name));
    name_label.add_css_class("archive-name");
    name_label.set_halign(Align::Start);
    name_label.set_xalign(0.0);
    name_label.set_hexpand(true);
    name_label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
    name_label.set_tooltip_text(Some(&entry.archive_path));
    name_column.append(&name_label);
    if let Some(subtitle) = subtitle {
        let path_label = Label::new(Some(subtitle));
        path_label.add_css_class("archive-path-subtitle");
        path_label.set_halign(Align::Start);
        path_label.set_xalign(0.0);
        path_label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        path_label.set_tooltip_text(Some(&entry.archive_path));
        name_column.append(&path_label);
    }
    name_box.append(&name_column);
    if entry.encrypted {
        let lock = Label::new(Some("encrypted"));
        lock.add_css_class("archive-lock");
        lock.set_valign(Align::Center);
        lock.set_tooltip_text(Some("This entry is encrypted"));
        name_box.append(&lock);
    }
    grid.attach(&name_box, 0, 0, 1, 1);

    let size_text = if entry.is_dir {
        "—".to_string()
    } else {
        format_size(entry.size)
    };
    grid.attach(&cell_label(&size_text, SIZE_COLUMN_WIDTH, true), 1, 0, 1, 1);

    let packed_text = if entry.is_dir || entry.packed_size == 0 {
        "—".to_string()
    } else {
        format_size(entry.packed_size)
    };
    grid.attach(
        &cell_label(&packed_text, PACKED_COLUMN_WIDTH, true),
        2,
        0,
        1,
        1,
    );

    let modified = display_modified(&entry.modified);
    grid.attach(
        &cell_label(&modified, MODIFIED_COLUMN_WIDTH, false),
        3,
        0,
        1,
        1,
    );

    let kind = entry_type_label(entry);
    grid.attach(&cell_label(&kind, TYPE_COLUMN_WIDTH, false), 4, 0, 1, 1);

    row.set_child(Some(&grid));
    if entry.encrypted {
        row.set_tooltip_text(Some(&format!("{} (encrypted)", entry.archive_path)));
    }
    row
}

fn cell_label(text: &str, width: i32, align_end: bool) -> Label {
    let label = Label::new(Some(text));
    label.add_css_class("archive-cell");
    label.add_css_class("archive-meta");
    label.set_size_request(width, -1);
    label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    if align_end {
        label.set_halign(Align::End);
        label.set_xalign(1.0);
    } else {
        label.set_halign(Align::Start);
        label.set_xalign(0.0);
    }
    label
}

fn sort_entries(entries: &mut [ArchiveEntry], column: SortColumn, ascending: bool) {
    entries.sort_by(|left, right| {
        let group = (!left.is_dir).cmp(&(!right.is_dir));
        if group != std::cmp::Ordering::Equal {
            return group;
        }
        let ordering = match column {
            SortColumn::Name => left
                .name
                .to_lowercase()
                .cmp(&right.name.to_lowercase())
                .then_with(|| left.name.cmp(&right.name)),
            SortColumn::Size => left.size.cmp(&right.size),
            SortColumn::Packed => left.packed_size.cmp(&right.packed_size),
            SortColumn::Modified => left.modified.cmp(&right.modified),
            SortColumn::Type => entry_type_label(left).cmp(&entry_type_label(right)),
        };
        let ordering = if ascending {
            ordering
        } else {
            ordering.reverse()
        };
        ordering
            .then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase()))
            .then_with(|| left.archive_path.cmp(&right.archive_path))
    });
}

fn entry_type_label(entry: &ArchiveEntry) -> String {
    if entry.is_dir {
        return "Folder".to_string();
    }
    match entry.name.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() && !extension.is_empty() => {
            format!("{} File", extension.to_ascii_uppercase())
        }
        _ => "File".to_string(),
    }
}

fn display_modified(value: &str) -> String {
    if value.is_empty() {
        return "—".to_string();
    }
    if value.len() > 16 && value.is_char_boundary(16) && value.as_bytes().get(4) == Some(&b'-') {
        value[..16].to_string()
    } else {
        value.to_string()
    }
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

fn display_path(path: &Path) -> String {
    path.display().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell as StdRefCell;

    fn theme_path(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "delima-archive-theme-{tag}-{}.conf",
            std::process::id()
        ))
    }

    fn sample_tree() -> ArchiveTree {
        ArchiveTree::from_entries(vec![
            ArchiveEntry {
                name: "a.txt".into(),
                archive_path: "a.txt".into(),
                is_dir: false,
                size: 6,
                packed_size: 6,
                modified: "2026-12-16 06:47:35.1234567".into(),
                encrypted: false,
            },
            ArchiveEntry {
                name: "sub".into(),
                archive_path: "sub".into(),
                is_dir: true,
                size: 0,
                packed_size: 0,
                modified: "2026-12-16 06:47:35".into(),
                encrypted: false,
            },
            ArchiveEntry {
                name: "secret.txt".into(),
                archive_path: "sub/secret.txt".into(),
                is_dir: false,
                size: 11,
                packed_size: 23,
                modified: "2026-12-16 06:47:35".into(),
                encrypted: true,
            },
            ArchiveEntry {
                name: "c.bin".into(),
                archive_path: "sub/deep/c.bin".into(),
                is_dir: false,
                size: 2048,
                packed_size: 1024,
                modified: String::new(),
                encrypted: false,
            },
        ])
    }

    fn build_window(tag: &str) -> (Rc<ArchiveWindow>, PathBuf) {
        let path = theme_path(tag);
        let _ = std::fs::remove_file(&path);
        let theme = ThemeManager::install_with_path(path.clone());
        let app = gtk::Application::new(None::<&str>, gio::ApplicationFlags::NON_UNIQUE);
        let slot: Rc<StdRefCell<Option<Rc<ArchiveWindow>>>> = Rc::new(StdRefCell::new(None));
        let slot_for_activate = Rc::clone(&slot);
        let theme_for_activate = theme.clone();
        app.connect_activate(move |app| {
            let window = ArchiveWindow::new(app, &theme_for_activate, None);
            *slot_for_activate.borrow_mut() = Some(window);
            app.quit();
        });
        app.run_with_args(&["delima-archive-test"]);
        let window = slot
            .borrow()
            .clone()
            .expect("activation must create the archive window");
        (window, path)
    }

    #[gtk::test]
    fn smoke_window_browses_navigates_sorts_and_selects() {
        if gtk::init().is_err() || gdk::Display::default().is_none() {
            return;
        }
        let (window, theme_file) = build_window("smoke");
        assert_eq!(
            window.stack.visible_child_name().as_deref(),
            Some("welcome")
        );
        assert!(!window.extract_button.is_sensitive());
        assert!(!window.test_button.is_sensitive());
        assert!(!window.delete_button.is_sensitive());
        assert!(!window.up_button.is_sensitive());

        window.apply_archive(
            PathBuf::from("/tmp/sample.zip"),
            ArchiveFormat::Zip,
            None,
            sample_tree(),
        );
        assert_eq!(
            window.stack.visible_child_name().as_deref(),
            Some("archive")
        );
        assert!(window.extract_button.is_sensitive());
        assert!(window.test_button.is_sensitive());
        assert!(window.add_button.is_sensitive());
        assert!(!window.delete_button.is_sensitive());
        assert!(!window.up_button.is_sensitive());

        let root_names: Vec<String> = window
            .visible_entries
            .borrow()
            .iter()
            .map(|entry| entry.name.clone())
            .collect();
        assert_eq!(root_names, vec!["sub", "a.txt"]);
        assert!(window.list.row_at_index(0).is_some());
        assert!(window.list.row_at_index(1).is_some());
        assert!(window.list.row_at_index(2).is_none());

        // Navigate into a folder, check breadcrumb and Up, then return.
        window.navigate_to("sub");
        assert_eq!(window.current_folder.borrow().as_str(), "sub");
        assert!(window.up_button.is_sensitive());
        let sub_names: Vec<String> = window
            .visible_entries
            .borrow()
            .iter()
            .map(|entry| entry.name.clone())
            .collect();
        assert_eq!(sub_names, vec!["deep", "secret.txt"]);
        let mut crumb_children = 0;
        let mut child = window.crumbs.first_child();
        while let Some(widget) = child {
            crumb_children += 1;
            child = widget.next_sibling();
        }
        assert!(crumb_children >= 3);

        window.go_up();
        assert!(window.current_folder.borrow().is_empty());
        assert!(!window.up_button.is_sensitive());

        // Sorting by size toggles direction and keeps folders first.
        window.set_sort(SortColumn::Size);
        assert_eq!(window.sort_column.get(), SortColumn::Size);
        assert!(window.sort_ascending.get());
        window.set_sort(SortColumn::Size);
        assert!(!window.sort_ascending.get());
        let ordered: Vec<String> = window
            .visible_entries
            .borrow()
            .iter()
            .map(|entry| entry.name.clone())
            .collect();
        assert_eq!(ordered.first().map(String::as_str), Some("sub"));
        window.set_sort(SortColumn::Name);

        // Selection drives status and destructive-action sensitivity.
        let row = window.list.row_at_index(1).expect("a.txt row");
        window.list.select_row(Some(&row));
        assert!(
            window
                .selected_archive_paths()
                .contains(&"a.txt".to_string())
        );
        assert!(window.delete_button.is_sensitive());
        assert_eq!(window.selection_label.label(), "1 selected");
        window.select_all();
        assert_eq!(window.selected_archive_paths().len(), 2);
        assert_eq!(window.selection_label.label(), "2 selected");

        // A tar archive is not mutable in place, so Add/Delete stay disabled.
        window.apply_archive(
            PathBuf::from("/tmp/sample.tar"),
            ArchiveFormat::Tar,
            None,
            sample_tree(),
        );
        assert!(!window.add_button.is_sensitive());
        assert!(!window.delete_button.is_sensitive());
        assert!(window.extract_button.is_sensitive());
        assert_eq!(
            window.status_label.label(),
            "sample.tar · Tar · 3 files, 2 folders · 2.0 KiB"
        );

        let _ = std::fs::remove_file(theme_file);
    }

    fn write_minimal_tar(path: &Path, name: &str, content: &[u8]) {
        fn write_octal(field: &mut [u8], value: u64) {
            let digits = field.len() - 1;
            let text = format!("{value:0digits$o}\0");
            field.copy_from_slice(text.as_bytes());
        }

        let mut header = [0u8; 512];
        header[..name.len()].copy_from_slice(name.as_bytes());
        write_octal(&mut header[100..108], 0o644);
        write_octal(&mut header[108..116], 0);
        write_octal(&mut header[116..124], 0);
        write_octal(&mut header[124..136], content.len() as u64);
        write_octal(&mut header[136..148], 0);
        header[148..156].fill(b' ');
        header[156] = b'0';
        header[257..263].copy_from_slice(b"ustar\0");
        header[263..265].copy_from_slice(b"00");
        let checksum: u32 = header.iter().map(|byte| u32::from(*byte)).sum();
        let checksum_text = format!("{checksum:06o}\0 ");
        header[148..156].copy_from_slice(checksum_text.as_bytes());

        let mut archive = Vec::new();
        archive.extend_from_slice(&header);
        archive.extend_from_slice(content);
        let rem = content.len() % 512;
        if rem != 0 {
            archive.resize(archive.len() + (512 - rem), 0);
        }
        archive.resize(archive.len() + 1024, 0);
        std::fs::write(path, archive).expect("write minimal tar archive");
    }

    #[gtk::test]
    fn open_archive_switches_existing_window_to_new_archive() {
        if gtk::init().is_err() || gdk::Display::default().is_none() {
            return;
        }
        let tools = Tools::discover();
        if tools.bsdtar.is_none() && tools.seven_zip.is_none() && tools.tar.is_none() {
            return;
        }
        let (window, theme_file) = build_window("reopen");
        window.apply_archive(
            PathBuf::from("/tmp/previous.zip"),
            ArchiveFormat::Zip,
            None,
            sample_tree(),
        );

        let dir = std::env::temp_dir().join(format!("delima-archive-open-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create test directory");
        let archive = dir.join("fresh.tar");
        write_minimal_tar(&archive, "fresh.txt", b"hello\n");

        window.open_archive(archive.clone());

        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while window.archive_path.borrow().as_deref() != Some(archive.as_path())
            && std::time::Instant::now() < deadline
        {
            while glib::MainContext::default().iteration(false) {}
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            window.archive_path.borrow().as_deref(),
            Some(archive.as_path())
        );
        assert_eq!(*window.format.borrow(), Some(ArchiveFormat::Tar));
        assert_eq!(
            window.stack.visible_child_name().as_deref(),
            Some("archive")
        );
        assert!(!window.busy.get());
        let names: Vec<String> = window
            .visible_entries
            .borrow()
            .iter()
            .map(|entry| entry.name.clone())
            .collect();
        assert_eq!(names, vec!["fresh.txt"]);

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_file(theme_file);
    }

    #[test]
    fn formats_sizes_and_timestamps_for_display() {
        assert_eq!(format_size(0), "0 B");
        assert_eq!(format_size(1023), "1023 B");
        assert_eq!(format_size(1024), "1.0 KiB");
        assert_eq!(format_size(2048), "2.0 KiB");
        assert_eq!(format_size(1024 * 1024), "1.0 MiB");
        assert_eq!(display_modified(""), "—");
        assert_eq!(
            display_modified("2026-12-16 06:47:35.1234567"),
            "2026-12-16 06:47"
        );
        assert_eq!(display_modified("Dec 16 06:47"), "Dec 16 06:47");
    }
}
