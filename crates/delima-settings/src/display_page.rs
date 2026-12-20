//! Display page: monitor modes, scale, placement, and hardware capabilities.
//!
//! Communicates live with `delima-compositor` via [`CompositorBridge`]
//! (`RequestMonitors` / `ApplyMonitor`). When running mocked or outside a live
//! compositor session, shows a clearly labelled read-only local fallback.

use std::cell::{Cell, RefCell};
use std::path::Path;
use std::rc::Rc;
use std::sync::mpsc::{self, TryRecvError};
use std::time::Duration;

use delima_ipc::{HardwareCapsRecord, MonitorMode, MonitorRecord};
use delima_settings::ipc::{BridgeStatus, CompositorBridge, fallback_monitors};
use delima_settings::overlay_config::{self, OverlayConfig, OverlayCorner, OverlayMode};
use delima_system::Command as SystemCommand;
use delima_system::backlight::{self, ExternalMonitorBrightness};
use gtk::prelude::*;
use gtk::{
    Align, Box as GtkBox, Button, CheckButton, DropDown, Label, Orientation, Scale, SpinButton,
    StringList,
};
use tupai::{TupaiCard, TupaiSwitch, style};

use crate::ui::{card, heading, key_value, label, padded, row};

/// Supported display scale presets (`label`, `scale_milli`).
const SCALE_PRESETS: [(&str, u32); 4] = [
    ("100%", 1000),
    ("125%", 1250),
    ("150%", 1500),
    ("200%", 2000),
];

/// Shown instead of sliders when no controllable display brightness exists.
pub(crate) const NO_BRIGHTNESS_MESSAGE: &str =
    "Brightness adjustment is not supported on this display or hardware.";
/// Shown instead of sliders when brightness probing is disabled in a mock run.
pub(crate) const MOCK_BRIGHTNESS_MESSAGE: &str =
    "Mocked run: live brightness hardware probing is disabled.";

/// Slider debounce so a drag coalesces into one DDC/CI transaction.
const BRIGHTNESS_DEBOUNCE: Duration = Duration::from_millis(120);
/// Main-loop poll interval for brightness worker threads.
const BRIGHTNESS_POLL: Duration = Duration::from_millis(40);

/// Builds the Display page.
pub(crate) fn build(bridge: &CompositorBridge) -> GtkBox {
    let page = padded();
    heading(
        &page,
        "Monitor resolution, refresh rate, scale, layout and DRM/KMS hardware capabilities.",
    );

    let state = Rc::new(DisplayPage::new(bridge.clone()));
    page.append(state.banner_card.widget());
    page.append(state.monitors_card.widget());
    page.append(brightness_card().widget());
    page.append(overlay_card(&overlay_config::default_path()).widget());
    page.append(state.caps_card.widget());

    state.refresh_from_bridge();
    if bridge.is_live() {
        bridge.request_monitors();
    }

    {
        let state = Rc::clone(&state);
        bridge.connect_monitors_changed(move || {
            state.refresh_from_bridge();
        });
    }
    {
        let state = Rc::clone(&state);
        bridge.connect_status_changed(move |_| {
            state.refresh_from_bridge();
        });
    }

    page
}

struct DisplayPage {
    bridge: CompositorBridge,
    banner_card: TupaiCard,
    banner_label: Label,
    monitors_card: TupaiCard,
    output_list: GtkBox,
    arrangement_label: Label,
    selected_title: Label,
    enabled_switch: TupaiSwitch,
    enabled_hint: Label,
    mode_dropdown: DropDown,
    scale_radios: Vec<(u32, CheckButton)>,
    x_spin: SpinButton,
    y_spin: SpinButton,
    place_left_btn: Button,
    place_right_btn: Button,
    apply_btn: Button,
    refresh_btn: Button,
    status_label: Label,
    caps_card: TupaiCard,
    caps_rows: GtkBox,
    monitors: RefCell<Vec<MonitorRecord>>,
    selected_connector: RefCell<Option<String>>,
    displayed_modes: RefCell<Vec<MonitorMode>>,
    syncing: Cell<bool>,
}

impl DisplayPage {
    fn new(bridge: CompositorBridge) -> Self {
        let banner_card = card("Display Backend", None);
        let banner_label = label("", Some("tupai-caption"));
        banner_card.add(&banner_label);

        let monitors_card = card(
            "Monitors",
            Some(
                "Select an output to configure its mode, scale, and logical position. \
                 Apply persists to ~/.config/delima/monitors.conf and updates live.",
            ),
        );

        let output_list = GtkBox::new(Orientation::Vertical, 6);
        monitors_card.add(&output_list);

        let arrangement_label = label("", Some("tupai-caption"));
        monitors_card.add(&arrangement_label);

        let editor = GtkBox::new(Orientation::Vertical, 10);
        editor.add_css_class("tupai-card");

        let selected_title = label("Selected Output", Some("tupai-card-title"));
        editor.append(&selected_title);

        let enabled_row = GtkBox::new(Orientation::Horizontal, 8);
        enabled_row.set_halign(Align::Fill);
        let enabled_title = label("Output Enabled", None);
        enabled_title.set_wrap(false);
        enabled_title.set_hexpand(true);
        enabled_row.append(&enabled_title);
        let enabled_switch = TupaiSwitch::with_active(true);
        enabled_row.append(enabled_switch.widget());
        editor.append(&enabled_row);

        let enabled_hint = label("", Some("tupai-caption"));
        editor.append(&enabled_hint);

        let mode_row = GtkBox::new(Orientation::Vertical, 4);
        mode_row.append(&label("Resolution & Refresh Rate", Some("tupai-caption")));
        let mode_dropdown = DropDown::from_strings(&["—"]);
        mode_dropdown.set_hexpand(true);
        mode_row.append(&mode_dropdown);
        editor.append(&mode_row);

        let scale_row_box = GtkBox::new(Orientation::Vertical, 4);
        scale_row_box.append(&label("Display Scale", Some("tupai-caption")));
        let scale_group = row(12);
        let mut scale_radios = Vec::with_capacity(SCALE_PRESETS.len());
        for (text, milli) in SCALE_PRESETS {
            let radio = CheckButton::with_label(text);
            radio.set_halign(Align::Start);
            if let Some((_, first)) = scale_radios.first() {
                radio.set_group(Some(first));
            }
            scale_group.append(&radio);
            scale_radios.push((milli, radio));
        }
        scale_row_box.append(&scale_group);
        editor.append(&scale_row_box);

        let pos_section = GtkBox::new(Orientation::Vertical, 6);
        pos_section.append(&label(
            "Position & Multi-Monitor Placement",
            Some("tupai-caption"),
        ));
        let coords = row(10);
        coords.append(&label("X", Some("tupai-popover-key")));
        let x_spin = SpinButton::with_range(-16384.0, 16384.0, 1.0);
        x_spin.set_digits(0);
        x_spin.set_width_chars(6);
        coords.append(&x_spin);

        coords.append(&label("Y", Some("tupai-popover-key")));
        let y_spin = SpinButton::with_range(-16384.0, 16384.0, 1.0);
        y_spin.set_digits(0);
        y_spin.set_width_chars(6);
        coords.append(&y_spin);
        pos_section.append(&coords);

        let place_row = row(8);
        let place_left_btn = Button::with_label("Place Primary Left (0, 0)");
        place_left_btn.add_css_class(style::FLAT);
        let place_right_btn = Button::with_label("Place Right of Other");
        place_right_btn.add_css_class(style::FLAT);
        place_row.append(&place_left_btn);
        place_row.append(&place_right_btn);
        pos_section.append(&place_row);
        editor.append(&pos_section);

        let actions = row(8);
        let apply_btn = Button::with_label("Apply");
        apply_btn.add_css_class(style::PRIMARY);
        let refresh_btn = Button::with_label("Refresh");
        refresh_btn.add_css_class(style::SECONDARY);
        actions.append(&apply_btn);
        actions.append(&refresh_btn);
        editor.append(&actions);

        let status_label = label("", Some("tupai-caption"));
        editor.append(&status_label);

        monitors_card.add(&editor);

        let caps_card = card(
            "Hardware Capabilities",
            Some("Live DRM/KMS or nested backend capabilities reported by delima-compositor."),
        );
        let caps_rows = GtkBox::new(Orientation::Vertical, 6);
        caps_card.add(&caps_rows);

        Self {
            bridge,
            banner_card,
            banner_label,
            monitors_card,
            output_list,
            arrangement_label,
            selected_title,
            enabled_switch,
            enabled_hint,
            mode_dropdown,
            scale_radios,
            x_spin,
            y_spin,
            place_left_btn,
            place_right_btn,
            apply_btn,
            refresh_btn,
            status_label,
            caps_card,
            caps_rows,
            monitors: RefCell::new(Vec::new()),
            selected_connector: RefCell::new(None),
            displayed_modes: RefCell::new(Vec::new()),
            syncing: Cell::new(false),
        }
    }

    fn refresh_from_bridge(self: &Rc<Self>) {
        let status = self.bridge.status();
        let (monitors, caps) = if self.bridge.is_live() {
            let live_monitors = self.bridge.monitors();
            let live_caps = self.bridge.hardware_caps();
            if live_monitors.is_empty() {
                let (fb_mon, fb_caps) = fallback_monitors(false);
                (fb_mon, live_caps.unwrap_or(fb_caps))
            } else {
                let (_, fb_caps) = fallback_monitors(false);
                (live_monitors, live_caps.unwrap_or(fb_caps))
            }
        } else {
            fallback_monitors(status == BridgeStatus::Mocked)
        };

        self.banner_label.set_label(&banner_text(status, &caps));
        self.banner_card
            .widget()
            .set_visible(banner_visible(status, &caps));

        *self.monitors.borrow_mut() = monitors.clone();
        let mut selected = self.selected_connector.borrow().clone();
        if selected
            .as_deref()
            .is_none_or(|name| !monitors.iter().any(|m| m.connector == name))
        {
            selected = monitors.first().map(|m| m.connector.clone());
            *self.selected_connector.borrow_mut() = selected.clone();
        }

        self.render_output_list(&monitors, selected.as_deref());
        self.render_arrangement(&monitors);
        self.populate_editor(
            monitors
                .iter()
                .find(|m| Some(m.connector.as_str()) == selected.as_deref()),
            &monitors,
        );
        self.render_caps(&caps);
        self.wire_actions_once();
    }

    fn wire_actions_once(self: &Rc<Self>) {
        // Guard against connecting signals more than once across refreshes by
        // using widget object data.
        if self.apply_btn.tooltip_text().is_some() {
            return;
        }
        self.apply_btn.set_tooltip_text(Some(
            "Apply mode, scale, and placement to delima-compositor",
        ));
        self.refresh_btn
            .set_tooltip_text(Some("Re-query monitors and hardware capabilities"));

        {
            let this = Rc::clone(self);
            self.place_left_btn.connect_clicked(move |_| {
                this.x_spin.set_value(0.0);
                this.y_spin.set_value(0.0);
                this.status_label
                    .set_label("Position set to (0, 0); click Apply to commit.");
            });
        }

        {
            let this = Rc::clone(self);
            self.place_right_btn.connect_clicked(move |_| {
                let monitors = this.monitors.borrow();
                let selected = this.selected_connector.borrow();
                let right_edge = right_of_others(&monitors, selected.as_deref());
                this.x_spin.set_value(f64::from(right_edge));
                this.y_spin.set_value(0.0);
                this.status_label.set_label(&format!(
                    "Position set to ({right_edge}, 0); click Apply to commit."
                ));
            });
        }

        {
            let this = Rc::clone(self);
            self.apply_btn.connect_clicked(move |_| {
                this.on_apply();
            });
        }

        {
            let this = Rc::clone(self);
            self.refresh_btn.connect_clicked(move |_| {
                if this.bridge.status() == BridgeStatus::Mocked {
                    this.status_label
                        .set_label("Mocked run: showing sample output data.");
                    return;
                }
                if !this.bridge.is_live() {
                    this.bridge.reconnect();
                }
                if this.bridge.request_monitors() {
                    this.status_label
                        .set_label("Requested live monitor snapshot from compositor…");
                } else {
                    this.status_label
                        .set_label("Compositor socket not reachable; showing read-only fallback.");
                }
            });
        }
    }

    fn render_output_list(self: &Rc<Self>, monitors: &[MonitorRecord], selected: Option<&str>) {
        clear_box(&self.output_list);
        for mon in monitors {
            let is_selected = selected == Some(mon.connector.as_str());
            let item = GtkBox::new(Orientation::Horizontal, 10);
            item.add_css_class("tupai-card");

            let info = GtkBox::new(Orientation::Vertical, 2);
            info.set_hexpand(true);

            let title_text = if mon.make_model.is_empty() {
                mon.connector.clone()
            } else {
                format!("{} · {}", mon.connector, mon.make_model)
            };
            info.append(&label(&title_text, Some("tupai-value")));

            let summary = if mon.enabled {
                format!(
                    "{} × {} @ {:.2} Hz · {}% · ({}, {})",
                    mon.width,
                    mon.height,
                    f64::from(mon.refresh_mhz) / 1000.0,
                    mon.scale_milli / 10,
                    mon.x,
                    mon.y,
                )
            } else {
                format!("Disabled · ({}, {})", mon.x, mon.y)
            };
            info.append(&label(&summary, Some("tupai-caption")));
            item.append(&info);

            let select_btn = Button::with_label(if is_selected { "Selected" } else { "Select" });
            select_btn.set_valign(Align::Center);
            if is_selected {
                select_btn.add_css_class(style::PRIMARY);
            } else {
                select_btn.add_css_class(style::SECONDARY);
            }
            let this = Rc::clone(self);
            let connector = mon.connector.clone();
            select_btn.connect_clicked(move |_| {
                *this.selected_connector.borrow_mut() = Some(connector.clone());
                let monitors = this.monitors.borrow().clone();
                this.render_output_list(&monitors, Some(&connector));
                this.populate_editor(
                    monitors.iter().find(|m| m.connector == connector),
                    &monitors,
                );
            });
            item.append(&select_btn);
            self.output_list.append(&item);
        }
    }

    fn render_arrangement(&self, monitors: &[MonitorRecord]) {
        if monitors.len() <= 1 {
            self.arrangement_label
                .set_label("Single output detected; multi-monitor placement unlocks when 2+ outputs are active.");
            return;
        }
        let mut ordered: Vec<&MonitorRecord> = monitors.iter().filter(|m| m.enabled).collect();
        ordered.sort_by_key(|m| (m.x, m.y));
        if ordered.is_empty() {
            self.arrangement_label.set_label("No enabled outputs.");
            return;
        }
        let chain = ordered
            .iter()
            .map(|m| format!("{} ({}, {})", m.connector, m.x, m.y))
            .collect::<Vec<_>>()
            .join("  →  ");
        self.arrangement_label
            .set_label(&format!("Left-to-right layout: {chain}"));
    }

    fn populate_editor(&self, selected: Option<&MonitorRecord>, all: &[MonitorRecord]) {
        self.syncing.set(true);
        let live = self.bridge.is_live();

        let Some(mon) = selected else {
            self.selected_title.set_label("No output selected");
            self.enabled_switch.widget().set_sensitive(false);
            self.mode_dropdown.set_sensitive(false);
            self.x_spin.set_sensitive(false);
            self.y_spin.set_sensitive(false);
            self.place_left_btn.set_sensitive(false);
            self.place_right_btn.set_sensitive(false);
            self.apply_btn.set_sensitive(false);
            self.syncing.set(false);
            return;
        };

        self.selected_title
            .set_label(&format!("Configure {}", mon.connector));
        self.enabled_switch.set_active(mon.enabled);

        let can_disable = can_disable_output(all, &mon.connector);
        let switch_sensitive = live && (!mon.enabled || can_disable);
        self.enabled_switch.widget().set_sensitive(switch_sensitive);
        if !can_disable && mon.enabled {
            self.enabled_hint.set_label(
                "At least one output must remain enabled (last active display cannot be turned off).",
            );
        } else {
            self.enabled_hint.set_label("");
        }

        let modes = sorted_modes(mon);
        let highest_key = modes.first().map(|m| (m.width, m.height, m.refresh_mhz));
        let labels: Vec<String> = modes
            .iter()
            .map(|m| {
                let is_highest = highest_key == Some((m.width, m.height, m.refresh_mhz));
                format_mode_label(m, is_highest)
            })
            .collect();
        let refs: Vec<&str> = labels.iter().map(String::as_str).collect();
        let model = StringList::new(&refs);
        self.mode_dropdown.set_model(Some(&model));

        let active_idx = modes
            .iter()
            .position(|m| {
                m.width == mon.width && m.height == mon.height && m.refresh_mhz == mon.refresh_mhz
            })
            .unwrap_or(0);
        self.mode_dropdown.set_selected(active_idx as u32);
        *self.displayed_modes.borrow_mut() = modes;

        let nearest_scale = nearest_scale_preset(mon.scale_milli);
        for (milli, radio) in &self.scale_radios {
            radio.set_active(*milli == nearest_scale);
            radio.set_sensitive(live);
        }

        self.x_spin.set_value(f64::from(mon.x));
        self.y_spin.set_value(f64::from(mon.y));

        self.mode_dropdown.set_sensitive(live);
        self.x_spin.set_sensitive(live);
        self.y_spin.set_sensitive(live);
        let multi = all.len() > 1;
        self.place_left_btn.set_sensitive(live && multi);
        self.place_right_btn.set_sensitive(live && multi);
        self.apply_btn.set_sensitive(live);

        if !live {
            self.status_label.set_label(match self.bridge.status() {
                BridgeStatus::Mocked => "Mocked run: read-only sample display configuration.",
                BridgeStatus::Disconnected => {
                    "Compositor socket unavailable: read-only fallback (start inside delima-compositor to apply)."
                }
                BridgeStatus::Connected => "",
            });
        } else if self.status_label.text().contains("fallback")
            || self.status_label.text().contains("Mocked")
        {
            self.status_label.set_label("");
        }

        self.syncing.set(false);
    }

    fn on_apply(&self) {
        if self.syncing.get() || !self.bridge.is_live() {
            return;
        }
        let Some(connector) = self.selected_connector.borrow().clone() else {
            return;
        };
        let enabled = self.enabled_switch.is_active();
        if !enabled && !can_disable_output(&self.monitors.borrow(), &connector) {
            self.status_label
                .set_label("Refused: cannot disable the last active output.");
            self.enabled_switch.set_active(true);
            return;
        }
        let modes = self.displayed_modes.borrow();
        let idx = self.mode_dropdown.selected() as usize;
        let Some(mode) = modes.get(idx).cloned() else {
            return;
        };
        let scale_milli = self
            .scale_radios
            .iter()
            .find(|(_, radio)| radio.is_active())
            .map_or(1000, |(milli, _)| *milli);
        let x = self.x_spin.value().round() as i32;
        let y = self.y_spin.value().round() as i32;

        if self.bridge.apply_monitor(
            connector.clone(),
            enabled,
            mode.width,
            mode.height,
            mode.refresh_mhz,
            scale_milli,
            x,
            y,
        ) {
            self.status_label.set_label(&format!(
                "Applied {connector}: {}×{} @ {:.2} Hz ({}% at {x}, {y}) and saved monitors.conf.",
                mode.width,
                mode.height,
                f64::from(mode.refresh_mhz) / 1000.0,
                scale_milli / 10,
            ));
        } else {
            self.status_label
                .set_label("Failed to send ApplyMonitor to compositor.");
        }
    }

    fn render_caps(&self, caps: &HardwareCapsRecord) {
        clear_box(&self.caps_rows);
        let backend_label = match caps.backend.as_str() {
            "drm" => "DRM/KMS",
            "winit" => "Winit (Nested)",
            "mock" => "Mocked Sample",
            "offline" => "Offline Fallback",
            other => other,
        };
        self.caps_rows.append(&key_value("Backend", backend_label));
        self.caps_rows.append(&key_value(
            "GPU Node",
            if caps.gpu_node.is_empty() {
                "—"
            } else {
                &caps.gpu_node
            },
        ));
        self.caps_rows.append(&key_value(
            "Render Node",
            if caps.render_node.is_empty() {
                "—"
            } else {
                &caps.render_node
            },
        ));
        self.caps_rows
            .append(&key_value("Atomic KMS", yes_no(caps.atomic)));
        self.caps_rows
            .append(&key_value("Hardware Cursor", yes_no(caps.hardware_cursor)));
        self.caps_rows
            .append(&key_value("Direct Scanout", yes_no(caps.direct_scanout)));
        self.caps_rows.append(&key_value(
            "DMABUF",
            if caps.dmabuf {
                "Supported"
            } else {
                "Unavailable"
            },
        ));
        self.caps_rows.append(&key_value(
            "Planes",
            &format!(
                "{} overlay · {} cursor",
                caps.overlay_planes, caps.cursor_planes
            ),
        ));
        self.caps_rows
            .append(&key_value("Format Modifiers", &caps.modifiers.to_string()));
    }
}

/// Snapshot of internal and external controllable display brightness.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct BrightnessSnapshot {
    /// Internal panel backlight from sysfs, when present.
    pub(crate) internal: Option<backlight::Backlight>,
    /// Whether `brightnessctl` can actually write the internal device.
    pub(crate) internal_controllable: bool,
    /// External DDC/CI monitors with readable VCP 10 brightness.
    pub(crate) external: Vec<ExternalMonitorBrightness>,
    /// Mock mode disables all live brightness probing and controls.
    pub(crate) mocked: bool,
}

/// Backend targeted by one brightness slider.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum BrightnessTarget {
    /// Internal sysfs backlight, written through `brightnessctl`.
    Internal { device: String, max: u64 },
    /// External monitor, written through `ddcutil setvcp 10`.
    External { display_num: u32 },
}

/// Display-ready state for one brightness row.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct BrightnessRowSpec {
    pub(crate) target: BrightnessTarget,
    pub(crate) title: String,
    pub(crate) subtitle: String,
    pub(crate) percent: u8,
    pub(crate) adjustable: bool,
}

/// Probes brightness devices on the host.
///
/// Mock runs return an empty snapshot so the UI never draws fake controls.
fn probe_brightness_snapshot() -> BrightnessSnapshot {
    if delima_system::mock() {
        return BrightnessSnapshot {
            mocked: true,
            ..BrightnessSnapshot::default()
        };
    }
    let probed = backlight::probe();
    let internal = probed.is_present().then_some(probed);
    let internal_controllable = internal.is_some() && backlight::can_control();
    let external = backlight::probe_external();
    BrightnessSnapshot {
        internal,
        internal_controllable,
        external,
        mocked: false,
    }
}

/// Converts a snapshot into display rows, hiding everything under mock.
pub(crate) fn brightness_rows(snapshot: &BrightnessSnapshot) -> Vec<BrightnessRowSpec> {
    if snapshot.mocked {
        return Vec::new();
    }
    let mut rows = Vec::new();
    if let Some(internal) = &snapshot.internal
        && internal.is_present()
    {
        rows.push(BrightnessRowSpec {
            target: BrightnessTarget::Internal {
                device: internal.device.clone(),
                max: internal.max_brightness,
            },
            title: format!("Internal Panel ({})", internal.device),
            subtitle: if snapshot.internal_controllable {
                "sysfs backlight".to_string()
            } else {
                "Read-only: brightnessctl is required to change this slider.".to_string()
            },
            percent: internal.percent().round().clamp(0.0, 100.0) as u8,
            adjustable: snapshot.internal_controllable,
        });
    }
    for monitor in &snapshot.external {
        if monitor.max == 0 {
            continue;
        }
        rows.push(BrightnessRowSpec {
            target: BrightnessTarget::External {
                display_num: monitor.display_num,
            },
            title: external_monitor_title(monitor),
            subtitle: if monitor.bus.is_empty() {
                "DDC/CI monitor".to_string()
            } else {
                format!("DDC/CI · {}", monitor.bus)
            },
            percent: monitor.percent().round().clamp(0.0, 100.0) as u8,
            adjustable: true,
        });
    }
    rows
}

fn external_monitor_title(monitor: &ExternalMonitorBrightness) -> String {
    let model = if monitor.model.is_empty() {
        "External Monitor"
    } else {
        monitor.model.as_str()
    };
    let location = match monitor.connector.as_deref() {
        Some(connector) if !connector.is_empty() => connector.to_string(),
        _ if !monitor.bus.is_empty() => monitor.bus.clone(),
        _ => format!("Display {}", monitor.display_num),
    };
    format!("{model} · {location} (Display {})", monitor.display_num)
}

/// Builds the Display Brightness card with background probing and debounced
/// worker-thread writes.
fn brightness_card() -> TupaiCard {
    let card = card(
        "Display Brightness",
        Some(
            "Internal panel backlight and external DDC/CI monitors. \
             External monitors require ddcutil and /dev/i2c-* access.",
        ),
    );
    let list = GtkBox::new(Orientation::Vertical, 10);
    card.add(&list);

    let notice = label("", Some("tupai-caption"));
    notice.set_wrap(true);
    notice.set_visible(false);
    card.add(&notice);

    let status = label("", Some("tupai-caption"));
    card.add(&status);

    let actions = row(8);
    let refresh_btn = Button::with_label("Refresh Brightness Devices");
    refresh_btn.add_css_class(style::SECONDARY);
    refresh_btn.set_tooltip_text(Some("Re-detect internal and DDC/CI displays"));
    actions.append(&refresh_btn);
    card.add(&actions);

    let generation = Rc::new(Cell::new(0u64));
    status.set_label("Detecting controllable display brightness…");
    spawn_brightness_probe(
        list.clone(),
        actions.clone(),
        notice.clone(),
        status.clone(),
        refresh_btn.clone(),
        Rc::clone(&generation),
    );
    {
        let list = list.clone();
        let actions = actions.clone();
        let notice = notice.clone();
        let status = status.clone();
        let refresh_for_click = refresh_btn.clone();
        let generation = Rc::clone(&generation);
        refresh_btn.connect_clicked(move |_| {
            spawn_brightness_probe(
                list.clone(),
                actions.clone(),
                notice.clone(),
                status.clone(),
                refresh_for_click.clone(),
                Rc::clone(&generation),
            );
        });
    }
    card
}

/// Runs the probe off the GTK main thread and renders the result back on it.
fn spawn_brightness_probe(
    list: GtkBox,
    actions: GtkBox,
    notice: Label,
    status: Label,
    refresh_btn: Button,
    generation: Rc<Cell<u64>>,
) {
    let current_generation = generation.get().wrapping_add(1);
    generation.set(current_generation);
    refresh_btn.set_sensitive(false);
    status.set_label("Detecting controllable display brightness…");
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = sender.send(probe_brightness_snapshot());
    });
    gtk::glib::timeout_add_local(BRIGHTNESS_POLL, move || match receiver.try_recv() {
        Ok(snapshot) => {
            if generation.get() != current_generation {
                return gtk::glib::ControlFlow::Break;
            }
            render_brightness_snapshot(&list, &actions, &notice, &status, &snapshot);
            refresh_btn.set_sensitive(true);
            gtk::glib::ControlFlow::Break
        }
        Err(TryRecvError::Empty) => gtk::glib::ControlFlow::Continue,
        Err(TryRecvError::Disconnected) => {
            if generation.get() == current_generation {
                status.set_label("Brightness detection was interrupted.");
                refresh_btn.set_sensitive(true);
            }
            gtk::glib::ControlFlow::Break
        }
    });
}

/// Replaces the brightness rows, or explains why no sliders are shown.
fn render_brightness_snapshot(
    list: &GtkBox,
    actions: &GtkBox,
    notice: &Label,
    status: &Label,
    snapshot: &BrightnessSnapshot,
) {
    clear_box(list);
    let rows = brightness_rows(snapshot);
    if rows.is_empty() {
        list.set_visible(false);
        actions.set_visible(false);
        notice.set_visible(true);
        notice.set_label(if snapshot.mocked {
            MOCK_BRIGHTNESS_MESSAGE
        } else {
            NO_BRIGHTNESS_MESSAGE
        });
        status.set_label("");
        return;
    }
    list.set_visible(true);
    actions.set_visible(true);
    notice.set_visible(false);
    notice.set_label("");
    for row in rows {
        list.append(&brightness_row(row, status));
    }
    status.set_label("");
}

fn brightness_row(spec: BrightnessRowSpec, status: &Label) -> GtkBox {
    let container = GtkBox::new(Orientation::Vertical, 4);
    let header = row(8);
    let title = label(&spec.title, Some("tupai-value"));
    title.set_hexpand(true);
    let percent = label(&format!("{}%", spec.percent), Some("tupai-caption"));
    percent.set_width_chars(5);
    percent.set_xalign(1.0);
    header.append(&title);
    header.append(&percent);
    container.append(&header);
    if !spec.subtitle.is_empty() {
        container.append(&label(&spec.subtitle, Some("tupai-caption")));
    }

    let scale = Scale::with_range(Orientation::Horizontal, 0.0, 100.0, 1.0);
    scale.set_value(f64::from(spec.percent));
    scale.set_hexpand(true);
    scale.set_draw_value(false);
    scale.set_round_digits(0);
    scale.update_property(&[gtk::accessible::Property::Label(&format!(
        "{} brightness",
        spec.title
    ))]);
    scale.set_sensitive(spec.adjustable);
    container.append(&scale);

    let generation = Rc::new(Cell::new(0u64));
    let pending_value = Rc::new(Cell::new(spec.percent));
    let target = spec.target;
    let adjustable = spec.adjustable;
    let status = status.clone();
    let title_text = spec.title;
    scale.connect_value_changed(move |scale| {
        let value = scale.value().round().clamp(0.0, 100.0) as u8;
        percent.set_label(&format!("{value}%"));
        if !adjustable {
            return;
        }
        pending_value.set(value);
        let next_generation = generation.get().wrapping_add(1);
        generation.set(next_generation);
        let generation = Rc::clone(&generation);
        let pending_value = Rc::clone(&pending_value);
        let target = target.clone();
        let status = status.clone();
        let title_text = title_text.clone();
        gtk::glib::timeout_add_local_once(BRIGHTNESS_DEBOUNCE, move || {
            if generation.get() != next_generation {
                return;
            }
            let value = pending_value.get();
            let Some(command) = brightness_set_command(&target, value) else {
                status.set_label(
                    "Brightness control unavailable (requires ddcutil and /dev/i2c-* permissions).",
                );
                return;
            };
            run_brightness_command(command, format!("{title_text} to {value}%"), status);
        });
    });
    container
}

/// Builds the host command for one brightness change.
pub(crate) fn brightness_set_command(
    target: &BrightnessTarget,
    percent: u8,
) -> Option<SystemCommand> {
    let percent = u32::from(percent.min(100));
    match target {
        BrightnessTarget::External { display_num } => {
            backlight::setvcp_command(*display_num, percent)
        }
        BrightnessTarget::Internal { device, max } => {
            if *max == 0 {
                return None;
            }
            let raw = ((f64::from(percent) / 100.0) * *max as f64).round() as u64;
            backlight::set_command(device, raw.min(*max))
        }
    }
}

/// Runs `setvcp`/`brightnessctl` on a worker thread and reports back on the
/// main loop, so slow I2C transactions never freeze the settings window.
fn run_brightness_command(command: SystemCommand, description: String, status: Label) {
    status.set_label(&format!("Setting {description}…"));
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let result = std::process::Command::new(command.program)
            .args(&command.args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .output()
            .map_err(|error| error.to_string())
            .and_then(|output| {
                if output.status.success() {
                    Ok(())
                } else {
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    let message = stderr.trim();
                    Err(if message.is_empty() {
                        format!("exited with {}", output.status)
                    } else {
                        message.to_string()
                    })
                }
            });
        let _ = sender.send(result);
    });
    let status_for_poll = status.clone();
    gtk::glib::timeout_add_local(BRIGHTNESS_POLL, move || match receiver.try_recv() {
        Ok(Ok(())) => {
            status_for_poll.set_label(&format!("Updated {description}."));
            gtk::glib::ControlFlow::Break
        }
        Ok(Err(error)) => {
            status_for_poll.set_label(&format!("Could not update {description}: {error}"));
            gtk::glib::ControlFlow::Break
        }
        Err(TryRecvError::Empty) => gtk::glib::ControlFlow::Continue,
        Err(TryRecvError::Disconnected) => {
            status_for_poll.set_label("Brightness update was interrupted.");
            gtk::glib::ControlFlow::Break
        }
    });
}

/// Whether the backend notice is shown.
///
/// A live compositor with real DRM/KMS or nested backend capabilities is
/// healthy, so the notice stays out of the way; mocked, disconnected and
/// fallback capability records show it as a clear diagnostic banner.
fn banner_visible(status: BridgeStatus, caps: &HardwareCapsRecord) -> bool {
    match status {
        BridgeStatus::Connected => {
            let backend = caps.backend.as_str();
            backend.is_empty() || matches!(backend, "mock" | "offline")
        }
        BridgeStatus::Mocked | BridgeStatus::Disconnected => true,
    }
}

/// Performance Overlay (FPS HUD) card: mode and corner, persisted to
/// `~/.config/delima/overlay.conf` for delima-compositor to read live.
fn overlay_card(path: &Path) -> TupaiCard {
    let loaded = OverlayConfig::load_from(path);
    let card = card(
        "Performance Overlay (FPS)",
        Some(
            "Live compositor HUD showing FPS, frametime and 1% low. \
             Zero compositor overhead while Off.",
        ),
    );
    let current = Rc::new(RefCell::new(loaded));

    let mode_box = GtkBox::new(Orientation::Vertical, 4);
    mode_box.append(&label("Mode", Some("tupai-caption")));
    let mode_labels: Vec<&str> = OverlayMode::ALL.iter().map(|mode| mode.label()).collect();
    let mode_dropdown = DropDown::from_strings(&mode_labels);
    mode_dropdown.set_halign(Align::Start);
    mode_dropdown.set_selected(loaded.mode.index());
    mode_box.append(&mode_dropdown);
    card.add(&mode_box);

    let corner_box = GtkBox::new(Orientation::Vertical, 4);
    corner_box.append(&label("Corner", Some("tupai-caption")));
    let corner_labels: Vec<&str> = OverlayCorner::ALL
        .iter()
        .map(|corner| corner.label())
        .collect();
    let corner_dropdown = DropDown::from_strings(&corner_labels);
    corner_dropdown.set_halign(Align::Start);
    corner_dropdown.set_selected(loaded.corner.index());
    corner_dropdown.set_sensitive(loaded.mode != OverlayMode::Off);
    corner_box.append(&corner_dropdown);
    card.add(&corner_box);

    {
        let current = Rc::clone(&current);
        let corner_dropdown = corner_dropdown.clone();
        let path = path.to_path_buf();
        mode_dropdown.connect_selected_notify(move |dropdown| {
            let mode = OverlayMode::ALL
                .get(dropdown.selected() as usize)
                .copied()
                .unwrap_or_default();
            corner_dropdown.set_sensitive(mode != OverlayMode::Off);
            let mut config = current.borrow_mut();
            if config.mode == mode {
                return;
            }
            config.mode = mode;
            if let Err(error) = config.save_to(&path) {
                eprintln!("Could not save {}: {error}", path.display());
            }
        });
    }
    {
        let current = Rc::clone(&current);
        let path = path.to_path_buf();
        corner_dropdown.connect_selected_notify(move |dropdown| {
            let corner = OverlayCorner::ALL
                .get(dropdown.selected() as usize)
                .copied()
                .unwrap_or_default();
            let mut config = current.borrow_mut();
            if config.corner == corner {
                return;
            }
            config.corner = corner;
            if let Err(error) = config.save_to(&path) {
                eprintln!("Could not save {}: {error}", path.display());
            }
        });
    }

    card
}

fn banner_text(status: BridgeStatus, caps: &HardwareCapsRecord) -> String {
    match status {
        BridgeStatus::Connected => format!(
            "Connected to delima-compositor ({} backend).",
            match caps.backend.as_str() {
                "drm" => "DRM/KMS bare-metal",
                "winit" => "Winit nested",
                other => other,
            }
        ),
        BridgeStatus::Mocked => {
            "Mocked run: compositor IPC disabled; showing sample read-only display data.".into()
        }
        BridgeStatus::Disconnected => {
            "Compositor IPC socket not reachable; showing read-only fallback display data.".into()
        }
    }
}

fn yes_no(value: bool) -> &'static str {
    if value { "Supported" } else { "No" }
}

/// Returns `true` only when at least one *other* monitor in `monitors` is enabled.
pub(crate) fn can_disable_output(monitors: &[MonitorRecord], connector: &str) -> bool {
    monitors
        .iter()
        .any(|mon| mon.connector != connector && mon.enabled)
}

/// Sorts modes cleanly by area descending, refresh descending, and preferred first.
pub(crate) fn sorted_modes(record: &MonitorRecord) -> Vec<MonitorMode> {
    let mut modes = record.modes.clone();
    if modes.is_empty() && record.width > 0 && record.height > 0 {
        modes.push(MonitorMode {
            width: record.width,
            height: record.height,
            refresh_mhz: record.refresh_mhz,
            preferred: true,
        });
    }
    modes.sort_by(|a, b| {
        let area_a = u64::from(a.width) * u64::from(a.height);
        let area_b = u64::from(b.width) * u64::from(b.height);
        area_b
            .cmp(&area_a)
            .then_with(|| b.refresh_mhz.cmp(&a.refresh_mhz))
            .then_with(|| b.preferred.cmp(&a.preferred))
    });
    let mut deduped: Vec<MonitorMode> = Vec::with_capacity(modes.len());
    for mode in modes {
        if let Some(prev) = deduped.last_mut()
            && prev.width == mode.width
            && prev.height == mode.height
            && prev.refresh_mhz == mode.refresh_mhz
        {
            prev.preferred |= mode.preferred;
            continue;
        }
        deduped.push(mode);
    }
    deduped
}

/// Formats one mode entry for the resolution/refresh dropdown.
pub(crate) fn format_mode_label(mode: &MonitorMode, is_highest: bool) -> String {
    let hz = f64::from(mode.refresh_mhz) / 1000.0;
    let base = format!("{} × {} @ {hz:.2} Hz", mode.width, mode.height);
    match (mode.preferred, is_highest) {
        (true, _) => format!("{base} (Preferred)"),
        (false, true) => format!("{base} (Highest)"),
        (false, false) => base,
    }
}

/// Maps any `scale_milli` to the nearest supported preset (`1000`/`1250`/`1500`/`2000`).
pub(crate) fn nearest_scale_preset(scale_milli: u32) -> u32 {
    SCALE_PRESETS
        .iter()
        .map(|(_, milli)| *milli)
        .min_by_key(|milli| milli.abs_diff(scale_milli))
        .unwrap_or(1000)
}

/// Computes the right-edge X coordinate after all other enabled monitors.
pub(crate) fn right_of_others(monitors: &[MonitorRecord], selected: Option<&str>) -> i32 {
    monitors
        .iter()
        .filter(|mon| mon.enabled && Some(mon.connector.as_str()) != selected)
        .map(|mon| {
            let scale = (f64::from(mon.scale_milli.max(250)) / 1000.0).max(0.25);
            let logical_w = (f64::from(mon.width) / scale).round() as i32;
            mon.x + logical_w.max(1)
        })
        .max()
        .unwrap_or(0)
}

fn clear_box(container: &GtkBox) {
    while let Some(child) = container.first_child() {
        container.remove(&child);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn sample_monitor(connector: &str, enabled: bool, x: i32) -> MonitorRecord {
        MonitorRecord {
            connector: connector.into(),
            make_model: "Test Panel".into(),
            enabled,
            width: 1920,
            height: 1080,
            refresh_mhz: 60_000,
            scale_milli: 1000,
            x,
            y: 0,
            physical_mm: (520, 290),
            modes: vec![
                MonitorMode {
                    width: 1280,
                    height: 720,
                    refresh_mhz: 60_000,
                    preferred: false,
                },
                MonitorMode {
                    width: 2560,
                    height: 1440,
                    refresh_mhz: 144_000,
                    preferred: false,
                },
                MonitorMode {
                    width: 1920,
                    height: 1080,
                    refresh_mhz: 60_000,
                    preferred: true,
                },
                MonitorMode {
                    width: 2560,
                    height: 1440,
                    refresh_mhz: 144_000,
                    preferred: false,
                },
            ],
        }
    }

    #[test]
    fn cannot_disable_last_active_output() {
        let single = vec![sample_monitor("eDP-1", true, 0)];
        assert!(!can_disable_output(&single, "eDP-1"));

        let dual_one_off = vec![
            sample_monitor("eDP-1", true, 0),
            sample_monitor("HDMI-A-1", false, 1920),
        ];
        assert!(!can_disable_output(&dual_one_off, "eDP-1"));
        assert!(can_disable_output(&dual_one_off, "HDMI-A-1"));

        let dual_both_on = vec![
            sample_monitor("eDP-1", true, 0),
            sample_monitor("HDMI-A-1", true, 1920),
        ];
        assert!(can_disable_output(&dual_both_on, "eDP-1"));
        assert!(can_disable_output(&dual_both_on, "HDMI-A-1"));
    }

    #[test]
    fn modes_sort_highest_first_and_deduplicate_with_tags() {
        let mon = sample_monitor("DP-1", true, 0);
        let modes = sorted_modes(&mon);
        assert_eq!(modes.len(), 3);
        assert_eq!((modes[0].width, modes[0].height), (2560, 1440));
        assert_eq!((modes[1].width, modes[1].height), (1920, 1080));
        assert!(modes[1].preferred);
        assert_eq!((modes[2].width, modes[2].height), (1280, 720));

        assert!(format_mode_label(&modes[0], true).contains("(Highest)"));
        assert!(format_mode_label(&modes[1], false).contains("(Preferred)"));
        assert_eq!(format_mode_label(&modes[2], false), "1280 × 720 @ 60.00 Hz");
    }

    #[test]
    fn scale_presets_and_right_of_others_compute_cleanly() {
        assert_eq!(nearest_scale_preset(1000), 1000);
        assert_eq!(nearest_scale_preset(1250), 1250);
        assert_eq!(nearest_scale_preset(1480), 1500);
        assert_eq!(nearest_scale_preset(2100), 2000);

        let mut first = sample_monitor("eDP-1", true, 0);
        first.scale_milli = 1500; // 1920 / 1.5 = 1280
        let second = sample_monitor("HDMI-A-1", true, 1280);
        assert_eq!(right_of_others(&[first, second], Some("HDMI-A-1")), 1280);
    }

    #[test]
    fn backend_banner_hides_for_a_healthy_live_compositor_only() {
        let mut caps = fallback_monitors(false).1;
        caps.backend = "drm".into();
        assert!(!banner_visible(BridgeStatus::Connected, &caps));
        caps.backend = "winit".into();
        assert!(!banner_visible(BridgeStatus::Connected, &caps));

        caps.backend = "mock".into();
        assert!(banner_visible(BridgeStatus::Connected, &caps));
        caps.backend = "offline".into();
        assert!(banner_visible(BridgeStatus::Connected, &caps));
        caps.backend = String::new();
        assert!(banner_visible(BridgeStatus::Connected, &caps));

        caps.backend = "drm".into();
        assert!(banner_visible(BridgeStatus::Mocked, &caps));
        assert!(banner_visible(BridgeStatus::Disconnected, &caps));
    }

    #[gtk::test]
    fn display_banner_is_visible_in_offline_fallback() {
        if gtk::init().is_err() || gtk::gdk::Display::default().is_none() {
            return;
        }
        let bridge = CompositorBridge::connect_to(PathBuf::from("/tmp/nonexistent-delima.sock"));
        let state = Rc::new(DisplayPage::new(bridge));
        state.refresh_from_bridge();
        assert!(state.banner_card.widget().is_visible());
        assert!(state.banner_label.text().contains("socket not reachable"));
    }

    #[gtk::test]
    fn overlay_card_persists_mode_and_disables_corner_when_off() {
        if gtk::init().is_err() || gtk::gdk::Display::default().is_none() {
            return;
        }
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default();
        let path = std::env::temp_dir().join(format!(
            "delima-settings-overlay-card-{}-{unique}.conf",
            std::process::id()
        ));
        let card = overlay_card(&path);

        fn dropdowns(widget: &gtk::Widget, found: &mut Vec<DropDown>) {
            if let Some(dropdown) = widget.downcast_ref::<DropDown>() {
                found.push(dropdown.clone());
            }
            let mut child = widget.first_child();
            while let Some(current) = child {
                dropdowns(&current, found);
                child = current.next_sibling();
            }
        }
        let mut found = Vec::new();
        dropdowns(card.widget().upcast_ref(), &mut found);
        assert_eq!(found.len(), 2, "mode and corner selectors");
        let (mode, corner) = (&found[0], &found[1]);
        assert_eq!(mode.selected(), 0, "defaults to Off");
        assert!(!corner.is_sensitive(), "corner is disabled while Off");

        mode.set_selected(1);
        assert!(corner.is_sensitive(), "Compact enables corner selection");
        corner.set_selected(3);
        let saved = OverlayConfig::load_from(&path);
        assert_eq!(saved.mode, OverlayMode::Compact);
        assert_eq!(saved.corner, OverlayCorner::BottomRight);

        mode.set_selected(0);
        assert!(!corner.is_sensitive());
        let saved = OverlayConfig::load_from(&path);
        assert_eq!(saved.mode, OverlayMode::Off);
        assert_eq!(saved.corner, OverlayCorner::BottomRight);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn brightness_rows_report_percentages_and_hide_under_mock() {
        let snapshot = BrightnessSnapshot {
            internal: Some(backlight::Backlight {
                device: "intel_backlight".into(),
                brightness: 400,
                max_brightness: 1000,
            }),
            internal_controllable: false,
            external: vec![ExternalMonitorBrightness {
                display_num: 1,
                bus: "/dev/i2c-7".into(),
                model: "DEL:AE123".into(),
                connector: Some("HDMI-A-1".into()),
                current: 60,
                max: 100,
            }],
            mocked: false,
        };
        let rows = brightness_rows(&snapshot);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].percent, 40);
        assert!(!rows[0].adjustable);
        assert_eq!(rows[1].percent, 60);
        assert!(rows[1].adjustable);
        assert!(rows[1].title.contains("DEL:AE123"));
        assert!(rows[1].title.contains("HDMI-A-1"));

        let mocked = BrightnessSnapshot {
            mocked: true,
            ..snapshot
        };
        assert!(brightness_rows(&mocked).is_empty());
        assert_eq!(
            NO_BRIGHTNESS_MESSAGE,
            "Brightness adjustment is not supported on this display or hardware."
        );
        assert!(!NO_BRIGHTNESS_MESSAGE.contains("ddcutil"));
        assert!(!NO_BRIGHTNESS_MESSAGE.contains("i2c"));
    }

    fn collect_scales(widget: &gtk::Widget, found: &mut Vec<Scale>) {
        if let Some(scale) = widget.downcast_ref::<Scale>() {
            found.push(scale.clone());
        }
        let mut child = widget.first_child();
        while let Some(current) = child {
            collect_scales(&current, found);
            child = current.next_sibling();
        }
    }

    fn collect_labels(widget: &gtk::Widget, found: &mut Vec<String>) {
        if let Some(label) = widget.downcast_ref::<Label>() {
            found.push(label.text().to_string());
        }
        let mut child = widget.first_child();
        while let Some(current) = child {
            collect_labels(&current, found);
            child = current.next_sibling();
        }
    }

    #[gtk::test]
    fn brightness_card_renders_sliders_or_a_clear_empty_state() {
        if gtk::init().is_err() || gtk::gdk::Display::default().is_none() {
            return;
        }
        let list = GtkBox::new(Orientation::Vertical, 6);
        let actions = row(8);
        actions.append(&Button::with_label("Refresh Brightness Devices"));
        let notice = label("", Some("tupai-caption"));
        let status = label("", Some("tupai-caption"));
        let snapshot = BrightnessSnapshot {
            internal: Some(backlight::Backlight {
                device: "intel_backlight".into(),
                brightness: 400,
                max_brightness: 1000,
            }),
            internal_controllable: false,
            external: vec![ExternalMonitorBrightness {
                display_num: 2,
                bus: "/dev/i2c-9".into(),
                model: "GBT:2702".into(),
                connector: None,
                current: 60,
                max: 100,
            }],
            mocked: false,
        };
        render_brightness_snapshot(&list, &actions, &notice, &status, &snapshot);

        assert!(list.is_visible());
        assert!(actions.is_visible());
        assert!(!notice.is_visible());
        let mut scales = Vec::new();
        collect_scales(list.upcast_ref(), &mut scales);
        assert_eq!(scales.len(), 2);
        assert!((scales[0].value() - 40.0).abs() < 0.5);
        assert!((scales[1].value() - 60.0).abs() < 0.5);
        assert!(!scales[0].is_sensitive(), "uncontrollable internal is read-only");
        assert!(scales[1].is_sensitive(), "detected external monitor is adjustable");

        let mut labels = Vec::new();
        collect_labels(list.upcast_ref(), &mut labels);
        assert!(labels.iter().any(|text| text == "40%"));
        assert!(labels.iter().any(|text| text == "60%"));
        assert!(labels.iter().any(|text| text.contains("GBT:2702")));

        // Programmatically moving the read-only slider updates its readout
        // without scheduling a host command.
        scales[0].set_value(25.0);
        let mut labels = Vec::new();
        collect_labels(list.upcast_ref(), &mut labels);
        assert!(labels.iter().any(|text| text == "25%"));

        let mocked = BrightnessSnapshot {
            mocked: true,
            ..snapshot
        };
        render_brightness_snapshot(&list, &actions, &notice, &status, &mocked);
        let mut scales = Vec::new();
        collect_scales(list.upcast_ref(), &mut scales);
        assert!(scales.is_empty(), "mock run shows no fake sliders");
        assert!(!list.is_visible());
        assert!(!actions.is_visible());
        assert!(notice.is_visible());
        assert_eq!(notice.text(), MOCK_BRIGHTNESS_MESSAGE);
        assert!(status.text().is_empty());

        let unsupported = BrightnessSnapshot {
            mocked: false,
            ..BrightnessSnapshot::default()
        };
        render_brightness_snapshot(&list, &actions, &notice, &status, &unsupported);
        let mut scales = Vec::new();
        collect_scales(list.upcast_ref(), &mut scales);
        assert!(scales.is_empty());
        assert!(!list.is_visible(), "empty slider list is hidden");
        assert!(!actions.is_visible(), "brightness actions are hidden");
        assert!(notice.is_visible());
        assert_eq!(notice.text(), NO_BRIGHTNESS_MESSAGE);
        assert!(status.text().is_empty());
    }

    #[gtk::test]
    fn display_page_builds_and_renders_offline_cleanly() {
        if gtk::init().is_err() || gtk::gdk::Display::default().is_none() {
            return;
        }
        let bridge = CompositorBridge::connect_to(PathBuf::from("/tmp/nonexistent-delima.sock"));
        let widget = build(&bridge);
        assert!(widget.first_child().is_some());

        let window = gtk::Window::new();
        window.set_default_size(640, 520);
        window.set_child(Some(&widget));
        window.present();
        let context = gtk::glib::MainContext::default();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let mut rendered = false;
        while std::time::Instant::now() < deadline {
            while context.pending() {
                let _ = context.iteration(false);
            }
            if widget.is_mapped()
                && widget.width() > 0
                && let height = widget.height()
                && height > 0
            {
                let paintable = gtk::WidgetPaintable::new(Some(&widget));
                let snapshot = gtk::Snapshot::new();
                paintable.snapshot(&snapshot, f64::from(widget.width()), f64::from(height));
                if snapshot.to_node().is_some() {
                    rendered = true;
                    break;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        if widget.is_mapped() && widget.width() > 0 && widget.height() > 0 {
            assert!(rendered, "the page must produce a render node");
        }
        window.close();
    }
}
