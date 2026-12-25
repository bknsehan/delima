//! Gamepad & Controller page: live device scan, `gamepad.conf` control-mode
//! settings, and the shared OSK controller trigger in `quick.conf`.

use std::cell::{Cell, RefCell};
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use gtk::prelude::*;
use gtk::{Align, Box as GtkBox, Button, DropDown, Orientation, SpinButton, StringList};
use tupai::TupaiSwitch;
use tupai::i18n::tr;

use crate::ui::{card, heading, key_value, label, padded, row};

const SYSFS_INPUT_ROOT: &str = "/sys/class/input";

const ABS_X: usize = 0x00;
const ABS_Y: usize = 0x01;
const BTN_SOUTH: usize = 0x130;
const BTN_TOOL_PEN: usize = 0x140;
const BTN_STYLUS: usize = 0x14b;
const INPUT_PROP_POINTER: usize = 0x00;
const INPUT_PROP_DIRECT: usize = 0x01;

const CURVES: [(&str, &str); 3] = [
    ("linear", "Linear"),
    ("quadratic", "Quadratic"),
    ("cubic", "Cubic"),
];

const ACTIONS: [(&str, &str); 13] = [
    ("none", "None"),
    ("left_click", "Left click"),
    ("right_click", "Right click"),
    ("middle_click", "Middle click"),
    ("scroll_up", "Scroll up"),
    ("scroll_down", "Scroll down"),
    ("page_up", "Page up"),
    ("page_down", "Page down"),
    ("arrow_up", "Arrow up"),
    ("arrow_down", "Arrow down"),
    ("arrow_left", "Arrow left"),
    ("arrow_right", "Arrow right"),
    ("exit_control", "Exit control"),
];

const MAPPED_BUTTONS: [(&str, &str, &str); 7] = [
    ("south", "A / Cross", "left_click"),
    ("east", "B / Circle", "right_click"),
    ("west", "X / Square", "scroll_up"),
    ("north", "Y / Triangle", "middle_click"),
    ("lb", "LB / L1", "page_up"),
    ("rb", "RB / R1", "page_down"),
    ("select", "Select / Back", "exit_control"),
];

const OSK_BUTTONS: [(&str, &str); 15] = [
    ("select", "Select / Back"),
    ("start", "Start / Menu"),
    ("south", "A / Cross"),
    ("east", "B / Circle"),
    ("west", "X / Square"),
    ("north", "Y / Triangle"),
    ("lb", "LB / L1"),
    ("rb", "RB / R1"),
    ("lt", "LT / L2"),
    ("rt", "RT / R2"),
    ("dpad_up", "D-pad Up"),
    ("dpad_down", "D-pad Down"),
    ("dpad_left", "D-pad Left"),
    ("dpad_right", "D-pad Right"),
    ("left_stick", "Left Stick Click"),
];

const OSK_MOUSE_BUTTONS: [(&str, &str); 5] = [
    ("left", "osk.binding.mouse.left"),
    ("middle", "osk.binding.mouse.middle"),
    ("right", "osk.binding.mouse.right"),
    ("side", "osk.binding.mouse.side"),
    ("extra", "osk.binding.mouse.extra"),
];

const OSK_TABLET_BUTTONS: [(&str, &str); 2] = [
    ("barrel1", "osk.binding.tablet.barrel1"),
    ("barrel2", "osk.binding.tablet.barrel2"),
];

#[derive(Clone, Debug, PartialEq, Eq)]
struct DetectedController {
    event: String,
    name: String,
    vendor: String,
    product: String,
    status: Result<(), &'static str>,
}

#[derive(Clone, Debug, PartialEq)]
struct GamepadConf {
    deadzone: f64,
    navigation_deadzone: f64,
    curve: String,
    pointer_speed: f64,
    scroll_rate_hz: f64,
    key_rate_hz: f64,
    bindings: Vec<(&'static str, String)>,
}

impl Default for GamepadConf {
    fn default() -> Self {
        Self {
            deadzone: 0.15,
            navigation_deadzone: 0.50,
            curve: "quadratic".to_string(),
            pointer_speed: 800.0,
            scroll_rate_hz: 12.0,
            key_rate_hz: 12.0,
            bindings: MAPPED_BUTTONS
                .iter()
                .map(|(key, _, default)| (*key, (*default).to_string()))
                .collect(),
        }
    }
}

impl GamepadConf {
    fn parse(text: &str) -> Self {
        let mut conf = Self::default();
        for raw in text.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
                continue;
            }
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            let key = k.trim().to_ascii_lowercase().replace(['-', ' '], "_");
            let val = v.trim();
            match key.as_str() {
                "deadzone" => {
                    if let Ok(n) = val.parse::<f64>()
                        && n.is_finite()
                        && (0.0..=1.0).contains(&n)
                    {
                        conf.deadzone = n;
                    }
                }
                "navigation_deadzone" => {
                    if let Ok(n) = val.parse::<f64>()
                        && n.is_finite()
                        && (0.0..=1.0).contains(&n)
                    {
                        conf.navigation_deadzone = n;
                    }
                }
                "curve" => {
                    let norm = val.to_ascii_lowercase();
                    if CURVES.iter().any(|(id, _)| *id == norm) {
                        conf.curve = norm;
                    } else if norm == "quad" || norm == "2" {
                        conf.curve = "quadratic".to_string();
                    } else if norm == "1" {
                        conf.curve = "linear".to_string();
                    } else if norm == "3" {
                        conf.curve = "cubic".to_string();
                    }
                }
                "pointer_speed" => {
                    if let Ok(n) = val.parse::<f64>()
                        && n.is_finite()
                        && n >= 0.0
                    {
                        conf.pointer_speed = n;
                    }
                }
                "scroll_rate_hz" => {
                    if let Ok(n) = val.parse::<f64>()
                        && n.is_finite()
                        && n > 0.0
                    {
                        conf.scroll_rate_hz = n;
                    }
                }
                "key_rate_hz" => {
                    if let Ok(n) = val.parse::<f64>()
                        && n.is_finite()
                        && n > 0.0
                    {
                        conf.key_rate_hz = n;
                    }
                }
                other => {
                    if let Some((_, slot)) = conf.bindings.iter_mut().find(|(b, _)| *b == other) {
                        let norm = val.to_ascii_lowercase().replace(['-', ' '], "_");
                        if ACTIONS.iter().any(|(id, _)| *id == norm) {
                            *slot = norm;
                        }
                    }
                }
            }
        }
        conf
    }

    fn serialize(&self) -> String {
        let mut out = String::from("# DELIMA gamepad control mode configuration\n");
        out.push_str(&format!("deadzone = {:.2}\n", self.deadzone));
        out.push_str(&format!(
            "navigation_deadzone = {:.2}\n",
            self.navigation_deadzone
        ));
        out.push_str(&format!("curve = {}\n", self.curve));
        out.push_str(&format!("pointer_speed = {:.0}\n", self.pointer_speed));
        out.push_str(&format!("scroll_rate_hz = {:.1}\n", self.scroll_rate_hz));
        out.push_str(&format!("key_rate_hz = {:.1}\n", self.key_rate_hz));
        for (button, action) in &self.bindings {
            out.push_str(&format!("{button} = {action}\n"));
        }
        out
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct OskTriggerConf {
    enabled: bool,
    button: String,
    mouse_enabled: bool,
    mouse_button: String,
    tablet_enabled: bool,
    tablet_button: String,
}

impl Default for OskTriggerConf {
    fn default() -> Self {
        Self {
            enabled: false,
            button: "select".to_string(),
            mouse_enabled: false,
            mouse_button: "middle".to_string(),
            tablet_enabled: false,
            tablet_button: "barrel1".to_string(),
        }
    }
}

impl OskTriggerConf {
    fn from_quick_conf(text: &str) -> Self {
        let mut conf = Self::default();
        for raw in text.lines() {
            let Some((k, v)) = raw.trim().split_once('=') else {
                continue;
            };
            match k.trim() {
                "osk_controller" => conf.enabled = v.trim().eq_ignore_ascii_case("true"),
                "osk_controller_button" => {
                    let norm = v.trim().to_ascii_lowercase();
                    if OSK_BUTTONS.iter().any(|(id, _)| *id == norm) {
                        conf.button = norm;
                    }
                }
                "osk_mouse" => conf.mouse_enabled = v.trim().eq_ignore_ascii_case("true"),
                "osk_mouse_button" => {
                    let norm = v.trim().to_ascii_lowercase();
                    if OSK_MOUSE_BUTTONS.iter().any(|(id, _)| *id == norm) {
                        conf.mouse_button = norm;
                    }
                }
                "osk_tablet" => conf.tablet_enabled = v.trim().eq_ignore_ascii_case("true"),
                "osk_tablet_button" => {
                    let norm = v.trim().to_ascii_lowercase();
                    if OSK_TABLET_BUTTONS.iter().any(|(id, _)| *id == norm) {
                        conf.tablet_button = norm;
                    }
                }
                _ => {}
            }
        }
        conf
    }
}

fn config_base_dir() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(|home| PathBuf::from(home).join(".config"))
        })
        .unwrap_or_else(|| PathBuf::from(".config"))
        .join("delima")
}

fn gamepad_conf_path() -> PathBuf {
    std::env::var_os("DELIMA_GAMEPAD_FILE")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| config_base_dir().join("gamepad.conf"))
}

fn quick_conf_path() -> PathBuf {
    std::env::var_os("DELIMA_QUICK_CONFIG")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| config_base_dir().join("quick.conf"))
}

fn write_atomic(path: &Path, body: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, body)?;
    fs::rename(&tmp, path)
}

fn update_quick_conf_keys(existing: &str, updates: &[(&str, &str)]) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut seen = vec![false; updates.len()];
    for line in existing.lines() {
        if let Some((k, _)) = line.trim().split_once('=') {
            let key = k.trim();
            if let Some(pos) = updates.iter().position(|(uk, _)| *uk == key) {
                lines.push(format!("{} = {}", updates[pos].0, updates[pos].1));
                seen[pos] = true;
                continue;
            }
        }
        lines.push(line.to_string());
    }
    for (idx, (uk, uv)) in updates.iter().enumerate() {
        if !seen[idx] {
            lines.push(format!("{uk} = {uv}"));
        }
    }
    let mut out = lines.join("\n");
    if !out.is_empty() {
        out.push('\n');
    }
    out
}

fn bitmap_has_bit(text: &str, bit: usize) -> bool {
    let words: Vec<&str> = text.split_whitespace().collect();
    let word_idx = bit / 64;
    let bit_in_word = bit % 64;
    if word_idx >= words.len() {
        return false;
    }
    let hex = words[words.len() - 1 - word_idx];
    u64::from_str_radix(hex, 16).is_ok_and(|value| (value & (1_u64 << bit_in_word)) != 0)
}

fn qualifies_caps(abs: &str, key: &str, prop: &str) -> Result<(), &'static str> {
    if !bitmap_has_bit(abs, ABS_X) {
        return Err("missing ABS_X");
    }
    if !bitmap_has_bit(abs, ABS_Y) {
        return Err("missing ABS_Y");
    }
    if !bitmap_has_bit(key, BTN_SOUTH) {
        return Err("missing BTN_SOUTH");
    }
    if bitmap_has_bit(key, BTN_STYLUS) {
        return Err("tablet button BTN_STYLUS present");
    }
    if bitmap_has_bit(key, BTN_TOOL_PEN) {
        return Err("tablet button BTN_TOOL_PEN present");
    }
    if bitmap_has_bit(prop, INPUT_PROP_DIRECT) {
        return Err("INPUT_PROP_DIRECT present");
    }
    if bitmap_has_bit(prop, INPUT_PROP_POINTER) {
        return Err("INPUT_PROP_POINTER present");
    }
    Ok(())
}

fn looks_like_gamepad(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [
        "gamepad",
        "controller",
        "joystick",
        "xbox",
        "dualshock",
        "dualsense",
        "hori",
        "shanwan",
        "8bitdo",
        "nintendo",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn read_trimmed(path: PathBuf) -> String {
    fs::read_to_string(path)
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

fn scan_input_devices(root: &Path) -> Vec<DetectedController> {
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut devices = Vec::new();
    for entry in entries.flatten() {
        let fname = entry.file_name();
        let Some(event) = fname.to_str() else {
            continue;
        };
        if !event.starts_with("event") {
            continue;
        }
        let dev = entry.path().join("device");
        let name = read_trimmed(dev.join("name"));
        if name.is_empty() {
            continue;
        }
        let caps = dev.join("capabilities");
        let abs = read_trimmed(caps.join("abs"));
        let key = read_trimmed(caps.join("key"));
        let prop = read_trimmed(caps.join("prop"));
        let status = qualifies_caps(&abs, &key, &prop);
        if status.is_err() && !looks_like_gamepad(&name) {
            continue;
        }
        let vendor = read_trimmed(dev.join("id").join("vendor"));
        let product = read_trimmed(dev.join("id").join("product"));
        devices.push(DetectedController {
            event: event.to_string(),
            name,
            vendor,
            product,
            status,
        });
    }
    devices.sort_by(|a, b| a.event.cmp(&b.event));
    devices
}

fn populate_devices_box(list: &GtkBox) {
    while let Some(child) = list.first_child() {
        list.remove(&child);
    }
    let devices = scan_input_devices(Path::new(SYSFS_INPUT_ROOT));
    if devices.is_empty() {
        list.append(&label(&tr("controller.devices.none"), Some("tupai-dim")));
        return;
    }
    let mut any_rejected = false;
    for dev in devices {
        let id_tag = if !dev.vendor.is_empty() && !dev.product.is_empty() {
            format!(" ({}:{})", dev.vendor, dev.product)
        } else {
            String::new()
        };
        let state = match dev.status {
            Ok(()) => tr("controller.devices.compatible"),
            Err(reason) => {
                any_rejected = true;
                format!("{} — {reason}", tr("controller.devices.rejected"))
            }
        };
        list.append(&key_value(
            &format!("{}{id_tag}", dev.name),
            &format!("{} · {state}", dev.event),
        ));
    }
    if any_rejected {
        list.append(&label(
            &tr("controller.devices.xinput_hint"),
            Some("tupai-caption"),
        ));
    }
}

fn spin_row(title: &str, value: f64, min: f64, max: f64, step: f64, digits: u32) -> (GtkBox, SpinButton) {
    let container = GtkBox::new(Orientation::Horizontal, 12);
    let text = label(title, None);
    text.set_hexpand(true);
    let spin = SpinButton::with_range(min, max, step);
    spin.set_digits(digits);
    spin.set_value(value);
    spin.set_valign(Align::Center);
    container.append(&text);
    container.append(&spin);
    (container, spin)
}

fn dropdown_row(title: &str, items: &[&str], selected: usize) -> (GtkBox, DropDown) {
    let container = GtkBox::new(Orientation::Horizontal, 12);
    let text = label(title, None);
    text.set_hexpand(true);
    let model = StringList::new(items);
    let dropdown = DropDown::new(Some(model), gtk::Expression::NONE);
    dropdown.set_selected(selected as u32);
    dropdown.set_valign(Align::Center);
    container.append(&text);
    container.append(&dropdown);
    (container, dropdown)
}

/// Builds the Gamepad & Controller settings page.
pub fn build() -> GtkBox {
    let page = padded();
    heading(&page, &tr("controller.subtitle"));

    // 1. Connected controllers card
    let devices_card = card(
        &tr("controller.devices.title"),
        Some(&tr("controller.devices.subtitle")),
    );
    let devices_list = GtkBox::new(Orientation::Vertical, 6);
    populate_devices_box(&devices_list);
    let refresh_btn = Button::with_label(&tr("controller.devices.refresh"));
    refresh_btn.set_halign(Align::Start);
    {
        let devices_list = devices_list.clone();
        refresh_btn.connect_clicked(move |_| populate_devices_box(&devices_list));
    }
    devices_card.add(&devices_list);
    devices_card.add(&refresh_btn);
    page.append(devices_card.widget());

    // 2. Gamepad control mode card (gamepad.conf)
    let gp_path = Rc::new(gamepad_conf_path());
    let initial = fs::read_to_string(gp_path.as_ref())
        .map(|text| GamepadConf::parse(&text))
        .unwrap_or_default();
    let conf = Rc::new(RefCell::new(initial.clone()));
    let syncing = Rc::new(Cell::new(false));
    let save_gp: Rc<dyn Fn()> = {
        let gp_path = gp_path.clone();
        let conf = conf.clone();
        Rc::new(move || {
            let _ = write_atomic(gp_path.as_ref(), &conf.borrow().serialize());
        })
    };

    let control_card = card(
        &tr("controller.control.title"),
        Some(&tr("controller.control.subtitle")),
    );
    let (dz_row, dz_spin) = spin_row(
        &tr("controller.control.deadzone"),
        initial.deadzone,
        0.0,
        0.9,
        0.01,
        2,
    );
    let (ndz_row, ndz_spin) = spin_row(
        &tr("controller.control.nav_deadzone"),
        initial.navigation_deadzone,
        0.0,
        0.9,
        0.01,
        2,
    );
    let curve_labels: Vec<&str> = CURVES.iter().map(|(_, label)| *label).collect();
    let curve_idx = CURVES
        .iter()
        .position(|(id, _)| *id == initial.curve)
        .unwrap_or(1);
    let (curve_row, curve_dd) = dropdown_row(
        &tr("controller.control.curve"),
        &curve_labels,
        curve_idx,
    );
    let (speed_row, speed_spin) = spin_row(
        &tr("controller.control.pointer_speed"),
        initial.pointer_speed,
        50.0,
        4000.0,
        25.0,
        0,
    );
    let (scroll_row, scroll_spin) = spin_row(
        &tr("controller.control.scroll_rate"),
        initial.scroll_rate_hz,
        1.0,
        60.0,
        1.0,
        1,
    );
    let (key_row, key_spin) = spin_row(
        &tr("controller.control.key_rate"),
        initial.key_rate_hz,
        1.0,
        60.0,
        1.0,
        1,
    );

    control_card.add(&dz_row);
    control_card.add(&ndz_row);
    control_card.add(&curve_row);
    control_card.add(&speed_row);
    control_card.add(&scroll_row);
    control_card.add(&key_row);

    let reset_row = row(8);
    let reset_btn = Button::with_label(&tr("controller.control.reset"));
    reset_row.append(&reset_btn);
    control_card.add(&reset_row);
    control_card.add(&label(
        &tr("controller.control.restart_note"),
        Some("tupai-caption"),
    ));
    page.append(control_card.widget());

    // 3. Button remapping card
    let bindings_card = card(
        &tr("controller.bindings.title"),
        Some(&tr("controller.bindings.subtitle")),
    );
    let action_labels: Vec<&str> = ACTIONS.iter().map(|(_, label)| *label).collect();
    let mut binding_dds: Vec<(&'static str, DropDown)> = Vec::new();
    for (btn_key, btn_label, _) in MAPPED_BUTTONS {
        let current = initial
            .bindings
            .iter()
            .find(|(k, _)| *k == btn_key)
            .map(|(_, a)| a.as_str())
            .unwrap_or("none");
        let idx = ACTIONS
            .iter()
            .position(|(id, _)| *id == current)
            .unwrap_or(0);
        let (b_row, dd) = dropdown_row(btn_label, &action_labels, idx);
        bindings_card.add(&b_row);
        {
            let conf = conf.clone();
            let syncing = syncing.clone();
            let save_gp = save_gp.clone();
            dd.connect_selected_notify(move |dd| {
                if syncing.get() {
                    return;
                }
                if let Some((action_id, _)) = ACTIONS.get(dd.selected() as usize) {
                    if let Some((_, slot)) = conf
                        .borrow_mut()
                        .bindings
                        .iter_mut()
                        .find(|(k, _)| *k == btn_key)
                    {
                        *slot = (*action_id).to_string();
                    }
                    save_gp();
                }
            });
        }
        binding_dds.push((btn_key, dd));
    }
    page.append(bindings_card.widget());

    {
        let conf = conf.clone();
        let syncing = syncing.clone();
        let save_gp = save_gp.clone();
        dz_spin.connect_value_changed(move |s| {
            if !syncing.get() {
                conf.borrow_mut().deadzone = s.value();
                save_gp();
            }
        });
    }
    {
        let conf = conf.clone();
        let syncing = syncing.clone();
        let save_gp = save_gp.clone();
        ndz_spin.connect_value_changed(move |s| {
            if !syncing.get() {
                conf.borrow_mut().navigation_deadzone = s.value();
                save_gp();
            }
        });
    }
    {
        let conf = conf.clone();
        let syncing = syncing.clone();
        let save_gp = save_gp.clone();
        curve_dd.connect_selected_notify(move |dd| {
            if !syncing.get()
                && let Some((id, _)) = CURVES.get(dd.selected() as usize)
            {
                conf.borrow_mut().curve = (*id).to_string();
                save_gp();
            }
        });
    }
    {
        let conf = conf.clone();
        let syncing = syncing.clone();
        let save_gp = save_gp.clone();
        speed_spin.connect_value_changed(move |s| {
            if !syncing.get() {
                conf.borrow_mut().pointer_speed = s.value();
                save_gp();
            }
        });
    }
    {
        let conf = conf.clone();
        let syncing = syncing.clone();
        let save_gp = save_gp.clone();
        scroll_spin.connect_value_changed(move |s| {
            if !syncing.get() {
                conf.borrow_mut().scroll_rate_hz = s.value();
                save_gp();
            }
        });
    }
    {
        let conf = conf.clone();
        let syncing = syncing.clone();
        let save_gp = save_gp.clone();
        key_spin.connect_value_changed(move |s| {
            if !syncing.get() {
                conf.borrow_mut().key_rate_hz = s.value();
                save_gp();
            }
        });
    }
    {
        let conf = conf.clone();
        let syncing = syncing.clone();
        let save_gp = save_gp.clone();
        reset_btn.connect_clicked(move |_| {
            let defaults = GamepadConf::default();
            syncing.set(true);
            dz_spin.set_value(defaults.deadzone);
            ndz_spin.set_value(defaults.navigation_deadzone);
            curve_dd.set_selected(
                CURVES
                    .iter()
                    .position(|(id, _)| *id == defaults.curve)
                    .unwrap_or(1) as u32,
            );
            speed_spin.set_value(defaults.pointer_speed);
            scroll_spin.set_value(defaults.scroll_rate_hz);
            key_spin.set_value(defaults.key_rate_hz);
            for (btn_key, dd) in &binding_dds {
                if let Some((_, action)) = defaults.bindings.iter().find(|(k, _)| k == btn_key)
                    && let Some(idx) = ACTIONS.iter().position(|(id, _)| id == action)
                {
                    dd.set_selected(idx as u32);
                }
            }
            syncing.set(false);
            *conf.borrow_mut() = defaults;
            save_gp();
        });
    }

    // 4. Shared OSK controller trigger card (quick.conf)
    let q_path = Rc::new(quick_conf_path());
    let osk_initial = fs::read_to_string(q_path.as_ref())
        .map(|text| OskTriggerConf::from_quick_conf(&text))
        .unwrap_or_default();
    let osk_conf = Rc::new(RefCell::new(osk_initial.clone()));
    let save_osk: Rc<dyn Fn()> = {
        let q_path = q_path.clone();
        let osk_conf = osk_conf.clone();
        Rc::new(move || {
            let existing = fs::read_to_string(q_path.as_ref()).unwrap_or_default();
            let c = osk_conf.borrow();
            let enabled = if c.enabled { "true" } else { "false" };
            let mouse_enabled = if c.mouse_enabled { "true" } else { "false" };
            let tablet_enabled = if c.tablet_enabled { "true" } else { "false" };
            let updated = update_quick_conf_keys(
                &existing,
                &[
                    ("osk_controller", enabled),
                    ("osk_controller_button", c.button.as_str()),
                    ("osk_mouse", mouse_enabled),
                    ("osk_mouse_button", c.mouse_button.as_str()),
                    ("osk_tablet", tablet_enabled),
                    ("osk_tablet_button", c.tablet_button.as_str()),
                ],
            );
            let _ = write_atomic(q_path.as_ref(), &updated);
        })
    };

    let osk_card = card(
        &tr("controller.osk.title"),
        Some(&tr("controller.osk.subtitle")),
    );
    let enable_row = GtkBox::new(Orientation::Horizontal, 12);
    let enable_label = label(&tr("controller.osk.enable"), None);
    enable_label.set_hexpand(true);
    let enable_switch = TupaiSwitch::new();
    enable_switch.set_active(osk_initial.enabled);
    enable_switch.widget().set_valign(Align::Center);
    enable_row.append(&enable_label);
    enable_row.append(enable_switch.widget());

    let osk_btn_labels: Vec<&str> = OSK_BUTTONS.iter().map(|(_, label)| *label).collect();
    let osk_btn_idx = OSK_BUTTONS
        .iter()
        .position(|(id, _)| *id == osk_initial.button)
        .unwrap_or(0);
    let (osk_btn_row, osk_btn_dd) = dropdown_row(
        &tr("controller.osk.button"),
        &osk_btn_labels,
        osk_btn_idx,
    );

    let mouse_row = GtkBox::new(Orientation::Horizontal, 12);
    let mouse_label = label(&tr("osk.settings.mouse"), None);
    mouse_label.set_hexpand(true);
    let mouse_switch = TupaiSwitch::new();
    mouse_switch.set_active(osk_initial.mouse_enabled);
    mouse_switch.widget().set_valign(Align::Center);
    mouse_row.append(&mouse_label);
    mouse_row.append(mouse_switch.widget());

    let mouse_btn_owned: Vec<String> = OSK_MOUSE_BUTTONS.iter().map(|(_, k)| tr(k)).collect();
    let mouse_btn_refs: Vec<&str> = mouse_btn_owned.iter().map(String::as_str).collect();
    let mouse_btn_idx = OSK_MOUSE_BUTTONS
        .iter()
        .position(|(id, _)| *id == osk_initial.mouse_button)
        .unwrap_or(1);
    let (mouse_btn_row, mouse_btn_dd) =
        dropdown_row(&tr("osk.settings.binding"), &mouse_btn_refs, mouse_btn_idx);

    let tablet_row = GtkBox::new(Orientation::Horizontal, 12);
    let tablet_label = label(&tr("osk.settings.tablet"), None);
    tablet_label.set_hexpand(true);
    let tablet_switch = TupaiSwitch::new();
    tablet_switch.set_active(osk_initial.tablet_enabled);
    tablet_switch.widget().set_valign(Align::Center);
    tablet_row.append(&tablet_label);
    tablet_row.append(tablet_switch.widget());

    let tablet_btn_owned: Vec<String> = OSK_TABLET_BUTTONS.iter().map(|(_, k)| tr(k)).collect();
    let tablet_btn_refs: Vec<&str> = tablet_btn_owned.iter().map(String::as_str).collect();
    let tablet_btn_idx = OSK_TABLET_BUTTONS
        .iter()
        .position(|(id, _)| *id == osk_initial.tablet_button)
        .unwrap_or(0);
    let (tablet_btn_row, tablet_btn_dd) =
        dropdown_row(&tr("osk.settings.binding"), &tablet_btn_refs, tablet_btn_idx);

    {
        let osk_conf = osk_conf.clone();
        let save_osk = save_osk.clone();
        enable_switch.connect_toggled(move |enabled| {
            osk_conf.borrow_mut().enabled = enabled;
            save_osk();
        });
    }
    {
        let osk_conf = osk_conf.clone();
        let save_osk = save_osk.clone();
        osk_btn_dd.connect_selected_notify(move |dd| {
            if let Some((id, _)) = OSK_BUTTONS.get(dd.selected() as usize) {
                osk_conf.borrow_mut().button = (*id).to_string();
                save_osk();
            }
        });
    }
    {
        let osk_conf = osk_conf.clone();
        let save_osk = save_osk.clone();
        mouse_switch.connect_toggled(move |enabled| {
            osk_conf.borrow_mut().mouse_enabled = enabled;
            save_osk();
        });
    }
    {
        let osk_conf = osk_conf.clone();
        let save_osk = save_osk.clone();
        mouse_btn_dd.connect_selected_notify(move |dd| {
            if let Some((id, _)) = OSK_MOUSE_BUTTONS.get(dd.selected() as usize) {
                osk_conf.borrow_mut().mouse_button = (*id).to_string();
                save_osk();
            }
        });
    }
    {
        let osk_conf = osk_conf.clone();
        let save_osk = save_osk.clone();
        tablet_switch.connect_toggled(move |enabled| {
            osk_conf.borrow_mut().tablet_enabled = enabled;
            save_osk();
        });
    }
    {
        let osk_conf = osk_conf.clone();
        let save_osk = save_osk.clone();
        tablet_btn_dd.connect_selected_notify(move |dd| {
            if let Some((id, _)) = OSK_TABLET_BUTTONS.get(dd.selected() as usize) {
                osk_conf.borrow_mut().tablet_button = (*id).to_string();
                save_osk();
            }
        });
    }
    osk_card.add(&enable_row);
    osk_card.add(&osk_btn_row);
    osk_card.add(&mouse_row);
    osk_card.add(&mouse_btn_row);
    osk_card.add(&tablet_row);
    osk_card.add(&tablet_btn_row);
    page.append(osk_card.widget());

    page
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bitmap_parser_matches_kernel_sysfs_layout() {
        // ABS_MISC = 0x28 (bit 40) -> 0x10000000000
        assert!(!bitmap_has_bit("10000000000", ABS_X));
        assert!(!bitmap_has_bit("10000000000", ABS_Y));
        assert!(bitmap_has_bit("10000000000", 0x28));
        // BTN_SOUTH = 0x130 = 4 * 64 + 48 -> word 4 from right, bit 48 = 0x1000000000000
        let key = "1000000000000 0 0 0 0";
        assert!(bitmap_has_bit(key, BTN_SOUTH));
        assert!(!bitmap_has_bit(key, BTN_STYLUS));
        assert!(!bitmap_has_bit("0", INPUT_PROP_DIRECT));
    }

    #[test]
    fn classifies_compatible_and_rejected_gamepads() {
        assert_eq!(qualifies_caps("3", "1000000000000 0 0 0 0", "0"), Ok(()));
        assert_eq!(qualifies_caps("10000000000", "0", ""), Err("missing ABS_X"));
        assert_eq!(
            qualifies_caps("3", "1000000000000 0 0 0 0", "2"),
            Err("INPUT_PROP_DIRECT present")
        );
    }

    #[test]
    fn gamepad_conf_round_trips_and_tolerates_bad_values() {
        let mut conf = GamepadConf::default();
        conf.deadzone = 0.22;
        conf.curve = "cubic".to_string();
        conf.pointer_speed = 1100.0;
        conf.bindings[0].1 = "right_click".to_string();
        let reparsed = GamepadConf::parse(&conf.serialize());
        assert_eq!(reparsed, conf);

        let fallback = GamepadConf::parse("deadzone = nope\ncurve = banana\nunknown = 1\n");
        assert_eq!(fallback, GamepadConf::default());
    }

    #[test]
    fn quick_conf_update_preserves_unrelated_keys() {
        let before = "wifi = true\nvolume = 72\nosk_controller = false\nosk_controller_button = select\n";
        let after = update_quick_conf_keys(
            before,
            &[
                ("osk_controller", "true"),
                ("osk_controller_button", "start"),
            ],
        );
        assert!(after.contains("wifi = true\n"));
        assert!(after.contains("volume = 72\n"));
        assert!(after.contains("osk_controller = true\n"));
        assert!(after.contains("osk_controller_button = start\n"));
        assert_eq!(
            OskTriggerConf::from_quick_conf(&after),
            OskTriggerConf {
                enabled: true,
                button: "start".to_string(),
                ..OskTriggerConf::default()
            }
        );
    }
}
