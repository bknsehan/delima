//! Tupai GTK4 interface for `delima-calendar`.

use std::cell::{Cell, RefCell};
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};

use gtk::gdk;
use gtk::glib;
use gtk::prelude::*;
use gtk::{
    Align, Box as GtkBox, Button, CheckButton, CssProvider, Entry, Grid, Label, Orientation,
    PolicyType, ScrolledWindow, Stack, StackTransitionType, TextView,
};
use tupai::{
    SidebarItem, TupaiCard, TupaiDialog, TupaiFileFilter, TupaiFilePicker, TupaiFilePickerMode,
    TupaiSidebar, TupaiWindow,
};

use crate::APP_NAME;
use crate::date::{
    CivilDate, TimeOfDay, Weekday, format_long_date, format_month_year, format_short_date,
    month_grid,
};
use crate::event::{
    CalendarEvent, events_between, events_on_day, merge_events, next_event_id, sort_events,
};
use crate::ics::{export_ics, import_ics};
use crate::store::{EventStore, default_store_path};

/// Stylesheet scoped under `.cal-*` classes, built from Tupai `@cr_*` tokens.
pub const APP_CSS: &str = include_str!("style.css");

thread_local! {
    static STYLE_INSTALLED: Cell<bool> = const { Cell::new(false) };
}

/// Installs the calendar stylesheet above Tupai's provider priority.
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

/// Which main view is active.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewMode {
    /// Month grid with the selected-day inspector.
    Month,
    /// Upcoming 30-day agenda list.
    Agenda,
}

impl ViewMode {
    /// Stable lowercase name.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Month => "month",
            Self::Agenda => "agenda",
        }
    }
}

/// Startup configuration for [`CalendarWindow`].
#[derive(Clone, Debug)]
pub struct CalendarConfig {
    /// Path of the `events.conf` store.
    pub store_path: PathBuf,
    /// Initially selected date; defaults to `today`.
    pub initial_date: Option<CivilDate>,
    /// Local "today"; injected by tests for determinism.
    pub today: Option<CivilDate>,
    /// Whether times are displayed in 24-hour form.
    pub clock_24h: bool,
    /// Optional `.ics` file imported after the window is built.
    pub open_ics: Option<PathBuf>,
}

impl Default for CalendarConfig {
    fn default() -> Self {
        Self {
            store_path: default_store_path(),
            initial_date: None,
            today: None,
            clock_24h: true,
            open_ics: None,
        }
    }
}

impl CalendarConfig {
    /// Uses a custom store path with otherwise default settings.
    #[must_use]
    pub fn with_store(path: impl Into<PathBuf>) -> Self {
        Self {
            store_path: path.into(),
            ..Self::default()
        }
    }
}

struct State {
    events: Vec<CalendarEvent>,
    selected_date: CivilDate,
    today: CivilDate,
    visible_year: i32,
    visible_month: u32,
    view: ViewMode,
}

/// Parses the new/edit event dialog fields into a validated event.
///
/// `id` preserves the edited event's identifier; `None` generates a new one.
pub fn parse_event_form(
    title: &str,
    date: &str,
    all_day: bool,
    start: &str,
    end: &str,
    location: &str,
    notes: &str,
    id: Option<String>,
) -> Result<CalendarEvent, String> {
    let title = title.trim();
    if title.is_empty() {
        return Err("Enter a title.".to_string());
    }
    let date = CivilDate::parse(date).ok_or_else(|| "Use YYYY-MM-DD for the date.".to_string())?;
    let mut start_time = None;
    let mut end_time = None;
    if !all_day {
        let start_text = start.trim();
        if start_text.is_empty() {
            return Err("Enter a start time or mark the event all day.".to_string());
        }
        let parsed_start = TimeOfDay::parse(start_text)
            .ok_or_else(|| "Use HH:MM for the start time.".to_string())?;
        start_time = Some(parsed_start);
        let end_text = end.trim();
        if !end_text.is_empty() {
            let parsed_end = TimeOfDay::parse(end_text)
                .ok_or_else(|| "Use HH:MM for the end time.".to_string())?;
            if parsed_end < parsed_start {
                return Err("End time must be at or after the start time.".to_string());
            }
            end_time = Some(parsed_end);
        }
    }
    let event = CalendarEvent {
        id: id
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(next_event_id),
        title: title.to_string(),
        date,
        start: start_time,
        end: end_time,
        all_day,
        location: location.to_string(),
        notes: notes.to_string(),
    }
    .normalized();
    event.validate().map_err(|error| error.to_string())?;
    Ok(event)
}

/// Appends `.ics` unless the path already ends with it (case-insensitive).
#[must_use]
pub fn ensure_ics_extension(path: &Path) -> PathBuf {
    if path
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("ics"))
    {
        return path.to_path_buf();
    }
    let mut name = path.as_os_str().to_os_string();
    name.push(".ics");
    PathBuf::from(name)
}

fn local_today() -> CivilDate {
    if let Ok(now) = glib::DateTime::now_local()
        && let Some(date) = CivilDate::new(now.year(), now.month(), now.day_of_month())
    {
        return date;
    }
    CivilDate::today_utc()
}

fn set_css_class(widget: &impl IsA<gtk::Widget>, class: &str, enabled: bool) {
    if enabled {
        widget.add_css_class(class);
    } else {
        widget.remove_css_class(class);
    }
}

fn clear_container(container: &GtkBox) {
    while let Some(child) = container.first_child() {
        container.remove(&child);
    }
}

fn count_label(count: usize) -> String {
    match count {
        1 => "1 event".to_string(),
        other => format!("{other} events"),
    }
}

fn ics_filters() -> Vec<TupaiFileFilter> {
    vec![TupaiFileFilter {
        label: "iCalendar files (.ics)".to_string(),
        patterns: vec!["*.ics".to_string()],
    }]
}

fn nav_button(label: &str, tooltip: &str, class: &str) -> Button {
    let button = Button::with_label(label);
    button.add_css_class(class);
    button.add_css_class(tupai::style::FLAT);
    button.set_valign(Align::Center);
    button.set_tooltip_text(Some(tooltip));
    button.update_property(&[gtk::accessible::Property::Label(tooltip)]);
    button
}

fn sidebar_action_button(label: &str, primary: bool) -> Button {
    let button = Button::with_label(label);
    button.add_css_class("cal-sidebar-action");
    button.add_css_class(if primary {
        tupai::style::PRIMARY
    } else {
        tupai::style::SECONDARY
    });
    button.set_halign(Align::Fill);
    button
}

fn field_label(text: &str) -> Label {
    let label = Label::new(Some(text));
    label.add_css_class("cal-field-label");
    label.set_xalign(0.0);
    label
}

fn field_box(label: &str, widget: &impl IsA<gtk::Widget>) -> GtkBox {
    let container = GtkBox::new(Orientation::Vertical, 3);
    container.append(&field_label(label));
    container.append(widget);
    container
}

/// The Calendar window, sidebar and event dialogs.
pub struct CalendarWindow {
    window: TupaiWindow,
    store: EventStore,
    state: RefCell<State>,
    clock_24h: Cell<bool>,
    self_weak: RefCell<Weak<CalendarWindow>>,

    sidebar: TupaiSidebar,
    sidebar_menu: gtk::MenuButton,
    sidebar_popup: gtk::Popover,
    month_page: GtkBox,
    inspector_card: TupaiCard,
    month_item: SidebarItem,
    agenda_item: SidebarItem,
    header_view_label: Label,
    mini_month_label: Label,
    mini_prev_button: Button,
    mini_next_button: Button,
    mini_grid: Grid,
    mini_cells: RefCell<Vec<(CivilDate, Button)>>,
    today_button: Button,
    new_event_button: Button,
    import_button: Button,
    export_button: Button,

    prev_button: Button,
    next_button: Button,
    header_today_button: Button,
    month_title_label: Label,
    month_grid: Grid,
    month_cells: RefCell<Vec<(CivilDate, Button)>>,
    month_new_button: Button,

    view_stack: Stack,
    inspector_title: Label,
    inspector_subtitle: Label,
    inspector_list: GtkBox,
    agenda_new_button: Button,
    agenda_subtitle: Label,
    agenda_list: GtkBox,

    status_label: Label,
}

impl CalendarWindow {
    /// Builds the Calendar window from `config`.
    pub fn new(application: &impl IsA<gtk::Application>, config: CalendarConfig) -> Rc<Self> {
        install_style();
        let today = config.today.unwrap_or_else(local_today);
        let selected_date = config.initial_date.unwrap_or(today);
        let store = EventStore::new(config.store_path);

        let mut startup_error: Option<String> = None;
        let events = match store.load() {
            Ok(events) => events,
            Err(error) => {
                startup_error = Some(format!("Could not load events: {error}"));
                Vec::new()
            }
        };

        let window = TupaiWindow::new(application, APP_NAME);
        window.window().set_default_size(1120, 740);
        window.window().set_size_request(640, 480);
        window.window().add_css_class("cal-window");
        window.set_header_title_visible(false);
        window.content().set_spacing(0);

        // Header: current view label beside the sidebar brand.
        let sidebar_popup = gtk::Popover::new();
        let sidebar_menu = gtk::MenuButton::builder()
            .icon_name("view-sidebar-start-symbolic")
            .tooltip_text("Views and Quick Actions")
            .popover(&sidebar_popup)
            .visible(false)
            .build();
        window.header().pack_start(&sidebar_menu);

        let header_view_label = Label::new(Some("Month"));
        header_view_label.add_css_class("cal-header-label");
        header_view_label.set_valign(Align::Center);
        window.header().pack_start(&header_view_label);

        // --- Sidebar ---------------------------------------------------------
        let sidebar = TupaiSidebar::new();
        sidebar.add_brand("Calendar", "Schedule");
        sidebar.add_heading("Views");
        let month_item = sidebar.add_item("view-grid-symbolic", "Month");
        let agenda_item = sidebar.add_item("view-list-symbolic", "Agenda / Upcoming");
        month_item.set_selected(true);

        let sidebar_body = GtkBox::new(Orientation::Vertical, 6);
        sidebar_body.set_margin_top(4);
        sidebar_body.set_margin_bottom(4);
        sidebar_body.set_margin_start(8);
        sidebar_body.set_margin_end(8);

        let mini_header = GtkBox::new(Orientation::Horizontal, 4);
        let mini_prev_button = nav_button("‹", "Previous month", "cal-mini-nav");
        let mini_month_label = Label::new(None);
        mini_month_label.add_css_class("cal-mini-month-label");
        mini_month_label.set_hexpand(true);
        mini_month_label.set_halign(Align::Center);
        let mini_next_button = nav_button("›", "Next month", "cal-mini-nav");
        mini_header.append(&mini_prev_button);
        mini_header.append(&mini_month_label);
        mini_header.append(&mini_next_button);
        sidebar_body.append(&mini_header);

        let mini_weekday_row = Grid::new();
        mini_weekday_row.set_column_homogeneous(true);
        mini_weekday_row.set_column_spacing(2);
        for (index, weekday) in Weekday::ALL.iter().enumerate() {
            let label = Label::new(Some(weekday.initial()));
            label.add_css_class("cal-mini-weekday");
            label.set_hexpand(true);
            mini_weekday_row.attach(&label, index as i32, 0, 1, 1);
        }
        sidebar_body.append(&mini_weekday_row);

        let mini_grid = Grid::new();
        mini_grid.set_column_homogeneous(true);
        mini_grid.set_row_homogeneous(true);
        mini_grid.set_column_spacing(2);
        mini_grid.set_row_spacing(2);
        sidebar_body.append(&mini_grid);

        let actions_label = Label::new(Some("Quick Actions"));
        actions_label.add_css_class("cal-section-label");
        actions_label.set_xalign(0.0);
        sidebar_body.append(&actions_label);

        let today_button = sidebar_action_button("Today", false);
        let new_event_button = sidebar_action_button("New Event", true);
        let import_button = sidebar_action_button("Import .ics...", false);
        let export_button = sidebar_action_button("Export .ics...", false);
        sidebar_body.append(&today_button);
        sidebar_body.append(&new_event_button);
        sidebar_body.append(&import_button);
        sidebar_body.append(&export_button);
        let sidebar_scroll = ScrolledWindow::new();
        sidebar_scroll.set_policy(PolicyType::Never, PolicyType::Automatic);
        sidebar_scroll.set_propagate_natural_height(true);
        sidebar_scroll.set_child(Some(&sidebar_body));
        sidebar.set_body(&sidebar_scroll);
        window.set_sidebar(&sidebar);

        // --- Main content ----------------------------------------------------
        let root = GtkBox::new(Orientation::Vertical, 6);
        root.add_css_class("cal-root");
        root.set_hexpand(true);
        root.set_vexpand(true);
        root.set_margin_top(8);
        root.set_margin_bottom(8);
        root.set_margin_start(10);
        root.set_margin_end(10);
        window.content().append(&root);

        let view_stack = Stack::new();
        view_stack.set_transition_type(StackTransitionType::Crossfade);
        view_stack.set_hexpand(true);
        view_stack.set_vexpand(true);
        root.append(&view_stack);

        // Month page: month grid card + selected-day inspector card.
        let month_page = GtkBox::new(Orientation::Horizontal, 10);
        month_page.set_hexpand(true);
        month_page.set_vexpand(true);

        let calendar_card = TupaiCard::new();
        calendar_card.widget().add_css_class("cal-calendar-card");
        calendar_card.widget().set_hexpand(true);
        calendar_card.widget().set_vexpand(true);
        calendar_card.widget().set_spacing(8);

        let toolbar = GtkBox::new(Orientation::Horizontal, 6);
        let prev_button = nav_button("‹", "Previous month", "cal-nav-button");
        let next_button = nav_button("›", "Next month", "cal-nav-button");
        let month_title_label = Label::new(None);
        month_title_label.add_css_class("cal-month-title");
        month_title_label.set_hexpand(true);
        month_title_label.set_xalign(0.0);
        month_title_label.set_margin_start(4);
        let header_today_button = Button::with_label("Today");
        header_today_button.add_css_class("cal-sidebar-action");
        header_today_button.add_css_class(tupai::style::SECONDARY);
        toolbar.append(&prev_button);
        toolbar.append(&next_button);
        toolbar.append(&month_title_label);
        toolbar.append(&header_today_button);
        calendar_card.add(&toolbar);

        let weekday_row = Grid::new();
        weekday_row.set_column_homogeneous(true);
        weekday_row.set_column_spacing(4);
        for (index, weekday) in Weekday::ALL.iter().enumerate() {
            let label = Label::new(Some(weekday.short_name()));
            label.add_css_class("cal-weekday");
            label.set_hexpand(true);
            weekday_row.attach(&label, index as i32, 0, 1, 1);
        }
        calendar_card.add(&weekday_row);

        let month_grid_widget = Grid::new();
        month_grid_widget.add_css_class("cal-month-grid");
        month_grid_widget.set_column_homogeneous(true);
        month_grid_widget.set_row_homogeneous(true);
        month_grid_widget.set_column_spacing(4);
        month_grid_widget.set_row_spacing(4);
        month_grid_widget.set_hexpand(true);
        month_grid_widget.set_vexpand(true);
        calendar_card.add(&month_grid_widget);
        month_page.append(calendar_card.widget());

        let inspector_card = TupaiCard::new();
        inspector_card.widget().add_css_class("cal-inspector-card");
        inspector_card.widget().set_size_request(300, -1);
        inspector_card.widget().set_hexpand(false);
        inspector_card.widget().set_vexpand(true);
        inspector_card.widget().set_spacing(8);

        let inspector_header = GtkBox::new(Orientation::Horizontal, 6);
        let inspector_title = Label::new(None);
        inspector_title.add_css_class("cal-inspector-title");
        inspector_title.set_hexpand(true);
        inspector_title.set_xalign(0.0);
        inspector_title.set_wrap(true);
        let month_new_button = Button::with_label("New Event");
        month_new_button.add_css_class("cal-sidebar-action");
        month_new_button.add_css_class(tupai::style::PRIMARY);
        inspector_header.append(&inspector_title);
        inspector_header.append(&month_new_button);
        inspector_card.add(&inspector_header);

        let inspector_subtitle = Label::new(None);
        inspector_subtitle.add_css_class("cal-inspector-subtitle");
        inspector_subtitle.set_xalign(0.0);
        inspector_card.add(&inspector_subtitle);

        let inspector_list = GtkBox::new(Orientation::Vertical, 6);
        let inspector_scroll = ScrolledWindow::new();
        inspector_scroll.set_policy(PolicyType::Never, PolicyType::Automatic);
        inspector_scroll.set_vexpand(true);
        inspector_scroll.set_min_content_height(80);
        inspector_scroll.set_child(Some(&inspector_list));
        inspector_card.add(&inspector_scroll);
        month_page.append(inspector_card.widget());
        // Keep six full rows reachable even when the inspector is below the grid.
        // The wide layout must also allow a resize directly down to 640px.
        let month_scroll = ScrolledWindow::new();
        month_scroll.set_policy(PolicyType::Automatic, PolicyType::Automatic);
        month_scroll.set_child(Some(&month_page));
        view_stack.add_named(&month_scroll, Some("month"));

        // Agenda page: upcoming 30 days grouped by date.
        let agenda_card = TupaiCard::new();
        agenda_card.widget().add_css_class("cal-agenda-card");
        agenda_card.widget().set_hexpand(true);
        agenda_card.widget().set_vexpand(true);
        agenda_card.widget().set_spacing(8);

        let agenda_header = GtkBox::new(Orientation::Horizontal, 6);
        let agenda_title = Label::new(Some("Upcoming 30 Days"));
        agenda_title.add_css_class("cal-inspector-title");
        agenda_title.set_hexpand(true);
        agenda_title.set_xalign(0.0);
        let agenda_new_button = Button::with_label("New Event");
        agenda_new_button.add_css_class("cal-sidebar-action");
        agenda_new_button.add_css_class(tupai::style::PRIMARY);
        agenda_header.append(&agenda_title);
        agenda_header.append(&agenda_new_button);
        agenda_card.add(&agenda_header);

        let agenda_subtitle = Label::new(None);
        agenda_subtitle.add_css_class("cal-inspector-subtitle");
        agenda_subtitle.set_xalign(0.0);
        agenda_card.add(&agenda_subtitle);

        let agenda_list = GtkBox::new(Orientation::Vertical, 6);
        let agenda_scroll = ScrolledWindow::new();
        agenda_scroll.set_policy(PolicyType::Never, PolicyType::Automatic);
        agenda_scroll.set_vexpand(true);
        agenda_scroll.set_min_content_height(80);
        agenda_scroll.set_child(Some(&agenda_list));
        agenda_card.add(&agenda_scroll);
        view_stack.add_named(agenda_card.widget(), Some("agenda"));

        let status_label = Label::new(None);
        status_label.add_css_class("cal-status");
        status_label.set_xalign(0.0);
        status_label.set_ellipsize(gtk::pango::EllipsizeMode::End);
        root.append(&status_label);

        // --- Assemble state and wire handlers ---------------------------------
        let state = State {
            events,
            selected_date,
            today,
            visible_year: selected_date.year(),
            visible_month: selected_date.month(),
            view: ViewMode::Month,
        };

        let window = Rc::new(Self {
            window,
            store,
            state: RefCell::new(state),
            clock_24h: Cell::new(config.clock_24h),
            self_weak: RefCell::new(Weak::new()),
            sidebar,
            sidebar_menu,
            sidebar_popup,
            month_page,
            inspector_card,
            month_item,
            agenda_item,
            header_view_label,
            mini_month_label,
            mini_prev_button,
            mini_next_button,
            mini_grid,
            mini_cells: RefCell::new(Vec::new()),
            today_button,
            new_event_button,
            import_button,
            export_button,
            prev_button,
            next_button,
            header_today_button,
            month_title_label,
            month_grid: month_grid_widget,
            month_cells: RefCell::new(Vec::new()),
            month_new_button,
            view_stack,
            inspector_title,
            inspector_subtitle,
            inspector_list,
            agenda_new_button,
            agenda_subtitle,
            agenda_list,
            status_label,
        });
        *window.self_weak.borrow_mut() = Rc::downgrade(&window);

        window.attach_handlers();
        window.refresh_all();

        if let Some(message) = startup_error {
            window.set_status(&message, true);
        } else if let Some(path) = config.open_ics.as_deref() {
            let _ = window.import_ics_path(path);
        } else {
            let count = window.state.borrow().events.len();
            window.set_status(&format!("{} loaded", count_label(count)), false);
        }
        window
    }

    fn adapt_to_width(&self, width: i32) {
        if width <= 0 {
            return;
        }
        let stacked = width < 1040;
        if stacked != (self.month_page.orientation() == Orientation::Vertical) {
            let inspector = self.inspector_card.widget();
            inspector.set_hexpand(stacked);
            inspector.set_vexpand(!stacked);
            if stacked {
                inspector.set_size_request(-1, 200);
                self.month_page.set_orientation(Orientation::Vertical);
            } else {
                inspector.set_size_request(300, -1);
                self.month_page.set_orientation(Orientation::Horizontal);
            }
        }

        let folded = width < 860;
        if folded != self.sidebar_popup.child().is_some() {
            if folded {
                self.window.clear_sidebar();
                self.sidebar_popup.set_child(Some(self.sidebar.widget()));
            } else {
                self.sidebar_menu.popdown();
                self.sidebar_popup.set_child(gtk::Widget::NONE);
                self.window.set_sidebar(&self.sidebar);
            }
            self.sidebar_menu.set_visible(folded);
        }
    }

    fn attach_handlers(self: &Rc<Self>) {
        // Measure the entire surface so moving the sidebar cannot flip the breakpoint.
        let weak = Rc::downgrade(self);
        self.window.window().connect_realize(move |window| {
            if let Some(surface) = window.surface() {
                let weak = weak.clone();
                surface.connect_layout(move |_, width, _| {
                    if let Some(calendar) = weak.upgrade() {
                        calendar.adapt_to_width(width);
                    }
                });
            }
        });

        let weak = Rc::downgrade(self);
        for button in [
            self.month_item.widget(),
            self.agenda_item.widget(),
            &self.today_button,
            &self.new_event_button,
            &self.import_button,
            &self.export_button,
        ] {
            connect_click(button, weak.clone(), |window| window.sidebar_menu.popdown());
        }
        connect_click(&self.prev_button, weak.clone(), |window| {
            window.navigate_month(-1);
        });
        connect_click(&self.next_button, weak.clone(), |window| {
            window.navigate_month(1);
        });
        connect_click(&self.mini_prev_button, weak.clone(), |window| {
            window.navigate_month(-1);
        });
        connect_click(&self.mini_next_button, weak.clone(), |window| {
            window.navigate_month(1);
        });
        connect_click(&self.today_button, weak.clone(), |window| {
            window.go_today();
        });
        connect_click(&self.header_today_button, weak.clone(), |window| {
            window.go_today();
        });
        connect_click(&self.new_event_button, weak.clone(), |window| {
            window.open_event_dialog(None);
        });
        connect_click(&self.month_new_button, weak.clone(), |window| {
            window.open_event_dialog(None);
        });
        connect_click(&self.agenda_new_button, weak.clone(), |window| {
            window.open_event_dialog(None);
        });
        connect_click(&self.import_button, weak.clone(), |window| {
            window.open_import_picker();
        });
        connect_click(&self.export_button, weak.clone(), |window| {
            window.open_export_picker();
        });

        {
            let weak = weak.clone();
            self.month_item.connect_activated(move || {
                if let Some(window) = weak.upgrade() {
                    window.set_view(ViewMode::Month);
                }
            });
        }
        {
            let weak = weak.clone();
            self.agenda_item.connect_activated(move || {
                if let Some(window) = weak.upgrade() {
                    window.set_view(ViewMode::Agenda);
                }
            });
        }
    }

    // --- Public state accessors (also used by tests) -----------------------

    /// Currently selected date.
    #[must_use]
    pub fn selected_date(&self) -> CivilDate {
        self.state.borrow().selected_date
    }

    /// Visible month as `(year, month)`.
    #[must_use]
    pub fn visible_month(&self) -> (i32, u32) {
        let state = self.state.borrow();
        (state.visible_year, state.visible_month)
    }

    /// Active main view.
    #[must_use]
    pub fn view_mode(&self) -> ViewMode {
        self.state.borrow().view
    }

    /// Snapshot of stored events (sorted).
    #[must_use]
    pub fn events(&self) -> Vec<CalendarEvent> {
        self.state.borrow().events.clone()
    }

    /// Backing store path.
    #[must_use]
    pub fn store_path(&self) -> &Path {
        self.store.path()
    }

    /// Shows the Calendar window.
    pub fn present(&self) {
        self.window.present();
    }

    /// Current 12h/24h preference.
    #[must_use]
    pub fn clock_24h(&self) -> bool {
        self.clock_24h.get()
    }

    /// Changes the clock preference and refreshes event labels.
    pub fn set_clock_24h(&self, clock_24h: bool) {
        self.clock_24h.set(clock_24h);
        self.rebuild_inspector();
    }

    /// Selects a date and reveals its month.
    pub fn select_date(&self, date: CivilDate) {
        let (month_changed, month_view) = {
            let mut state = self.state.borrow_mut();
            state.selected_date = date;
            let changed = state.visible_year != date.year() || state.visible_month != date.month();
            if changed {
                state.visible_year = date.year();
                state.visible_month = date.month();
            }
            (changed, state.view == ViewMode::Month)
        };
        if month_changed {
            self.rebuild_calendars();
        } else {
            self.update_highlights();
        }
        if month_view {
            self.rebuild_inspector();
        }
    }

    /// Switches between Month and Agenda views.
    pub fn set_view(&self, view: ViewMode) {
        self.state.borrow_mut().view = view;
        self.update_view_chrome();
        self.rebuild_inspector();
    }

    /// Jumps the selection and visible month to today.
    pub fn go_today(&self) {
        let today = self.state.borrow().today;
        self.select_date(today);
    }

    fn navigate_month(&self, delta: i32) {
        {
            let mut state = self.state.borrow_mut();
            let Some(first) = CivilDate::new(state.visible_year, state.visible_month as i32, 1)
            else {
                return;
            };
            let Some(target) = first.add_months(delta) else {
                return;
            };
            state.visible_year = target.year();
            state.visible_month = target.month();
        }
        self.rebuild_calendars();
    }

    /// Inserts or replaces an event, persists it and refreshes both views.
    pub fn upsert_event(&self, event: CalendarEvent) -> Result<(), String> {
        let event = event.normalized();
        event.validate().map_err(|error| error.to_string())?;
        let mut events = self.state.borrow().events.clone();
        if let Some(slot) = events.iter_mut().find(|candidate| candidate.id == event.id) {
            *slot = event;
        } else {
            events.push(event);
        }
        sort_events(&mut events);
        if let Err(error) = self.store.save(&events) {
            let message = format!("Could not save events: {error}");
            self.set_status(&message, true);
            return Err(message);
        }
        self.state.borrow_mut().events = events;
        self.refresh_events_changed();
        Ok(())
    }

    /// Deletes an event by id and persists the remaining list.
    pub fn delete_event(&self, id: &str) -> Result<(), String> {
        let mut events = self.state.borrow().events.clone();
        let before = events.len();
        events.retain(|event| event.id != id);
        if events.len() == before {
            return Ok(());
        }
        sort_events(&mut events);
        if let Err(error) = self.store.save(&events) {
            let message = format!("Could not save events: {error}");
            self.set_status(&message, true);
            return Err(message);
        }
        self.state.borrow_mut().events = events;
        self.refresh_events_changed();
        self.set_status("Event deleted.", false);
        Ok(())
    }

    /// Imports `.ics` events from `path`, merging by id and persisting.
    pub fn import_ics_path(&self, path: &Path) -> Result<usize, String> {
        let result = self.try_import_ics_path(path);
        match &result {
            Ok(count) => {
                let name = path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| path.display().to_string());
                self.set_status(
                    &format!("Imported {} from {name}", count_label(*count)),
                    false,
                );
            }
            Err(message) => self.set_status(message, true),
        }
        result
    }

    fn try_import_ics_path(&self, path: &Path) -> Result<usize, String> {
        let text = fs::read_to_string(path)
            .map_err(|error| format!("Could not read {}: {error}", path.display()))?;
        let imported = import_ics(&text)
            .map_err(|error| format!("Could not import {}: {error}", path.display()))?;
        let count = imported.len();
        let existing = self.state.borrow().events.clone();
        let merged = merge_events(existing, imported);
        self.store
            .save(&merged)
            .map_err(|error| format!("Could not save events: {error}"))?;
        self.state.borrow_mut().events = merged;
        self.refresh_events_changed();
        Ok(count)
    }

    /// Exports all events to `path` as an iCalendar document.
    pub fn export_ics_path(&self, path: &Path) -> Result<usize, String> {
        let events = self.state.borrow().events.clone();
        let text = export_ics(&events);
        let result = fs::write(path, text)
            .map(|()| events.len())
            .map_err(|error| format!("Could not write {}: {error}", path.display()));
        match &result {
            Ok(count) => {
                let name = path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| path.display().to_string());
                self.set_status(
                    &format!("Exported {} to {name}", count_label(*count)),
                    false,
                );
            }
            Err(message) => self.set_status(message, true),
        }
        result
    }

    fn set_status(&self, message: &str, error: bool) {
        self.status_label.set_label(message);
        set_css_class(&self.status_label, "cal-status-error", error);
    }

    // --- Refresh ------------------------------------------------------------

    fn refresh_all(&self) {
        self.update_view_chrome();
        self.rebuild_calendars();
        self.rebuild_inspector();
    }

    fn refresh_events_changed(&self) {
        self.rebuild_calendars();
        self.rebuild_inspector();
    }

    fn update_view_chrome(&self) {
        let view = self.state.borrow().view;
        self.month_item.set_selected(view == ViewMode::Month);
        self.agenda_item.set_selected(view == ViewMode::Agenda);
        match view {
            ViewMode::Month => {
                self.header_view_label.set_label("Month");
                self.view_stack.set_visible_child_name("month");
            }
            ViewMode::Agenda => {
                self.header_view_label.set_label("Upcoming 30 days");
                self.view_stack.set_visible_child_name("agenda");
            }
        }
    }

    fn rebuild_calendars(&self) {
        let (visible_year, visible_month, events, today, selected) = {
            let state = self.state.borrow();
            (
                state.visible_year,
                state.visible_month,
                state.events.clone(),
                state.today,
                state.selected_date,
            )
        };

        self.month_title_label
            .set_label(&format_month_year(visible_year, visible_month));
        self.mini_month_label
            .set_label(&format_month_year(visible_year, visible_month));

        while let Some(child) = self.month_grid.first_child() {
            self.month_grid.remove(&child);
        }
        while let Some(child) = self.mini_grid.first_child() {
            self.mini_grid.remove(&child);
        }

        let cells = month_grid(visible_year, visible_month);
        if cells.is_empty() {
            self.month_cells.borrow_mut().clear();
            self.mini_cells.borrow_mut().clear();
            return;
        }

        let weak = self.self_weak.borrow().clone();
        let mut month_buttons = Vec::with_capacity(cells.len());
        let mut mini_buttons = Vec::with_capacity(cells.len());

        for (index, date) in cells.iter().copied().enumerate() {
            let column = (index % 7) as i32;
            let row = (index / 7) as i32;

            // Main month cell.
            let cell = Button::new();
            cell.add_css_class("cal-day-cell");
            cell.set_hexpand(true);
            cell.set_vexpand(true);
            let long_date = format_long_date(date);
            cell.set_tooltip_text(Some(&long_date));
            cell.update_property(&[gtk::accessible::Property::Label(&long_date)]);

            let cell_box = GtkBox::new(Orientation::Vertical, 2);
            let day_label = Label::new(Some(&date.day().to_string()));
            day_label.add_css_class("cal-day-number");
            day_label.set_halign(Align::Start);
            cell_box.append(&day_label);

            let mut total = 0usize;
            for event in events.iter().filter(|event| event.date == date) {
                total += 1;
                if total <= 2 {
                    let pill = Label::new(Some(&event.title));
                    pill.add_css_class("cal-event-pill");
                    pill.set_ellipsize(gtk::pango::EllipsizeMode::End);
                    pill.set_xalign(0.0);
                    pill.set_hexpand(true);
                    pill.set_max_width_chars(10);
                    cell_box.append(&pill);
                }
            }
            if total > 2 {
                let more = Label::new(Some(&format!("+{} more", total - 2)));
                more.add_css_class("cal-more-label");
                more.set_ellipsize(gtk::pango::EllipsizeMode::End);
                more.set_xalign(0.0);
                cell_box.append(&more);
            }
            cell.set_child(Some(&cell_box));
            self.month_grid.attach(&cell, column, row, 1, 1);
            {
                let weak = weak.clone();
                cell.connect_clicked(move |_| {
                    if let Some(window) = weak.upgrade() {
                        window.select_date(date);
                    }
                });
            }
            month_buttons.push((date, cell));

            // Mini month navigator cell.
            let mini = Button::new();
            mini.add_css_class("cal-mini-day");
            mini.set_hexpand(true);
            mini.set_child(Some(&Label::new(Some(&date.day().to_string()))));
            mini.set_tooltip_text(Some(&long_date));
            mini.update_property(&[gtk::accessible::Property::Label(&long_date)]);
            self.mini_grid.attach(&mini, column, row, 1, 1);
            {
                let weak = weak.clone();
                mini.connect_clicked(move |_| {
                    if let Some(window) = weak.upgrade() {
                        window.sidebar_menu.popdown();
                        window.select_date(date);
                    }
                });
            }
            mini_buttons.push((date, mini));
        }

        *self.month_cells.borrow_mut() = month_buttons;
        *self.mini_cells.borrow_mut() = mini_buttons;
        self.apply_day_classes(visible_year, visible_month, today, selected);
    }

    fn update_highlights(&self) {
        let (visible_year, visible_month, today, selected) = {
            let state = self.state.borrow();
            (
                state.visible_year,
                state.visible_month,
                state.today,
                state.selected_date,
            )
        };
        self.apply_day_classes(visible_year, visible_month, today, selected);
    }

    fn apply_day_classes(
        &self,
        visible_year: i32,
        visible_month: u32,
        today: CivilDate,
        selected: CivilDate,
    ) {
        for (date, button) in self.month_cells.borrow().iter() {
            let outside = date.year() != visible_year || date.month() != visible_month;
            set_css_class(button, "cal-day-outside", outside);
            set_css_class(button, "cal-day-today", *date == today);
            set_css_class(button, "cal-day-selected", *date == selected);
        }
        for (date, button) in self.mini_cells.borrow().iter() {
            let outside = date.year() != visible_year || date.month() != visible_month;
            set_css_class(button, "cal-mini-outside", outside);
            set_css_class(button, "cal-mini-selected", *date == selected);
            set_css_class(button, "cal-mini-today", *date == today);
        }
    }

    fn rebuild_inspector(&self) {
        let view = self.state.borrow().view;
        match view {
            ViewMode::Month => self.rebuild_day_inspector(),
            ViewMode::Agenda => self.rebuild_agenda(),
        }
    }

    fn rebuild_day_inspector(&self) {
        let (selected, events) = {
            let state = self.state.borrow();
            (state.selected_date, state.events.clone())
        };
        let day_events = events_on_day(&events, selected);
        self.inspector_title.set_label(&format_long_date(selected));
        self.inspector_subtitle
            .set_label(&count_label(day_events.len()));
        clear_container(&self.inspector_list);
        if day_events.is_empty() {
            let empty = Label::new(Some("No events for this day."));
            empty.add_css_class("cal-empty-label");
            empty.set_xalign(0.0);
            empty.set_wrap(true);
            self.inspector_list.append(&empty);
            return;
        }
        for event in day_events {
            let row = self.build_event_row(event, false);
            self.inspector_list.append(&row);
        }
    }

    fn rebuild_agenda(&self) {
        let (today, events) = {
            let state = self.state.borrow();
            (state.today, state.events.clone())
        };
        let end = today.add_days(29).unwrap_or(today);
        let upcoming = events_between(&events, today, end);
        self.agenda_subtitle.set_label(&format!(
            "{} – {} · {}",
            format_short_date(today),
            format_short_date(end),
            count_label(upcoming.len())
        ));
        clear_container(&self.agenda_list);
        if upcoming.is_empty() {
            let empty = Label::new(Some("No upcoming events in the next 30 days."));
            empty.add_css_class("cal-empty-label");
            empty.set_xalign(0.0);
            empty.set_wrap(true);
            self.agenda_list.append(&empty);
            return;
        }
        let mut last_date: Option<CivilDate> = None;
        for event in upcoming {
            if last_date != Some(event.date) {
                let heading = Label::new(Some(&format_short_date(event.date)));
                heading.add_css_class("cal-agenda-date");
                heading.set_xalign(0.0);
                self.agenda_list.append(&heading);
                last_date = Some(event.date);
            }
            let row = self.build_event_row(event, false);
            self.agenda_list.append(&row);
        }
    }

    fn build_event_row(&self, event: &CalendarEvent, show_date: bool) -> GtkBox {
        let row = GtkBox::new(Orientation::Vertical, 3);
        row.add_css_class("cal-event-row");

        let top = GtkBox::new(Orientation::Horizontal, 4);
        let title = Label::new(Some(&event.title));
        title.add_css_class("cal-event-title");
        title.set_xalign(0.0);
        title.set_hexpand(true);
        title.set_wrap(true);
        title.set_wrap_mode(gtk::pango::WrapMode::WordChar);

        let edit = Button::with_label("Edit");
        edit.add_css_class("cal-row-button");
        edit.add_css_class(tupai::style::FLAT);
        edit.set_tooltip_text(Some("Edit event"));
        let delete = Button::with_label("Delete");
        delete.add_css_class("cal-row-button");
        delete.add_css_class(tupai::style::FLAT);
        delete.set_tooltip_text(Some("Delete event"));
        top.append(&title);
        top.append(&edit);
        top.append(&delete);
        row.append(&top);

        let mut meta_parts = Vec::new();
        if show_date {
            meta_parts.push(format_short_date(event.date));
        }
        meta_parts.push(event.time_label(self.clock_24h.get()));
        if !event.location.is_empty() {
            meta_parts.push(event.location.clone());
        }
        let meta = Label::new(Some(&meta_parts.join(" · ")));
        meta.add_css_class("cal-event-meta");
        meta.set_xalign(0.0);
        meta.set_wrap(true);
        meta.set_wrap_mode(gtk::pango::WrapMode::WordChar);
        row.append(&meta);

        if !event.notes.is_empty() {
            let notes = Label::new(Some(&event.notes));
            notes.add_css_class("cal-event-notes");
            notes.set_xalign(0.0);
            notes.set_wrap(true);
            notes.set_wrap_mode(gtk::pango::WrapMode::WordChar);
            notes.set_max_width_chars(36);
            row.append(&notes);
        }

        let weak = self.self_weak.borrow().clone();
        {
            let weak = weak.clone();
            let event = event.clone();
            edit.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.open_event_dialog(Some(&event));
                }
            });
        }
        {
            let weak = weak.clone();
            let id = event.id.clone();
            delete.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade()
                    && let Err(message) = window.delete_event(&id)
                {
                    window.set_status(&message, true);
                }
            });
        }
        row
    }

    // --- Dialogs and file pickers ------------------------------------------

    fn open_event_dialog(&self, existing: Option<&CalendarEvent>) {
        let (dialog, title_entry) = self.build_event_dialog(existing);
        dialog.present();
        title_entry.grab_focus();
        title_entry.select_region(0, -1);
    }

    fn build_event_dialog(&self, existing: Option<&CalendarEvent>) -> (TupaiDialog, Entry) {
        let title_text = existing.map(|event| event.title.as_str()).unwrap_or("");
        let date_text = existing.map_or_else(
            || self.state.borrow().selected_date.to_string(),
            |event| event.date.to_string(),
        );
        let all_day = existing.is_some_and(|event| event.all_day);
        let start_text = existing
            .and_then(|event| event.start)
            .map_or_else(String::new, TimeOfDay::format_24h);
        let end_text = existing
            .and_then(|event| event.end)
            .map_or_else(String::new, TimeOfDay::format_24h);
        let location_text = existing.map(|event| event.location.as_str()).unwrap_or("");
        let notes_text = existing.map(|event| event.notes.as_str()).unwrap_or("");
        let existing_id = existing.map(|event| event.id.clone());

        let dialog_title = if existing.is_some() {
            "Edit Event"
        } else {
            "New Event"
        };
        let dialog = TupaiDialog::new(Some(self.window.window()), dialog_title, 480, 560);
        dialog.window().set_modal(true);
        dialog.set_min_size(420, 480);

        let content = GtkBox::new(Orientation::Vertical, 8);
        content.set_margin_top(14);
        content.set_margin_bottom(14);
        content.set_margin_start(16);
        content.set_margin_end(16);

        let title_entry = Entry::new();
        title_entry.set_text(title_text);
        title_entry.set_placeholder_text(Some("Event title"));
        title_entry.set_hexpand(true);
        title_entry.update_property(&[gtk::accessible::Property::Label("Title")]);
        content.append(&field_box("Title", &title_entry));

        let date_entry = Entry::new();
        date_entry.set_text(&date_text);
        date_entry.set_placeholder_text(Some("YYYY-MM-DD"));
        date_entry.set_hexpand(true);
        date_entry.update_property(&[gtk::accessible::Property::Label("Date")]);
        content.append(&field_box("Date (YYYY-MM-DD)", &date_entry));

        let all_day_check = CheckButton::with_label("All-day event");
        all_day_check.set_active(all_day);
        content.append(&all_day_check);

        let time_row = GtkBox::new(Orientation::Horizontal, 8);
        time_row.set_homogeneous(true);
        let start_entry = Entry::new();
        start_entry.set_text(&start_text);
        start_entry.set_placeholder_text(Some("HH:MM"));
        start_entry.set_hexpand(true);
        start_entry.set_sensitive(!all_day);
        start_entry.update_property(&[gtk::accessible::Property::Label("Start time")]);
        let end_entry = Entry::new();
        end_entry.set_text(&end_text);
        end_entry.set_placeholder_text(Some("HH:MM"));
        end_entry.set_hexpand(true);
        end_entry.set_sensitive(!all_day);
        end_entry.update_property(&[gtk::accessible::Property::Label("End time")]);
        time_row.append(&field_box("Start (HH:MM)", &start_entry));
        time_row.append(&field_box("End (HH:MM)", &end_entry));
        content.append(&time_row);
        {
            let start_entry = start_entry.clone();
            let end_entry = end_entry.clone();
            all_day_check.connect_toggled(move |check| {
                let enabled = !check.is_active();
                start_entry.set_sensitive(enabled);
                end_entry.set_sensitive(enabled);
            });
        }

        let location_entry = Entry::new();
        location_entry.set_text(location_text);
        location_entry.set_placeholder_text(Some("Location (optional)"));
        location_entry.set_hexpand(true);
        location_entry.update_property(&[gtk::accessible::Property::Label("Location")]);
        content.append(&field_box("Location", &location_entry));

        let notes_view = TextView::new();
        notes_view.add_css_class("cal-notes-view");
        notes_view.set_wrap_mode(gtk::WrapMode::WordChar);
        notes_view.set_top_margin(6);
        notes_view.set_bottom_margin(6);
        notes_view.set_left_margin(8);
        notes_view.set_right_margin(8);
        notes_view.buffer().set_text(notes_text);
        let notes_scroll = ScrolledWindow::new();
        notes_scroll.set_policy(PolicyType::Never, PolicyType::Automatic);
        notes_scroll.set_min_content_height(84);
        notes_scroll.set_child(Some(&notes_view));
        content.append(&field_box("Notes", &notes_scroll));

        let error_label = Label::new(None);
        error_label.add_css_class("cal-dialog-error");
        error_label.set_xalign(0.0);
        error_label.set_wrap(true);
        error_label.set_visible(false);
        content.append(&error_label);

        dialog.content().append(&content);

        let cancel = Button::with_label("Cancel");
        cancel.add_css_class(tupai::style::SECONDARY);
        let save = Button::with_label("Save");
        save.add_css_class(tupai::style::PRIMARY);
        dialog.add_action(&cancel);
        dialog.add_action(&save);

        {
            let dialog = dialog.clone();
            cancel.connect_clicked(move |_| dialog.close());
        }
        {
            let weak = self.self_weak.borrow().clone();
            let dialog = dialog.clone();
            let title_entry = title_entry.clone();
            let date_entry = date_entry.clone();
            let all_day_check = all_day_check.clone();
            let start_entry = start_entry.clone();
            let end_entry = end_entry.clone();
            let location_entry = location_entry.clone();
            let notes_buffer = notes_view.buffer();
            let error_label = error_label.clone();
            save.connect_clicked(move |_| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                let title_value = title_entry.text().to_string();
                let date_value = date_entry.text().to_string();
                let start_value = start_entry.text().to_string();
                let end_value = end_entry.text().to_string();
                let location_value = location_entry.text().to_string();
                let notes_value = notes_buffer
                    .text(&notes_buffer.start_iter(), &notes_buffer.end_iter(), false)
                    .to_string();
                let result = parse_event_form(
                    &title_value,
                    &date_value,
                    all_day_check.is_active(),
                    &start_value,
                    &end_value,
                    &location_value,
                    &notes_value,
                    existing_id.clone(),
                );
                match result {
                    Ok(event) => match window.upsert_event(event) {
                        Ok(()) => {
                            window.set_status("Event saved.", false);
                            dialog.close();
                        }
                        Err(message) => {
                            error_label.set_text(&message);
                            error_label.set_visible(true);
                        }
                    },
                    Err(message) => {
                        error_label.set_text(&message);
                        error_label.set_visible(true);
                    }
                }
            });
        }

        (dialog, title_entry)
    }

    fn open_import_picker(&self) {
        let picker =
            TupaiFilePicker::new(Some(self.window.window()), TupaiFilePickerMode::OpenFiles);
        picker.set_title("Import .ics");
        picker.set_initial_folder(&glib::home_dir());
        picker.set_filters(&ics_filters());
        picker.set_select_multiple(false);
        let weak = self.self_weak.borrow().clone();
        picker.connect_accept(move |paths| {
            let Some(window) = weak.upgrade() else {
                return;
            };
            if let Some(path) = paths.first() {
                let _ = window.import_ics_path(path);
            }
        });
        picker.present();
    }

    fn open_export_picker(&self) {
        let picker =
            TupaiFilePicker::new(Some(self.window.window()), TupaiFilePickerMode::SaveFile);
        picker.set_title("Export .ics");
        picker.set_initial_folder(&glib::home_dir());
        picker.set_initial_name("calendar.ics");
        picker.set_filters(&ics_filters());
        picker.set_accept_label("Export");
        let weak = self.self_weak.borrow().clone();
        picker.connect_accept(move |paths| {
            let Some(window) = weak.upgrade() else {
                return;
            };
            if let Some(path) = paths.first() {
                let target = ensure_ics_extension(path);
                let _ = window.export_ics_path(&target);
            }
        });
        picker.present();
    }
}

fn connect_click(
    button: &Button,
    weak: Weak<CalendarWindow>,
    action: impl Fn(&CalendarWindow) + 'static,
) {
    button.connect_clicked(move |_| {
        if let Some(window) = weak.upgrade() {
            action(&window);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use gtk::gio;
    use std::time::{SystemTime, UNIX_EPOCH};
    use tupai::ThemeManager;

    struct Fixture {
        window: Rc<CalendarWindow>,
        dir: PathBuf,
        theme_path: PathBuf,
    }

    impl Fixture {
        fn cleanup(self) {
            self.window.window.window().destroy();
            drop(self.window);
            let _ = fs::remove_file(&self.theme_path);
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn date(year: i32, month: i32, day: i32) -> CivilDate {
        CivilDate::new(year, month, day).expect("valid date")
    }

    fn time(hour: u32, minute: u32) -> TimeOfDay {
        TimeOfDay::new(hour, minute).expect("valid time")
    }

    fn build_window(
        name: &str,
        initial: Option<CivilDate>,
        today: CivilDate,
        open_ics: Option<PathBuf>,
    ) -> Option<Fixture> {
        if gtk::init().is_err() || gdk::Display::default().is_none() {
            return None;
        }
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "delima-calendar-ui-{name}-{}-{unique}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        let store_path = dir.join("events.conf");
        let theme_path = dir.join("appearance.conf");
        let _theme = ThemeManager::install_with_path(theme_path.clone());
        // Keep the application registered while tests open dialogs.
        thread_local! {
            static APP: gtk::Application = {
                let app = gtk::Application::builder()
                    .application_id("io.delima.DelimaCalendarTest")
                    .flags(gio::ApplicationFlags::NON_UNIQUE)
                    .build();
                app.register(gio::Cancellable::NONE).expect("register test app");
                app
            };
        }
        let config = CalendarConfig {
            store_path,
            initial_date: initial,
            today: Some(today),
            clock_24h: true,
            open_ics,
        };
        let window = APP.with(|app| CalendarWindow::new(app, config));
        Some(Fixture {
            window,
            dir,
            theme_path,
        })
    }

    fn collect_labels(widget: &gtk::Widget, out: &mut Vec<String>) {
        if let Some(label) = widget.downcast_ref::<Label>() {
            out.push(label.label().to_string());
        }
        let mut child = widget.first_child();
        while let Some(current) = child {
            collect_labels(&current, out);
            child = current.next_sibling();
        }
    }

    fn labels_in(widget: &impl IsA<gtk::Widget>) -> Vec<String> {
        let mut out = Vec::new();
        collect_labels(widget.as_ref().upcast_ref::<gtk::Widget>(), &mut out);
        out
    }

    fn collect_buttons(widget: &gtk::Widget, out: &mut Vec<(String, Button)>) {
        if let Some(button) = widget.downcast_ref::<Button>()
            && let Some(label) = button.label()
        {
            out.push((label.to_string(), button.clone()));
        }
        let mut child = widget.first_child();
        while let Some(current) = child {
            collect_buttons(&current, out);
            child = current.next_sibling();
        }
    }

    fn buttons_in(widget: &impl IsA<gtk::Widget>) -> Vec<(String, Button)> {
        let mut out = Vec::new();
        collect_buttons(widget.as_ref().upcast_ref::<gtk::Widget>(), &mut out);
        out
    }

    fn collect_entries(widget: &gtk::Widget, out: &mut Vec<Entry>) {
        if let Some(entry) = widget.downcast_ref::<Entry>() {
            out.push(entry.clone());
        }
        let mut child = widget.first_child();
        while let Some(current) = child {
            collect_entries(&current, out);
            child = current.next_sibling();
        }
    }

    fn entries_in(widget: &impl IsA<gtk::Widget>) -> Vec<Entry> {
        let mut out = Vec::new();
        collect_entries(widget.as_ref().upcast_ref::<gtk::Widget>(), &mut out);
        out
    }

    fn cell_button(window: &CalendarWindow, target: CivilDate, mini: bool) -> Option<Button> {
        if mini {
            window
                .mini_cells
                .borrow()
                .iter()
                .find(|(date, _)| *date == target)
                .map(|(_, button)| button.clone())
        } else {
            window
                .month_cells
                .borrow()
                .iter()
                .find(|(date, _)| *date == target)
                .map(|(_, button)| button.clone())
        }
    }

    #[gtk::test]
    fn stylesheet_parses_without_errors() {
        if gtk::init().is_err() || gdk::Display::default().is_none() {
            return;
        }
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "delima-calendar-css-{}-{unique}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        let _theme = ThemeManager::install_with_path(dir.join("appearance.conf"));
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
        let _ = fs::remove_dir_all(&dir);
    }

    #[gtk::test]
    fn responsive_layout_preserves_sidebar_and_selection() {
        let today = date(2026, 9, 18);
        let Some(fx) = build_window("resize", Some(today), today, None) else {
            return;
        };
        let calendar = &fx.window;
        let window = calendar.window.window();
        for width in [1120, 1040, 1039, 950, 860, 859, 760, 640, 860, 1120] {
            calendar.adapt_to_width(width);
            let stacked = width < 1040;
            let folded = width < 860;
            assert_eq!(
                calendar.month_page.orientation() == Orientation::Vertical,
                stacked
            );
            let inspector = calendar.inspector_card.widget();
            assert_eq!(inspector.width_request(), if stacked { -1 } else { 300 });
            assert_eq!(calendar.sidebar_popup.child().is_some(), folded);
            assert_eq!(calendar.sidebar_menu.get_visible(), folded);
            assert!(window.measure(Orientation::Horizontal, -1).0 <= 640);
            assert!(window.measure(Orientation::Vertical, width).0 <= 480);
            assert_eq!(calendar.selected_date(), today);
            window.child().unwrap().allocate(width, 480, -1, None);
            assert!(calendar.month_page.width() <= width);
            let sidebar = calendar.sidebar.widget();
            if folded {
                assert!(calendar.today_button.is_ancestor(&calendar.sidebar_popup));
                let minimum = sidebar.measure(Orientation::Horizontal, -1).0;
                sidebar.allocate(minimum, 480, -1, None);
            } else {
                assert!(sidebar.is_ancestor(window));
            }
            for button in [
                &calendar.today_button,
                &calendar.new_event_button,
                &calendar.import_button,
                &calendar.export_button,
            ] {
                let label = button.child().unwrap().downcast::<Label>().unwrap();
                assert!(label.width() >= label.measure(Orientation::Horizontal, -1).1);
            }
        }
        fx.cleanup();
    }

    #[gtk::test]
    fn window_builds_sidebar_grid_and_default_selection() {
        let today = date(2026, 12, 18);
        let Some(fx) = build_window("build", Some(today), today, None) else {
            return;
        };
        assert_eq!(
            fx.window.window.window().title().as_deref(),
            Some("Calendar")
        );
        assert_eq!(fx.window.selected_date(), today);
        assert_eq!(fx.window.visible_month(), (2026, 12));
        assert_eq!(fx.window.view_mode(), ViewMode::Month);
        assert_eq!(
            fx.window.view_stack.visible_child_name().as_deref(),
            Some("month")
        );

        let labels = labels_in(fx.window.window.window());
        for expected in [
            "Calendar",
            "Schedule",
            "Month",
            "Agenda / Upcoming",
            "Today",
            "New Event",
            "Import .ics...",
            "Export .ics...",
            "December 2026",
            "Friday, 18 December 2026",
            "No events for this day.",
        ] {
            assert!(
                labels.iter().any(|label| label == expected),
                "missing label {expected:?} in {labels:?}"
            );
        }
        // Both grids have 6×7 cells and Monday starts the week.
        assert_eq!(fx.window.month_cells.borrow().len(), 42);
        assert_eq!(fx.window.mini_cells.borrow().len(), 42);
        let first = fx.window.month_cells.borrow()[0].0;
        assert_eq!(first, date(2026, 11, 30));
        assert_eq!(first.weekday(), Weekday::Monday);

        let today_cell = cell_button(&fx.window, today, false).expect("today cell");
        assert!(today_cell.has_css_class("cal-day-today"));
        assert!(today_cell.has_css_class("cal-day-selected"));
        let outside = cell_button(&fx.window, date(2026, 11, 30), false).expect("outside cell");
        assert!(outside.has_css_class("cal-day-outside"));
        let mini_today = cell_button(&fx.window, today, true).expect("mini today");
        assert!(mini_today.has_css_class("cal-mini-today"));
        assert!(mini_today.has_css_class("cal-mini-selected"));

        fx.cleanup();
    }

    #[gtk::test]
    fn selecting_a_day_updates_highlight_inspector_and_month() {
        let today = date(2026, 12, 18);
        let Some(fx) = build_window("select", Some(today), today, None) else {
            return;
        };
        let target = date(2026, 12, 24);
        let button = cell_button(&fx.window, target, false).expect("target cell");
        button.emit_clicked();
        assert_eq!(fx.window.selected_date(), target);
        assert!(button.has_css_class("cal-day-selected"));
        let previous = cell_button(&fx.window, today, false).expect("today cell");
        assert!(previous.has_css_class("cal-day-today"));
        assert!(!previous.has_css_class("cal-day-selected"));
        assert_eq!(
            fx.window.inspector_title.label().to_string(),
            "Thursday, 24 December 2026"
        );
        let mini_target = cell_button(&fx.window, target, true).expect("mini target");
        assert!(mini_target.has_css_class("cal-mini-selected"));

        // Clicking a trailing day from the next month reveals that month.
        let next_month = date(2027, 1, 4);
        let trailing = cell_button(&fx.window, next_month, false).expect("trailing cell");
        trailing.emit_clicked();
        assert_eq!(fx.window.selected_date(), next_month);
        assert_eq!(fx.window.visible_month(), (2027, 1));
        assert_eq!(
            fx.window.month_title_label.label().to_string(),
            "January 2027"
        );
        assert_eq!(
            fx.window.mini_month_label.label().to_string(),
            "January 2027"
        );
        assert_eq!(
            fx.window.inspector_title.label().to_string(),
            "Monday, 4 January 2027"
        );

        fx.cleanup();
    }

    #[gtk::test]
    fn month_navigation_and_today_jump_work() {
        let today = date(2026, 12, 18);
        let Some(fx) = build_window("nav", Some(today), today, None) else {
            return;
        };
        fx.window.next_button.emit_clicked();
        assert_eq!(fx.window.visible_month(), (2027, 1));
        assert_eq!(fx.window.selected_date(), today);
        fx.window.prev_button.emit_clicked();
        fx.window.prev_button.emit_clicked();
        assert_eq!(fx.window.visible_month(), (2026, 11));
        assert_eq!(
            fx.window.month_title_label.label().to_string(),
            "November 2026"
        );

        fx.window.header_today_button.emit_clicked();
        assert_eq!(fx.window.visible_month(), (2026, 12));
        assert_eq!(fx.window.selected_date(), today);

        fx.window.mini_next_button.emit_clicked();
        assert_eq!(fx.window.visible_month(), (2027, 1));
        fx.window.mini_prev_button.emit_clicked();
        assert_eq!(fx.window.visible_month(), (2026, 12));
        fx.window.today_button.emit_clicked();
        assert_eq!(fx.window.selected_date(), today);

        fx.cleanup();
    }

    #[gtk::test]
    fn agenda_view_lists_upcoming_thirty_days_and_switches_back() {
        let today = date(2026, 12, 18);
        let Some(fx) = build_window("agenda", Some(today), today, None) else {
            return;
        };
        for (id, title, offset) in [
            ("past", "Past Event", -1_i64),
            ("today", "Today Event", 0),
            ("soon", "Soon Event", 5),
            ("edge", "Edge Event", 29),
            ("beyond", "Beyond Event", 30),
        ] {
            let day = today.add_days(offset).expect("offset date");
            let event = CalendarEvent::new(title, day)
                .with_id(id)
                .starting_at(time(9, 0));
            fx.window.upsert_event(event).expect("upsert");
        }

        fx.window.agenda_item.widget().emit_clicked();
        assert_eq!(fx.window.view_mode(), ViewMode::Agenda);
        assert_eq!(
            fx.window.view_stack.visible_child_name().as_deref(),
            Some("agenda")
        );
        assert!(
            fx.window
                .agenda_item
                .widget()
                .has_css_class("tupai-selected")
        );
        assert!(
            !fx.window
                .month_item
                .widget()
                .has_css_class("tupai-selected")
        );
        assert_eq!(
            fx.window.header_view_label.label().to_string(),
            "Upcoming 30 days"
        );

        let agenda_labels = labels_in(&fx.window.agenda_list);
        for expected in ["Today Event", "Soon Event", "Edge Event", "18 Dec 2026"] {
            assert!(
                agenda_labels.iter().any(|label| label == expected),
                "missing {expected:?} in agenda {agenda_labels:?}"
            );
        }
        assert!(!agenda_labels.iter().any(|label| label == "Past Event"));
        assert!(!agenda_labels.iter().any(|label| label == "Beyond Event"));
        let subtitle = fx.window.agenda_subtitle.label().to_string();
        assert!(subtitle.contains("18 Dec 2026"), "{subtitle}");
        assert!(subtitle.contains("16 Jan 2027"), "{subtitle}");
        assert!(subtitle.contains("3 events"), "{subtitle}");

        // Switch back to Month via the sidebar row.
        fx.window.month_item.widget().emit_clicked();
        assert_eq!(fx.window.view_mode(), ViewMode::Month);
        assert_eq!(
            fx.window.view_stack.visible_child_name().as_deref(),
            Some("month")
        );
        assert!(
            fx.window
                .month_item
                .widget()
                .has_css_class("tupai-selected")
        );
        let inspector_labels = labels_in(&fx.window.inspector_list);
        assert!(inspector_labels.iter().any(|label| label == "Today Event"));
        assert!(!inspector_labels.iter().any(|label| label == "Soon Event"));

        let stored = EventStore::new(fx.window.store_path())
            .load()
            .expect("reload stored events");
        assert_eq!(stored.len(), 5);

        fx.cleanup();
    }

    #[gtk::test]
    fn events_render_as_pills_persist_delete_and_dialogs_build() {
        let day = date(2026, 12, 18);
        let Some(fx) = build_window("events", Some(day), day, None) else {
            return;
        };
        for (index, title) in ["Alpha", "Beta", "Gamma"].iter().enumerate() {
            let event = CalendarEvent::new(*title, day)
                .with_id(format!("e{index}"))
                .starting_at(time(9 + index as u32, 0));
            fx.window.upsert_event(event).expect("upsert");
        }

        let cell = cell_button(&fx.window, day, false).expect("day cell");
        let cell_labels = labels_in(&cell);
        assert!(cell_labels.iter().any(|label| label == "Alpha"));
        assert!(cell_labels.iter().any(|label| label == "Beta"));
        assert!(!cell_labels.iter().any(|label| label == "Gamma"));
        assert!(cell_labels.iter().any(|label| label == "+1 more"));

        let inspector_labels = labels_in(&fx.window.inspector_list);
        for title in ["Alpha", "Beta", "Gamma"] {
            assert!(inspector_labels.iter().any(|label| label == title));
        }
        assert_eq!(fx.window.inspector_subtitle.label().to_string(), "3 events");
        let store = EventStore::new(fx.window.store_path());
        assert_eq!(store.load().expect("load").len(), 3);

        let buttons = buttons_in(&fx.window.inspector_list);
        let deletes: Vec<Button> = buttons
            .iter()
            .filter(|(label, _)| label == "Delete")
            .map(|(_, button)| button.clone())
            .collect();
        assert_eq!(deletes.len(), 3);
        deletes[0].emit_clicked();
        assert_eq!(store.load().expect("reload").len(), 2);
        let inspector_labels = labels_in(&fx.window.inspector_list);
        assert!(!inspector_labels.iter().any(|label| label == "Alpha"));
        assert!(inspector_labels.iter().any(|label| label == "Beta"));
        assert_eq!(fx.window.status_label.label().to_string(), "Event deleted.");

        // Edit dialog is prefilled and carries Save / Cancel actions.
        let remaining = fx.window.events();
        let (dialog, title_entry) = fx.window.build_event_dialog(Some(&remaining[0]));
        assert_eq!(dialog.window().title().as_deref(), Some("Edit Event"));
        assert_eq!(title_entry.text().as_str(), remaining[0].title);
        let dialog_labels = labels_in(dialog.content());
        assert!(dialog_labels.iter().any(|label| label == "All-day event"));
        let dialog_buttons = buttons_in(dialog.window());
        let labels: Vec<&str> = dialog_buttons.iter().map(|(l, _)| l.as_str()).collect();
        assert!(labels.contains(&"Save"));
        assert!(labels.contains(&"Cancel"));
        let entries = entries_in(dialog.content());
        assert!(
            entries
                .iter()
                .any(|entry| entry.text().as_str() == remaining[0].date.to_string())
        );
        dialog.close();

        // New-event dialog defaults to the selected date and empty title.
        let (new_dialog, new_title) = fx.window.build_event_dialog(None);
        assert_eq!(new_dialog.window().title().as_deref(), Some("New Event"));
        assert_eq!(new_title.text().as_str(), "");
        let entries = entries_in(new_dialog.content());
        assert!(
            entries
                .iter()
                .any(|entry| entry.text().as_str() == "2026-12-18")
        );
        new_dialog.close();

        fx.cleanup();
    }

    #[gtk::test]
    fn clock_preference_changes_event_time_labels() {
        let day = date(2026, 12, 18);
        let Some(fx) = build_window("clock", Some(day), day, None) else {
            return;
        };
        let event = CalendarEvent::new("Afternoon", day)
            .with_id("clock")
            .starting_at(time(13, 5))
            .ending_at(time(14, 30));
        fx.window.upsert_event(event).expect("upsert");
        let labels = labels_in(&fx.window.inspector_list);
        assert!(
            labels.iter().any(|label| label.contains("13:05 – 14:30")),
            "{labels:?}"
        );
        fx.window.set_clock_24h(false);
        assert!(!fx.window.clock_24h());
        let labels = labels_in(&fx.window.inspector_list);
        assert!(
            labels
                .iter()
                .any(|label| label.contains("1:05 PM – 2:30 PM")),
            "{labels:?}"
        );
        fx.window.set_clock_24h(true);
        assert!(fx.window.clock_24h());
        fx.cleanup();
    }

    #[gtk::test]
    fn import_export_paths_roundtrip_and_reject_bad_files() {
        let day = date(2026, 12, 18);
        let Some(fx) = build_window("io", Some(day), day, None) else {
            return;
        };
        let event = CalendarEvent::new("Offsite", day)
            .with_id("evt-ics")
            .starting_at(time(9, 0))
            .ending_at(time(17, 0))
            .at_location("Campus")
            .with_notes("Bring laptop");
        fx.window.upsert_event(event).expect("upsert");

        let export_path = fx.dir.join("calendar.ics");
        assert_eq!(fx.window.export_ics_path(&export_path).expect("export"), 1);
        let text = fs::read_to_string(&export_path).expect("read export");
        assert!(text.contains("SUMMARY:Offsite"));
        assert!(text.contains("LOCATION:Campus"));
        assert!(text.contains("DESCRIPTION:Bring laptop"));

        fx.window.delete_event("evt-ics").expect("delete");
        assert!(fx.window.events().is_empty());
        assert_eq!(fx.window.import_ics_path(&export_path).expect("import"), 1);
        let events = fx.window.events();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].id, "evt-ics");
        assert_eq!(events[0].title, "Offsite");
        assert_eq!(events[0].start, Some(time(9, 0)));
        assert_eq!(events[0].end, Some(time(17, 0)));
        assert_eq!(events[0].location, "Campus");
        assert_eq!(events[0].notes, "Bring laptop");
        assert_eq!(
            EventStore::new(fx.window.store_path())
                .load()
                .expect("reload")
                .len(),
            1
        );

        let bad = fx.dir.join("bad.ics");
        fs::write(&bad, "garbage").expect("write bad ics");
        assert!(fx.window.import_ics_path(&bad).is_err());
        assert_eq!(fx.window.events().len(), 1);
        assert!(fx.window.status_label.has_css_class("cal-status-error"));

        // Re-importing the same UID is idempotent.
        assert_eq!(
            fx.window.import_ics_path(&export_path).expect("reimport"),
            1
        );
        assert_eq!(fx.window.events().len(), 1);

        assert_eq!(
            ensure_ics_extension(Path::new("/tmp/calendar")),
            PathBuf::from("/tmp/calendar.ics")
        );
        assert_eq!(
            ensure_ics_extension(Path::new("/tmp/calendar.ICS")),
            PathBuf::from("/tmp/calendar.ICS")
        );
        assert_eq!(
            ensure_ics_extension(Path::new("/tmp/calendar.ics")),
            PathBuf::from("/tmp/calendar.ics")
        );

        fx.cleanup();
    }

    #[gtk::test]
    fn startup_open_ics_imports_into_store() {
        let day = date(2026, 12, 18);
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "delima-calendar-open-{}-{unique}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create dir");
        let ics_path = dir.join("startup.ics");
        fs::write(
            &ics_path,
            "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:startup-1\r\nDTSTART;VALUE=DATE:20261218\r\nSUMMARY:Startup Holiday\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n",
        )
        .expect("write ics");
        let Some(fx) = build_window("startup", Some(day), day, Some(ics_path)) else {
            let _ = fs::remove_dir_all(&dir);
            return;
        };
        let events = fx.window.events();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].id, "startup-1");
        assert_eq!(events[0].title, "Startup Holiday");
        assert!(events[0].all_day);
        assert!(fx.window.status_label.label().contains("Imported 1 event"));
        let stored = EventStore::new(fx.window.store_path())
            .load()
            .expect("reload");
        assert_eq!(stored.len(), 1);
        fx.cleanup();
        let _ = fs::remove_dir_all(&dir);
    }

    #[gtk::test]
    fn creating_event_through_dialog_validates_and_persists() {
        let day = date(2026, 12, 18);
        let Some(fx) = build_window("dialog", Some(day), day, None) else {
            return;
        };
        let (dialog, title_entry) = fx.window.build_event_dialog(None);
        let buttons = buttons_in(dialog.window());
        let save = buttons
            .iter()
            .find(|(label, _)| label == "Save")
            .map(|(_, button)| button.clone())
            .expect("Save action");
        // Empty title is rejected and the error is shown in the dialog.
        save.emit_clicked();
        assert!(fx.window.events().is_empty());
        let dialog_labels = labels_in(dialog.content());
        assert!(
            dialog_labels.iter().any(|label| label == "Enter a title."),
            "{dialog_labels:?}"
        );

        // Fill the fields and save: entries are title, date, start, end, location.
        title_entry.set_text("Dentist");
        let entries = entries_in(dialog.content());
        assert_eq!(entries.len(), 5);
        assert_eq!(entries[1].text().as_str(), "2026-12-18");
        entries[2].set_text("13:15");
        entries[3].set_text("14:00");
        entries[4].set_text("Clinic");
        save.emit_clicked();

        let events = fx.window.events();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].title, "Dentist");
        assert_eq!(events[0].date, day);
        assert_eq!(events[0].start, Some(time(13, 15)));
        assert_eq!(events[0].end, Some(time(14, 0)));
        assert_eq!(events[0].location, "Clinic");
        let stored = EventStore::new(fx.window.store_path())
            .load()
            .expect("reload");
        assert_eq!(stored, events);
        let inspector_labels = labels_in(&fx.window.inspector_list);
        assert!(inspector_labels.iter().any(|label| label == "Dentist"));
        dialog.close();
        fx.cleanup();
    }

    #[test]
    fn event_form_parsing_validates_and_normalizes() {
        let created = parse_event_form(
            "  Team sync  ",
            "2026-12-18",
            false,
            "09:00",
            "10:30",
            " Room 4 ",
            " Agenda ",
            None,
        )
        .expect("valid timed event");
        assert_eq!(created.title, "Team sync");
        assert_eq!(created.date, date(2026, 12, 18));
        assert_eq!(created.start, Some(time(9, 0)));
        assert_eq!(created.end, Some(time(10, 30)));
        assert!(!created.all_day);
        assert!(!created.id.is_empty());
        assert_eq!(created.location, "Room 4");
        assert_eq!(created.notes, "Agenda");

        let all_day = parse_event_form("Holiday", "2026-12-18", true, "junk", "junk", "", "", None)
            .expect("all-day ignores times");
        assert!(all_day.all_day);
        assert_eq!(all_day.start, None);
        assert_eq!(all_day.end, None);

        let edited = parse_event_form(
            "Team sync",
            "2026-12-18",
            false,
            "9:05",
            "",
            "",
            "",
            Some("keep-id".to_string()),
        )
        .expect("single-digit hour");
        assert_eq!(edited.id, "keep-id");
        assert_eq!(edited.start, Some(time(9, 5)));
        assert_eq!(edited.end, None);

        assert_eq!(
            parse_event_form("", "2026-12-18", true, "", "", "", "", None),
            Err("Enter a title.".to_string())
        );
        assert!(parse_event_form("X", "not-a-date", true, "", "", "", "", None).is_err());
        assert_eq!(
            parse_event_form("X", "2026-12-18", false, "", "", "", "", None),
            Err("Enter a start time or mark the event all day.".to_string())
        );
        assert!(parse_event_form("X", "2026-12-18", false, "25:00", "", "", "", None).is_err());
        assert_eq!(
            parse_event_form("X", "2026-12-18", false, "09:00", "08:00", "", "", None),
            Err("End time must be at or after the start time.".to_string())
        );
        assert!(parse_event_form("X", "2026-12-18", false, "09:00", "bad", "", "", None).is_err());
    }
}
