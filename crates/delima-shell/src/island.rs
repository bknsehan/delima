//! Floating islands: the fullscreen quick-control bar, plus the transient
//! notification toast and volume OSD.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gtk::prelude::*;
use gtk::{Align, Box as GtkBox, Button, DrawingArea, Image, Label, Orientation};

use crate::desktop_apps::DesktopApp;
use crate::panel::{
    Clock, WORKSPACE_TRACK_HEIGHT, accumulate_pill_seek_permille, app_icon, attach_pan_scroll,
    build_rec_pill, draw_workspace_track, notification_badge_slot, pointer_x_to_permille,
    pointer_x_to_workspace_index, update_notification_badge, workspace_track_width,
    wrap_permille,
};
use crate::pin_state::PinState;
use crate::quick_state::QuickState;
use crate::recorder::format_rec_label;
use crate::shell_config::ShellConfig;
use crate::shell_ui::{attach_step_scroll, glass_box, wheel_step};
use crate::taskbar::{RunningWindow, Taskbar, TaskbarAction, bring_here_target, multi_window_badge};

type ClickSlot = Rc<RefCell<Option<Rc<dyn Fn()>>>>;
type WindowActionSlot = Rc<RefCell<Option<Rc<dyn Fn(&TaskbarAction)>>>>;

/// Clipboard button tooltip: the shortcut is what makes the feature findable.
const CLIPBOARD_TOOLTIP: &str = "Clipboard History (Super+V / Alt+V)";
type IndexSlot = Rc<RefCell<Option<Rc<dyn Fn(usize)>>>>;
type PanSlot = Rc<RefCell<Option<Rc<dyn Fn(i32)>>>>;
type StepSlot = Rc<RefCell<Option<Rc<dyn Fn(isize)>>>>;
type SeekSlot = Rc<RefCell<Option<Rc<dyn Fn(u32)>>>>;
type ValueSlot = Rc<RefCell<Option<Rc<dyn Fn(u8)>>>>;

/// Quick-control bar shown while an application is fullscreen.
///
/// It carries the controls a fullscreen app would otherwise hide: the workspace
/// set, volume (click opens Audio, scroll steps), Do Not Disturb, the surface mode,
/// Clipboard History, and the Side Panel trigger with its unread badge.
///
/// Wi-Fi is deliberately absent: a fullscreen utility bar holds the controls a
/// user reaches for mid-task, and network switching lives in the panel tray and
/// the `Super` Quick Settings.
#[derive(Clone)]
pub struct FullscreenIsland {
    root: GtkBox,
    badge: Label,
    sidepanel_button: Button,
    workspace: GtkBox,
    workspace_area: DrawingArea,
    camera: Rc<Cell<(u32, usize, usize)>>,
    apps_sep: GtkBox,
    apps_row: GtkBox,
    taskbar: Rc<RefCell<Taskbar>>,
    on_window_activate: WindowActionSlot,
    clipboard: Button,
    volume: Button,
    volume_icon: Image,
    dnd: Button,
    surface: Button,
    edge_button: Button,
    edge_hint: Label,
    edge_locked: Rc<Cell<bool>>,
    rec_pill: Button,
    rec_label: Label,
    quick: QuickState,
    config: ShellConfig,
    pins: PinState,
    on_sidepanel_click: ClickSlot,
    on_record_stop: ClickSlot,
    on_clipboard_click: ClickSlot,
    on_workspace: IndexSlot,
    on_workspace_overview_click: ClickSlot,
    on_workspace_scroll: StepSlot,
    on_camera_seek: SeekSlot,
    on_pan_scroll: PanSlot,
    on_volume: ValueSlot,
    on_audio_click: ClickSlot,
    on_edge_lock_click: ClickSlot,
}

impl FullscreenIsland {
    pub fn new(clock: &Clock, quick: QuickState, config: ShellConfig, pins: PinState) -> Self {
        let root = glass_box(Orientation::Horizontal, 6, "tupai-peek-island");
        root.set_halign(Align::Center);

        let time_icon = Image::from_icon_name("preferences-system-time-symbolic");
        time_icon.add_css_class("tupai-dim");
        root.append(&time_icon);
        root.append(&clock.label());
        root.append(&separator());

        // Numberless proportional workspace pill, identical to BottomPanel.
        let workspace = GtkBox::new(Orientation::Horizontal, 0);
        workspace.add_css_class("tupai-workspace-pill");
        workspace.set_valign(Align::Center);
        workspace.set_tooltip_text(Some("Workspace Overview (Super+Tab)"));
        workspace.update_property(&[gtk::accessible::Property::Label("Workspace overview")]);
        let count = pins.workspace_count().max(1);
        let active = pins.workspace().min(count - 1);
        let camera = Rc::new(Cell::new(((active as u32) * 1000, active, count)));
        let workspace_area = DrawingArea::new();
        workspace_area.add_css_class("tupai-workspace-track");
        workspace_area.set_content_width(workspace_track_width(count));
        workspace_area.set_content_height(WORKSPACE_TRACK_HEIGHT);
        workspace_area.set_valign(Align::Center);
        workspace_area.set_cursor_from_name(Some("pointer"));
        {
            let camera = camera.clone();
            let pill = workspace.clone();
            workspace_area.set_draw_func(move |area, cr, width, height| {
                let (pos_permille, _active, count) = camera.get();
                draw_workspace_track(
                    area,
                    &pill,
                    cr,
                    f64::from(width),
                    f64::from(height),
                    pos_permille,
                    count,
                );
            });
        }
        workspace.append(&workspace_area);
        root.append(&workspace);
        root.append(&separator());

        // Compact running-apps strip (hidden when nothing is running) so
        // fullscreen/Waydroid users can see open apps, switch to them, or
        // Ctrl+Click to bring a window straight onto the current workspace.
        let apps_sep = separator();
        apps_sep.set_visible(false);
        let apps_row = GtkBox::new(Orientation::Horizontal, 2);
        apps_row.add_css_class("tupai-island-apps");
        apps_row.set_valign(Align::Center);
        apps_row.set_visible(false);
        root.append(&apps_row);
        root.append(&apps_sep);
        let taskbar = Rc::new(RefCell::new(Taskbar::new(Vec::new())));
        taskbar.borrow_mut().set_active_workspace(active + 1);
        let on_window_activate: WindowActionSlot = Rc::new(RefCell::new(None));

        let clipboard = flat_button("edit-paste-symbolic", CLIPBOARD_TOOLTIP);
        root.append(&clipboard);

        let volume = flat_button(
            "audio-volume-high-symbolic",
            "Audio (scroll to change volume)",
        );
        let volume_icon = volume
            .child()
            .and_then(|child| child.downcast::<Image>().ok())
            .unwrap_or_default();
        root.append(&volume);

        let dnd = flat_button("notifications-disabled-symbolic", "Do Not Disturb");
        root.append(&dnd);
        let surface = flat_button("weather-fog-symbolic", "Surface Mode");
        root.append(&surface);
        let edge_button = flat_button(
            "changes-prevent-symbolic",
            "Click to hide the panel and lock the bottom edge (Super+Shift+I)",
        );
        edge_button.add_css_class("tupai-edge-lock");
        root.append(&edge_button);
        let edge_hint = Label::new(Some("Lock edge · Super+Shift+I"));
        edge_hint.add_css_class("tupai-dim");
        edge_hint.add_css_class("tupai-edge-hint");
        edge_hint.set_valign(Align::Center);
        edge_hint.set_can_target(false);
        let edge_content = GtkBox::new(Orientation::Horizontal, 3);
        if let Some(icon) = edge_button.child() {
            edge_button.set_child(None::<&gtk::Widget>);
            edge_content.append(&icon);
        }
        edge_content.append(&edge_hint);
        edge_button.set_child(Some(&edge_content));
        let (rec_pill, rec_label) = build_rec_pill();
        let on_record_stop: ClickSlot = Rc::new(RefCell::new(None));
        {
            let slot = on_record_stop.clone();
            rec_pill.connect_clicked(move |_| {
                if let Some(cb) = slot.borrow().as_ref() {
                    cb();
                }
            });
        }
        root.append(&rec_pill);
        root.append(&separator());

        let (sidepanel_icon, badge) = notification_badge_slot();

        let sidepanel_btn = Button::new();
        sidepanel_btn.add_css_class("tupai-indicator");
        sidepanel_btn.add_css_class("tupai-sidepanel-trigger");
        sidepanel_btn.set_tooltip_text(Some("Side Panel"));
        sidepanel_btn.update_property(&[gtk::accessible::Property::Label("Side Panel")]);
        sidepanel_btn.set_child(Some(&sidepanel_icon));
        root.append(&sidepanel_btn);

        let island = Self {
            root,
            badge,
            sidepanel_button: sidepanel_btn.clone(),
            workspace,
            workspace_area,
            camera,
            apps_sep,
            apps_row,
            taskbar,
            on_window_activate,
            clipboard,
            volume,
            volume_icon,
            dnd,
            surface,
            edge_button,
            edge_hint,
            edge_locked: Rc::new(Cell::new(false)),
            rec_pill,
            rec_label,
            quick,
            config,
            pins,
            on_sidepanel_click: Rc::new(RefCell::new(None)),
            on_record_stop,
            on_clipboard_click: Rc::new(RefCell::new(None)),
            on_workspace: Rc::new(RefCell::new(None)),
            on_workspace_overview_click: Rc::new(RefCell::new(None)),
            on_workspace_scroll: Rc::new(RefCell::new(None)),
            on_camera_seek: Rc::new(RefCell::new(None)),
            on_pan_scroll: Rc::new(RefCell::new(None)),
            on_volume: Rc::new(RefCell::new(None)),
            on_audio_click: Rc::new(RefCell::new(None)),
            on_edge_lock_click: Rc::new(RefCell::new(None)),
        };
        island.wire(&sidepanel_btn);
        island.sync_quick();
        island
    }

    pub fn widget(&self) -> &GtkBox {
        &self.root
    }

    pub fn set_badge(&self, count: usize) {
        update_notification_badge(&self.badge, &self.sidepanel_button, count);
    }

    pub fn set_sidepanel_click(&self, on_click: impl Fn() + 'static) {
        *self.on_sidepanel_click.borrow_mut() = Some(Rc::new(on_click));
    }

    /// Called when the Clipboard History button is pressed.
    pub fn set_clipboard_click(&self, on_click: impl Fn() + 'static) {
        *self.on_clipboard_click.borrow_mut() = Some(Rc::new(on_click));
    }

    /// Called when the live REC pill is clicked (stops recording).
    pub fn set_recording_stop_click(&self, on_click: impl Fn() + 'static) {
        *self.on_record_stop.borrow_mut() = Some(Rc::new(on_click));
    }

    /// Updates the live REC indicator: `Some(secs)` shows it, `None` hides it.
    pub fn set_recording(&self, elapsed_secs: Option<u64>) {
        match elapsed_secs {
            Some(secs) => {
                self.rec_label.set_label(&format_rec_label(secs));
                self.rec_pill.set_visible(true);
            }
            None => self.rec_pill.set_visible(false),
        }
    }

    /// Whether the live REC indicator is currently visible.
    #[must_use]
    #[allow(dead_code)]
    pub fn recording_visible(&self) -> bool {
        self.rec_pill.is_visible()
    }

    /// Current REC pill label text (e.g. `REC 00:05`).
    #[must_use]
    #[allow(dead_code)]
    pub fn recording_label(&self) -> String {
        self.rec_label.label().to_string()
    }

    /// Called with the `0`-based index of a clicked workspace dot.
    #[allow(dead_code)]
    pub fn set_workspace_click(&self, on_click: impl Fn(usize) + 'static) {
        *self.on_workspace.borrow_mut() = Some(Rc::new(on_click));
    }

    /// Called when the workspace indicator strip is clicked to open Workspace Overview.
    pub fn set_workspace_snap(&self, cb: impl Fn() + 'static) {
        let gesture = gtk::GestureClick::new();
        gesture.set_button(gtk::gdk::BUTTON_MIDDLE);
        gesture.connect_released(move |_, _, _, _| cb());
        self.workspace.add_controller(gesture);
    }

    pub fn set_workspace_overview_click(&self, on_click: impl Fn() + 'static) {
        *self.on_workspace_overview_click.borrow_mut() = Some(Rc::new(on_click));
    }

    /// Called with a discrete workspace ring step from a wheel over the pill.
    pub fn set_workspace_scroll(&self, on_step: impl Fn(isize) + 'static) {
        *self.on_workspace_scroll.borrow_mut() = Some(Rc::new(on_step));
    }

    /// Called with a continuous camera permille while dragging or smooth-scrolling the pill.
    pub fn set_camera_seek(&self, on_seek: impl Fn(u32) + 'static) {
        *self.on_camera_seek.borrow_mut() = Some(Rc::new(on_seek));
    }

    /// Called with a continuous pan delta in logical pixels (same sign as BottomPanel).
    pub fn set_pan_scroll(&self, on_delta: impl Fn(i32) + 'static) {
        *self.on_pan_scroll.borrow_mut() = Some(Rc::new(on_delta));
    }

    /// Called with the new volume percentage after a scroll on the speaker.
    pub fn set_volume_change(&self, on_change: impl Fn(u8) + 'static) {
        *self.on_volume.borrow_mut() = Some(Rc::new(on_change));
    }

    /// Called when the speaker is left-clicked; opens the Audio page.
    pub fn set_audio_click(&self, on_click: impl Fn() + 'static) {
        *self.on_audio_click.borrow_mut() = Some(Rc::new(on_click));
    }

    /// Called when the compact edge-lock button is pressed.
    pub fn set_edge_lock_click(&self, on_click: impl Fn() + 'static) {
        *self.on_edge_lock_click.borrow_mut() = Some(Rc::new(on_click));
    }

    /// Installs the action callback for running-app clicks in the peek island.
    pub fn set_window_activate(&self, on_activate: impl Fn(&TaskbarAction) + 'static) {
        *self.on_window_activate.borrow_mut() = Some(Rc::new(on_activate));
    }

    /// Supplies installed desktop entries so island icons match the panel.
    pub fn set_installed_apps(&self, apps: Vec<DesktopApp>) {
        self.taskbar.borrow_mut().set_apps(apps);
        self.rebuild_apps();
    }

    /// Updates the running-apps strip on the fullscreen peek island.
    pub fn set_windows(&self, windows: Vec<RunningWindow>) {
        self.taskbar.borrow_mut().set_windows(windows);
        self.rebuild_apps();
    }

    fn rebuild_apps(&self) {
        while let Some(child) = self.apps_row.first_child() {
            self.apps_row.remove(&child);
        }
        let (entries, current_ws) = {
            let tb = self.taskbar.borrow();
            let current_ws = tb.active_workspace();
            let entries: Vec<_> = tb.entries().into_iter().filter(|e| e.running()).collect();
            (entries, current_ws)
        };
        let has_apps = !entries.is_empty();
        self.apps_row.set_visible(has_apps);
        self.apps_sep.set_visible(has_apps);
        if !has_apps {
            return;
        }
        for entry in entries {
            let btn = Button::new();
            btn.add_css_class("tupai-indicator");
            btn.add_css_class("tupai-island-app-btn");
            btn.set_valign(Align::Center);
            if entry.focused() {
                btn.add_css_class("tupai-taskbar-focused");
            }
            if entry.minimized() {
                btn.add_css_class("tupai-taskbar-minimized");
            } else if entry.hidden() {
                btn.add_css_class("tupai-taskbar-hidden");
            }

            let icon = app_icon(&entry.icon, 20);
            if let Some(badge_text) = multi_window_badge(entry.windows.len()) {
                let overlay = gtk::Overlay::new();
                overlay.set_child(Some(&icon));
                let badge = Label::new(Some(&badge_text));
                badge.add_css_class("tupai-multi-window-badge");
                badge.set_halign(Align::End);
                badge.set_valign(Align::Start);
                badge.set_can_target(false);
                overlay.add_overlay(&badge);
                btn.set_child(Some(&overlay));
            } else {
                btn.set_child(Some(&icon));
            }

            let off_ws_target = bring_here_target(&entry, current_ws);
            let tooltip = if off_ws_target.is_some() {
                format!("{} — click to focus, Ctrl+click to bring here", entry.name)
            } else {
                entry.name.clone()
            };
            btn.set_tooltip_text(Some(&tooltip));
            btn.update_property(&[gtk::accessible::Property::Label(&entry.name)]);

            let focus_id = entry.primary_window().map(|w| w.id);
            let ctrl_click = gtk::GestureClick::builder().button(1).build();
            ctrl_click.set_propagation_phase(gtk::PropagationPhase::Capture);
            {
                let on_activate = self.on_window_activate.clone();
                ctrl_click.connect_pressed(move |gesture, _, _, _| {
                    if !gesture
                        .current_event_state()
                        .contains(gtk::gdk::ModifierType::CONTROL_MASK)
                    {
                        return;
                    }
                    if let Some(id) = off_ws_target
                        && let Some(cb) = on_activate.borrow().as_ref()
                    {
                        gesture.set_state(gtk::EventSequenceState::Claimed);
                        cb(&TaskbarAction::MoveWindow {
                            id,
                            workspace: current_ws,
                        });
                        cb(&TaskbarAction::Focus(id));
                    }
                });
            }
            btn.add_controller(ctrl_click);

            {
                let on_activate = self.on_window_activate.clone();
                btn.connect_clicked(move |_| {
                    if let Some(id) = focus_id
                        && let Some(cb) = on_activate.borrow().as_ref()
                    {
                        cb(&TaskbarAction::Focus(id));
                    }
                });
            }
            self.apps_row.append(&btn);
        }
    }

    /// Reflects the compositor's fullscreen bottom-edge lock state.
    pub fn set_edge_locked(&self, locked: bool) {
        self.edge_locked.set(locked);
        set_active(&self.edge_button, locked);
        self.edge_hint.set_label(if locked {
            "Unlock edge"
        } else {
            "Lock edge · Super+Shift+I"
        });
        let tip = if locked {
            "Click to restore bottom-edge auto-peek (Super+Shift+I)"
        } else {
            "Click to hide the panel and lock the bottom edge (Super+Shift+I)"
        };
        self.edge_button.set_tooltip_text(Some(tip));
        self.edge_button
            .update_property(&[gtk::accessible::Property::Label(tip)]);
        if locked {
            self.edge_hint.add_css_class("tupai-edge-locked");
        } else {
            self.edge_hint.remove_css_class("tupai-edge-locked");
        }
    }

    /// Whether the fullscreen bottom edge is currently locked.
    #[must_use]
    pub fn edge_locked(&self) -> bool {
        self.edge_locked.get()
    }

    /// Updates the proportional workspace indicator bar from compositor `CameraPos`.
    pub fn set_camera_pos(&self, pos_permille: u32, active: usize, count: usize) {
        let count = count.max(1);
        let active = active.min(count - 1);
        let wrapped = wrap_permille(i64::from(pos_permille), count);
        let prev = self.camera.replace((wrapped, active, count));
        if prev.1 != active {
            self.taskbar.borrow_mut().set_active_workspace(active + 1);
            self.rebuild_apps();
        }
        if prev.2 != count {
            self.workspace_area
                .set_content_width(workspace_track_width(count));
        }
        if prev != (wrapped, active, count) {
            self.workspace_area.queue_draw();
            let tip = format!(
                "Workspace {} of {} (scroll or drag to switch)",
                active + 1,
                count
            );
            self.workspace.set_tooltip_text(Some(&tip));
            self.workspace
                .update_property(&[gtk::accessible::Property::Label(&format!(
                    "Workspace {} of {} — open Workspace Overview",
                    active + 1,
                    count
                ))]);
        }
    }

    fn wire(&self, sidepanel_btn: &Button) {
        {
            let slot = self.on_sidepanel_click.clone();
            sidepanel_btn.connect_clicked(move |_| {
                if let Some(cb) = slot.borrow().as_ref() {
                    cb();
                }
            });
        }
        {
            // Click the speaker to open Audio; scroll over it to step volume.
            // Opening the page is a read-only action and never changes mute.
            let slot = self.on_audio_click.clone();
            self.volume.connect_clicked(move |_| {
                if let Some(cb) = slot.borrow().as_ref() {
                    cb();
                }
            });
            let quick = self.quick.clone();
            let slot = self.on_volume.clone();
            attach_step_scroll(&self.volume, move |step| {
                if let Some(percent) = quick.step_volume(step as f64 * 5.0)
                    && let Some(cb) = slot.borrow().as_ref()
                {
                    cb(percent);
                }
            });
        }
        {
            let slot = self.on_clipboard_click.clone();
            self.clipboard.connect_clicked(move |_| {
                if let Some(cb) = slot.borrow().as_ref() {
                    cb();
                }
            });
        }
        {
            let slot = self.on_edge_lock_click.clone();
            self.edge_button.connect_clicked(move |_| {
                if let Some(cb) = slot.borrow().as_ref() {
                    cb();
                }
            });
        }
        {
            let quick = self.quick.clone();
            self.dnd
                .connect_clicked(move |_| quick.set_dnd(!quick.dnd()));
        }
        {
            let config = self.config.clone();
            self.surface.connect_clicked(move |_| {
                let next = match config.surface_mode() {
                    tupai::SurfaceMode::Transparent => tupai::SurfaceMode::Solid,
                    tupai::SurfaceMode::Solid => tupai::SurfaceMode::Transparent,
                };
                config.set_surface_mode(next);
            });
        }

        // Scrolling anywhere on the island continuously pans workspaces, matching
        // BottomPanel direction and smoothness.
        {
            let slot = self.on_pan_scroll.clone();
            attach_pan_scroll(&self.root, move |delta| {
                if let Some(cb) = slot.borrow().as_ref() {
                    cb(delta);
                }
            });
        }

        // The workspace pill itself mirrors BottomPanel: wheel snaps across the
        // workspace ring, smooth scroll and drag seek the camera continuously,
        // and a plain click toggles Workspace Overview.
        {
            let scroll = gtk::EventControllerScroll::new(
                gtk::EventControllerScrollFlags::VERTICAL
                    | gtk::EventControllerScrollFlags::HORIZONTAL,
            );
            scroll.set_propagation_phase(gtk::PropagationPhase::Bubble);
            let step_slot = self.on_workspace_scroll.clone();
            let seek_slot = self.on_camera_seek.clone();
            let camera = self.camera.clone();
            let area = self.workspace_area.clone();
            let smooth_acc = Rc::new(Cell::new(0.0_f64));
            scroll.connect_scroll(move |controller, dx, dy| {
                let delta = if dx.abs() > dy.abs() { dx } else { dy };
                if delta == 0.0 || !delta.is_finite() {
                    return gtk::glib::Propagation::Proceed;
                }
                if controller.unit() == gtk::gdk::ScrollUnit::Wheel {
                    smooth_acc.set(0.0);
                    if let Some(step) = wheel_step(delta)
                        && let Some(cb) = step_slot.borrow().as_ref()
                    {
                        cb(-step);
                    }
                    return gtk::glib::Propagation::Stop;
                }
                let (pos_permille, active, count) = camera.get();
                let mut acc = smooth_acc.get();
                if let Some(next_permille) =
                    accumulate_pill_seek_permille(&mut acc, pos_permille, count, delta)
                {
                    smooth_acc.set(acc);
                    camera.set((next_permille, active, count));
                    area.queue_draw();
                    if let Some(cb) = seek_slot.borrow().as_ref() {
                        cb(next_permille);
                    }
                } else {
                    smooth_acc.set(acc);
                }
                gtk::glib::Propagation::Stop
            });
            self.workspace.add_controller(scroll);
        }

        {
            let drag = gtk::GestureDrag::new();
            drag.set_button(gtk::gdk::BUTTON_PRIMARY);
            let drag_state: Rc<Cell<Option<(f64, bool)>>> = Rc::new(Cell::new(None));
            {
                let drag_state = drag_state.clone();
                drag.connect_drag_begin(move |_, x, _| {
                    drag_state.set(Some((x, false)));
                });
            }
            {
                let drag_state = drag_state.clone();
                let camera = self.camera.clone();
                let area = self.workspace_area.clone();
                let seek_slot = self.on_camera_seek.clone();
                drag.connect_drag_update(move |_, dx, dy| {
                    let Some((start_x, mut did_drag)) = drag_state.get() else {
                        return;
                    };
                    if !did_drag && dx.hypot(dy) > 3.0 {
                        did_drag = true;
                        drag_state.set(Some((start_x, true)));
                    }
                    if !did_drag {
                        return;
                    }
                    let (_pos, active, count) = camera.get();
                    let width = f64::from(area.width().max(1));
                    let permille = pointer_x_to_permille(start_x + dx, count, width);
                    camera.set((permille, active, count));
                    area.queue_draw();
                    if let Some(cb) = seek_slot.borrow().as_ref() {
                        cb(permille);
                    }
                });
            }
            {
                let drag_state = drag_state.clone();
                let camera = self.camera.clone();
                let area = self.workspace_area.clone();
                let click_slot = self.on_workspace.clone();
                let overview_slot = self.on_workspace_overview_click.clone();
                drag.connect_drag_end(move |_, dx, dy| {
                    let Some((start_x, did_drag)) = drag_state.take() else {
                        return;
                    };
                    if did_drag || dx.hypot(dy) > 3.0 {
                        return;
                    }
                    if let Some(cb) = overview_slot.borrow().as_ref() {
                        cb();
                        return;
                    }
                    let (_pos, _active, count) = camera.get();
                    let width = f64::from(area.width().max(1));
                    let index = pointer_x_to_workspace_index(start_x, count, width);
                    if let Some(cb) = click_slot.borrow().as_ref() {
                        cb(index);
                    }
                });
            }
            self.workspace_area.add_controller(drag);
        }

        // Keep the toggles in step with the shared state and the config.
        // Listeners capture widgets and weak handles, never the island itself:
        // the state owns the listener, so an island capture would be a cycle.
        {
            let weak = self.quick.downgrade();
            let weak_config = self.config.downgrade();
            let volume = self.volume.clone();
            let volume_icon = self.volume_icon.clone();
            let dnd = self.dnd.clone();
            let surface = self.surface.clone();
            self.quick.connect_changed(move || {
                let Some(quick) = weak.upgrade() else {
                    return;
                };
                sync_quick(&quick, &volume, &volume_icon, &dnd);
                if let Some(config) = weak_config.upgrade() {
                    sync_surface(&surface, &config);
                }
            });
        }
        {
            let weak = self.config.downgrade();
            let surface = self.surface.clone();
            self.config.connect_changed(move || {
                if let Some(config) = weak.upgrade() {
                    sync_surface(&surface, &config);
                }
            });
        }

        // The pill follows the shared workspace model.
        {
            let weak = self.pins.downgrade();
            let camera = self.camera.clone();
            let area = self.workspace_area.clone();
            let pill = self.workspace.clone();
            self.pins.connect_changed(move || {
                if let Some(pins) = weak.upgrade() {
                    let count = pins.workspace_count().max(1);
                    let active = pins.workspace().min(count - 1);
                    let (_pos, prev_active, prev_count) = camera.get();
                    if prev_active != active || prev_count != count {
                        camera.set(((active as u32) * 1000, active, count));
                        if prev_count != count {
                            area.set_content_width(workspace_track_width(count));
                        }
                        area.queue_draw();
                        let tip = format!(
                            "Workspace {} of {} (scroll or drag to switch)",
                            active + 1,
                            count
                        );
                        pill.set_tooltip_text(Some(&tip));
                    }
                }
            });
        }
    }

    /// Reflects mute and DND state on the toggle buttons.
    fn sync_quick(&self) {
        sync_quick(&self.quick, &self.volume, &self.volume_icon, &self.dnd);
        sync_surface(&self.surface, &self.config);
    }
}

/// Applies the shared quick state to the island's toggle buttons.
fn sync_quick(quick: &QuickState, volume: &Button, volume_icon: &Image, dnd: &Button) {
    volume_icon.set_icon_name(Some(quick.volume_icon()));
    set_active(volume, !quick.is_muted());
    if quick.is_muted() {
        volume.add_css_class("tupai-audio-mute-active");
        volume.set_tooltip_text(Some("Muted — click for Audio, scroll to change volume"));
    } else {
        volume.remove_css_class("tupai-audio-mute-active");
        volume.set_tooltip_text(Some(&format!(
            "Audio — Volume {}%, scroll to change",
            quick.volume_percent()
        )));
    }
    set_active(dnd, quick.dnd());
}

/// Marks the surface button engaged for the opaque mode and names it.
fn sync_surface(surface: &Button, config: &ShellConfig) {
    let mode = config.surface_mode();
    set_active(surface, mode == tupai::SurfaceMode::Solid);
    surface.set_tooltip_text(Some(&format!("Surface: {}", mode.label())));
}

/// Transient bottom toast for incoming notifications in the fullscreen
/// simulator. Shown by the view and hidden on a timer.
#[derive(Clone)]
pub struct NotificationToast {
    root: GtkBox,
    title: Label,
    body: Label,
    /// Action buttons for the notification on screen, rebuilt per show.
    actions: GtkBox,
    dismissal: Rc<ToastDismissal>,
    timeout_ms: u64,
}

/// Shared by the timer and close button without retaining the widget tree.
#[derive(Default)]
struct ToastDismissal {
    timer: RefCell<Option<gtk::glib::SourceId>>,
    generation: Cell<u64>,
    on_dismiss: RefCell<Option<Rc<dyn Fn()>>>,
}

impl ToastDismissal {
    fn cancel(&self) {
        self.generation.set(self.generation.get().wrapping_add(1));
        if let Some(source) = self.timer.take() {
            source.remove();
        }
        self.on_dismiss.take();
    }

    fn dismiss(&self) {
        let callback = self.on_dismiss.take();
        self.cancel();
        if let Some(callback) = callback {
            callback();
        }
    }
}

impl NotificationToast {
    pub fn new() -> Self {
        let root = glass_box(Orientation::Horizontal, 10, "tupai-notification-toast");
        root.set_halign(Align::Center);

        let icon = Image::from_icon_name("dialog-information-symbolic");
        icon.set_pixel_size(18);
        icon.set_size_request(20, 20);
        icon.set_margin_top(2);
        icon.add_css_class("tupai-dim");
        icon.set_valign(Align::Start);

        let text = GtkBox::new(Orientation::Vertical, 1);
        let title = Label::new(None);
        title.set_halign(Align::Start);
        title.set_ellipsize(gtk::pango::EllipsizeMode::End);
        title.set_max_width_chars(48);
        title.set_xalign(0.0);
        title.add_css_class("tupai-card-title");
        let body = Label::new(None);
        body.set_halign(Align::Start);
        body.set_xalign(0.0);
        body.add_css_class("tupai-dim");
        body.set_ellipsize(gtk::pango::EllipsizeMode::End);
        body.set_max_width_chars(48);
        text.append(&title);
        text.append(&body);

        // Action buttons live in their own row so a notification without
        // actions keeps exactly the old geometry.
        let actions = GtkBox::new(Orientation::Horizontal, 6);
        actions.add_css_class("tupai-notification-actions");
        actions.set_visible(false);
        text.append(&actions);

        let dismissal = Rc::new(ToastDismissal::default());
        let close = crate::shell_ui::icon_button("window-close-symbolic", "Dismiss");
        close.add_css_class("tupai-flat");
        close.add_css_class("tupai-toast-close");
        close.set_valign(Align::Start);
        close.set_focusable(false);
        if let Some(image) = close.child().and_downcast::<Image>() {
            image.set_pixel_size(16);
        }
        let state = dismissal.clone();
        close.connect_clicked(move |_| state.dismiss());

        root.append(&icon);
        root.append(&text);
        root.append(&close);

        Self {
            root,
            title,
            body,
            actions,
            dismissal,
            timeout_ms: 3500,
        }
    }

    pub fn widget(&self) -> &GtkBox {
        &self.root
    }

    /// Shows a toast and schedules auto-dismiss through `on_dismiss`.
    pub fn show(&self, title: &str, body: &str, on_dismiss: impl Fn() + 'static) {
        self.show_with_actions(title, body, &[], |_, _| {}, on_dismiss, self.timeout_ms);
    }

    /// Shows a toast carrying action buttons.
    ///
    /// `on_action` receives `(dbus_id, action_key)`. The toast never takes
    /// focus, so its buttons are clickable without disturbing the focused
    /// window, and it never blocks clicks aimed at the desktop behind it.
    #[allow(clippy::too_many_arguments)]
    pub fn show_with_actions(
        &self,
        title: &str,
        body: &str,
        actions: &[(String, String)],
        on_action: impl Fn(u32, &str) + 'static,
        on_dismiss: impl Fn() + 'static,
        timeout_ms: u64,
    ) {
        self.title.set_label(title);
        self.body.set_label(body);
        self.cancel();
        self.dismissal.on_dismiss.replace(Some(Rc::new(on_dismiss)));

        while let Some(child) = self.actions.first_child() {
            self.actions.remove(&child);
        }
        self.actions.set_visible(!actions.is_empty());
        let on_action = std::rc::Rc::new(on_action);
        for (key, label) in actions {
            let button = gtk::Button::with_label(label);
            button.add_css_class("tupai-notification-action");
            let key = key.clone();
            let on_action = on_action.clone();
            button.connect_clicked(move |_| on_action(0, &key));
            self.actions.append(&button);
        }

        let state = self.dismissal.clone();
        let generation = state.generation.get();
        let source = gtk::glib::timeout_add_local_once(
            std::time::Duration::from_millis(timeout_ms),
            move || {
                if state.generation.get() == generation {
                    // The one-shot source is already firing, so don't remove it.
                    state.timer.take();
                    state.dismiss();
                }
            },
        );
        self.dismissal.timer.replace(Some(source));
    }

    /// Stops the pending dismissal (toast hidden manually).
    pub fn cancel(&self) {
        self.dismissal.cancel();
    }
}

impl Default for NotificationToast {
    fn default() -> Self {
        Self::new()
    }
}

/// Transient volume OSD pill shown when scrolling the panel speaker icon.
#[derive(Clone)]
pub struct VolumeOsd {
    root: GtkBox,
    icon: Image,
    bar: gtk::ProgressBar,
    value: Label,
    timer: Rc<RefCell<Option<gtk::glib::SourceId>>>,
    /// Identifies the current timeout; a stale callback must not clear a newer slot.
    generation: Rc<Cell<u64>>,
}

impl VolumeOsd {
    pub fn new() -> Self {
        let root = glass_box(Orientation::Horizontal, 10, "tupai-volume-osd");
        root.set_halign(Align::Center);
        root.set_can_target(false);

        let icon = Image::from_icon_name("audio-volume-high-symbolic");
        let bar = gtk::ProgressBar::new();
        bar.add_css_class("tupai-osd-bar");
        bar.set_valign(Align::Center);
        bar.set_size_request(110, -1);

        let value = Label::new(Some("72%"));
        value.add_css_class("tupai-caption");
        value.set_width_chars(5);
        value.set_xalign(1.0);

        root.append(&icon);
        root.append(&bar);
        root.append(&value);

        Self {
            root,
            icon,
            bar,
            value,
            timer: Rc::new(RefCell::new(None)),
            generation: Rc::new(Cell::new(0)),
        }
    }

    pub fn widget(&self) -> &GtkBox {
        &self.root
    }

    #[allow(dead_code)]
    pub fn show(&self, icon_name: &str, percent: u8, on_dismiss: impl Fn() + 'static) {
        self.show_state(
            icon_name,
            &format!("{percent}%"),
            f64::from(percent) / 100.0,
            on_dismiss,
        );
    }

    /// Shows any icon + short label OSD (brightness, microphone mute, …).
    pub fn show_state(
        &self,
        icon_name: &str,
        text: &str,
        fraction: f64,
        on_dismiss: impl Fn() + 'static,
    ) {
        self.icon.set_icon_name(Some(icon_name));
        self.bar.set_fraction(fraction.clamp(0.0, 1.0));
        self.value.set_label(text);
        self.cancel();
        let generation = self.generation.get();
        let timer = self.timer.clone();
        let slot_generation = self.generation.clone();
        let source =
            gtk::glib::timeout_add_local_once(std::time::Duration::from_millis(1200), move || {
                if slot_generation.get() != generation {
                    return;
                }
                *timer.borrow_mut() = None;
                on_dismiss();
            });
        *self.timer.borrow_mut() = Some(source);
    }

    pub fn cancel(&self) {
        self.generation.set(self.generation.get().wrapping_add(1));
        if let Some(source) = self.timer.borrow_mut().take() {
            source.remove();
        }
    }
}

/// Flat icon button carrying a symbolic icon as its child.
fn flat_button(icon: &str, tooltip: &str) -> Button {
    let button = Button::new();
    button.add_css_class("tupai-indicator");
    button.add_css_class("tupai-island-toggle");
    button.set_valign(Align::Center);
    button.set_child(Some(&Image::from_icon_name(icon)));
    button.set_tooltip_text(Some(tooltip));
    button.update_property(&[gtk::accessible::Property::Label(tooltip)]);
    button
}

/// Marks a quick toggle as engaged.
fn set_active(button: &Button, active: bool) {
    if active {
        button.add_css_class("tupai-island-active");
    } else {
        button.remove_css_class("tupai-island-active");
    }
}

fn separator() -> GtkBox {
    let line = GtkBox::new(Orientation::Vertical, 0);
    line.add_css_class("tupai-island-separator");
    line.set_size_request(1, 14);
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Walks the island's real widget tree and collects every tooltip.
    fn tooltips(widget: &gtk::Widget, out: &mut Vec<String>) {
        if let Some(tooltip) = widget.tooltip_text() {
            out.push(tooltip.to_string());
        }
        let mut child = widget.first_child();
        while let Some(current) = child {
            tooltips(&current, out);
            child = current.next_sibling();
        }
    }

    /// Builds a real island; skipped when no display server is reachable.
    ///
    /// Called only from `#[gtk::test]` functions, which run on GTK's exclusive
    /// test thread; initialising GTK from a plain `#[test]` would race them.
    fn island() -> Option<FullscreenIsland> {
        Some(FullscreenIsland::new(
            &Clock::new(),
            QuickState::new(),
            ShellConfig::new(),
            PinState::new(Vec::new()),
        ))
    }

    /// The fullscreen island reuses BottomPanel's numberless workspace pill.
    #[gtk::test]
    fn fullscreen_island_uses_numberless_workspace_pill() {
        let _gtk = crate::gtk_test_lock::lock();
        let Some(island) = island() else {
            return;
        };
        let mut numbered = 0;
        let mut tracks = 0;
        fn walk(widget: &gtk::Widget, numbered: &mut usize, tracks: &mut usize) {
            if widget.has_css_class("tupai-island-ws") {
                *numbered += 1;
            }
            if widget.has_css_class("tupai-workspace-track") {
                *tracks += 1;
            }
            let mut child = widget.first_child();
            while let Some(current) = child {
                walk(&current, numbered, tracks);
                child = current.next_sibling();
            }
        }
        walk(island.widget().upcast_ref(), &mut numbered, &mut tracks);
        assert_eq!(numbered, 0, "numbered workspace buttons are gone");
        assert_eq!(tracks, 1, "one proportional workspace track is drawn");
        assert_eq!(island.workspace_area.content_height(), 14);
        assert!(island.workspace_area.content_width() >= 48);
    }

    /// The fullscreen island is the bar a user reaches for mid-task.
    ///
    /// Wi-Fi deliberately lives in the panel tray and in `Super` Quick
    /// Settings; its slot went to Clipboard History.
    #[gtk::test]
    fn fullscreen_island_hosts_clipboard_but_not_wifi() {
        // GTK initialisation is process-global: serialise against the other
        // GTK tests in this binary.
        let _gtk = crate::gtk_test_lock::lock();
        let Some(island) = island() else {
            return;
        };
        let mut found = Vec::new();
        tooltips(island.widget().upcast_ref(), &mut found);
        let joined = found.join("\n");
        assert!(
            found.iter().any(|tip| tip.contains("Clipboard")),
            "the island must offer Clipboard History: {joined}"
        );
        assert!(
            found.iter().any(|tip| tip.contains("Super+V")),
            "the clipboard shortcut has to be discoverable: {joined}"
        );
        assert!(
            found.iter().any(|tip| tip.contains("Volume")),
            "the volume control is required: {joined}"
        );
        assert!(
            found.iter().any(|tip| tip.contains("Do Not Disturb")),
            "the DND toggle is required: {joined}"
        );
        assert!(
            found.iter().any(|tip| tip.contains("Surface")),
            "the surface-mode toggle is required: {joined}"
        );
        assert!(
            found.iter().any(|tip| tip.starts_with("Workspace")),
            "the workspace switcher is required: {joined}"
        );
        assert!(
            found.iter().any(|tip| tip.contains("Side Panel")),
            "the side panel trigger is required: {joined}"
        );
        assert!(
            !found.iter().any(|tip| tip.contains("Wi-Fi")),
            "Wi-Fi belongs to the tray, not the island: {joined}"
        );
    }

    #[gtk::test]
    fn speaker_left_click_opens_audio_without_touching_mute() {
        let _gtk = crate::gtk_test_lock::lock();
        let Some(island) = island() else {
            return;
        };
        let quick = island.quick.clone();
        let opened = Rc::new(Cell::new(0));
        let count = opened.clone();
        island.set_audio_click(move || count.set(count.get() + 1));

        assert!(!quick.is_muted());
        island.volume.emit_clicked();
        assert_eq!(opened.get(), 1, "the speaker click must open Audio");
        assert!(
            !quick.is_muted(),
            "opening Audio is a read-only action, never a mute toggle"
        );
    }

    #[gtk::test]
    fn edge_lock_control_updates_hint_and_sends_click() {
        let _gtk = crate::gtk_test_lock::lock();
        let Some(island) = island() else {
            return;
        };
        assert_eq!(
            island.edge_hint.label().as_str(),
            "Lock edge · Super+Shift+I"
        );
        assert!(!island.edge_locked());

        let clicks = Rc::new(Cell::new(0));
        let count = clicks.clone();
        island.set_edge_lock_click(move || count.set(count.get() + 1));
        island.edge_button.emit_clicked();
        assert_eq!(clicks.get(), 1);

        island.set_edge_locked(true);
        assert!(island.edge_locked());
        assert_eq!(island.edge_hint.label().as_str(), "Unlock edge");
        assert!(island.edge_button.has_css_class("tupai-island-active"));
        assert!(
            island
                .edge_button
                .tooltip_text()
                .is_some_and(|tip| tip.contains("Super+Shift+I")),
            "locked tooltip must keep the shortcut discoverable"
        );

        island.set_edge_locked(false);
        assert!(!island.edge_locked());
        assert_eq!(
            island.edge_hint.label().as_str(),
            "Lock edge · Super+Shift+I"
        );
        assert!(!island.edge_button.has_css_class("tupai-island-active"));
    }

    #[gtk::test]
    fn island_rec_pill_tracks_live_recording_state() {
        let _gtk = crate::gtk_test_lock::lock();
        let Some(island) = island() else {
            return;
        };
        assert!(!island.recording_visible(), "hidden while idle");
        island.set_recording(Some(5));
        assert!(island.recording_visible(), "visible while recording");
        assert_eq!(island.recording_label(), "REC 00:05");
        island.set_recording(None);
        assert!(!island.recording_visible(), "hidden again after stop");
    }

    /// Pumps the default GLib context until `done` is true or five seconds pass.
    fn pump_until(done: impl Fn() -> bool) -> bool {
        let context = gtk::glib::MainContext::default();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !done() && std::time::Instant::now() < deadline {
            while context.pending() {
                let _ = context.iteration(false);
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        done()
    }

    #[gtk::test]
    fn closing_toast_dismisses_only_the_current_notification_once() {
        let _gtk = crate::gtk_test_lock::lock();
        let toast = NotificationToast::new();
        let calls = Rc::new(Cell::new(0));
        let count = calls.clone();
        toast.show("Old", "", || panic!("replaced toast dismissed"));
        toast.show("Current", "", move || count.set(count.get() + 1));

        let close = toast.widget().last_child().and_downcast::<Button>().unwrap();
        close.emit_clicked();
        assert_eq!(calls.get(), 1);
        assert!(toast.dismissal.timer.borrow().is_none());
        close.emit_clicked();
        assert_eq!(calls.get(), 1);
    }

    /// A one-shot toast timer that already fired must have cleared its slot so
    /// a later `cancel()` cannot double-remove the destroyed GLib source.
    #[gtk::test]
    fn cancelling_a_fired_toast_timer_does_not_panic() {
        let _gtk = crate::gtk_test_lock::lock();
        let toast = NotificationToast::new();
        let dismissed = Rc::new(Cell::new(false));
        let flag = dismissed.clone();
        toast.show_with_actions("Test", "body", &[], |_, _| {}, move || flag.set(true), 5);
        assert!(
            pump_until(|| dismissed.get()),
            "the one-shot toast timeout must fire"
        );
        assert!(
            toast.dismissal.timer.borrow().is_none(),
            "the fired timer must clear its stored SourceId"
        );
        toast.cancel();
        toast.cancel();
    }

    /// The volume OSD timer has the same obligation: clear on fire, then a
    /// `cancel()` after the fact is a no-op instead of a stale remove.
    #[gtk::test]
    fn cancelling_a_fired_osd_timer_does_not_panic() {
        let _gtk = crate::gtk_test_lock::lock();
        let osd = VolumeOsd::new();
        let dismissed = Rc::new(Cell::new(false));
        let flag = dismissed.clone();
        osd.show("audio-volume-high-symbolic", 50, move || flag.set(true));
        assert!(
            pump_until(|| dismissed.get()),
            "the one-shot OSD timeout must fire"
        );
        assert!(
            osd.timer.borrow().is_none(),
            "the fired timer must clear its stored SourceId"
        );
        osd.cancel();
        osd.cancel();
    }

    #[gtk::test]
    fn notification_badge_never_shifts_island_neighbors() {
        let _gtk = crate::gtk_test_lock::lock();
        let Some(island) = island() else {
            return;
        };
        let window = gtk::Window::new();
        window.set_default_size(900, 80);
        window.set_child(Some(island.widget()));
        window.present();
        let context = gtk::glib::MainContext::default();
        let pump = || {
            for _ in 0..4 {
                while context.pending() {
                    let _ = context.iteration(false);
                }
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
        };
        pump();
        let root: gtk::Widget = island.widget().clone().upcast();
        let mut baseline: Option<(
            (i32, i32, i32, i32),
            (f32, f32, f32, f32),
            (f32, f32, f32, f32),
        )> = None;
        for count in [0usize, 1, 9, 10, 99, 100, 0] {
            island.set_badge(count);
            pump();
            assert_eq!(island.badge.is_visible(), count > 0, "count={count}");
            let expected = if count > 99 {
                "99+".to_string()
            } else {
                count.to_string()
            };
            assert_eq!(island.badge.label().as_str(), expected.as_str());
            assert!(!island.badge.can_target());
            if count == 100 {
                assert!(
                    island
                        .sidepanel_button
                        .tooltip_text()
                        .is_some_and(|tip| tip.contains("100")),
                    "accessible trigger label must keep the real count"
                );
            }
            let measure = root.measure(gtk::Orientation::Horizontal, -1);
            let workspace = island
                .workspace
                .compute_bounds(&root)
                .expect("workspace bounds");
            let sidepanel = island
                .sidepanel_button
                .compute_bounds(&root)
                .expect("sidepanel bounds");
            let snapshot = (
                measure,
                (
                    workspace.x(),
                    workspace.y(),
                    workspace.width(),
                    workspace.height(),
                ),
                (
                    sidepanel.x(),
                    sidepanel.y(),
                    sidepanel.width(),
                    sidepanel.height(),
                ),
            );
            if let Some(base) = baseline {
                assert_eq!(
                    snapshot, base,
                    "island neighbor geometry moved at count={count}"
                );
            } else {
                baseline = Some(snapshot);
            }
        }
        window.destroy();
    }
}
