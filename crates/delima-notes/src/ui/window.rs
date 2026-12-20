//! The Notes window: sidebar list, plain-text/Markdown editor, file actions,
//! autosave, conflict banner, in-document find and draft recovery.

use std::cell::{Cell, RefCell};
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use tupai::{
    TupaiDialog, TupaiFileFilter, TupaiFilePicker, TupaiFilePickerMode, TupaiSidebar,
    TupaiWindow, SidebarItem, ThemeManager,
};
use delima_notes::storage::GioBackend;
use delima_notes::{
    APP_NAME, ConflictKind, DEFAULT_EXTENSION, Document, DraftStore, FileBackend, ICON_NAME,
    MARKDOWN_EXTENSION, Origin, SaveError, Settings, ensure_note_extension, filter_notes,
    is_supported_note_path, load_settings, origin_for_path, rename_document, save_document,
    save_settings, scan_notes, settings_path,
};
use gtk::gdk;
use gtk::gio;
use gtk::gio::prelude::*;
use gtk::glib;
use gtk::prelude::*;
use gtk::{
    Align, Box as GtkBox, Button, EventControllerKey, Image, Label, ListBox, ListBoxRow,
    Orientation, PolicyType, Revealer, RevealerTransitionType, ScrolledWindow, SearchEntry, Stack,
    TextView, WrapMode,
};

use crate::ui::install_style;

const AUTOSAVE_DELAY_MS: u64 = 900;
const DRAFT_DELAY_MS: u64 = 350;
const FOLDER_REFRESH_DELAY_MS: u64 = 180;
const NARROW_WIDTH: i32 = 780;
const READABLE_COLUMN_WIDTH: i32 = 720;
const EDITOR_SIDE_PADDING: i32 = 24;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BannerState {
    None,
    Conflict { can_reload: bool },
    RecoveredDraft,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DirtyChoice {
    Save,
    Discard,
    Cancel,
}

struct DebounceTimer {
    id: RefCell<Option<glib::SourceId>>,
}

impl DebounceTimer {
    fn new() -> Rc<Self> {
        Rc::new(Self {
            id: RefCell::new(None),
        })
    }

    fn cancel(&self) {
        if let Some(id) = self.id.borrow_mut().take() {
            id.remove();
        }
    }

    fn schedule(self: &Rc<Self>, delay_ms: u64, callback: impl FnOnce() + 'static) {
        self.cancel();
        let weak = Rc::downgrade(self);
        let id = glib::timeout_add_local_once(Duration::from_millis(delay_ms), move || {
            if let Some(timer) = weak.upgrade() {
                let _ = timer.id.borrow_mut().take();
            }
            callback();
        });
        *self.id.borrow_mut() = Some(id);
    }
}

fn icon_button(icon_name: &str, tooltip: &str) -> Button {
    let button = Button::from_icon_name(icon_name);
    button.set_tooltip_text(Some(tooltip));
    button.set_valign(Align::Center);
    button.add_css_class("notes-header-button");
    button.add_css_class(tupai::style::FLAT);
    button.update_property(&[gtk::accessible::Property::Label(tooltip)]);
    button
}

fn text_button(label: &str, tooltip: &str) -> Button {
    let button = Button::with_label(label);
    button.set_tooltip_text(Some(tooltip));
    button.set_valign(Align::Center);
    button.add_css_class("notes-header-button");
    button.add_css_class(tupai::style::FLAT);
    button.update_property(&[gtk::accessible::Property::Label(tooltip)]);
    button
}

fn mark_active(button: &Button, active: bool) {
    if active {
        button.add_css_class("notes-header-button-active");
    } else {
        button.remove_css_class("notes-header-button-active");
    }
}

fn show_message_dialog(parent: &impl IsA<gtk::Window>, title: &str, message: &str, error: bool) {
    let dialog = TupaiDialog::new(Some(parent), title, 480, 210);
    dialog.window().set_modal(true);
    dialog.set_min_size(420, 170);
    let body = GtkBox::new(Orientation::Vertical, 8);
    body.set_margin_top(8);
    body.set_margin_bottom(8);
    body.set_margin_start(12);
    body.set_margin_end(12);
    let label = Label::new(Some(message));
    label.set_wrap(true);
    label.set_halign(Align::Start);
    label.set_xalign(0.0);
    label.add_css_class("notes-dialog-message");
    if error {
        label.add_css_class("notes-dialog-error");
    }
    body.append(&label);
    dialog.content().append(&body);
    let close = Button::with_label("Close");
    close.add_css_class(tupai::style::PRIMARY);
    dialog.add_action(&close);
    let dialog_for_close = dialog.clone();
    close.connect_clicked(move |_| dialog_for_close.close());
    dialog.present();
}

fn show_error_dialog(parent: &impl IsA<gtk::Window>, title: &str, message: &str) {
    show_message_dialog(parent, title, message, true);
}

fn confirm_overwrite(
    parent: &impl IsA<gtk::Window>,
    filename: &str,
    callback: impl FnOnce(bool) + 'static,
) {
    let dialog = TupaiDialog::new(Some(parent), "Replace File?", 470, 210);
    dialog.window().set_modal(true);
    dialog.set_min_size(420, 170);
    let body = GtkBox::new(Orientation::Vertical, 8);
    body.set_margin_top(8);
    body.set_margin_bottom(8);
    body.set_margin_start(12);
    body.set_margin_end(12);
    let label = Label::new(Some(&format!(
        "A file named “{filename}” already exists. Replace it?"
    )));
    label.set_wrap(true);
    label.set_halign(Align::Start);
    label.set_xalign(0.0);
    label.add_css_class("notes-dialog-message");
    body.append(&label);
    dialog.content().append(&body);

    let cancel = Button::with_label("Cancel");
    cancel.add_css_class(tupai::style::SECONDARY);
    let replace = Button::with_label("Replace");
    replace.add_css_class(tupai::style::DESTRUCTIVE);
    dialog.add_action(&cancel);
    dialog.add_action(&replace);

    let cb: Rc<RefCell<Option<Box<dyn FnOnce(bool)>>>> =
        Rc::new(RefCell::new(Some(Box::new(callback))));
    {
        let dialog = dialog.clone();
        let cb = Rc::clone(&cb);
        cancel.connect_clicked(move |_| {
            dialog.close();
            if let Some(cb) = cb.borrow_mut().take() {
                cb(false);
            }
        });
    }
    {
        let dialog = dialog.clone();
        let cb = Rc::clone(&cb);
        replace.connect_clicked(move |_| {
            dialog.close();
            if let Some(cb) = cb.borrow_mut().take() {
                cb(true);
            }
        });
    }
    dialog.present();
}

fn ask_dirty_choice(
    parent: &impl IsA<gtk::Window>,
    filename: &str,
    callback: impl FnOnce(DirtyChoice) + 'static,
) {
    let dialog = TupaiDialog::new(Some(parent), "Unsaved Changes", 480, 210);
    dialog.window().set_modal(true);
    dialog.set_min_size(420, 170);
    let body = GtkBox::new(Orientation::Vertical, 8);
    body.set_margin_top(8);
    body.set_margin_bottom(8);
    body.set_margin_start(12);
    body.set_margin_end(12);
    let label = Label::new(Some(&format!(
        "Save changes to “{filename}” before continuing?"
    )));
    label.set_wrap(true);
    label.set_halign(Align::Start);
    label.set_xalign(0.0);
    label.add_css_class("notes-dialog-message");
    body.append(&label);
    dialog.content().append(&body);

    let cancel = Button::with_label("Cancel");
    cancel.add_css_class(tupai::style::SECONDARY);
    let discard = Button::with_label("Discard");
    discard.add_css_class(tupai::style::DESTRUCTIVE);
    let save = Button::with_label("Save");
    save.add_css_class(tupai::style::PRIMARY);
    dialog.add_action(&cancel);
    dialog.add_action(&discard);
    dialog.add_action(&save);

    let cb: Rc<RefCell<Option<Box<dyn FnOnce(DirtyChoice)>>>> =
        Rc::new(RefCell::new(Some(Box::new(callback))));
    for (button, choice) in [
        (&cancel, DirtyChoice::Cancel),
        (&discard, DirtyChoice::Discard),
        (&save, DirtyChoice::Save),
    ] {
        let dialog = dialog.clone();
        let cb = Rc::clone(&cb);
        button.connect_clicked(move |_| {
            dialog.close();
            if let Some(cb) = cb.borrow_mut().take() {
                cb(choice);
            }
        });
    }
    dialog.present();
}

/// The main Notes window.
pub struct NotesWindow {
    window: TupaiWindow,
    sidebar: TupaiSidebar,
    new_txt_item: SidebarItem,
    new_md_item: SidebarItem,
    notes_list: ListBox,
    note_search: SearchEntry,
    folder_label: Label,
    choose_folder_sidebar_button: Button,

    content_stack: Stack,
    welcome_title: Label,
    welcome_subtitle: Label,
    choose_folder_button: Button,
    open_file_button: Button,

    filename_label: Label,
    status_label: Label,
    banner_revealer: Revealer,
    banner_label: Label,
    banner_action_button: Button,
    banner_save_as_button: Button,
    banner_state: Cell<BannerState>,

    find_revealer: Revealer,
    find_entry: SearchEntry,
    find_status: Label,
    find_prev_button: Button,
    find_next_button: Button,
    find_close_button: Button,

    text_view: TextView,
    buffer: gtk::TextBuffer,

    open_button: Button,
    save_button: Button,
    save_as_button: Button,
    rename_button: Button,
    find_button: Button,
    mono_button: Button,
    sidebar_toggle_button: Button,

    document: RefCell<Document>,
    notes_folder: RefCell<Option<PathBuf>>,
    missing_folder: RefCell<Option<PathBuf>>,
    notes: RefCell<Vec<delima_notes::NoteEntry>>,
    visible_notes: RefCell<Vec<delima_notes::NoteEntry>>,
    settings: RefCell<Settings>,
    settings_path: PathBuf,
    draft_store: DraftStore,

    autosave_timer: Rc<DebounceTimer>,
    draft_timer: Rc<DebounceTimer>,
    folder_refresh_timer: Rc<DebounceTimer>,
    folder_monitor: RefCell<Option<gio::FileMonitor>>,
    file_monitor: RefCell<Option<gio::FileMonitor>>,

    syncing: Cell<bool>,
    pending_save: Cell<bool>,
    closing: Cell<bool>,
    sidebar_visible: Cell<bool>,
    auto_collapsed: Cell<bool>,
    manual_sidebar_open: Cell<bool>,
    manual_sidebar_closed: Cell<bool>,
    monospace: Cell<bool>,
    last_own_save: Cell<Option<Instant>>,
    startup_errors: RefCell<Vec<(String, String)>>,
}

impl NotesWindow {
    /// Builds the window and restores the saved folder/draft.
    pub fn new(application: &gtk::Application, _theme: &ThemeManager) -> Rc<Self> {
        install_style();
        let window = TupaiWindow::new(application, APP_NAME);
        window.window().set_default_size(980, 680);
        window.window().set_size_request(720, 480);
        window.window().add_css_class("notes-window");
        window.set_header_title_visible(false);
        window.content().set_spacing(0);

        // Header toolbar.
        let sidebar_toggle_button = icon_button("view-list-symbolic", "Toggle note list");
        let open_button = icon_button("document-open-symbolic", "Open File (Ctrl+O)");
        let save_button = icon_button("document-save-symbolic", "Save (Ctrl+S)");
        let save_as_button = icon_button("document-save-as-symbolic", "Save As (Ctrl+Shift+S)");
        let rename_button = icon_button("document-edit-symbolic", "Rename note");
        let find_button = icon_button("edit-find-symbolic", "Find in note (Ctrl+F)");
        let mono_button = text_button("Mono", "Toggle monospace font");
        for button in [
            &sidebar_toggle_button,
            &open_button,
            &save_button,
            &save_as_button,
            &rename_button,
            &find_button,
            &mono_button,
        ] {
            window.header().pack_start(button);
        }

        // Sidebar: brand, New Note (.txt default) and explicit Markdown note,
        // then search + note list in the flexible body, folder controls in the footer.
        let sidebar = TupaiSidebar::new();
        sidebar.add_brand("Notes", "DELIMA");
        sidebar.add_heading("New");
        let new_txt_item = sidebar.add_item("document-new-symbolic", "New Note");
        let new_md_item = sidebar.add_item("text-x-generic-symbolic", "New Markdown");

        let sidebar_body = GtkBox::new(Orientation::Vertical, 6);
        sidebar_body.set_margin_top(4);
        sidebar_body.set_margin_bottom(4);
        sidebar_body.set_margin_start(8);
        sidebar_body.set_margin_end(8);
        let note_search = SearchEntry::new();
        note_search.set_placeholder_text(Some("Search titles"));
        note_search.add_css_class("notes-search");
        note_search.set_hexpand(true);
        let notes_list = ListBox::new();
        notes_list.add_css_class("notes-list");
        notes_list.set_selection_mode(gtk::SelectionMode::None);
        notes_list.set_hexpand(true);
        notes_list.set_vexpand(true);
        let list_scroll = ScrolledWindow::new();
        list_scroll.set_policy(PolicyType::Never, PolicyType::Automatic);
        list_scroll.set_vexpand(true);
        list_scroll.set_hexpand(true);
        list_scroll.set_child(Some(&notes_list));
        sidebar_body.append(&note_search);
        sidebar_body.append(&list_scroll);
        sidebar.set_body(&sidebar_body);

        let footer = GtkBox::new(Orientation::Vertical, 4);
        footer.set_margin_start(8);
        footer.set_margin_end(8);
        footer.set_margin_bottom(8);
        let folder_label = Label::new(Some("No notes folder"));
        folder_label.add_css_class("notes-folder-label");
        folder_label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        folder_label.set_xalign(0.0);
        let choose_folder_sidebar_button = Button::with_label("Choose Notes Folder…");
        choose_folder_sidebar_button.add_css_class(tupai::style::SECONDARY);
        choose_folder_sidebar_button.set_halign(Align::Fill);
        footer.append(&folder_label);
        footer.append(&choose_folder_sidebar_button);
        sidebar.add_footer(&footer);
        window.set_sidebar(&sidebar);

        // Welcome page.
        let welcome = GtkBox::new(Orientation::Vertical, 12);
        welcome.set_halign(Align::Center);
        welcome.set_valign(Align::Center);
        welcome.set_hexpand(true);
        welcome.set_vexpand(true);
        let welcome_icon = Image::from_icon_name(ICON_NAME);
        welcome_icon.set_pixel_size(64);
        let welcome_title = Label::new(Some(APP_NAME));
        welcome_title.add_css_class("notes-welcome-title");
        let welcome_subtitle = Label::new(None);
        welcome_subtitle.add_css_class("notes-welcome-subtitle");
        welcome_subtitle.set_wrap(true);
        welcome_subtitle.set_max_width_chars(64);
        welcome_subtitle.set_xalign(0.5);
        let welcome_buttons = GtkBox::new(Orientation::Horizontal, 8);
        welcome_buttons.set_halign(Align::Center);
        let choose_folder_button = Button::with_label("Choose Notes Folder");
        choose_folder_button.add_css_class(tupai::style::PRIMARY);
        let open_file_button = Button::with_label("Open File");
        open_file_button.add_css_class(tupai::style::SECONDARY);
        welcome_buttons.append(&choose_folder_button);
        welcome_buttons.append(&open_file_button);
        welcome.append(&welcome_icon);
        welcome.append(&welcome_title);
        welcome.append(&welcome_subtitle);
        welcome.append(&welcome_buttons);

        // Editor page: filename + status, conflict/recovery banner, find bar,
        // then the text view in a scroller.
        let editor_page = GtkBox::new(Orientation::Vertical, 0);
        editor_page.set_hexpand(true);
        editor_page.set_vexpand(true);

        let editor_header = GtkBox::new(Orientation::Horizontal, 8);
        editor_header.add_css_class("notes-editor-header");
        editor_header.set_hexpand(true);
        let filename_label = Label::new(None);
        filename_label.add_css_class("notes-filename");
        filename_label.set_ellipsize(gtk::pango::EllipsizeMode::End);
        filename_label.set_xalign(0.0);
        filename_label.set_hexpand(true);
        let status_label = Label::new(None);
        status_label.add_css_class("notes-status");
        status_label.set_ellipsize(gtk::pango::EllipsizeMode::End);
        status_label.set_halign(Align::End);
        editor_header.append(&filename_label);
        editor_header.append(&status_label);

        let banner_box = GtkBox::new(Orientation::Horizontal, 8);
        banner_box.add_css_class("notes-banner");
        banner_box.set_hexpand(true);
        let banner_label = Label::new(None);
        banner_label.add_css_class("notes-banner-label");
        banner_label.set_wrap(true);
        banner_label.set_xalign(0.0);
        banner_label.set_hexpand(true);
        let banner_action_button = Button::with_label("Reload");
        banner_action_button.add_css_class(tupai::style::SECONDARY);
        let banner_save_as_button = Button::with_label("Save As");
        banner_save_as_button.add_css_class(tupai::style::PRIMARY);
        banner_box.append(&banner_label);
        banner_box.append(&banner_action_button);
        banner_box.append(&banner_save_as_button);
        let banner_revealer = Revealer::new();
        banner_revealer.set_transition_type(RevealerTransitionType::SlideDown);
        banner_revealer.set_transition_duration(150);
        banner_revealer.set_reveal_child(false);
        banner_revealer.set_visible(false);
        banner_revealer.set_child(Some(&banner_box));

        let find_box = GtkBox::new(Orientation::Horizontal, 6);
        find_box.add_css_class("notes-find-bar");
        let find_entry = SearchEntry::new();
        find_entry.add_css_class("notes-find-entry");
        find_entry.set_placeholder_text(Some("Find in note"));
        find_entry.set_hexpand(true);
        let find_status = Label::new(None);
        find_status.add_css_class("notes-find-status");
        let find_prev_button = Button::with_label("Previous");
        find_prev_button.add_css_class(tupai::style::FLAT);
        let find_next_button = Button::with_label("Next");
        find_next_button.add_css_class(tupai::style::FLAT);
        let find_close_button = Button::with_label("Close");
        find_close_button.add_css_class(tupai::style::FLAT);
        find_box.append(&find_entry);
        find_box.append(&find_status);
        find_box.append(&find_prev_button);
        find_box.append(&find_next_button);
        find_box.append(&find_close_button);
        let find_revealer = Revealer::new();
        find_revealer.set_transition_type(RevealerTransitionType::SlideDown);
        find_revealer.set_transition_duration(140);
        find_revealer.set_reveal_child(false);
        find_revealer.set_visible(false);
        find_revealer.set_child(Some(&find_box));

        let text_view = TextView::new();
        text_view.add_css_class("notes-editor");
        text_view.set_wrap_mode(WrapMode::WordChar);
        text_view.set_top_margin(18);
        text_view.set_bottom_margin(18);
        text_view.set_left_margin(EDITOR_SIDE_PADDING);
        text_view.set_right_margin(EDITOR_SIDE_PADDING);
        text_view.set_hexpand(true);
        text_view.set_vexpand(true);
        let buffer = text_view.buffer();
        buffer.set_enable_undo(true);
        let editor_scroll = ScrolledWindow::new();
        editor_scroll.add_css_class("notes-editor-scroll");
        editor_scroll.set_policy(PolicyType::Never, PolicyType::Automatic);
        editor_scroll.set_hexpand(true);
        editor_scroll.set_vexpand(true);
        editor_scroll.set_child(Some(&text_view));

        editor_page.append(&editor_header);
        editor_page.append(&banner_revealer);
        editor_page.append(&find_revealer);
        editor_page.append(&editor_scroll);

        let content_stack = Stack::new();
        content_stack.set_transition_type(gtk::StackTransitionType::Crossfade);
        content_stack.set_transition_duration(120);
        content_stack.set_hexpand(true);
        content_stack.set_vexpand(true);
        content_stack.add_named(&welcome, Some("welcome"));
        content_stack.add_named(&editor_page, Some("editor"));
        content_stack.set_visible_child_name("welcome");
        window.content().append(&content_stack);

        let path = settings_path();
        let settings = load_settings(&path);

        let this = Rc::new(Self {
            window,
            sidebar,
            new_txt_item,
            new_md_item,
            notes_list,
            note_search,
            folder_label,
            choose_folder_sidebar_button,
            content_stack,
            welcome_title,
            welcome_subtitle,
            choose_folder_button,
            open_file_button,
            filename_label,
            status_label,
            banner_revealer,
            banner_label,
            banner_action_button,
            banner_save_as_button,
            banner_state: Cell::new(BannerState::None),
            find_revealer,
            find_entry,
            find_status,
            find_prev_button,
            find_next_button,
            find_close_button,
            text_view,
            buffer,
            open_button,
            save_button,
            save_as_button,
            rename_button,
            find_button,
            mono_button,
            sidebar_toggle_button,
            document: RefCell::new(Document::new_untitled(DEFAULT_EXTENSION)),
            notes_folder: RefCell::new(None),
            missing_folder: RefCell::new(None),
            notes: RefCell::new(Vec::new()),
            visible_notes: RefCell::new(Vec::new()),
            settings: RefCell::new(settings),
            settings_path: path,
            draft_store: DraftStore::default_store(),
            autosave_timer: DebounceTimer::new(),
            draft_timer: DebounceTimer::new(),
            folder_refresh_timer: DebounceTimer::new(),
            folder_monitor: RefCell::new(None),
            file_monitor: RefCell::new(None),
            syncing: Cell::new(false),
            pending_save: Cell::new(false),
            closing: Cell::new(false),
            sidebar_visible: Cell::new(true),
            auto_collapsed: Cell::new(false),
            manual_sidebar_open: Cell::new(false),
            manual_sidebar_closed: Cell::new(false),
            monospace: Cell::new(false),
            last_own_save: Cell::new(None),
            startup_errors: RefCell::new(Vec::new()),
        });

        this.wire_events();
        this.restore_startup_state();
        this
    }

    /// Shows the top-level window.
    pub fn present(&self) {
        self.window.present();
    }

    /// Shows any draft/settings errors collected during startup.
    pub fn show_startup_errors(&self) {
        let errors: Vec<(String, String)> = self.startup_errors.borrow_mut().drain(..).collect();
        for (title, message) in errors {
            show_error_dialog(self.window.window(), &title, &message);
        }
    }

    /// Opens a path dispatched from the desktop/command line.
    pub fn open_external_path(self: &Rc<Self>, path: &Path) {
        let path = path.to_path_buf();
        if !is_supported_note_path(&path) {
            show_error_dialog(
                self.window.window(),
                "Unsupported File",
                &format!(
                    "Cannot open {}:\nOnly .txt and .md files are supported. The file was not changed.",
                    path.display()
                ),
            );
            return;
        }
        self.try_open_path(path);
    }

    fn wire_events(self: &Rc<Self>) {
        {
            let weak = Rc::downgrade(self);
            self.new_txt_item.connect_activated(move || {
                if let Some(window) = weak.upgrade() {
                    window.new_untitled(DEFAULT_EXTENSION);
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.new_md_item.connect_activated(move || {
                if let Some(window) = weak.upgrade() {
                    window.new_untitled(MARKDOWN_EXTENSION);
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.choose_folder_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.choose_folder();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.choose_folder_sidebar_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.choose_folder();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.open_file_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.open_file_picker();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.open_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.open_file_picker();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.save_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.save_current(None);
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.save_as_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.save_as_current(None);
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.rename_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.rename_current();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.find_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.show_find();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.mono_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.toggle_monospace();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.sidebar_toggle_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.toggle_sidebar();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.note_search.connect_search_changed(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.rebuild_note_list();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.notes_list.connect_row_activated(move |_, row| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                let index = row.index();
                if index < 0 {
                    return;
                }
                let note = window.visible_notes.borrow().get(index as usize).cloned();
                if let Some(note) = note {
                    let same = window
                        .document
                        .borrow()
                        .path
                        .as_deref()
                        .is_some_and(|path| path == note.path);
                    if !same {
                        window.try_open_path(note.path);
                    }
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.banner_action_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.banner_action();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.banner_save_as_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.save_as_current(None);
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.find_entry.connect_search_changed(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.update_find_status();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.find_entry.connect_activate(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.find_next(true);
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.find_close_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.hide_find();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.find_prev_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.find_next(false);
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.find_next_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.find_next(true);
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.buffer.connect_changed(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.on_buffer_changed();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.window
                .window()
                .connect_close_request(move |_| -> glib::Propagation {
                    if let Some(window) = weak.upgrade() {
                        window.on_close_request()
                    } else {
                        glib::Propagation::Proceed
                    }
                });
        }

        // Application keyboard shortcuts. Capture phase so Ctrl+S etc. are
        // handled before the text view's own key bindings.
        let key_controller = EventControllerKey::new();
        key_controller.set_propagation_phase(gtk::PropagationPhase::Capture);
        {
            let weak = Rc::downgrade(self);
            key_controller.connect_key_pressed(move |_, key, _, state| {
                if let Some(window) = weak.upgrade() {
                    window.handle_shortcut(key, state)
                } else {
                    glib::Propagation::Proceed
                }
            });
        }
        self.window.window().add_controller(key_controller);

        // Find entry keys: Escape closes, Shift+Return searches backwards.
        let find_keys = EventControllerKey::new();
        find_keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        {
            let weak = Rc::downgrade(self);
            find_keys.connect_key_pressed(move |_, key, _, state| {
                let Some(window) = weak.upgrade() else {
                    return glib::Propagation::Proceed;
                };
                if key == gdk::Key::Escape {
                    window.hide_find();
                    return glib::Propagation::Stop;
                }
                if key == gdk::Key::Return && state.contains(gdk::ModifierType::SHIFT_MASK) {
                    window.find_next(false);
                    return glib::Propagation::Stop;
                }
                glib::Propagation::Proceed
            });
        }
        self.find_entry.add_controller(find_keys);

        // Lightweight responsive pass for writing width and sidebar collapse.
        let weak = Rc::downgrade(self);
        glib::timeout_add_local(Duration::from_millis(150), move || {
            let Some(window) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if !window.window.window().is_visible() {
                return glib::ControlFlow::Break;
            }
            window.update_layout();
            glib::ControlFlow::Continue
        });
    }

    fn restore_startup_state(self: &Rc<Self>) {
        let saved_folder = self.settings.borrow().notes_folder.clone();
        if let Some(folder) = saved_folder {
            if folder.is_dir() && fs::read_dir(&folder).is_ok() {
                *self.notes_folder.borrow_mut() = Some(folder.clone());
                self.set_folder_monitor(Some(&folder));
                self.update_folder_label();
                self.refresh_notes();
            } else {
                *self.missing_folder.borrow_mut() = Some(folder);
                self.update_folder_label();
                self.update_welcome();
            }
        } else {
            self.update_folder_label();
            self.update_welcome();
        }

        match self.draft_store.load() {
            Ok(Some(draft)) => {
                let disk = match &draft.path {
                    Some(path) => match GioBackend.read(path) {
                        Ok(Some((bytes, version))) => Some((bytes, version)),
                        Ok(None) => None,
                        Err(error) => {
                            self.startup_errors.borrow_mut().push((
                                "Draft Recovery".to_string(),
                                format!("Could not read the draft's original file: {error}"),
                            ));
                            None
                        }
                    },
                    None => None,
                };
                match Document::restore_draft(draft, disk) {
                    Ok(doc) => {
                        self.install_document(doc);
                        self.content_stack.set_visible_child_name("editor");
                    }
                    Err(error) => {
                        self.startup_errors.borrow_mut().push((
                            "Draft Recovery".to_string(),
                            format!("Could not restore the saved draft: {error}"),
                        ));
                    }
                }
            }
            Ok(None) => {}
            Err(error) => {
                self.startup_errors.borrow_mut().push((
                    "Draft Recovery".to_string(),
                    format!("Could not load the saved draft: {error}"),
                ));
            }
        }
        self.update_ui();
    }

    fn update_layout(&self) {
        let width = self.window.window().width();
        if width <= 0 {
            return;
        }
        let view_width = self.text_view.width();
        if view_width > 0 {
            let available = view_width - EDITOR_SIDE_PADDING * 2;
            let extra = if available > READABLE_COLUMN_WIDTH {
                (available - READABLE_COLUMN_WIDTH) / 2
            } else {
                0
            };
            let margin = EDITOR_SIDE_PADDING + extra;
            self.text_view.set_left_margin(margin);
            self.text_view.set_right_margin(margin);
        }
        let narrow = width < NARROW_WIDTH;
        if narrow && self.sidebar_visible.get() && !self.manual_sidebar_open.get() {
            self.set_sidebar_visible(false);
            self.auto_collapsed.set(true);
        } else if !narrow && self.auto_collapsed.get() && !self.manual_sidebar_closed.get() {
            self.set_sidebar_visible(true);
            self.auto_collapsed.set(false);
        }
    }

    fn set_sidebar_visible(&self, visible: bool) {
        if self.sidebar_visible.get() == visible {
            return;
        }
        if visible {
            self.window.set_sidebar(&self.sidebar);
        } else {
            self.window.clear_sidebar();
        }
        self.sidebar_visible.set(visible);
        self.sidebar_toggle_button
            .set_tooltip_text(Some(if visible {
                "Hide note list"
            } else {
                "Show note list"
            }));
    }

    fn toggle_sidebar(&self) {
        if self.sidebar_visible.get() {
            self.set_sidebar_visible(false);
            self.manual_sidebar_closed.set(true);
            self.manual_sidebar_open.set(false);
            self.auto_collapsed.set(false);
        } else {
            self.set_sidebar_visible(true);
            self.manual_sidebar_open.set(true);
            self.manual_sidebar_closed.set(false);
            self.auto_collapsed.set(false);
        }
    }

    fn toggle_monospace(&self) {
        let enabled = !self.monospace.get();
        self.monospace.set(enabled);
        if enabled {
            self.text_view.add_css_class("notes-editor-mono");
        } else {
            self.text_view.remove_css_class("notes-editor-mono");
        }
        mark_active(&self.mono_button, enabled);
    }

    fn handle_shortcut(
        self: &Rc<Self>,
        key: gdk::Key,
        state: gdk::ModifierType,
    ) -> glib::Propagation {
        let ctrl = state.contains(gdk::ModifierType::CONTROL_MASK);
        if !ctrl {
            if key == gdk::Key::Escape && self.find_revealer.is_visible() {
                self.hide_find();
                return glib::Propagation::Stop;
            }
            return glib::Propagation::Proceed;
        }
        let shift = state.contains(gdk::ModifierType::SHIFT_MASK);
        let ch = key.to_unicode().map(|ch| ch.to_ascii_lowercase());
        match ch {
            Some('n') if !shift => {
                self.new_untitled(DEFAULT_EXTENSION);
                glib::Propagation::Stop
            }
            Some('o') => {
                self.open_file_picker();
                glib::Propagation::Stop
            }
            Some('s') => {
                if shift {
                    self.save_as_current(None);
                } else {
                    self.save_current(None);
                }
                glib::Propagation::Stop
            }
            Some('f') => {
                self.show_find();
                glib::Propagation::Stop
            }
            Some('z') => {
                if shift {
                    self.buffer.redo();
                } else {
                    self.buffer.undo();
                }
                glib::Propagation::Stop
            }
            Some('y') => {
                self.buffer.redo();
                glib::Propagation::Stop
            }
            _ => glib::Propagation::Proceed,
        }
    }

    fn update_folder_label(&self) {
        let label = if let Some(folder) = self.notes_folder.borrow().as_ref() {
            let name = folder
                .file_name()
                .and_then(|name| name.to_str())
                .map(str::to_string)
                .unwrap_or_else(|| folder.to_string_lossy().into_owned());
            self.folder_label
                .set_tooltip_text(Some(&folder.to_string_lossy()));
            format!("Folder: {name}")
        } else if let Some(missing) = self.missing_folder.borrow().as_ref() {
            self.folder_label
                .set_tooltip_text(Some(&missing.to_string_lossy()));
            "Folder unavailable".to_string()
        } else {
            self.folder_label.set_tooltip_text(None);
            "No notes folder".to_string()
        };
        self.folder_label.set_label(&label);
    }

    fn update_welcome(&self) {
        let notes = self.notes.borrow();
        if let Some(missing) = self.missing_folder.borrow().as_ref() {
            self.welcome_title.set_label("Notes folder unavailable");
            self.welcome_subtitle.set_label(&format!(
                "The saved notes folder was not found or is not accessible:\n{}\nChoose another folder or open a file.",
                missing.display()
            ));
            self.choose_folder_button.set_label("Choose Notes Folder");
            self.choose_folder_button.set_visible(true);
            self.open_file_button.set_visible(true);
        } else if let Some(folder) = self.notes_folder.borrow().as_ref() {
            self.welcome_title.set_label(APP_NAME);
            if notes.is_empty() {
                self.welcome_subtitle.set_label(&format!(
                    "No notes in {} yet.\nCreate a new note from the sidebar or open an existing file.",
                    folder.display()
                ));
            } else {
                self.welcome_subtitle.set_label(&format!(
                    "{} notes in {}.\nSelect a note in the sidebar, or create a new one.",
                    notes.len(),
                    folder.display()
                ));
            }
            self.choose_folder_button.set_label("Change Notes Folder");
            self.choose_folder_button.set_visible(true);
            self.open_file_button.set_visible(true);
        } else {
            self.welcome_title.set_label("Welcome to Notes");
            self.welcome_subtitle.set_label(
                "Choose a notes folder to get started, or open a plain-text or Markdown file.",
            );
            self.choose_folder_button.set_label("Choose Notes Folder");
            self.choose_folder_button.set_visible(true);
            self.open_file_button.set_visible(true);
        }
    }

    fn set_folder_monitor(self: &Rc<Self>, folder: Option<&Path>) {
        *self.folder_monitor.borrow_mut() = None;
        let Some(folder) = folder else {
            return;
        };
        let file = gio::File::for_path(folder);
        match file.monitor_directory(gio::FileMonitorFlags::WATCH_MOVES, gio::Cancellable::NONE) {
            Ok(monitor) => {
                let weak = Rc::downgrade(self);
                monitor.connect_changed(move |_, _, _, _| {
                    let Some(window) = weak.upgrade() else {
                        return;
                    };
                    let weak_inner = Rc::downgrade(&window);
                    window
                        .folder_refresh_timer
                        .schedule(FOLDER_REFRESH_DELAY_MS, move || {
                            if let Some(window) = weak_inner.upgrade() {
                                window.refresh_notes();
                            }
                        });
                });
                *self.folder_monitor.borrow_mut() = Some(monitor);
            }
            Err(error) => {
                self.startup_errors.borrow_mut().push((
                    "Folder Watch".to_string(),
                    format!("Could not watch {}: {error}", folder.display()),
                ));
            }
        }
    }

    fn refresh_notes(self: &Rc<Self>) {
        let Some(folder) = self.notes_folder.borrow().clone() else {
            self.notes.borrow_mut().clear();
            self.rebuild_note_list();
            self.update_welcome();
            return;
        };
        if !folder.is_dir() || fs::read_dir(&folder).is_err() {
            *self.notes_folder.borrow_mut() = None;
            *self.missing_folder.borrow_mut() = Some(folder);
            self.notes.borrow_mut().clear();
            self.set_folder_monitor(None);
            self.update_folder_label();
            self.rebuild_note_list();
            self.update_welcome();
            return;
        }
        *self.notes.borrow_mut() = scan_notes(&folder);
        self.rebuild_note_list();
        self.update_welcome();
    }

    fn rebuild_note_list(&self) {
        while let Some(child) = self.notes_list.first_child() {
            self.notes_list.remove(&child);
        }
        let query = self.note_search.text().to_string();
        let filtered = filter_notes(&self.notes.borrow(), &query);
        let current_path = self.document.borrow().path.clone();
        if filtered.is_empty() {
            let message = if self.notes_folder.borrow().is_none() {
                "Choose a notes folder to list notes."
            } else if self.notes.borrow().is_empty() {
                "No notes yet. Use New Note to create one."
            } else {
                "No notes match your search."
            };
            let placeholder = Label::new(Some(message));
            placeholder.add_css_class("notes-row-placeholder");
            placeholder.set_wrap(true);
            placeholder.set_xalign(0.0);
            let row = ListBoxRow::new();
            row.set_activatable(false);
            row.set_selectable(false);
            row.set_child(Some(&placeholder));
            self.notes_list.append(&row);
        } else {
            for entry in &filtered {
                let row = ListBoxRow::new();
                row.add_css_class("notes-row");
                if current_path.as_deref() == Some(entry.path.as_path()) {
                    row.add_css_class("notes-row-active");
                }
                row.set_activatable(true);
                row.set_tooltip_text(Some(&entry.path.to_string_lossy()));
                let content = GtkBox::new(Orientation::Horizontal, 8);
                let title = Label::new(Some(&entry.title));
                title.add_css_class("notes-row-title");
                title.set_xalign(0.0);
                title.set_hexpand(true);
                title.set_ellipsize(gtk::pango::EllipsizeMode::End);
                title.set_tooltip_text(Some(&entry.file_name));
                let badge = Label::new(Some(&entry.extension.to_ascii_uppercase()));
                badge.add_css_class("notes-row-ext");
                content.append(&title);
                content.append(&badge);
                row.set_child(Some(&content));
                self.notes_list.append(&row);
            }
        }
        *self.visible_notes.borrow_mut() = filtered;
    }

    fn clear_current_selection(&self) {
        // Placeholder rows are non-activatable; selection is visual only.
        self.rebuild_note_list();
    }

    fn accept_document(self: &Rc<Self>, doc: Document) {
        self.new_txt_item.set_selected(false);
        self.new_md_item.set_selected(false);
        let path = doc.path.clone();
        let text = doc.text.clone();
        *self.document.borrow_mut() = doc;
        self.autosave_timer.cancel();
        self.draft_timer.cancel();
        self.syncing.set(true);
        self.buffer.set_enable_undo(false);
        self.buffer.set_text(&text);
        self.buffer.set_enable_undo(true);
        self.syncing.set(false);
        let start = self.buffer.start_iter();
        self.buffer.place_cursor(&start);
        self.set_file_monitor(path.as_deref());
        self.find_revealer.set_reveal_child(false);
        self.find_revealer.set_visible(false);
        self.update_banner();
        self.update_editor_chrome();
        self.clear_current_selection();
    }

    fn install_document(self: &Rc<Self>, doc: Document) {
        let recovered = doc.recovered;
        self.accept_document(doc);
        if recovered {
            // Keep the draft on disk until a save or explicit discard.
            self.update_banner();
        }
    }

    fn set_file_monitor(self: &Rc<Self>, path: Option<&Path>) {
        *self.file_monitor.borrow_mut() = None;
        let Some(path) = path else {
            return;
        };
        let file = gio::File::for_path(path);
        match file.monitor_file(gio::FileMonitorFlags::WATCH_MOVES, gio::Cancellable::NONE) {
            Ok(monitor) => {
                let weak = Rc::downgrade(self);
                monitor.connect_changed(move |_, _, _, _| {
                    if let Some(window) = weak.upgrade() {
                        window.on_file_event();
                    }
                });
                *self.file_monitor.borrow_mut() = Some(monitor);
            }
            Err(_) => {}
        }
    }

    fn on_file_event(self: &Rc<Self>) {
        if self.closing.get() {
            return;
        }
        let Some(path) = self.document.borrow().path.clone() else {
            return;
        };
        let disk = GioBackend.version(&path);
        {
            let doc = self.document.borrow();
            match &disk {
                Ok(Some(version)) => {
                    if doc
                        .version
                        .as_ref()
                        .is_some_and(|known| known.same_version(version))
                    {
                        return;
                    }
                }
                Ok(None) => {
                    if self
                        .last_own_save
                        .get()
                        .is_some_and(|at| at.elapsed() < Duration::from_millis(700))
                    {
                        return;
                    }
                }
                Err(_) => return,
            }
        }
        match disk {
            Ok(Some(_version)) => {
                let dirty = self.document.borrow().is_dirty();
                if dirty {
                    self.document.borrow_mut().mark_conflict(
                        ConflictKind::ModifiedExternally,
                        "The file changed on disk. Reload from disk or use Save As.",
                    );
                    self.autosave_timer.cancel();
                    self.update_banner();
                    self.update_editor_chrome();
                } else if let Ok(Some((bytes, version))) = GioBackend.read(&path) {
                    let mut doc = self.document.borrow_mut();
                    if doc.reload(&bytes, version).is_ok() {
                        let text = doc.text.clone();
                        drop(doc);
                        self.syncing.set(true);
                        self.buffer.set_text(&text);
                        self.syncing.set(false);
                        self.update_banner();
                        self.update_editor_chrome();
                    }
                }
            }
            Ok(None) => {
                self.document.borrow_mut().mark_conflict(
                    ConflictKind::DeletedExternally,
                    "The file was deleted or moved. Use Save As to keep a copy.",
                );
                self.autosave_timer.cancel();
                self.update_banner();
                self.update_editor_chrome();
            }
            Err(_) => {}
        }
    }

    fn update_banner(&self) {
        let doc = self.document.borrow();
        if let Some(conflict) = &doc.conflict {
            let can_reload = matches!(conflict.kind, ConflictKind::ModifiedExternally);
            self.banner_state.set(BannerState::Conflict { can_reload });
            self.banner_label.set_label(&conflict.detail);
            self.banner_action_button.set_label("Reload");
            self.banner_action_button.set_visible(can_reload);
            self.banner_save_as_button.set_label("Save As");
            self.banner_save_as_button.set_visible(true);
            self.banner_revealer.set_visible(true);
            self.banner_revealer.set_reveal_child(true);
        } else if doc.recovered {
            self.banner_state.set(BannerState::RecoveredDraft);
            self.banner_label
                .set_label("Recovered unsaved draft. Save to keep it, or discard it.");
            self.banner_action_button.set_label("Discard Draft");
            self.banner_action_button.set_visible(true);
            self.banner_save_as_button.set_visible(false);
            self.banner_revealer.set_visible(true);
            self.banner_revealer.set_reveal_child(true);
        } else {
            self.banner_state.set(BannerState::None);
            self.banner_revealer.set_reveal_child(false);
            self.banner_revealer.set_visible(false);
        }
    }

    fn banner_action(self: &Rc<Self>) {
        match self.banner_state.get() {
            BannerState::Conflict { can_reload } => {
                if can_reload {
                    self.reload_current();
                }
            }
            BannerState::RecoveredDraft => {
                self.discard_recovered_draft();
            }
            BannerState::None => {}
        }
    }

    fn update_editor_chrome(&self) {
        let doc = self.document.borrow();
        let name = doc.display_name();
        self.filename_label.set_label(&name);
        if let Some(path) = &doc.path {
            self.filename_label
                .set_tooltip_text(Some(&path.to_string_lossy()));
        } else {
            self.filename_label.set_tooltip_text(None);
        }
        let status = doc.status_text(self.pending_save.get());
        self.status_label.set_label(&status);
        self.status_label.remove_css_class("notes-status-dirty");
        self.status_label.remove_css_class("notes-status-error");
        if doc.conflict.is_some() || doc.last_error.is_some() {
            self.status_label.add_css_class("notes-status-error");
        } else if doc.is_dirty() {
            self.status_label.add_css_class("notes-status-dirty");
        }
        let mark = if doc.is_dirty() { " •" } else { "" };
        self.window
            .window()
            .set_title(Some(&format!("{name}{mark} — {APP_NAME}")));
    }

    fn update_ui(&self) {
        self.update_banner();
        self.update_editor_chrome();
        self.rebuild_note_list();
        self.update_welcome();
    }

    fn on_buffer_changed(self: &Rc<Self>) {
        if self.syncing.get() {
            return;
        }
        let text = self
            .buffer
            .text(&self.buffer.start_iter(), &self.buffer.end_iter(), false)
            .to_string();
        {
            let mut doc = self.document.borrow_mut();
            doc.set_text(text);
        }
        self.update_editor_chrome();
        let dirty = self.document.borrow().is_dirty();
        if dirty {
            let weak = Rc::downgrade(self);
            self.draft_timer.schedule(DRAFT_DELAY_MS, move || {
                if let Some(window) = weak.upgrade() {
                    window.flush_draft();
                }
            });
            if self.document.borrow().can_autosave() {
                let weak = Rc::downgrade(self);
                self.autosave_timer.schedule(AUTOSAVE_DELAY_MS, move || {
                    if let Some(window) = weak.upgrade() {
                        window.autosave_now();
                    }
                });
            } else {
                self.autosave_timer.cancel();
            }
        } else {
            self.autosave_timer.cancel();
            self.draft_timer.cancel();
            if let Err(error) = self.draft_store.clear() {
                self.document.borrow_mut().last_error = Some(error);
                self.update_editor_chrome();
            }
        }
    }

    fn flush_draft(self: &Rc<Self>) {
        let dirty = self.document.borrow().is_dirty();
        if dirty {
            let doc = self.document.borrow().clone();
            if let Err(error) = self.draft_store.save(&doc) {
                self.document.borrow_mut().last_error =
                    Some(format!("Draft recovery failed: {error}"));
                self.update_editor_chrome();
            }
        } else if let Err(error) = self.draft_store.clear() {
            self.document.borrow_mut().last_error = Some(error);
            self.update_editor_chrome();
        }
    }

    fn autosave_now(self: &Rc<Self>) {
        let Some(path) = self.document.borrow().path.clone() else {
            return;
        };
        if !self.document.borrow().is_dirty() || !self.document.borrow().can_autosave() {
            return;
        }
        self.perform_save(&path, false, None, false);
    }

    fn perform_save(
        self: &Rc<Self>,
        target: &Path,
        allow_overwrite: bool,
        after: Option<Box<dyn FnOnce()>>,
        show_dialog: bool,
    ) -> bool {
        self.autosave_timer.cancel();
        self.pending_save.set(true);
        self.update_editor_chrome();
        let mut doc = self.document.borrow().clone();
        let origin = origin_for_path(target, self.notes_folder.borrow().as_deref());
        let result = save_document(&GioBackend, &mut doc, target, allow_overwrite, origin);
        self.pending_save.set(false);
        match result {
            Ok(()) => {
                *self.document.borrow_mut() = doc;
                let _ = self.draft_store.clear();
                self.last_own_save.set(Some(Instant::now()));
                if let Some(path) = self.document.borrow().path.clone() {
                    self.set_file_monitor(Some(&path));
                }
                self.update_ui();
                if let Some(after) = after {
                    after();
                }
                true
            }
            Err(error) => {
                match &error {
                    SaveError::Conflict(detail) => {
                        doc.mark_conflict(ConflictKind::ModifiedExternally, detail.clone());
                    }
                    SaveError::NotFound => {
                        doc.mark_conflict(
                            ConflictKind::DeletedExternally,
                            "The file was deleted or moved. Use Save As to keep a copy.",
                        );
                    }
                    SaveError::AlreadyExists => {
                        doc.last_error = Some(error.to_string());
                    }
                    SaveError::InvalidName(message) | SaveError::Io(message) => {
                        doc.last_error = Some(message.clone());
                    }
                }
                *self.document.borrow_mut() = doc;
                self.update_banner();
                self.update_editor_chrome();
                if show_dialog {
                    match &error {
                        SaveError::Conflict(_) | SaveError::NotFound => {
                            // Banner already gives Reload / Save As actions.
                        }
                        SaveError::AlreadyExists => show_error_dialog(
                            self.window.window(),
                            "File Already Exists",
                            &format!(
                                "{} already exists. Choose another name so an existing file is not overwritten.",
                                target.display()
                            ),
                        ),
                        SaveError::InvalidName(message) | SaveError::Io(message) => {
                            show_error_dialog(self.window.window(), "Could Not Save", message);
                        }
                    }
                }
                false
            }
        }
    }

    fn save_current(self: &Rc<Self>, after: Option<Box<dyn FnOnce()>>) {
        let doc = self.document.borrow();
        let path = doc.path.clone();
        let has_conflict = doc.conflict.is_some();
        drop(doc);
        if let Some(path) = path {
            if has_conflict {
                self.save_as_current(after);
            } else {
                self.perform_save(&path, false, after, true);
            }
        } else {
            self.save_as_current(after);
        }
    }

    fn save_as_current(self: &Rc<Self>, after: Option<Box<dyn FnOnce()>>) {
        let doc = self.document.borrow();
        let default_ext = doc.default_extension.clone();
        let initial_name = doc
            .path
            .as_ref()
            .and_then(|path| path.file_name())
            .and_then(|name| name.to_str())
            .map(str::to_string)
            .unwrap_or_else(|| format!("Untitled.{default_ext}"));
        let initial_folder = doc
            .path
            .as_ref()
            .and_then(|path| path.parent().map(PathBuf::from))
            .or_else(|| self.notes_folder.borrow().clone())
            .unwrap_or_else(|| glib::home_dir());
        drop(doc);

        let picker =
            TupaiFilePicker::new(Some(self.window.window()), TupaiFilePickerMode::SaveFile);
        picker.set_title("Save Note As");
        picker.set_initial_folder(&initial_folder);
        picker.set_initial_name(&initial_name);
        picker.set_filters(&[TupaiFileFilter {
            label: "Notes (.txt, .md)".to_string(),
            patterns: vec!["*.txt".to_string(), "*.md".to_string()],
        }]);
        picker.set_select_multiple(false);

        let weak = Rc::downgrade(self);
        let after = Rc::new(RefCell::new(after));
        picker.connect_accept(move |paths| {
            let Some(window) = weak.upgrade() else {
                return;
            };
            let Some(raw_path) = paths.first().cloned() else {
                return;
            };
            let after = after.borrow_mut().take();
            window.accept_save_as_path(raw_path, &default_ext, after);
        });
        picker.present();
    }

    fn accept_save_as_path(
        self: &Rc<Self>,
        raw_path: PathBuf,
        default_ext: &str,
        after: Option<Box<dyn FnOnce()>>,
    ) {
        let path = match ensure_note_extension(&raw_path, default_ext) {
            Ok(path) => path,
            Err(error) => {
                show_error_dialog(self.window.window(), "Invalid Filename", &error.to_string());
                return;
            }
        };
        let current_path = self.document.borrow().path.clone();
        if current_path.as_deref() == Some(path.as_path()) {
            self.perform_save(&path, false, after, true);
            return;
        }
        let exists = GioBackend.version(&path).ok().flatten().is_some();
        if exists {
            let overwrite_path = path.clone();
            let weak = Rc::downgrade(self);
            let filename = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("file")
                .to_string();
            let after = Rc::new(RefCell::new(after));
            confirm_overwrite(self.window.window(), &filename, move |replace| {
                if !replace {
                    return;
                }
                let Some(window) = weak.upgrade() else {
                    return;
                };
                let after = after.borrow_mut().take();
                window.perform_save(&overwrite_path, true, after, true);
            });
        } else {
            self.perform_save(&path, false, after, true);
        }
    }

    fn open_file_picker(self: &Rc<Self>) {
        let picker =
            TupaiFilePicker::new(Some(self.window.window()), TupaiFilePickerMode::OpenFiles);
        picker.set_title("Open Note");
        let initial_folder = self
            .notes_folder
            .borrow()
            .clone()
            .unwrap_or_else(|| glib::home_dir());
        picker.set_initial_folder(&initial_folder);
        picker.set_filters(&[TupaiFileFilter {
            label: "Notes (.txt, .md)".to_string(),
            patterns: vec!["*.txt".to_string(), "*.md".to_string()],
        }]);
        picker.set_select_multiple(false);
        let weak = Rc::downgrade(self);
        picker.connect_accept(move |paths| {
            let Some(window) = weak.upgrade() else {
                return;
            };
            if let Some(path) = paths.first().cloned() {
                window.try_open_path(path);
            }
        });
        picker.present();
    }

    fn choose_folder(self: &Rc<Self>) {
        let picker = TupaiFilePicker::new(
            Some(self.window.window()),
            TupaiFilePickerMode::OpenFolders,
        );
        picker.set_title("Choose Notes Folder");
        let initial_folder = self
            .notes_folder
            .borrow()
            .clone()
            .or_else(|| self.missing_folder.borrow().clone())
            .unwrap_or_else(|| glib::home_dir());
        picker.set_initial_folder(&initial_folder);
        let weak = Rc::downgrade(self);
        picker.connect_accept(move |paths| {
            let Some(window) = weak.upgrade() else {
                return;
            };
            if let Some(path) = paths.first().cloned() {
                window.set_notes_folder(path);
            }
        });
        picker.present();
    }

    fn set_notes_folder(self: &Rc<Self>, folder: PathBuf) {
        if !folder.is_dir() || fs::read_dir(&folder).is_err() {
            show_error_dialog(
                self.window.window(),
                "Cannot Use Folder",
                &format!(
                    "The selected folder is not accessible:\n{}\nChoose another folder.",
                    folder.display()
                ),
            );
            return;
        }
        {
            let mut settings = self.settings.borrow_mut();
            settings.notes_folder = Some(folder.clone());
            if let Err(error) = save_settings(&self.settings_path, &settings) {
                show_error_dialog(self.window.window(), "Could Not Save Settings", &error);
            }
        }
        *self.notes_folder.borrow_mut() = Some(folder.clone());
        *self.missing_folder.borrow_mut() = None;
        self.set_folder_monitor(Some(&folder));
        self.update_folder_label();
        self.refresh_notes();
        self.update_ui();
    }

    fn try_open_path(self: &Rc<Self>, path: PathBuf) {
        let dirty = self.document.borrow().is_dirty();
        if !dirty {
            self.open_path_now(path);
            return;
        }
        let can_autosave = self.document.borrow().can_autosave();
        if can_autosave {
            if self.try_save_now() {
                self.open_path_now(path);
            }
            return;
        }
        let name = self.document.borrow().display_name();
        let weak = Rc::downgrade(self);
        let path = Rc::new(path);
        ask_dirty_choice(self.window.window(), &name, move |choice| {
            let Some(window) = weak.upgrade() else {
                return;
            };
            match choice {
                DirtyChoice::Cancel => {}
                DirtyChoice::Discard => {
                    if let Err(error) = window.draft_store.clear() {
                        show_error_dialog(window.window.window(), "Draft Recovery", &error);
                        return;
                    }
                    window.open_path_now((*path).clone());
                }
                DirtyChoice::Save => {
                    let path_for_after = Rc::clone(&path);
                    let window_for_after = Rc::clone(&window);
                    window.save_current(Some(Box::new(move || {
                        window_for_after.open_path_now((*path_for_after).clone());
                    })));
                }
            }
        });
    }

    fn try_save_now(self: &Rc<Self>) -> bool {
        let doc = self.document.borrow();
        let Some(path) = doc.path.clone() else {
            return false;
        };
        let blocked = doc.conflict.is_some();
        drop(doc);
        if blocked {
            self.save_as_current(None);
            false
        } else {
            self.perform_save(&path, false, None, true)
        }
    }

    fn open_path_now(self: &Rc<Self>, path: PathBuf) {
        if !is_supported_note_path(&path) {
            show_error_dialog(
                self.window.window(),
                "Unsupported File",
                &format!(
                    "Cannot open {}:\nOnly .txt and .md files are supported. The file was not changed.",
                    path.display()
                ),
            );
            return;
        }
        match GioBackend.read(&path) {
            Ok(Some((bytes, version))) => {
                let origin = origin_for_path(&path, self.notes_folder.borrow().as_deref());
                match Document::from_bytes(path.clone(), &bytes, origin, version) {
                    Ok(doc) => {
                        if let Err(error) = self.draft_store.clear() {
                            show_error_dialog(self.window.window(), "Draft Recovery", &error);
                        }
                        self.autosave_timer.cancel();
                        self.draft_timer.cancel();
                        self.install_document(doc);
                        self.content_stack.set_visible_child_name("editor");
                        self.text_view.grab_focus();
                    }
                    Err(error) => {
                        show_error_dialog(
                            self.window.window(),
                            "Cannot Open File",
                            &format!(
                                "Cannot open {}:\n{error}\nThe file was not changed.",
                                path.display()
                            ),
                        );
                    }
                }
            }
            Ok(None) => {
                show_error_dialog(
                    self.window.window(),
                    "File Not Found",
                    &format!("{} no longer exists.", path.display()),
                );
            }
            Err(error) => {
                show_error_dialog(self.window.window(), "Cannot Open File", &error);
            }
        }
    }

    fn new_untitled(self: &Rc<Self>, ext: &str) {
        let ext = ext.to_string();
        let window = Rc::clone(self);
        self.with_clean_buffer(Box::new(move || {
            window.start_untitled(&ext);
        }));
    }

    fn start_untitled(self: &Rc<Self>, ext: &str) {
        let mut doc = Document::new_untitled(ext);
        doc.origin = if self.notes_folder.borrow().is_some() {
            Origin::NotesFolder
        } else {
            Origin::External
        };
        if let Err(error) = self.draft_store.clear() {
            show_error_dialog(self.window.window(), "Draft Recovery", &error);
        }
        self.autosave_timer.cancel();
        self.draft_timer.cancel();
        self.install_document(doc);
        self.content_stack.set_visible_child_name("editor");
        self.text_view.grab_focus();
    }

    fn with_clean_buffer(self: &Rc<Self>, action: Box<dyn FnOnce()>) {
        let dirty = self.document.borrow().is_dirty();
        if !dirty {
            action();
            return;
        }
        if self.document.borrow().can_autosave() {
            if self.try_save_now() {
                action();
            }
            return;
        }
        let name = self.document.borrow().display_name();
        let weak = Rc::downgrade(self);
        let action = Rc::new(RefCell::new(Some(action)));
        ask_dirty_choice(self.window.window(), &name, move |choice| {
            let Some(window) = weak.upgrade() else {
                return;
            };
            match choice {
                DirtyChoice::Cancel => {}
                DirtyChoice::Discard => {
                    if let Err(error) = window.draft_store.clear() {
                        show_error_dialog(window.window.window(), "Draft Recovery", &error);
                        return;
                    }
                    if let Some(action) = action.borrow_mut().take() {
                        action();
                    }
                }
                DirtyChoice::Save => {
                    let action_for_after = Rc::clone(&action);
                    window.save_current(Some(Box::new(move || {
                        if let Some(action) = action_for_after.borrow_mut().take() {
                            action();
                        }
                    })));
                }
            }
        });
    }

    fn rename_current(self: &Rc<Self>) {
        let doc = self.document.borrow();
        let Some(path) = doc.path.clone() else {
            drop(doc);
            self.save_as_current(None);
            return;
        };
        let current_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("note.txt")
            .to_string();
        drop(doc);

        let dialog = TupaiDialog::new(Some(self.window.window()), "Rename Note", 460, 190);
        dialog.window().set_modal(true);
        dialog.set_min_size(420, 170);
        let content = GtkBox::new(Orientation::Vertical, 8);
        content.set_margin_top(14);
        content.set_margin_bottom(14);
        content.set_margin_start(16);
        content.set_margin_end(16);
        let label = Label::new(Some("New filename (.txt or .md)"));
        label.set_xalign(0.0);
        label.add_css_class("notes-dialog-message");
        let entry = gtk::Entry::new();
        entry.set_text(&current_name);
        entry.set_activates_default(true);
        content.append(&label);
        content.append(&entry);
        dialog.content().append(&content);
        let cancel = Button::with_label("Cancel");
        cancel.add_css_class(tupai::style::SECONDARY);
        let rename = Button::with_label("Rename");
        rename.add_css_class(tupai::style::PRIMARY);
        dialog.add_action(&cancel);
        dialog.add_action(&rename);
        {
            let dialog = dialog.clone();
            cancel.connect_clicked(move |_| dialog.close());
        }
        {
            let weak = Rc::downgrade(self);
            let dialog = dialog.clone();
            let entry_for_click = entry.clone();
            rename.connect_clicked(move |_| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                let new_name = entry_for_click.text().to_string();
                dialog.close();
                window.apply_rename(&new_name);
            });
        }
        dialog.present();
        entry.grab_focus();
        entry.select_region(0, -1);
    }

    fn apply_rename(self: &Rc<Self>, new_name: &str) {
        let mut doc = self.document.borrow().clone();
        match rename_document(&GioBackend, &mut doc, new_name) {
            Ok(new_path) => {
                *self.document.borrow_mut() = doc;
                if self.document.borrow().is_dirty() {
                    let doc_snapshot = self.document.borrow().clone();
                    if let Err(error) = self.draft_store.save(&doc_snapshot) {
                        self.document.borrow_mut().last_error =
                            Some(format!("Draft recovery failed: {error}"));
                    }
                }
                self.set_file_monitor(Some(&new_path));
                self.last_own_save.set(Some(Instant::now()));
                self.refresh_notes();
                self.update_ui();
                let _ = self.content_stack;
            }
            Err(SaveError::AlreadyExists) => {
                let parent = self.window.window().clone();
                let filename = new_name.to_string();
                show_error_dialog(
                    &parent,
                    "File Already Exists",
                    &format!(
                        "A file named “{filename}” already exists in this folder. Choose another name; the existing file was not overwritten."
                    ),
                );
            }
            Err(error) => {
                show_error_dialog(self.window.window(), "Could Not Rename", &error.to_string());
            }
        }
    }

    fn reload_current(self: &Rc<Self>) {
        let doc = self.document.borrow();
        let Some(path) = doc.path.clone() else {
            return;
        };
        drop(doc);
        match GioBackend.read(&path) {
            Ok(Some((bytes, version))) => {
                let mut doc = self.document.borrow_mut();
                if let Err(error) = doc.reload(&bytes, version) {
                    drop(doc);
                    show_error_dialog(
                        self.window.window(),
                        "Cannot Reload File",
                        &format!("Cannot reload {}:\n{error}", path.display()),
                    );
                    return;
                }
                let text = doc.text.clone();
                drop(doc);
                self.syncing.set(true);
                self.buffer.set_text(&text);
                self.syncing.set(false);
                self.autosave_timer.cancel();
                self.draft_timer.cancel();
                let _ = self.draft_store.clear();
                self.update_banner();
                self.update_editor_chrome();
                self.rebuild_note_list();
            }
            Ok(None) => {
                self.document.borrow_mut().mark_conflict(
                    ConflictKind::DeletedExternally,
                    "The file was deleted or moved. Use Save As to keep a copy.",
                );
                self.update_banner();
                self.update_editor_chrome();
            }
            Err(error) => {
                show_error_dialog(self.window.window(), "Cannot Reload File", &error);
            }
        }
    }

    fn discard_recovered_draft(self: &Rc<Self>) {
        if let Err(error) = self.draft_store.clear() {
            show_error_dialog(self.window.window(), "Draft Recovery", &error);
            return;
        }
        let path = self.document.borrow().path.clone();
        let default_ext = self.document.borrow().default_extension.clone();
        if let Some(path) = path {
            if let Ok(Some((bytes, version))) = GioBackend.read(&path) {
                let mut doc = self.document.borrow_mut();
                if doc.reload(&bytes, version).is_ok() {
                    let text = doc.text.clone();
                    drop(doc);
                    self.syncing.set(true);
                    self.buffer.set_text(&text);
                    self.syncing.set(false);
                    self.update_banner();
                    self.update_editor_chrome();
                    self.rebuild_note_list();
                    return;
                }
            }
        }
        let fresh = Document::new_untitled(&default_ext);
        self.install_document(fresh);
        self.content_stack.set_visible_child_name("editor");
        self.text_view.grab_focus();
    }

    fn show_find(&self) {
        self.find_revealer.set_visible(true);
        self.find_revealer.set_reveal_child(true);
        self.find_entry.grab_focus();
        self.find_entry.select_region(0, -1);
        self.update_find_status();
    }

    fn hide_find(&self) {
        self.find_revealer.set_reveal_child(false);
        self.find_revealer.set_visible(false);
        self.text_view.grab_focus();
    }

    fn update_find_status(&self) {
        let query = self.find_entry.text().to_string();
        if query.is_empty() {
            self.find_status.set_label("");
            return;
        }
        let text = self
            .buffer
            .text(&self.buffer.start_iter(), &self.buffer.end_iter(), false)
            .to_lowercase();
        let count = text.matches(&query.to_lowercase()).count();
        if count == 0 {
            self.find_status.set_label("No matches");
        } else if count == 1 {
            self.find_status.set_label("1 match");
        } else {
            self.find_status.set_label(&format!("{count} matches"));
        }
    }

    fn find_next(&self, forward: bool) {
        let query = self.find_entry.text().to_string();
        if query.is_empty() {
            self.update_find_status();
            return;
        }
        let flags = gtk::TextSearchFlags::CASE_INSENSITIVE;
        let selection = self.buffer.selection_bounds();
        let found = if forward {
            let start = selection
                .as_ref()
                .map(|(_, end)| end.clone())
                .unwrap_or_else(|| self.buffer.start_iter());
            start
                .forward_search(&query, flags, None)
                .or_else(|| self.buffer.start_iter().forward_search(&query, flags, None))
        } else {
            let start = selection
                .as_ref()
                .map(|(start, _)| start.clone())
                .unwrap_or_else(|| self.buffer.end_iter());
            start
                .backward_search(&query, flags, None)
                .or_else(|| self.buffer.end_iter().backward_search(&query, flags, None))
        };
        if let Some((mut match_start, match_end)) = found {
            self.buffer.select_range(&match_start, &match_end);
            self.text_view
                .scroll_to_iter(&mut match_start, 0.12, false, 0.0, 0.15);
        } else {
            self.find_status.set_label("No matches");
        }
    }

    fn on_close_request(self: &Rc<Self>) -> glib::Propagation {
        if self.closing.get() {
            return glib::Propagation::Proceed;
        }
        if !self.document.borrow().is_dirty() {
            let _ = self.draft_store.clear();
            self.closing.set(true);
            return glib::Propagation::Proceed;
        }
        if self.document.borrow().can_autosave() {
            let saved = self.try_save_now();
            if saved {
                self.closing.set(true);
                return glib::Propagation::Proceed;
            }
            return glib::Propagation::Stop;
        }
        let name = self.document.borrow().display_name();
        let weak = Rc::downgrade(self);
        ask_dirty_choice(self.window.window(), &name, move |choice| {
            let Some(window) = weak.upgrade() else {
                return;
            };
            match choice {
                DirtyChoice::Cancel => {}
                DirtyChoice::Discard => {
                    if let Err(error) = window.draft_store.clear() {
                        show_error_dialog(window.window.window(), "Draft Recovery", &error);
                        return;
                    }
                    window.closing.set(true);
                    window.window.window().close();
                }
                DirtyChoice::Save => {
                    let weak_close = Rc::downgrade(&window);
                    window.save_current(Some(Box::new(move || {
                        if let Some(window) = weak_close.upgrade() {
                            window.closing.set(true);
                            window.window.window().close();
                        }
                    })));
                }
            }
        });
        glib::Propagation::Stop
    }
}
