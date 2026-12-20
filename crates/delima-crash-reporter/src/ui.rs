//! Tupai GTK4 interface for `delima-crash-reporter`.
//!
//! The window is a local-only diagnostic viewer: a sidebar lists recent crashes
//! from `coredumpctl` (or realistic mock samples), the main column shows the
//! selected crash summary and formatted technical report, and the action bar
//! copies/saves the report or opens the local log location. No network upload
//! path exists here.

use std::cell::{Cell, RefCell};
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use gtk::gdk;
use gtk::gio;
use gtk::glib;
use gtk::prelude::*;
use gtk::{
    Align, Box as GtkBox, Button, CssProvider, Grid, Label, ListBox, ListBoxRow, Orientation,
    PolicyType, ScrolledWindow, SearchEntry, SelectionMode, TextView, WrapMode,
};
use tupai::{
    TupaiCard, TupaiFileFilter, TupaiFilePicker, TupaiFilePickerMode, TupaiSidebar, TupaiWindow,
    style,
};

use crate::APP_NAME;
use crate::cli::CliOptions;
use crate::discovery::{
    CrashQuery, fetch_info_blocking, filter_entries, load_report_file, mock_entries,
    spawn_blocking_local,
};
use crate::model::{CrashEntry, CrashSource};
use crate::report::{ReportContext, format_report};

/// Stylesheet scoped under `.crash-*` classes, using Tupai `@cr_*` tokens.
pub const APP_CSS: &str = include_str!("style.css");

thread_local! {
    static STYLE_INSTALLED: Cell<bool> = const { Cell::new(false) };
}

/// Installs the Crash Reporter stylesheet above Tupai's provider priority.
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

/// Startup state handed from CLI parsing to the window.
#[derive(Clone, Debug, Default)]
pub struct StartupOptions {
    /// PID/unit/executable filter supplied on the command line.
    pub query: CrashQuery,
    /// Standalone report file supplied with `--file`.
    pub report_file: Option<PathBuf>,
    /// Test/mock override; `None` respects [`delima_system::mock`].
    pub force_mock: Option<bool>,
}

impl StartupOptions {
    /// Build startup options from parsed CLI arguments.
    #[must_use]
    pub fn from_cli(options: &CliOptions) -> Self {
        Self {
            query: CrashQuery {
                pid: options.pid,
                unit: options.unit.clone(),
                exe: options.exe.clone(),
            },
            report_file: options.file.clone(),
            force_mock: None,
        }
    }
}

struct SummaryLabels {
    executable: Label,
    pid_uid: Label,
    signal: Label,
    timestamp: Label,
    unit_app: Label,
    core: Label,
}

struct State {
    entries: Vec<CrashEntry>,
    visible: Vec<CrashEntry>,
    search: String,
    selected: Option<CrashEntry>,
    report_text: String,
}

struct Inner {
    window: TupaiWindow,
    search: SearchEntry,
    list: ListBox,
    refresh_button: Button,
    summary: SummaryLabels,
    report_view: TextView,
    status_label: Label,
    copy_button: Button,
    save_button: Button,
    open_logs_button: Button,
    state: RefCell<State>,
    startup_query: CrashQuery,
    mock: bool,
    generation: Cell<u64>,
    detail_generation: Cell<u64>,
    list_updating: Cell<bool>,
}

/// The Crash Reporter application window.
#[derive(Clone)]
pub struct CrashReporterWindow {
    inner: Rc<Inner>,
}

fn summary_value_label() -> Label {
    let label = Label::new(Some("—"));
    label.set_xalign(0.0);
    label.set_hexpand(true);
    label.set_selectable(true);
    label.set_wrap(true);
    label.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    label.add_css_class("crash-summary-value");
    label
}

fn summary_key_label(text: &str) -> Label {
    let label = Label::new(Some(text));
    label.set_xalign(0.0);
    label.set_valign(Align::Start);
    label.add_css_class("crash-summary-key");
    label
}

fn summary_row(grid: &Grid, row: i32, key: &str, value: &Label) {
    let key = summary_key_label(key);
    grid.attach(&key, 0, row, 1, 1);
    grid.attach(value, 1, row, 1, 1);
}

fn build_crash_row(entry: &CrashEntry) -> ListBoxRow {
    let row = ListBoxRow::new();
    row.add_css_class("crash-row");

    let outer = GtkBox::new(Orientation::Vertical, 2);
    outer.set_margin_top(6);
    outer.set_margin_bottom(6);
    outer.set_margin_start(8);
    outer.set_margin_end(8);

    let top = GtkBox::new(Orientation::Horizontal, 6);
    let app = Label::new(Some(&entry.app_name()));
    app.add_css_class("crash-row-app");
    app.set_xalign(0.0);
    app.set_hexpand(true);
    app.set_ellipsize(gtk::pango::EllipsizeMode::End);
    let signal = Label::new(Some(&entry.signal_label()));
    signal.add_css_class("crash-row-signal");
    signal.set_xalign(1.0);
    top.append(&app);
    top.append(&signal);

    let bottom = GtkBox::new(Orientation::Horizontal, 6);
    let timestamp = Label::new(Some(if entry.timestamp.trim().is_empty() {
        "unknown time"
    } else {
        entry.timestamp.trim()
    }));
    timestamp.add_css_class("crash-row-meta");
    timestamp.set_xalign(0.0);
    timestamp.set_hexpand(true);
    timestamp.set_ellipsize(gtk::pango::EllipsizeMode::End);
    timestamp.set_tooltip_text(Some(&entry.timestamp));
    let pid = Label::new(Some(&match entry.pid {
        Some(pid) => format!("PID {pid}"),
        None => "PID —".to_string(),
    }));
    pid.add_css_class("crash-row-pid");
    pid.set_xalign(1.0);
    bottom.append(&timestamp);
    bottom.append(&pid);

    outer.append(&top);
    outer.append(&bottom);
    row.set_child(Some(&outer));
    row
}

fn plural_records(count: usize) -> String {
    format!(
        "{count} crash record{}",
        if count == 1 { "" } else { "s" }
    )
}

fn sanitize_filename_part(input: &str) -> String {
    let mut out = String::new();
    for ch in input.chars() {
        if out.len() >= 32 {
            break;
        }
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch);
        } else if !out.ends_with('_') {
            out.push('_');
        }
    }
    let trimmed = out.trim_matches('_').to_string();
    if trimmed.is_empty() {
        "unknown".to_string()
    } else {
        trimmed
    }
}

/// Suggested filename for exported reports.
#[must_use]
pub fn suggested_report_name(entry: Option<&CrashEntry>) -> String {
    let pid = entry
        .and_then(|entry| entry.pid)
        .map(|pid| pid.to_string())
        .unwrap_or_else(|| "unknown".to_string());
    let app = entry
        .map(CrashEntry::app_name)
        .map(|name| sanitize_filename_part(&name))
        .unwrap_or_else(|| "report".to_string());
    format!("crash-report-{app}-{pid}.txt")
}

fn same_record(left: &CrashEntry, right: &CrashEntry) -> bool {
    left.source == right.source
        && left.pid == right.pid
        && left.timestamp == right.timestamp
        && left.executable == right.executable
}

impl CrashReporterWindow {
    /// Builds the window and starts loading crash records.
    pub fn new(application: &impl IsA<gtk::Application>, options: &StartupOptions) -> Self {
        let mock = options.force_mock.unwrap_or_else(delima_system::mock);
        let window = TupaiWindow::new(application, APP_NAME);
        window.set_header_title_visible(false);
        window.content().set_spacing(0);

        // Sidebar: brand, search + refresh, crash list.
        let sidebar = TupaiSidebar::new();
        sidebar.add_brand(APP_NAME, "Diagnostics");
        sidebar.add_heading("Recent Crashes");

        let sidebar_body = GtkBox::new(Orientation::Vertical, 6);
        sidebar_body.set_margin_top(4);
        sidebar_body.set_margin_bottom(4);
        sidebar_body.set_margin_start(8);
        sidebar_body.set_margin_end(8);

        let search = SearchEntry::new();
        search.add_css_class("crash-search");
        search.set_placeholder_text(Some("Filter crashes"));
        search.set_hexpand(true);
        search.set_tooltip_text(Some("Filter crashes by app, signal, PID, unit or time"));

        let refresh_button = Button::with_label("Refresh");
        refresh_button.add_css_class(style::SECONDARY);
        refresh_button.set_halign(Align::Fill);
        refresh_button.set_tooltip_text(Some("Reload crash records from local coredumpctl/journal"));
        refresh_button.update_property(&[gtk::accessible::Property::Label("Refresh crash list")]);

        let list = ListBox::new();
        list.add_css_class("crash-list");
        list.set_selection_mode(SelectionMode::Single);
        list.set_activate_on_single_click(true);
        list.set_hexpand(true);
        list.set_vexpand(true);

        let list_scroll = ScrolledWindow::builder()
            .overlay_scrolling(false)
            .hscrollbar_policy(PolicyType::Never)
            .vscrollbar_policy(PolicyType::Automatic)
            .hexpand(true)
            .vexpand(true)
            .child(&list)
            .build();

        sidebar_body.append(&search);
        sidebar_body.append(&refresh_button);
        sidebar_body.append(&list_scroll);
        sidebar.set_body(&sidebar_body);
        window.set_sidebar(&sidebar);

        // Main column.
        let main = GtkBox::new(Orientation::Vertical, 10);
        main.add_css_class("crash-main");
        main.set_margin_top(14);
        main.set_margin_bottom(14);
        main.set_margin_start(14);
        main.set_margin_end(14);
        main.set_hexpand(true);
        main.set_vexpand(true);

        // Action bar: copy, save, open logs + status feedback.
        let action_bar = GtkBox::new(Orientation::Horizontal, 8);
        action_bar.add_css_class("crash-action-bar");
        let copy_button = Button::with_label("Copy Report");
        copy_button.add_css_class(style::PRIMARY);
        copy_button.set_tooltip_text(Some("Copy the formatted technical report to the clipboard"));
        copy_button.set_sensitive(false);
        let save_button = Button::with_label("Save Report…");
        save_button.add_css_class(style::SECONDARY);
        save_button.set_tooltip_text(Some("Export the report to a local text file"));
        save_button.set_sensitive(false);
        let open_logs_button = Button::with_label("Open Logs");
        open_logs_button.add_css_class(style::SECONDARY);
        open_logs_button.set_tooltip_text(Some("Open the local journal/coredump log location"));
        action_bar.append(&copy_button);
        action_bar.append(&save_button);
        action_bar.append(&open_logs_button);

        let status_label = Label::new(Some("Ready"));
        status_label.add_css_class("crash-status");
        status_label.set_hexpand(true);
        status_label.set_halign(Align::End);
        status_label.set_ellipsize(gtk::pango::EllipsizeMode::End);
        status_label.set_tooltip_text(Some("Local diagnostic view"));
        status_label.update_property(&[gtk::accessible::Property::Label("Status")]);
        action_bar.append(&status_label);

        // Summary card.
        let summary_card = TupaiCard::new();
        summary_card.widget().add_css_class("crash-summary-card");
        let summary_title = Label::new(Some("Crash Summary"));
        summary_title.add_css_class("crash-section-title");
        summary_title.set_xalign(0.0);
        summary_card.add(&summary_title);

        let grid = Grid::new();
        grid.set_column_spacing(12);
        grid.set_row_spacing(6);
        grid.set_hexpand(true);
        let executable = summary_value_label();
        let pid_uid = summary_value_label();
        let signal = summary_value_label();
        let timestamp = summary_value_label();
        let unit_app = summary_value_label();
        let core = summary_value_label();
        summary_row(&grid, 0, "Executable", &executable);
        summary_row(&grid, 1, "PID / UID", &pid_uid);
        summary_row(&grid, 2, "Signal", &signal);
        summary_row(&grid, 3, "Timestamp", &timestamp);
        summary_row(&grid, 4, "Unit / Desktop App", &unit_app);
        summary_row(&grid, 5, "Core status", &core);
        summary_card.add(&grid);

        // Technical report viewer.
        let report_header = GtkBox::new(Orientation::Horizontal, 8);
        let report_title = Label::new(Some("Technical Report"));
        report_title.add_css_class("crash-section-title");
        report_title.set_xalign(0.0);
        report_title.set_hexpand(true);
        let report_hint = Label::new(Some("Monospace · selectable"));
        report_hint.add_css_class("crash-caption");
        report_hint.set_xalign(1.0);
        report_header.append(&report_title);
        report_header.append(&report_hint);

        let report_view = TextView::new();
        report_view.set_monospace(true);
        report_view.set_editable(false);
        report_view.set_cursor_visible(false);
        report_view.set_wrap_mode(WrapMode::None);
        report_view.set_left_margin(10);
        report_view.set_right_margin(10);
        report_view.set_top_margin(8);
        report_view.set_bottom_margin(8);
        report_view.set_hexpand(true);
        report_view.set_vexpand(true);
        report_view.add_css_class("crash-report-view");
        let report_scroll = ScrolledWindow::builder()
            .hscrollbar_policy(PolicyType::Automatic)
            .vscrollbar_policy(PolicyType::Automatic)
            .hexpand(true)
            .vexpand(true)
            .min_content_height(140)
            .child(&report_view)
            .build();
        report_scroll.add_css_class("crash-report-scroll");

        let privacy_label = Label::new(Some(
            "Local diagnostics only — reports stay on this device and are never uploaded automatically.",
        ));
        privacy_label.add_css_class("crash-privacy");
        privacy_label.set_xalign(0.0);
        privacy_label.set_wrap(true);
        privacy_label.set_selectable(false);
        privacy_label.update_property(&[gtk::accessible::Property::Label(
            "Local diagnostics only. Reports are never uploaded automatically.",
        )]);

        main.append(&action_bar);
        main.append(summary_card.widget());
        main.append(&report_header);
        main.append(&report_scroll);
        main.append(&privacy_label);
        // Wrapped summary values can request thousands of pixels at the
        // column's minimum width. Keep that height local to the viewport.
        let details = ScrolledWindow::builder()
            .hscrollbar_policy(PolicyType::Never)
            .vscrollbar_policy(PolicyType::Automatic)
            .vexpand(true)
            .child(&main)
            .build();
        window.content().append(&details);

        let summary = SummaryLabels {
            executable,
            pid_uid,
            signal,
            timestamp,
            unit_app,
            core,
        };

        let inner = Rc::new(Inner {
            window,
            search,
            list,
            refresh_button,
            summary,
            report_view,
            status_label,
            copy_button,
            save_button,
            open_logs_button,
            state: RefCell::new(State {
                entries: Vec::new(),
                visible: Vec::new(),
                search: String::new(),
                selected: None,
                report_text: String::new(),
            }),
            startup_query: options.query.clone(),
            mock,
            generation: Cell::new(0),
            detail_generation: Cell::new(0),
            list_updating: Cell::new(false),
        });
        inner.wire();
        inner.load_initial(options);
        Self { inner }
    }

    /// The underlying Tupai window.
    #[must_use]
    pub fn window(&self) -> &TupaiWindow {
        &self.inner.window
    }

    /// Shows the window.
    pub fn present(&self) {
        self.inner.window.present();
    }
}

impl Inner {
    fn wire(self: &Rc<Self>) {
        {
            let weak = Rc::downgrade(self);
            self.refresh_button.connect_clicked(move |_| {
                if let Some(this) = weak.upgrade() {
                    this.refresh(true);
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.search.connect_search_changed(move |entry| {
                if let Some(this) = weak.upgrade() {
                    this.set_filter(&entry.text());
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.list.connect_row_selected(move |_, row| {
                let Some(this) = weak.upgrade() else {
                    return;
                };
                if this.list_updating.get() {
                    return;
                }
                let Some(row) = row else {
                    return;
                };
                let index = row.index();
                if index >= 0 {
                    this.select_visible_index(index as usize, true);
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.copy_button.connect_clicked(move |_| {
                if let Some(this) = weak.upgrade() {
                    this.copy_report();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.save_button.connect_clicked(move |_| {
                if let Some(this) = weak.upgrade() {
                    this.save_report();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.open_logs_button.connect_clicked(move |_| {
                if let Some(this) = weak.upgrade() {
                    this.open_logs();
                }
            });
        }
    }

    fn load_initial(self: &Rc<Self>, options: &StartupOptions) {
        let mut initial: Vec<CrashEntry> = Vec::new();
        let mut status: Option<(String, bool)> = None;
        if let Some(path) = options.report_file.as_deref() {
            match load_report_file(path) {
                Ok(entry) => initial.push(entry),
                Err(error) => status = Some((format!("Could not open report: {error}"), true)),
            }
        }
        if self.mock {
            let mocks = mock_entries(&self.startup_query);
            let count = mocks.len();
            initial.extend(mocks);
            self.apply_entries(initial, options.query.pid, true);
            if status.is_none() {
                status = Some((
                    format!("Loaded {} (mock mode)", plural_records(count)),
                    false,
                ));
            }
            if let Some((message, is_error)) = status {
                self.set_status(&message, is_error);
            }
            return;
        }
        if initial.is_empty() {
            self.apply_entries(Vec::new(), options.query.pid, false);
        } else {
            self.apply_entries(initial, None, true);
            if let Some((message, is_error)) = status {
                self.set_status(&message, is_error);
            }
        }
        self.refresh(false);
    }

    fn refresh(self: &Rc<Self>, user_initiated: bool) {
        if self.mock {
            let mut entries: Vec<CrashEntry> = self
                .state
                .borrow()
                .entries
                .iter()
                .filter(|entry| entry.source == CrashSource::StandaloneReport)
                .cloned()
                .collect();
            let mocks = mock_entries(&self.startup_query);
            let count = mocks.len();
            entries.extend(mocks);
            let (preferred_pid, prefer_standalone) = {
                let state = self.state.borrow();
                (
                    state.selected.as_ref().and_then(|entry| entry.pid),
                    state
                        .selected
                        .as_ref()
                        .is_some_and(|entry| entry.source == CrashSource::StandaloneReport),
                )
            };
            self.apply_entries(entries, preferred_pid, prefer_standalone);
            self.set_status(
                &format!("Refreshed {} (mock mode)", plural_records(count)),
                false,
            );
            return;
        }

        let query = self.startup_query.clone();
        let preferred_pid = self
            .state
            .borrow()
            .selected
            .as_ref()
            .and_then(|entry| entry.pid)
            .or(query.pid);
        let generation = self.generation.get().wrapping_add(1);
        self.generation.set(generation);
        self.set_status(
            if user_initiated {
                "Refreshing crash records…"
            } else {
                "Loading crash records…"
            },
            false,
        );
        let weak = Rc::downgrade(self);
        let worker_query = query.clone();
        spawn_blocking_local(
            move || crate::discovery::collect_host(&worker_query),
            move |result| {
                let Some(this) = weak.upgrade() else {
                    return;
                };
                if this.generation.get() != generation {
                    return;
                }
                match result {
                    Ok(found) => {
                        let mut entries: Vec<CrashEntry> = this
                            .state
                            .borrow()
                            .entries
                            .iter()
                            .filter(|entry| entry.source == CrashSource::StandaloneReport)
                            .cloned()
                            .collect();
                        let count = found.len();
                        entries.extend(found);
                        this.apply_entries(entries, preferred_pid, false);
                        this.set_status(
                            &format!(
                                "Loaded {} from coredumpctl/journal",
                                plural_records(count)
                            ),
                            false,
                        );
                    }
                    Err(error) => {
                        this.set_status(&format!("Could not read crash records: {error}"), true);
                    }
                }
            },
        );
    }

    fn set_filter(self: &Rc<Self>, text: &str) {
        {
            let mut state = self.state.borrow_mut();
            if state.search == text {
                return;
            }
            state.search = text.to_string();
        }
        let preferred_pid = self
            .state
            .borrow()
            .selected
            .as_ref()
            .and_then(|entry| entry.pid);
        self.rebuild_visible(preferred_pid, false);
    }

    fn apply_entries(
        self: &Rc<Self>,
        entries: Vec<CrashEntry>,
        preferred_pid: Option<u32>,
        prefer_standalone: bool,
    ) {
        {
            let mut state = self.state.borrow_mut();
            state.entries = entries;
            state.selected = None;
        }
        self.rebuild_visible(preferred_pid, prefer_standalone);
    }

    fn rebuild_visible(
        self: &Rc<Self>,
        preferred_pid: Option<u32>,
        prefer_standalone: bool,
    ) {
        let visible = {
            let mut state = self.state.borrow_mut();
            state.visible = filter_entries(&state.entries, &state.search);
            state.visible.clone()
        };
        self.rebuild_list(&visible, preferred_pid, prefer_standalone);
    }

    fn rebuild_list(
        self: &Rc<Self>,
        visible: &[CrashEntry],
        preferred_pid: Option<u32>,
        prefer_standalone: bool,
    ) {
        self.list_updating.set(true);
        self.list.remove_all();
        let mut rows = Vec::with_capacity(visible.len());
        for entry in visible {
            let row = build_crash_row(entry);
            self.list.append(&row);
            rows.push(row);
        }
        let target = if prefer_standalone {
            visible
                .iter()
                .position(|entry| entry.source == CrashSource::StandaloneReport)
        } else {
            None
        }
        .or_else(|| {
            preferred_pid.and_then(|pid| visible.iter().position(|entry| entry.pid == Some(pid)))
        })
        .or_else(|| if visible.is_empty() { None } else { Some(0) });
        if let Some(row) = target.and_then(|index| rows.get(index)) {
            self.list.select_row(Some(row));
        }
        self.list_updating.set(false);

        if let Some(index) = target {
            self.select_visible_index(index, true);
        } else {
            self.show_empty();
        }
    }

    fn select_visible_index(self: &Rc<Self>, index: usize, fetch_detail: bool) {
        let Some(entry) = self.state.borrow().visible.get(index).cloned() else {
            return;
        };
        let existing = self.state.borrow().selected.clone();
        if existing.as_ref().is_some_and(|current| current == &entry) {
            return;
        }
        self.set_selected_entry(entry.clone());

        let generation = self.detail_generation.get().wrapping_add(1);
        self.detail_generation.set(generation);
        let needs_detail = fetch_detail
            && !self.mock
            && entry.source == CrashSource::CoredumpctlList
            && entry.stack_trace.is_empty();
        let Some(pid) = entry.pid else {
            return;
        };
        if !needs_detail {
            if entry.source == CrashSource::Mock || entry.source == CrashSource::StandaloneReport {
                self.set_status(&format!("Showing {} (PID {pid})", entry.app_name()), false);
            }
            return;
        }
        self.set_status(&format!("Loading details for PID {pid}…"), false);
        let weak = Rc::downgrade(self);
        spawn_blocking_local(
            move || fetch_info_blocking(&entry),
            move |result| {
                let Some(this) = weak.upgrade() else {
                    return;
                };
                if this.detail_generation.get() != generation {
                    return;
                }
                match result {
                    Ok(full) => {
                        this.apply_detail(full);
                        this.set_status(&format!("Loaded details for PID {pid}"), false);
                    }
                    Err(error) => {
                        this.set_status(&format!("Could not load crash details: {error}"), true);
                    }
                }
            },
        );
    }

    fn set_selected_entry(&self, entry: CrashEntry) {
        self.state.borrow_mut().selected = Some(entry.clone());
        self.update_summary(&entry);
        self.update_report(&entry);
        self.copy_button.set_sensitive(true);
        self.save_button.set_sensitive(true);
    }

    fn apply_detail(&self, full: CrashEntry) {
        {
            let mut state = self.state.borrow_mut();
            if let Some(slot) = state
                .entries
                .iter_mut()
                .find(|entry| same_record(entry, &full))
            {
                *slot = full.clone();
            }
            if let Some(slot) = state
                .visible
                .iter_mut()
                .find(|entry| same_record(entry, &full))
            {
                *slot = full.clone();
            }
            state.selected = Some(full.clone());
        }
        self.update_summary(&full);
        self.update_report(&full);
    }

    fn show_empty(&self) {
        {
            let mut state = self.state.borrow_mut();
            state.selected = None;
            state.report_text.clear();
        }
        self.clear_summary();
        let has_entries = !self.state.borrow().entries.is_empty();
        self.report_view.buffer().set_text(if has_entries {
            "No crash reports match the current filter."
        } else {
            "No crash records found.\n\nUse Refresh to scan local coredumpctl/journal records, or open a report file. Reports are never uploaded automatically."
        });
        self.copy_button.set_sensitive(false);
        self.save_button.set_sensitive(false);
    }

    fn clear_summary(&self) {
        for label in [
            &self.summary.executable,
            &self.summary.pid_uid,
            &self.summary.signal,
            &self.summary.timestamp,
            &self.summary.unit_app,
            &self.summary.core,
        ] {
            label.set_text("—");
            label.set_tooltip_text(None);
        }
    }

    fn update_summary(&self, entry: &CrashEntry) {
        let executable = if entry.executable.trim().is_empty() {
            "unknown".to_string()
        } else {
            entry.executable.trim().to_string()
        };
        let pid_uid = match (entry.pid, entry.uid) {
            (Some(pid), Some(uid)) => format!("PID {pid} · UID {uid}"),
            (Some(pid), None) => format!("PID {pid} · UID unknown"),
            (None, Some(uid)) => format!("PID unknown · UID {uid}"),
            (None, None) => "PID unknown · UID unknown".to_string(),
        };
        let signal = entry.display_signal();
        let timestamp = if entry.timestamp.trim().is_empty() {
            "unknown".to_string()
        } else {
            entry.timestamp.trim().to_string()
        };
        let unit = entry
            .unit
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let desktop = entry
            .desktop_app
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let unit_app = match (desktop, unit) {
            (Some(app), Some(unit)) => format!("{app} · {unit}"),
            (Some(app), None) => app.to_string(),
            (None, Some(unit)) => format!("No desktop app match · {unit}"),
            (None, None) => "No desktop app match".to_string(),
        };
        let core = entry.core_status();

        self.summary.executable.set_text(&executable);
        self.summary.executable.set_tooltip_text(Some(&executable));
        self.summary.pid_uid.set_text(&pid_uid);
        self.summary.signal.set_text(&signal);
        self.summary.timestamp.set_text(&timestamp);
        self.summary.timestamp.set_tooltip_text(Some(&timestamp));
        self.summary.unit_app.set_text(&unit_app);
        self.summary.unit_app.set_tooltip_text(Some(&unit_app));
        self.summary.core.set_text(&core);
        self.summary.core.set_tooltip_text(Some(&core));
    }

    fn update_report(&self, entry: &CrashEntry) {
        let context = ReportContext::detect();
        let report = format_report(entry, &context);
        self.state.borrow_mut().report_text = report.clone();
        self.report_view.buffer().set_text(&report);
    }

    fn set_status(&self, message: &str, is_error: bool) {
        self.status_label.set_text(message);
        if is_error {
            self.status_label.add_css_class("crash-status-error");
        } else {
            self.status_label.remove_css_class("crash-status-error");
        }
        self.status_label.set_tooltip_text(Some(message));
    }

    fn copy_report(&self) {
        let text = self.state.borrow().report_text.clone();
        if text.is_empty() {
            self.set_status("No report selected to copy", true);
            return;
        }
        let Some(display) = gdk::Display::default() else {
            self.set_status("Cannot copy report: no display clipboard available", true);
            return;
        };
        display.clipboard().set_text(&text);
        self.set_status("Report copied to clipboard", false);
    }

    fn save_report(self: &Rc<Self>) {
        let text = self.state.borrow().report_text.clone();
        let selected = self.state.borrow().selected.clone();
        if text.is_empty() {
            self.set_status("No report selected to save", true);
            return;
        }
        let picker = TupaiFilePicker::new(
            Some(self.window.window()),
            TupaiFilePickerMode::SaveFile,
        );
        picker.set_title("Save Crash Report");
        picker.set_initial_folder(&glib::home_dir());
        picker.set_initial_name(&suggested_report_name(selected.as_ref()));
        picker.set_filters(&[TupaiFileFilter {
            label: "Text reports (*.txt)".to_string(),
            patterns: vec!["*.txt".to_string()],
        }]);
        picker.set_select_multiple(false);
        let weak = Rc::downgrade(self);
        picker.connect_accept(move |paths| {
            let Some(this) = weak.upgrade() else {
                return;
            };
            let Some(path) = paths.first() else {
                return;
            };
            match fs::write(path, text.as_bytes()) {
                Ok(()) => {
                    this.set_status(&format!("Saved report to {}", path.display()), false);
                }
                Err(error) => {
                    this.set_status(&format!("Could not save report: {error}"), true);
                }
            }
        });
        picker.present();
    }

    fn logs_target(&self) -> Option<PathBuf> {
        let storage = self
            .state
            .borrow()
            .selected
            .as_ref()
            .and_then(|entry| entry.storage.clone());
        if let Some(storage) = storage {
            let path = Path::new(&storage);
            if let Some(parent) = path.parent()
                && parent.is_dir()
            {
                return Some(parent.to_path_buf());
            }
            if path.exists() {
                return Some(path.to_path_buf());
            }
        }
        [
            "/var/log/journal",
            "/run/log/journal",
            "/var/lib/systemd/coredump",
            "/var/log",
        ]
        .into_iter()
        .map(PathBuf::from)
        .find(|path| path.is_dir())
    }

    fn open_logs(self: &Rc<Self>) {
        if self.mock {
            let location = self
                .state
                .borrow()
                .selected
                .as_ref()
                .and_then(|entry| entry.storage.clone())
                .unwrap_or_else(|| "/var/lib/systemd/coredump".to_string());
            self.set_status(
                &format!("Mock mode: logs would open at {location}"),
                false,
            );
            return;
        }
        let Some(target) = self.logs_target() else {
            self.set_status("No local log location found for this crash", true);
            return;
        };
        let file = gio::File::for_path(&target);
        let uri = file.uri();
        match gio::AppInfo::launch_default_for_uri(&uri, None::<&gio::AppLaunchContext>) {
            Ok(()) => {
                self.set_status(&format!("Opened logs at {}", target.display()), false);
            }
            Err(error) => {
                self.set_status(&format!("Could not open logs: {error}"), true);
            }
        }
    }
}

/// Report filename helper tests and GTK interface tests under mock mode.
#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use tupai::ThemeManager;

    fn pump() {
        let context = glib::MainContext::default();
        for _ in 0..8 {
            while context.pending() {
                let _ = context.iteration(false);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Pumps the GLib loop for `millis`, enough for `SearchEntry`'s 150ms
    /// search-delay timer to fire `search_changed`.
    fn pump_for(millis: u64) {
        let context = glib::MainContext::default();
        let deadline = std::time::Instant::now() + Duration::from_millis(millis);
        while std::time::Instant::now() < deadline {
            while context.pending() {
                let _ = context.iteration(false);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn collect_widgets(widget: &gtk::Widget, labels: &mut Vec<String>, buttons: &mut Vec<String>) {
        if let Some(label) = widget.downcast_ref::<Label>() {
            labels.push(label.label().to_string());
        }
        if let Some(button) = widget.downcast_ref::<Button>()
            && let Some(text) = button.label()
        {
            buttons.push(text.to_string());
        }
        let mut child = widget.first_child();
        while let Some(current) = child {
            collect_widgets(&current, labels, buttons);
            child = current.next_sibling();
        }
    }

    fn test_window(name: &str, options: &StartupOptions) -> Option<(CrashReporterWindow, PathBuf)> {
        if gtk::init().is_err() || gdk::Display::default().is_none() {
            return None;
        }
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "delima-crash-reporter-test-{name}-{}-{unique}.conf",
            std::process::id()
        ));
        let _ = fs::remove_file(&path);
        let _theme = ThemeManager::install_with_path(path.clone());
        install_style();
        let app = gtk::Application::builder()
            .application_id("io.delima.DelimaCrashReporterTest")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        let slot: Rc<RefCell<Option<CrashReporterWindow>>> = Rc::new(RefCell::new(None));
        let slot_for_activate = Rc::clone(&slot);
        let startup = options.clone();
        app.connect_activate(move |app| {
            let window = CrashReporterWindow::new(app, &startup);
            *slot_for_activate.borrow_mut() = Some(window);
            app.quit();
        });
        app.run_with_args(&["delima-crash-reporter-test"]);
        let window = slot.borrow().clone()?;
        Some((window, path))
    }

    fn mock_options() -> StartupOptions {
        StartupOptions {
            force_mock: Some(true),
            ..Default::default()
        }
    }

    #[test]
    fn suggested_names_are_safe_for_the_filesystem() {
        let entry = CrashEntry {
            pid: Some(42),
            process_name: "my app/../weird".to_string(),
            ..Default::default()
        };
        let name = suggested_report_name(Some(&entry));
        assert!(name.starts_with("crash-report-my_app_"));
        assert!(name.ends_with("-42.txt"));
        assert!(!name.contains('/'));
        assert!(!name.contains(".."));
        assert_eq!(suggested_report_name(None), "crash-report-report-unknown.txt");
    }

    #[gtk::test]
    fn stylesheet_parses_without_errors() {
        if gtk::init().is_err() || gdk::Display::default().is_none() {
            return;
        }
        let _theme = ThemeManager::install();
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
    }

    #[gtk::test]
    fn long_crash_lists_and_summaries_scroll_within_the_window() {
        let Some((window, theme_path)) = test_window("scroll", &mock_options()) else {
            return;
        };
        pump();
        let inner = &window.inner;
        let entry = &mock_entries(&CrashQuery::default())[0];
        for _ in 0..60 {
            inner.list.append(&build_crash_row(entry));
        }
        inner.summary.executable.set_label(&"long/path/".repeat(200));

        let root = inner.window.window();
        for (width, height) in [(900, 540), (1366, 680)] {
            assert!(root.measure(Orientation::Vertical, width).0 <= height);
            root.allocate(width, height, -1, None);
            for widget in [
                inner.list.upcast_ref::<gtk::Widget>(),
                inner.summary.executable.upcast_ref(),
            ] {
                let scroll = widget
                    .ancestor(ScrolledWindow::static_type())
                    .and_downcast::<ScrolledWindow>()
                    .expect("scrollable pane");
                let adjustment = scroll.vadjustment();
                assert!(adjustment.page_size() > 0.0);
                assert!(adjustment.upper() > adjustment.page_size());
            }
        }
        let _ = fs::remove_file(theme_path);
    }

    #[gtk::test]
    fn mock_window_renders_sidebar_summary_report_and_actions() {
        let Some((window, theme_path)) = test_window("render", &mock_options()) else {
            return;
        };
        pump();
        let inner = &window.inner;
        assert_eq!(
            inner.window.window().title().as_deref(),
            Some(APP_NAME)
        );
        assert!(inner.report_view.is_monospace());
        assert!(!inner.report_view.is_editable());
        assert!(!inner.report_view.is_cursor_visible());

        let root: &gtk::Widget = inner.window.window().upcast_ref();
        let mut labels = Vec::new();
        let mut buttons = Vec::new();
        collect_widgets(root, &mut labels, &mut buttons);
        for expected in [
            "Crash Reporter",
            "Diagnostics",
            "Recent Crashes",
            "Crash Summary",
            "Executable",
            "PID / UID",
            "Signal",
            "Timestamp",
            "Unit / Desktop App",
            "Core status",
            "Technical Report",
        ] {
            assert!(
                labels.iter().any(|label| label == expected),
                "missing label '{expected}' in {labels:?}"
            );
        }
        let privacy = labels
            .iter()
            .find(|label| label.contains("never uploaded"))
            .cloned();
        assert!(privacy.is_some(), "missing privacy notice");

        for expected in ["Copy Report", "Save Report…", "Open Logs", "Refresh"] {
            assert!(
                buttons.iter().any(|button| button == expected),
                "missing button '{expected}' in {buttons:?}"
            );
        }

        // Mock sample crashes populate the sidebar list.
        {
            let state = inner.state.borrow();
            assert_eq!(state.entries.len(), 3);
            assert_eq!(state.visible.len(), 3);
            assert!(state.visible.iter().any(|entry| entry.app_name() == "delima-files"));
            assert!(state.visible.iter().any(|entry| entry.signal_label() == "SIGSEGV"));
            assert!(state.visible.iter().any(|entry| entry.signal_label() == "SIGABRT"));
        }
        let sidebar_labels = {
            let row = inner.list.row_at_index(0).expect("first row");
            let mut labels = Vec::new();
            let mut buttons = Vec::new();
            collect_widgets(row.upcast_ref(), &mut labels, &mut buttons);
            labels
        };
        assert!(sidebar_labels.iter().any(|label| label == "delima-files"));
        assert!(sidebar_labels.iter().any(|label| label == "SIGSEGV"));
        assert!(sidebar_labels.iter().any(|label| label.contains("PID 4242")));

        // First crash selected automatically: summary + formatted report.
        assert_eq!(inner.summary.executable.label(), "/usr/bin/delima-files");
        assert!(
            inner
                .summary
                .pid_uid
                .label()
                .contains("PID 4242")
        );
        assert!(inner.summary.pid_uid.label().contains("UID 1000"));
        assert_eq!(inner.summary.signal.label(), "SIGSEGV (11)");
        assert!(inner.summary.unit_app.label().contains("io.delima.DelimaFiles"));
        assert!(inner.summary.unit_app.label().contains("app-gnome-"));
        assert!(inner.summary.core.label().contains("present"));
        assert!(inner.summary.core.label().contains("/var/lib/systemd/coredump"));

        let buffer = inner.report_view.buffer();
        let report = buffer
            .text(&buffer.start_iter(), &buffer.end_iter(), false)
            .to_string();
        assert!(report.contains("DELIMA Crash Report"));
        assert!(report.contains("OS: "));
        assert!(report.contains("Executable: /usr/bin/delima-files"));
        assert!(report.contains("Signal: SIGSEGV (11)"));
        assert!(report.contains("g_log_structured_array"));
        assert!(report.contains("== Raw Report =="));
        assert!(report.contains("never uploaded automatically"));
        assert!(inner.copy_button.is_sensitive());
        assert!(inner.save_button.is_sensitive());
        assert!(
            inner
                .status_label
                .label()
                .contains("mock mode")
        );
        let _ = fs::remove_file(&theme_path);
    }

    #[gtk::test]
    fn selecting_a_crash_updates_summary_and_report() {
        let Some((window, theme_path)) = test_window("select", &mock_options()) else {
            return;
        };
        pump();
        let inner = &window.inner;
        inner.select_visible_index(1, true);
        assert_eq!(inner.summary.executable.label(), "/usr/bin/delima-notes");
        assert_eq!(inner.summary.signal.label(), "SIGABRT (6)");
        assert!(inner.summary.pid_uid.label().contains("PID 5103"));
        let buffer = inner.report_view.buffer();
        let report = buffer
            .text(&buffer.start_iter(), &buffer.end_iter(), false)
            .to_string();
        assert!(report.contains("delima_notes::storage::autosave"));
        assert!(report.contains("Signal: SIGABRT (6)"));
        assert!(inner.status_label.label().contains("PID 5103"));
        let _ = fs::remove_file(&theme_path);
    }

    #[gtk::test]
    fn sidebar_filter_narrows_and_restores_the_mock_list() {
        let Some((window, theme_path)) = test_window("filter", &mock_options()) else {
            return;
        };
        pump();
        let inner = &window.inner;
        inner.search.set_text("notes");
        pump_for(350);
        {
            let state = inner.state.borrow();
            assert_eq!(state.visible.len(), 1);
            assert_eq!(state.visible[0].app_name(), "delima-notes");
        }
        assert_eq!(inner.summary.executable.label(), "/usr/bin/delima-notes");

        inner.search.set_text("no-such-crash");
        pump_for(350);
        assert!(inner.state.borrow().visible.is_empty());
        assert_eq!(inner.summary.executable.label(), "—");
        assert!(!inner.copy_button.is_sensitive());
        assert!(!inner.save_button.is_sensitive());

        inner.search.set_text("");
        pump_for(350);
        assert_eq!(inner.state.borrow().visible.len(), 3);
        assert!(inner.copy_button.is_sensitive());
        let _ = fs::remove_file(&theme_path);
    }

    #[gtk::test]
    fn refresh_copy_and_open_logs_give_status_feedback_in_mock_mode() {
        let Some((window, theme_path)) = test_window("actions", &mock_options()) else {
            return;
        };
        pump();
        let inner = &window.inner;

        inner.refresh_button.emit_clicked();
        pump();
        assert_eq!(inner.state.borrow().entries.len(), 3);
        assert!(inner.status_label.label().contains("Refreshed"));
        assert!(inner.status_label.label().contains("mock mode"));

        inner.copy_button.emit_clicked();
        pump();
        assert!(inner.status_label.label().contains("copied"));

        inner.open_logs_button.emit_clicked();
        pump();
        let status = inner.status_label.label().to_string();
        assert!(status.contains("Mock mode"), "status was: {status}");
        assert!(status.contains("/var/lib/systemd/coredump"));

        let _ = fs::remove_file(&theme_path);
    }

    #[gtk::test]
    fn standalone_report_file_is_selected_in_mock_mode() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or(0);
        let report_path = std::env::temp_dir().join(format!(
            "delima-crash-reporter-input-{}-{unique}.txt",
            std::process::id()
        ));
        fs::write(
            &report_path,
            "Executable: /usr/bin/custom-app\nApplication: custom-app\nPID: 888\nUID: 1000\nSignal: 6 (ABRT)\nCore status: present\nStack trace:\n#0  0x1234 in custom_crash ()\n",
        )
        .unwrap();
        let options = StartupOptions {
            query: CrashQuery::default(),
            report_file: Some(report_path.clone()),
            force_mock: Some(true),
        };
        let Some((window, theme_path)) = test_window("file", &options) else {
            return;
        };
        pump();
        let inner = &window.inner;
        {
            let state = inner.state.borrow();
            assert_eq!(state.entries.len(), 4);
            assert_eq!(state.selected.as_ref().and_then(|e| e.pid), Some(888));
        }
        assert_eq!(inner.summary.executable.label(), "/usr/bin/custom-app");
        assert_eq!(inner.summary.signal.label(), "SIGABRT (6)");
        let buffer = inner.report_view.buffer();
        let report = buffer
            .text(&buffer.start_iter(), &buffer.end_iter(), false)
            .to_string();
        assert!(report.contains("custom_crash"));
        assert!(report.contains("== Raw Report =="));
        let _ = fs::remove_file(&report_path);
        let _ = fs::remove_file(&theme_path);
    }

    #[gtk::test]
    fn spawn_blocking_local_delivers_results_and_drops_disconnected_jobs() {
        if gtk::init().is_err() || gdk::Display::default().is_none() {
            return;
        }
        let (sender, receiver) = mpsc::channel();
        spawn_blocking_local(
            || 40 + 2,
            move |value| {
                let _ = sender.send(value);
            },
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let mut value = None;
        while std::time::Instant::now() < deadline {
            pump();
            if let Ok(received) = receiver.try_recv() {
                value = Some(received);
                break;
            }
        }
        assert_eq!(value, Some(42));
    }
}
