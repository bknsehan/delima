//! Right-edge slide-out Side Panel (`delima-sidepanel`).
//!
//! Hosts three focused sections in a `tupai` semi-boxy glass container:
//! 1. Notification Center (DND switch, Clear All, live `NotificationsPane` feed)
//! 2. Compact Media & Display Widget (playback controls, Brightness, Night Light)
//! 3. Background Tray Apps slot (SNI-ready icon grid with empty state)

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use tupai::TupaiSwitch;
use gtk::prelude::*;
use gtk::{
    Align, Box as GtkBox, Button, DropDown, Image, Label, Orientation, PolicyType, Scale,
    ScrolledWindow,
};

use crate::backends::runtime::Runtime;
use crate::notifications::{NotificationStore, NotificationsPane};
use crate::quick_state::{OskGamepadButton, OskMouseButton, OskTabletButton, QuickState};
use crate::shell_ui::{glass_box, icon_button, install_menu_keyboard, label, surface_popover};

/// Fixed width of the right-edge Side Panel, in logical pixels.
pub(crate) const SIDE_PANEL_WIDTH: i32 = 340;
/// Width budget for a single-line marquee inside a notification row.
///
/// Reserve 52px for panel/section insets, 22px for row insets, 18px for
/// the icon, two 8px gaps and a 24px close button, plus scrollbar room.
pub(crate) const MARQUEE_MAX_CONTENT_WIDTH: i32 = SIDE_PANEL_WIDTH - 52 - 22 - 18 - 16 - 24 - 16;
/// Marquee advance interval, in milliseconds (one pixel per tick).
pub(crate) const MARQUEE_INTERVAL_MS: u32 = 30;
/// Ticks the marquee pauses at each end before reversing.
const MARQUEE_HOLD_TICKS: u8 = 40;

/// Maximum horizontal scroll offset for content wider than its viewport.
pub(crate) fn marquee_max_offset(content_width: i32, viewport_width: i32) -> i32 {
    if viewport_width <= 0 {
        return 0;
    }
    (content_width - viewport_width).max(0)
}

/// Whether the text needs to scroll at all.
pub(crate) fn marquee_should_scroll(content_width: i32, viewport_width: i32) -> bool {
    viewport_width > 0 && content_width > viewport_width
}

/// Pure ping-pong scroll position for a marquee label.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct MarqueeMotion {
    offset: i32,
    direction: i8,
    hold: u8,
}

impl MarqueeMotion {
    pub(crate) fn new() -> Self {
        Self {
            offset: 0,
            direction: 1,
            hold: 0,
        }
    }

    #[cfg(test)]
    pub(crate) fn offset(&self) -> i32 {
        self.offset
    }

    /// Advances one tick within `[0, max_offset]`, pausing at both ends.
    pub(crate) fn step(&mut self, max_offset: i32) -> i32 {
        if max_offset <= 0 {
            self.offset = 0;
            self.direction = 1;
            self.hold = 0;
            return 0;
        }
        if self.hold > 0 {
            self.hold -= 1;
            return self.offset;
        }
        let next = self.offset + i32::from(self.direction);
        if next >= max_offset {
            self.offset = max_offset;
            self.direction = -1;
            self.hold = MARQUEE_HOLD_TICKS;
        } else if next <= 0 {
            self.offset = 0;
            self.direction = 1;
            self.hold = MARQUEE_HOLD_TICKS;
        } else {
            self.offset = next;
        }
        self.offset
    }

    pub(crate) fn reset(&mut self) {
        *self = Self::new();
    }
}

/// Single-line label that scrolls horizontally when its text overflows.
///
/// The viewport scrolls the full natural width of the label while the
/// scroller clips it to the space allocated by the row.
pub(crate) struct MarqueeLabel {
    root: ScrolledWindow,
    inner: Rc<MarqueeInner>,
}

struct MarqueeInner {
    label: Label,
    motion: RefCell<MarqueeMotion>,
    timer: RefCell<Option<gtk::glib::SourceId>>,
    generation: Cell<u64>,
    updating: Cell<bool>,
}

impl MarqueeLabel {
    pub(crate) fn new(text: &str, class: Option<&str>) -> Self {
        let label = Label::new(Some(text));
        label.set_halign(Align::Start);
        label.set_xalign(0.0);
        label.set_single_line_mode(true);
        label.set_ellipsize(gtk::pango::EllipsizeMode::End);
        if let Some(class) = class {
            label.add_css_class(class);
        }

        let viewport = gtk::Viewport::builder()
            .hscroll_policy(gtk::ScrollablePolicy::Natural)
            .child(&label)
            .build();
        let root = ScrolledWindow::builder()
            .hscrollbar_policy(PolicyType::External)
            .vscrollbar_policy(PolicyType::Never)
            .kinetic_scrolling(false)
            .propagate_natural_height(true)
            .propagate_natural_width(true)
            .max_content_width(MARQUEE_MAX_CONTENT_WIDTH)
            .min_content_width(0)
            .child(&viewport)
            .build();
        root.set_overflow(gtk::Overflow::Hidden);
        root.set_hexpand(true);
        root.set_halign(Align::Fill);
        root.set_valign(Align::Center);
        root.add_css_class("tupai-marquee");

        let inner = Rc::new(MarqueeInner {
            label,
            motion: RefCell::new(MarqueeMotion::new()),
            timer: RefCell::new(None),
            generation: Cell::new(0),
            updating: Cell::new(false),
        });

        {
            let inner = inner.clone();
            root.connect_map(move |root| refresh_marquee(root, &inner));
        }
        {
            let inner = inner.clone();
            root.connect_unmap(move |_| stop_marquee(&inner));
        }
        {
            let weak_root = root.downgrade();
            let weak_inner = Rc::downgrade(&inner);
            root.hadjustment().connect_changed(move |_| {
                if let (Some(root), Some(inner)) = (weak_root.upgrade(), weak_inner.upgrade()) {
                    refresh_marquee(&root, &inner);
                }
            });
        }
        Self { root, inner }
    }

    pub(crate) fn widget(&self) -> &ScrolledWindow {
        &self.root
    }

    /// Stops the marquee timer (widget hidden or torn down).
    #[allow(dead_code)]
    pub(crate) fn stop(&self) {
        stop_marquee(&self.inner);
    }

    /// Restores the end-ellipsize fallback after a container removal.
    #[allow(dead_code)]
    pub(crate) fn dispose(&self) {
        stop_marquee(&self.inner);
        self.inner.label.set_label("");
    }
}

/// Re-measures the text against the viewport and starts/stops scrolling.
fn refresh_marquee(root: &ScrolledWindow, inner: &Rc<MarqueeInner>) {
    if inner.updating.replace(true) {
        return;
    }
    stop_marquee(inner);
    // An ellipsized label reports its full text as natural width and a small
    // minimum, so the marquee can measure the overflow without widening the
    // panel.
    let (_, natural, _, _) = inner.label.measure(gtk::Orientation::Horizontal, -1);
    let viewport = root.width();
    let overflow = root.is_mapped() && marquee_should_scroll(natural, viewport);
    inner.motion.borrow_mut().reset();
    root.hadjustment().set_value(0.0);
    if overflow {
        start_marquee(root, inner);
    }
    inner.updating.set(false);
}

/// Starts the periodic scroll timer for `inner` (assumes no timer running).
fn start_marquee(root: &ScrolledWindow, inner: &Rc<MarqueeInner>) {
    let generation = inner.generation.get();
    let weak_inner = Rc::downgrade(inner);
    let weak_root = root.downgrade();
    let source = gtk::glib::timeout_add_local(
        Duration::from_millis(u64::from(MARQUEE_INTERVAL_MS)),
        move || {
            let Some(inner) = weak_inner.upgrade() else {
                return gtk::glib::ControlFlow::Break;
            };
            if inner.generation.get() != generation {
                return gtk::glib::ControlFlow::Break;
            }
            let Some(root) = weak_root.upgrade() else {
                if inner.generation.get() == generation {
                    *inner.timer.borrow_mut() = None;
                }
                return gtk::glib::ControlFlow::Break;
            };
            if !root.is_mapped() {
                if inner.generation.get() == generation {
                    *inner.timer.borrow_mut() = None;
                }
                return gtk::glib::ControlFlow::Break;
            }
            let adjustment = root.hadjustment();
            let max_offset =
                marquee_max_offset(adjustment.upper() as i32, adjustment.page_size() as i32);
            if max_offset <= 0 {
                if inner.generation.get() == generation {
                    *inner.timer.borrow_mut() = None;
                }
                return gtk::glib::ControlFlow::Break;
            }
            let offset = inner.motion.borrow_mut().step(max_offset);
            adjustment.set_value(f64::from(offset));
            gtk::glib::ControlFlow::Continue
        },
    );
    if inner.generation.get() == generation {
        *inner.timer.borrow_mut() = Some(source);
    } else {
        source.remove();
    }
}

/// Stops the timer and clears its slot; bumps the generation so a pending
/// callback that already fired becomes a no-op.
fn stop_marquee(inner: &MarqueeInner) {
    inner.generation.set(inner.generation.get().wrapping_add(1));
    if let Some(source) = inner.timer.borrow_mut().take() {
        source.remove();
    }
    inner.motion.borrow_mut().reset();
    inner.label.set_ellipsize(gtk::pango::EllipsizeMode::End);
}

/// One background tray app indicator (StatusNotifierItem-compatible descriptor).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TrayAppItem {
    /// Watcher key used for `Activate` / `ContextMenu` and menu events.
    pub id: String,
    /// Application identity used to find the live toplevel. The watcher key is
    /// a bus address (`:1.277/StatusNotifierItem`), while the toplevel app id is
    /// `cz.viceverse.serein`; focusing by the watcher key never matches.
    pub restore_id: String,
    pub name: String,
    pub icon_name: String,
    /// Resolved icon file (from `IconThemePath` / `IconPixmap`), when the
    /// themed icon name alone would not find the tray app's real icon.
    pub icon_path: Option<String>,
}

/// Change callbacks of a [`TrayAppRegistry`].
type RegistryListeners = Rc<RefCell<Vec<Rc<dyn Fn()>>>>;

/// Pure testable model for background tray app slots.
#[derive(Clone, Default)]
pub struct TrayAppRegistry {
    items: Rc<RefCell<Vec<TrayAppItem>>>,
    listeners: RegistryListeners,
    activate: Rc<RefCell<Option<Rc<dyn Fn(&str, &str)>>>>,
    restore: Rc<RefCell<Option<Rc<dyn Fn(&str)>>>>,
    hide_to_tray: Rc<RefCell<Option<Rc<dyn Fn(&str)>>>>,
    activate_when_hidden: Rc<RefCell<Option<Rc<dyn Fn(&str, &str)>>>>,
}

impl TrayAppRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[allow(dead_code)]
    pub fn set_items(&self, items: Vec<TrayAppItem>) {
        if *self.items.borrow() == items {
            return;
        }
        *self.items.borrow_mut() = items;
        self.notify();
    }

    #[allow(dead_code)]
    pub fn upsert(&self, item: TrayAppItem) {
        {
            let mut list = self.items.borrow_mut();
            if let Some(existing) = list.iter_mut().find(|x| x.id == item.id) {
                if *existing == item {
                    return;
                }
                *existing = item;
            } else {
                list.push(item);
            }
        }
        self.notify();
    }

    #[allow(dead_code)]
    pub fn remove(&self, id: &str) {
        let before = self.items.borrow().len();
        self.items.borrow_mut().retain(|x| x.id != id);
        if self.items.borrow().len() != before {
            self.notify();
        }
    }

    #[must_use]
    pub fn snapshot(&self) -> Vec<TrayAppItem> {
        self.items.borrow().clone()
    }

    pub fn connect_changed(&self, f: impl Fn() + 'static) {
        self.listeners.borrow_mut().push(Rc::new(f));
    }

    /// Installs the callback fired when a tray chip is left-clicked.
    pub fn set_activate_handler(&self, f: impl Fn(&str, &str) + 'static) {
        *self.activate.borrow_mut() = Some(Rc::new(f));
    }

    /// Installs the callback that restores the application window for a chip.
    ///
    /// The SNI `Activate` call alone cannot raise a window a client minimized
    /// itself (Serein is one such item), and the exported menu's `Show`/`Open`
    /// row has the same limit. The shell answers both by focusing the matching
    /// compositor window after the application call.
    pub fn set_restore_handler(&self, f: impl Fn(&str) + 'static) {
        *self.restore.borrow_mut() = Some(Rc::new(f));
    }

    /// Installs the callback for an application's explicit hide-to-tray row.
    pub fn set_hide_to_tray_handler(&self, f: impl Fn(&str) + 'static) {
        *self.hide_to_tray.borrow_mut() = Some(Rc::new(f));
    }

    /// Installs the callback that completes a quit/close row for a hidden app.
    pub fn set_activate_when_hidden_handler(&self, f: impl Fn(&str, &str) + 'static) {
        *self.activate_when_hidden.borrow_mut() = Some(Rc::new(f));
    }

    /// Application identity for a watcher key.
    fn restore_id(&self, key: &str) -> String {
        self.items
            .borrow()
            .iter()
            .find(|item| item.id == key)
            .map(|item| item.restore_id.clone())
            .unwrap_or_else(|| key.to_string())
    }

    fn activate(&self, key: &str) {
        let restore_id = self.restore_id(key);
        if let Some(callback) = self.activate.borrow().as_ref().cloned() {
            callback(key, &restore_id);
        }
    }

    fn restore(&self, key: &str) {
        let restore_id = self.restore_id(key);
        if let Some(callback) = self.restore.borrow().as_ref().cloned() {
            callback(&restore_id);
        }
    }

    fn hide_to_tray(&self, key: &str) {
        let restore_id = self.restore_id(key);
        if let Some(callback) = self.hide_to_tray.borrow().as_ref().cloned() {
            callback(&restore_id);
        }
    }

    fn activate_when_hidden(&self, key: &str) {
        let restore_id = self.restore_id(key);
        if let Some(callback) = self.activate_when_hidden.borrow().as_ref().cloned() {
            callback(key, &restore_id);
        }
    }

    #[allow(dead_code)]
    fn notify(&self) {
        let listeners: Vec<Rc<dyn Fn()>> = self.listeners.borrow().clone();
        for cb in listeners {
            cb();
        }
    }
}

/// Right-edge desktop Side Panel.
pub struct SidePanel {
    root: GtkBox,
    tray_apps: TrayAppRegistry,
}

impl SidePanel {
    pub fn new(
        notifications: NotificationStore,
        quick: QuickState,
        runtime: Rc<crate::backends::runtime::Runtime>,
        on_notification_action: impl Fn(u32, &str) + 'static,
        on_notification_dismiss: impl Fn(u32) + 'static,
    ) -> Self {
        let root = glass_box(Orientation::Vertical, 12, "tupai-side-panel");
        // Strictly fixed width: a long notification title or path must never
        // stretch the sidebar past its 340px design width.
        root.set_size_request(SIDE_PANEL_WIDTH, -1);
        root.set_hexpand(false);
        root.set_vexpand(true);
        root.set_halign(Align::End);

        // 1. Top — Notification Center
        root.append(&build_notification_center(
            &notifications,
            &quick,
            on_notification_action,
            on_notification_dismiss,
        ));

        // 2. Middle — Compact Media & Display Quick Widget
        root.append(&build_media_and_display(&quick, &runtime));

        // 3. Bottom — Background Tray Apps Slot
        let tray_apps = TrayAppRegistry::new();
        root.append(&build_background_tray_slot(&tray_apps, &runtime));

        Self { root, tray_apps }
    }

    pub fn widget(&self) -> &GtkBox {
        &self.root
    }

    /// Registry for background StatusNotifierItem tray apps.
    #[allow(dead_code)]
    pub fn tray_apps(&self) -> &TrayAppRegistry {
        &self.tray_apps
    }
}

fn build_notification_center(
    notifications: &NotificationStore,
    quick: &QuickState,
    on_notification_action: impl Fn(u32, &str) + 'static,
    on_notification_dismiss: impl Fn(u32) + 'static,
) -> GtkBox {
    let section = GtkBox::new(Orientation::Vertical, 8);
    section.add_css_class("tupai-side-section");
    section.set_vexpand(true);

    let header = GtkBox::new(Orientation::Horizontal, 8);
    let title = label("Notifications", Some("tupai-card-title"));
    title.set_hexpand(true);

    let dnd_label = label("DND", Some("tupai-caption"));
    let dnd_switch = TupaiSwitch::new();
    dnd_switch.set_active(quick.dnd());
    dnd_switch.widget().set_tooltip_text(Some("Do Not Disturb"));

    let clear_btn = Button::with_label("Clear All");
    clear_btn.add_css_class("tupai-flat");
    clear_btn.set_tooltip_text(Some("Clear all notifications"));

    header.append(&title);
    header.append(&dnd_label);
    header.append(dnd_switch.widget());
    header.append(&clear_btn);

    let syncing = Rc::new(Cell::new(false));
    {
        let quick = quick.clone();
        let syncing = syncing.clone();
        dnd_switch.connect_toggled(move |active| {
            if !syncing.get() {
                quick.set_dnd(active);
            }
        });
    }
    {
        let weak = quick.downgrade();
        let sw = dnd_switch.clone();
        quick.connect_changed(move || {
            if let Some(q) = weak.upgrade() {
                syncing.set(true);
                sw.set_active(q.dnd());
                syncing.set(false);
            }
        });
    }
    {
        let weak = notifications.downgrade();
        let btn = clear_btn.clone();
        let update_clear = move |count: usize| btn.set_sensitive(count > 0);
        update_clear(notifications.len());
        let btn_for_click = clear_btn.clone();
        btn_for_click.connect_clicked(move |_| {
            if let Some(store) = weak.upgrade() {
                store.clear();
            }
        });
        let weak_store = notifications.downgrade();
        notifications.connect_changed(move || update_clear(weak_store.len()));
    }

    let feed = NotificationsPane::with_callbacks(
        notifications,
        on_notification_action,
        on_notification_dismiss,
    );
    feed.widget().set_vexpand(true);

    section.append(&header);
    section.append(feed.widget());
    section
}

fn build_media_and_display(
    quick: &QuickState,
    runtime: &Rc<crate::backends::runtime::Runtime>,
) -> GtkBox {
    let container = GtkBox::new(Orientation::Vertical, 8);

    // Media compact card
    let media = GtkBox::new(Orientation::Horizontal, 8);
    media.add_css_class("tupai-quick-section");

    let art = Image::from_icon_name("audio-x-generic-symbolic");
    art.add_css_class("tupai-dim");

    let track_box = GtkBox::new(Orientation::Vertical, 2);
    track_box.set_hexpand(true);
    let track_title = label("Media Playback", Some("tupai-card-title"));
    track_title.set_ellipsize(gtk::pango::EllipsizeMode::End);
    let track_sub = label("No active player", Some("tupai-caption"));
    track_sub.set_ellipsize(gtk::pango::EllipsizeMode::End);
    track_box.append(&track_title);
    track_box.append(&track_sub);

    let prev = icon_button("media-skip-backward-symbolic", "Previous");
    prev.add_css_class("tupai-flat");
    let play_icon = Image::from_icon_name("media-playback-start-symbolic");
    let play = Button::new();
    play.add_css_class("tupai-indicator");
    play.set_child(Some(&play_icon));
    play.set_tooltip_text(Some("Play / Pause"));
    let next = icon_button("media-skip-forward-symbolic", "Next");
    next.add_css_class("tupai-flat");

    // Transport buttons drive the real MPRIS player; the widget never fakes
    // playback state, it renders whatever the player reports.
    for (button, action) in [
        (&prev, delima_system::mpris::Transport::Previous),
        (&play, delima_system::mpris::Transport::PlayPause),
        (&next, delima_system::mpris::Transport::Next),
    ] {
        let runtime = runtime.clone();
        button.connect_clicked(move |_| runtime.transport(action));
    }

    // Media follows the shared state, which the MPRIS subscription updates.
    {
        let weak = quick.downgrade();
        let track_title = track_title.clone();
        let track_sub = track_sub.clone();
        let play_icon = play_icon.clone();
        let play = play.clone();
        let apply = move |quick: &QuickState| {
            let media = quick.media();
            track_title.set_label(media.title_or_idle());
            track_sub.set_label(media.subtitle_or_idle());
            play_icon.set_icon_name(Some(media.icon_name()));
            play.set_tooltip_text(Some(if media.playing { "Pause" } else { "Play" }));
        };
        apply(quick);
        quick.connect_changed(move || {
            if let Some(quick) = weak.upgrade() {
                apply(&quick);
            }
        });
    }

    media.append(&art);
    media.append(&track_box);
    media.append(&prev);
    media.append(&play);
    media.append(&next);

    // Brightness + Night Light card
    let display = GtkBox::new(Orientation::Vertical, 8);
    display.add_css_class("tupai-quick-section");

    let bright_row = GtkBox::new(Orientation::Horizontal, 8);
    let bright_icon = Image::from_icon_name("display-brightness-symbolic");
    let bright_scale = Scale::with_range(Orientation::Horizontal, 0.0, 100.0, 1.0);
    bright_scale.set_hexpand(true);
    bright_scale.set_draw_value(false);
    bright_scale.set_value(quick.brightness());
    let bright_pct = Label::new(Some(&format!("{}%", quick.brightness().round() as u8)));
    bright_pct.add_css_class("tupai-caption");
    bright_pct.set_width_chars(4);
    bright_pct.set_xalign(1.0);
    bright_row.append(&bright_icon);
    bright_row.append(&bright_scale);
    bright_row.append(&bright_pct);

    // No panel backlight means there is no slider to show: hide the dead row
    // and explain why instead of leaving a disabled control on screen.
    let bright_notice = label(
        "Brightness control is not supported on this display.",
        Some("tupai-caption"),
    );
    bright_notice.set_wrap(true);
    bright_notice.set_visible(!quick.brightness_available());
    bright_row.set_visible(quick.brightness_available());
    bright_scale.set_sensitive(quick.brightness_available());

    let night_row = GtkBox::new(Orientation::Horizontal, 8);
    let night_icon = Image::from_icon_name("night-light-symbolic");
    let night_lbl = label("Night Light", None);
    night_lbl.set_hexpand(true);
    let night_switch = TupaiSwitch::new();
    night_switch.set_active(quick.night_light());
    night_row.append(&night_icon);
    night_row.append(&night_lbl);
    night_row.append(night_switch.widget());

    let syncing = Rc::new(Cell::new(false));
    {
        let quick = quick.clone();
        let syncing = syncing.clone();
        let runtime = runtime.clone();
        bright_scale.connect_value_changed(move |s| {
            if !syncing.get() {
                quick.set_brightness(s.value());
                runtime.set_brightness(s.value());
            }
        });
    }
    {
        let quick = quick.clone();
        let syncing = syncing.clone();
        night_switch.connect_toggled(move |active| {
            if !syncing.get() {
                quick.set_night_light(active);
            }
        });
    }
    {
        let weak = quick.downgrade();
        let bright_row = bright_row.clone();
        let bright_scale = bright_scale.clone();
        let bright_pct = bright_pct.clone();
        let bright_notice = bright_notice.clone();
        let night_switch = night_switch.clone();
        quick.connect_changed(move || {
            let Some(q) = weak.upgrade() else {
                return;
            };
            syncing.set(true);
            let available = q.brightness_available();
            bright_row.set_visible(available);
            bright_notice.set_visible(!available);
            bright_scale.set_sensitive(available);
            let b = q.brightness();
            if (bright_scale.value() - b).abs() >= 0.5 {
                bright_scale.set_value(b);
            }
            bright_pct.set_label(&format!("{}%", b.round() as u8));
            night_switch.set_active(q.night_light());
            syncing.set(false);
        });
    }

    display.append(&bright_row);
    display.append(&bright_notice);
    display.append(&night_row);

    container.append(&media);
    container.append(&display);
    container
}

/// Builds one configurable trigger row: title + enable switch, hint, and the
/// bound-button dropdown. All labels come from the shared i18n catalog.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn osk_trigger_row<T: Copy + PartialEq + 'static, const N: usize>(
    title: &str,
    hint: &str,
    options: [T; N],
    label_of: fn(T) -> String,
    enabled: bool,
    selected: T,
    syncing: Rc<Cell<bool>>,
    on_enabled: impl Fn(bool) + 'static,
    on_select: impl Fn(T) + 'static,
) -> (GtkBox, TupaiSwitch, DropDown) {
    let container = GtkBox::new(Orientation::Vertical, 6);
    container.add_css_class("tupai-quick-section");

    let header = GtkBox::new(Orientation::Horizontal, 8);
    let title_label = label(title, Some("tupai-card-title"));
    title_label.set_hexpand(true);
    let switch = TupaiSwitch::with_active(enabled);
    header.append(&title_label);
    header.append(switch.widget());

    let hint_label = label(hint, Some("tupai-caption"));
    hint_label.set_wrap(true);

    let binding_row = GtkBox::new(Orientation::Horizontal, 8);
    let binding_label = label(
        &tupai::i18n::tr("osk.settings.binding"),
        Some("tupai-caption"),
    );
    let labels: Vec<String> = options.iter().map(|option| label_of(*option)).collect();
    let label_refs: Vec<&str> = labels.iter().map(String::as_str).collect();
    let dropdown = DropDown::from_strings(&label_refs);
    dropdown.set_hexpand(true);
    let selected_index = options
        .iter()
        .position(|option| *option == selected)
        .unwrap_or(0) as u32;
    dropdown.set_selected(selected_index);
    binding_row.append(&binding_label);
    binding_row.append(&dropdown);

    {
        let syncing = syncing.clone();
        switch.connect_toggled(move |active| {
            if !syncing.get() {
                on_enabled(active);
            }
        });
    }
    {
        let syncing = syncing;
        dropdown.connect_selected_notify(move |dropdown| {
            if syncing.get() {
                return;
            }
            if let Some(option) = options.get(dropdown.selected() as usize) {
                on_select(*option);
            }
        });
    }

    container.append(&header);
    container.append(&hint_label);
    container.append(&binding_row);
    (container, switch, dropdown)
}

/// Legacy test-covered card for the three explicit on-screen keyboard triggers.
/// Trigger configuration now lives in Settings → Gamepad & Controller so the
/// right-edge Side Panel keeps full space for notifications.
#[cfg(test)]
fn build_osk_settings(quick: &QuickState) -> GtkBox {
    let container = GtkBox::new(Orientation::Vertical, 8);
    let title = label(
        &tupai::i18n::tr("osk.settings.title"),
        Some("tupai-card-title"),
    );
    container.append(&title);

    let syncing = Rc::new(Cell::new(false));

    let (controller_row, controller_switch, controller_dropdown) = osk_trigger_row(
        &tupai::i18n::tr("osk.settings.controller"),
        &tupai::i18n::tr("osk.settings.controller.hint"),
        OskGamepadButton::ALL,
        |button: OskGamepadButton| tupai::i18n::tr(button.label_key()),
        quick.osk_controller(),
        quick.osk_controller_button(),
        syncing.clone(),
        {
            let quick = quick.clone();
            move |enabled| quick.set_osk_controller(enabled)
        },
        {
            let quick = quick.clone();
            move |button| quick.set_osk_controller_button(button)
        },
    );
    let (mouse_row, mouse_switch, mouse_dropdown) = osk_trigger_row(
        &tupai::i18n::tr("osk.settings.mouse"),
        &tupai::i18n::tr("osk.settings.mouse.hint"),
        OskMouseButton::ALL,
        |button: OskMouseButton| tupai::i18n::tr(button.label_key()),
        quick.osk_mouse(),
        quick.osk_mouse_button(),
        syncing.clone(),
        {
            let quick = quick.clone();
            move |enabled| quick.set_osk_mouse(enabled)
        },
        {
            let quick = quick.clone();
            move |button| quick.set_osk_mouse_button(button)
        },
    );
    let (tablet_row, tablet_switch, tablet_dropdown) = osk_trigger_row(
        &tupai::i18n::tr("osk.settings.tablet"),
        &tupai::i18n::tr("osk.settings.tablet.hint"),
        OskTabletButton::ALL,
        |button: OskTabletButton| tupai::i18n::tr(button.label_key()),
        quick.osk_tablet(),
        quick.osk_tablet_button(),
        syncing.clone(),
        {
            let quick = quick.clone();
            move |enabled| quick.set_osk_tablet(enabled)
        },
        {
            let quick = quick.clone();
            move |button| quick.set_osk_tablet_button(button)
        },
    );

    let note = label(&tupai::i18n::tr("osk.settings.note"), Some("tupai-caption"));
    note.set_wrap(true);

    container.append(&controller_row);
    container.append(&mouse_row);
    container.append(&tablet_row);
    container.append(&note);

    let weak = quick.downgrade();
    quick.connect_changed(move || {
        let Some(quick) = weak.upgrade() else {
            return;
        };
        syncing.set(true);
        controller_switch.set_active(quick.osk_controller());
        controller_dropdown.set_selected(
            OskGamepadButton::ALL
                .iter()
                .position(|button| *button == quick.osk_controller_button())
                .unwrap_or(0) as u32,
        );
        mouse_switch.set_active(quick.osk_mouse());
        mouse_dropdown.set_selected(
            OskMouseButton::ALL
                .iter()
                .position(|button| *button == quick.osk_mouse_button())
                .unwrap_or(0) as u32,
        );
        tablet_switch.set_active(quick.osk_tablet());
        tablet_dropdown.set_selected(
            OskTabletButton::ALL
                .iter()
                .position(|button| *button == quick.osk_tablet_button())
                .unwrap_or(0) as u32,
        );
        syncing.set(false);
    });

    container
}

fn build_background_tray_slot(
    registry: &TrayAppRegistry,
    runtime: &Rc<Runtime>,
) -> GtkBox {
    let slot = GtkBox::new(Orientation::Vertical, 6);
    slot.add_css_class("tupai-quick-section");

    let header = label("Background Apps", Some("tupai-caption"));
    header.set_halign(Align::Start);

    let items_row = gtk::FlowBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .min_children_per_line(1)
        .max_children_per_line(5)
        .column_spacing(6)
        .row_spacing(6)
        .halign(Align::Start)
        .build();
    items_row.add_css_class("tupai-side-tray-apps");

    let empty = label("No background tray apps active", Some("tupai-dim"));
    empty.set_halign(Align::Start);

    let rebuild = {
        let items_row = items_row.clone();
        let empty = empty.clone();
        let registry = TrayAppRegistry::clone(registry);
        let runtime = runtime.clone();
        move |items: &[TrayAppItem]| {
            while let Some(child) = items_row.first_child() {
                items_row.remove(&child);
            }
            empty.set_visible(items.is_empty());
            items_row.set_visible(!items.is_empty());
            for item in items {
                let chip = match item.icon_path.as_deref() {
                    Some(path) if std::path::Path::new(path).is_file() => {
                        let chip = Button::new();
                        let image = Image::from_file(path);
                        image.set_pixel_size(16);
                        chip.set_child(Some(&image));
                        chip.set_tooltip_text(Some(&item.name));
                        chip.update_property(&[gtk::accessible::Property::Label(&item.name)]);
                        chip
                    }
                    _ => icon_button(&item.icon_name, &item.name),
                };
                if let Some(icon) = chip.child().and_downcast::<Image>() {
                    icon.set_pixel_size(16);
                }
                chip.add_css_class("tupai-indicator");

                let id = item.id.clone();
                let activate = registry.clone();
                chip.connect_clicked(move |_| activate.activate(&id));

                let id = item.id.clone();
                let menu_runtime = runtime.clone();
                let menu_registry = registry.clone();
                let anchor = chip.clone();
                let gesture = gtk::GestureClick::new();
                gesture.set_button(3);
                gesture.connect_pressed(move |_, _, x, y| {
                    open_tray_menu(&anchor, &id, x, y, &menu_runtime, &menu_registry);
                });
                chip.add_controller(gesture);

                items_row.append(&chip);
            }
        }
    };

    rebuild(&registry.snapshot());
    {
        let reg = registry.clone();
        registry.connect_changed(move || rebuild(&reg.snapshot()));
    }

    slot.append(&header);
    slot.append(&empty);
    slot.append(&items_row);
    slot
}

/// Shows the application-exported menu for a tray chip, or the item's own
/// `ContextMenu` popup when it has no D-Bus menu.
fn open_tray_menu(
    anchor: &Button,
    key: &str,
    x: f64,
    y: f64,
    runtime: &Rc<Runtime>,
    registry: &TrayAppRegistry,
) {
    let anchor = anchor.clone();
    let runtime = runtime.clone();
    let registry = registry.clone();
    let key = key.to_string();
    let request_key = key.clone();
    runtime.clone().request_tray_menu(&request_key, move |menu| {
        // The item list can change while the menu request is in flight; a chip
        // that lost its window cannot own a popover anymore.
        if anchor.root().is_none() {
            return;
        }
        let Some(menu) = menu.filter(|menu| !menu.entries.is_empty()) else {
            let (root_x, root_y) = root_position(&anchor, x, y);
            runtime.context_menu_tray_item(&key, root_x, root_y);
            return;
        };

        let popover = surface_popover("tupai-context-menu");
        popover.set_parent(&anchor);
        // The chip lives on the right edge, so the menu opens inward. GTK
        // flips the position when the surface leaves no room.
        popover.set_position(gtk::PositionType::Left);

        let on_action: Rc<dyn Fn(&crate::backends::sni::MenuEntry)> = {
            let popover = popover.clone();
            let runtime = runtime.clone();
            let registry = registry.clone();
            let key = key.clone();
            Rc::new(move |entry| {
                popover.popdown();
                runtime.tray_menu_event(&key, entry.id, "clicked");
                if entry.opens_window() {
                    registry.restore(&key);
                } else if entry.hides_window() {
                    registry.hide_to_tray(&key);
                } else if entry.activates_when_hidden() {
                    registry.activate_when_hidden(&key);
                }
            })
        };
        let body = build_tray_menu_body(&menu, on_action);
        install_menu_keyboard(&popover, &body);
        popover.set_child(Some(&body));
        // Anchor to the pointer position inside the tray icon itself so the
        // menu is visibly attached to the icon that opened it.
        popover.set_pointing_to(Some(&gtk::gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
        popover.connect_closed(|popover| popover.unparent());
        tupai::context_menu::present(&popover, &body);
    });
}

/// Converts a click position inside `anchor` to shell-root coordinates.
fn root_position(anchor: &impl IsA<gtk::Widget>, x: f64, y: f64) -> (i32, i32) {
    let local = || (x.round() as i32, y.round() as i32);
    let Some(root) = anchor.root() else {
        return local();
    };
    let Some(point) =
        anchor.compute_point(&root, &gtk::graphene::Point::new(x as f32, y as f32))
    else {
        return local();
    };
    let mut x = point.x();
    let mut y = point.y();
    // The compositor mounts one layer surface per output; applications expect
    // screen coordinates for their own ContextMenu popup.
    if let (Some(native), Some(display)) = (anchor.native(), gtk::gdk::Display::default())
        && let Some(surface) = native.surface()
        && let Some(monitor) = display.monitor_at_surface(&surface)
    {
        let geometry = monitor.geometry();
        x += geometry.x() as f32;
        y += geometry.y() as f32;
    }
    (x.round() as i32, y.round() as i32)
}

/// Builds the focusable column of an application-exported tray menu.
fn build_tray_menu_body(
    menu: &crate::backends::sni::Menu,
    on_action: Rc<dyn Fn(&crate::backends::sni::MenuEntry)>,
) -> GtkBox {
    let body = tupai::context_menu::body();
    append_menu_entries(&body, &menu.entries, &on_action);
    body
}

fn append_menu_entries(
    container: &GtkBox,
    entries: &[crate::backends::sni::MenuEntry],
    on_action: &Rc<dyn Fn(&crate::backends::sni::MenuEntry)>,
) {
    for entry in entries {
        if !entry.visible {
            continue;
        }
        if entry.separator {
            container.append(&gtk::Separator::new(Orientation::Horizontal));
            continue;
        }

        let row = GtkBox::new(Orientation::Horizontal, 8);
        let leading = GtkBox::new(Orientation::Horizontal, 0);
        leading.set_size_request(16, -1);
        if let Some(icon_name) = entry.icon_name.as_deref() {
            let icon = Image::from_icon_name(icon_name);
            icon.set_pixel_size(16);
            leading.append(&icon);
        } else if entry.is_checked() {
            let icon = Image::from_icon_name("object-select-symbolic");
            icon.set_pixel_size(16);
            leading.append(&icon);
        }
        row.append(&leading);

        let text = if entry.label.is_empty() {
            " "
        } else {
            entry.label.as_str()
        };
        let text = label(text, None);
        text.set_hexpand(true);
        row.append(&text);
        if entry.is_submenu() {
            row.append(&Image::from_icon_name("go-next-symbolic"));
        }

        let button = tupai::context_menu::item(&row);
        button.set_sensitive(entry.enabled);
        if entry.is_submenu() {
            let children = entry.children.clone();
            let submenu = GtkBox::new(Orientation::Vertical, 0);
            submenu.set_margin_start(16);
            submenu.set_visible(false);
            let on_action = on_action.clone();
            let expanded = Rc::new(Cell::new(false));
            let submenu_for_click = submenu.clone();
            button.connect_clicked(move |_| {
                if !expanded.replace(true) {
                    append_menu_entries(&submenu_for_click, &children, &on_action);
                }
                submenu_for_click.set_visible(!submenu_for_click.is_visible());
            });
            container.append(&button);
            container.append(&submenu);
        } else {
            let on_action = on_action.clone();
            let entry = entry.clone();
            button.connect_clicked(move |_| on_action(&entry));
            container.append(&button);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marquee_offset_only_appears_when_content_overflows() {
        assert_eq!(marquee_max_offset(216, 216), 0);
        assert_eq!(marquee_max_offset(180, 216), 0);
        assert_eq!(marquee_max_offset(300, 216), 84);
        // A collapsed/zero-width viewport must not scroll.
        assert_eq!(marquee_max_offset(300, 0), 0);
        assert!(!marquee_should_scroll(200, 216));
        assert!(marquee_should_scroll(300, 216));
        assert!(!marquee_should_scroll(300, 0));
    }

    #[test]
    fn marquee_motion_ping_pongs_and_pauses_at_both_ends() {
        let mut motion = MarqueeMotion::new();
        assert_eq!(motion.offset(), 0);

        // Advances one pixel per tick, then holds at the far end.
        assert_eq!(motion.step(3), 1);
        assert_eq!(motion.step(3), 2);
        assert_eq!(motion.step(3), 3);
        for _ in 0..MARQUEE_HOLD_TICKS {
            assert_eq!(motion.step(3), 3, "pause at the far end");
        }
        // Reverses back to the start and pauses there too.
        assert_eq!(motion.step(3), 2);
        assert_eq!(motion.step(3), 1);
        assert_eq!(motion.step(3), 0);
        for _ in 0..MARQUEE_HOLD_TICKS {
            assert_eq!(motion.step(3), 0, "pause at the near end");
        }
        assert_eq!(motion.step(3), 1, "resumes forward after the pause");

        // No overflow means the offset stays pinned at zero.
        let mut idle = MarqueeMotion::new();
        assert_eq!(idle.step(0), 0);
        assert_eq!(idle.offset(), 0);

        // Resetting returns to the start immediately.
        motion.reset();
        assert_eq!(motion.offset(), 0);
        assert_eq!(motion.step(3), 1);
    }

    #[test]
    fn side_panel_width_budget_is_fixed_at_340() {
        assert_eq!(SIDE_PANEL_WIDTH, 340);
        assert!(MARQUEE_MAX_CONTENT_WIDTH < SIDE_PANEL_WIDTH);
    }

    #[gtk::test]
    fn osk_settings_section_exposes_three_triggers_and_bindings() {
        let _gtk = crate::gtk_test_lock::lock();
        let quick = QuickState::new();
        let card = build_osk_settings(&quick);
        let root: gtk::Widget = card.clone().upcast();
        let mut switches = Vec::new();
        let mut dropdowns = Vec::new();
        collect_widgets(&root, &mut |widget| {
            if let Ok(switch) = widget.clone().downcast::<gtk::Switch>() {
                switches.push(switch);
            }
            if let Ok(dropdown) = widget.clone().downcast::<DropDown>() {
                dropdowns.push(dropdown);
            }
        });
        assert_eq!(switches.len(), 3, "controller, mouse and tablet switches");
        assert_eq!(dropdowns.len(), 3, "one binding dropdown per trigger");
        assert!(!quick.osk_controller() && !quick.osk_mouse() && !quick.osk_tablet());

        switches[0].set_active(true);
        assert!(quick.osk_controller());
        switches[1].set_active(true);
        assert!(quick.osk_mouse());
        switches[2].set_active(true);
        assert!(quick.osk_tablet());

        let gamepad_index = OskGamepadButton::ALL
            .iter()
            .position(|button| *button == OskGamepadButton::Start)
            .unwrap() as u32;
        dropdowns[0].set_selected(gamepad_index);
        assert_eq!(quick.osk_controller_button(), OskGamepadButton::Start);

        let mouse_index = OskMouseButton::ALL
            .iter()
            .position(|button| *button == OskMouseButton::Right)
            .unwrap() as u32;
        dropdowns[1].set_selected(mouse_index);
        assert_eq!(quick.osk_mouse_button(), OskMouseButton::Right);

        let tablet_index = OskTabletButton::ALL
            .iter()
            .position(|button| *button == OskTabletButton::Barrel2)
            .unwrap() as u32;
        dropdowns[2].set_selected(tablet_index);
        assert_eq!(quick.osk_tablet_button(), OskTabletButton::Barrel2);
    }

    #[gtk::test]
    fn exported_menu_rows_preserve_labels_state_and_actions() {
        use crate::backends::sni::{Menu, MenuEntry};

        let _gtk = crate::gtk_test_lock::lock();
        let row = |id, label: &str, enabled, visible| MenuEntry {
            id,
            label: label.into(),
            enabled,
            visible,
            separator: false,
            toggle_type: None,
            toggle_state: 0,
            icon_name: None,
            children: Vec::new(),
        };
        let menu = Menu {
            key: "serein".into(),
            entries: vec![
                row(11, "bknsehan", false, true),
                MenuEntry {
                    id: 12,
                    label: String::new(),
                    enabled: true,
                    visible: true,
                    separator: true,
                    toggle_type: None,
                    toggle_state: 0,
                    icon_name: None,
                    children: Vec::new(),
                },
                row(13, "Show Serein", true, true),
                row(14, "Hidden", true, false),
                MenuEntry {
                    id: 16,
                    label: "Mute".into(),
                    enabled: true,
                    visible: true,
                    separator: false,
                    toggle_type: Some("checkmark".into()),
                    toggle_state: 1,
                    icon_name: None,
                    children: Vec::new(),
                },
            ],
        };

        let clicked = Rc::new(Cell::new(0));
        let opens = Rc::new(Cell::new(false));
        let action = clicked.clone();
        let opens_action = opens.clone();
        let body = build_tray_menu_body(
            &menu,
            Rc::new(move |entry| {
                action.set(entry.id);
                opens_action.set(entry.opens_window());
            }),
        );
        let body: gtk::Widget = body.upcast();

        let buttons = descendant_buttons(&body);
        assert_eq!(buttons.len(), 3, "separator and hidden rows are not rows");
        let disabled = buttons
            .iter()
            .find(|button| button_text(button).as_deref() == Some("bknsehan"))
            .expect("disabled row");
        assert!(!disabled.is_sensitive());

        assert!(
            buttons
                .iter()
                .all(|button| button_text(button).as_deref() != Some("Hidden")),
            "visible=false rows must not be rendered"
        );
        assert_eq!(descendant_separators(&body), 1);

        let mute = buttons
            .iter()
            .find(|button| button_text(button).as_deref() == Some("Mute"))
            .expect("toggle row");
        assert!(
            descendant_icons(mute.upcast_ref())
                .iter()
                .any(|name| name == "object-select-symbolic"),
            "a checked toggle must paint the check indicator"
        );

        let show = buttons
            .iter()
            .find(|button| button_text(button).as_deref() == Some("Show Serein"))
            .expect("action row");
        show.emit_clicked();
        assert_eq!(clicked.get(), 13);
        assert!(opens.get(), "Show Serein must restore the window");

        mute.emit_clicked();
        assert_eq!(clicked.get(), 16);
        assert!(!opens.get(), "Mute is a state row, not a reveal action");
    }

    fn descendant_buttons(widget: &gtk::Widget) -> Vec<Button> {
        let mut out = Vec::new();
        collect_widgets(widget, &mut |child| {
            if let Ok(button) = child.clone().downcast::<Button>() {
                out.push(button);
            }
        });
        out
    }

    fn descriptor(widget: &gtk::Widget, found: &mut Option<String>) {
        if let Ok(label) = widget.clone().downcast::<Label>() {
            *found = Some(label.text().to_string());
        }
        let children = widget.observe_children();
        for index in 0..children.n_items() {
            if let Some(child) = children.item(index)
                && let Ok(child) = child.downcast::<gtk::Widget>()
            {
                descriptor(&child, found);
            }
        }
    }

    fn text_of(widget: &gtk::Widget) -> Option<String> {
        let mut found = None;
        descriptor(widget, &mut found);
        found
    }

    fn button_text(button: &Button) -> Option<String> {
        button.child().and_then(|child| text_of(&child))
    }

    fn collect_widgets(widget: &gtk::Widget, visit: &mut impl FnMut(&gtk::Widget)) {
        visit(widget);
        let children = widget.observe_children();
        for index in 0..children.n_items() {
            if let Some(child) = children.item(index)
                && let Ok(child) = child.downcast::<gtk::Widget>()
            {
                collect_widgets(&child, visit);
            }
        }
    }

    fn descendant_separators(widget: &gtk::Widget) -> usize {
        let mut count = 0;
        collect_widgets(widget, &mut |child| {
            if child.is::<gtk::Separator>() {
                count += 1;
            }
        });
        count
    }

    fn descendant_icons(widget: &gtk::Widget) -> Vec<String> {
        let mut names = Vec::new();
        collect_widgets(widget, &mut |child| {
            if let Some(image) = child.downcast_ref::<Image>()
                && let Some(name) = image.icon_name()
            {
                names.push(name.to_string());
            }
        });
        names
    }

    #[test]
    fn tray_app_registry_upserts_and_removes_cleanly() {
        let reg = TrayAppRegistry::new();
        assert!(reg.snapshot().is_empty());

        let hits = Rc::new(Cell::new(0));
        let hits_cb = hits.clone();
        reg.connect_changed(move || hits_cb.set(hits_cb.get() + 1));

        let steam = TrayAppItem {
            id: "steam".into(),
            restore_id: "steam".into(),
            name: "Steam".into(),
            icon_name: "applications-games-symbolic".into(),
            icon_path: None,
        };
        reg.upsert(steam.clone());
        assert_eq!(reg.snapshot(), vec![steam.clone()]);
        assert_eq!(hits.get(), 1);

        let activation = Rc::new(RefCell::new(None));
        let seen = activation.clone();
        reg.set_activate_handler(move |key, restore_id| {
            *seen.borrow_mut() = Some((key.to_string(), restore_id.to_string()));
        });
        reg.activate("steam");
        assert_eq!(
            *activation.borrow(),
            Some(("steam".to_string(), "steam".to_string()))
        );

        // No-op upsert does not notify.
        reg.upsert(steam);
        assert_eq!(hits.get(), 1);

        reg.remove("steam");
        assert!(reg.snapshot().is_empty());
        assert_eq!(hits.get(), 2);
    }

    #[test]
    fn tray_registry_dispatches_hide_and_lifecycle_intents() {
        let reg = TrayAppRegistry::new();
        reg.upsert(TrayAppItem {
            id: ":1.42/StatusNotifierItem".into(),
            restore_id: "cz.viceverse.serein".into(),
            name: "Serein".into(),
            icon_name: "serein".into(),
            icon_path: None,
        });

        let hidden = Rc::new(RefCell::new(None));
        let sink = hidden.clone();
        reg.set_hide_to_tray_handler(move |restore_id| {
            *sink.borrow_mut() = Some(restore_id.to_string());
        });
        reg.hide_to_tray(":1.42/StatusNotifierItem");
        assert_eq!(
            hidden.borrow().as_deref(),
            Some("cz.viceverse.serein")
        );

        let activated = Rc::new(RefCell::new(None));
        let sink = activated.clone();
        reg.set_activate_when_hidden_handler(move |key, restore_id| {
            *sink.borrow_mut() = Some((key.to_string(), restore_id.to_string()));
        });
        reg.activate_when_hidden(":1.42/StatusNotifierItem");
        assert_eq!(
            activated.borrow().as_ref(),
            Some(&(
                ":1.42/StatusNotifierItem".to_string(),
                "cz.viceverse.serein".to_string()
            ))
        );
    }
}
