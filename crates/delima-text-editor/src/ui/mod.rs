//! Tupai + GtkSourceView 5 UI for `delima-text-editor`.

pub mod find_bar;
pub mod status_bar;

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};

use gtk::prelude::*;
use gtk::{
    Align, Button, CheckButton, CssProvider, EventControllerKey, GestureClick, Label,
    MenuButton, Orientation, Paned, Popover, ScrolledWindow, ToggleButton,
};
use sourceview5::prelude::*;
use sourceview5::{Buffer, LanguageManager, Map, StyleSchemeManager, View};
use tupai::{ThemeManager, TupaiDialog, TupaiFilePicker, TupaiFilePickerMode, TupaiWindow};

use crate::document::{self, DocumentMeta, FileFingerprint, IndentStyle, LineEnding, SessionState};
use crate::fs_tree::{self, FolderTree};
use crate::scheme::{self, SchemePalette};
use crate::{APP_NAME, ICON_NAME};

use self::find_bar::FindBar;
use self::status_bar::{StatusBar, StatusCallbacks};

const EDITOR_CSS: &str = include_str!("../style.css");
const DEFAULT_FONT_SIZE: u16 = 13;
const MIN_FONT_SIZE: u16 = 8;
const MAX_FONT_SIZE: u16 = 48;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SidebarMode {
    Documents,
    Files,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PaneSlot {
    Primary,
    Secondary,
}

struct OpenDoc {
    id: u64,
    meta: DocumentMeta,
    had_bom: bool,
    fingerprint: Option<FileFingerprint>,
    external_change_dismissed: bool,
    buffer: Buffer,
}

struct EditorPane {
    slot: PaneSlot,
    root: gtk::Box,
    header_label: Label,
    view: View,
    minimap: Map,
    doc_id: Cell<Option<u64>>,
}

impl EditorPane {
    fn new(slot: PaneSlot) -> Rc<Self> {
        let root = gtk::Box::new(Orientation::Vertical, 0);
        root.add_css_class("delima-editor-pane");
        root.set_hexpand(true);
        root.set_vexpand(true);

        let header = gtk::Box::new(Orientation::Horizontal, 6);
        header.add_css_class("delima-editor-pane-header");
        header.set_visible(slot == PaneSlot::Secondary);
        let header_label = Label::new(Some(""));
        header_label.set_halign(Align::Start);
        header_label.set_ellipsize(gtk::pango::EllipsizeMode::Start);
        header.append(&header_label);

        let buffer = Buffer::new(None);
        let view = View::with_buffer(&buffer);
        view.set_show_line_numbers(true);
        view.set_highlight_current_line(true);
        view.set_monospace(true);
        view.set_tab_width(4);
        view.set_insert_spaces_instead_of_tabs(true);
        view.set_auto_indent(true);
        view.set_smart_backspace(true);
        view.set_smart_home_end(sourceview5::SmartHomeEndType::Before);
        view.set_indent_on_tab(true);
        view.set_left_margin(8);
        view.set_right_margin(8);
        view.set_top_margin(6);
        view.set_bottom_margin(6);
        view.add_css_class("delima-editor-view");

        let scroller = ScrolledWindow::builder()
            .hexpand(true)
            .vexpand(true)
            .child(&view)
            .build();

        let minimap = Map::new();
        minimap.set_view(&view);
        minimap.set_visible(false);
        minimap.add_css_class("delima-editor-minimap");

        let row = gtk::Box::new(Orientation::Horizontal, 0);
        row.set_hexpand(true);
        row.set_vexpand(true);
        row.append(&scroller);
        row.append(&minimap);

        root.append(&header);
        root.append(&row);

        Rc::new(Self {
            slot,
            root,
            header_label,
            view,
            minimap,
            doc_id: Cell::new(None),
        })
    }

    fn set_header_visible(&self, visible: bool) {
        if let Some(header) = self.header_label.parent() {
            header.set_visible(visible);
        }
    }

    fn set_focused_style(&self, focused: bool) {
        if focused {
            self.root.add_css_class("focused");
        } else {
            self.root.remove_css_class("focused");
        }
    }

    fn apply_indent(&self, indent: IndentStyle) {
        match indent {
            IndentStyle::Spaces(width) => {
                self.view.set_insert_spaces_instead_of_tabs(true);
                self.view.set_tab_width(u32::from(width));
                self.view.set_indent_width(i32::from(width));
            }
            IndentStyle::Tabs(width) => {
                self.view.set_insert_spaces_instead_of_tabs(false);
                self.view.set_tab_width(u32::from(width));
                self.view.set_indent_width(-1);
            }
        }
    }
}

/// Main Kate-style editor window built on Tupai + GtkSourceView 5.
pub struct EditorWindow {
    window: TupaiWindow,
    theme: ThemeManager,
    scheme_manager: StyleSchemeManager,
    scheme_dir: PathBuf,
    font_provider: CssProvider,

    docs: RefCell<Vec<OpenDoc>>,
    next_doc_id: Cell<u64>,
    untitled_counter: Cell<usize>,

    primary_pane: Rc<EditorPane>,
    secondary_pane: Rc<EditorPane>,
    split_paned: Paned,
    active_pane: Cell<PaneSlot>,
    split_enabled: Cell<bool>,

    sidebar_root: gtk::Box,
    sidebar_docs_tab: Button,
    sidebar_files_tab: Button,
    sidebar_list: gtk::Box,
    sidebar_mode: Cell<SidebarMode>,
    sidebar_visible: Cell<bool>,
    root_folder: RefCell<Option<PathBuf>>,
    folder_tree: RefCell<Option<FolderTree>>,
    show_hidden: Cell<bool>,

    tab_strip_box: gtk::Box,
    external_banner: gtk::Box,
    external_label: Label,
    find_bar: Rc<FindBar>,
    status_bar: Rc<StatusBar>,

    word_wrap: Cell<bool>,
    show_minimap: Cell<bool>,
    font_size: Cell<u16>,
    force_close: Cell<bool>,

    self_weak: Rc<RefCell<Weak<Self>>>,
}

impl EditorWindow {
    /// Constructs and wires a new editor window connected to the Tupai theme.
    pub fn new(application: &gtk::Application, theme: &ThemeManager) -> Rc<Self> {
        install_static_css();

        let window = TupaiWindow::new(application, APP_NAME);
        window.window().set_default_size(1180, 760);
        window.window().set_icon_name(Some(ICON_NAME));

        let font_provider = CssProvider::new();
        if let Some(display) = gtk::gdk::Display::default() {
            gtk::style_context_add_provider_for_display(
                &display,
                &font_provider,
                gtk::STYLE_PROVIDER_PRIORITY_APPLICATION + 1,
            );
        }

        let scheme_dir = scheme::scheme_cache_dir();
        let scheme_manager = StyleSchemeManager::new();
        scheme_manager.append_search_path(&scheme_dir.to_string_lossy());

        let self_weak: Rc<RefCell<Weak<Self>>> = Rc::new(RefCell::new(Weak::new()));

        // --- HeaderBar actions ---
        let sidebar_btn = ToggleButton::new();
        sidebar_btn.set_icon_name("sidebar-show-symbolic");
        sidebar_btn.set_active(true);
        sidebar_btn.set_tooltip_text(Some("Toggle sidebar (F7)"));

        let new_btn = Button::from_icon_name("document-new-symbolic");
        new_btn.set_tooltip_text(Some("New file (Ctrl+N)"));

        let open_btn = Button::from_icon_name("document-open-symbolic");
        open_btn.set_tooltip_text(Some("Open file (Ctrl+O)"));

        let folder_btn = Button::from_icon_name("folder-open-symbolic");
        folder_btn.set_tooltip_text(Some("Open folder"));

        let save_btn = Button::from_icon_name("document-save-symbolic");
        save_btn.set_tooltip_text(Some("Save (Ctrl+S)"));

        let split_btn = ToggleButton::new();
        split_btn.set_icon_name("view-dual-symbolic");
        split_btn.set_tooltip_text(Some("Split view (Ctrl+\\)"));

        let menu_btn = MenuButton::new();
        menu_btn.set_icon_name("open-menu-symbolic");
        menu_btn.set_tooltip_text(Some("Editor menu"));

        let header = window.header();
        header.pack_start(&sidebar_btn);
        header.pack_start(&new_btn);
        header.pack_start(&open_btn);
        header.pack_start(&folder_btn);
        header.pack_start(&save_btn);
        header.pack_end(&menu_btn);
        header.pack_end(&split_btn);

        // --- Sidebar (Documents / Files) ---
        let sidebar_root = gtk::Box::new(Orientation::Vertical, 0);
        sidebar_root.add_css_class("delima-editor-sidebar");
        sidebar_root.set_size_request(220, -1);

        let sidebar_tabs = gtk::Box::new(Orientation::Horizontal, 4);
        sidebar_tabs.add_css_class("delima-editor-sidebar-tabs");
        let sidebar_docs_tab = Button::with_label("Documents");
        sidebar_docs_tab.add_css_class("delima-editor-sidebar-tab");
        sidebar_docs_tab.add_css_class("active");
        sidebar_docs_tab.set_hexpand(true);
        let sidebar_files_tab = Button::with_label("Files");
        sidebar_files_tab.add_css_class("delima-editor-sidebar-tab");
        sidebar_files_tab.set_hexpand(true);
        sidebar_tabs.append(&sidebar_docs_tab);
        sidebar_tabs.append(&sidebar_files_tab);

        let sidebar_list = gtk::Box::new(Orientation::Vertical, 2);
        sidebar_list.set_margin_top(6);
        sidebar_list.set_margin_bottom(6);
        sidebar_list.set_margin_start(6);
        sidebar_list.set_margin_end(6);

        let sidebar_scroller = ScrolledWindow::builder()
            .hexpand(false)
            .vexpand(true)
            .hscrollbar_policy(gtk::PolicyType::Automatic)
            .child(&sidebar_list)
            .build();

        sidebar_root.append(&sidebar_tabs);
        sidebar_root.append(&sidebar_scroller);

        // --- Tab strip ---
        let tab_strip_row = gtk::Box::new(Orientation::Horizontal, 0);
        tab_strip_row.add_css_class("delima-editor-tab-strip");

        let tab_strip_box = gtk::Box::new(Orientation::Horizontal, 2);
        let tab_scroller = ScrolledWindow::builder()
            .hexpand(true)
            .vexpand(false)
            .vscrollbar_policy(gtk::PolicyType::Never)
            .hscrollbar_policy(gtk::PolicyType::Automatic)
            .child(&tab_strip_box)
            .build();

        let add_tab_btn = Button::from_icon_name("list-add-symbolic");
        add_tab_btn.add_css_class("delima-editor-tab-add");
        add_tab_btn.set_tooltip_text(Some("New tab (Ctrl+N)"));

        tab_strip_row.append(&tab_scroller);
        tab_strip_row.append(&add_tab_btn);

        // --- Split editor panes ---
        let primary_pane = EditorPane::new(PaneSlot::Primary);
        let secondary_pane = EditorPane::new(PaneSlot::Secondary);
        primary_pane.set_focused_style(true);
        secondary_pane.root.set_visible(false);

        let split_paned = Paned::new(Orientation::Horizontal);
        split_paned.set_hexpand(true);
        split_paned.set_vexpand(true);
        split_paned.set_wide_handle(false);
        split_paned.set_start_child(Some(&primary_pane.root));
        split_paned.set_end_child(Some(&secondary_pane.root));
        split_paned.set_resize_start_child(true);
        split_paned.set_resize_end_child(true);
        split_paned.set_shrink_start_child(false);
        split_paned.set_shrink_end_child(false);

        let find_bar = FindBar::new();

        let status_bar = StatusBar::new(StatusCallbacks {
            on_language: {
                let slot = Rc::clone(&self_weak);
                Rc::new(move |lang_id| {
                    if let Some(ed) = slot.borrow().upgrade() {
                        ed.set_active_language(lang_id);
                    }
                })
            },
            on_toggle_eol: {
                let slot = Rc::clone(&self_weak);
                Rc::new(move || {
                    if let Some(ed) = slot.borrow().upgrade() {
                        ed.toggle_active_eol();
                    }
                })
            },
            on_indent: {
                let slot = Rc::clone(&self_weak);
                Rc::new(move |indent| {
                    if let Some(ed) = slot.borrow().upgrade() {
                        ed.set_active_indent(indent);
                    }
                })
            },
        });

        // --- External change banner ---
        let external_banner = gtk::Box::new(Orientation::Horizontal, 8);
        external_banner.add_css_class("delima-editor-findbar");
        external_banner.set_visible(false);
        let external_label = Label::new(Some("This file changed on disk."));
        external_label.set_halign(Align::Start);
        external_label.set_hexpand(true);
        let reload_btn = Button::with_label("Reload");
        let keep_btn = Button::with_label("Keep Mine");
        external_banner.append(&external_label);
        external_banner.append(&reload_btn);
        external_banner.append(&keep_btn);

        let editor_column = gtk::Box::new(Orientation::Vertical, 0);
        editor_column.set_hexpand(true);
        editor_column.set_vexpand(true);
        editor_column.append(&tab_strip_row);
        editor_column.append(&external_banner);
        editor_column.append(&split_paned);
        editor_column.append(find_bar.widget());

        let outer_paned = Paned::new(Orientation::Horizontal);
        outer_paned.set_hexpand(true);
        outer_paned.set_vexpand(true);
        outer_paned.set_position(230);
        outer_paned.set_start_child(Some(&sidebar_root));
        outer_paned.set_end_child(Some(&editor_column));
        outer_paned.set_resize_start_child(false);
        outer_paned.set_resize_end_child(true);
        outer_paned.set_shrink_start_child(true);
        outer_paned.set_shrink_end_child(false);

        let body = gtk::Box::new(Orientation::Vertical, 0);
        body.set_hexpand(true);
        body.set_vexpand(true);
        body.append(&outer_paned);
        body.append(status_bar.widget());
        window.content().append(&body);

        let this = Rc::new(Self {
            window,
            theme: theme.clone(),
            scheme_manager,
            scheme_dir,
            font_provider,
            docs: RefCell::new(Vec::new()),
            next_doc_id: Cell::new(1),
            untitled_counter: Cell::new(0),
            primary_pane,
            secondary_pane,
            split_paned,
            active_pane: Cell::new(PaneSlot::Primary),
            split_enabled: Cell::new(false),
            sidebar_root,
            sidebar_docs_tab,
            sidebar_files_tab,
            sidebar_list,
            sidebar_mode: Cell::new(SidebarMode::Documents),
            sidebar_visible: Cell::new(true),
            root_folder: RefCell::new(None),
            folder_tree: RefCell::new(None),
            show_hidden: Cell::new(false),
            tab_strip_box,
            external_banner,
            external_label,
            find_bar,
            status_bar,
            word_wrap: Cell::new(false),
            show_minimap: Cell::new(false),
            font_size: Cell::new(DEFAULT_FONT_SIZE),
            force_close: Cell::new(false),
            self_weak,
        });
        *this.self_weak.borrow_mut() = Rc::downgrade(&this);

        this.apply_font_size();
        this.apply_theme_scheme();
        this.wire_menu(&menu_btn);
        this.wire_controls(
            &sidebar_btn,
            &new_btn,
            &add_tab_btn,
            &open_btn,
            &folder_btn,
            &save_btn,
            &split_btn,
        );
        this.wire_pane_focus(&this.primary_pane);
        this.wire_pane_focus(&this.secondary_pane);
        this.wire_shortcuts(&sidebar_btn, &split_btn);
        this.wire_theme_watchers();
        this.wire_close_request();
        this.wire_external_banner(&reload_btn, &keep_btn);
        this.wire_window_active_check();
        this.new_untitled();
        this
    }

    /// Restores the previous session when launched without explicit file arguments.
    pub fn restore_session(self: &Rc<Self>) {
        let state = document::load_session(&document::session_path());
        self.set_sidebar_visible(state.sidebar_visible);
        self.word_wrap.set(state.word_wrap);
        let wrap_mode = if state.word_wrap {
            gtk::WrapMode::WordChar
        } else {
            gtk::WrapMode::None
        };
        self.primary_pane.view.set_wrap_mode(wrap_mode);
        self.secondary_pane.view.set_wrap_mode(wrap_mode);
        self.show_minimap.set(state.show_minimap);
        self.primary_pane.minimap.set_visible(state.show_minimap);
        self.secondary_pane.minimap.set_visible(state.show_minimap);
        self.font_size.set(state.font_size);
        self.apply_font_size();
        if let Some(root) = state.root_folder.clone().filter(|p| p.is_dir()) {
            self.set_root_folder(root);
        }
        let existing = state.existing_files();
        for path in &existing {
            self.open_path(path);
        }
        if !existing.is_empty() {
            let target_idx = state.active_index.min(existing.len() - 1);
            let target_id = self.docs.borrow().get(target_idx).map(|d| d.id);
            if let Some(id) = target_id {
                self.show_doc_in_active_pane(id);
            }
        }
    }

    fn save_current_session(&self) {
        let docs = self.docs.borrow();
        let open_files: Vec<PathBuf> = docs
            .iter()
            .filter_map(|d| d.meta.path.clone())
            .collect();
        let active_id = self.active_doc_id();
        let active_index = docs
            .iter()
            .filter(|d| d.meta.path.is_some())
            .position(|d| Some(d.id) == active_id)
            .unwrap_or(0);
        let state = SessionState {
            open_files,
            active_index,
            root_folder: self.root_folder.borrow().clone(),
            sidebar_visible: self.sidebar_visible.get(),
            word_wrap: self.word_wrap.get(),
            show_minimap: self.show_minimap.get(),
            font_size: self.font_size.get(),
        };
        let _ = document::save_session(&document::session_path(), &state);
    }

    fn wire_external_banner(self: &Rc<Self>, reload_btn: &Button, keep_btn: &Button) {
        {
            let weak = Rc::downgrade(self);
            reload_btn.connect_clicked(move |_| {
                if let Some(ed) = weak.upgrade() {
                    ed.reload_active_from_disk();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            keep_btn.connect_clicked(move |_| {
                if let Some(ed) = weak.upgrade()
                    && let Some(id) = ed.active_doc_id()
                {
                    if let Some(doc) = ed.docs.borrow_mut().iter_mut().find(|d| d.id == id) {
                        doc.external_change_dismissed = true;
                    }
                    ed.external_banner.set_visible(false);
                }
            });
        }
    }

    fn wire_window_active_check(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.window.window().connect_is_active_notify(move |win| {
            if win.is_active()
                && let Some(ed) = weak.upgrade()
            {
                ed.check_active_external_change();
            }
        });
    }

    fn check_active_external_change(&self) {
        let Some(id) = self.active_doc_id() else {
            self.external_banner.set_visible(false);
            return;
        };
        let (path, prev_fp, dismissed) = {
            let docs = self.docs.borrow();
            let Some(doc) = docs.iter().find(|d| d.id == id) else {
                self.external_banner.set_visible(false);
                return;
            };
            (
                doc.meta.path.clone(),
                doc.fingerprint.clone(),
                doc.external_change_dismissed,
            )
        };
        let Some(path) = path else {
            self.external_banner.set_visible(false);
            return;
        };
        let cur_fp = document::file_fingerprint(&path);
        if cur_fp.is_none() {
            if !dismissed {
                self.external_label
                    .set_label("This file was removed or renamed on disk.");
                self.external_banner.set_visible(true);
            }
        } else if cur_fp != prev_fp && !dismissed {
            self.external_label
                .set_label("This file changed on disk.");
            self.external_banner.set_visible(true);
        } else {
            self.external_banner.set_visible(false);
        }
    }

    fn reload_active_from_disk(self: &Rc<Self>) {
        let Some(id) = self.active_doc_id() else {
            return;
        };
        let Some(path) = self
            .docs
            .borrow()
            .iter()
            .find(|d| d.id == id)
            .and_then(|d| d.meta.path.clone())
        else {
            return;
        };
        let loaded = match document::load_file(&path) {
            Ok(loaded) => loaded,
            Err(error) => {
                self.show_error_dialog("Could not reload file", &error);
                return;
            }
        };
        let indent = document::detect_indent(&loaded.text);
        let fp = document::file_fingerprint(&path);
        let buffer = {
            let mut docs = self.docs.borrow_mut();
            let Some(doc) = docs.iter_mut().find(|d| d.id == id) else {
                return;
            };
            doc.meta.line_ending = loaded.line_ending;
            doc.meta.indent = indent;
            doc.meta.read_only = loaded.read_only;
            doc.meta.dirty = false;
            doc.had_bom = loaded.had_bom;
            doc.fingerprint = fp;
            doc.external_change_dismissed = false;
            doc.buffer.clone()
        };
        buffer.set_text(&loaded.text);
        buffer.set_modified(false);
        self.external_banner.set_visible(false);
        self.sync_status_bar();
        self.rebuild_tabs();
    }

    /// Presents the editor window.
    pub fn present(&self) {
        self.window.present();
    }

    /// Opens a file or directory path into the editor.
    pub fn open_path(self: &Rc<Self>, path: &Path) {
        if path.is_dir() {
            self.set_root_folder(path.to_path_buf());
            self.set_sidebar_mode(SidebarMode::Files);
            self.set_sidebar_visible(true);
            return;
        }
        // Focus existing tab if already open.
        if let Some(existing_id) = self
            .docs
            .borrow()
            .iter()
            .find(|doc| doc.meta.path.as_deref() == Some(path))
            .map(|doc| doc.id)
        {
            self.show_doc_in_active_pane(existing_id);
            return;
        }
        let loaded = match document::load_file(path) {
            Ok(loaded) => loaded,
            Err(error) => {
                self.show_error_dialog("Could not open file", &error);
                return;
            }
        };
        let lang_mgr = LanguageManager::default();
        let detected_lang = lang_mgr.guess_language(Some(path), None);
        let lang_id = detected_lang.as_ref().map(|l| l.id().to_string());

        let buffer = Buffer::new(None);
        buffer.set_language(detected_lang.as_ref());
        buffer.set_highlight_matching_brackets(true);
        buffer.set_text(&loaded.text);
        buffer.place_cursor(&buffer.start_iter());
        buffer.set_modified(false);
        self.apply_scheme_to_buffer(&buffer);

        let detected_indent = document::detect_indent(&loaded.text);
        let fingerprint = document::file_fingerprint(path);
        let title = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| path.display().to_string());
        let id = self.alloc_doc_id();
        let doc = OpenDoc {
            id,
            meta: DocumentMeta {
                path: Some(path.to_path_buf()),
                title,
                language_id: lang_id,
                line_ending: loaded.line_ending,
                indent: detected_indent,
                dirty: false,
                read_only: loaded.read_only,
            },
            had_bom: loaded.had_bom,
            fingerprint,
            external_change_dismissed: false,
            buffer: buffer.clone(),
        };
        self.wire_buffer(&buffer, id);

        // Replace single clean untitled tab when opening the first real file.
        let replace_untitled = {
            let docs = self.docs.borrow();
            docs.len() == 1 && docs[0].meta.path.is_none() && !docs[0].meta.dirty
        };
        if replace_untitled {
            self.docs.borrow_mut().clear();
        }
        self.docs.borrow_mut().push(doc);

        if self.root_folder.borrow().is_none()
            && let Some(parent) = path.parent()
        {
            self.set_root_folder(parent.to_path_buf());
        }
        self.show_doc_in_active_pane(id);
    }

    fn alloc_doc_id(&self) -> u64 {
        let id = self.next_doc_id.get();
        self.next_doc_id.set(id + 1);
        id
    }

    fn active_pane_ref(&self) -> &Rc<EditorPane> {
        match self.active_pane.get() {
            PaneSlot::Primary => &self.primary_pane,
            PaneSlot::Secondary => &self.secondary_pane,
        }
    }

    fn active_doc_id(&self) -> Option<u64> {
        self.active_pane_ref().doc_id.get()
    }

    fn new_untitled(self: &Rc<Self>) {
        let number = self.untitled_counter.get() + 1;
        self.untitled_counter.set(number);
        let id = self.alloc_doc_id();
        let buffer = Buffer::new(None);
        buffer.set_highlight_matching_brackets(true);
        self.apply_scheme_to_buffer(&buffer);
        self.wire_buffer(&buffer, id);
        self.docs.borrow_mut().push(OpenDoc {
            id,
            meta: DocumentMeta::untitled(number),
            had_bom: false,
            fingerprint: None,
            external_change_dismissed: false,
            buffer,
        });
        self.show_doc_in_active_pane(id);
    }

    fn show_doc_in_active_pane(self: &Rc<Self>, id: u64) {
        self.show_doc_in_pane(self.active_pane.get(), id);
    }

    fn show_doc_in_pane(self: &Rc<Self>, slot: PaneSlot, id: u64) {
        let (buffer, title, indent, read_only, path_label) = {
            let docs = self.docs.borrow();
            let Some(doc) = docs.iter().find(|d| d.id == id) else {
                return;
            };
            let path_label = doc
                .meta
                .path
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| doc.meta.title.clone());
            (
                doc.buffer.clone(),
                doc.meta.title.clone(),
                doc.meta.indent,
                doc.meta.read_only,
                path_label,
            )
        };

        let pane = match slot {
            PaneSlot::Primary => &self.primary_pane,
            PaneSlot::Secondary => &self.secondary_pane,
        };
        pane.doc_id.set(Some(id));
        pane.view.set_buffer(Some(&buffer));
        pane.view.set_editable(!read_only);
        pane.apply_indent(indent);
        pane.header_label.set_label(&path_label);
        if slot == self.active_pane.get() {
            self.find_bar.attach(&pane.view, &buffer);
            self.window.set_title(&format!("{title} — {APP_NAME}"));
            self.sync_status_bar();
            self.check_active_external_change();
        }
        self.rebuild_tabs();
        self.rebuild_sidebar();
    }

    fn wire_buffer(self: &Rc<Self>, buffer: &Buffer, doc_id: u64) {
        {
            let weak = Rc::downgrade(self);
            buffer.connect_modified_changed(move |buf| {
                let Some(ed) = weak.upgrade() else {
                    return;
                };
                let dirty = buf.is_modified();
                if let Some(doc) = ed.docs.borrow_mut().iter_mut().find(|d| d.id == doc_id) {
                    if doc.meta.dirty == dirty {
                        return;
                    }
                    doc.meta.dirty = dirty;
                }
                ed.rebuild_tabs();
                if ed.sidebar_mode.get() == SidebarMode::Documents {
                    ed.rebuild_sidebar();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            buffer.connect_cursor_position_notify(move |_| {
                let Some(ed) = weak.upgrade() else {
                    return;
                };
                if ed.active_doc_id() == Some(doc_id) {
                    ed.sync_status_bar();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            buffer.connect_has_selection_notify(move |_| {
                let Some(ed) = weak.upgrade() else {
                    return;
                };
                if ed.active_doc_id() == Some(doc_id) {
                    ed.sync_status_bar();
                }
            });
        }
    }

    fn sync_status_bar(&self) {
        let Some(id) = self.active_doc_id() else {
            return;
        };
        let (lang_id, eol, indent, has_bom, buffer) = {
            let docs = self.docs.borrow();
            let Some(doc) = docs.iter().find(|d| d.id == id) else {
                return;
            };
            (
                doc.meta.language_id.clone(),
                doc.meta.line_ending,
                doc.meta.indent,
                doc.had_bom,
                doc.buffer.clone(),
            )
        };
        let iter = buffer.iter_at_offset(buffer.cursor_position());
        let sel_len = buffer.selection_bounds().map(|(s, e)| {
            buffer.text(&s, &e, false).chars().count()
        });
        self.status_bar
            .set_cursor(iter.line(), iter.line_offset(), sel_len);
        let lang_name = lang_id.as_deref().and_then(|id| {
            LanguageManager::default()
                .language(id)
                .map(|l| l.name().to_string())
        });
        self.status_bar.set_language(lang_name.as_deref());
        self.status_bar.set_encoding(has_bom);
        self.status_bar.set_line_ending(eol);
        self.status_bar.set_indent(indent);
    }

    fn set_active_language(self: &Rc<Self>, lang_id: Option<String>) {
        let Some(id) = self.active_doc_id() else {
            return;
        };
        let buffer = {
            let mut docs = self.docs.borrow_mut();
            let Some(doc) = docs.iter_mut().find(|d| d.id == id) else {
                return;
            };
            doc.meta.language_id = lang_id.clone();
            doc.buffer.clone()
        };
        let lang = lang_id
            .as_deref()
            .and_then(|id| LanguageManager::default().language(id));
        buffer.set_language(lang.as_ref());
        self.sync_status_bar();
    }

    fn toggle_active_eol(self: &Rc<Self>) {
        let Some(id) = self.active_doc_id() else {
            return;
        };
        if let Some(doc) = self.docs.borrow_mut().iter_mut().find(|d| d.id == id) {
            doc.meta.line_ending = match doc.meta.line_ending {
                LineEnding::Lf => LineEnding::CrLf,
                LineEnding::CrLf => LineEnding::Lf,
            };
            doc.meta.dirty = true;
            doc.buffer.set_modified(true);
        }
        self.sync_status_bar();
        self.rebuild_tabs();
    }

    fn set_active_indent(&self, indent: IndentStyle) {
        let Some(id) = self.active_doc_id() else {
            return;
        };
        if let Some(doc) = self.docs.borrow_mut().iter_mut().find(|d| d.id == id) {
            doc.meta.indent = indent;
        }
        if self.primary_pane.doc_id.get() == Some(id) {
            self.primary_pane.apply_indent(indent);
        }
        if self.secondary_pane.doc_id.get() == Some(id) {
            self.secondary_pane.apply_indent(indent);
        }
        self.sync_status_bar();
    }

    fn save_active(self: &Rc<Self>, save_as: bool) {
        let Some(id) = self.active_doc_id() else {
            return;
        };
        self.save_doc(id, save_as, None);
    }

    fn save_doc(
        self: &Rc<Self>,
        id: u64,
        save_as: bool,
        after_save: Option<Rc<dyn Fn()>>,
    ) {
        let existing_path = self
            .docs
            .borrow()
            .iter()
            .find(|d| d.id == id)
            .and_then(|d| d.meta.path.clone());
        if let Some(path) = existing_path
            && !save_as
        {
            self.write_doc_to_path(id, &path);
            if let Some(cb) = after_save {
                cb();
            }
            return;
        }
        let picker = TupaiFilePicker::new(Some(self.window.window()), TupaiFilePickerMode::SaveFile);
        picker.set_title("Save File");
        if let Some(dir) = self.root_folder.borrow().clone() {
            picker.set_initial_folder(&dir);
        }
        if let Some(name) = self
            .docs
            .borrow()
            .iter()
            .find(|d| d.id == id)
            .map(|d| d.meta.title.clone())
        {
            picker.set_initial_name(&name);
        }
        let weak = Rc::downgrade(self);
        picker.connect_accept(move |paths| {
            let Some(ed) = weak.upgrade() else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            ed.write_doc_to_path(id, &path);
            if let Some(cb) = after_save.as_ref() {
                cb();
            }
        });
        picker.present();
    }

    fn write_doc_to_path(self: &Rc<Self>, id: u64, path: &Path) {
        let (text, eol, had_bom, buffer) = {
            let docs = self.docs.borrow();
            let Some(doc) = docs.iter().find(|d| d.id == id) else {
                return;
            };
            let start = doc.buffer.start_iter();
            let end = doc.buffer.end_iter();
            (
                doc.buffer.text(&start, &end, true).to_string(),
                doc.meta.line_ending,
                doc.had_bom,
                doc.buffer.clone(),
            )
        };
        if let Err(error) = document::save_file_atomic(path, &text, eol, had_bom) {
            self.show_error_dialog("Could not save file", &error);
            return;
        }
        let lang = LanguageManager::default().guess_language(Some(path), None);
        let lang_id = lang.as_ref().map(|l| l.id().to_string());
        let title = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| path.display().to_string());
        if let Some(doc) = self.docs.borrow_mut().iter_mut().find(|d| d.id == id) {
            doc.meta.path = Some(path.to_path_buf());
            doc.meta.title = title.clone();
            doc.meta.language_id = lang_id;
            doc.meta.dirty = false;
            doc.meta.read_only = false;
            doc.fingerprint = document::file_fingerprint(path);
            doc.external_change_dismissed = false;
        }
        self.external_banner.set_visible(false);
        buffer.set_language(lang.as_ref());
        buffer.set_modified(false);
        if self.active_doc_id() == Some(id) {
            self.window.set_title(&format!("{title} — {APP_NAME}"));
            self.sync_status_bar();
            self.check_active_external_change();
        }
        self.rebuild_tabs();
        self.rebuild_sidebar();
    }

    fn request_close_doc(self: &Rc<Self>, id: u64) {
        let (dirty, title) = {
            let docs = self.docs.borrow();
            let Some(doc) = docs.iter().find(|d| d.id == id) else {
                return;
            };
            (doc.meta.dirty, doc.meta.title.clone())
        };
        if !dirty {
            self.close_doc_now(id);
            return;
        }
        let dialog = TupaiDialog::new(Some(self.window.window()), "Unsaved Changes", 380, 170);
        let body = Label::new(Some(&format!(
            "“{title}” has unsaved changes. Save before closing?"
        )));
        body.set_wrap(true);
        body.set_xalign(0.0);
        body.set_margin_start(16);
        body.set_margin_end(16);
        body.set_margin_top(14);
        body.set_margin_bottom(14);
        dialog.content().append(&body);

        let cancel = Button::with_label("Cancel");
        let discard = Button::with_label("Discard");
        discard.add_css_class("destructive-action");
        let save = Button::with_label("Save");
        save.add_css_class("suggested-action");
        dialog.add_action(&cancel);
        dialog.add_action(&discard);
        dialog.add_action(&save);

        {
            let d = dialog.clone();
            cancel.connect_clicked(move |_| d.close());
        }
        {
            let d = dialog.clone();
            let weak = Rc::downgrade(self);
            discard.connect_clicked(move |_| {
                d.close();
                if let Some(ed) = weak.upgrade() {
                    ed.close_doc_now(id);
                }
            });
        }
        {
            let d = dialog.clone();
            let weak = Rc::downgrade(self);
            save.connect_clicked(move |_| {
                d.close();
                if let Some(ed) = weak.upgrade() {
                    let weak_after = Rc::downgrade(&ed);
                    ed.save_doc(
                        id,
                        false,
                        Some(Rc::new(move || {
                            if let Some(ed2) = weak_after.upgrade() {
                                ed2.close_doc_now(id);
                            }
                        })),
                    );
                }
            });
        }
        dialog.present();
    }

    fn close_doc_now(self: &Rc<Self>, id: u64) {
        let idx = self.docs.borrow().iter().position(|d| d.id == id);
        let Some(idx) = idx else {
            return;
        };
        self.docs.borrow_mut().remove(idx);

        if self.docs.borrow().is_empty() {
            self.new_untitled();
            return;
        }
        let fallback_id = {
            let docs = self.docs.borrow();
            docs[idx.min(docs.len() - 1)].id
        };
        if self.primary_pane.doc_id.get() == Some(id) {
            self.show_doc_in_pane(PaneSlot::Primary, fallback_id);
        }
        if self.secondary_pane.doc_id.get() == Some(id) {
            self.show_doc_in_pane(PaneSlot::Secondary, fallback_id);
        }
        self.rebuild_tabs();
        self.rebuild_sidebar();
    }

    fn cycle_tab(self: &Rc<Self>, forward: bool) {
        let ids: Vec<u64> = self.docs.borrow().iter().map(|d| d.id).collect();
        if ids.len() < 2 {
            return;
        }
        let cur = self
            .active_doc_id()
            .and_then(|id| ids.iter().position(|x| *x == id))
            .unwrap_or(0);
        let next = if forward {
            (cur + 1) % ids.len()
        } else {
            (cur + ids.len() - 1) % ids.len()
        };
        self.show_doc_in_active_pane(ids[next]);
    }

    fn toggle_split(self: &Rc<Self>) {
        let next = !self.split_enabled.get();
        self.split_enabled.set(next);
        self.secondary_pane.root.set_visible(next);
        self.primary_pane.set_header_visible(next);
        self.secondary_pane.set_header_visible(next);
        if next {
            let active = self.primary_pane.doc_id.get();
            let other = self
                .docs
                .borrow()
                .iter()
                .find(|d| Some(d.id) != active)
                .map(|d| d.id)
                .or(active);
            if let Some(id) = other {
                self.show_doc_in_pane(PaneSlot::Secondary, id);
            }
            let width = self.split_paned.width();
            if width > 100 {
                self.split_paned.set_position(width / 2);
            }
        } else {
            self.active_pane.set(PaneSlot::Primary);
            self.primary_pane.set_focused_style(true);
            self.secondary_pane.set_focused_style(false);
        }
    }

    fn set_sidebar_visible(&self, visible: bool) {
        self.sidebar_visible.set(visible);
        self.sidebar_root.set_visible(visible);
    }

    fn set_sidebar_mode(self: &Rc<Self>, mode: SidebarMode) {
        self.sidebar_mode.set(mode);
        if mode == SidebarMode::Documents {
            self.sidebar_docs_tab.add_css_class("active");
            self.sidebar_files_tab.remove_css_class("active");
        } else {
            self.sidebar_files_tab.add_css_class("active");
            self.sidebar_docs_tab.remove_css_class("active");
        }
        self.rebuild_sidebar();
    }

    fn set_root_folder(self: &Rc<Self>, path: PathBuf) {
        *self.root_folder.borrow_mut() = Some(path.clone());
        *self.folder_tree.borrow_mut() = Some(FolderTree::new(path, self.show_hidden.get()));
        self.rebuild_sidebar();
    }

    fn rebuild_tabs(self: &Rc<Self>) {
        while let Some(child) = self.tab_strip_box.first_child() {
            self.tab_strip_box.remove(&child);
        }
        let active_id = self.active_doc_id();
        let snapshot: Vec<(u64, String, bool)> = self
            .docs
            .borrow()
            .iter()
            .map(|d| (d.id, d.meta.title.clone(), d.meta.dirty))
            .collect();

        for (id, title, dirty) in snapshot {
            let tab = gtk::Box::new(Orientation::Horizontal, 4);
            tab.add_css_class("delima-editor-tab");
            if Some(id) == active_id {
                tab.add_css_class("active");
            }

            let label_btn = Button::new();
            label_btn.add_css_class("delima-editor-tab-title");
            let inner = gtk::Box::new(Orientation::Horizontal, 5);
            if dirty {
                let dot = Label::new(Some("•"));
                dot.add_css_class("delima-editor-tab-dirty");
                inner.append(&dot);
            }
            let lbl = Label::new(Some(&title));
            lbl.add_css_class("delima-editor-tab-label");
            inner.append(&lbl);
            label_btn.set_child(Some(&inner));

            {
                let weak = Rc::downgrade(self);
                label_btn.connect_clicked(move |_| {
                    if let Some(ed) = weak.upgrade() {
                        ed.show_doc_in_active_pane(id);
                    }
                });
            }

            let mid_click = GestureClick::builder().button(2).build();
            {
                let weak = Rc::downgrade(self);
                mid_click.connect_released(move |_, _, _, _| {
                    if let Some(ed) = weak.upgrade() {
                        ed.request_close_doc(id);
                    }
                });
            }
            tab.add_controller(mid_click);

            let close_btn = Button::from_icon_name("window-close-symbolic");
            close_btn.add_css_class("delima-editor-tab-close");
            close_btn.set_tooltip_text(Some("Close tab (Ctrl+W)"));
            {
                let weak = Rc::downgrade(self);
                close_btn.connect_clicked(move |_| {
                    if let Some(ed) = weak.upgrade() {
                        ed.request_close_doc(id);
                    }
                });
            }

            tab.append(&label_btn);
            tab.append(&close_btn);
            self.tab_strip_box.append(&tab);
        }
    }

    fn rebuild_sidebar(self: &Rc<Self>) {
        while let Some(child) = self.sidebar_list.first_child() {
            self.sidebar_list.remove(&child);
        }
        match self.sidebar_mode.get() {
            SidebarMode::Documents => {
                let active_id = self.active_doc_id();
                let snapshot: Vec<(u64, String, bool)> = self
                    .docs
                    .borrow()
                    .iter()
                    .map(|d| (d.id, d.meta.title.clone(), d.meta.dirty))
                    .collect();
                for (id, title, dirty) in snapshot {
                    let row = Button::new();
                    row.add_css_class("delima-editor-sidebar-row");
                    if Some(id) == active_id {
                        row.add_css_class("active");
                    }
                    let line = gtk::Box::new(Orientation::Horizontal, 6);
                    line.set_halign(Align::Start);
                    let icon = gtk::Image::from_icon_name("text-x-generic-symbolic");
                    let lbl = Label::new(Some(&if dirty {
                        format!("{title} •")
                    } else {
                        title
                    }));
                    lbl.set_ellipsize(gtk::pango::EllipsizeMode::End);
                    line.append(&icon);
                    line.append(&lbl);
                    row.set_child(Some(&line));
                    let weak = Rc::downgrade(self);
                    row.connect_clicked(move |_| {
                        if let Some(ed) = weak.upgrade() {
                            ed.show_doc_in_active_pane(id);
                        }
                    });
                    self.sidebar_list.append(&row);
                }
            }
            SidebarMode::Files => {
                let entries = {
                    let mut tree_slot = self.folder_tree.borrow_mut();
                    let Some(tree) = tree_slot.as_mut() else {
                        let hint = Label::new(Some("Open a folder to browse files."));
                        hint.add_css_class("tupai-caption");
                        hint.set_wrap(true);
                        hint.set_margin_top(8);
                        self.sidebar_list.append(&hint);
                        return;
                    };
                    tree.refresh();
                    tree.visible_entries()
                };
                self.render_tree_entries(&entries);
            }
        }
    }

    fn render_tree_entries(self: &Rc<Self>, entries: &[fs_tree::TreeEntry]) {
        let active_path = self.active_doc_id().and_then(|id| {
            self.docs
                .borrow()
                .iter()
                .find(|d| d.id == id)
                .and_then(|d| d.meta.path.clone())
        });

        for entry in entries {
            let row = Button::new();
            row.add_css_class("delima-editor-sidebar-row");
            if active_path.as_deref() == Some(entry.path.as_path()) {
                row.add_css_class("active");
            }
            let line = gtk::Box::new(Orientation::Horizontal, 6);
            line.set_halign(Align::Start);
            line.set_margin_start((entry.depth * 14) as i32);
            let icon_name = if entry.is_dir {
                if entry.expanded {
                    "folder-open-symbolic"
                } else {
                    "folder-symbolic"
                }
            } else {
                fs_tree::language_hint_for_path(&entry.path)
            };
            line.append(&gtk::Image::from_icon_name(icon_name));
            let lbl = Label::new(Some(&entry.name));
            lbl.set_ellipsize(gtk::pango::EllipsizeMode::End);
            line.append(&lbl);
            row.set_child(Some(&line));

            let path = entry.path.clone();
            let is_dir = entry.is_dir;
            let weak = Rc::downgrade(self);
            row.connect_clicked(move |_| {
                let Some(ed) = weak.upgrade() else {
                    return;
                };
                if is_dir {
                    if let Some(tree) = ed.folder_tree.borrow_mut().as_mut() {
                        let _ = tree.toggle_dir(&path);
                    }
                    ed.rebuild_sidebar();
                } else {
                    ed.open_path(&path);
                }
            });
            self.sidebar_list.append(&row);
        }
    }

    fn apply_font_size(&self) {
        let size = self.font_size.get().clamp(MIN_FONT_SIZE, MAX_FONT_SIZE);
        self.font_size.set(size);
        let css = format!(".delima-editor-view {{ font-size: {size}pt; }}");
        self.font_provider.load_from_string(&css);
    }

    fn apply_theme_scheme(&self) {
        let accent = self.theme.accent().to_hex();
        let palette = if self.theme.is_dark() {
            SchemePalette::dark_default(&accent)
        } else {
            SchemePalette::light_default(&accent)
        };
        let _ = scheme::write_style_scheme(&self.scheme_dir, &palette);
        self.scheme_manager.force_rescan();
        for doc in self.docs.borrow().iter() {
            self.apply_scheme_to_buffer(&doc.buffer);
        }
    }

    fn apply_scheme_to_buffer(&self, buffer: &Buffer) {
        let id = if self.theme.is_dark() {
            scheme::SCHEME_DARK_ID
        } else {
            scheme::SCHEME_LIGHT_ID
        };
        if let Some(style) = self.scheme_manager.scheme(id) {
            buffer.set_style_scheme(Some(&style));
        }
    }

    fn wire_menu(self: &Rc<Self>, menu_btn: &MenuButton) {
        let popover = Popover::new();
        let box_ = gtk::Box::new(Orientation::Vertical, 4);
        box_.set_margin_top(8);
        box_.set_margin_bottom(8);
        box_.set_margin_start(10);
        box_.set_margin_end(10);

        let wrap_chk = CheckButton::with_label("Word Wrap");
        wrap_chk.set_active(self.word_wrap.get());
        {
            let weak = Rc::downgrade(self);
            wrap_chk.connect_toggled(move |chk| {
                if let Some(ed) = weak.upgrade() {
                    let on = chk.is_active();
                    ed.word_wrap.set(on);
                    let mode = if on {
                        gtk::WrapMode::WordChar
                    } else {
                        gtk::WrapMode::None
                    };
                    ed.primary_pane.view.set_wrap_mode(mode);
                    ed.secondary_pane.view.set_wrap_mode(mode);
                }
            });
        }

        let minimap_chk = CheckButton::with_label("Show Minimap");
        minimap_chk.set_active(self.show_minimap.get());
        {
            let weak = Rc::downgrade(self);
            minimap_chk.connect_toggled(move |chk| {
                if let Some(ed) = weak.upgrade() {
                    let on = chk.is_active();
                    ed.show_minimap.set(on);
                    ed.primary_pane.minimap.set_visible(on);
                    ed.secondary_pane.minimap.set_visible(on);
                }
            });
        }

        let hidden_chk = CheckButton::with_label("Show Hidden Files");
        hidden_chk.set_active(self.show_hidden.get());
        {
            let weak = Rc::downgrade(self);
            hidden_chk.connect_toggled(move |chk| {
                if let Some(ed) = weak.upgrade() {
                    let show = chk.is_active();
                    ed.show_hidden.set(show);
                    if let Some(tree) = ed.folder_tree.borrow_mut().as_mut() {
                        tree.set_show_hidden(show);
                    }
                    if ed.sidebar_mode.get() == SidebarMode::Files {
                        ed.rebuild_sidebar();
                    }
                }
            });
        }

        let save_as_btn = Button::with_label("Save As…  (Ctrl+Shift+S)");
        save_as_btn.add_css_class("delima-editor-sidebar-row");
        {
            let weak = Rc::downgrade(self);
            let pop = popover.clone();
            save_as_btn.connect_clicked(move |_| {
                pop.popdown();
                if let Some(ed) = weak.upgrade() {
                    ed.save_active(true);
                }
            });
        }

        let zoom_row = gtk::Box::new(Orientation::Horizontal, 4);
        let zoom_out = Button::with_label("−");
        let zoom_reset = Button::with_label("100%");
        let zoom_in = Button::with_label("+");
        {
            let weak = Rc::downgrade(self);
            zoom_out.connect_clicked(move |_| {
                if let Some(ed) = weak.upgrade() {
                    ed.font_size.set(ed.font_size.get().saturating_sub(1));
                    ed.apply_font_size();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            zoom_reset.connect_clicked(move |_| {
                if let Some(ed) = weak.upgrade() {
                    ed.font_size.set(DEFAULT_FONT_SIZE);
                    ed.apply_font_size();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            zoom_in.connect_clicked(move |_| {
                if let Some(ed) = weak.upgrade() {
                    ed.font_size.set(ed.font_size.get().saturating_add(1));
                    ed.apply_font_size();
                }
            });
        }
        zoom_row.append(&Label::new(Some("Font size")));
        zoom_row.append(&zoom_out);
        zoom_row.append(&zoom_reset);
        zoom_row.append(&zoom_in);

        box_.append(&save_as_btn);
        box_.append(&wrap_chk);
        box_.append(&minimap_chk);
        box_.append(&hidden_chk);
        box_.append(&zoom_row);
        popover.set_child(Some(&box_));
        menu_btn.set_popover(Some(&popover));
    }

    #[allow(clippy::too_many_arguments)]
    fn wire_controls(
        self: &Rc<Self>,
        sidebar_btn: &ToggleButton,
        new_btn: &Button,
        add_tab_btn: &Button,
        open_btn: &Button,
        folder_btn: &Button,
        save_btn: &Button,
        split_btn: &ToggleButton,
    ) {
        {
            let weak = Rc::downgrade(self);
            sidebar_btn.connect_toggled(move |btn| {
                if let Some(ed) = weak.upgrade() {
                    ed.set_sidebar_visible(btn.is_active());
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.sidebar_docs_tab.connect_clicked(move |_| {
                if let Some(ed) = weak.upgrade() {
                    ed.set_sidebar_mode(SidebarMode::Documents);
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.sidebar_files_tab.connect_clicked(move |_| {
                if let Some(ed) = weak.upgrade() {
                    ed.set_sidebar_mode(SidebarMode::Files);
                }
            });
        }
        for btn in [new_btn, add_tab_btn] {
            let weak = Rc::downgrade(self);
            btn.connect_clicked(move |_| {
                if let Some(ed) = weak.upgrade() {
                    ed.new_untitled();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            open_btn.connect_clicked(move |_| {
                if let Some(ed) = weak.upgrade() {
                    ed.prompt_open_files();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            folder_btn.connect_clicked(move |_| {
                if let Some(ed) = weak.upgrade() {
                    ed.prompt_open_folder();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            save_btn.connect_clicked(move |_| {
                if let Some(ed) = weak.upgrade() {
                    ed.save_active(false);
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            split_btn.connect_toggled(move |btn| {
                if let Some(ed) = weak.upgrade()
                    && ed.split_enabled.get() != btn.is_active()
                {
                    ed.toggle_split();
                }
            });
        }
    }

    fn wire_pane_focus(self: &Rc<Self>, pane: &Rc<EditorPane>) {
        let focus = gtk::EventControllerFocus::new();
        let slot = pane.slot;
        let weak = Rc::downgrade(self);
        focus.connect_enter(move |_| {
            let Some(ed) = weak.upgrade() else {
                return;
            };
            if ed.active_pane.get() == slot {
                return;
            }
            ed.active_pane.set(slot);
            ed.primary_pane.set_focused_style(slot == PaneSlot::Primary);
            ed.secondary_pane
                .set_focused_style(slot == PaneSlot::Secondary);
            if let Some(id) = ed.active_doc_id()
                && let Some(buf) = ed
                    .docs
                    .borrow()
                    .iter()
                    .find(|d| d.id == id)
                    .map(|d| d.buffer.clone())
            {
                ed.find_bar.attach(&ed.active_pane_ref().view, &buf);
                ed.sync_status_bar();
                ed.rebuild_tabs();
            }
        });
        pane.view.add_controller(focus);
    }

    fn wire_shortcuts(self: &Rc<Self>, sidebar_btn: &ToggleButton, split_btn: &ToggleButton) {
        let ctrl = EventControllerKey::new();
        ctrl.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        let sidebar_btn = sidebar_btn.clone();
        let split_btn = split_btn.clone();
        ctrl.connect_key_pressed(move |_, key, _, mods| {
            let Some(ed) = weak.upgrade() else {
                return gtk::glib::Propagation::Proceed;
            };
            let has_ctrl = mods.contains(gtk::gdk::ModifierType::CONTROL_MASK);
            let has_shift = mods.contains(gtk::gdk::ModifierType::SHIFT_MASK);

            if key == gtk::gdk::Key::F7 {
                let next = !ed.sidebar_visible.get();
                sidebar_btn.set_active(next);
                return gtk::glib::Propagation::Stop;
            }
            if key == gtk::gdk::Key::Escape && ed.find_bar.is_visible() {
                ed.find_bar.hide();
                return gtk::glib::Propagation::Stop;
            }
            if !has_ctrl {
                return gtk::glib::Propagation::Proceed;
            }
            match key {
                gtk::gdk::Key::n | gtk::gdk::Key::N | gtk::gdk::Key::t | gtk::gdk::Key::T => {
                    ed.new_untitled();
                    gtk::glib::Propagation::Stop
                }
                gtk::gdk::Key::o | gtk::gdk::Key::O => {
                    ed.prompt_open_files();
                    gtk::glib::Propagation::Stop
                }
                gtk::gdk::Key::s | gtk::gdk::Key::S => {
                    ed.save_active(has_shift);
                    gtk::glib::Propagation::Stop
                }
                gtk::gdk::Key::w | gtk::gdk::Key::W => {
                    if let Some(id) = ed.active_doc_id() {
                        ed.request_close_doc(id);
                    }
                    gtk::glib::Propagation::Stop
                }
                gtk::gdk::Key::f | gtk::gdk::Key::F => {
                    ed.find_bar.show(false);
                    gtk::glib::Propagation::Stop
                }
                gtk::gdk::Key::h | gtk::gdk::Key::H => {
                    ed.find_bar.show(true);
                    gtk::glib::Propagation::Stop
                }
                gtk::gdk::Key::backslash => {
                    let next = !ed.split_enabled.get();
                    split_btn.set_active(next);
                    gtk::glib::Propagation::Stop
                }
                gtk::gdk::Key::Tab => {
                    ed.cycle_tab(!has_shift);
                    gtk::glib::Propagation::Stop
                }
                gtk::gdk::Key::ISO_Left_Tab => {
                    ed.cycle_tab(false);
                    gtk::glib::Propagation::Stop
                }
                gtk::gdk::Key::plus | gtk::gdk::Key::equal => {
                    ed.font_size.set(ed.font_size.get().saturating_add(1));
                    ed.apply_font_size();
                    gtk::glib::Propagation::Stop
                }
                gtk::gdk::Key::minus => {
                    ed.font_size.set(ed.font_size.get().saturating_sub(1));
                    ed.apply_font_size();
                    gtk::glib::Propagation::Stop
                }
                gtk::gdk::Key::_0 => {
                    ed.font_size.set(DEFAULT_FONT_SIZE);
                    ed.apply_font_size();
                    gtk::glib::Propagation::Stop
                }
                _ => gtk::glib::Propagation::Proceed,
            }
        });
        self.window.window().add_controller(ctrl);
    }

    fn wire_theme_watchers(self: &Rc<Self>) {
        {
            let weak = Rc::downgrade(self);
            self.theme.connect_changed(move |_| {
                if let Some(ed) = weak.upgrade() {
                    ed.apply_theme_scheme();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.theme.connect_appearance_changed(move || {
                if let Some(ed) = weak.upgrade() {
                    ed.apply_theme_scheme();
                }
            });
        }
    }

    fn wire_close_request(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.window.window().connect_close_request(move |win| {
            let Some(ed) = weak.upgrade() else {
                return gtk::glib::Propagation::Proceed;
            };
            if ed.force_close.get() {
                ed.save_current_session();
                return gtk::glib::Propagation::Proceed;
            }
            let dirty_count = ed.docs.borrow().iter().filter(|d| d.meta.dirty).count();
            if dirty_count == 0 {
                ed.save_current_session();
                return gtk::glib::Propagation::Proceed;
            }
            let dialog = TupaiDialog::new(Some(win), "Unsaved Changes", 380, 170);
            let msg = if dirty_count == 1 {
                "1 open document has unsaved changes. Quit anyway?".to_string()
            } else {
                format!("{dirty_count} open documents have unsaved changes. Quit anyway?")
            };
            let body = Label::new(Some(&msg));
            body.set_wrap(true);
            body.set_margin_start(16);
            body.set_margin_end(16);
            body.set_margin_top(14);
            body.set_margin_bottom(14);
            dialog.content().append(&body);

            let cancel = Button::with_label("Cancel");
            let quit = Button::with_label("Discard & Quit");
            quit.add_css_class("destructive-action");
            dialog.add_action(&cancel);
            dialog.add_action(&quit);
            {
                let d = dialog.clone();
                cancel.connect_clicked(move |_| d.close());
            }
            {
                let d = dialog.clone();
                let weak_ed = Rc::downgrade(&ed);
                quit.connect_clicked(move |_| {
                    d.close();
                    if let Some(ed2) = weak_ed.upgrade() {
                        ed2.force_close.set(true);
                        ed2.window.window().close();
                    }
                });
            }
            dialog.present();
            gtk::glib::Propagation::Stop
        });
    }

    fn prompt_open_files(self: &Rc<Self>) {
        let picker = TupaiFilePicker::new(Some(self.window.window()), TupaiFilePickerMode::OpenFiles);
        picker.set_title("Open Files");
        picker.set_select_multiple(true);
        if let Some(dir) = self.root_folder.borrow().clone() {
            picker.set_initial_folder(&dir);
        }
        let weak = Rc::downgrade(self);
        picker.connect_accept(move |paths| {
            if let Some(ed) = weak.upgrade() {
                for path in paths {
                    ed.open_path(&path);
                }
            }
        });
        picker.present();
    }

    fn prompt_open_folder(self: &Rc<Self>) {
        let picker =
            TupaiFilePicker::new(Some(self.window.window()), TupaiFilePickerMode::OpenFolders);
        picker.set_title("Open Folder");
        if let Some(dir) = self.root_folder.borrow().clone() {
            picker.set_initial_folder(&dir);
        }
        let weak = Rc::downgrade(self);
        picker.connect_accept(move |paths| {
            if let Some(ed) = weak.upgrade()
                && let Some(dir) = paths.into_iter().next()
            {
                ed.set_root_folder(dir);
                ed.set_sidebar_mode(SidebarMode::Files);
                ed.set_sidebar_visible(true);
            }
        });
        picker.present();
    }

    fn show_error_dialog(&self, title: &str, message: &str) {
        let dialog = TupaiDialog::new(Some(self.window.window()), title, 400, 170);
        let body = Label::new(Some(message));
        body.set_wrap(true);
        body.set_selectable(true);
        body.set_margin_start(16);
        body.set_margin_end(16);
        body.set_margin_top(14);
        body.set_margin_bottom(14);
        dialog.content().append(&body);
        let ok = Button::with_label("OK");
        let d = dialog.clone();
        ok.connect_clicked(move |_| d.close());
        dialog.add_action(&ok);
        dialog.present();
    }
}

fn install_static_css() {
    thread_local! {
        static INSTALLED: Cell<bool> = const { Cell::new(false) };
    }
    INSTALLED.with(|done| {
        if done.replace(true) {
            return;
        }
        let provider = CssProvider::new();
        provider.load_from_string(EDITOR_CSS);
        if let Some(display) = gtk::gdk::Display::default() {
            gtk::style_context_add_provider_for_display(
                &display,
                &provider,
                gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
            );
        }
    });
}
