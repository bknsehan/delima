//! Reusable per-item tray popover (`delima-tray-popover`).
//!
//! One lightweight `GtkStack`-backed container switches cleanly between focused
//! pages for Clock (`Calendar`), Wi-Fi (`Wifi`), Bluetooth (`Bluetooth`),
//! Speaker (`Audio`), Power (`Power`), and Clipboard History (`Clipboard`)
//! without tearing down or recreating the layer surface.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::Path;
use std::rc::Rc;

use tupai::TupaiSwitch;
use gtk::prelude::*;
use gtk::{
    Align, Box as GtkBox, Button, Grid, Image, Label, Orientation, ProgressBar, Scale, Stack,
    StackTransitionType,
};

use delima_system::network::{DeviceKind, NetworkDeviceStatus};
use delima_system::sound::SoundEvent;

use crate::backends::runtime::Runtime;
use crate::clipboard::{self, ClipboardStore};
use crate::quick_state::{BluetoothQuickDevice, PowerMode, QuickState, WifiRow};
use crate::shell_state::TrayPage;
use crate::shell_ui::{glass_box, icon_button, label};

/// Receives a cue request from a control the user just touched.
pub(crate) type CueSlot = Rc<dyn Fn(SoundEvent)>;
/// Opens `delima-settings`, optionally deep-linking directly to a `--page`.
pub(crate) type SettingsSlot = Rc<dyn Fn(Option<&str>)>;

const PAGE_CALENDAR: &str = "calendar";
const PAGE_WIFI: &str = "wifi";
const PAGE_BLUETOOTH: &str = "bluetooth";
const PAGE_AUDIO: &str = "audio";
const PAGE_POWER: &str = "power";
const PAGE_CLIPBOARD: &str = "clipboard";

/// Placeholder shown on a live host while a fresh Wi-Fi scan is running.
const WIFI_SCANNING: &str = "Scanning for Wi-Fi networks...";
/// Placeholder shown on a live host when the scan found nothing.
const WIFI_EMPTY: &str = "No Wi-Fi networks found";

/// Detected system battery readout from `/sys/class/power_supply`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BatteryInfo {
    /// Charge level `0..=100`.
    pub capacity: u8,
    /// Kernel status (`Charging`, `Discharging`, `Full`, `Not charging`, ...).
    pub status: String,
    /// Optional charge-control threshold percentage (`charge_control_end_threshold`).
    pub charge_limit: Option<u8>,
}

/// Reusable compact tray popover switching pages via a single `GtkStack`.
pub struct TrayPopover {
    root: GtkBox,
    stack: Stack,
    power_refresh: Rc<dyn Fn()>,
    bluetooth_refresh: Rc<dyn Fn()>,
    wifi_refresh: Rc<dyn Fn()>,
    /// Re-reads the default sink's state before the Audio page is shown, so
    /// opening it never acts on a stale mute flag.
    audio_refresh: Rc<dyn Fn()>,
    /// Starts and stops the Audio page's application poll.
    ///
    /// The poll only exists while the Audio page is the visible one: a hidden
    /// popover costs zero subprocesses, and an external mixer change still
    /// arrives as soon as the page is opened.
    audio_poll: Rc<AudioPoll>,
    calendar_refresh: Rc<dyn Fn()>,
    /// Starts/stops the Calendar page's one-second clock.
    ///
    /// The timer only exists while the Calendar page is the visible one: a
    /// hidden popover costs zero wakeups.
    calendar_clock: Rc<CalendarClock>,
    /// Re-renders the clipboard list from the model.
    clipboard_refresh: Rc<dyn Fn()>,
    /// Fixed two-tab clipboard view, so the picker can take keyboard focus,
    /// move the selection with Up/Down, and keep its History/Saved rows live.
    clipboard_page: Rc<ClipboardPage>,
}

impl TrayPopover {
    /// Builds the popover and its dedicated pages.
    ///
    /// `on_copy` receives the text of a chosen history entry; the shell sends it
    /// to the compositor, which then serves it to every client. `on_cue` plays a
    /// sound cue for a volume step, so the tray slider and the panel scroll
    /// sound alike.
    pub fn new(
        quick: QuickState,
        runtime: Rc<Runtime>,
        clipboard: Rc<RefCell<ClipboardStore>>,
        on_copy: impl Fn(&str) + 'static,
        on_open_settings: impl Fn(Option<&str>) + 'static,
        on_cue: CueSlot,
    ) -> Self {
        let root = glass_box(Orientation::Vertical, 0, "tupai-quick-popover");
        root.set_hexpand(false);
        root.set_vexpand(false);
        root.set_valign(Align::Start);

        let stack = Stack::new();
        stack.set_hhomogeneous(false);
        stack.set_vhomogeneous(false);
        stack.set_vexpand(false);
        stack.set_valign(Align::Start);
        stack.set_transition_type(StackTransitionType::None);

        let on_settings: SettingsSlot = Rc::new(on_open_settings);
        let (calendar_page, calendar_refresh, calendar_clock) = build_calendar_page();
        let (bluetooth_page, bluetooth_refresh) =
            build_bluetooth_page(quick.clone(), runtime.clone(), on_settings.clone());
        let (wifi_page, wifi_refresh) =
            build_wifi_page(quick.clone(), runtime.clone(), on_settings.clone());
        let (audio_page, audio_refresh, audio_poll) =
            build_audio_page(quick.clone(), runtime.clone(), on_settings, on_cue);
        let (power_page, power_refresh) = build_power_page(quick, runtime);
        let (clipboard_page_widget, clipboard_refresh, clipboard_page) =
            build_clipboard_page(clipboard.clone(), on_copy);

        stack.add_named(&calendar_page, Some(PAGE_CALENDAR));
        stack.add_named(&wifi_page, Some(PAGE_WIFI));
        stack.add_named(&bluetooth_page, Some(PAGE_BLUETOOTH));
        stack.add_named(&audio_page, Some(PAGE_AUDIO));
        stack.add_named(&power_page, Some(PAGE_POWER));
        stack.add_named(&clipboard_page_widget, Some(PAGE_CLIPBOARD));
        stack.set_visible_child_name(PAGE_WIFI);

        root.append(&stack);

        Self {
            root,
            stack,
            power_refresh,
            bluetooth_refresh,
            wifi_refresh,
            audio_refresh,
            audio_poll,
            calendar_refresh,
            calendar_clock,
            clipboard_refresh,
            clipboard_page,
        }
    }

    /// Gives the Clipboard list the keyboard focus.
    ///
    /// Called whenever the page is shown, in both the preview and the native
    /// mount, so `Escape`/Up/Down/Enter work without a first click.
    pub fn focus_clipboard(&self) {
        self.clipboard_page.focus();
    }

    /// Re-renders the Clipboard page from the model.
    ///
    /// Called after a copy lands in the history, so an open picker shows the new
    /// entry immediately instead of only after a page switch.
    pub fn refresh_clipboard(&self) {
        (self.clipboard_refresh)();
    }

    pub fn widget(&self) -> &GtkBox {
        &self.root
    }

    /// Switches the active page before sizing/displaying the popover.
    pub fn set_page(&self, page: TrayPage) {
        let name = match page {
            TrayPage::Calendar => {
                (self.calendar_refresh)();
                PAGE_CALENDAR
            }
            TrayPage::Wifi => {
                (self.wifi_refresh)();
                PAGE_WIFI
            }
            TrayPage::Bluetooth => {
                (self.bluetooth_refresh)();
                PAGE_BLUETOOTH
            }
            TrayPage::Audio => {
                (self.audio_refresh)();
                PAGE_AUDIO
            }
            TrayPage::Power => {
                (self.power_refresh)();
                PAGE_POWER
            }
            TrayPage::Clipboard => {
                (self.clipboard_refresh)();
                PAGE_CLIPBOARD
            }
        };
        // The live clock runs only while its own page is up.
        if name == PAGE_CALENDAR {
            self.calendar_clock.start();
        } else {
            self.calendar_clock.stop();
        }
        if name == PAGE_AUDIO {
            self.audio_poll.start();
        } else {
            self.audio_poll.stop();
        }
        if self.stack.visible_child_name().as_deref() != Some(name) {
            self.stack.set_visible_child_name(name);
        }
        self.root.queue_resize();
    }

    /// Stops the Calendar clock and the Audio poll when the popover closes.
    ///
    /// Called on every close path (Escape, scrim click, page switch away), so a
    /// hidden page never keeps a timer or a subprocess alive.
    pub fn suspend(&self) {
        self.calendar_clock.stop();
        self.audio_poll.stop();
    }

    /// Switches the Calendar clock between 12-hour (`false`) and 24-hour (`true`)
    /// formatting live.
    pub fn set_clock_24h(&self, use_24h: bool) {
        self.calendar_clock.set_24h(use_24h);
    }
}

// ---------------------------------------------------------------------------
// Calendar Page
// ---------------------------------------------------------------------------

fn today_ymd() -> (i32, i32, i32) {
    if let Ok(now) = gtk::glib::DateTime::now_local() {
        return (now.year(), now.month(), now.day_of_month());
    }
    (2026, 12, 10)
}

/// Formats the Calendar page's live clock lines for one moment in 24-hour mode.
///
/// Returns `(time, date)` with seconds and a full readable date. Pure so the
/// format is unit-tested without a display; the caller only formats `now`.
#[cfg(test)]
#[must_use]
pub fn clock_lines(dt: &gtk::glib::DateTime) -> (String, String) {
    clock_lines_for(dt, true)
}

/// Formats the Calendar page's live clock lines for one moment in either
/// 12-hour (`%l:%M:%S %p`) or 24-hour (`%H:%M:%S`) mode.
#[must_use]
pub fn clock_lines_for(dt: &gtk::glib::DateTime, use_24h: bool) -> (String, String) {
    let fmt = if use_24h { "%H:%M:%S" } else { "%l:%M:%S %p" };
    let time = dt
        .format(fmt)
        .map(|text| text.trim().to_string())
        .unwrap_or_else(|_| "--:--:--".to_string());
    // The day is appended by hand: `%e` pads single-digit days, and GLib pads
    // with U+2007 FIGURE SPACE, which leaves an invisible ragged gap.
    let date = dt
        .format("%A, %B")
        .map(|text| format!("{text} {}, {}", dt.day_of_month(), dt.year()))
        .unwrap_or_else(|_| "---".to_string());
    (time, date)
}

/// The Calendar page's live time, refreshed once a second while visible.
///
/// The timer is created on [`Self::start`] and removed on [`Self::stop`], so a
/// closed popover or another tray page leaves no one-second source running.
pub struct CalendarClock {
    time: Label,
    date: Label,
    use_24h: Cell<bool>,
    timer: RefCell<Option<gtk::glib::SourceId>>,
}

impl CalendarClock {
    fn new(time: Label, date: Label) -> Rc<Self> {
        let clock = Rc::new(Self {
            time,
            date,
            use_24h: Cell::new(false),
            timer: RefCell::new(None),
        });
        clock.refresh();
        clock
    }

    /// Switches between 12-hour (`false`) and 24-hour (`true`) formatting live.
    pub fn set_24h(&self, use_24h: bool) {
        if self.use_24h.replace(use_24h) == use_24h {
            return;
        }
        self.refresh();
    }

    /// Paints the current time and date once.
    fn refresh(&self) {
        let Ok(now) = gtk::glib::DateTime::now_local() else {
            self.time.set_label("--:--:--");
            self.date.set_label("---");
            return;
        };
        let (time, date) = clock_lines_for(&now, self.use_24h.get());
        self.time.set_label(&time);
        self.date.set_label(&date);
    }

    /// True while the one-second timer is installed.
    #[must_use]
    pub fn running(&self) -> bool {
        self.timer.borrow().is_some()
    }

    /// Starts ticking (idempotent: a second start adds no source).
    pub fn start(self: &Rc<Self>) {
        if self.running() {
            self.refresh();
            return;
        }
        self.refresh();
        let weak = Rc::downgrade(self);
        let id = gtk::glib::timeout_add_seconds_local(1, move || {
            let Some(clock) = weak.upgrade() else {
                return gtk::glib::ControlFlow::Break;
            };
            clock.refresh();
            gtk::glib::ControlFlow::Continue
        });
        *self.timer.borrow_mut() = Some(id);
    }

    /// Stops ticking; the label keeps its last value.
    pub fn stop(&self) {
        if let Some(source) = self.timer.borrow_mut().take() {
            source.remove();
        }
    }
}

impl Drop for CalendarClock {
    fn drop(&mut self) {
        self.stop();
    }
}

fn build_calendar_page() -> (GtkBox, Rc<dyn Fn()>, Rc<CalendarClock>) {
    let page = GtkBox::new(Orientation::Vertical, 10);
    page.add_css_class("tupai-tray-page");
    page.set_size_request(280, -1);

    // Live clock header: seconds-resolution time over a full readable date.
    let clock_box = GtkBox::new(Orientation::Vertical, 0);
    clock_box.add_css_class("tupai-calendar-clock");
    let time_label = Label::new(None);
    time_label.add_css_class("tupai-calendar-time");
    time_label.set_halign(Align::Start);
    time_label.set_xalign(0.0);
    let date_label = Label::new(None);
    date_label.add_css_class("tupai-calendar-date");
    date_label.set_halign(Align::Start);
    date_label.set_xalign(0.0);
    clock_box.append(&time_label);
    clock_box.append(&date_label);
    page.append(&clock_box);
    let clock = CalendarClock::new(time_label, date_label);

    let (init_year, init_month, _) = today_ymd();
    let viewed = Rc::new(Cell::new((init_year, init_month)));

    let header = GtkBox::new(Orientation::Horizontal, 6);
    let month_label = label("", Some("tupai-card-title"));
    month_label.set_hexpand(true);

    let today_btn = Button::with_label("Today");
    today_btn.add_css_class("tupai-flat");
    today_btn.add_css_class("tupai-calendar-today-btn");

    let prev = icon_button("go-previous-symbolic", "Previous month");
    prev.add_css_class("tupai-flat");
    let next = icon_button("go-next-symbolic", "Next month");
    next.add_css_class("tupai-flat");

    header.append(&month_label);
    header.append(&today_btn);
    header.append(&prev);
    header.append(&next);

    let grid = Grid::new();
    grid.add_css_class("tupai-calendar-grid");
    grid.set_column_spacing(4);
    grid.set_row_spacing(4);
    grid.set_column_homogeneous(true);

    for (col, day_name) in ["Mo", "Tu", "We", "Th", "Fr", "Sa", "Su"]
        .iter()
        .enumerate()
    {
        let wd = label(day_name, Some("tupai-caption"));
        wd.add_css_class("tupai-calendar-weekday");
        wd.set_halign(Align::Center);
        grid.attach(&wd, col as i32, 0, 1, 1);
    }

    let mut cells: Vec<Label> = Vec::with_capacity(42);
    for idx in 0..42 {
        let cell = Label::new(None);
        cell.add_css_class("tupai-calendar-day");
        cell.set_halign(Align::Center);
        cell.set_valign(Align::Center);
        cell.set_size_request(32, 28);
        let row = (idx / 7) + 1;
        let col = idx % 7;
        grid.attach(&cell, col, row, 1, 1);
        cells.push(cell);
    }

    let render: Rc<dyn Fn()> = {
        let viewed = viewed.clone();
        let month_label = month_label.clone();
        let today_btn = today_btn.clone();
        let cells = cells.clone();
        Rc::new(move || {
            let (year, month) = viewed.get();
            let (cur_y, cur_m, cur_d) = today_ymd();
            month_label.set_label(&format!("{} {year}", month_name(month)));
            today_btn.set_sensitive(year != cur_y || month != cur_m);

            let lead = first_weekday_mon0(year, month);
            let dim = days_in_month(year, month);
            let (py, pm) = shift_month(year, month, -1);
            let prev_dim = days_in_month(py, pm);

            for (idx, cell) in cells.iter().enumerate() {
                cell.remove_css_class("tupai-calendar-today");
                cell.remove_css_class("tupai-calendar-muted");

                let pos = idx as i32;
                if pos < lead {
                    let day = prev_dim - lead + pos + 1;
                    cell.set_label(&day.to_string());
                    cell.add_css_class("tupai-calendar-muted");
                } else if pos < lead + dim {
                    let day = pos - lead + 1;
                    cell.set_label(&day.to_string());
                    if year == cur_y && month == cur_m && day == cur_d {
                        cell.add_css_class("tupai-calendar-today");
                    }
                } else {
                    let day = pos - (lead + dim) + 1;
                    cell.set_label(&day.to_string());
                    cell.add_css_class("tupai-calendar-muted");
                }
            }
        })
    };

    render();

    {
        let viewed = viewed.clone();
        let render = render.clone();
        prev.connect_clicked(move |_| {
            let (y, m) = viewed.get();
            viewed.set(shift_month(y, m, -1));
            render();
        });
    }
    {
        let viewed = viewed.clone();
        let render = render.clone();
        next.connect_clicked(move |_| {
            let (y, m) = viewed.get();
            viewed.set(shift_month(y, m, 1));
            render();
        });
    }
    {
        let viewed = viewed.clone();
        let render = render.clone();
        today_btn.connect_clicked(move |_| {
            let (y, m, _) = today_ymd();
            viewed.set((y, m));
            render();
        });
    }

    let refresh: Rc<dyn Fn()> = {
        Rc::new(move || {
            let (y, m, _) = today_ymd();
            viewed.set((y, m));
            render();
        })
    };

    page.append(&header);
    page.append(&grid);
    (page, refresh, clock)
}

// ---------------------------------------------------------------------------
// Wi-Fi Page
// ---------------------------------------------------------------------------

fn build_wifi_page(
    quick: QuickState,
    runtime: Rc<Runtime>,
    on_open_settings: SettingsSlot,
) -> (GtkBox, Rc<dyn Fn()>) {
    let page = GtkBox::new(Orientation::Vertical, 10);
    page.add_css_class("tupai-tray-page");
    page.set_size_request(PICKER_WIDTH, PICKER_HEIGHT);

    let header = GtkBox::new(Orientation::Horizontal, 8);
    header.append(&Image::from_icon_name("network-wireless-symbolic"));
    let title = label("Network", Some("tupai-card-title"));
    title.set_hexpand(true);
    let refresh_btn = icon_button("view-refresh-symbolic", "Refresh Wi-Fi networks");
    refresh_btn.add_css_class("tupai-flat");
    let switch = TupaiSwitch::with_active(quick.wifi());
    header.append(&title);
    header.append(&refresh_btn);
    header.append(switch.widget());

    let status = label("", Some("tupai-caption"));
    status.set_wrap(true);
    status.set_lines(2);
    status.set_max_width_chars(42);
    status.set_ellipsize(gtk::pango::EllipsizeMode::End);
    status.set_xalign(0.0);
    let list = GtkBox::new(Orientation::Vertical, 4);
    list.add_css_class("tupai-quick-section");

    // Rows are rebuilt from the model, so a rescan that adds or drops a
    // network never leaves a stale entry behind.

    let settings_btn = Button::with_label("Wi-Fi Settings");
    settings_btn.add_css_class("tupai-flat");
    settings_btn.set_halign(Align::Start);
    settings_btn.connect_clicked(move |_| on_open_settings(Some("network")));

    let syncing = Rc::new(Cell::new(false));
    let scanning = Rc::new(Cell::new(false));
    {
        let quick = quick.clone();
        let syncing = syncing.clone();
        let runtime = runtime.clone();
        switch.connect_toggled(move |enabled| {
            if !syncing.get() {
                quick.set_wifi(enabled);
                runtime.set_wifi(enabled);
            }
        });
    }

    let render_rows = {
        let list = list.clone();
        let quick = quick.clone();
        let runtime = runtime.clone();
        move |rows: &[WifiRow], placeholder: Option<&str>| {
            while let Some(child) = list.first_child() {
                list.remove(&child);
            }
            if let Some(text) = placeholder {
                let empty = label(text, Some("tupai-caption"));
                empty.set_halign(Align::Center);
                empty.set_margin_top(4);
                empty.set_margin_bottom(4);
                list.append(&empty);
                return;
            }
            for row in rows {
                let row_btn = Button::new();
                row_btn.add_css_class("tupai-tray-list-row");
                let row_box = GtkBox::new(Orientation::Horizontal, 6);
                row_box.append(&Image::from_icon_name(delima_system::network::signal_icon(
                    row.signal,
                )));
                let name = label(&row.ssid, None);
                name.set_hexpand(true);
                name.set_ellipsize(gtk::pango::EllipsizeMode::End);
                row_box.append(&name);
                if !row.band.is_empty() {
                    let band_badge = label(&row.band, Some("tupai-tray-badge"));
                    band_badge.set_valign(Align::Center);
                    row_box.append(&band_badge);
                }
                if !row.security.is_empty() {
                    let sec_badge = label(&row.security, Some("tupai-tray-badge"));
                    sec_badge.set_valign(Align::Center);
                    row_box.append(&sec_badge);
                }
                let lock = Image::from_icon_name("network-wireless-encrypted-symbolic");
                lock.add_css_class("tupai-dim");
                lock.set_visible(row.secured);
                let check = Image::from_icon_name("object-select-symbolic");
                check.add_css_class("tupai-tray-check");
                check.set_visible(row.connected);
                row_box.append(&lock);
                row_box.append(&check);
                row_btn.set_child(Some(&row_box));
                if row.connected {
                    row_btn.add_css_class("tupai-tray-row-active");
                }

                let quick = quick.clone();
                let runtime = runtime.clone();
                let ssid = row.ssid.clone();
                row_btn.connect_clicked(move |_| {
                    quick.set_wifi(true);
                    quick.set_wifi_network(ssid.clone());
                    runtime.set_wifi(true);
                    runtime.connect_wifi(&ssid);
                });
                list.append(&row_btn);
            }
        }
    };

    // Seed from the state the shell already has: the host's scan when it
    // produced one, the clearly-mocked list only in mock/tool-less runs, or a
    // clear scanning/empty state on a live host with no results yet.
    let live_seed = crate::backends::network::available();
    let scanned = quick.wifi_networks();
    let seeded: Vec<WifiRow> = if scanned.is_empty() && !live_seed {
        fallback_rows()
    } else {
        scanned
    };
    let seeded_placeholder = if seeded.is_empty() && live_seed {
        Some(if scanning.get() {
            WIFI_SCANNING
        } else {
            WIFI_EMPTY
        })
    } else {
        None
    };
    render_rows(&seeded, seeded_placeholder);

    let sync_ui: Rc<dyn Fn(&QuickState)> = {
        let status = status.clone();
        let list = list.clone();
        let switch = switch.clone();
        let scanning = scanning.clone();
        let render_rows = render_rows.clone();
        let rendered: Rc<RefCell<(Vec<WifiRow>, Option<&'static str>)>> =
            Rc::new(RefCell::new((seeded, seeded_placeholder)));
        Rc::new(move |quick: &QuickState| {
            let enabled = quick.wifi();
            syncing.set(true);
            switch.set_active(enabled);
            syncing.set(false);
            list.set_visible(enabled);

            let live_backend = crate::backends::network::available();
            let scanned = quick.wifi_networks();
            let rows = if scanned.is_empty() && !live_backend {
                fallback_rows()
            } else {
                scanned
            };
            let placeholder = if rows.is_empty() && live_backend {
                Some(if scanning.get() {
                    WIFI_SCANNING
                } else {
                    WIFI_EMPTY
                })
            } else {
                None
            };
            let devices = {
                let host = quick.network_devices();
                if host.is_empty() && !live_backend {
                    crate::backends::network::fallback_device_statuses()
                } else {
                    host
                }
            };
            let summary = network_connection_summary(
                enabled,
                &quick.wifi_network(),
                &devices,
                &rows,
                live_backend,
            );
            status.set_label(&summary);
            status.set_tooltip_text(Some(&summary));

            // Rebuild when any row detail or the scanning placeholder changes.
            let mut rendered = rendered.borrow_mut();
            if rendered.0 != rows || rendered.1 != placeholder {
                rendered.0 = rows.clone();
                rendered.1 = placeholder;
                render_rows(&rows, placeholder);
            }
        })
    };
    sync_ui(&quick);
    {
        let weak = quick.downgrade();
        let sync_ui = sync_ui.clone();
        quick.connect_changed(move || {
            if let Some(quick) = weak.upgrade() {
                sync_ui(&quick);
            }
        });
    }

    let wifi_refresh: Rc<dyn Fn()> = {
        let quick = quick.clone();
        let runtime = runtime.clone();
        let scanning = scanning.clone();
        let sync_ui = sync_ui.clone();
        Rc::new(move || {
            scanning.set(true);
            sync_ui(&quick);
            let scanning_done = scanning.clone();
            let sync_done = sync_ui.clone();
            let quick_done = quick.clone();
            runtime.refresh_wifi(move || {
                scanning_done.set(false);
                sync_done(&quick_done);
            });
        })
    };
    {
        let wifi_refresh = wifi_refresh.clone();
        refresh_btn.connect_clicked(move |_| wifi_refresh());
    }

    page.append(&header);
    page.append(&status);
    let networks = gtk::ScrolledWindow::new();
    networks.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    networks.set_vexpand(true);
    networks.set_child(Some(&list));
    page.append(&networks);
    page.append(&settings_btn);
    (page, wifi_refresh)
}

/// Formats active interface connection info (kind, interface, IPv4, band) for
/// the Network tray subtitle.
#[must_use]
pub fn network_connection_summary(
    wifi_enabled: bool,
    active_ssid: &str,
    devices: &[NetworkDeviceStatus],
    networks: &[WifiRow],
    live_backend: bool,
) -> String {
    let mut lines: Vec<String> = Vec::new();
    let connected_devices: Vec<&NetworkDeviceStatus> = devices
        .iter()
        .filter(|dev| {
            dev.connected() && matches!(dev.kind, DeviceKind::Ethernet | DeviceKind::Wifi)
        })
        .collect();

    for dev in &connected_devices {
        match dev.kind {
            DeviceKind::Ethernet => {
                let mut parts = vec![format!("Ethernet ({})", dev.device)];
                if dev.has_address() {
                    parts.push(dev.ipv4.clone());
                } else if !dev.connection.is_empty() {
                    parts.push(dev.connection.clone());
                }
                lines.push(parts.join(" · "));
            }
            DeviceKind::Wifi => {
                if !wifi_enabled {
                    continue;
                }
                let ssid = if !dev.connection.is_empty() {
                    dev.connection.as_str()
                } else {
                    active_ssid
                };
                let band = networks
                    .iter()
                    .find(|row| (row.connected || row.ssid == ssid) && !row.band.is_empty())
                    .map(|row| row.band.as_str());
                let mut parts = vec![format!("Wi-Fi ({})", dev.device)];
                if !ssid.is_empty() {
                    parts.push(ssid.to_string());
                }
                if let Some(band) = band {
                    parts.push(band.to_string());
                }
                if dev.has_address() {
                    parts.push(dev.ipv4.clone());
                }
                lines.push(parts.join(" · "));
            }
            DeviceKind::Other => {}
        }
    }

    if !wifi_enabled {
        lines.push("Wi-Fi is turned off".to_string());
    } else if !connected_devices
        .iter()
        .any(|dev| dev.kind == DeviceKind::Wifi)
    {
        let active_row = networks.iter().find(|row| row.connected);
        if let Some(row) = active_row {
            let mut parts = vec!["Wi-Fi".to_string(), row.ssid.clone()];
            if !row.band.is_empty() {
                parts.push(row.band.clone());
            }
            lines.push(parts.join(" · "));
        } else if connected_devices.is_empty() {
            if active_ssid.is_empty() {
                lines.push("Wi-Fi enabled · Not connected".to_string());
            } else {
                lines.push(format!("Wi-Fi · {active_ssid}"));
            }
        }
    }

    if !live_backend {
        lines.push("nmcli unavailable · showing sample network data".to_string());
    }
    lines.join("\n")
}

// ---------------------------------------------------------------------------
// Bluetooth Page
// ---------------------------------------------------------------------------

/// Formats the Bluetooth page subtitle from the shared QuickState.
#[must_use]
pub fn bluetooth_status_summary(
    available: bool,
    powered: bool,
    devices: &[BluetoothQuickDevice],
    live_backend: bool,
) -> String {
    let mut lines = Vec::new();
    if !available {
        lines.push(if live_backend {
            "No Bluetooth adapter found.".to_string()
        } else {
            "Bluetooth is unavailable in this run.".to_string()
        });
    } else if !powered {
        lines.push("Bluetooth is off.".to_string());
    } else {
        let connected: Vec<&str> = devices
            .iter()
            .filter(|device| device.connected)
            .map(|device| device.name.as_str())
            .collect();
        if !connected.is_empty() {
            lines.push(format!("Connected · {}", connected.join(", ")));
        } else if devices.is_empty() {
            lines.push("Bluetooth is on · No paired devices.".to_string());
        } else {
            lines.push("Bluetooth is on · Nothing connected.".to_string());
        }
    }
    if !live_backend {
        lines.push("Bluetooth status is UI-only in this run.".to_string());
    }
    lines.join("\n")
}

fn build_bluetooth_page(
    quick: QuickState,
    runtime: Rc<Runtime>,
    on_open_settings: SettingsSlot,
) -> (GtkBox, Rc<dyn Fn()>) {
    let page = GtkBox::new(Orientation::Vertical, 10);
    page.add_css_class("tupai-tray-page");
    page.set_size_request(320, -1);

    let header = GtkBox::new(Orientation::Horizontal, 8);
    let header_icon = Image::from_icon_name("bluetooth-disabled-symbolic");
    let title = label("Bluetooth", Some("tupai-card-title"));
    title.set_hexpand(true);
    let switch = TupaiSwitch::with_active(quick.bt_powered());
    header.append(&header_icon);
    header.append(&title);
    header.append(switch.widget());

    let status = label("", Some("tupai-caption"));
    status.set_wrap(true);
    status.set_xalign(0.0);

    let list = GtkBox::new(Orientation::Vertical, 4);
    list.add_css_class("tupai-quick-section");

    let syncing = Rc::new(Cell::new(false));
    {
        let quick = quick.clone();
        let runtime = runtime.clone();
        let syncing = syncing.clone();
        switch.connect_toggled(move |enabled| {
            if syncing.get() {
                return;
            }
            if quick.set_bluetooth_powered(enabled) {
                runtime.set_bluetooth_powered(enabled);
            }
        });
    }

    let render_rows = {
        let list = list.clone();
        let runtime = runtime.clone();
        move |rows: &[BluetoothQuickDevice], powered: bool| {
            while let Some(child) = list.first_child() {
                list.remove(&child);
            }
            if rows.is_empty() {
                let empty = label("No paired devices.", Some("tupai-dim"));
                empty.set_halign(Align::Center);
                list.append(&empty);
                return;
            }
            for row in rows {
                let row_btn = Button::new();
                row_btn.add_css_class("tupai-tray-list-row");
                row_btn.set_sensitive(powered);
                let row_box = GtkBox::new(Orientation::Horizontal, 6);
                row_box.append(&Image::from_icon_name(&row.icon));
                let name = label(&row.name, None);
                name.set_hexpand(true);
                name.set_ellipsize(gtk::pango::EllipsizeMode::End);
                row_box.append(&name);
                if let Some(percent) = row.battery_percentage {
                    let battery = label(&format!("{percent}%"), Some("tupai-tray-badge"));
                    battery.set_valign(Align::Center);
                    row_box.append(&battery);
                }
                let action = label(
                    if row.connected {
                        "Disconnect"
                    } else {
                        "Connect"
                    },
                    Some("tupai-tray-badge"),
                );
                action.set_valign(Align::Center);
                row_box.append(&action);
                if row.connected {
                    row_btn.add_css_class("tupai-tray-row-active");
                }
                row_btn.set_child(Some(&row_box));
                let runtime = runtime.clone();
                let path = row.path.clone();
                let connect = !row.connected;
                row_btn.connect_clicked(move |_| {
                    runtime.set_bluetooth_device(&path, connect);
                });
                list.append(&row_btn);
            }
        }
    };

    let last_state = Rc::new(RefCell::new((
        quick.bt_powered(),
        quick.bt_devices(),
    )));
    {
        let state = last_state.borrow();
        render_rows(&state.1, state.0);
    }

    let sync_ui = {
        let header_icon = header_icon.clone();
        let status = status.clone();
        let switch = switch.clone();
        let render_rows = render_rows.clone();
        let last_state = last_state.clone();
        move |quick: &QuickState| {
            let available = quick.bt_available();
            let powered = quick.bt_powered();
            let devices = quick.bt_devices();

            syncing.set(true);
            switch.set_active(powered);
            syncing.set(false);
            switch.widget().set_sensitive(available);
            header_icon.set_icon_name(Some(if powered {
                "bluetooth-active-symbolic"
            } else {
                "bluetooth-disabled-symbolic"
            }));
            status.set_label(&bluetooth_status_summary(
                available,
                powered,
                &devices,
                crate::backends::bluetooth::available(),
            ));

            let mut state = last_state.borrow_mut();
            if state.0 != powered || state.1 != devices {
                state.0 = powered;
                state.1 = devices.clone();
                render_rows(&devices, powered);
            }
        }
    };
    sync_ui(&quick);
    {
        let weak = quick.downgrade();
        quick.connect_changed(move || {
            if let Some(quick) = weak.upgrade() {
                sync_ui(&quick);
            }
        });
    }

    let settings_btn = Button::with_label("Bluetooth Settings…");
    settings_btn.add_css_class("tupai-flat");
    settings_btn.set_halign(Align::Start);
    settings_btn.connect_clicked(move |_| on_open_settings(Some("bluetooth")));

    let refresh: Rc<dyn Fn()> = {
        let runtime = runtime.clone();
        Rc::new(move || runtime.refresh_bluetooth())
    };

    page.append(&header);
    page.append(&status);
    page.append(&list);
    page.append(&settings_btn);
    (page, refresh)
}

/// Device rows for the audio page: the host's sinks/sources, or the mock fixtures.
fn audio_rows(quick: &QuickState, outputs: bool) -> Vec<crate::quick_state::AudioDeviceRow> {
    let host = if outputs {
        quick.audio_outputs()
    } else {
        quick.audio_inputs()
    };
    if !host.is_empty() {
        return host;
    }
    if outputs {
        delima_system::audio::mock_sink_details()
            .into_iter()
            .map(|sink| crate::quick_state::AudioDeviceRow {
                id: sink.id,
                name: sink.name,
            })
            .collect()
    } else {
        delima_system::audio::mock_source_details()
            .into_iter()
            .filter(delima_system::audio::AudioSource::is_hardware)
            .map(|source| crate::quick_state::AudioDeviceRow {
                id: source.id,
                name: source.name,
            })
            .collect()
    }
}

/// The rows shown before a scan lands, or on a host without `nmcli`.
fn fallback_rows() -> Vec<WifiRow> {
    crate::backends::network::fallback_wifi_details()
        .iter()
        .map(WifiRow::from_detail)
        .collect()
}

// ---------------------------------------------------------------------------
// Audio Page
// ---------------------------------------------------------------------------

/// Native application mixer subscription with a timer only on Pulse fallback.
pub struct AudioPoll {
    timer: RefCell<Option<gtk::glib::SourceId>>,
    runtime: Rc<Runtime>,
}

impl AudioPoll {
    fn new(runtime: Rc<Runtime>) -> Rc<Self> {
        Rc::new(Self {
            timer: RefCell::new(None),
            runtime,
        })
    }

    pub fn start(self: &Rc<Self>) {
        if self.running() {
            return;
        }
        let weak = Rc::downgrade(self);
        self.runtime.watch_apps(move || {
            if let Some(poll) = weak.upgrade() {
                poll.start_fallback();
            }
        });
    }

    fn start_fallback(self: &Rc<Self>) {
        self.runtime.refresh_apps();
        let weak = Rc::downgrade(self);
        let id = gtk::glib::timeout_add_seconds_local(1, move || {
            let Some(poll) = weak.upgrade() else {
                return gtk::glib::ControlFlow::Break;
            };
            poll.runtime.refresh_apps();
            gtk::glib::ControlFlow::Continue
        });
        *self.timer.borrow_mut() = Some(id);
    }

    /// Disconnect when hidden.
    pub fn stop(&self) {
        self.runtime.stop_apps();
        if let Some(source) = self.timer.borrow_mut().take() {
            source.remove();
        }
    }

    fn running(&self) -> bool {
        self.runtime.watching_apps() || self.timer.borrow().is_some()
    }
}

impl Drop for AudioPoll {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Live row widgets of the per-application mixer.
///
/// One row per application, kept across host reads so a re-read updates the
/// existing slider instead of replacing it under an active drag.
type AppRows = Rc<RefCell<Vec<AppRow>>>;

/// One application's slider, mute button and labels.
struct AppRow {
    app_name: String,
    card: GtkBox,
    percent: Label,
    scale: Scale,
    mute_icon: Image,
    detail: Label,
    /// Set while a host read writes into the widgets, so the write-back
    /// handlers ignore the echo instead of sending it straight back.
    syncing: Rc<Cell<bool>>,
    /// Current mute state, owned by the row so the button stays a toggle
    /// without re-reading the model on every click.
    muted: Rc<Cell<bool>>,
    /// When the slider was last moved by a person.
    ///
    /// A one-second poll can land mid-drag with the host's pre-write level; for
    /// a short window after a real edit the row keeps the person's value instead
    /// of yanking the knob out from under the gesture.
    edited: Rc<Cell<Option<std::time::Instant>>>,
}

impl AppRow {
    /// Builds one row and its write-back handlers.
    ///
    /// The callbacks are supplied by the page, so the row itself stays free of
    /// the backend and is unit-testable with plain counters.
    fn new(
        row: &delima_system::audio::AppVolume,
        list: &GtkBox,
        on_volume: Rc<dyn Fn(&str, u8)>,
        on_mute: Rc<dyn Fn(&str, bool)>,
    ) -> Self {
        let card = GtkBox::new(Orientation::Vertical, 2);
        card.add_css_class("tupai-app-volume-row");

        let title_line = GtkBox::new(Orientation::Horizontal, 6);
        let name = label(&row.app_name, None);
        name.set_hexpand(true);
        name.set_ellipsize(gtk::pango::EllipsizeMode::End);
        title_line.append(&name);
        let percent = label("", Some("tupai-caption"));
        title_line.append(&percent);

        let mute = Button::new();
        mute.add_css_class("tupai-flat");
        let mute_icon = Image::from_icon_name("audio-volume-high-symbolic");
        mute.set_child(Some(&mute_icon));
        title_line.append(&mute);

        let scale = Scale::with_range(
            Orientation::Horizontal,
            0.0,
            f64::from(delima_system::audio::MAX_APP_PERCENT),
            1.0,
        );
        scale.set_hexpand(true);
        scale.set_draw_value(false);
        scale.update_property(&[gtk::accessible::Property::Label(&format!(
            "{} volume",
            row.app_name
        ))]);

        let detail = label("", Some("tupai-caption"));
        detail.set_ellipsize(gtk::pango::EllipsizeMode::End);

        card.append(&title_line);
        card.append(&scale);
        card.append(&detail);
        list.append(&card);

        let syncing = Rc::new(Cell::new(false));
        let muted = Rc::new(Cell::new(false));
        let edited = Rc::new(Cell::new(None::<std::time::Instant>));
        {
            let app_name = row.app_name.clone();
            let percent_label = percent.clone();
            let syncing = syncing.clone();
            let edited = edited.clone();
            scale.connect_value_changed(move |scale| {
                if syncing.get() {
                    return;
                }
                let level = scale.value().round().clamp(0.0, 100.0) as u8;
                percent_label.set_label(&format!("{level}%"));
                edited.set(Some(std::time::Instant::now()));
                on_volume(&app_name, level);
            });
        }
        {
            let app_name = row.app_name.clone();
            let syncing = syncing.clone();
            let muted = muted.clone();
            let mute_icon = mute_icon.clone();
            mute.connect_clicked(move |_| {
                if syncing.get() {
                    return;
                }
                let next = !muted.get();
                muted.set(next);
                apply_app_mute_visual(&mute_icon, &format!("Mute {app_name}"), next);
                on_mute(&app_name, next);
            });
        }

        let this = Self {
            app_name: row.app_name.clone(),
            card,
            percent,
            scale,
            mute_icon,
            detail,
            syncing,
            muted,
            edited,
        };
        this.update(row);
        this
    }

    /// Writes a host row into the widgets without echoing it back.
    fn update(&self, row: &delima_system::audio::AppVolume) {
        self.syncing.set(true);
        let recently_edited = self
            .edited
            .get()
            .is_some_and(|at| at.elapsed() < std::time::Duration::from_millis(600));
        // A native notification may be the final event. Only suppress stale
        // reads on the polling fallback, where another read is guaranteed.
        if !recently_edited || row.stream_ids.iter().any(|id| id.starts_with("pw:")) {
            self.percent.set_label(&format!("{}%", row.percent));
            if (self.scale.value() - f64::from(row.percent)).abs() >= 0.5 {
                self.scale.set_value(f64::from(row.percent));
            }
        }
        self.muted.set(row.muted);
        apply_app_mute_visual(
            &self.mute_icon,
            &format!("Mute {}", row.app_name),
            row.muted,
        );
        self.detail.set_label(&row.detail);
        self.detail.set_visible(!row.detail.is_empty());
        self.syncing.set(false);
    }
}

/// Updates a mute button's icon and accessible label for `muted`.
fn apply_app_mute_visual(icon: &Image, label: &str, muted: bool) {
    icon.set_icon_name(Some(if muted {
        "audio-volume-muted-symbolic"
    } else {
        "audio-volume-high-symbolic"
    }));
    if let Some(button) = icon.parent().and_then(|parent| parent.downcast::<Button>().ok()) {
        button.set_tooltip_text(Some(if muted {
            "Unmute this application"
        } else {
            "Mute this application"
        }));
        button.update_property(&[gtk::accessible::Property::Label(label)]);
    }
}

fn build_audio_page(
    quick: QuickState,
    runtime: Rc<Runtime>,
    on_open_settings: SettingsSlot,
    on_cue: CueSlot,
) -> (GtkBox, Rc<dyn Fn()>, Rc<AudioPoll>) {
    let page = GtkBox::new(Orientation::Vertical, 10);
    page.add_css_class("tupai-tray-page");
    page.set_size_request(320, -1);

    let header = GtkBox::new(Orientation::Horizontal, 8);
    let title = label("Audio", Some("tupai-card-title"));
    title.set_hexpand(true);
    let pct = label("", Some("tupai-caption"));
    pct.set_width_chars(10);
    pct.set_xalign(1.0);
    header.append(&title);
    header.append(&pct);

    let slider_row = GtkBox::new(Orientation::Horizontal, 8);
    slider_row.add_css_class("tupai-quick-section");
    let mute_icon = Image::from_icon_name(quick.volume_icon());
    let mute_btn = Button::new();
    mute_btn.add_css_class("tupai-flat");
    mute_btn.set_child(Some(&mute_icon));
    mute_btn.set_tooltip_text(Some("Mute output"));
    mute_btn.update_property(&[gtk::accessible::Property::Label("Mute output")]);

    let scale = Scale::with_range(Orientation::Horizontal, 0.0, 100.0, 1.0);
    scale.set_value(quick.volume());
    scale.set_hexpand(true);
    scale.set_draw_value(false);
    scale.set_valign(Align::Center);
    scale.update_property(&[gtk::accessible::Property::Label("Volume")]);

    slider_row.append(&mute_btn);
    slider_row.append(&scale);

    let devices = GtkBox::new(Orientation::Vertical, 4);
    devices.add_css_class("tupai-quick-section");

    // Applications: one row per playing application, relative to the
    // output level. Streams are read back from the host, so an external
    // mixer change or a restarted stream lands in the same list.
    let apps_section = GtkBox::new(Orientation::Vertical, 4);
    apps_section.add_css_class("tupai-quick-section");
    let apps_header = label("Applications", Some("tupai-caption"));
    apps_header.set_halign(Align::Start);
    apps_section.append(&apps_header);
    let apps_list = GtkBox::new(Orientation::Vertical, 2);
    apps_section.append(&apps_list);
    let apps_status = label("", Some("tupai-caption"));
    apps_section.append(&apps_status);

    let out_header = label("Output Device", Some("tupai-caption"));
    out_header.set_halign(Align::Start);
    devices.append(&out_header);
    if !crate::backends::audio::available() {
        devices.append(&label(
            "wpctl/pactl unavailable · showing sample devices",
            Some("tupai-caption"),
        ));
    }

    // Device rows are rebuilt from the model: a host probe can replace them at
    // any time, and a stale placeholder row would lie about the machine.
    let out_box = GtkBox::new(Orientation::Vertical, 4);
    let in_box = GtkBox::new(Orientation::Vertical, 4);
    devices.append(&out_box);
    let in_header = label("Input Device", Some("tupai-caption"));
    in_header.set_halign(Align::Start);
    in_header.set_margin_top(4);
    devices.append(&in_header);
    devices.append(&in_box);

    let render_outputs = {
        let out_box = out_box.clone();
        let quick = quick.clone();
        let runtime = runtime.clone();
        move |rows: &[crate::quick_state::AudioDeviceRow]| {
            while let Some(child) = out_box.first_child() {
                out_box.remove(&child);
            }
            let selected = quick.audio_output();
            for (idx, device) in rows.iter().enumerate() {
                let row = Button::new();
                row.add_css_class("tupai-tray-list-row");
                let inner = GtkBox::new(Orientation::Horizontal, 8);
                let check = Image::from_icon_name("object-select-symbolic");
                check.add_css_class("tupai-tray-check");
                check.set_visible(idx == selected);
                if idx == selected {
                    row.add_css_class("tupai-tray-row-active");
                }
                inner.append(&Image::from_icon_name("audio-speakers-symbolic"));
                let lbl = label(&device.name, None);
                lbl.set_hexpand(true);
                lbl.set_ellipsize(gtk::pango::EllipsizeMode::End);
                inner.append(&lbl);
                inner.append(&check);
                row.set_child(Some(&inner));

                let quick = quick.clone();
                let runtime = runtime.clone();
                let id = device.id.clone();
                row.connect_clicked(move |_| {
                    quick.set_audio_output(idx);
                    runtime.set_default_sink(&id);
                });
                out_box.append(&row);
            }
        }
    };
    let render_inputs = {
        let in_box = in_box.clone();
        let quick = quick.clone();
        let runtime = runtime.clone();
        move |rows: &[crate::quick_state::AudioDeviceRow]| {
            while let Some(child) = in_box.first_child() {
                in_box.remove(&child);
            }
            let selected = quick.audio_input();
            for (idx, device) in rows.iter().enumerate() {
                let row = Button::new();
                row.add_css_class("tupai-tray-list-row");
                let inner = GtkBox::new(Orientation::Horizontal, 8);
                let check = Image::from_icon_name("object-select-symbolic");
                check.add_css_class("tupai-tray-check");
                check.set_visible(idx == selected);
                if idx == selected {
                    row.add_css_class("tupai-tray-row-active");
                }
                inner.append(&Image::from_icon_name("audio-input-microphone-symbolic"));
                let lbl = label(&device.name, None);
                lbl.set_hexpand(true);
                lbl.set_ellipsize(gtk::pango::EllipsizeMode::End);
                inner.append(&lbl);
                inner.append(&check);
                row.set_child(Some(&inner));
                let quick = quick.clone();
                let runtime = runtime.clone();
                let id = device.id.clone();
                row.connect_clicked(move |_| {
                    quick.set_audio_input(idx);
                    runtime.set_default_source(&id);
                });
                in_box.append(&row);
            }
        }
    };

    // Seed with the host's devices, or the placeholder list on a mocked host.
    let outputs = audio_rows(&quick, true);
    let inputs = audio_rows(&quick, false);
    render_outputs(&outputs);
    render_inputs(&inputs);

    // One row per application: a slider and a mute button scoped to that app's
    // streams, never to the master sink.
    //
    // Rows are reconciled by application name instead of rebuilt: the host
    // re-reads after every write, and replacing the slider under a drag would
    // cancel it and strand the percentage mid-gesture.
    let app_rows: AppRows = Rc::new(RefCell::new(Vec::new()));
    let apps_placeholder = label(
        if runtime.watching_apps()
            || crate::backends::audio::app_streams_available()
            || crate::backends::mock_backends()
        {
            "No application is playing."
        } else {
            "Waiting for audio streams…"
        },
        Some("tupai-caption"),
    );
    apps_list.append(&apps_placeholder);
    let render_apps = {
        let apps_list = apps_list.clone();
        let apps_status = apps_status.clone();
        let apps_placeholder = apps_placeholder.clone();
        let app_rows = app_rows.clone();
        let on_volume = {
            let runtime = runtime.clone();
            Rc::new(move |app_name: &str, level: u8| {
                runtime.set_app_volume(app_name, level);
            }) as Rc<dyn Fn(&str, u8)>
        };
        let on_mute = {
            let runtime = runtime.clone();
            Rc::new(move |app_name: &str, muted: bool| {
                runtime.set_app_mute(app_name, muted);
            }) as Rc<dyn Fn(&str, bool)>
        };
        move |rows: &[delima_system::audio::AppVolume]| {
            let mut widgets = app_rows.borrow_mut();
            // Drop rows whose application stopped producing audio.
            widgets.retain(|widget| {
                if rows
                    .iter()
                    .any(|row| row.app_name.eq_ignore_ascii_case(&widget.app_name))
                {
                    return true;
                }
                apps_list.remove(&widget.card);
                false
            });
            apps_status.set_label(if rows.is_empty() {
                ""
            } else {
                "100% follows the output volume."
            });
            apps_placeholder.set_visible(rows.is_empty());
            for row in rows {
                if let Some(widget) = widgets
                    .iter_mut()
                    .find(|widget| widget.app_name.eq_ignore_ascii_case(&row.app_name))
                {
                    widget.update(row);
                    continue;
                }
                widgets.push(AppRow::new(
                    row,
                    &apps_list,
                    on_volume.clone(),
                    on_mute.clone(),
                ));
            }
            // Keep the visual order equal to the host's report order.
            let mut previous: Option<gtk::Widget> = None;
            for widget in widgets.iter() {
                apps_list.reorder_child_after(&widget.card, previous.as_ref());
                previous = Some(widget.card.clone().upcast());
            }
        }
    };

    let last_apps = Rc::new(RefCell::new(Vec::new()));
    {
        let applied: Rc<RefCell<Vec<delima_system::audio::AppVolume>>> = last_apps.clone();
        let render_apps = render_apps.clone();
        let app_rows = crate::backends::audio::app_rows(&quick);
        *applied.borrow_mut() = app_rows.clone();
        render_apps(&app_rows);
    }

    let syncing = Rc::new(Cell::new(false));
    {
        let quick = quick.clone();
        let runtime = runtime.clone();
        let on_cue = on_cue.clone();
        mute_btn.connect_clicked(move |_| {
            // Send the state the person asked for, not a "toggle" the host
            // could invert against a stale read. Volume is left untouched.
            let muted = !quick.is_muted();
            quick.set_muted(muted);
            runtime.set_mute(muted);
            on_cue(SoundEvent::AudioVolumeChange);
        });
    }
    {
        let quick = quick.clone();
        let syncing = syncing.clone();
        let runtime = runtime.clone();
        let on_cue = on_cue.clone();
        scale.connect_value_changed(move |s| {
            if !syncing.get() && quick.set_volume(s.value()) {
                runtime.set_volume(quick.volume_percent());
                on_cue(SoundEvent::AudioVolumeChange);
            }
        });
    }

    let last_outputs = Rc::new(RefCell::new(outputs));
    let last_inputs = Rc::new(RefCell::new(inputs));
    let sync_ui = {
        let pct = pct.clone();
        let mute_icon = mute_icon.clone();
        let mute_btn = mute_btn.clone();
        let scale = scale.clone();
        let render_outputs = render_outputs.clone();
        let render_inputs = render_inputs.clone();
        let render_apps = render_apps.clone();
        let last_outputs = last_outputs.clone();
        let last_inputs = last_inputs.clone();
        let last_apps = last_apps.clone();
        move |quick: &QuickState| {
            syncing.set(true);
            let muted = quick.is_muted();
            if muted {
                pct.set_label(&format!("Muted {}%", quick.volume_percent()));
                mute_btn.add_css_class("tupai-audio-mute-active");
                mute_btn.set_tooltip_text(Some("Unmute output"));
                mute_btn.update_property(&[gtk::accessible::Property::Label("Unmute output")]);
            } else {
                pct.set_label(&format!("{}%", quick.volume_percent()));
                mute_btn.remove_css_class("tupai-audio-mute-active");
                mute_btn.set_tooltip_text(Some("Mute output"));
                mute_btn.update_property(&[gtk::accessible::Property::Label("Mute output")]);
            }
            mute_icon.set_icon_name(Some(quick.volume_icon()));
            if (scale.value() - quick.volume()).abs() >= 0.5 {
                scale.set_value(quick.volume());
            }
            // Selection can move without the device set changing (a click in
            // another surface), so re-render whenever either differs.
            let outputs = audio_rows(quick, true);
            let inputs = audio_rows(quick, false);
            if *last_outputs.borrow() != outputs {
                *last_outputs.borrow_mut() = outputs.clone();
                render_outputs(&outputs);
            }
            if *last_inputs.borrow() != inputs {
                *last_inputs.borrow_mut() = inputs.clone();
                render_inputs(&inputs);
            }
            // Application rows are compared by value, so a host read that only
            // repeats the current playback never tears down the sliders under
            // a drag. A mocked run keeps the sample rows; a live host with no
            // playback streams clears them.
            let apps = crate::backends::audio::app_rows(quick);
            if *last_apps.borrow() != apps {
                *last_apps.borrow_mut() = apps.clone();
                render_apps(&apps);
            }
            syncing.set(false);
        }
    };
    sync_ui(&quick);
    {
        let weak = quick.downgrade();
        quick.connect_changed(move || {
            if let Some(quick) = weak.upgrade() {
                sync_ui(&quick);
            }
        });
    }

    let settings_btn = Button::with_label("Audio Settings");
    settings_btn.add_css_class("tupai-flat");
    settings_btn.set_halign(Align::Start);
    settings_btn.connect_clicked(move |_| on_open_settings(Some("audio")));

    page.append(&header);
    page.append(&slider_row);
    page.append(&apps_section);
    page.append(&devices);
    page.append(&settings_btn);
    let poll = AudioPoll::new(runtime.clone());
    let refresh: Rc<dyn Fn()> = {
        let runtime = runtime.clone();
        Rc::new(move || runtime.refresh_audio())
    };
    (page, refresh, poll)
}

// ---------------------------------------------------------------------------
// Power Page
// ---------------------------------------------------------------------------

fn build_power_page(quick: QuickState, runtime: Rc<Runtime>) -> (GtkBox, Rc<dyn Fn()>) {
    let page = GtkBox::new(Orientation::Vertical, 10);
    page.add_css_class("tupai-tray-page");
    page.set_valign(Align::Start);
    page.set_vexpand(false);
    page.set_size_request(300, -1);

    let header = GtkBox::new(Orientation::Horizontal, 8);
    let header_icon = Image::from_icon_name(quick.power_mode().icon_name());
    let title = label("Power", Some("tupai-card-title"));
    title.set_hexpand(true);
    let ac_caption = label("AC Power", Some("tupai-caption"));
    header.append(&header_icon);
    header.append(&title);
    header.append(&ac_caption);

    // Battery card (shown ONLY on hardware with an actual system battery).
    let battery_box = GtkBox::new(Orientation::Vertical, 6);
    battery_box.add_css_class("tupai-quick-section");
    let battery_row = GtkBox::new(Orientation::Horizontal, 8);
    let battery_icon = Image::from_icon_name("battery-good-symbolic");
    let battery_status = label("", None);
    battery_status.set_hexpand(true);
    let battery_pct = label("", Some("tupai-card-title"));
    battery_row.append(&battery_icon);
    battery_row.append(&battery_status);
    battery_row.append(&battery_pct);
    let battery_bar = ProgressBar::new();
    battery_bar.add_css_class("tupai-osd-bar");
    let battery_limit = label("", Some("tupai-caption"));
    battery_box.append(&battery_row);
    battery_box.append(&battery_bar);
    battery_box.append(&battery_limit);

    // Power Mode selector (Power Saver / Balanced / Performance).
    let mode_label = label("Power Mode", Some("tupai-caption"));
    let modes_box = GtkBox::new(Orientation::Horizontal, 4);
    modes_box.add_css_class("tupai-segmented");
    modes_box.set_homogeneous(true);

    let mut mode_buttons: Vec<(PowerMode, Button)> = Vec::new();
    for mode in PowerMode::ALL {
        let btn = Button::with_label(mode.label());
        btn.add_css_class("tupai-segment");
        let quick = quick.clone();
        let runtime = runtime.clone();
        btn.connect_clicked(move |_| {
            quick.set_power_mode(mode);
            runtime.set_power_mode(mode);
        });
        modes_box.append(&btn);
        mode_buttons.push((mode, btn));
    }

    // A daemon that is absent (or a mocked run) keeps the selection UI-only, so
    // say so instead of implying the machine changed.
    let capability = label("", Some("tupai-caption"));
    capability.set_halign(Align::Start);
    if !crate::backends::power::available() {
        capability.set_label("Power profiles are a UI-only preference on this machine.");
    } else {
        let buttons = mode_buttons.clone();
        runtime.probe_profiles(move |offered| {
            for (mode, btn) in &buttons {
                let name = crate::backends::power::profile_for_mode(*mode);
                btn.set_sensitive(offered.iter().any(|profile| profile == name));
            }
        });
    }

    let sync_modes = {
        let header_icon = header_icon;
        let mode_buttons = mode_buttons;
        move |quick: &QuickState| {
            let current = quick.power_mode();
            header_icon.set_icon_name(Some(current.icon_name()));
            for (mode, btn) in &mode_buttons {
                if *mode == current {
                    btn.add_css_class("tupai-segment-active");
                } else {
                    btn.remove_css_class("tupai-segment-active");
                }
            }
        }
    };
    sync_modes(&quick);
    {
        let weak = quick.downgrade();
        quick.connect_changed(move || {
            if let Some(quick) = weak.upgrade() {
                sync_modes(&quick);
            }
        });
    }

    let refresh_battery: Rc<dyn Fn()> = {
        let ac_caption = ac_caption.clone();
        let battery_box = battery_box.clone();
        let battery_icon = battery_icon.clone();
        let battery_status = battery_status.clone();
        let battery_pct = battery_pct.clone();
        let battery_bar = battery_bar.clone();
        let battery_limit = battery_limit.clone();
        Rc::new(move || {
            if let Some(info) = detect_sysfs_battery(Path::new("/sys/class/power_supply")) {
                ac_caption.set_visible(false);
                battery_box.set_visible(true);
                battery_icon.set_icon_name(Some(battery_icon_name(info.capacity, &info.status)));
                battery_status.set_label(&info.status);
                battery_pct.set_label(&format!("{}%", info.capacity));
                battery_bar.set_fraction(f64::from(info.capacity) / 100.0);
                if let Some(limit) = info.charge_limit {
                    battery_limit.set_visible(true);
                    battery_limit.set_label(&format!("Charge threshold: {limit}%"));
                } else {
                    battery_limit.set_visible(false);
                }
            } else {
                ac_caption.set_visible(true);
                battery_box.set_visible(false);
            }
        })
    };
    refresh_battery();

    page.append(&header);
    page.append(&battery_box);
    page.append(&mode_label);
    page.append(&modes_box);
    page.append(&capability);
    (page, refresh_battery)
}

// ---------------------------------------------------------------------------
// Clipboard History Page
// ---------------------------------------------------------------------------

/// Shared width for Wi-Fi and clipboard pickers.
const PICKER_WIDTH: i32 = 360;
/// Both pickers scroll internally while the header stays visible.
const PICKER_HEIGHT: i32 = 420;

/// Which durable/session list a row belongs to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ClipboardMode {
    History,
    Saved,
}

impl ClipboardMode {
    fn page_name(self) -> &'static str {
        match self {
            Self::History => "history",
            Self::Saved => "saved",
        }
    }
}

/// One live clipboard row, keyed by the entry's stable id.
struct ClipboardRow {
    id: u64,
    row: gtk::ListBoxRow,
    preview: gtk::Label,
    meta: gtk::Label,
    save: Button,
}

/// One fixed-height list inside the clipboard picker.
struct ClipboardList {
    mode: ClipboardMode,
    store: Rc<RefCell<ClipboardStore>>,
    list: gtk::ListBox,
    empty: gtk::Label,
    on_copy: Rc<dyn Fn(&str)>,
    on_change: RefCell<Option<Rc<dyn Fn()>>>,
    rows: RefCell<HashMap<u64, ClipboardRow>>,
}

/// Stateful controller for the fixed-size History/Saved clipboard panel.
///
/// Rows are reconciled by stable entry id and removed immediately, so the
/// viewport, header and tabs never move when an entry is added or deleted.
struct ClipboardPage {
    store: Rc<RefCell<ClipboardStore>>,
    stack: Stack,
    clear: Button,
    history: Rc<ClipboardList>,
    saved: Rc<ClipboardList>,
}

/// Builds the two-tab clipboard picker and its refresh/focus handle.
fn build_clipboard_page(
    store: Rc<RefCell<ClipboardStore>>,
    on_copy: impl Fn(&str) + 'static,
) -> (GtkBox, Rc<dyn Fn()>, Rc<ClipboardPage>) {
    let page_widget = GtkBox::new(Orientation::Vertical, 8);
    page_widget.add_css_class("tupai-tray-page");
    page_widget.set_size_request(PICKER_WIDTH, PICKER_HEIGHT);

    let header = GtkBox::new(Orientation::Horizontal, 8);
    header.append(&Image::from_icon_name("edit-paste-symbolic"));
    let title = label("Clipboard", Some("tupai-card-title"));
    title.set_hexpand(true);
    let clear = Button::with_label("Clear");
    clear.add_css_class("tupai-flat");
    clear.set_tooltip_text(Some("Clear unsaved history"));
    header.append(&title);
    header.append(&clear);

    let copy_callback: Rc<dyn Fn(&str)> = Rc::new(on_copy);
    let (history_widget, history) = build_clipboard_list(
        ClipboardMode::History,
        store.clone(),
        Rc::clone(&copy_callback),
    );
    let (saved_widget, saved) = build_clipboard_list(
        ClipboardMode::Saved,
        store.clone(),
        copy_callback,
    );

    let stack = Stack::new();
    stack.set_transition_type(StackTransitionType::None);
    stack.set_hhomogeneous(true);
    stack.set_vhomogeneous(true);
    stack.set_vexpand(true);
    stack.add_titled(&history_widget, Some(ClipboardMode::History.page_name()), "History");
    stack.add_titled(&saved_widget, Some(ClipboardMode::Saved.page_name()), "Saved");

    let switcher = gtk::StackSwitcher::new();
    switcher.set_stack(Some(&stack));
    switcher.set_halign(Align::Start);
    switcher.add_css_class("tupai-clipboard-tabs");

    page_widget.append(&header);
    page_widget.append(&switcher);
    page_widget.append(&stack);

    let page = Rc::new(ClipboardPage {
        store: store.clone(),
        stack: stack.clone(),
        clear: clear.clone(),
        history: Rc::clone(&history),
        saved: Rc::clone(&saved),
    });

    let refresh: Rc<dyn Fn()> = {
        let page = Rc::downgrade(&page);
        Rc::new(move || {
            if let Some(page) = page.upgrade() {
                page.refresh();
            }
        })
    };
    *history.on_change.borrow_mut() = Some(refresh.clone());
    *saved.on_change.borrow_mut() = Some(refresh.clone());

    {
        let page = Rc::downgrade(&page);
        clear.connect_clicked(move |_| {
            let Some(page) = page.upgrade() else {
                return;
            };
            page.store.borrow_mut().clear_unpinned();
            page.refresh();
        });
    }
    {
        let page = Rc::downgrade(&page);
        stack.connect_visible_child_name_notify(move |_| {
            if let Some(page) = page.upgrade() {
                page.sync_tab_chrome();
                page.focus();
            }
        });
    }

    page.refresh();
    (page_widget, refresh, page)
}

fn build_clipboard_list(
    mode: ClipboardMode,
    store: Rc<RefCell<ClipboardStore>>,
    on_copy: Rc<dyn Fn(&str)>,
) -> (GtkBox, Rc<ClipboardList>) {
    let list = gtk::ListBox::new();
    list.add_css_class("tupai-clipboard-list");
    list.set_selection_mode(gtk::SelectionMode::Single);
    list.set_activate_on_single_click(false);
    list.set_vexpand(true);

    let empty = label(
        if mode == ClipboardMode::History {
            "Nothing copied this session"
        } else {
            "No saved snippets yet"
        },
        Some("tupai-caption"),
    );
    empty.add_css_class("tupai-clipboard-empty");
    empty.set_halign(Align::Center);
    empty.set_valign(Align::Center);
    empty.set_can_target(false);

    let scroller = gtk::ScrolledWindow::new();
    scroller.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Automatic);
    scroller.set_vexpand(true);
    scroller.set_propagate_natural_height(false);
    scroller.set_propagate_natural_width(false);
    scroller.set_child(Some(&list));

    let overlay = gtk::Overlay::new();
    overlay.set_child(Some(&scroller));
    overlay.add_overlay(&empty);

    let root = GtkBox::new(Orientation::Vertical, 0);
    root.set_vexpand(true);
    root.append(&overlay);

    let list_state = Rc::new(ClipboardList {
        mode,
        store,
        list: list.clone(),
        empty,
        on_copy,
        on_change: RefCell::new(None),
        rows: RefCell::new(HashMap::new()),
    });

    {
        let weak = Rc::downgrade(&list_state);
        list.connect_row_activated(move |_, row| {
            let Some(state) = weak.upgrade() else {
                return;
            };
            let Some(id) = state.row_id_for_row(row) else {
                return;
            };
            if let Some(text) = state.text_for(id) {
                (state.on_copy)(&text);
            }
        });
    }

    (root, list_state)
}

impl ClipboardPage {
    fn refresh(self: &Rc<Self>) {
        self.history.refresh();
        self.saved.refresh();
        self.sync_tab_chrome();
    }

    fn sync_tab_chrome(&self) {
        match self.active_mode() {
            ClipboardMode::History => {
                self.clear.set_opacity(1.0);
                self.clear.set_can_target(true);
                self.clear.set_sensitive(self.store.borrow().unpinned_len() > 0);
            }
            ClipboardMode::Saved => {
                // Keep the header's geometry; Saved has no Clear action.
                self.clear.set_opacity(0.0);
                self.clear.set_can_target(false);
                self.clear.set_sensitive(false);
            }
        }
    }

    fn active_mode(&self) -> ClipboardMode {
        match self.stack.visible_child_name().as_deref() {
            Some("saved") => ClipboardMode::Saved,
            _ => ClipboardMode::History,
        }
    }

    fn active_list(&self) -> &Rc<ClipboardList> {
        match self.active_mode() {
            ClipboardMode::History => &self.history,
            ClipboardMode::Saved => &self.saved,
        }
    }

    fn focus(&self) {
        self.active_list().focus();
    }
}

impl ClipboardList {
    fn entries(&self) -> Vec<clipboard::ClipboardEntry> {
        let store = self.store.borrow();
        match self.mode {
            ClipboardMode::History => store.entries().to_vec(),
            ClipboardMode::Saved => store.saved().to_vec(),
        }
    }

    fn changed(&self) {
        if let Some(refresh) = self.on_change.borrow().as_ref() {
            refresh();
        }
    }

    fn text_for(&self, id: u64) -> Option<String> {
        self.entries()
            .into_iter()
            .find(|entry| entry.id == id)
            .map(|entry| entry.text)
    }

    fn focus(&self) {
        self.list.grab_focus();
        if self.list.selected_row().is_none()
            && let Some(first) = self.list.row_at_index(0)
        {
            self.list.select_row(Some(&first));
        }
    }

    /// Reconciles the visible rows with this list's model by stable entry id.
    fn refresh(self: &Rc<Self>) {
        let entries = self.entries();
        let entry_ids: Vec<u64> = entries.iter().map(|entry| entry.id).collect();

        let focus_widget = self
            .list
            .root()
            .and_then(|root| root.downcast::<gtk::Window>().ok())
            .and_then(|window| gtk::prelude::GtkWindowExt::focus(&window));
        let focus_inside = focus_widget
            .as_ref()
            .is_some_and(|widget| widget_is_within(widget, self.list.upcast_ref()));
        let focused_id = focus_widget
            .as_ref()
            .and_then(|widget| self.row_id_containing(widget));
        let selected_id = self
            .list
            .selected_row()
            .and_then(|row| self.row_id_for_row(&row));
        let old_order = self.visual_ids();
        let selected_index = selected_id
            .and_then(|id| old_order.iter().position(|candidate| *candidate == id));

        for entry in &entries {
            let existing = self.rows.borrow().get(&entry.id).is_some();
            if existing {
                if let Some(row) = self.rows.borrow().get(&entry.id) {
                    Self::apply_entry(row, entry, self.mode);
                }
            } else {
                let row = self.build_row(entry);
                self.rows.borrow_mut().insert(entry.id, row);
            }
        }

        // Deleting is immediate: no revealer and no delayed removal pass.
        let stale_ids: Vec<u64> = self
            .rows
            .borrow()
            .keys()
            .copied()
            .filter(|id| !entry_ids.contains(id))
            .collect();
        for id in stale_ids {
            self.remove_row_now(id);
        }

        for (index, id) in entry_ids.iter().enumerate() {
            let Some(row) = self.rows.borrow().get(id).map(|row| row.row.clone()) else {
                continue;
            };
            if row.parent().is_some() {
                if row.index() != index as i32 {
                    self.list.remove(&row);
                    self.list.insert(&row, index as i32);
                }
            } else {
                self.list.insert(&row, index as i32);
            }
        }

        let empty_visible = entries.is_empty();
        if self.empty.is_visible() != empty_visible {
            self.empty.set_visible(empty_visible);
        }

        let target_selected = selected_id
            .filter(|id| entry_ids.contains(id))
            .or_else(|| {
                if entry_ids.is_empty() {
                    None
                } else {
                    Some(entry_ids[selected_index.unwrap_or(0).min(entry_ids.len() - 1)])
                }
            })
            .or_else(|| {
                if selected_id.is_none() && focus_inside {
                    entry_ids.first().copied()
                } else {
                    None
                }
            });
        match target_selected.and_then(|id| self.rows.borrow().get(&id).map(|row| row.row.clone())) {
            Some(row) => {
                if self.list.selected_row().as_ref() != Some(&row) {
                    self.list.select_row(Some(&row));
                }
            }
            None if entry_ids.is_empty() => {
                if self.list.selected_row().is_some() {
                    self.list.select_row(None::<&gtk::ListBoxRow>);
                }
            }
            None => {}
        }

        if focus_inside && focused_id.is_some_and(|id| !entry_ids.contains(&id)) {
            self.focus();
        }
    }

    fn build_row(self: &Rc<Self>, entry: &clipboard::ClipboardEntry) -> ClipboardRow {
        let row = gtk::ListBoxRow::new();
        row.add_css_class("tupai-clipboard-row");
        let content = GtkBox::new(Orientation::Horizontal, 8);
        content.set_margin_top(2);
        content.set_margin_bottom(2);

        let labels = GtkBox::new(Orientation::Vertical, 2);
        labels.set_hexpand(true);
        let preview_label = label(&clipboard::preview(&entry.text), None);
        preview_label.add_css_class("tupai-clipboard-preview");
        preview_label.set_ellipsize(gtk::pango::EllipsizeMode::End);
        let meta = label(&clipboard_meta(&entry.text), Some("tupai-caption"));
        labels.append(&preview_label);
        labels.append(&meta);

        let save = icon_button(
            if entry.pinned {
                "starred-symbolic"
            } else {
                "non-starred-symbolic"
            },
            match self.mode {
                ClipboardMode::History if entry.pinned => "Remove from Saved",
                ClipboardMode::History => "Save",
                ClipboardMode::Saved => "Remove from Saved",
            },
        );
        save.add_css_class("tupai-flat");
        if entry.pinned {
            save.add_css_class("tupai-clipboard-pinned");
        }
        {
            let weak = Rc::downgrade(self);
            let id = entry.id;
            save.connect_clicked(move |_| {
                let Some(state) = weak.upgrade() else {
                    return;
                };
                match state.mode {
                    ClipboardMode::History => state.store.borrow_mut().toggle_pin(id),
                    ClipboardMode::Saved => {
                        state.store.borrow_mut().remove_saved(id);
                    }
                }
                state.changed();
            });
        }

        let delete = icon_button("user-trash-symbolic", "Delete");
        delete.add_css_class("tupai-flat");
        {
            let weak = Rc::downgrade(self);
            let id = entry.id;
            delete.connect_clicked(move |_| {
                let Some(state) = weak.upgrade() else {
                    return;
                };
                match state.mode {
                    ClipboardMode::History => {
                        state.store.borrow_mut().remove(id);
                    }
                    ClipboardMode::Saved => {
                        state.store.borrow_mut().remove_saved(id);
                    }
                }
                state.changed();
            });
        }

        // A single click on the text area copies this entry, looked up by
        // stable id so reordered rows can never send another entry's text.
        {
            let weak = Rc::downgrade(self);
            let id = entry.id;
            let click = gtk::GestureClick::new();
            click.set_button(gtk::gdk::BUTTON_PRIMARY);
            click.set_propagation_phase(gtk::PropagationPhase::Bubble);
            let labels_weak = labels.downgrade();
            click.connect_released(move |_, _, _, _| {
                if labels_weak.upgrade().is_none() {
                    return;
                }
                let Some(state) = weak.upgrade() else {
                    return;
                };
                if let Some(text) = state.text_for(id) {
                    (state.on_copy)(&text);
                }
            });
            labels.add_controller(click);
        }

        content.append(&labels);
        content.append(&save);
        content.append(&delete);
        row.set_child(Some(&content));

        ClipboardRow {
            id: entry.id,
            row,
            preview: preview_label,
            meta,
            save,
        }
    }

    fn apply_entry(row: &ClipboardRow, entry: &clipboard::ClipboardEntry, mode: ClipboardMode) {
        let preview = clipboard::preview(&entry.text);
        if row.preview.text() != preview {
            row.preview.set_text(&preview);
        }
        let meta = clipboard_meta(&entry.text);
        if row.meta.text() != meta {
            row.meta.set_text(&meta);
        }
        let saved = mode == ClipboardMode::Saved || entry.pinned;
        let icon = if saved {
            "starred-symbolic"
        } else {
            "non-starred-symbolic"
        };
        if row.save.icon_name().as_deref() != Some(icon) {
            row.save.set_icon_name(icon);
        }
        let tooltip = match mode {
            ClipboardMode::History if saved => "Remove from Saved",
            ClipboardMode::History => "Save",
            ClipboardMode::Saved => "Remove from Saved",
        };
        if row.save.tooltip_text().as_deref() != Some(tooltip) {
            row.save.set_tooltip_text(Some(tooltip));
            row.save
                .update_property(&[gtk::accessible::Property::Label(tooltip)]);
        }
        if saved != row.save.has_css_class("tupai-clipboard-pinned") {
            if saved {
                row.save.add_css_class("tupai-clipboard-pinned");
            } else {
                row.save.remove_css_class("tupai-clipboard-pinned");
            }
        }
    }

    fn visual_ids(&self) -> Vec<u64> {
        let rows = self.rows.borrow();
        let mut ids = Vec::new();
        let mut index = 0;
        while let Some(widget) = self.list.row_at_index(index) {
            if let Some(row) = rows
                .values()
                .find(|row| row.row.as_ptr() == widget.as_ptr())
            {
                ids.push(row.id);
            }
            index += 1;
        }
        ids
    }

    fn row_id_for_row(&self, target: &gtk::ListBoxRow) -> Option<u64> {
        self.rows
            .borrow()
            .values()
            .find(|row| row.row.as_ptr() == target.as_ptr())
            .map(|row| row.id)
    }

    fn row_id_containing(&self, widget: &gtk::Widget) -> Option<u64> {
        let rows = self.rows.borrow();
        let mut current = Some(widget.clone());
        while let Some(widget) = current {
            if let Some(row) = rows.values().find(|row| {
                row.row.clone().upcast::<gtk::Widget>().as_ptr() == widget.as_ptr()
            }) {
                return Some(row.id);
            }
            current = widget.parent();
        }
        None
    }

    fn remove_row_now(&self, id: u64) {
        let removed = self.rows.borrow_mut().remove(&id);
        if let Some(row) = removed
            && row.row.parent().is_some()
        {
            self.list.remove(&row.row);
        }
    }
}

fn clipboard_meta(text: &str) -> String {
    format!(
        "{} {} · {} chars",
        text.lines().count().max(1),
        if text.lines().count() == 1 {
            "line"
        } else {
            "lines"
        },
        text.chars().count()
    )
}

fn widget_is_within(widget: &gtk::Widget, ancestor: &gtk::Widget) -> bool {
    let mut current = Some(widget.clone());
    while let Some(widget) = current {
        if widget.as_ptr() == ancestor.as_ptr() {
            return true;
        }
        current = widget.parent();
    }
    false
}

// ---------------------------------------------------------------------------
// Pure Helpers (Calendar math & sysfs battery detection)
// ---------------------------------------------------------------------------

fn month_name(month: i32) -> &'static str {
    match month {
        1 => "January",
        2 => "February",
        3 => "March",
        4 => "April",
        5 => "May",
        6 => "June",
        7 => "July",
        8 => "August",
        9 => "September",
        10 => "October",
        11 => "November",
        12 => "December",
        _ => "",
    }
}

/// Leap year in the Gregorian calendar.
#[must_use]
pub fn is_leap_year(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

/// Number of days in `month` (`1..=12`) for `year`.
#[must_use]
pub fn days_in_month(year: i32, month: i32) -> i32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 30,
    }
}

/// Weekday index (`0 = Monday .. 6 = Sunday`) of the 1st of `(year, month)`.
#[must_use]
pub fn first_weekday_mon0(year: i32, month: i32) -> i32 {
    // Sakamoto's algorithm yields 0 = Sunday .. 6 = Saturday.
    const OFFSETS: [i32; 12] = [0, 3, 2, 5, 0, 3, 5, 1, 4, 6, 2, 4];
    let mut y = year;
    if month < 3 {
        y -= 1;
    }
    let m = month.clamp(1, 12) as usize - 1;
    let sun0 = (y + y / 4 - y / 100 + y / 400 + OFFSETS[m] + 1).rem_euclid(7);
    (sun0 + 6).rem_euclid(7)
}

/// Shifts `(year, month)` by `delta` months (`+1` / `-1`).
#[must_use]
pub fn shift_month(year: i32, month: i32, delta: i32) -> (i32, i32) {
    let total = year * 12 + (month - 1) + delta;
    let next_year = total.div_euclid(12);
    let next_month = total.rem_euclid(12) + 1;
    (next_year, next_month)
}

fn battery_icon_name(capacity: u8, status: &str) -> &'static str {
    if status.eq_ignore_ascii_case("Charging") {
        return "battery-good-charging-symbolic";
    }
    match capacity {
        0..=15 => "battery-caution-symbolic",
        16..=40 => "battery-low-symbolic",
        41..=80 => "battery-good-symbolic",
        _ => "battery-full-symbolic",
    }
}

/// Detects a system battery from `/sys/class/power_supply` (or a test fixture).
///
/// Returns `None` on AC-only desktop PCs (no fake battery UI).
#[must_use]
pub fn detect_sysfs_battery(power_supply_dir: &Path) -> Option<BatteryInfo> {
    let entries = std::fs::read_dir(power_supply_dir).ok()?;
    let mut paths: Vec<_> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .collect();
    paths.sort();

    for path in paths {
        let Ok(kind) = std::fs::read_to_string(path.join("type")) else {
            continue;
        };
        if kind.trim() != "Battery" {
            continue;
        }
        // Skip peripheral device batteries (mice, keyboards, controllers).
        if let Ok(scope) = std::fs::read_to_string(path.join("scope"))
            && scope.trim().eq_ignore_ascii_case("Device")
        {
            continue;
        }
        let Ok(cap_text) = std::fs::read_to_string(path.join("capacity")) else {
            continue;
        };
        let Ok(capacity) = cap_text.trim().parse::<u8>() else {
            continue;
        };
        let status = std::fs::read_to_string(path.join("status"))
            .map(|text| text.trim().to_string())
            .unwrap_or_else(|_| "Unknown".to_string());
        let charge_limit = std::fs::read_to_string(path.join("charge_control_end_threshold"))
            .ok()
            .and_then(|text| text.trim().parse::<u8>().ok())
            .map(|pct| pct.min(100));
        return Some(BatteryInfo {
            capacity: capacity.min(100),
            status,
            charge_limit,
        });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The one-second source exists only between `start` and `stop`.
    ///
    /// A Calendar page that keeps ticking while hidden would wake the process
    /// every second for a label nobody can see.
    #[gtk::test]
    fn calendar_clock_timer_runs_only_while_started() {
        let _gtk = crate::gtk_test_lock::lock();
        let time = Label::new(None);
        let date = Label::new(None);
        let clock = CalendarClock::new(time.clone(), date.clone());

        // Constructing paints the labels (12h by default) but starts no timer.
        assert!(!clock.running());
        let expected = clock_lines_for(&gtk::glib::DateTime::now_local().unwrap(), false);
        assert_eq!(time.label().as_str(), expected.0);
        assert_eq!(date.label().as_str(), expected.1);
        assert_eq!(time.label().as_str().matches(':').count(), 2);

        // Switching to 24h updates the label immediately without waiting a tick.
        clock.set_24h(true);
        let expected_24 = clock_lines_for(&gtk::glib::DateTime::now_local().unwrap(), true);
        assert_eq!(time.label().as_str(), expected_24.0);

        clock.start();
        assert!(clock.running());
        // Idempotent: a repeated page switch adds no second source.
        clock.start();
        assert!(clock.running());

        clock.stop();
        assert!(!clock.running());
        // Stopping twice is a no-op, not a double `SourceId::remove`.
        clock.stop();
        assert!(!clock.running());
    }

    /// The one-second poll exists only between start and stop.
    ///
    /// An Audio page left polling while hidden would spawn `pactl` every second
    /// for a popover nobody can see.
    #[gtk::test]
    fn the_audio_poll_runs_only_while_the_page_is_up() {
        let _gtk = crate::gtk_test_lock::lock();
        let quick = QuickState::new();
        let runtime = Runtime::new(quick);
        let poll = AudioPoll::new(runtime);
        assert!(!poll.running(), "construction installs no timer");
        poll.start();
        assert!(poll.running());
        poll.start();
        assert!(poll.running(), "a repeated start adds no second timer");
        poll.stop();
        assert!(!poll.running());
        poll.stop();
        assert!(!poll.running(), "stopping twice is a no-op");
    }

    /// Every text a widget subtree shows, in tree order.
    fn texts(widget: &gtk::Widget) -> Vec<String> {
        let mut out = Vec::new();
        collect_texts(widget, &mut out);
        out
    }

    fn collect_texts(widget: &gtk::Widget, out: &mut Vec<String>) {
        if let Some(label) = widget.downcast_ref::<Label>() {
            out.push(label.label().to_string());
        }
        if let Some(button) = widget.downcast_ref::<Button>()
            && let Some(text) = button.label()
        {
            out.push(text.to_string());
        }
        let mut child = widget.first_child();
        while let Some(current) = child {
            collect_texts(&current, out);
            child = current.next_sibling();
        }
    }

    #[gtk::test]
    fn the_audio_page_shows_one_row_per_playing_application() {
        let _gtk = crate::gtk_test_lock::lock();
        let quick = QuickState::new();
        quick.set_apps(delima_system::audio::mock_app_streams());
        let runtime = Runtime::new(quick.clone());
        let (page, _refresh, _poll) = build_audio_page(
            quick.clone(),
            runtime,
            Rc::new(|_| {}),
            Rc::new(|_| {}),
        );
        let shown = texts(page.upcast_ref());
        assert!(
            shown.iter().any(|text| text == "Applications"),
            "Applications section missing: {shown:?}"
        );
        assert!(
            shown.iter().any(|text| text.contains("Prism Player")),
            "first app missing: {shown:?}"
        );
        assert!(
            shown.iter().any(|text| text.contains("Orbit Radio")),
            "second app missing: {shown:?}"
        );
        assert!(
            shown.iter().any(|text| text.contains("2 streams")),
            "multi-stream app must say so: {shown:?}"
        );
        // The master volume control is still there and separate.
        assert!(shown.iter().any(|text| text.contains("Output Device")));
    }

    #[gtk::test]
    fn a_stopped_application_disappears_from_the_audio_page() {
        let _gtk = crate::gtk_test_lock::lock();
        let quick = QuickState::new();
        quick.set_apps(delima_system::audio::mock_app_streams());
        let runtime = Runtime::new(quick.clone());
        let (page, _refresh, _poll) =
            build_audio_page(quick.clone(), runtime, Rc::new(|_| {}), Rc::new(|_| {}));
        // Dropping one app from the shared state re-renders the section; the
        // remaining row stays, proving rows are reconciled rather than rebuilt
        // from scratch.
        let only_orbit: Vec<_> = delima_system::audio::mock_app_streams()
            .into_iter()
            .filter(|row| row.app_name == "Orbit Radio")
            .collect();
        quick.set_apps(only_orbit);
        let shown = texts(page.upcast_ref());
        assert!(
            shown.iter().any(|text| text.contains("Orbit Radio")),
            "the remaining app must stay: {shown:?}"
        );
        assert!(
            !shown.iter().any(|text| text.contains("Prism Player")),
            "a stopped app must leave the list: {shown:?}"
        );
    }

    #[test]
    fn calendar_clock_lines_show_seconds_and_a_full_date() {
        // Sunday, December 13, 2026, 18:39:42 UTC.
        let dt =
            gtk::glib::DateTime::from_utc(2026, 12, 13, 18, 39, 42.0).expect("valid fixed instant");
        let (time, date) = clock_lines(&dt);
        assert_eq!(time, "18:39:42");
        assert_eq!(date, "Sunday, December 13, 2026");

        let (time_12, date_12) = clock_lines_for(&dt, false);
        assert_eq!(time_12, "6:39:42 PM");
        assert_eq!(date_12, "Sunday, December 13, 2026");

        // A single-digit day must not keep the `%e` padding space.
        let dt = gtk::glib::DateTime::from_utc(2026, 12, 3, 6, 5, 9.0).expect("valid instant");
        let (time, date) = clock_lines(&dt);
        assert_eq!(time, "06:05:09");
        assert_eq!(date, "Thursday, December 3, 2026");

        let (time_12, _) = clock_lines_for(&dt, false);
        assert_eq!(time_12, "6:05:09 AM");
    }

    #[gtk::test]
    fn wifi_picker_scrolls_without_changing_size() {
        let _lock = crate::gtk_test_lock::lock();
        let quick = QuickState::new();
        quick.set_wifi(true);
        let runtime = Runtime::new(quick.clone());
        let (page, _) = build_wifi_page(quick.clone(), runtime, Rc::new(|_| {}));
        let scroll = page
            .last_child()
            .unwrap()
            .prev_sibling()
            .unwrap()
            .downcast::<gtk::ScrolledWindow>()
            .unwrap();
        let window = gtk::Window::new();
        window.set_child(Some(&page));
        window.present();
        gtk::test_widget_wait_for_draw(&page);
        pump_ui(25);
        let size = (page.width(), page.height());
        let template = fallback_rows().remove(0);
        quick.set_wifi_networks(
            (0..35)
                .map(|index| {
                    let mut row = template.clone();
                    row.ssid = format!("Long wireless network name {index:02}");
                    row
                })
                .collect(),
        );
        pump_ui(50);
        assert_eq!(size, (page.width(), page.height()));
        assert!(scroll.vadjustment().upper() > scroll.vadjustment().page_size());
        quick.set_wifi(false);
        pump_ui(30);
        assert_eq!(size, (page.width(), page.height()));
        window.close();
    }

    #[test]
    fn network_summary_surfaces_interface_ipv4_and_band() {
        let devices = delima_system::network::mock_device_statuses();
        let networks: Vec<WifiRow> = delima_system::network::mock_wifi_details()
            .iter()
            .map(WifiRow::from_detail)
            .collect();
        let summary = network_connection_summary(true, "DELIMA Lab", &devices, &networks, true);
        assert!(summary.contains("Ethernet (enp3s0) · 192.168.1.20/24"));
        assert!(summary.contains("Wi-Fi (wlan0) · DELIMA Lab · 5 GHz · 192.168.1.42/24"));
        assert!(!summary.contains("nmcli unavailable"));

        let offline_wifi = network_connection_summary(false, "", &devices, &networks, false);
        assert!(offline_wifi.contains("Ethernet (enp3s0) · 192.168.1.20/24"));
        assert!(offline_wifi.contains("Wi-Fi is turned off"));
        assert!(offline_wifi.contains("nmcli unavailable"));
    }

    #[test]
    fn bluetooth_summary_reflects_adapter_power_and_connected_devices() {
        let headset = BluetoothQuickDevice {
            path: "/org/bluez/hci0/dev_AA".into(),
            address: "AA:BB:CC:DD:EE:FF".into(),
            name: "Headphones".into(),
            connected: true,
            paired: true,
            battery_percentage: Some(78),
            icon: "audio-headset-symbolic".into(),
        };

        let absent = bluetooth_status_summary(false, false, &[], true);
        assert!(absent.contains("No Bluetooth adapter found"));

        let off = bluetooth_status_summary(true, false, &[headset.clone()], true);
        assert!(off.contains("Bluetooth is off"));

        let connected = bluetooth_status_summary(true, true, &[headset.clone()], true);
        assert!(connected.contains("Connected · Headphones"));

        let idle = bluetooth_status_summary(true, true, &[], true);
        assert!(idle.contains("No paired devices"));

        let mocked = bluetooth_status_summary(false, false, &[], false);
        assert!(mocked.contains("unavailable in this run"));
        assert!(mocked.contains("UI-only"));
    }

    #[test]
    fn calendar_math_matches_known_dates_and_leap_years() {
        assert_eq!(days_in_month(2024, 2), 29);
        assert_eq!(days_in_month(2026, 2), 28);
        assert_eq!(days_in_month(2000, 2), 29);
        assert_eq!(days_in_month(1900, 2), 28);

        // Dec 1, 2026 is Tuesday (index 1 in Mon=0..Sun=6).
        assert_eq!(first_weekday_mon0(2026, 12), 1);
        // Jan 1, 2026 is Thursday (index 3).
        assert_eq!(first_weekday_mon0(2026, 1), 3);

        assert_eq!(shift_month(2026, 12, 1), (2027, 1));
        assert_eq!(shift_month(2026, 1, -1), (2025, 12));
    }

    #[test]
    fn sysfs_battery_detection_handles_ac_desktop_and_laptop_battery() {
        let base = std::env::temp_dir().join(format!("delima-battery-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("AC")).unwrap();
        std::fs::write(base.join("AC/type"), "Mains\n").unwrap();
        assert_eq!(detect_sysfs_battery(&base), None);

        // Peripheral mouse battery must not trigger system battery UI.
        std::fs::create_dir_all(base.join("hidpp_battery_0")).unwrap();
        std::fs::write(base.join("hidpp_battery_0/type"), "Battery\n").unwrap();
        std::fs::write(base.join("hidpp_battery_0/scope"), "Device\n").unwrap();
        std::fs::write(base.join("hidpp_battery_0/capacity"), "45\n").unwrap();
        assert_eq!(detect_sysfs_battery(&base), None);

        // Real laptop battery with charge threshold.
        std::fs::create_dir_all(base.join("BAT0")).unwrap();
        std::fs::write(base.join("BAT0/type"), "Battery\n").unwrap();
        std::fs::write(base.join("BAT0/scope"), "System\n").unwrap();
        std::fs::write(base.join("BAT0/capacity"), "78\n").unwrap();
        std::fs::write(base.join("BAT0/status"), "Discharging\n").unwrap();
        std::fs::write(base.join("BAT0/charge_control_end_threshold"), "80\n").unwrap();
        assert_eq!(
            detect_sysfs_battery(&base),
            Some(BatteryInfo {
                capacity: 78,
                status: "Discharging".into(),
                charge_limit: Some(80),
            })
        );

        let _ = std::fs::remove_dir_all(&base);
    }
    fn find_button(root: &gtk::Widget, tooltip: &str) -> Option<Button> {
        let mut stack = vec![root.clone()];
        while let Some(widget) = stack.pop() {
            if let Ok(button) = widget.clone().downcast::<Button>()
                && button.tooltip_text().as_deref() == Some(tooltip)
            {
                return Some(button);
            }
            let mut child = widget.first_child();
            while let Some(current) = child {
                child = current.next_sibling();
                stack.push(current);
            }
        }
        None
    }

    fn pump_ui(millis: u64) {
        let context = gtk::glib::MainContext::default();
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(millis);
        while std::time::Instant::now() < deadline {
            while context.pending() {
                let _ = context.iteration(false);
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    fn row_count(list: &gtk::ListBox) -> usize {
        (0..)
            .take_while(|index| list.row_at_index(*index).is_some())
            .count()
    }

    fn scroller_for(widget: &gtk::Widget) -> Option<gtk::ScrolledWindow> {
        let mut current = widget.parent();
        while let Some(widget) = current {
            if let Ok(scroller) = widget.clone().downcast::<gtk::ScrolledWindow>() {
                return Some(scroller);
            }
            current = widget.parent();
        }
        None
    }

    #[gtk::test]
    fn clipboard_panel_is_fixed_two_tab_and_deletes_immediately() {
        let _lock = crate::gtk_test_lock::lock();
        if gtk::init().is_err() || gtk::gdk::Display::default().is_none() {
            return;
        }
        let store = Rc::new(RefCell::new(ClipboardStore::new()));
        store.borrow_mut().record("newest", 30);
        store.borrow_mut().record("middle", 20);
        store.borrow_mut().record("oldest", 10);
        let ids: Vec<u64> = store
            .borrow()
            .entries()
            .iter()
            .map(|entry| entry.id)
            .collect();
        let (page_widget, _refresh, page) = build_clipboard_page(store.clone(), |_| {});
        assert_eq!(page_widget.width_request(), PICKER_WIDTH);
        assert_eq!(page_widget.height_request(), PICKER_HEIGHT);

        let window = gtk::Window::new();
        window.set_child(Some(&page_widget));
        window.present();
        gtk::test_widget_wait_for_draw(&page_widget);
        pump_ui(30);

        let history = page.history.list.clone();
        let rows: Vec<gtk::ListBoxRow> = (0..3)
            .map(|index| history.row_at_index(index).expect("history row"))
            .collect();
        history.select_row(Some(&rows[1]));

        // Saving updates the same history row and adds one Saved row.
        find_button(rows[1].upcast_ref(), "Save")
            .expect("save button")
            .emit_clicked();
        assert_eq!(
            history.row_at_index(1).map(|row| row.as_ptr()),
            Some(rows[1].as_ptr()),
            "saving must not rebuild the history row"
        );
        assert_eq!(row_count(&page.saved.list), 1);
        assert!(store.borrow().saved().iter().any(|entry| entry.id == ids[1]));
        assert!(store.borrow().entries().iter().find(|entry| entry.id == ids[1]).unwrap().pinned);

        // Switching tabs keeps the fixed outer size and hides Clear on Saved.
        page.stack.set_visible_child_name("saved");
        pump_ui(20);
        assert_eq!(page_widget.height_request(), PICKER_HEIGHT);
        assert!(page.clear.opacity() < 0.01);
        assert!(!page.clear.is_sensitive());
        assert_eq!(row_count(&page.saved.list), 1);
        page.stack.set_visible_child_name("history");
        pump_ui(20);
        assert!(page.clear.is_sensitive());

        // Saved delete removes the saved copy but leaves the session row.
        page.stack.set_visible_child_name("saved");
        let saved_row = page.saved.list.row_at_index(0).expect("saved row");
        find_button(saved_row.upcast_ref(), "Remove from Saved")
            .expect("unstar saved")
            .emit_clicked();
        assert_eq!(row_count(&page.saved.list), 0);
        assert!(store.borrow().entries().iter().any(|entry| entry.id == ids[1]));
        assert!(!store.borrow().saved().iter().any(|entry| entry.id == ids[1]));

        // Save the middle row again, then delete it from History. Deleting the
        // focused row removes it in this pass, keeps row identity for
        // neighbors, and hands focus to the list at its neighbor.
        page.stack.set_visible_child_name("history");
        find_button(rows[1].upcast_ref(), "Save")
            .expect("save again")
            .emit_clicked();
        let delete = find_button(rows[1].upcast_ref(), "Delete").expect("delete");
        delete.grab_focus();
        delete.emit_clicked();
        assert_eq!(row_count(&history), 2);
        assert_eq!(
            history.row_at_index(0).map(|row| row.as_ptr()),
            Some(rows[0].as_ptr())
        );
        assert_eq!(
            history.row_at_index(1).map(|row| row.as_ptr()),
            Some(rows[2].as_ptr())
        );
        assert_eq!(
            gtk::prelude::GtkWindowExt::focus(&window)
                .map(|focused| focused.as_ptr() == history.clone().upcast::<gtk::Widget>().as_ptr()),
            Some(true),
            "focus stays in the list after deleting a focused row"
        );

        // Clear keeps saved snippets but clears unsaved history immediately.
        store.borrow_mut().record("loose one", 40);
        store.borrow_mut().record("loose two", 50);
        page.refresh();
        page.stack.set_visible_child_name("history");
        page.clear.emit_clicked();
        assert_eq!(row_count(&history), 0);
        assert_eq!(store.borrow().saved().len(), 1);
        assert_eq!(row_count(&page.saved.list), 1);
        assert!(store.borrow().entries().is_empty());
        window.close();
    }

    #[gtk::test]
    fn clipboard_panel_deletes_first_last_and_rapid_rows_immediately() {
        let _lock = crate::gtk_test_lock::lock();
        if gtk::init().is_err() || gtk::gdk::Display::default().is_none() {
            return;
        }
        let store = Rc::new(RefCell::new(ClipboardStore::new()));
        for (index, text) in ["a", "b", "c", "d"].iter().enumerate() {
            store.borrow_mut().record(text, index as u64);
        }
        let (page_widget, _refresh, page) = build_clipboard_page(store.clone(), |_| {});
        let window = gtk::Window::new();
        window.set_child(Some(&page_widget));
        window.present();
        gtk::test_widget_wait_for_draw(&page_widget);
        pump_ui(20);
        let list = page.history.list.clone();
        let rows: Vec<gtk::ListBoxRow> = (0..4)
            .map(|index| list.row_at_index(index).expect("row"))
            .collect();

        find_button(rows[0].upcast_ref(), "Delete").unwrap().emit_clicked();
        assert_eq!(row_count(&list), 3);
        assert_eq!(list.row_at_index(0).map(|row| row.as_ptr()), Some(rows[1].as_ptr()));
        find_button(rows[3].upcast_ref(), "Delete").unwrap().emit_clicked();
        assert_eq!(row_count(&list), 2);
        assert_eq!(list.row_at_index(0).map(|row| row.as_ptr()), Some(rows[1].as_ptr()));
        assert_eq!(list.row_at_index(1).map(|row| row.as_ptr()), Some(rows[2].as_ptr()));

        // Rapid deletes are each visible in the same pass; no delayed removal.
        find_button(rows[1].upcast_ref(), "Delete").unwrap().emit_clicked();
        find_button(rows[2].upcast_ref(), "Delete").unwrap().emit_clicked();
        assert_eq!(row_count(&list), 0);
        assert!(page.history.empty.is_visible());
        window.close();
    }

    #[gtk::test]
    fn clipboard_panel_scrolls_overflow_without_resizing() {
        let _lock = crate::gtk_test_lock::lock();
        if gtk::init().is_err() || gtk::gdk::Display::default().is_none() {
            return;
        }
        let store = Rc::new(RefCell::new(ClipboardStore::new()));
        for index in 0..30 {
            store.borrow_mut().record(&format!("row {index}"), index);
        }
        let (page_widget, _refresh, page) = build_clipboard_page(store.clone(), |_| {});
        assert_eq!(page_widget.height_request(), PICKER_HEIGHT);
        let window = gtk::Window::new();
        window.set_child(Some(&page_widget));
        window.present();
        gtk::test_widget_wait_for_draw(&page_widget);
        pump_ui(30);
        assert_eq!(row_count(&page.history.list), clipboard::HISTORY_LIMIT);
        let scroller = scroller_for(page.history.list.upcast_ref()).expect("history scroller");
        let adjustment = scroller.vadjustment();
        assert!(adjustment.upper() > adjustment.page_size(), "list overflows");
        assert_eq!(page_widget.height_request(), PICKER_HEIGHT);
        window.close();
    }

    #[gtk::test]
    fn clipboard_panel_restores_saved_rows_under_saved_only() {
        let _lock = crate::gtk_test_lock::lock();
        if gtk::init().is_err() || gtk::gdk::Display::default().is_none() {
            return;
        }
        let path = std::env::temp_dir().join(format!(
            "delima-clipboard-panel-saved-{}.conf",
            std::process::id()
        ));
        std::fs::write(&path, "pinned 7 10 remember%20this\n").unwrap();
        let store = Rc::new(RefCell::new(ClipboardStore::open(path.clone())));
        let (page_widget, _refresh, page) = build_clipboard_page(store.clone(), |_| {});
        let window = gtk::Window::new();
        window.set_child(Some(&page_widget));
        window.present();
        gtk::test_widget_wait_for_draw(&page_widget);
        pump_ui(20);
        assert_eq!(row_count(&page.history.list), 0);
        assert_eq!(row_count(&page.saved.list), 1);
        page.stack.set_visible_child_name("saved");
        assert_eq!(row_count(&page.saved.list), 1);
        assert!(store.borrow().entries().is_empty());
        window.close();
        let _ = std::fs::remove_file(path);
    }

}
