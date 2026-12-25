//! Tupai GTK4 interface for `delima-reader`.
//!
//! The window hosts an empty state with recent documents, a compact header
//! toolbar, a slim annotation/export bar (Select / Highlight / Pen / Export PDF),
//! a toggleable page/info sidebar, a continuous vertical PDF viewport (like
//! Okular) with lazy visible-page rendering, word-level text selection, and a
//! lightweight text view for `.txt`/`.md` files.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::time::Duration;

use gtk::cairo;
use gtk::gdk;
use gtk::gdk_pixbuf::prelude::*;
use gtk::gdk_pixbuf::{Pixbuf, PixbufRotation};
use gtk::gio;
use gtk::glib;
use gtk::prelude::*;
use gtk::{
    Align, Box as GtkBox, Button, CssProvider, DrawingArea, Entry, GestureDrag, Image, Label,
    ListBox, ListBoxRow, Orientation, PolicyType, Revealer, RevealerTransitionType, ScrolledWindow,
    SearchEntry, SelectionMode, Spinner, Stack, StackTransitionType, TextView,
};
use tupai::{
    ThemeManager, TupaiCard, TupaiDialog, TupaiFileFilter, TupaiFilePicker, TupaiFilePickerMode,
    TupaiSidebar, TupaiWindow, style,
};

use crate::annotate::{
    self, AnnotationStore, AnnotationStroke, DEFAULT_HIGHLIGHT_WIDTH_NORM, DEFAULT_PEN_WIDTH_NORM,
    HIGHLIGHT_ALPHA, HIGHLIGHT_COLORS, PEN_COLORS, StrokeKind, ToolMode,
};
use crate::backend::{
    self, GenerationToken, PageCache, PageGeometry, PageKey, PdfInfo, Tools, WordBox,
    missing_tool_message,
};
use crate::state::{self, FitMode, ReaderSettings};
use crate::{APP_NAME, DocumentKind, document_kind, is_pdf_path};

/// Bundled Reader stylesheet using Tupai `@cr_*` tokens.
pub const APP_CSS: &str = include_str!("style.css");

/// Space reserved around the page stack inside the scrolled viewport, in CSS px.
const PAGE_MARGIN: f64 = 24.0;
/// Vertical gap between stacked pages in continuous reading mode, in CSS px.
const PAGE_GAP: i32 = 16;
/// Number of rendered pages kept in the in-memory LRU cache.
const PAGE_CACHE_CAPACITY: usize = 32;
/// Poll interval while background Poppler/qpdf jobs are in flight.
const JOB_POLL_MS: u64 = 16;
/// Number of off-screen pages to prefetch above and below the viewport.
const PREFETCH_PAGES: usize = 1;

thread_local! {
    static STYLE_INSTALLED: Cell<bool> = const { Cell::new(false) };
}

/// Installs the Reader stylesheet above Tupai's provider priority.
pub fn install_style() {
    STYLE_INSTALLED.with(|installed| {
        if installed.get() {
            return;
        }
        let Some(display) = gdk::Display::default() else {
            return;
        };
        let provider = CssProvider::new();
        provider.load_from_string(APP_CSS);
        gtk::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk::STYLE_PROVIDER_PRIORITY_USER + 12,
        );
        installed.set(true);
    });
}

#[derive(Clone)]
enum Document {
    Pdf {
        path: PathBuf,
        file_name: String,
        info: PdfInfo,
        geometries: Vec<PageGeometry>,
    },
    Text {
        path: PathBuf,
        file_name: String,
        size: u64,
        lines: usize,
    },
}

impl Document {
    fn path(&self) -> &Path {
        match self {
            Self::Pdf { path, .. } | Self::Text { path, .. } => path,
        }
    }

    fn page_count(&self) -> u32 {
        match self {
            Self::Pdf { info, .. } => info.pages,
            Self::Text { .. } => 1,
        }
    }

    fn is_pdf(&self) -> bool {
        matches!(self, Self::Pdf { .. })
    }
}

#[derive(Clone, Copy, Debug)]
struct TextSelection {
    page: u32,
    start: (f64, f64),
    end: (f64, f64),
}

struct PageSlot {
    page: u32,
    width_pt: f64,
    height_pt: f64,
    base_rotation: i32,
    drawing: DrawingArea,
    surface: Rc<RefCell<Option<cairo::ImageSurface>>>,
    rendered_key: Cell<Option<PageKey>>,
    rendered_rotation: Cell<u16>,
    words: Rc<RefCell<Option<Vec<WordBox>>>>,
    words_requested: Cell<bool>,
    layout_y: Cell<f64>,
    layout_h: Cell<f64>,
}

enum JobResult {
    Page {
        token: u64,
        page: u32,
        dpi: u32,
        rotation: u16,
        result: Result<Vec<u8>, String>,
    },
    TextIndex {
        token: u64,
        result: Result<Vec<String>, String>,
    },
    PageText {
        token: u64,
        page: u32,
        result: Result<String, String>,
    },
    PageWords {
        token: u64,
        page: u32,
        result: Result<Vec<WordBox>, String>,
    },
    ExportPdf {
        token: u64,
        output: PathBuf,
        result: Result<(), String>,
    },
}

/// The Reader window and all widgets it drives.
pub struct ReaderWindow {
    window: TupaiWindow,
    tools: Tools,
    stack: Stack,

    // Empty state
    empty_title: Label,
    empty_subtitle: Label,
    recent_box: GtkBox,

    // Header controls
    open_button: Button,
    sidebar_button: Button,
    prev_button: Button,
    next_button: Button,
    page_entry: Entry,
    page_total_label: Label,
    zoom_out_button: Button,
    zoom_in_button: Button,
    zoom_label: Button,
    fit_width_button: Button,
    fit_page_button: Button,
    rotate_button: Button,
    find_button: Button,
    copy_button: Button,

    // Annotation & export bar
    annotate_bar: GtkBox,
    select_tool_button: Button,
    highlight_tool_button: Button,
    pen_tool_button: Button,
    swatch_buttons: Vec<Button>,
    undo_button: Button,
    clear_page_button: Button,
    annotation_count_label: Label,
    export_button: Button,

    // Search bar
    search_revealer: Revealer,
    search_entry: SearchEntry,
    search_status: Label,
    search_prev_button: Button,
    search_next_button: Button,
    search_close_button: Button,

    // Sidebar
    sidebar: TupaiSidebar,
    sidebar_visible: Cell<bool>,
    info_title: Label,
    info_author: Label,
    info_pages: Label,
    info_size: Label,
    info_version: Label,
    info_file: Label,
    page_list: ListBox,
    page_rows: RefCell<Vec<ListBoxRow>>,
    sidebar_copy_button: Button,
    rendered_page_list_token: Cell<u64>,

    // Continuous PDF viewport
    scrolled: ScrolledWindow,
    pages_box: GtkBox,
    page_slots: RefCell<Vec<Rc<PageSlot>>>,
    status_label: Label,
    loading_spinner: Spinner,

    // Text fallback
    text_view: TextView,

    // Document and view state
    document: RefCell<Option<Document>>,
    generation: GenerationToken,
    page: Cell<u32>,
    zoom: Cell<f64>,
    fit_mode: Cell<FitMode>,
    rotation: Cell<u16>,
    last_viewport: Cell<(f64, f64)>,
    reflowing: Cell<bool>,
    syncing_scroll: Cell<bool>,
    page_cache: RefCell<PageCache>,
    in_flight: RefCell<HashSet<PageKey>>,

    // Selection & annotation state
    tool_mode: Cell<ToolMode>,
    highlight_color_idx: Cell<usize>,
    pen_color_idx: Cell<usize>,
    annotations: Rc<RefCell<AnnotationStore>>,
    active_stroke: Rc<RefCell<Option<AnnotationStroke>>>,
    selection: Rc<RefCell<Option<TextSelection>>>,
    drag_start_px: Cell<(f64, f64)>,

    // Search state
    page_texts: RefCell<Option<Vec<String>>>,
    text_index_error: RefCell<Option<String>>,
    search_pages: RefCell<Vec<u32>>,
    search_current_index: Cell<usize>,

    // Background jobs
    job_tx: Sender<JobResult>,
    job_rx: RefCell<Receiver<JobResult>>,
    pending_jobs: Cell<usize>,
    poll_source: RefCell<Option<glib::SourceId>>,

    // Persistence
    recent: RefCell<Vec<PathBuf>>,
    settings: RefCell<ReaderSettings>,
    recent_file: PathBuf,
    settings_file: PathBuf,
}

impl ReaderWindow {
    /// Builds the window, using the standard XDG recent/settings files.
    pub fn new(
        application: &gtk::Application,
        theme: &ThemeManager,
        initial: Option<&Path>,
    ) -> Rc<Self> {
        Self::new_with_paths(
            application,
            theme,
            initial,
            state::recent_path(),
            state::settings_path(),
        )
    }

    /// Builds the window with explicit recent/settings files.
    ///
    /// Tests use this to keep the user's real state and config untouched.
    pub fn new_with_paths(
        application: &gtk::Application,
        _theme: &ThemeManager,
        initial: Option<&Path>,
        recent_file: PathBuf,
        settings_file: PathBuf,
    ) -> Rc<Self> {
        install_style();
        let window = TupaiWindow::new(application, APP_NAME);
        window.window().set_default_size(1120, 740);
        window.window().set_size_request(780, 520);
        window.window().add_css_class("reader-window");
        window.set_header_title_visible(false);
        window.content().set_spacing(0);

        let tools = Tools::detect();

        // --- Header controls -------------------------------------------------
        let open_button = header_icon_button("document-open-symbolic", "Open document (Ctrl+O)");
        let sidebar_button = header_icon_button("sidebar-show-symbolic", "Toggle sidebar");
        let prev_button =
            header_icon_button("go-previous-symbolic", "Previous page (Page Up / Left)");
        let page_entry = Entry::builder()
            .width_chars(4)
            .max_width_chars(5)
            .xalign(0.5)
            .text("0")
            .build();
        page_entry.add_css_class("reader-page-entry");
        page_entry.set_tooltip_text(Some("Page number — press Enter to jump"));
        page_entry.update_property(&[gtk::accessible::Property::Label("Page number")]);
        let page_total_label = Label::new(Some("/ 0"));
        page_total_label.add_css_class("reader-page-total");
        page_total_label.set_valign(Align::Center);
        let next_button = header_icon_button("go-next-symbolic", "Next page (Page Down / Right)");

        let zoom_out_button = header_icon_button("zoom-out-symbolic", "Zoom out (Ctrl+-)");
        let zoom_label = header_text_button("100%", "Reset zoom to 100% (Ctrl+0)");
        zoom_label.add_css_class("reader-zoom-label");
        let zoom_in_button = header_icon_button("zoom-in-symbolic", "Zoom in (Ctrl++)");
        let fit_width_button = header_text_button("Fit Width", "Fit the page width to the window");
        let fit_page_button = header_text_button("Fit Page", "Fit the whole page in the window");
        let rotate_button =
            header_icon_button("object-rotate-right-symbolic", "Rotate 90° clockwise");
        let find_button = header_icon_button("edit-find-symbolic", "Find in document (Ctrl+F)");
        let copy_button =
            header_icon_button("edit-copy-symbolic", "Copy selected or page text (Ctrl+C)");

        let start_group = GtkBox::new(Orientation::Horizontal, 4);
        start_group.set_valign(Align::Center);
        start_group.append(&open_button);
        start_group.append(&sidebar_button);
        start_group.append(&toolbar_separator());
        start_group.append(&prev_button);
        start_group.append(&page_entry);
        start_group.append(&page_total_label);
        start_group.append(&next_button);
        start_group.append(&toolbar_separator());
        start_group.append(&zoom_out_button);
        start_group.append(&zoom_label);
        start_group.append(&zoom_in_button);
        start_group.append(&fit_width_button);
        start_group.append(&fit_page_button);
        start_group.append(&toolbar_separator());
        start_group.append(&rotate_button);
        start_group.append(&find_button);
        start_group.append(&copy_button);
        window.header().pack_start(&start_group);

        // --- Empty state -----------------------------------------------------
        let empty_page = GtkBox::new(Orientation::Vertical, 0);
        empty_page.add_css_class("tupai-surface");
        empty_page.add_css_class("reader-empty-page");
        empty_page.set_vexpand(true);
        empty_page.set_hexpand(true);
        let empty_center = GtkBox::new(Orientation::Vertical, 0);
        empty_center.set_halign(Align::Center);
        empty_center.set_valign(Align::Center);
        empty_center.set_vexpand(true);
        empty_center.set_hexpand(true);
        empty_center.set_margin_top(24);
        empty_center.set_margin_bottom(24);
        empty_center.set_margin_start(24);
        empty_center.set_margin_end(24);

        let empty_card = TupaiCard::new();
        empty_card.widget().set_size_request(560, -1);
        let empty_icon = Image::from_icon_name("application-pdf-symbolic");
        empty_icon.set_pixel_size(64);
        empty_icon.set_halign(Align::Center);
        empty_icon.add_css_class("reader-empty-icon");
        empty_card.add(&empty_icon);
        let empty_title = Label::new(Some("Open a Document"));
        empty_title.add_css_class("reader-empty-title");
        empty_title.set_halign(Align::Center);
        empty_card.add(&empty_title);
        let empty_subtitle =
            Label::new(Some("Choose a PDF, plain-text or Markdown file to start reading."));
        empty_subtitle.add_css_class("reader-empty-subtitle");
        empty_subtitle.set_wrap(true);
        empty_subtitle.set_justify(gtk::Justification::Center);
        empty_subtitle.set_halign(Align::Center);
        empty_card.add(&empty_subtitle);
        let empty_open_button = Button::with_label("Open Document…");
        empty_open_button.add_css_class(style::PRIMARY);
        empty_open_button.set_halign(Align::Center);
        empty_card.add(&empty_open_button);
        let recent_heading = Label::new(Some("Recent Files"));
        recent_heading.add_css_class("tupai-h2");
        recent_heading.set_halign(Align::Start);
        empty_card.add(&recent_heading);
        let recent_box = GtkBox::new(Orientation::Vertical, 2);
        recent_box.set_hexpand(true);
        recent_box.set_halign(Align::Fill);
        let recent_scroller = ScrolledWindow::builder()
            .hscrollbar_policy(PolicyType::Never)
            .vscrollbar_policy(PolicyType::Automatic)
            .propagate_natural_height(true)
            .max_content_height(208)
            .build();
        recent_scroller.set_child(Some(&recent_box));
        empty_card.add(&recent_scroller);
        let supported = Label::new(Some("Supports PDF, TXT and Markdown files."));
        supported.add_css_class("tupai-caption");
        supported.set_halign(Align::Center);
        empty_card.add(&supported);
        empty_center.append(empty_card.widget());
        empty_page.append(&empty_center);

        // --- Search bar ------------------------------------------------------
        let search_revealer = Revealer::new();
        search_revealer.set_transition_type(RevealerTransitionType::SlideDown);
        search_revealer.set_reveal_child(false);
        let search_bar = GtkBox::new(Orientation::Horizontal, 6);
        search_bar.add_css_class("reader-search-bar");
        let search_entry = SearchEntry::builder()
            .placeholder_text("Find in document…")
            .width_chars(24)
            .max_width_chars(36)
            .hexpand(true)
            .build();
        search_entry.set_search_delay(0);
        let search_status = Label::new(Some(""));
        search_status.add_css_class("reader-search-status");
        search_status.set_valign(Align::Center);
        search_status.set_ellipsize(gtk::pango::EllipsizeMode::End);
        search_status.set_max_width_chars(28);
        let search_prev_button = header_icon_button("go-up-symbolic", "Previous match");
        let search_next_button = header_icon_button("go-down-symbolic", "Next match");
        let search_close_button = header_icon_button("window-close-symbolic", "Close search");
        search_bar.append(&search_entry);
        search_bar.append(&search_status);
        search_bar.append(&search_prev_button);
        search_bar.append(&search_next_button);
        search_bar.append(&search_close_button);
        search_revealer.set_child(Some(&search_bar));

        // --- Annotation & Export toolbar -------------------------------------
        let annotate_bar = GtkBox::new(Orientation::Horizontal, 6);
        annotate_bar.add_css_class("reader-annotate-bar");
        let select_tool_button = tool_button("Select", "Select text (drag, then Ctrl+C)");
        let highlight_tool_button = tool_button("Highlight", "Highlighter tool (stabilo)");
        let pen_tool_button = tool_button("Pen", "Freehand pen tool (pulpen)");
        annotate_bar.append(&select_tool_button);
        annotate_bar.append(&highlight_tool_button);
        annotate_bar.append(&pen_tool_button);
        annotate_bar.append(&toolbar_separator());

        let mut swatch_buttons = Vec::with_capacity(4);
        for idx in 0..4 {
            let btn = Button::new();
            btn.add_css_class("reader-swatch");
            btn.add_css_class(style::FLAT);
            btn.set_valign(Align::Center);
            let dot = DrawingArea::new();
            dot.set_content_width(14);
            dot.set_content_height(14);
            btn.set_child(Some(&dot));
            annotate_bar.append(&btn);
            swatch_buttons.push(btn);
            let _ = idx;
        }

        annotate_bar.append(&toolbar_separator());
        let undo_button = header_icon_button("edit-undo-symbolic", "Undo last mark (Ctrl+Z)");
        let clear_page_button =
            header_icon_button("edit-clear-symbolic", "Clear marks on current page");
        annotate_bar.append(&undo_button);
        annotate_bar.append(&clear_page_button);

        let spacer = GtkBox::new(Orientation::Horizontal, 0);
        spacer.set_hexpand(true);
        annotate_bar.append(&spacer);

        let annotation_count_label = Label::new(Some(""));
        annotation_count_label.add_css_class("reader-annotation-count");
        annotation_count_label.set_valign(Align::Center);
        annotate_bar.append(&annotation_count_label);

        let export_button = Button::with_label("Export PDF…");
        export_button.add_css_class(style::SECONDARY);
        export_button.add_css_class("reader-tool-button");
        export_button.set_valign(Align::Center);
        export_button.set_tooltip_text(Some(
            "Export a new PDF copy with your highlights and pen marks (Ctrl+E)",
        ));
        annotate_bar.append(&export_button);

        // --- Continuous PDF viewport -----------------------------------------
        let scrolled = ScrolledWindow::new();
        scrolled.add_css_class("reader-scroll");
        scrolled.set_policy(PolicyType::Automatic, PolicyType::Automatic);
        scrolled.set_vexpand(true);
        scrolled.set_hexpand(true);
        scrolled.set_overlay_scrolling(true);

        let page_center = GtkBox::new(Orientation::Vertical, 0);
        page_center.add_css_class("reader-page-wrap");
        page_center.set_halign(Align::Fill);
        page_center.set_valign(Align::Start);
        page_center.set_hexpand(true);
        page_center.set_margin_top(PAGE_MARGIN as i32);
        page_center.set_margin_bottom(PAGE_MARGIN as i32);
        page_center.set_margin_start(PAGE_MARGIN as i32);
        page_center.set_margin_end(PAGE_MARGIN as i32);

        let pages_box = GtkBox::new(Orientation::Vertical, PAGE_GAP);
        pages_box.add_css_class("reader-pages-stack");
        pages_box.set_halign(Align::Center);
        pages_box.set_valign(Align::Start);
        pages_box.set_hexpand(false);
        page_center.append(&pages_box);
        scrolled.set_child(Some(&page_center));

        let status_bar = GtkBox::new(Orientation::Horizontal, 8);
        status_bar.add_css_class("reader-status");
        let loading_spinner = Spinner::new();
        loading_spinner.set_visible(false);
        loading_spinner.set_valign(Align::Center);
        loading_spinner.set_size_request(14, 14);
        let status_label = Label::new(Some("Open a document to start reading"));
        status_label.add_css_class("reader-status-label");
        status_label.set_xalign(0.0);
        status_label.set_hexpand(true);
        status_label.set_ellipsize(gtk::pango::EllipsizeMode::End);
        status_bar.append(&loading_spinner);
        status_bar.append(&status_label);

        let viewer_page = GtkBox::new(Orientation::Vertical, 0);
        viewer_page.add_css_class("tupai-surface");
        viewer_page.set_vexpand(true);
        viewer_page.set_hexpand(true);
        viewer_page.append(&search_revealer);
        viewer_page.append(&annotate_bar);
        viewer_page.append(&scrolled);
        viewer_page.append(&status_bar);

        // --- Lightweight text view -------------------------------------------
        let text_page = GtkBox::new(Orientation::Vertical, 0);
        text_page.add_css_class("tupai-surface");
        text_page.add_css_class("reader-text-page");
        text_page.set_vexpand(true);
        text_page.set_hexpand(true);
        let text_scroll = ScrolledWindow::new();
        text_scroll.set_policy(PolicyType::Never, PolicyType::Automatic);
        text_scroll.set_vexpand(true);
        text_scroll.set_hexpand(true);
        let text_holder = GtkBox::new(Orientation::Vertical, 0);
        text_holder.set_hexpand(true);
        text_holder.set_vexpand(true);
        text_holder.set_margin_top(20);
        text_holder.set_margin_bottom(20);
        text_holder.set_margin_start(20);
        text_holder.set_margin_end(20);
        let text_card = TupaiCard::new();
        text_card.widget().set_hexpand(true);
        text_card.widget().set_vexpand(true);
        let text_view = TextView::new();
        text_view.add_css_class("reader-text-view");
        text_view.set_editable(false);
        text_view.set_cursor_visible(false);
        text_view.set_wrap_mode(gtk::WrapMode::WordChar);
        text_view.set_monospace(true);
        text_view.set_left_margin(12);
        text_view.set_right_margin(12);
        text_view.set_top_margin(12);
        text_view.set_bottom_margin(12);
        text_view.set_hexpand(true);
        text_view.set_vexpand(true);
        text_card.add(&text_view);
        text_holder.append(text_card.widget());
        text_scroll.set_child(Some(&text_holder));
        text_page.append(&text_scroll);

        let stack = Stack::new();
        stack.set_transition_type(StackTransitionType::Crossfade);
        stack.set_transition_duration(120);
        stack.set_vexpand(true);
        stack.set_hexpand(true);
        stack.add_named(&empty_page, Some("empty"));
        stack.add_named(&viewer_page, Some("viewer"));
        stack.add_named(&text_page, Some("text"));
        stack.set_visible_child_name("empty");
        window.content().append(&stack);

        // --- Sidebar ---------------------------------------------------------
        let sidebar = TupaiSidebar::new();
        sidebar.add_brand(APP_NAME, "Document reader");
        sidebar.add_heading("Pages");
        let page_list = ListBox::new();
        page_list.add_css_class("reader-page-list");
        page_list.set_selection_mode(SelectionMode::Single);
        page_list.set_activate_on_single_click(true);
        let page_scroller = ScrolledWindow::builder()
            .hscrollbar_policy(PolicyType::Never)
            .vscrollbar_policy(PolicyType::Automatic)
            .vexpand(true)
            .build();
        page_scroller.set_child(Some(&page_list));
        let sidebar_body = GtkBox::new(Orientation::Vertical, 0);
        sidebar_body.append(&page_scroller);
        let info_box = GtkBox::new(Orientation::Vertical, 3);
        info_box.add_css_class("reader-sidebar-info");
        let info_title = sidebar_info_label("Title: —");
        info_title.add_css_class("reader-info-title");
        let info_author = sidebar_info_label("Author: —");
        let info_pages = sidebar_info_label("Pages: —");
        let info_size = sidebar_info_label("Page: —");
        let info_version = sidebar_info_label("PDF: —");
        let info_file = sidebar_info_label("File: —");
        info_author.set_visible(false);
        info_version.set_visible(false);
        info_box.append(&info_title);
        info_box.append(&info_author);
        info_box.append(&info_pages);
        info_box.append(&info_size);
        info_box.append(&info_version);
        info_box.append(&info_file);
        let sidebar_copy_button = Button::with_label("Copy Page Text");
        sidebar_copy_button.add_css_class(style::SECONDARY);
        sidebar_copy_button.set_tooltip_text(Some("Copy the current page's text to the clipboard"));
        info_box.append(&sidebar_copy_button);
        sidebar_body.append(&info_box);
        sidebar.set_body(&sidebar_body);

        // --- Persistence loads -----------------------------------------------
        let recent = state::load_recent_from(&recent_file);
        let settings = state::load_settings(&settings_file);
        let (job_tx, job_rx) = mpsc::channel();

        let window = Rc::new(Self {
            window,
            tools,
            stack,
            empty_title,
            empty_subtitle,
            recent_box,
            open_button,
            sidebar_button,
            prev_button,
            next_button,
            page_entry,
            page_total_label,
            zoom_out_button,
            zoom_in_button,
            zoom_label,
            fit_width_button,
            fit_page_button,
            rotate_button,
            find_button,
            copy_button,
            annotate_bar,
            select_tool_button,
            highlight_tool_button,
            pen_tool_button,
            swatch_buttons,
            undo_button,
            clear_page_button,
            annotation_count_label,
            export_button,
            search_revealer,
            search_entry,
            search_status,
            search_prev_button,
            search_next_button,
            search_close_button,
            sidebar,
            sidebar_visible: Cell::new(false),
            info_title,
            info_author,
            info_pages,
            info_size,
            info_version,
            info_file,
            page_list,
            page_rows: RefCell::new(Vec::new()),
            sidebar_copy_button,
            rendered_page_list_token: Cell::new(0),
            scrolled,
            pages_box,
            page_slots: RefCell::new(Vec::new()),
            status_label,
            loading_spinner,
            text_view,
            document: RefCell::new(None),
            generation: GenerationToken::new(),
            page: Cell::new(0),
            zoom: Cell::new(1.0),
            fit_mode: Cell::new(FitMode::Free),
            rotation: Cell::new(0),
            last_viewport: Cell::new((0.0, 0.0)),
            reflowing: Cell::new(false),
            syncing_scroll: Cell::new(false),
            page_cache: RefCell::new(PageCache::new(PAGE_CACHE_CAPACITY)),
            in_flight: RefCell::new(HashSet::new()),
            tool_mode: Cell::new(ToolMode::Select),
            highlight_color_idx: Cell::new(0),
            pen_color_idx: Cell::new(0),
            annotations: Rc::new(RefCell::new(AnnotationStore::new())),
            active_stroke: Rc::new(RefCell::new(None)),
            selection: Rc::new(RefCell::new(None)),
            drag_start_px: Cell::new((0.0, 0.0)),
            page_texts: RefCell::new(None),
            text_index_error: RefCell::new(None),
            search_pages: RefCell::new(Vec::new()),
            search_current_index: Cell::new(0),
            job_tx,
            job_rx: RefCell::new(job_rx),
            pending_jobs: Cell::new(0),
            poll_source: RefCell::new(None),
            recent: RefCell::new(recent),
            settings: RefCell::new(settings),
            recent_file,
            settings_file,
        });

        // Empty-state open button.
        {
            let weak = Rc::downgrade(&window);
            empty_open_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.choose_open_document();
                }
            });
        }

        window.set_controls_enabled(false);
        window.refresh_tool_ui();
        window.wire_events();
        window.refresh_recent_view();

        if let Some(path) = initial {
            window.open_path(path.to_path_buf());
        }
        window
    }

    /// Presents the window.
    pub fn present(&self) {
        self.window.present();
    }

    /// Opens `path` from the CLI, file activation, recent list or picker.
    pub fn open_path(self: &Rc<Self>, path: PathBuf) {
        let path = std::fs::canonicalize(&path).unwrap_or(path);
        if !path.exists() {
            self.report_open_error(&format!("The file does not exist: {}", path.display()));
            return;
        }
        if !path.is_file() {
            self.report_open_error(&format!("{} is not a regular file.", path.display()));
            return;
        }
        let result = match document_kind(&path) {
            Ok(DocumentKind::Pdf) => self.open_pdf(&path),
            Ok(DocumentKind::Text) => self.open_text(&path),
            Err(error) => Err(error),
        };
        if let Err(error) = result {
            self.report_open_error(&error);
        }
    }

    fn report_open_error(self: &Rc<Self>, message: &str) {
        if self.document.borrow().is_none() {
            self.empty_title.set_label("Could Not Open Document");
            self.empty_subtitle.set_label(message);
            self.stack.set_visible_child_name("empty");
            self.refresh_recent_view();
        }
        show_error_dialog(self.window.window(), "Could Not Open Document", message);
    }

    fn open_pdf(self: &Rc<Self>, path: &Path) -> Result<(), String> {
        let (pdfinfo_tool, _pdftoppm) = {
            let (pdfinfo, pdftoppm) = self.tools.require_pdf()?;
            (pdfinfo.to_path_buf(), pdftoppm.to_path_buf())
        };
        let info = backend::run_pdfinfo(&pdfinfo_tool, path)?;
        if info.encrypted {
            return Err(backend::PdfError::Encrypted.to_string());
        }
        let geometries = backend::run_pdfinfo_pages(&pdfinfo_tool, path, &info);
        let file_name = file_name_of(path);
        let token = self.generation.next();

        self.page_cache.borrow_mut().clear();
        self.in_flight.borrow_mut().clear();
        self.annotations.borrow_mut().clear_all();
        *self.active_stroke.borrow_mut() = None;
        *self.selection.borrow_mut() = None;
        *self.page_texts.borrow_mut() = None;
        self.text_index_error.borrow_mut().take();
        self.search_pages.borrow_mut().clear();
        self.search_current_index.set(0);
        self.search_entry.set_text("");
        self.search_status.set_label("");
        self.search_status.remove_css_class("reader-search-error");
        self.search_revealer.set_reveal_child(false);

        self.page.set(1);
        self.rotation.set(state::normalize_rotation(info.page_rotation));
        self.fit_mode.set(FitMode::FitWidth);
        self.zoom.set(1.0);
        self.last_viewport.set((0.0, 0.0));
        self.tool_mode.set(ToolMode::Select);

        self.rebuild_page_slots(&geometries);
        *self.document.borrow_mut() = Some(Document::Pdf {
            path: path.to_path_buf(),
            file_name: file_name.clone(),
            info: info.clone(),
            geometries,
        });

        self.window.set_title(&format!("{APP_NAME} — {file_name}"));
        self.stack.set_visible_child_name("viewer");
        self.update_document_ui();
        self.refresh_tool_ui();
        self.remember_recent(path);
        self.scrolled.vadjustment().set_value(0.0);
        self.scrolled.hadjustment().set_value(0.0);

        if let Some(tool) = self.tools.pdftotext.clone() {
            self.start_text_index(path.to_path_buf(), tool, token);
        } else {
            *self.text_index_error.borrow_mut() = Some(missing_tool_message(&["pdftotext"]));
        }
        self.apply_view();
        Ok(())
    }

    fn open_text(self: &Rc<Self>, path: &Path) -> Result<(), String> {
        let bytes = std::fs::read(path)
            .map_err(|error| format!("Could not read {}: {error}", path.display()))?;
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let lines = text.lines().count();
        let file_name = file_name_of(path);
        self.generation.next();
        self.clear_page_slots();
        self.page_cache.borrow_mut().clear();
        self.in_flight.borrow_mut().clear();
        self.annotations.borrow_mut().clear_all();
        *self.active_stroke.borrow_mut() = None;
        *self.selection.borrow_mut() = None;
        *self.page_texts.borrow_mut() = Some(vec![text.clone()]);
        self.text_index_error.borrow_mut().take();
        self.search_pages.borrow_mut().clear();
        self.search_current_index.set(0);
        self.search_entry.set_text("");
        self.search_status.set_label("");
        self.search_status.remove_css_class("reader-search-error");
        self.search_revealer.set_reveal_child(false);

        self.page.set(1);
        self.rotation.set(0);
        self.zoom.set(1.0);
        self.fit_mode.set(FitMode::Free);
        self.last_viewport.set((0.0, 0.0));
        self.text_view.buffer().set_text(&text);
        *self.document.borrow_mut() = Some(Document::Text {
            path: path.to_path_buf(),
            file_name: file_name.clone(),
            size: bytes.len() as u64,
            lines,
        });

        self.window.set_title(&format!("{APP_NAME} — {file_name}"));
        self.stack.set_visible_child_name("text");
        self.update_document_ui();
        self.remember_recent(path);
        Ok(())
    }

    fn clear_page_slots(&self) {
        while let Some(child) = self.pages_box.first_child() {
            self.pages_box.remove(&child);
        }
        self.page_slots.borrow_mut().clear();
    }

    fn rebuild_page_slots(self: &Rc<Self>, geometries: &[PageGeometry]) {
        self.clear_page_slots();
        let mut slots = Vec::with_capacity(geometries.len());
        for (idx, geom) in geometries.iter().enumerate() {
            let page = (idx + 1) as u32;
            let surface: Rc<RefCell<Option<cairo::ImageSurface>>> = Rc::new(RefCell::new(None));
            let words: Rc<RefCell<Option<Vec<WordBox>>>> = Rc::new(RefCell::new(None));
            let drawing = DrawingArea::new();
            drawing.add_css_class("reader-page-canvas");
            drawing.set_hexpand(false);
            drawing.set_vexpand(false);
            drawing.set_halign(Align::Center);
            drawing.set_valign(Align::Start);

            // Render callback: page image + text selection + committed & active strokes.
            {
                let surface = Rc::clone(&surface);
                let words = Rc::clone(&words);
                let annotations = Rc::clone(&self.annotations);
                let active_stroke = Rc::clone(&self.active_stroke);
                let selection = Rc::clone(&self.selection);
                let base_rot = geom.rotation;
                let weak = Rc::downgrade(self);
                drawing.set_draw_func(move |_area, cr, width, height| {
                    if width <= 0 || height <= 0 {
                        return;
                    }
                    let wf = f64::from(width);
                    let hf = f64::from(height);
                    cr.set_source_rgb(1.0, 1.0, 1.0);
                    let _ = cr.paint();

                    if let Some(surf) = surface.borrow().as_ref() {
                        let sw = f64::from(surf.width());
                        let sh = f64::from(surf.height());
                        if sw > 0.0 && sh > 0.0 {
                            cr.save().ok();
                            cr.scale(wf / sw, hf / sh);
                            let _ = cr.set_source_surface(surf, 0.0, 0.0);
                            let _ = cr.paint();
                            cr.restore().ok();
                        }
                    }

                    let view_rot = weak
                        .upgrade()
                        .map(|w| w.rotation.get())
                        .unwrap_or_else(|| state::normalize_rotation(base_rot));
                    let rel_rot = annotate::relative_rotation(view_rot, base_rot);

                    // Draw text selection highlight rectangles.
                    if let Some(sel) = *selection.borrow()
                        && sel.page == page
                        && let Some(word_list) = words.borrow().as_ref()
                    {
                        let indices = backend::selected_word_indices(word_list, sel.start, sel.end);
                        if !indices.is_empty() {
                            cr.save().ok();
                            cr.set_source_rgba(0.18, 0.50, 0.92, 0.28);
                            for idx in indices {
                                let Some(wb) = word_list.get(idx) else {
                                    continue;
                                };
                                let (sx1, sy1) =
                                    annotate::doc_to_screen_norm(wb.x_min, wb.y_min, rel_rot);
                                let (sx2, sy2) =
                                    annotate::doc_to_screen_norm(wb.x_max, wb.y_max, rel_rot);
                                let rx = sx1.min(sx2) * wf;
                                let ry = sy1.min(sy2) * hf;
                                let rw = (sx1 - sx2).abs() * wf;
                                let rh = (sy1 - sy2).abs() * hf;
                                cr.rectangle(rx, ry, rw, rh);
                            }
                            let _ = cr.fill();
                            cr.restore().ok();
                        }
                    }

                    let disp_w_px = if rel_rot % 180 == 90 { hf } else { wf };
                    // Draw committed annotations on this page.
                    for stroke in annotations.borrow().strokes_for_page(page) {
                        draw_stroke(cr, stroke, wf, hf, disp_w_px, rel_rot);
                    }
                    // Draw active in-progress stroke.
                    if let Some(stroke) = active_stroke.borrow().as_ref()
                        && stroke.page == page
                    {
                        draw_stroke(cr, stroke, wf, hf, disp_w_px, rel_rot);
                    }
                });
            }

            // Drag gesture for text selection, highlighter, and pen.
            let drag = GestureDrag::new();
            drag.set_button(gdk::BUTTON_PRIMARY);
            {
                let weak = Rc::downgrade(self);
                let area = drawing.clone();
                drag.connect_drag_begin(move |_, start_x, start_y| {
                    if let Some(window) = weak.upgrade() {
                        window.on_page_drag_begin(page, &area, start_x, start_y);
                    }
                });
            }
            {
                let weak = Rc::downgrade(self);
                let area = drawing.clone();
                drag.connect_drag_update(move |_, offset_x, offset_y| {
                    if let Some(window) = weak.upgrade() {
                        window.on_page_drag_update(page, &area, offset_x, offset_y);
                    }
                });
            }
            {
                let weak = Rc::downgrade(self);
                let area = drawing.clone();
                drag.connect_drag_end(move |_, offset_x, offset_y| {
                    if let Some(window) = weak.upgrade() {
                        window.on_page_drag_end(page, &area, offset_x, offset_y);
                    }
                });
            }
            drawing.add_controller(drag);

            self.pages_box.append(&drawing);
            slots.push(Rc::new(PageSlot {
                page,
                width_pt: geom.width_pt,
                height_pt: geom.height_pt,
                base_rotation: geom.rotation,
                drawing,
                surface,
                rendered_key: Cell::new(None),
                rendered_rotation: Cell::new(0),
                words,
                words_requested: Cell::new(false),
                layout_y: Cell::new(0.0),
                layout_h: Cell::new(0.0),
            }));
        }
        *self.page_slots.borrow_mut() = slots;
    }

    fn pointer_to_doc_norm(
        &self,
        page: u32,
        area: &DrawingArea,
        x: f64,
        y: f64,
    ) -> (f64, f64) {
        let w = f64::from(area.width()).max(1.0);
        let h = f64::from(area.height()).max(1.0);
        let sx = (x / w).clamp(0.0, 1.0);
        let sy = (y / h).clamp(0.0, 1.0);
        let base_rot = self
            .page_slots
            .borrow()
            .get(page.saturating_sub(1) as usize)
            .map(|slot| slot.base_rotation)
            .unwrap_or(0);
        let rel_rot = annotate::relative_rotation(self.rotation.get(), base_rot);
        annotate::screen_to_doc_norm(sx, sy, rel_rot)
    }

    fn on_page_drag_begin(
        self: &Rc<Self>,
        page: u32,
        area: &DrawingArea,
        start_x: f64,
        start_y: f64,
    ) {
        self.drag_start_px.set((start_x, start_y));
        if self.page.get() != page {
            self.page.set(page);
            self.update_page_ui();
        }
        let doc_pt = self.pointer_to_doc_norm(page, area, start_x, start_y);
        match self.tool_mode.get() {
            ToolMode::Select => {
                self.ensure_page_words(page);
                let prev_page = self.selection.borrow().map(|s| s.page);
                *self.selection.borrow_mut() = Some(TextSelection {
                    page,
                    start: doc_pt,
                    end: doc_pt,
                });
                if let Some(prev) = prev_page
                    && prev != page
                {
                    self.queue_draw_page(prev);
                }
                area.queue_draw();
            }
            ToolMode::Highlight => {
                let color = HIGHLIGHT_COLORS[self.highlight_color_idx.get()].1;
                *self.active_stroke.borrow_mut() = Some(AnnotationStroke {
                    page,
                    kind: StrokeKind::Highlight,
                    color,
                    width_norm: DEFAULT_HIGHLIGHT_WIDTH_NORM,
                    points: vec![doc_pt],
                });
                area.queue_draw();
            }
            ToolMode::Pen => {
                let color = PEN_COLORS[self.pen_color_idx.get()].1;
                *self.active_stroke.borrow_mut() = Some(AnnotationStroke {
                    page,
                    kind: StrokeKind::Pen,
                    color,
                    width_norm: DEFAULT_PEN_WIDTH_NORM,
                    points: vec![doc_pt],
                });
                area.queue_draw();
            }
        }
    }

    fn on_page_drag_update(
        self: &Rc<Self>,
        page: u32,
        area: &DrawingArea,
        offset_x: f64,
        offset_y: f64,
    ) {
        let (sx, sy) = self.drag_start_px.get();
        let doc_pt = self.pointer_to_doc_norm(page, area, sx + offset_x, sy + offset_y);
        match self.tool_mode.get() {
            ToolMode::Select => {
                if let Some(sel) = self.selection.borrow_mut().as_mut()
                    && sel.page == page
                {
                    sel.end = doc_pt;
                    area.queue_draw();
                }
            }
            ToolMode::Highlight | ToolMode::Pen => {
                if let Some(stroke) = self.active_stroke.borrow_mut().as_mut()
                    && stroke.page == page
                {
                    let append = stroke
                        .points
                        .last()
                        .is_none_or(|&(lx, ly)| (lx - doc_pt.0).hypot(ly - doc_pt.1) >= 0.002);
                    if append {
                        stroke.points.push(doc_pt);
                        area.queue_draw();
                    }
                }
            }
        }
    }

    fn on_page_drag_end(
        self: &Rc<Self>,
        page: u32,
        area: &DrawingArea,
        offset_x: f64,
        offset_y: f64,
    ) {
        match self.tool_mode.get() {
            ToolMode::Select => {
                if offset_x.hypot(offset_y) < 3.0 {
                    *self.selection.borrow_mut() = None;
                    area.queue_draw();
                    self.refresh_status();
                    return;
                }
                let (sx, sy) = self.drag_start_px.get();
                let doc_pt = self.pointer_to_doc_norm(page, area, sx + offset_x, sy + offset_y);
                if let Some(sel) = self.selection.borrow_mut().as_mut()
                    && sel.page == page
                {
                    sel.end = doc_pt;
                }
                area.queue_draw();
                if let Some(text) = self.selected_text_string()
                    && !text.is_empty()
                {
                    self.show_status_message("Text selected — press Ctrl+C to copy");
                }
            }
            ToolMode::Highlight | ToolMode::Pen => {
                let finished = self.active_stroke.borrow_mut().take();
                if let Some(stroke) = finished {
                    self.annotations.borrow_mut().push(stroke);
                    self.refresh_annotation_ui();
                    area.queue_draw();
                }
            }
        }
    }

    fn queue_draw_page(&self, page: u32) {
        if let Some(slot) = self.page_slots.borrow().get(page.saturating_sub(1) as usize) {
            slot.drawing.queue_draw();
        }
    }

    fn ensure_page_words(self: &Rc<Self>, page: u32) {
        let Some(Document::Pdf { path, .. }) = self.document.borrow().clone() else {
            return;
        };
        let Some(tool) = self.tools.pdftotext.clone() else {
            return;
        };
        let slots = self.page_slots.borrow();
        let Some(slot) = slots.get(page.saturating_sub(1) as usize) else {
            return;
        };
        if slot.words_requested.get() || slot.words.borrow().is_some() {
            return;
        }
        slot.words_requested.set(true);
        drop(slots);

        let token = self.generation.current();
        self.begin_job();
        let tx = self.job_tx.clone();
        std::thread::spawn(move || {
            let result = backend::extract_page_words(&tool, &path, page);
            let _ = tx.send(JobResult::PageWords {
                token,
                page,
                result,
            });
        });
    }

    fn selected_text_string(&self) -> Option<String> {
        let sel = (*self.selection.borrow())?;
        let slots = self.page_slots.borrow();
        let slot = slots.get(sel.page.saturating_sub(1) as usize)?;
        let words_ref = slot.words.borrow();
        let words = words_ref.as_ref()?;
        let indices = backend::selected_word_indices(words, sel.start, sel.end);
        if indices.is_empty() {
            None
        } else {
            Some(backend::selected_text(words, &indices))
        }
    }

    fn remember_recent(self: &Rc<Self>, path: &Path) {
        {
            let mut recent = self.recent.borrow_mut();
            state::push_recent(&mut recent, path);
            let _ = state::save_recent_to(&self.recent_file, &recent);
        }
        self.refresh_recent_view();
        {
            let mut settings = self.settings.borrow_mut();
            settings.last_dir = path.parent().map(Path::to_path_buf);
            let _ = state::save_settings(&self.settings_file, &settings);
        }
    }

    fn refresh_recent_view(self: &Rc<Self>) {
        while let Some(child) = self.recent_box.first_child() {
            self.recent_box.remove(&child);
        }
        let recent = self.recent.borrow().clone();
        if recent.is_empty() {
            let empty = Label::new(Some("No recent documents yet."));
            empty.add_css_class("tupai-dim");
            empty.set_halign(Align::Start);
            self.recent_box.append(&empty);
            return;
        }
        for path in recent {
            let file_name = file_name_of(&path);
            let parent = path
                .parent()
                .map(|parent| parent.display().to_string())
                .unwrap_or_default();
            let button = Button::new();
            button.add_css_class(style::FLAT);
            button.add_css_class("reader-recent-row");
            let row = GtkBox::new(Orientation::Horizontal, 8);
            let icon = Image::from_icon_name(if is_pdf_path(&path) {
                "application-pdf-symbolic"
            } else {
                "text-plain-symbolic"
            });
            icon.set_pixel_size(20);
            let texts = GtkBox::new(Orientation::Vertical, 0);
            texts.set_hexpand(true);
            let name_label = Label::new(Some(&file_name));
            name_label.add_css_class("reader-recent-name");
            name_label.set_xalign(0.0);
            name_label.set_hexpand(true);
            name_label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
            let dir_label = Label::new(Some(&parent));
            dir_label.add_css_class("reader-recent-dir");
            dir_label.set_xalign(0.0);
            dir_label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
            texts.append(&name_label);
            texts.append(&dir_label);
            row.append(&icon);
            row.append(&texts);
            button.set_child(Some(&row));
            button.set_tooltip_text(Some(&path.to_string_lossy()));
            button.update_property(&[gtk::accessible::Property::Label(&format!(
                "Open {file_name}"
            ))]);
            let weak = Rc::downgrade(self);
            let open_path = path.clone();
            button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.open_path(open_path.clone());
                }
            });
            self.recent_box.append(&button);
        }
    }

    fn wire_events(self: &Rc<Self>) {
        {
            let weak = Rc::downgrade(self);
            self.open_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.choose_open_document();
                }
            });
        }
        self.wire_header_controls();
        self.wire_annotation_controls();
        self.wire_search_controls();
        self.wire_sidebar_controls();
        self.wire_viewport_events();
        self.wire_keyboard();
    }

    fn wire_header_controls(self: &Rc<Self>) {
        {
            let weak = Rc::downgrade(self);
            self.sidebar_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.toggle_sidebar();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.prev_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.step_page(-1);
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.next_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.step_page(1);
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.page_entry.connect_activate(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.jump_from_entry();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.zoom_out_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.zoom_out();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.zoom_in_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.zoom_in();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.zoom_label.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.reset_zoom();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.fit_width_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.fit_width();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.fit_page_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.fit_page();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.rotate_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.rotate_cw();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.find_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.open_search();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.copy_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.copy_selection_or_page();
                }
            });
        }
    }

    fn wire_annotation_controls(self: &Rc<Self>) {
        {
            let weak = Rc::downgrade(self);
            self.select_tool_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.set_tool_mode(ToolMode::Select);
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.highlight_tool_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.set_tool_mode(ToolMode::Highlight);
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.pen_tool_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.set_tool_mode(ToolMode::Pen);
                }
            });
        }
        for (idx, button) in self.swatch_buttons.iter().enumerate() {
            let weak = Rc::downgrade(self);
            button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    match window.tool_mode.get() {
                        ToolMode::Pen => {
                            window.pen_color_idx.set(idx);
                        }
                        ToolMode::Highlight => {
                            window.highlight_color_idx.set(idx);
                        }
                        ToolMode::Select => {
                            window.highlight_color_idx.set(idx);
                            window.tool_mode.set(ToolMode::Highlight);
                        }
                    }
                    window.refresh_tool_ui();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.undo_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.undo_annotation();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.clear_page_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.clear_current_page_annotations();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.export_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.choose_export_pdf();
                }
            });
        }
    }

    fn wire_search_controls(self: &Rc<Self>) {
        {
            let weak = Rc::downgrade(self);
            self.search_entry.connect_search_changed(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.on_search_changed();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.search_entry.connect_activate(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.search_step(1);
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.search_entry.connect_stop_search(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.close_search();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.search_prev_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.search_step(-1);
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.search_next_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.search_step(1);
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.search_close_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.close_search();
                }
            });
        }
    }

    fn wire_sidebar_controls(self: &Rc<Self>) {
        {
            let weak = Rc::downgrade(self);
            self.sidebar_copy_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.copy_page_text();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.page_list.connect_row_activated(move |_, row| {
                let index = row.index();
                if index < 0 {
                    return;
                }
                if let Some(window) = weak.upgrade() {
                    window.go_to_page(index as u32 + 1);
                }
            });
        }
    }

    fn wire_viewport_events(self: &Rc<Self>) {
        for adjustment in [self.scrolled.hadjustment(), self.scrolled.vadjustment()] {
            {
                let weak = Rc::downgrade(self);
                adjustment.connect_changed(move |_| {
                    if let Some(window) = weak.upgrade() {
                        window.on_viewport_changed();
                    }
                });
            }
            {
                let weak = Rc::downgrade(self);
                adjustment.connect_page_size_notify(move |_| {
                    if let Some(window) = weak.upgrade() {
                        window.on_viewport_changed();
                    }
                });
            }
        }
        {
            let weak = Rc::downgrade(self);
            self.scrolled.vadjustment().connect_value_changed(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.on_scroll_changed();
                }
            });
        }
        let weak = Rc::downgrade(self);
        self.window
            .window()
            .connect_scale_factor_notify(move |_| {
                if let Some(window) = weak.upgrade()
                    && matches!(*window.document.borrow(), Some(Document::Pdf { .. }))
                {
                    window.apply_view();
                }
            });
    }

    fn wire_keyboard(self: &Rc<Self>) {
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

                if ctrl && !alt {
                    match keyval {
                        gdk::Key::o | gdk::Key::O => {
                            window.choose_open_document();
                            return glib::Propagation::Stop;
                        }
                        gdk::Key::f | gdk::Key::F => {
                            window.open_search();
                            return glib::Propagation::Stop;
                        }
                        gdk::Key::e | gdk::Key::E => {
                            window.choose_export_pdf();
                            return glib::Propagation::Stop;
                        }
                        gdk::Key::plus | gdk::Key::equal | gdk::Key::KP_Add => {
                            window.zoom_in();
                            return glib::Propagation::Stop;
                        }
                        gdk::Key::minus | gdk::Key::underscore | gdk::Key::KP_Subtract => {
                            window.zoom_out();
                            return glib::Propagation::Stop;
                        }
                        gdk::Key::_0 | gdk::Key::KP_0 => {
                            window.reset_zoom();
                            return glib::Propagation::Stop;
                        }
                        _ => {}
                    }
                }
                let focus = gtk::prelude::GtkWindowExt::focus(window.window.window());
                let editing = focus.as_ref().is_some_and(|widget| {
                    widget.is::<gtk::Entry>()
                        || widget.is::<gtk::SearchEntry>()
                        || widget.is::<gtk::Text>()
                });
                if ctrl && !alt && !editing {
                    match keyval {
                        gdk::Key::c | gdk::Key::C => {
                            if window.selected_text_string().is_some() {
                                window.copy_selection_or_page();
                                return glib::Propagation::Stop;
                            }
                        }
                        gdk::Key::z | gdk::Key::Z => {
                            if window.undo_annotation() {
                                return glib::Propagation::Stop;
                            }
                        }
                        _ => {}
                    }
                }
                if keyval == gdk::Key::Escape {
                    if window.search_revealer.reveals_child() {
                        window.close_search();
                        return glib::Propagation::Stop;
                    }
                    if window.selection.borrow().is_some() {
                        if let Some(sel) = window.selection.borrow_mut().take() {
                            window.queue_draw_page(sel.page);
                        }
                        window.refresh_status();
                        return glib::Propagation::Stop;
                    }
                }
                if editing {
                    return glib::Propagation::Proceed;
                }
                if shift && !ctrl && !alt && matches!(keyval, gdk::Key::r | gdk::Key::R) {
                    window.rotate_cw();
                    return glib::Propagation::Stop;
                }
                if ctrl || alt || shift {
                    return glib::Propagation::Proceed;
                }
                match keyval {
                    gdk::Key::Page_Up | gdk::Key::KP_Page_Up | gdk::Key::Left => {
                        window.step_page(-1);
                        glib::Propagation::Stop
                    }
                    gdk::Key::Page_Down | gdk::Key::KP_Page_Down | gdk::Key::Right => {
                        window.step_page(1);
                        glib::Propagation::Stop
                    }
                    gdk::Key::Home => {
                        window.go_to_first_page();
                        glib::Propagation::Stop
                    }
                    gdk::Key::End => {
                        window.go_to_last_page();
                        glib::Propagation::Stop
                    }
                    gdk::Key::r | gdk::Key::R => {
                        window.rotate_cw();
                        glib::Propagation::Stop
                    }
                    _ => glib::Propagation::Proceed,
                }
            });
        }
        self.window.window().add_controller(keys);
    }

    fn set_controls_enabled(&self, enabled: bool) {
        self.page_entry.set_sensitive(enabled);
        self.sidebar_button.set_sensitive(enabled);
        for widget in [
            &self.prev_button,
            &self.next_button,
            &self.zoom_out_button,
            &self.zoom_in_button,
            &self.zoom_label,
            &self.fit_width_button,
            &self.fit_page_button,
            &self.rotate_button,
            &self.find_button,
            &self.copy_button,
            &self.sidebar_copy_button,
            &self.select_tool_button,
            &self.highlight_tool_button,
            &self.pen_tool_button,
            &self.undo_button,
            &self.clear_page_button,
            &self.export_button,
        ] {
            widget.set_sensitive(enabled);
        }
        for button in &self.swatch_buttons {
            button.set_sensitive(enabled);
        }
    }

    fn set_tool_mode(&self, mode: ToolMode) {
        self.tool_mode.set(mode);
        if mode != ToolMode::Select
            && let Some(sel) = self.selection.borrow_mut().take()
        {
            self.queue_draw_page(sel.page);
        }
        self.refresh_tool_ui();
    }

    fn refresh_tool_ui(&self) {
        let mode = self.tool_mode.get();
        set_active(&self.select_tool_button, mode == ToolMode::Select);
        set_active(&self.highlight_tool_button, mode == ToolMode::Highlight);
        set_active(&self.pen_tool_button, mode == ToolMode::Pen);

        let cursor_name = match mode {
            ToolMode::Select => "text",
            ToolMode::Highlight | ToolMode::Pen => "crosshair",
        };
        for slot in self.page_slots.borrow().iter() {
            slot.drawing.set_cursor_from_name(Some(cursor_name));
        }

        let (palette, active_idx) = match mode {
            ToolMode::Pen => (&PEN_COLORS, self.pen_color_idx.get()),
            ToolMode::Select | ToolMode::Highlight => {
                (&HIGHLIGHT_COLORS, self.highlight_color_idx.get())
            }
        };
        for (idx, button) in self.swatch_buttons.iter().enumerate() {
            let (name, rgb) = palette[idx];
            button.set_tooltip_text(Some(name));
            if idx == active_idx && mode != ToolMode::Select {
                button.add_css_class("reader-swatch-active");
            } else {
                button.remove_css_class("reader-swatch-active");
            }
            if let Some(dot) = button.child().and_then(|c| c.downcast::<DrawingArea>().ok()) {
                dot.set_draw_func(move |_area, cr, w, h| {
                    let cx = f64::from(w) / 2.0;
                    let cy = f64::from(h) / 2.0;
                    let r = cx.min(cy) - 1.0;
                    cr.arc(cx, cy, r.max(1.0), 0.0, std::f64::consts::TAU);
                    cr.set_source_rgb(rgb[0], rgb[1], rgb[2]);
                    let _ = cr.fill();
                });
                dot.queue_draw();
            }
        }
        self.refresh_annotation_ui();
    }

    fn refresh_annotation_ui(&self) {
        let is_pdf = self.document.borrow().as_ref().is_some_and(Document::is_pdf);
        let store = self.annotations.borrow();
        let total = store.len();
        let on_page = store.count_on_page(self.page.get());
        self.undo_button.set_sensitive(is_pdf && total > 0);
        self.clear_page_button.set_sensitive(is_pdf && on_page > 0);
        self.export_button.set_sensitive(is_pdf);
        if total == 0 {
            self.annotation_count_label.set_label("");
        } else if total == 1 {
            self.annotation_count_label.set_label("1 mark");
        } else {
            self.annotation_count_label.set_label(&format!("{total} marks"));
        }
    }

    fn undo_annotation(&self) -> bool {
        let Some(stroke) = self.annotations.borrow_mut().undo() else {
            return false;
        };
        self.queue_draw_page(stroke.page);
        self.refresh_annotation_ui();
        self.show_status_message("Undid last mark");
        true
    }

    fn clear_current_page_annotations(&self) {
        let page = self.page.get();
        let removed = self.annotations.borrow_mut().clear_page(page);
        if removed == 0 {
            return;
        }
        self.queue_draw_page(page);
        self.refresh_annotation_ui();
        self.show_status_message(&format!("Cleared marks on page {page}"));
    }

    fn choose_open_document(self: &Rc<Self>) {
        let picker = TupaiFilePicker::new(
            Some(self.window.window()),
            TupaiFilePickerMode::OpenFiles,
        );
        picker.set_title("Open Document");
        let filters = vec![
            TupaiFileFilter {
                label: "Documents".to_string(),
                patterns: vec!["*.pdf".to_string(), "*.txt".to_string(), "*.md".to_string()],
            },
            TupaiFileFilter {
                label: "PDF documents".to_string(),
                patterns: vec!["*.pdf".to_string()],
            },
            TupaiFileFilter {
                label: "Text documents".to_string(),
                patterns: vec!["*.txt".to_string(), "*.md".to_string()],
            },
            TupaiFileFilter {
                label: "All files".to_string(),
                patterns: vec!["*".to_string()],
            },
        ];
        picker.set_filters(&filters);
        picker.set_current_filter(Some(0));
        picker.set_accept_label("Open");
        if let Some(dir) = self
            .settings
            .borrow()
            .last_dir
            .as_ref()
            .filter(|dir| dir.is_dir())
            .cloned()
        {
            picker.set_initial_folder(&dir);
        } else if let Some(parent) = self
            .document
            .borrow()
            .as_ref()
            .and_then(|doc| doc.path().parent())
            .filter(|dir| dir.is_dir())
            .map(Path::to_path_buf)
        {
            picker.set_initial_folder(&parent);
        }
        let weak = Rc::downgrade(self);
        picker.connect_accept(move |paths| {
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            if let Some(window) = weak.upgrade() {
                window.open_path(path);
            }
        });
        picker.present();
    }

    fn choose_export_pdf(self: &Rc<Self>) {
        let Some(Document::Pdf { path, geometries, .. }) = self.document.borrow().clone() else {
            return;
        };
        let qpdf = match self.tools.require_qpdf() {
            Ok(tool) => tool.to_path_buf(),
            Err(message) => {
                show_error_dialog(self.window.window(), "Export PDF Unavailable", &message);
                return;
            }
        };
        let picker = TupaiFilePicker::new(Some(self.window.window()), TupaiFilePickerMode::SaveFile);
        picker.set_title("Export Annotated PDF");
        picker.set_accept_label("Export");
        picker.set_filters(&[TupaiFileFilter {
            label: "PDF documents".to_string(),
            patterns: vec!["*.pdf".to_string()],
        }]);
        if let Some(parent) = path.parent().filter(|dir| dir.is_dir()) {
            picker.set_initial_folder(parent);
        }
        picker.set_initial_name(&annotate::suggested_export_name(&path));

        let weak = Rc::downgrade(self);
        let input_path = path;
        let sizes: Vec<(f64, f64)> = geometries.iter().map(|g| (g.width_pt, g.height_pt)).collect();
        let rots: Vec<i32> = geometries.iter().map(|g| g.rotation).collect();
        picker.connect_accept(move |paths| {
            let Some(mut output_path) = paths.into_iter().next() else {
                return;
            };
            if output_path.extension().is_none() {
                output_path.set_extension("pdf");
            }
            let Some(window) = weak.upgrade() else {
                return;
            };
            if annotate::paths_match(&input_path, &output_path) {
                show_error_dialog(
                    window.window.window(),
                    "Choose a Different File",
                    "Reader will not overwrite the original PDF. Choose a new file name to export your annotated copy.",
                );
                return;
            }
            let overlay = annotate::build_overlay_pdf(&sizes, &rots, &window.annotations.borrow());
            let token = window.generation.current();
            window.start_loading("Exporting annotated PDF…");
            window.begin_job();
            let tx = window.job_tx.clone();
            let input_clone = input_path.clone();
            let qpdf_clone = qpdf.clone();
            let output_clone = output_path.clone();
            std::thread::spawn(move || {
                let result = annotate::export_annotated_pdf(
                    &qpdf_clone,
                    &input_clone,
                    &output_clone,
                    &overlay,
                );
                let _ = tx.send(JobResult::ExportPdf {
                    token,
                    output: output_clone,
                    result,
                });
            });
        });
        picker.present();
    }

    fn toggle_sidebar(self: &Rc<Self>) {
        if self.document.borrow().is_none() {
            return;
        }
        let visible = !self.sidebar_visible.get();
        self.sidebar_visible.set(visible);
        if visible {
            self.window.set_sidebar(&self.sidebar);
            self.sidebar_button.add_css_class("reader-tool-active");
        } else {
            self.window.clear_sidebar();
            self.sidebar_button.remove_css_class("reader-tool-active");
        }
        // Re-center and re-fit on the next idle tick even for short,
        // non-scrollable PDFs where GTK may not emit a scroll adjustment change.
        let weak = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            let Some(window) = weak.upgrade() else {
                return;
            };
            window.last_viewport.set((0.0, 0.0));
            window.scrolled.queue_resize();
            window.pages_box.queue_resize();
            window.on_viewport_changed();
            window.clamp_horizontal_scroll();
        });
    }

    fn clamp_horizontal_scroll(&self) {
        let hadj = self.scrolled.hadjustment();
        let max_scroll = (hadj.upper() - hadj.page_size()).max(0.0);
        if max_scroll <= 0.5 {
            if hadj.value() != 0.0 {
                hadj.set_value(0.0);
            }
        } else if hadj.value() > max_scroll {
            hadj.set_value(max_scroll);
        }
    }

    fn update_document_ui(&self) {
        let Some(doc) = self.document.borrow().clone() else {
            return;
        };
        let total = doc.page_count();
        let is_pdf = doc.is_pdf();
        if self.rendered_page_list_token.get() != self.generation.current() {
            self.rebuild_page_list(total, is_pdf);
            self.rendered_page_list_token.set(self.generation.current());
        }
        self.refresh_document_info(&doc);
        self.empty_title.set_label("Open a Document");
        self.empty_subtitle
            .set_label("Choose a PDF, plain-text or Markdown file to start reading.");
        self.page_entry.set_sensitive(is_pdf);
        for widget in [
            &self.zoom_out_button,
            &self.zoom_in_button,
            &self.zoom_label,
            &self.fit_width_button,
            &self.fit_page_button,
            &self.rotate_button,
            &self.select_tool_button,
            &self.highlight_tool_button,
            &self.pen_tool_button,
        ] {
            widget.set_sensitive(is_pdf);
        }
        for button in &self.swatch_buttons {
            button.set_sensitive(is_pdf);
        }
        self.annotate_bar.set_visible(is_pdf);
        self.find_button.set_sensitive(true);
        self.copy_button.set_sensitive(true);
        self.sidebar_copy_button.set_sensitive(true);
        self.sidebar_button.set_sensitive(true);
        self.update_page_ui();
        self.update_zoom_ui();
        self.refresh_annotation_ui();
        self.refresh_status();
    }

    fn refresh_document_info(&self, doc: &Document) {
        match doc {
            Document::Pdf {
                file_name, info, ..
            } => {
                let title = info.display_title(file_name);
                self.info_title.set_label(&format!("Title: {title}"));
                self.info_title.set_tooltip_text(Some(&title));
                if let Some(author) = info.author.as_deref().filter(|value| !value.is_empty()) {
                    self.info_author.set_label(&format!("Author: {author}"));
                    self.info_author.set_visible(true);
                } else {
                    self.info_author.set_visible(false);
                }
                self.info_pages.set_label(&format!("Pages: {}", info.pages));
                let label = info
                    .page_size_label
                    .as_deref()
                    .map(|label| format!(" ({label})"))
                    .unwrap_or_default();
                self.info_size.set_label(&format!(
                    "Page: {:.1} × {:.1} pt{}",
                    info.page_width_pt, info.page_height_pt, label
                ));
                if let Some(version) = info.pdf_version.as_deref() {
                    self.info_version.set_label(&format!("PDF: {version}"));
                    self.info_version.set_visible(true);
                } else {
                    self.info_version.set_visible(false);
                }
                self.info_file.set_label(&format!("File: {file_name}"));
                self.info_file.set_tooltip_text(Some(file_name));
            }
            Document::Text {
                path,
                file_name,
                size,
                lines,
            } => {
                self.info_title.set_label(&format!("Title: {file_name}"));
                self.info_title.set_tooltip_text(Some(file_name));
                self.info_author.set_visible(false);
                self.info_pages.set_label("Pages: 1");
                self.info_size
                    .set_label(&format!("Size: {size} bytes · {lines} lines"));
                self.info_version.set_visible(false);
                self.info_file
                    .set_label(&format!("File: {}", path.display()));
                self.info_file
                    .set_tooltip_text(Some(&path.display().to_string()));
            }
        }
    }

    fn rebuild_page_list(&self, total: u32, is_pdf: bool) {
        self.page_list.remove_all();
        self.page_rows.borrow_mut().clear();
        let count = total.max(1);
        let mut rows = self.page_rows.borrow_mut();
        for page in 1..=count {
            let label = Label::new(Some(&if is_pdf {
                format!("Page {page}")
            } else {
                "Document".to_string()
            }));
            label.set_xalign(0.0);
            label.set_halign(Align::Start);
            let row = ListBoxRow::new();
            row.add_css_class("reader-page-row");
            row.set_child(Some(&label));
            self.page_list.append(&row);
            rows.push(row);
        }
    }

    fn select_sidebar_page(&self, page: u32) {
        let rows = self.page_rows.borrow();
        if rows.is_empty() {
            return;
        }
        let index = if page == 0 { 0 } else { (page - 1) as usize };
        if let Some(row) = rows.get(index) {
            self.page_list.select_row(Some(row));
        }
    }

    fn update_page_ui(&self) {
        let Some(doc) = self.document.borrow().clone() else {
            return;
        };
        let total = doc.page_count();
        let is_pdf = doc.is_pdf();
        let page = self.page.get();
        self.page_entry.set_text(&page.to_string());
        self.page_total_label.set_label(&format!("/ {total}"));
        self.prev_button.set_sensitive(is_pdf && page > 1);
        self.next_button.set_sensitive(is_pdf && page < total);
        self.select_sidebar_page(page);
        self.refresh_annotation_ui();
    }

    fn update_zoom_ui(&self) {
        let zoom = self.zoom.get();
        self.zoom_label.set_label(&state::format_zoom(zoom));
        let mode = self.fit_mode.get();
        set_active(&self.fit_width_button, mode == FitMode::FitWidth);
        set_active(&self.fit_page_button, mode == FitMode::FitPage);
    }

    fn refresh_status(&self) {
        self.status_label.remove_css_class("reader-status-error");
        self.status_label.set_label(&self.base_status());
    }

    fn base_status(&self) -> String {
        let Some(doc) = self.document.borrow().clone() else {
            return "Open a document to start reading".to_string();
        };
        match doc {
            Document::Pdf {
                file_name, info, ..
            } => format!(
                "{} · Page {} of {} · {}",
                file_name,
                self.page.get(),
                info.pages,
                state::format_zoom(self.zoom.get())
            ),
            Document::Text {
                file_name,
                size,
                lines,
                ..
            } => {
                let line_word = if lines == 1 { "line" } else { "lines" };
                format!("{file_name} · {size} bytes · {lines} {line_word}")
            }
        }
    }

    fn start_loading(&self, message: &str) {
        self.loading_spinner.set_visible(true);
        self.loading_spinner.start();
        self.status_label.remove_css_class("reader-status-error");
        self.status_label.set_label(message);
    }

    fn stop_loading(&self) {
        if self.in_flight.borrow().is_empty() {
            self.loading_spinner.stop();
            self.loading_spinner.set_visible(false);
        }
    }

    fn show_status_error(&self, message: &str) {
        self.stop_loading();
        self.status_label.add_css_class("reader-status-error");
        self.status_label.set_label(message);
    }

    fn show_status_message(&self, message: &str) {
        self.stop_loading();
        self.status_label.remove_css_class("reader-status-error");
        self.status_label.set_label(message);
    }

    fn viewport_size(&self) -> (f64, f64) {
        (
            self.scrolled.hadjustment().page_size(),
            self.scrolled.vadjustment().page_size(),
        )
    }

    fn compute_fit_zoom(&self, info: &PdfInfo, view_rotation_deg: i32) -> f64 {
        let rel_rot = i32::from(annotate::relative_rotation(
            state::normalize_rotation(view_rotation_deg),
            info.page_rotation,
        ));
        match self.fit_mode.get() {
            FitMode::Free => self.zoom.get(),
            FitMode::FitWidth => {
                let (viewport_width, _) = self.viewport_size();
                if viewport_width <= 1.0 {
                    1.0
                } else {
                    let available = (viewport_width - 2.0 * PAGE_MARGIN - 8.0).max(1.0);
                    state::fit_width_zoom(available, info.page_width_pt, info.page_height_pt, rel_rot)
                }
            }
            FitMode::FitPage => {
                let (viewport_width, viewport_height) = self.viewport_size();
                if viewport_width <= 1.0 || viewport_height <= 1.0 {
                    1.0
                } else {
                    let available_width = (viewport_width - 2.0 * PAGE_MARGIN - 8.0).max(1.0);
                    let available_height = (viewport_height - 2.0 * PAGE_MARGIN - 8.0).max(1.0);
                    state::fit_page_zoom(
                        available_width,
                        available_height,
                        info.page_width_pt,
                        info.page_height_pt,
                        rel_rot,
                    )
                }
            }
        }
    }

    fn on_viewport_changed(self: &Rc<Self>) {
        if self.reflowing.get() {
            return;
        }
        let (width, height) = self.viewport_size();
        if width < 1.0 || height < 1.0 {
            return;
        }
        if self.last_viewport.get() == (width, height) {
            return;
        }
        self.last_viewport.set((width, height));
        if matches!(*self.document.borrow(), Some(Document::Pdf { .. })) {
            self.reflowing.set(true);
            if self.fit_mode.get() != FitMode::Free {
                self.apply_view();
            } else {
                self.render_visible_pages();
            }
            self.clamp_horizontal_scroll();
            self.reflowing.set(false);
        }
    }

    fn on_scroll_changed(self: &Rc<Self>) {
        if self.syncing_scroll.get() {
            return;
        }
        if !matches!(*self.document.borrow(), Some(Document::Pdf { .. })) {
            return;
        }
        self.sync_page_from_scroll();
        self.render_visible_pages();
    }

    fn sync_page_from_scroll(&self) {
        let vadj = self.scrolled.vadjustment();
        let center_y = vadj.value() + vadj.page_size() * 0.45 - PAGE_MARGIN;
        let slots = self.page_slots.borrow();
        if slots.is_empty() {
            return;
        }
        let mut current = slots[0].page;
        for slot in slots.iter() {
            let top = slot.layout_y.get();
            let bottom = top + slot.layout_h.get();
            if center_y >= top - f64::from(PAGE_GAP) * 0.5 && center_y <= bottom + f64::from(PAGE_GAP) * 0.5
            {
                current = slot.page;
                break;
            }
            if center_y > bottom {
                current = slot.page;
            }
        }
        drop(slots);
        if current != self.page.get() {
            self.page.set(current);
            self.update_page_ui();
            self.refresh_status();
        }
    }

    fn visible_page_range(&self) -> (usize, usize) {
        let slots = self.page_slots.borrow();
        if slots.is_empty() {
            return (0, 0);
        }
        let vadj = self.scrolled.vadjustment();
        let view_top = (vadj.value() - PAGE_MARGIN).max(0.0);
        let view_bottom = view_top + vadj.page_size().max(900.0);
        let mut first: Option<usize> = None;
        let mut last = 0usize;
        for (idx, slot) in slots.iter().enumerate() {
            let top = slot.layout_y.get();
            let bottom = top + slot.layout_h.get();
            if bottom >= view_top && top <= view_bottom {
                if first.is_none() {
                    first = Some(idx);
                }
                last = idx;
            }
        }
        let start = first.unwrap_or_else(|| self.page.get().saturating_sub(1) as usize);
        let end = if first.is_some() { last } else { start };
        let buffered_start = start.saturating_sub(PREFETCH_PAGES);
        let buffered_end = (end + PREFETCH_PAGES).min(slots.len() - 1);
        (buffered_start, buffered_end)
    }

    fn apply_view(self: &Rc<Self>) {
        let Some(Document::Pdf { info, .. }) = self.document.borrow().clone() else {
            return;
        };
        let view_rot = self.rotation.get();
        if self.fit_mode.get() != FitMode::Free {
            let zoom = self.compute_fit_zoom(&info, i32::from(view_rot));
            self.zoom.set(zoom);
        }
        let zoom = self.zoom.get();
        self.update_zoom_ui();

        // Update each stacked page widget's exact CSS dimensions and track Y offsets.
        let mut y_cursor = 0.0_f64;
        for slot in self.page_slots.borrow().iter() {
            let rel_rot = i32::from(annotate::relative_rotation(view_rot, slot.base_rotation));
            let (css_w, css_h) = state::page_css_size(slot.width_pt, slot.height_pt, rel_rot, zoom);
            let w = css_w.round().max(1.0) as i32;
            let h = css_h.round().max(1.0) as i32;
            slot.drawing.set_content_width(w);
            slot.drawing.set_content_height(h);
            slot.drawing.set_size_request(w, h);
            slot.layout_y.set(y_cursor);
            slot.layout_h.set(f64::from(h));
            slot.drawing.queue_draw();
            y_cursor += f64::from(h) + f64::from(PAGE_GAP);
        }
        self.pages_box.queue_resize();
        self.clamp_horizontal_scroll();
        self.render_visible_pages();
        self.refresh_status();
    }

    fn render_visible_pages(self: &Rc<Self>) {
        let Some(Document::Pdf { path, .. }) = self.document.borrow().clone() else {
            return;
        };
        let Some(pdftoppm) = self.tools.pdftoppm.clone() else {
            self.show_status_error(&missing_tool_message(&["pdftoppm"]));
            return;
        };
        let zoom = self.zoom.get();
        let scale = self.window.window().scale_factor().max(1);
        let dpi = state::render_dpi(zoom, scale);
        let view_rot = self.rotation.get();
        let (start, end) = self.visible_page_range();
        let slots_len = self.page_slots.borrow().len();
        if slots_len == 0 {
            return;
        }
        let token = self.generation.current();
        for idx in start..=end.min(slots_len - 1) {
            let (page, rel_rot, already_ready) = {
                let slots = self.page_slots.borrow();
                let slot = &slots[idx];
                let key = PageKey {
                    page: slot.page,
                    dpi,
                };
                let rel_rot = annotate::relative_rotation(view_rot, slot.base_rotation);
                let ready = slot.rendered_key.get() == Some(key)
                    && slot.rendered_rotation.get() == rel_rot
                    && slot.surface.borrow().is_some();
                (slot.page, rel_rot, ready)
            };
            if already_ready {
                continue;
            }
            let key = PageKey { page, dpi };
            if let Some(bytes) = self.page_cache.borrow_mut().get(&key) {
                self.display_page_png(page, key, &bytes, rel_rot);
                continue;
            }
            if !self.in_flight.borrow_mut().insert(key) {
                continue;
            }
            self.start_loading(&format!("Rendering page {page}…"));
            self.begin_job();
            let tx = self.job_tx.clone();
            let tool = pdftoppm.clone();
            let pdf_path = path.clone();
            std::thread::spawn(move || {
                let result = backend::render_page_png(&tool, &pdf_path, page, dpi);
                let _ = tx.send(JobResult::Page {
                    token,
                    page,
                    dpi,
                    rotation: rel_rot,
                    result,
                });
            });
        }
    }

    fn display_page_png(&self, page: u32, key: PageKey, bytes: &[u8], rel_rot: u16) {
        let Ok(pixbuf) = decode_and_rotate(bytes, rel_rot) else {
            return;
        };
        let Ok(surface) = pixbuf_to_surface(&pixbuf) else {
            return;
        };
        if let Some(slot) = self.page_slots.borrow().get(page.saturating_sub(1) as usize) {
            *slot.surface.borrow_mut() = Some(surface);
            slot.rendered_key.set(Some(key));
            slot.rendered_rotation.set(rel_rot);
            slot.drawing.queue_draw();
        }
    }

    fn begin_job(self: &Rc<Self>) {
        self.pending_jobs.set(self.pending_jobs.get() + 1);
        self.ensure_poll();
    }

    fn ensure_poll(self: &Rc<Self>) {
        if self.poll_source.borrow().is_some() {
            return;
        }
        let weak = Rc::downgrade(self);
        let id = glib::timeout_add_local(Duration::from_millis(JOB_POLL_MS), move || {
            let Some(window) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            window.drain_jobs();
            if window.pending_jobs.get() == 0 {
                *window.poll_source.borrow_mut() = None;
                glib::ControlFlow::Break
            } else {
                glib::ControlFlow::Continue
            }
        });
        *self.poll_source.borrow_mut() = Some(id);
    }

    fn drain_jobs(self: &Rc<Self>) {
        loop {
            let next = self.job_rx.borrow_mut().try_recv();
            match next {
                Ok(result) => {
                    self.pending_jobs
                        .set(self.pending_jobs.get().saturating_sub(1));
                    self.handle_job(result);
                }
                Err(TryRecvError::Empty) | Err(TryRecvError::Disconnected) => break,
            }
        }
    }

    fn handle_job(self: &Rc<Self>, job: JobResult) {
        match job {
            JobResult::Page {
                token,
                page,
                dpi,
                rotation,
                result,
            } => {
                let key = PageKey { page, dpi };
                self.in_flight.borrow_mut().remove(&key);
                if !self.generation.is_current(token) {
                    return;
                }
                match result {
                    Ok(bytes) => {
                        let bytes = Arc::new(bytes);
                        self.page_cache.borrow_mut().insert(key, Arc::clone(&bytes));
                        let expected_rel_rot = self
                            .page_slots
                            .borrow()
                            .get(page.saturating_sub(1) as usize)
                            .map(|slot| {
                                annotate::relative_rotation(self.rotation.get(), slot.base_rotation)
                            })
                            .unwrap_or(rotation);
                        self.display_page_png(page, key, &bytes, expected_rel_rot);
                        if self.in_flight.borrow().is_empty() {
                            self.stop_loading();
                            self.refresh_status();
                        }
                    }
                    Err(error) => {
                        if self.in_flight.borrow().is_empty() {
                            self.show_status_error(&format!("Could not render page {page}: {error}"));
                        }
                    }
                }
            }
            JobResult::TextIndex { token, result } => {
                if !self.generation.is_current(token) {
                    return;
                }
                match result {
                    Ok(pages) => {
                        *self.page_texts.borrow_mut() = Some(pages);
                        self.text_index_error.borrow_mut().take();
                    }
                    Err(error) => {
                        *self.text_index_error.borrow_mut() = Some(error);
                    }
                }
                let query = self.search_entry.text().trim().to_string();
                if !query.is_empty() {
                    self.on_search_changed();
                }
            }
            JobResult::PageText {
                token,
                page,
                result,
            } => {
                if !self.generation.is_current(token) {
                    return;
                }
                match result {
                    Ok(text) => {
                        self.copy_to_clipboard(&text);
                        self.show_status_message(&format!("Copied page {page} text"));
                    }
                    Err(error) => {
                        show_error_dialog(
                            self.window.window(),
                            "Could Not Copy Page Text",
                            &error,
                        );
                    }
                }
            }
            JobResult::PageWords {
                token,
                page,
                result,
            } => {
                if !self.generation.is_current(token) {
                    return;
                }
                if let Ok(words) = result
                    && let Some(slot) = self.page_slots.borrow().get(page.saturating_sub(1) as usize)
                {
                    *slot.words.borrow_mut() = Some(words);
                    slot.drawing.queue_draw();
                }
            }
            JobResult::ExportPdf {
                token,
                output,
                result,
            } => {
                if !self.generation.is_current(token) {
                    return;
                }
                self.stop_loading();
                match result {
                    Ok(()) => {
                        let name = file_name_of(&output);
                        self.show_status_message(&format!("Exported annotated PDF to {name}"));
                    }
                    Err(error) => {
                        self.show_status_error(&error);
                        show_error_dialog(self.window.window(), "Export PDF Failed", &error);
                    }
                }
            }
        }
    }

    fn start_text_index(self: &Rc<Self>, path: PathBuf, tool: PathBuf, token: u64) {
        self.begin_job();
        let tx = self.job_tx.clone();
        std::thread::spawn(move || {
            let result = backend::extract_document_pages(&tool, &path);
            let _ = tx.send(JobResult::TextIndex { token, result });
        });
    }

    fn copy_selection_or_page(self: &Rc<Self>) {
        if let Some(selected) = self.selected_text_string()
            && !selected.is_empty()
        {
            self.copy_to_clipboard(&selected);
            self.show_status_message("Copied selected text");
            return;
        }
        self.copy_page_text();
    }

    fn copy_page_text(self: &Rc<Self>) {
        let Some(doc) = self.document.borrow().clone() else {
            return;
        };
        match doc {
            Document::Text { .. } => {
                let buffer = self.text_view.buffer();
                let text = buffer
                    .text(&buffer.start_iter(), &buffer.end_iter(), false)
                    .to_string();
                self.copy_to_clipboard(&text);
                self.show_status_message("Copied document text");
            }
            Document::Pdf { path, .. } => {
                let Some(tool) = self.tools.pdftotext.clone() else {
                    show_error_dialog(
                        self.window.window(),
                        "Copy Page Text Unavailable",
                        &missing_tool_message(&["pdftotext"]),
                    );
                    return;
                };
                let page = self.page.get();
                let token = self.generation.current();
                self.begin_job();
                let tx = self.job_tx.clone();
                std::thread::spawn(move || {
                    let result = backend::extract_page_text(&tool, &path, page);
                    let _ = tx.send(JobResult::PageText {
                        token,
                        page,
                        result,
                    });
                });
            }
        }
    }

    fn copy_to_clipboard(&self, text: &str) {
        if let Some(display) = gdk::Display::default() {
            let owned = text.to_string();
            display.clipboard().set(&owned);
        }
    }

    fn go_to_page(self: &Rc<Self>, page: u32) {
        let Some(doc) = self.document.borrow().clone() else {
            return;
        };
        let total = doc.page_count();
        if total == 0 {
            return;
        }
        let target = state::clamp_page(page, total);
        self.page.set(target);
        self.update_page_ui();
        if !doc.is_pdf() {
            self.refresh_status();
            return;
        }
        let target_y = self
            .page_slots
            .borrow()
            .get(target.saturating_sub(1) as usize)
            .map(|slot| slot.layout_y.get() + PAGE_MARGIN - 8.0)
            .unwrap_or(0.0)
            .max(0.0);
        self.syncing_scroll.set(true);
        let vadj = self.scrolled.vadjustment();
        let max_scroll = (vadj.upper() - vadj.page_size()).max(0.0);
        vadj.set_value(target_y.min(max_scroll));
        self.syncing_scroll.set(false);
        self.render_visible_pages();
        self.refresh_status();
    }

    fn step_page(self: &Rc<Self>, delta: i32) {
        let Some(doc) = self.document.borrow().clone() else {
            return;
        };
        if !doc.is_pdf() {
            return;
        }
        let total = doc.page_count();
        let current = self.page.get();
        let target = if delta < 0 {
            state::previous_page(current, total)
        } else {
            state::next_page(current, total)
        };
        if target != current {
            self.go_to_page(target);
        } else {
            self.update_page_ui();
        }
    }

    fn go_to_first_page(self: &Rc<Self>) {
        if self.document.borrow().as_ref().is_some_and(Document::is_pdf) {
            self.go_to_page(1);
        }
    }

    fn go_to_last_page(self: &Rc<Self>) {
        let Some(doc) = self.document.borrow().clone() else {
            return;
        };
        if doc.is_pdf() {
            self.go_to_page(doc.page_count());
        }
    }

    fn jump_from_entry(self: &Rc<Self>) {
        let Some(doc) = self.document.borrow().clone() else {
            return;
        };
        if !doc.is_pdf() {
            return;
        }
        let total = doc.page_count();
        match state::parse_page_input(&self.page_entry.text(), total) {
            Some(page) => self.go_to_page(page),
            None => self.page_entry.set_text(&self.page.get().to_string()),
        }
    }

    fn zoom_in(self: &Rc<Self>) {
        if !self.document.borrow().as_ref().is_some_and(Document::is_pdf) {
            return;
        }
        self.fit_mode.set(FitMode::Free);
        self.zoom.set(state::zoom_in(self.zoom.get()));
        self.apply_view();
    }

    fn zoom_out(self: &Rc<Self>) {
        if !self.document.borrow().as_ref().is_some_and(Document::is_pdf) {
            return;
        }
        self.fit_mode.set(FitMode::Free);
        self.zoom.set(state::zoom_out(self.zoom.get()));
        self.apply_view();
    }

    fn reset_zoom(self: &Rc<Self>) {
        if !self.document.borrow().as_ref().is_some_and(Document::is_pdf) {
            return;
        }
        self.fit_mode.set(FitMode::Free);
        self.zoom.set(1.0);
        self.apply_view();
    }

    fn fit_width(self: &Rc<Self>) {
        if !self.document.borrow().as_ref().is_some_and(Document::is_pdf) {
            return;
        }
        self.fit_mode.set(FitMode::FitWidth);
        self.apply_view();
    }

    fn fit_page(self: &Rc<Self>) {
        if !self.document.borrow().as_ref().is_some_and(Document::is_pdf) {
            return;
        }
        self.fit_mode.set(FitMode::FitPage);
        self.apply_view();
    }

    fn rotate_cw(self: &Rc<Self>) {
        if !self.document.borrow().as_ref().is_some_and(Document::is_pdf) {
            return;
        }
        self.rotation.set(state::rotate_clockwise(self.rotation.get()));
        self.apply_view();
    }

    fn open_search(&self) {
        if self.document.borrow().is_none() {
            return;
        }
        self.search_revealer.set_reveal_child(true);
        self.search_entry.grab_focus();
    }

    fn close_search(&self) {
        self.search_revealer.set_reveal_child(false);
        self.search_entry.set_text("");
        self.search_status.set_label("");
        self.search_status.remove_css_class("reader-search-error");
        self.search_pages.borrow_mut().clear();
        self.search_current_index.set(0);
    }

    fn set_search_status(&self, message: &str, error: bool) {
        self.search_status.set_label(message);
        if error {
            self.search_status.add_css_class("reader-search-error");
        } else {
            self.search_status.remove_css_class("reader-search-error");
        }
    }

    fn on_search_changed(self: &Rc<Self>) {
        let query = self.search_entry.text().trim().to_string();
        if query.is_empty() {
            self.search_status.set_label("");
            self.search_status.remove_css_class("reader-search-error");
            self.search_pages.borrow_mut().clear();
            self.search_current_index.set(0);
            return;
        }
        if self.document.borrow().is_none() {
            return;
        }
        if self.page_texts.borrow().is_none() {
            if let Some(error) = self.text_index_error.borrow().clone() {
                self.set_search_status(&error, true);
            } else {
                self.set_search_status("Indexing document text…", false);
            }
            return;
        }
        let result = {
            let texts = self.page_texts.borrow();
            let Some(pages) = texts.as_ref() else {
                return;
            };
            backend::search_document(pages, &query)
        };
        self.apply_search_result(result);
    }

    fn apply_search_result(self: &Rc<Self>, result: backend::SearchResult) {
        *self.search_pages.borrow_mut() = result.pages.clone();
        if result.pages.is_empty() {
            self.search_current_index.set(0);
            self.set_search_status("No matches", false);
            return;
        }
        let current = self.page.get();
        let index = result
            .pages
            .iter()
            .position(|page| *page >= current)
            .unwrap_or(0);
        self.search_current_index.set(index);
        if result.pages[index] != current {
            self.go_to_page(result.pages[index]);
        }
        let match_word = if result.total_matches == 1 {
            "match"
        } else {
            "matches"
        };
        let page_word = if result.pages.len() == 1 {
            "page"
        } else {
            "pages"
        };
        self.set_search_status(
            &format!(
                "{} {} on {} {}",
                result.total_matches,
                match_word,
                result.pages.len(),
                page_word
            ),
            false,
        );
    }

    fn search_step(self: &Rc<Self>, step: i32) {
        let pages = self.search_pages.borrow().clone();
        if pages.is_empty() {
            return;
        }
        let current = self.page.get();
        let length = pages.len() as i32;
        let next_index = match pages.iter().position(|page| *page == current) {
            Some(position) => {
                let offset = if step < 0 { -1 } else { 1 };
                ((position as i32 + offset).rem_euclid(length)) as usize
            }
            None => {
                if step < 0 {
                    pages
                        .iter()
                        .rposition(|page| *page < current)
                        .unwrap_or(pages.len() - 1)
                } else {
                    pages
                        .iter()
                        .position(|page| *page > current)
                        .unwrap_or(0)
                }
            }
        };
        self.search_current_index.set(next_index);
        self.go_to_page(pages[next_index]);
    }
}

fn draw_stroke(
    cr: &cairo::Context,
    stroke: &AnnotationStroke,
    width: f64,
    height: f64,
    disp_w_px: f64,
    rel_rot: u16,
) {
    if stroke.points.is_empty() {
        return;
    }
    cr.save().ok();
    cr.set_line_cap(cairo::LineCap::Round);
    cr.set_line_join(cairo::LineJoin::Round);
    cr.set_line_width((stroke.width_norm * disp_w_px).max(1.0));
    let [r, g, b] = stroke.color;
    match stroke.kind {
        StrokeKind::Highlight => {
            cr.set_operator(cairo::Operator::Multiply);
            cr.set_source_rgba(r, g, b, HIGHLIGHT_ALPHA);
        }
        StrokeKind::Pen => {
            cr.set_operator(cairo::Operator::Over);
            cr.set_source_rgba(r, g, b, 1.0);
        }
    }
    let (x0, y0) = annotate::doc_to_screen_norm(stroke.points[0].0, stroke.points[0].1, rel_rot);
    cr.move_to(x0 * width, y0 * height);
    if stroke.points.len() == 1 {
        cr.line_to(x0 * width, y0 * height);
    } else {
        for &(dx, dy) in &stroke.points[1..] {
            let (sx, sy) = annotate::doc_to_screen_norm(dx, dy, rel_rot);
            cr.line_to(sx * width, sy * height);
        }
    }
    let _ = cr.stroke();
    cr.restore().ok();
}

fn header_icon_button(icon_name: &str, tooltip: &str) -> Button {
    let button = Button::from_icon_name(icon_name);
    button.set_tooltip_text(Some(tooltip));
    button.set_valign(Align::Center);
    button.add_css_class("reader-header-button");
    button.add_css_class(style::FLAT);
    button.update_property(&[gtk::accessible::Property::Label(tooltip)]);
    button
}

fn header_text_button(label: &str, tooltip: &str) -> Button {
    let button = Button::with_label(label);
    button.set_tooltip_text(Some(tooltip));
    button.set_valign(Align::Center);
    button.add_css_class("reader-header-button");
    button.add_css_class(style::FLAT);
    button.update_property(&[gtk::accessible::Property::Label(tooltip)]);
    button
}

fn tool_button(label: &str, tooltip: &str) -> Button {
    let button = Button::with_label(label);
    button.set_tooltip_text(Some(tooltip));
    button.set_valign(Align::Center);
    button.add_css_class("reader-tool-button");
    button.add_css_class(style::FLAT);
    button.update_property(&[gtk::accessible::Property::Label(tooltip)]);
    button
}

fn toolbar_separator() -> gtk::Separator {
    let separator = gtk::Separator::new(Orientation::Vertical);
    separator.add_css_class("reader-tool-separator");
    separator.set_valign(Align::Center);
    separator
}

fn sidebar_info_label(text: &str) -> Label {
    let label = Label::new(Some(text));
    label.set_xalign(0.0);
    label.set_halign(Align::Start);
    label.set_wrap(true);
    label.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    label.set_max_width_chars(26);
    label.add_css_class("reader-info-line");
    label
}

fn set_active(button: &Button, active: bool) {
    if active {
        button.add_css_class("reader-tool-active");
    } else {
        button.remove_css_class("reader-tool-active");
    }
}

fn file_name_of(path: &Path) -> String {
    path.file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("Document")
        .to_string()
}

fn show_error_dialog(parent: &impl IsA<gtk::Window>, title: &str, message: &str) {
    let dialog = TupaiDialog::new(Some(parent), title, 480, 220);
    dialog.window().set_modal(true);
    dialog.set_min_size(420, 180);
    let body = GtkBox::new(Orientation::Vertical, 8);
    body.set_margin_top(8);
    body.set_margin_bottom(8);
    body.set_margin_start(12);
    body.set_margin_end(12);
    let label = Label::new(Some(message));
    label.set_wrap(true);
    label.set_halign(Align::Start);
    label.set_xalign(0.0);
    label.add_css_class("reader-dialog-message");
    body.append(&label);
    dialog.content().append(&body);
    let close = Button::with_label("Close");
    close.add_css_class(style::PRIMARY);
    dialog.add_action(&close);
    let dialog_for_close = dialog.clone();
    close.connect_clicked(move |_| dialog_for_close.close());
    dialog.present();
}

fn decode_and_rotate(bytes: &[u8], rotation_deg: u16) -> Result<Pixbuf, String> {
    let glib_bytes = glib::Bytes::from_owned(bytes.to_vec());
    let stream = gio::MemoryInputStream::from_bytes(&glib_bytes);
    let pixbuf = Pixbuf::from_stream(&stream, None::<&gio::Cancellable>)
        .map_err(|error| format!("Could not decode rendered page image: {error}"))?;
    let rotated = match rotation_deg % 360 {
        0 => Some(pixbuf),
        90 => pixbuf.rotate_simple(PixbufRotation::Clockwise),
        180 => pixbuf.rotate_simple(PixbufRotation::Upsidedown),
        270 => pixbuf.rotate_simple(PixbufRotation::Counterclockwise),
        _ => Some(pixbuf),
    };
    rotated.ok_or_else(|| "Could not rotate rendered page image".to_string())
}

fn pixbuf_to_surface(pixbuf: &Pixbuf) -> Result<cairo::ImageSurface, String> {
    let width = pixbuf.width();
    let height = pixbuf.height();
    let channels = pixbuf.n_channels();
    if width <= 0 || height <= 0 || (channels != 3 && channels != 4) {
        return Err("Rendered page image has invalid dimensions".to_string());
    }
    let width_usize = width as usize;
    let height_usize = height as usize;
    let channels_usize = channels as usize;
    let rowstride = pixbuf.rowstride() as usize;
    let row_bytes = width_usize
        .checked_mul(channels_usize)
        .ok_or_else(|| "Rendered page image is too large".to_string())?;
    if rowstride < row_bytes {
        return Err("Rendered page image has an invalid row stride".to_string());
    }
    let bytes = pixbuf.read_pixel_bytes();
    let data: &[u8] = bytes.as_ref();
    let needed = rowstride
        .checked_mul(height_usize)
        .ok_or_else(|| "Rendered page image is too large".to_string())?;
    if data.len() < needed {
        return Err("Rendered page image data is incomplete".to_string());
    }
    let pixel_bytes = width_usize
        .checked_mul(height_usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| "Rendered page image is too large".to_string())?;
    let mut pixels = vec![0u8; pixel_bytes];
    let mut dest_offset = 0;
    for row in 0..height_usize {
        let source_start = row * rowstride;
        let source_row = &data[source_start..source_start + row_bytes];
        for pixel in source_row.chunks_exact(channels_usize) {
            let alpha = u32::from(if channels_usize == 4 { pixel[3] } else { 255 });
            pixels[dest_offset] = ((u32::from(pixel[2]) * alpha + 127) / 255) as u8;
            pixels[dest_offset + 1] = ((u32::from(pixel[1]) * alpha + 127) / 255) as u8;
            pixels[dest_offset + 2] = ((u32::from(pixel[0]) * alpha + 127) / 255) as u8;
            pixels[dest_offset + 3] = alpha as u8;
            dest_offset += 4;
        }
    }
    let stride = i32::try_from(width_usize * 4)
        .map_err(|_| "Rendered page image is too wide".to_string())?;
    cairo::ImageSurface::create_for_data(pixels, cairo::Format::ARgb32, width, height, stride)
        .map_err(|error| format!("Could not prepare rendered page image: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
    use std::time::{Instant, SystemTime, UNIX_EPOCH};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct Fixture {
        dir: PathBuf,
        recent: PathBuf,
        settings: PathBuf,
        config: PathBuf,
    }

    impl Fixture {
        fn new(tag: &str) -> Self {
            let nonce = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0);
            let dir = std::env::temp_dir().join(format!(
                "delima-reader-ui-{tag}-{}-{nonce}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).expect("temp dir");
            let config = dir.join("appearance.conf");
            Self {
                recent: dir.join("reader-recent.conf"),
                settings: dir.join("reader.conf"),
                config,
                dir,
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn build_window(tag: &str, initial: Option<&Path>) -> (Rc<ReaderWindow>, Fixture) {
        let fixture = Fixture::new(tag);
        let theme = ThemeManager::install_with_path(fixture.config.clone());
        let count = TEST_COUNTER.fetch_add(1, AtomicOrdering::Relaxed);
        let application = gtk::Application::builder()
            .application_id(format!("io.delima.DelimaReaderTest{count}"))
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        let _ = application.register(gio::Cancellable::NONE);
        let window = ReaderWindow::new_with_paths(
            &application,
            &theme,
            initial,
            fixture.recent.clone(),
            fixture.settings.clone(),
        );
        (window, fixture)
    }

    fn button_text(button: &Button) -> String {
        button
            .child()
            .and_then(|child| child.downcast::<Label>().ok())
            .map(|label| label.text().to_string())
            .unwrap_or_default()
    }

    fn pump_until(mut predicate: impl FnMut() -> bool, timeout: Duration) -> bool {
        let context = glib::MainContext::default();
        let deadline = Instant::now() + timeout;
        while !predicate() {
            while context.pending() {
                let _ = context.iteration(false);
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        true
    }

    fn minimal_pdf() -> Vec<u8> {
        let content = b"BT /F1 18 Tf 72 720 Td (Hello Reader) Tj ET";
        let objects: Vec<Vec<u8>> = vec![
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>".to_vec(),
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
            [
                format!("<< /Length {} >>\nstream\n", content.len()).as_bytes(),
                content,
                b"\nendstream",
            ]
            .concat(),
        ];
        let mut pdf = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::with_capacity(objects.len());
        for (index, object) in objects.iter().enumerate() {
            offsets.push(pdf.len());
            pdf.extend_from_slice(format!("{} 0 obj\n", index + 1).as_bytes());
            pdf.extend_from_slice(object);
            pdf.extend_from_slice(b"\nendobj\n");
        }
        let xref_offset = pdf.len();
        pdf.extend_from_slice(format!("xref\n0 {}\n", objects.len() + 1).as_bytes());
        pdf.extend_from_slice(b"0000000000 65535 f \n");
        for offset in offsets {
            pdf.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
        }
        pdf.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_offset}\n%%EOF\n",
                objects.len() + 1
            )
            .as_bytes(),
        );
        pdf
    }

    #[gtk::test]
    fn stylesheet_parses_without_errors() {
        if gtk::init().is_err() || gdk::Display::default().is_none() {
            return;
        }
        let provider = CssProvider::new();
        let errors: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let sink = Rc::clone(&errors);
        provider.connect_parsing_error(move |_, _section, error| {
            sink.borrow_mut().push(error.to_string());
        });
        provider.load_from_string(APP_CSS);
        assert!(
            errors.borrow().is_empty(),
            "CSS parse errors: {:?}",
            errors.borrow()
        );
        assert!(!APP_CSS.contains(concat!("#3584", "e4")), "no hard-coded stock blue");
        assert!(
            !APP_CSS.contains(concat!("*:focus", "-visible")),
            "no global focus override"
        );
    }

    #[gtk::test]
    fn empty_window_builds_tupai_empty_state() {
        if gtk::init().is_err() || gdk::Display::default().is_none() {
            return;
        }
        let (window, _fixture) = build_window("empty", None);
        assert_eq!(window.stack.visible_child_name().as_deref(), Some("empty"));
        assert_eq!(window.empty_title.text(), "Open a Document");
        assert_eq!(window.page_total_label.text(), "/ 0");
        assert!(!window.prev_button.is_sensitive());
        assert!(!window.next_button.is_sensitive());
        assert!(!window.page_entry.is_sensitive());
        assert!(!window.sidebar_button.is_sensitive());
        assert!(!window.find_button.is_sensitive());
        assert!(!window.copy_button.is_sensitive());
        assert!(!window.export_button.is_sensitive());
        assert_eq!(button_text(&window.zoom_label), "100%");
        assert_eq!(window.window.window().title().as_deref(), Some("Reader"));
        assert_eq!(APP_NAME, "Reader");
        assert!(!window.search_revealer.reveals_child());
    }

    #[gtk::test]
    fn opens_text_document_updates_recent_and_search() {
        if gtk::init().is_err() || gdk::Display::default().is_none() {
            return;
        }
        let fixture = Fixture::new("text");
        let text_path = fixture.dir.join("notes.md");
        std::fs::write(&text_path, b"# Reader notes\n\nhello world\nhello again\n")
            .expect("fixture");
        let theme = ThemeManager::install_with_path(fixture.config.clone());
        let count = TEST_COUNTER.fetch_add(1, AtomicOrdering::Relaxed);
        let application = gtk::Application::builder()
            .application_id(format!("io.delima.DelimaReaderTest{count}"))
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        let _ = application.register(gio::Cancellable::NONE);
        let window = ReaderWindow::new_with_paths(
            &application,
            &theme,
            Some(&text_path),
            fixture.recent.clone(),
            fixture.settings.clone(),
        );
        window.present();
        assert_eq!(window.stack.visible_child_name().as_deref(), Some("text"));
        assert_eq!(window.page_total_label.text(), "/ 1");
        let buffer = window.text_view.buffer();
        let content = buffer
            .text(&buffer.start_iter(), &buffer.end_iter(), false)
            .to_string();
        assert!(content.contains("hello world"));
        assert!(window.find_button.is_sensitive());
        assert!(window.copy_button.is_sensitive());
        assert!(window.sidebar_button.is_sensitive());
        assert!(!window.zoom_in_button.is_sensitive());
        assert!(!window.rotate_button.is_sensitive());
        assert!(!window.prev_button.is_sensitive());
        assert!(!window.next_button.is_sensitive());
        assert!(!window.export_button.is_sensitive());
        assert!(window.window.window().title().unwrap().starts_with("Reader — "));

        assert_eq!(state::load_recent_from(&fixture.recent), vec![text_path.clone()]);
        assert_eq!(
            state::load_settings(&fixture.settings).last_dir,
            Some(fixture.dir.clone())
        );

        window.open_search();
        assert!(window.search_revealer.reveals_child());
        window.search_entry.set_text("hello");
        pump_until(
            || window.search_status.text().contains("2 matches"),
            Duration::from_secs(1),
        );
        assert_eq!(window.search_status.text(), "2 matches on 1 page");
        window.search_entry.set_text("absent");
        assert!(pump_until(
            || window.search_status.text() == "No matches",
            Duration::from_secs(1)
        ));
        window.close_search();
        assert!(!window.search_revealer.reveals_child());

        window.toggle_sidebar();
        assert!(window.sidebar_visible.get());
        assert!(window.sidebar_button.has_css_class("reader-tool-active"));
        window.toggle_sidebar();
        assert!(!window.sidebar_visible.get());
        assert!(!window.sidebar_button.has_css_class("reader-tool-active"));
    }

    #[gtk::test]
    fn missing_or_unsupported_file_reports_clear_error() {
        if gtk::init().is_err() || gdk::Display::default().is_none() {
            return;
        }
        let (window, fixture) = build_window("missing", None);
        window.open_path(fixture.dir.join("does-not-exist.pdf"));
        assert_eq!(window.stack.visible_child_name().as_deref(), Some("empty"));
        assert_eq!(window.empty_title.text(), "Could Not Open Document");
        assert!(window.empty_subtitle.text().contains("does not exist"));

        let unsupported = fixture.dir.join("image.png");
        std::fs::write(&unsupported, b"not supported").expect("fixture");
        window.open_path(unsupported);
        assert!(window.empty_subtitle.text().contains("not a supported document"));
        assert!(window.document.borrow().is_none());
    }

    #[gtk::test]
    fn opens_pdf_renders_page_supports_navigation_zoom_rotate_annotate_and_search() {
        if gtk::init().is_err() || gdk::Display::default().is_none() {
            return;
        }
        if Tools::detect().require_pdf().is_err() {
            return;
        }
        let fixture = Fixture::new("pdf");
        let pdf_path = fixture.dir.join("book.pdf");
        std::fs::write(&pdf_path, minimal_pdf()).expect("fixture");
        let theme = ThemeManager::install_with_path(fixture.config.clone());
        let count = TEST_COUNTER.fetch_add(1, AtomicOrdering::Relaxed);
        let application = gtk::Application::builder()
            .application_id(format!("io.delima.DelimaReaderTest{count}"))
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        let _ = application.register(gio::Cancellable::NONE);
        let window = ReaderWindow::new_with_paths(
            &application,
            &theme,
            Some(&pdf_path),
            fixture.recent.clone(),
            fixture.settings.clone(),
        );
        window.present();
        assert_eq!(window.stack.visible_child_name().as_deref(), Some("viewer"));
        assert_eq!(window.page_total_label.text(), "/ 1");
        assert_eq!(window.page_entry.text(), "1");
        assert!(window.page_entry.is_sensitive());
        assert!(window.zoom_in_button.is_sensitive());
        assert!(window.fit_width_button.is_sensitive());
        assert!(window.fit_page_button.is_sensitive());
        assert!(window.rotate_button.is_sensitive());
        assert!(window.find_button.is_sensitive());
        assert!(window.copy_button.is_sensitive());
        assert!(window.export_button.is_sensitive());
        assert!(!window.prev_button.is_sensitive());
        assert!(!window.next_button.is_sensitive());

        // Background render fills the first page slot.
        assert!(
            pump_until(
                || window
                    .page_slots
                    .borrow()
                    .first()
                    .is_some_and(|slot| slot.surface.borrow().is_some())
                    && window.status_label.text().contains("Page 1 of 1"),
                Duration::from_secs(5)
            ),
            "page did not render"
        );
        assert!(window.page_cache.borrow().len() >= 1);
        assert!(button_text(&window.zoom_label).ends_with('%'));

        // Zoom, fit and rotation keep the view coherent.
        let before_zoom = window.zoom.get();
        window.zoom_in();
        let zoomed_in = window.zoom.get();
        assert!(zoomed_in > before_zoom);
        assert_eq!(window.fit_mode.get(), FitMode::Free);
        window.zoom_out();
        assert!(window.zoom.get() < zoomed_in);
        window.fit_width();
        assert_eq!(window.fit_mode.get(), FitMode::FitWidth);
        window.fit_page();
        assert_eq!(window.fit_mode.get(), FitMode::FitPage);
        window.reset_zoom();
        assert_eq!(window.zoom.get(), 1.0);
        assert_eq!(button_text(&window.zoom_label), "100%");
        window.rotate_cw();
        assert_eq!(window.rotation.get(), 90);
        window.rotate_cw();
        assert_eq!(window.rotation.get(), 180);
        window.rotate_cw();
        window.rotate_cw();
        assert_eq!(window.rotation.get(), 0);

        // Annotation tools and undo update toolbar state.
        window.set_tool_mode(ToolMode::Highlight);
        assert_eq!(window.tool_mode.get(), ToolMode::Highlight);
        window.annotations.borrow_mut().push(AnnotationStroke {
            page: 1,
            kind: StrokeKind::Highlight,
            color: HIGHLIGHT_COLORS[0].1,
            width_norm: DEFAULT_HIGHLIGHT_WIDTH_NORM,
            points: vec![(0.1, 0.1), (0.4, 0.1)],
        });
        window.refresh_annotation_ui();
        assert!(window.undo_button.is_sensitive());
        assert!(window.clear_page_button.is_sensitive());
        assert_eq!(window.annotation_count_label.text(), "1 mark");
        assert!(window.undo_annotation());
        assert!(!window.undo_button.is_sensitive());

        // Word-level text selection resolves from pdftotext -bbox-layout.
        window.ensure_page_words(1);
        assert!(
            pump_until(
                || window
                    .page_slots
                    .borrow()
                    .first()
                    .is_some_and(|slot| slot.words.borrow().is_some()),
                Duration::from_secs(5)
            ),
            "bbox words did not load"
        );
        *window.selection.borrow_mut() = Some(TextSelection {
            page: 1,
            start: (0.05, 0.05),
            end: (0.5, 0.15),
        });
        let selected = window.selected_text_string().unwrap_or_default();
        assert!(selected.contains("Hello"), "selected: {selected}");

        // Page entry accepts valid input and rejects junk.
        window.page_entry.set_text("5");
        window.jump_from_entry();
        assert_eq!(window.page.get(), 1);
        assert_eq!(window.page_entry.text(), "1");

        // Text index lands and search finds the page.
        assert!(
            pump_until(
                || window.page_texts.borrow().is_some(),
                Duration::from_secs(5)
            ),
            "text index did not arrive"
        );
        window.open_search();
        window.search_entry.set_text("reader");
        assert!(pump_until(
            || window.search_status.text() == "1 match on 1 page",
            Duration::from_secs(1)
        ));
        assert_eq!(window.search_pages.borrow().as_slice(), &[1]);
        window.search_entry.set_text("absent");
        assert!(pump_until(
            || window.search_status.text() == "No matches",
            Duration::from_secs(1)
        ));
        window.close_search();

        // Sidebar toggles and lists the page without losing horizontal centering.
        window.toggle_sidebar();
        assert_eq!(window.page_rows.borrow().len(), 1);
        assert!(window.sidebar_visible.get());
        window.toggle_sidebar();
        assert!(!window.sidebar_visible.get());

        // Copy-page-text runs through pdftotext.
        window.copy_page_text();
        assert!(
            pump_until(
                || window.status_label.text().contains("Copied page 1"),
                Duration::from_secs(5)
            ),
            "copy text did not complete"
        );
    }
}
