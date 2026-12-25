//! Waydroid auto-workspace settings and the built-in global keymapper.
//!
//! Both configuration files follow the formats defined by
//! `delima_system::waydroid` under `$XDG_CONFIG_HOME/delima/`. The watchers
//! re-read a changed file without blocking the event loop, and a malformed
//! file keeps the previously applied configuration.
//!
//! The keymapper consumes keyboard/mouse/pen input only while a true Waydroid
//! window is focused. Bound inputs become real `wl_touch` events on distinct
//! reserved touch slots aimed at that window.
//!
//! `auto_click_if` rules sample no faster than
//! [`MIN_AUTO_CLICK_INTERVAL_MS`]: an omitted `interval_ms`, an explicit `0`,
//! or any value below the floor is clamped at sampling time.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use smithay::backend::input::TouchSlot;
use smithay::input::keyboard::Keysym;
use smithay::input::touch::{
    DownEvent as TouchDown, MotionEvent as TouchMotion, UpEvent as TouchUp,
};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{Logical, Point, SERIAL_COUNTER};
use tracing::warn;

use crate::state::State;

/// Config subdirectory under `$XDG_CONFIG_HOME`.
pub const CONFIG_DIR: &str = "delima";
/// Auto-workspace/fullscreen settings file name.
pub const WAYDROID_CONFIG_FILE: &str = "waydroid.conf";
/// Global keymapper profile file name.
pub const KEYMAPPER_CONFIG_FILE: &str = "waydroid-keymapper.conf";

/// How often configuration files are stat'ed while the compositor runs.
pub const POLL_INTERVAL: Duration = Duration::from_millis(200);

/// Minimum AutoClickIf sampling interval.
///
/// A rule that samples at the render tick rate forces a full output readback
/// on every frame. Configurations that omit `interval_ms`, set an explicit
/// `0`, or request a shorter non-zero interval are clamped to this floor at
/// sampling time instead of sampling faster.
pub const MIN_AUTO_CLICK_INTERVAL_MS: u32 = 100;

/// Normalized screen point `(x, y)` in `0.0..=1.0`.
pub type NormPoint = (f64, f64);

/// Default virtual D-Pad center under the WASD cluster.
pub const DEFAULT_DPAD_CENTER: NormPoint = (0.18, 0.72);
/// Default virtual D-Pad radius.
pub const DEFAULT_DPAD_RADIUS: f64 = 0.12;
/// Default mouse-look center.
pub const DEFAULT_LOOK_CENTER: NormPoint = (0.70, 0.50);
/// Default mouse-look sensitivity multiplier.
pub const DEFAULT_LOOK_SENSITIVITY: f64 = 1.0;
/// Default mouse-look toggle key.
pub const DEFAULT_LOOK_TOGGLE_KEY: &str = "F10";

/// Reserved touch slots used by the keymapper. Real physical fingers use small
/// sequential slots starting at 0; these high values never collide with them.
pub const RESERVED_TOUCH_SLOT_BASE: u32 = 0x7D00_0001;
/// Touch slot used by the first virtual WASD D-Pad.
pub const DPAD_TOUCH_SLOT: u32 = RESERVED_TOUCH_SLOT_BASE;
/// Touch slot used by mouse-look swipe motion.
pub const LOOK_TOUCH_SLOT: u32 = RESERVED_TOUCH_SLOT_BASE + 1;
/// Touch slot used by mouse-to-touch conversion.
pub const MOUSE_TOUCH_SLOT: u32 = RESERVED_TOUCH_SLOT_BASE + 2;
/// Touch slot used by pen-to-touch conversion.
pub const PEN_TOUCH_SLOT: u32 = RESERVED_TOUCH_SLOT_BASE + 3;
/// Touch slot used by a vertical wheel swipe over Waydroid.
pub const WHEEL_TOUCH_SLOT: u32 = RESERVED_TOUCH_SLOT_BASE + 4;
/// Base slot for additional joystick controls beyond the first.
pub const JOYSTICK_TOUCH_SLOT_BASE: u32 = RESERVED_TOUCH_SLOT_BASE + 0x20;
/// Base slot for additional mouse-look controls beyond the first.
pub const LOOK_TOUCH_SLOT_BASE: u32 = RESERVED_TOUCH_SLOT_BASE + 0x40;
/// First reserved slot assigned to a control tap binding.
pub const TAP_TOUCH_SLOT_BASE: u32 = RESERVED_TOUCH_SLOT_BASE + 0x100;
/// First reserved slot assigned to an AutoClickIf rule tap.
pub const AUTO_TOUCH_SLOT_BASE: u32 = RESERVED_TOUCH_SLOT_BASE + 0x200;

/// Converts a reserved slot id into Smithay's touch slot wrapper.
#[must_use]
pub fn reserved_touch_slot(id: u32) -> TouchSlot {
    TouchSlot::from(Some(id))
}

/// Touch slot for the tap binding at `index` in the profile's sorted map or
/// control list.
#[must_use]
pub fn tap_touch_slot(index: usize) -> u32 {
    TAP_TOUCH_SLOT_BASE.saturating_add(u32::try_from(index).unwrap_or(u32::MAX))
}

/// Touch slot for the AutoClickIf rule at control `index`.
#[must_use]
pub fn auto_touch_slot(index: usize) -> u32 {
    AUTO_TOUCH_SLOT_BASE.saturating_add(u32::try_from(index).unwrap_or(u32::MAX))
}

fn joystick_slot(ordinal: usize) -> u32 {
    match ordinal {
        0 => DPAD_TOUCH_SLOT,
        n => JOYSTICK_TOUCH_SLOT_BASE.saturating_add(u32::try_from(n - 1).unwrap_or(u32::MAX)),
    }
}

fn look_slot(ordinal: usize) -> u32 {
    match ordinal {
        0 => LOOK_TOUCH_SLOT,
        n => LOOK_TOUCH_SLOT_BASE.saturating_add(u32::try_from(n - 1).unwrap_or(u32::MAX)),
    }
}

/// How the keymapper overlay is drawn over Waydroid.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum KeymapOverlayMode {
    /// Draw every control with its full button/joystick visuals.
    #[default]
    FullButtons,
    /// Draw only compact labels.
    LabelsOnly,
    /// Hide the overlay until the editor is opened.
    Hidden,
}

impl KeymapOverlayMode {
    /// Canonical INI value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FullButtons => "full_buttons",
            Self::LabelsOnly => "labels_only",
            Self::Hidden => "hidden",
        }
    }

    /// Parses a mode case-insensitively, accepting spaces or hyphens as
    /// separators.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        let normalized = value.trim().to_ascii_lowercase().replace(['-', ' '], "_");
        match normalized.as_str() {
            "full_buttons" | "fullbuttons" | "full" => Some(Self::FullButtons),
            "labels_only" | "labelsonly" | "labels" => Some(Self::LabelsOnly),
            "hidden" | "hide" => Some(Self::Hidden),
            _ => None,
        }
    }
}

impl fmt::Display for KeymapOverlayMode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// One configurable keymapper control inside a [`KeymapProfile`].
#[derive(Clone, Debug, PartialEq)]
pub enum KeymapControl {
    /// Virtual WASD / D-Pad joystick.
    Joystick {
        /// Unique control id inside the profile.
        id: String,
        /// Reserved gamepad binding for future controller support.
        gamepad_binding: Option<String>,
        /// Center `(norm_x, norm_y)`.
        center: NormPoint,
        /// Radius in normalized screen units.
        radius: f64,
        /// Label drawn on the overlay.
        label: String,
    },
    /// Key or mouse input bound to a tap or hold at a screen point.
    TapHold {
        /// Unique control id inside the profile.
        id: String,
        /// Reserved gamepad binding for future controller support.
        gamepad_binding: Option<String>,
        /// Keyboard key or mouse binding, e.g. `E` or `MouseLeft`.
        binding: String,
        /// Target tap point `(norm_x, norm_y)`.
        target: NormPoint,
        /// Hold while pressed instead of a single tap.
        hold: bool,
        /// Optional auto-repeat interval in milliseconds.
        repeat_ms: Option<u32>,
        /// Label drawn on the overlay.
        label: String,
    },
    /// Mouse-look region that emits touch swipe motion.
    MouseLook {
        /// Unique control id inside the profile.
        id: String,
        /// Reserved gamepad binding for future controller support.
        gamepad_binding: Option<String>,
        /// Center `(norm_x, norm_y)`.
        center: NormPoint,
        /// Sensitivity multiplier (`> 0`).
        sensitivity: f64,
        /// Key that toggles mouse-look.
        toggle_key: String,
    },
    /// Takes a screen sample and taps a target while the sampled color is
    /// within `tolerance` of `color`.
    AutoClickIf {
        /// Unique control id inside the profile.
        id: String,
        /// Reserved gamepad binding for future controller support.
        gamepad_binding: Option<String>,
        /// Target tap point `(norm_x, norm_y)`.
        target: NormPoint,
        /// Sample box left edge (normalized).
        sample_x: f64,
        /// Sample box top edge (normalized).
        sample_y: f64,
        /// Sample box width (normalized).
        sample_w: f64,
        /// Sample box height (normalized).
        sample_h: f64,
        /// Expected RGB sample color.
        color: [u8; 3],
        /// Per-channel tolerance (`0..=255`).
        tolerance: u8,
        /// Higher priority rules win when several match.
        priority: i32,
        /// Minimum milliseconds between two taps.
        cooldown_ms: u32,
        /// Sampling interval in milliseconds, clamped at sampling time to at
        /// least [`MIN_AUTO_CLICK_INTERVAL_MS`].
        interval_ms: u32,
        /// Whether the rule is active.
        enabled: bool,
        /// Label drawn on the overlay.
        label: String,
    },
}

impl KeymapControl {
    /// Creates a virtual joystick control.
    #[must_use]
    pub fn joystick(
        id: impl Into<String>,
        center: NormPoint,
        radius: f64,
        label: impl Into<String>,
    ) -> Self {
        Self::Joystick {
            id: id.into(),
            gamepad_binding: None,
            center,
            radius,
            label: label.into(),
        }
    }

    /// Creates a tap/hold control.
    #[must_use]
    pub fn tap_hold(
        id: impl Into<String>,
        binding: impl Into<String>,
        target: NormPoint,
        hold: bool,
        repeat_ms: Option<u32>,
        label: impl Into<String>,
    ) -> Self {
        Self::TapHold {
            id: id.into(),
            gamepad_binding: None,
            binding: binding.into(),
            target,
            hold,
            repeat_ms,
            label: label.into(),
        }
    }

    /// Creates a mouse-look control.
    #[must_use]
    pub fn mouse_look(
        id: impl Into<String>,
        center: NormPoint,
        sensitivity: f64,
        toggle_key: impl Into<String>,
    ) -> Self {
        Self::MouseLook {
            id: id.into(),
            gamepad_binding: None,
            center,
            sensitivity,
            toggle_key: toggle_key.into(),
        }
    }

    /// Creates a prioritized Auto-Click If rule.
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn auto_click_if(
        id: impl Into<String>,
        target: NormPoint,
        sample_box: (f64, f64, f64, f64),
        color: [u8; 3],
        tolerance: u8,
        priority: i32,
        cooldown_ms: u32,
        interval_ms: u32,
        enabled: bool,
        label: impl Into<String>,
    ) -> Self {
        Self::AutoClickIf {
            id: id.into(),
            gamepad_binding: None,
            target,
            sample_x: sample_box.0,
            sample_y: sample_box.1,
            sample_w: sample_box.2,
            sample_h: sample_box.3,
            color,
            tolerance,
            priority,
            cooldown_ms,
            interval_ms,
            enabled,
            label: label.into(),
        }
    }

    /// Attaches the reserved gamepad binding.
    #[must_use]
    pub fn with_gamepad_binding(mut self, binding: impl Into<String>) -> Self {
        *self.gamepad_binding_mut() = Some(binding.into());
        self
    }

    /// Unique control id.
    #[must_use]
    pub fn id(&self) -> &str {
        match self {
            Self::Joystick { id, .. }
            | Self::TapHold { id, .. }
            | Self::MouseLook { id, .. }
            | Self::AutoClickIf { id, .. } => id,
        }
    }

    /// Mutable unique control id.
    pub fn id_mut(&mut self) -> &mut String {
        match self {
            Self::Joystick { id, .. }
            | Self::TapHold { id, .. }
            | Self::MouseLook { id, .. }
            | Self::AutoClickIf { id, .. } => id,
        }
    }

    /// Reserved gamepad binding, when configured.
    #[must_use]
    pub fn gamepad_binding(&self) -> Option<&str> {
        match self {
            Self::Joystick { gamepad_binding, .. }
            | Self::TapHold { gamepad_binding, .. }
            | Self::MouseLook { gamepad_binding, .. }
            | Self::AutoClickIf { gamepad_binding, .. } => gamepad_binding.as_deref(),
        }
    }

    /// Mutable gamepad binding slot.
    pub fn gamepad_binding_mut(&mut self) -> &mut Option<String> {
        match self {
            Self::Joystick { gamepad_binding, .. }
            | Self::TapHold { gamepad_binding, .. }
            | Self::MouseLook { gamepad_binding, .. }
            | Self::AutoClickIf { gamepad_binding, .. } => gamepad_binding,
        }
    }

    /// Canonical control kind name.
    #[must_use]
    pub const fn kind_name(&self) -> &'static str {
        match self {
            Self::Joystick { .. } => "joystick",
            Self::TapHold { .. } => "tap_hold",
            Self::MouseLook { .. } => "mouse_look",
            Self::AutoClickIf { .. } => "auto_click_if",
        }
    }

    /// Overlay label, when this variant carries one.
    #[must_use]
    pub fn label(&self) -> Option<&str> {
        match self {
            Self::Joystick { label, .. }
            | Self::TapHold { label, .. }
            | Self::AutoClickIf { label, .. } => Some(label),
            Self::MouseLook { .. } => None,
        }
    }

    /// Priority for `AutoClickIf` rules.
    #[must_use]
    pub fn priority(&self) -> Option<i32> {
        match self {
            Self::AutoClickIf { priority, .. } => Some(*priority),
            _ => None,
        }
    }

    /// Whether an `AutoClickIf` rule is enabled (`true` for other controls).
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        match self {
            Self::AutoClickIf { enabled, .. } => *enabled,
            _ => true,
        }
    }

    /// Center of the sample box, for `AutoClickIf` rules.
    #[must_use]
    pub fn sample_center(&self) -> Option<NormPoint> {
        match self {
            Self::AutoClickIf {
                sample_x,
                sample_y,
                sample_w,
                sample_h,
                ..
            } => Some((sample_x + sample_w / 2.0, sample_y + sample_h / 2.0)),
            _ => None,
        }
    }

    /// Checks whether `rgb` lies within `tolerance` of an `AutoClickIf` rule's
    /// expected color. Returns `None` for non-`AutoClickIf` controls.
    #[must_use]
    pub fn matches_color(&self, rgb: [u8; 3]) -> Option<bool> {
        match self {
            Self::AutoClickIf {
                color, tolerance, ..
            } => Some(rgb_within(rgb, *color, *tolerance)),
            _ => None,
        }
    }

    /// Validates ids, coordinates, bounds and bindings.
    ///
    /// # Errors
    ///
    /// Returns a human-readable message describing the first invalid field.
    pub fn validate(&self) -> Result<(), String> {
        validate_control_id(self.id())?;
        if let Some(binding) = self.gamepad_binding() {
            validate_binding("gamepad_binding", binding)?;
        }
        match self {
            Self::Joystick {
                center,
                radius,
                label,
                ..
            } => {
                validate_point("joystick.center", *center)?;
                validate_radius_with_label("joystick.radius", *radius)?;
                validate_label("joystick.label", label)?;
            }
            Self::TapHold {
                binding,
                target,
                hold,
                repeat_ms,
                label,
                ..
            } => {
                validate_binding("tap_hold.binding", binding)?;
                validate_point("tap_hold.target", *target)?;
                if *hold
                    && let Some(repeat) = repeat_ms
                    && *repeat == 0
                {
                    return Err("tap_hold.repeat_ms must be greater than 0".to_string());
                }
                validate_label("tap_hold.label", label)?;
            }
            Self::MouseLook {
                center,
                sensitivity,
                toggle_key,
                ..
            } => {
                validate_point("mouse_look.center", *center)?;
                validate_sensitivity_with_label("mouse_look.sensitivity", *sensitivity)?;
                validate_binding("mouse_look.toggle_key", toggle_key)?;
            }
            Self::AutoClickIf {
                target,
                sample_x,
                sample_y,
                sample_w,
                sample_h,
                label,
                ..
            } => {
                validate_point("auto_click_if.target", *target)?;
                validate_norm(*sample_x, "auto_click_if.sample_x")?;
                validate_norm(*sample_y, "auto_click_if.sample_y")?;
                if !sample_w.is_finite() || *sample_w <= 0.0 || *sample_w > 1.0 {
                    return Err("auto_click_if.sample_w must be in (0.0, 1.0]".to_string());
                }
                if !sample_h.is_finite() || *sample_h <= 0.0 || *sample_h > 1.0 {
                    return Err("auto_click_if.sample_h must be in (0.0, 1.0]".to_string());
                }
                if *sample_x + *sample_w > 1.0 + 1e-9 || *sample_y + *sample_h > 1.0 + 1e-9 {
                    return Err("auto_click_if sample box must stay inside 0.0..=1.0".to_string());
                }
                validate_label("auto_click_if.label", label)?;
            }
        }
        Ok(())
    }
}

fn rgb_within(actual: [u8; 3], expected: [u8; 3], tolerance: u8) -> bool {
    actual
        .iter()
        .zip(expected)
        .all(|(left, right)| left.abs_diff(right) <= tolerance)
}

fn validate_control_id(id: &str) -> Result<(), String> {
    if id.trim().is_empty()
        || id.chars().any(char::is_whitespace)
        || id.contains(['[', ']', '='])
        || id.contains(['\n', '\r'])
    {
        return Err(format!("invalid control id {id:?}"));
    }
    Ok(())
}

fn validate_binding(label: &str, binding: &str) -> Result<(), String> {
    if binding.trim().is_empty() || binding.contains(['=', '\n', '\r']) {
        return Err(format!("invalid {label}"));
    }
    Ok(())
}

fn validate_label(label_name: &str, label: &str) -> Result<(), String> {
    if label.contains(['\n', '\r']) {
        return Err(format!("invalid {label_name}"));
    }
    Ok(())
}

fn validate_profile_name(name: &str) -> Result<(), String> {
    if name.trim().is_empty() || name.contains(['[', ']', '=', '\n', '\r']) {
        return Err(format!("invalid profile name {name:?}"));
    }
    Ok(())
}

fn validate_profile_package(package: &str) -> Result<(), String> {
    if package.is_empty()
        || package.chars().any(char::is_whitespace)
        || package.contains(['[', ']', '='])
    {
        return Err(format!("invalid package name {package:?}"));
    }
    Ok(())
}

fn validate_norm(value: f64, label: &str) -> Result<(), String> {
    if !value.is_finite() || !(0.0..=1.0).contains(&value) {
        return Err(format!("{label} must be normalized in 0.0..=1.0"));
    }
    Ok(())
}

fn validate_point(label: &str, point: NormPoint) -> Result<(), String> {
    validate_norm(point.0, &format!("{label}.x"))?;
    validate_norm(point.1, &format!("{label}.y"))
}

fn validate_radius(radius: f64) -> Result<(), String> {
    validate_radius_with_label("dpad_radius", radius)
}

fn validate_radius_with_label(label: &str, radius: f64) -> Result<(), String> {
    if !radius.is_finite() || radius <= 0.0 || radius > 1.0 {
        return Err(format!("{label} must be in (0.0, 1.0]"));
    }
    Ok(())
}

fn validate_sensitivity(sensitivity: f64) -> Result<(), String> {
    validate_sensitivity_with_label("look_sensitivity", sensitivity)
}

fn validate_sensitivity_with_label(label: &str, sensitivity: f64) -> Result<(), String> {
    if !sensitivity.is_finite() || sensitivity <= 0.0 {
        return Err(format!("{label} must be greater than 0"));
    }
    Ok(())
}

/// Global named keymap profile.
#[derive(Clone, Debug, PartialEq)]
pub struct KeymapProfile {
    /// Stable profile name used as the section key in
    /// `waydroid-keymapper.conf`.
    pub name: String,
    /// Legacy Android package id, retained for older configs.
    pub package: String,
    /// Ordered controls owned by this profile.
    pub controls: Vec<KeymapControl>,
    /// Legacy virtual D-Pad center `(norm_x, norm_y)`.
    pub dpad_center: NormPoint,
    /// Legacy virtual D-Pad radius in normalized screen units.
    pub dpad_radius: f64,
    /// Legacy tap key bindings: key name -> normalized screen point.
    pub taps: BTreeMap<String, NormPoint>,
    /// Legacy mouse-look center `(norm_x, norm_y)`.
    pub look_center: NormPoint,
    /// Legacy mouse-look sensitivity multiplier (`> 0`).
    pub look_sensitivity: f64,
    /// Legacy key that toggles mouse-look.
    pub look_toggle_key: String,
}

impl Default for KeymapProfile {
    fn default() -> Self {
        Self::new("default")
    }
}

impl KeymapProfile {
    /// Creates a profile with defaults for `package`, also using it as the
    /// profile name.
    #[must_use]
    pub fn new(package: impl Into<String>) -> Self {
        let package = package.into();
        Self {
            name: package.clone(),
            package,
            controls: Vec::new(),
            dpad_center: DEFAULT_DPAD_CENTER,
            dpad_radius: DEFAULT_DPAD_RADIUS,
            taps: BTreeMap::new(),
            look_center: DEFAULT_LOOK_CENTER,
            look_sensitivity: DEFAULT_LOOK_SENSITIVITY,
            look_toggle_key: DEFAULT_LOOK_TOGGLE_KEY.to_string(),
        }
    }

    /// Creates a named global profile.
    #[must_use]
    pub fn named(name: impl Into<String>) -> Self {
        let name = name.into();
        let package = if name.eq_ignore_ascii_case("default")
            || validate_profile_package(&name).is_ok()
        {
            name.clone()
        } else {
            String::new()
        };
        let mut profile = Self::new(package);
        profile.name = name;
        profile
    }

    /// Alias for [`Self::named`].
    #[must_use]
    pub fn global(name: impl Into<String>) -> Self {
        Self::named(name)
    }

    /// Creates a named profile with an explicit control list.
    #[must_use]
    pub fn with_controls(
        name: impl Into<String>,
        controls: impl IntoIterator<Item = KeymapControl>,
    ) -> Self {
        let mut profile = Self::named(name);
        profile.controls.extend(controls);
        profile
    }

    /// Validates profile name/package, legacy fields and every control.
    ///
    /// # Errors
    ///
    /// Returns a human-readable message describing the first invalid field.
    pub fn validate(&self) -> Result<(), String> {
        validate_profile_name(&self.name)?;
        if !self.package.is_empty() {
            validate_profile_package(&self.package)?;
        }
        validate_point("dpad_center", self.dpad_center)?;
        validate_radius(self.dpad_radius)?;
        for (key, point) in &self.taps {
            if key.trim().is_empty() || key.contains('=') || key.contains(['\n', '\r']) {
                return Err(format!("invalid tap key {key:?}"));
            }
            validate_point(&format!("tap.{key}"), *point)?;
        }
        validate_point("look_center", self.look_center)?;
        validate_sensitivity(self.look_sensitivity)?;
        if self.look_toggle_key.trim().is_empty()
            || self.look_toggle_key.contains(['\n', '\r', '='])
        {
            return Err("invalid look_toggle_key".to_string());
        }
        let mut ids: BTreeMap<&str, ()> = BTreeMap::new();
        for control in &self.controls {
            control.validate()?;
            if ids.insert(control.id(), ()).is_some() {
                return Err(format!("duplicate control id {:?}", control.id()));
            }
        }
        Ok(())
    }

    /// Finds a control by id.
    #[must_use]
    pub fn control(&self, id: &str) -> Option<&KeymapControl> {
        self.controls.iter().find(|control| control.id() == id)
    }

    /// Inserts or replaces the control with the same id.
    pub fn upsert_control(&mut self, control: KeymapControl) -> Result<(), String> {
        control.validate()?;
        let id = control.id().to_string();
        if let Some(existing) = self.controls.iter_mut().find(|item| item.id() == id) {
            *existing = control;
        } else {
            self.controls.push(control);
        }
        Ok(())
    }

    /// Removes a control by id.
    pub fn remove_control(&mut self, id: &str) -> Option<KeymapControl> {
        let index = self.controls.iter().position(|control| control.id() == id)?;
        Some(self.controls.remove(index))
    }

    /// Returns every `AutoClickIf` rule ordered by descending priority.
    #[must_use]
    pub fn sorted_auto_clicks(&self) -> Vec<&KeymapControl> {
        let mut rules: Vec<&KeymapControl> = self
            .controls
            .iter()
            .filter(|control| matches!(control, KeymapControl::AutoClickIf { .. }))
            .collect();
        rules.sort_by(|left, right| {
            right
                .priority()
                .unwrap_or(i32::MIN)
                .cmp(&left.priority().unwrap_or(i32::MIN))
        });
        rules
    }

    /// Enabled `AutoClickIf` rules ordered by descending priority.
    #[must_use]
    pub fn active_auto_clicks(&self) -> Vec<&KeymapControl> {
        self.sorted_auto_clicks()
            .into_iter()
            .filter(|control| control.is_enabled())
            .collect()
    }

    /// Highest-priority enabled `AutoClickIf` rule whose expected color
    /// matches `rgb` within tolerance.
    #[must_use]
    pub fn select_auto_click(&self, rgb: [u8; 3]) -> Option<&KeymapControl> {
        let rules = self.active_auto_clicks();
        let index = rules
            .iter()
            .position(|rule| rule.matches_color(rgb).unwrap_or(false))?;
        let id = rules[index].id();
        self.control(id)
    }
}

/// Configuration parse/validation error with a 1-based line number.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConfigError {
    /// 1-based source line, or `0` for whole-value validation.
    pub line: usize,
    /// Human-readable description.
    pub message: String,
}

impl ConfigError {
    fn new(line: usize, message: impl Into<String>) -> Self {
        Self {
            line,
            message: message.into(),
        }
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.line == 0 {
            write!(formatter, "{}", self.message)
        } else {
            write!(formatter, "line {}: {}", self.line, self.message)
        }
    }
}

impl std::error::Error for ConfigError {}

fn parse_number(value: &str, line: usize, field: &str) -> Result<f64, ConfigError> {
    let number: f64 = value
        .trim()
        .parse()
        .map_err(|_| ConfigError::new(line, format!("{field}: expected a number")))?;
    if !number.is_finite() {
        return Err(ConfigError::new(
            line,
            format!("{field}: expected a finite number"),
        ));
    }
    Ok(number)
}

fn parse_coord(value: &str, line: usize, field: &str) -> Result<f64, ConfigError> {
    let number = parse_number(value, line, field)?;
    if !(0.0..=1.0).contains(&number) {
        return Err(ConfigError::new(
            line,
            format!("{field}: expected a value in 0.0..=1.0"),
        ));
    }
    Ok(number)
}

fn parse_point(value: &str, line: usize, field: &str) -> Result<NormPoint, ConfigError> {
    let (x, y) = value
        .split_once(',')
        .ok_or_else(|| ConfigError::new(line, format!("{field}: expected `x, y`")))?;
    Ok((parse_coord(x, line, field)?, parse_coord(y, line, field)?))
}

fn parse_u32(value: &str, line: usize, field: &str) -> Result<u32, ConfigError> {
    value
        .trim()
        .parse::<u32>()
        .map_err(|_| ConfigError::new(line, format!("{field}: expected an unsigned integer")))
}

fn parse_i32(value: &str, line: usize, field: &str) -> Result<i32, ConfigError> {
    value
        .trim()
        .parse::<i32>()
        .map_err(|_| ConfigError::new(line, format!("{field}: expected an integer")))
}

fn parse_clamped_u8(value: &str, line: usize, field: &str) -> Result<u8, ConfigError> {
    let number = value
        .trim()
        .parse::<i128>()
        .map_err(|_| ConfigError::new(line, format!("{field}: expected an integer")))?;
    Ok(number.clamp(0, 255) as u8)
}

fn parse_color(value: &str, line: usize, field: &str) -> Result<[u8; 3], ConfigError> {
    let trimmed = value
        .trim()
        .trim_matches(|character| matches!(character, '[' | ']' | '(' | ')'));
    if trimmed.is_empty() {
        return Err(ConfigError::new(
            line,
            format!("{field}: expected an RGB color"),
        ));
    }
    if let Some(hex) = trimmed
        .strip_prefix('#')
        .or_else(|| trimmed.strip_prefix("0x"))
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        if hex.len() != 6 {
            return Err(ConfigError::new(
                line,
                format!("{field}: expected 6 hex digits"),
            ));
        }
        let mut rgb = [0_u8; 3];
        for (index, slot) in rgb.iter_mut().enumerate() {
            *slot = u8::from_str_radix(&hex[index * 2..index * 2 + 2], 16)
                .map_err(|_| ConfigError::new(line, format!("{field}: invalid hex color")))?;
        }
        return Ok(rgb);
    }
    let parts: Vec<&str> = if trimmed.contains(',') {
        trimmed.split(',').map(str::trim).collect()
    } else {
        trimmed.split_whitespace().collect()
    };
    if parts.len() != 3 {
        return Err(ConfigError::new(
            line,
            format!("{field}: expected `r, g, b` or `#RRGGBB`"),
        ));
    }
    let mut rgb = [0_u8; 3];
    for (slot, part) in rgb.iter_mut().zip(parts) {
        *slot = parse_clamped_u8(part, line, field)?;
    }
    Ok(rgb)
}

fn parse_sample_box(
    value: &str,
    line: usize,
    field: &str,
) -> Result<(f64, f64, f64, f64), ConfigError> {
    let parts: Vec<&str> = value.split(',').map(str::trim).collect();
    if parts.len() != 4 {
        return Err(ConfigError::new(
            line,
            format!("{field}: expected `sample_x, sample_y, sample_w, sample_h`"),
        ));
    }
    Ok((
        parse_number(parts[0], line, field)?,
        parse_number(parts[1], line, field)?,
        parse_number(parts[2], line, field)?,
        parse_number(parts[3], line, field)?,
    ))
}

#[derive(Clone, Debug)]
struct PendingControl {
    line: usize,
    kind: Option<String>,
    label: Option<String>,
    gamepad_binding: Option<String>,
    center_x: Option<f64>,
    center_y: Option<f64>,
    radius: Option<f64>,
    binding: Option<String>,
    target_x: Option<f64>,
    target_y: Option<f64>,
    hold: Option<bool>,
    repeat_ms: Option<u32>,
    sensitivity: Option<f64>,
    toggle_key: Option<String>,
    sample_x: Option<f64>,
    sample_y: Option<f64>,
    sample_w: Option<f64>,
    sample_h: Option<f64>,
    sample_center_x: Option<f64>,
    sample_center_y: Option<f64>,
    color: Option<[u8; 3]>,
    tolerance: Option<u8>,
    priority: Option<i32>,
    cooldown_ms: Option<u32>,
    interval_ms: Option<u32>,
    enabled: Option<bool>,
}

impl PendingControl {
    fn new(line: usize) -> Self {
        Self {
            line,
            kind: None,
            label: None,
            gamepad_binding: None,
            center_x: None,
            center_y: None,
            radius: None,
            binding: None,
            target_x: None,
            target_y: None,
            hold: None,
            repeat_ms: None,
            sensitivity: None,
            toggle_key: None,
            sample_x: None,
            sample_y: None,
            sample_w: None,
            sample_h: None,
            sample_center_x: None,
            sample_center_y: None,
            color: None,
            tolerance: None,
            priority: None,
            cooldown_ms: None,
            interval_ms: None,
            enabled: None,
        }
    }
}

fn finish_pending_controls(
    profile: &mut KeymapProfile,
    pending: Vec<(String, PendingControl)>,
) -> Result<(), ConfigError> {
    for (id, pending) in pending {
        let line = pending.line;
        let kind = pending
            .kind
            .as_deref()
            .ok_or_else(|| ConfigError::new(line, format!("control {id:?}: missing type")))?;
        let normalized = kind.trim().to_ascii_lowercase().replace(['-', ' '], "_");
        let control = match normalized.as_str() {
            "joystick" | "dpad" | "wasd" => KeymapControl::Joystick {
                id: id.clone(),
                gamepad_binding: pending.gamepad_binding,
                center: (
                    pending.center_x.unwrap_or(DEFAULT_DPAD_CENTER.0),
                    pending.center_y.unwrap_or(DEFAULT_DPAD_CENTER.1),
                ),
                radius: pending.radius.unwrap_or(DEFAULT_DPAD_RADIUS),
                label: pending.label.unwrap_or_default(),
            },
            "tap_hold" | "taphold" | "tap" => {
                let binding = pending.binding.ok_or_else(|| {
                    ConfigError::new(line, format!("control {id:?}: missing binding"))
                })?;
                KeymapControl::TapHold {
                    id: id.clone(),
                    gamepad_binding: pending.gamepad_binding,
                    binding,
                    target: (
                        pending.target_x.unwrap_or(0.0),
                        pending.target_y.unwrap_or(0.0),
                    ),
                    hold: pending.hold.unwrap_or(false),
                    repeat_ms: pending.repeat_ms,
                    label: pending.label.unwrap_or_default(),
                }
            }
            "mouse_look" | "mouselook" | "look" => KeymapControl::MouseLook {
                id: id.clone(),
                gamepad_binding: pending.gamepad_binding,
                center: (
                    pending.center_x.unwrap_or(DEFAULT_LOOK_CENTER.0),
                    pending.center_y.unwrap_or(DEFAULT_LOOK_CENTER.1),
                ),
                sensitivity: pending.sensitivity.unwrap_or(DEFAULT_LOOK_SENSITIVITY),
                toggle_key: pending
                    .toggle_key
                    .unwrap_or_else(|| DEFAULT_LOOK_TOGGLE_KEY.to_string()),
            },
            "auto_click_if" | "autoclickif" | "autoclick" | "auto_click" => {
                let target = (
                    pending.target_x.unwrap_or(0.0),
                    pending.target_y.unwrap_or(0.0),
                );
                let (sample_x, sample_y, sample_w, sample_h) = match (
                    pending.sample_x,
                    pending.sample_y,
                    pending.sample_w,
                    pending.sample_h,
                ) {
                    (Some(x), Some(y), Some(w), Some(h)) => (x, y, w, h),
                    _ if pending.sample_center_x.is_some()
                        && pending.sample_center_y.is_some() =>
                    {
                        let width = pending.sample_w.unwrap_or(0.02);
                        let height = pending.sample_h.unwrap_or(0.02);
                        (
                            pending.sample_center_x.unwrap_or(target.0) - width / 2.0,
                            pending.sample_center_y.unwrap_or(target.1) - height / 2.0,
                            width,
                            height,
                        )
                    }
                    _ => (
                        pending.sample_x.unwrap_or(target.0),
                        pending.sample_y.unwrap_or(target.1),
                        pending.sample_w.unwrap_or(0.02),
                        pending.sample_h.unwrap_or(0.02),
                    ),
                };
                KeymapControl::AutoClickIf {
                    id: id.clone(),
                    gamepad_binding: pending.gamepad_binding,
                    target,
                    sample_x,
                    sample_y,
                    sample_w,
                    sample_h,
                    color: pending.color.unwrap_or([0, 0, 0]),
                    tolerance: pending.tolerance.unwrap_or(0),
                    priority: pending.priority.unwrap_or(0),
                    cooldown_ms: pending.cooldown_ms.unwrap_or(0),
                    interval_ms: pending
                        .interval_ms
                        .unwrap_or(MIN_AUTO_CLICK_INTERVAL_MS),
                    enabled: pending.enabled.unwrap_or(true),
                    label: pending.label.unwrap_or_default(),
                }
            }
            other => {
                return Err(ConfigError::new(
                    line,
                    format!("unknown control type {other:?}"),
                ));
            }
        };
        control
            .validate()
            .map_err(|message| ConfigError::new(line, message))?;
        if profile.controls.iter().any(|existing| existing.id() == id) {
            return Err(ConfigError::new(
                line,
                format!("duplicate control id {id:?}"),
            ));
        }
        profile.controls.push(control);
    }
    Ok(())
}

/// Global multi-profile keymapper configuration.
#[derive(Clone, Debug, PartialEq)]
pub struct KeymapperConfig {
    /// Profile selected for Waydroid; `None` falls back to `default` or the
    /// first saved profile.
    pub active_profile: Option<String>,
    /// Master switch toggled with `F1` while Waydroid is focused.
    pub enabled: bool,
    /// Visual mode of the keymapper overlay.
    pub overlay_mode: KeymapOverlayMode,
    /// Mouse-to-touch conversion.
    pub mouse_to_touch: bool,
    /// Pen-to-touch conversion.
    pub pen_to_touch: bool,
    /// Android Back on an unbound right click over Waydroid.
    pub right_click_back: bool,
    /// Convert vertical mouse wheel scroll into a vertical touch swipe.
    pub wheel_to_swipe: bool,
    /// Named global profiles keyed by profile name.
    pub profiles: BTreeMap<String, KeymapProfile>,
}

/// Alias matching the compact name used by the integration contract.
pub type KeymapConfig = KeymapperConfig;

impl Default for KeymapperConfig {
    fn default() -> Self {
        Self {
            active_profile: None,
            enabled: true,
            overlay_mode: KeymapOverlayMode::FullButtons,
            mouse_to_touch: false,
            pen_to_touch: false,
            right_click_back: false,
            wheel_to_swipe: true,
            profiles: BTreeMap::new(),
        }
    }
}

impl KeymapperConfig {
    /// Parses the `waydroid-keymapper.conf` format.
    ///
    /// A `control.<id>.interval_ms` value on an `auto_click_if` rule is
    /// preserved as written, but sampling never runs faster than
    /// [`MIN_AUTO_CLICK_INTERVAL_MS`]: omitted, zero and shorter values are
    /// clamped at sampling time.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError`] for malformed sections, unknown keys, duplicate
    /// profiles or out-of-range values.
    pub fn parse(text: &str) -> Result<Self, ConfigError> {
        let mut config = Self::default();
        let mut current: Option<String> = None;
        let mut pending: Vec<(String, PendingControl)> = Vec::new();
        for (index, raw) in text.lines().enumerate() {
            let line = index + 1;
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
                continue;
            }
            if let Some(rest) = trimmed.strip_prefix('[') {
                if let Some(name) = current.as_deref()
                    && !pending.is_empty()
                {
                    let profile = config
                        .profiles
                        .get_mut(name)
                        .expect("current profile exists");
                    finish_pending_controls(profile, std::mem::take(&mut pending))?;
                }
                let inner = rest
                    .strip_suffix(']')
                    .ok_or_else(|| ConfigError::new(line, "unterminated section header"))?;
                let mut parts = inner.splitn(2, char::is_whitespace);
                let kind = parts.next().unwrap_or("").trim();
                let name = parts.next().unwrap_or("").trim();
                if kind != "profile" || name.is_empty() {
                    return Err(ConfigError::new(line, "expected [profile <name>]"));
                }
                validate_profile_name(name)
                    .map_err(|message| ConfigError::new(line, message))?;
                if config.profiles.contains_key(name) {
                    return Err(ConfigError::new(
                        line,
                        format!("duplicate profile {name:?}"),
                    ));
                }
                config
                    .profiles
                    .insert(name.to_string(), KeymapProfile::named(name));
                current = Some(name.to_string());
                continue;
            }
            let (key, value) = trimmed
                .split_once('=')
                .ok_or_else(|| ConfigError::new(line, "expected `key = value`"))?;
            let key = key.trim();
            let value = value.trim();
            match key {
                "active_profile" => {
                    config.active_profile = if value.is_empty()
                        || value.eq_ignore_ascii_case("none")
                        || value.eq_ignore_ascii_case("null")
                    {
                        None
                    } else {
                        Some(value.to_string())
                    };
                    continue;
                }
                "enabled" => {
                    config.enabled = parse_bool(value, line, "enabled")?;
                    continue;
                }
                "overlay_mode" => {
                    config.overlay_mode = KeymapOverlayMode::parse(value).ok_or_else(|| {
                        ConfigError::new(
                            line,
                            "overlay_mode: expected full_buttons, labels_only or hidden",
                        )
                    })?;
                    continue;
                }
                "mouse_to_touch" => {
                    config.mouse_to_touch = parse_bool(value, line, "mouse_to_touch")?;
                    continue;
                }
                "pen_to_touch" => {
                    config.pen_to_touch = parse_bool(value, line, "pen_to_touch")?;
                    continue;
                }
                "right_click_back" => {
                    config.right_click_back =
                        parse_bool(value, line, "right_click_back")?;
                    continue;
                }
                "wheel_to_swipe" => {
                    config.wheel_to_swipe = parse_bool(value, line, "wheel_to_swipe")?;
                    continue;
                }
                _ => {}
            }
            let Some(profile_name) = current.as_deref() else {
                return Err(ConfigError::new(line, "key outside [profile] section"));
            };
            if let Some(rest) = key.strip_prefix("control.") {
                let Some((id, field)) = rest.rsplit_once('.') else {
                    return Err(ConfigError::new(
                        line,
                        "expected `control.<id>.<field> = value`",
                    ));
                };
                let id = id.trim();
                validate_control_id(id).map_err(|message| ConfigError::new(line, message))?;
                let entry = if let Some(index) =
                    pending.iter().position(|(existing, _)| existing == id)
                {
                    &mut pending[index].1
                } else {
                    pending.push((id.to_string(), PendingControl::new(line)));
                    &mut pending.last_mut().expect("just pushed pending control").1
                };
                match field {
                    "type" => {
                        if entry.kind.is_some() {
                            return Err(ConfigError::new(
                                line,
                                format!("duplicate control id {id:?}"),
                            ));
                        }
                        if value.is_empty() {
                            return Err(ConfigError::new(line, "control type cannot be empty"));
                        }
                        entry.kind = Some(value.to_string());
                    }
                    "label" => entry.label = Some(value.to_string()),
                    "gamepad_binding" => {
                        entry.gamepad_binding = (!value.is_empty()).then(|| value.to_string());
                    }
                    "center" | "center_x_y" => {
                        let (x, y) = parse_point(value, line, key)?;
                        entry.center_x = Some(x);
                        entry.center_y = Some(y);
                    }
                    "center_x" => entry.center_x = Some(parse_coord(value, line, key)?),
                    "center_y" => entry.center_y = Some(parse_coord(value, line, key)?),
                    "radius" => entry.radius = Some(parse_number(value, line, key)?),
                    "binding" | "key" | "input" => {
                        entry.binding = Some(canonical_binding(value));
                    }
                    "target" | "target_x_y" | "point" => {
                        let (x, y) = parse_point(value, line, key)?;
                        entry.target_x = Some(x);
                        entry.target_y = Some(y);
                    }
                    "target_x" | "x" => entry.target_x = Some(parse_coord(value, line, key)?),
                    "target_y" | "y" => entry.target_y = Some(parse_coord(value, line, key)?),
                    "hold" => entry.hold = Some(parse_bool(value, line, key)?),
                    "repeat_ms" => entry.repeat_ms = Some(parse_u32(value, line, key)?),
                    "sensitivity" => entry.sensitivity = Some(parse_number(value, line, key)?),
                    "toggle_key" => entry.toggle_key = Some(canonical_binding(value)),
                    "sample_box" | "sample" => {
                        let (x, y, w, h) = parse_sample_box(value, line, key)?;
                        entry.sample_x = Some(x);
                        entry.sample_y = Some(y);
                        entry.sample_w = Some(w);
                        entry.sample_h = Some(h);
                    }
                    "sample_x" => entry.sample_x = Some(parse_number(value, line, key)?),
                    "sample_y" => entry.sample_y = Some(parse_number(value, line, key)?),
                    "sample_w" | "sample_width" => {
                        entry.sample_w = Some(parse_number(value, line, key)?);
                    }
                    "sample_h" | "sample_height" => {
                        entry.sample_h = Some(parse_number(value, line, key)?);
                    }
                    "sample_center" => {
                        let (x, y) = parse_point(value, line, key)?;
                        entry.sample_center_x = Some(x);
                        entry.sample_center_y = Some(y);
                    }
                    "sample_center_x" => {
                        entry.sample_center_x = Some(parse_coord(value, line, key)?);
                    }
                    "sample_center_y" => {
                        entry.sample_center_y = Some(parse_coord(value, line, key)?);
                    }
                    "color" | "rgb" | "expected_rgb" | "expected_color" => {
                        entry.color = Some(parse_color(value, line, key)?);
                    }
                    "tolerance" => {
                        entry.tolerance = Some(parse_clamped_u8(value, line, key)?);
                    }
                    "priority" => entry.priority = Some(parse_i32(value, line, key)?),
                    "cooldown_ms" => entry.cooldown_ms = Some(parse_u32(value, line, key)?),
                    "interval_ms" => entry.interval_ms = Some(parse_u32(value, line, key)?),
                    "enabled" => entry.enabled = Some(parse_bool(value, line, key)?),
                    other => {
                        return Err(ConfigError::new(
                            line,
                            format!("unknown control field {other:?}"),
                        ));
                    }
                }
                continue;
            }
            let profile = config
                .profiles
                .get_mut(profile_name)
                .expect("current profile exists");
            match key {
                "dpad_center_x" => profile.dpad_center.0 = parse_coord(value, line, key)?,
                "dpad_center_y" => profile.dpad_center.1 = parse_coord(value, line, key)?,
                "dpad_radius" => {
                    let radius = parse_number(value, line, key)?;
                    if radius <= 0.0 || radius > 1.0 {
                        return Err(ConfigError::new(
                            line,
                            "dpad_radius: expected a value in (0.0, 1.0]",
                        ));
                    }
                    profile.dpad_radius = radius;
                }
                "look_center_x" => profile.look_center.0 = parse_coord(value, line, key)?,
                "look_center_y" => profile.look_center.1 = parse_coord(value, line, key)?,
                "look_sensitivity" => {
                    let sensitivity = parse_number(value, line, key)?;
                    if sensitivity <= 0.0 {
                        return Err(ConfigError::new(
                            line,
                            "look_sensitivity: expected a value greater than 0",
                        ));
                    }
                    profile.look_sensitivity = sensitivity;
                }
                "look_toggle_key" => {
                    if value.is_empty() || value.contains(['\n', '\r', '=']) {
                        return Err(ConfigError::new(line, "invalid look_toggle_key"));
                    }
                    profile.look_toggle_key = canonical_binding(value);
                }
                _ => {
                    if let Some(tap_key) = key.strip_prefix("tap.") {
                        let tap_key = tap_key.trim();
                        if tap_key.is_empty() || tap_key.contains('=') {
                            return Err(ConfigError::new(line, "invalid tap key"));
                        }
                        let point = parse_point(value, line, key)?;
                        profile.taps.insert(canonical_binding(tap_key), point);
                    } else {
                        return Err(ConfigError::new(line, format!("unknown key {key:?}")));
                    }
                }
            }
        }
        if let Some(name) = current.as_deref()
            && !pending.is_empty()
        {
            let profile = config
                .profiles
                .get_mut(name)
                .expect("current profile exists");
            finish_pending_controls(profile, std::mem::take(&mut pending))?;
        }
        config
            .validate()
            .map_err(|message| ConfigError::new(0, message))?;
        Ok(config)
    }

    /// Serializes top-level preferences and profiles in deterministic order.
    #[must_use]
    pub fn serialize(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!(
            "active_profile = {}\n",
            self.active_profile.as_deref().unwrap_or("")
        ));
        out.push_str(&format!("enabled = {}\n", self.enabled));
        out.push_str(&format!("overlay_mode = {}\n", self.overlay_mode.as_str()));
        out.push_str(&format!("mouse_to_touch = {}\n", self.mouse_to_touch));
        out.push_str(&format!("pen_to_touch = {}\n", self.pen_to_touch));
        out.push_str(&format!("right_click_back = {}\n", self.right_click_back));
        out.push_str(&format!("wheel_to_swipe = {}\n", self.wheel_to_swipe));
        for (index, (name, profile)) in self.profiles.iter().enumerate() {
            if index > 0 {
                out.push('\n');
            }
            out.push_str(&format!("[profile {name}]\n"));
            out.push_str(&format!("dpad_center_x = {}\n", profile.dpad_center.0));
            out.push_str(&format!("dpad_center_y = {}\n", profile.dpad_center.1));
            out.push_str(&format!("dpad_radius = {}\n", profile.dpad_radius));
            out.push_str(&format!("look_center_x = {}\n", profile.look_center.0));
            out.push_str(&format!("look_center_y = {}\n", profile.look_center.1));
            out.push_str(&format!(
                "look_sensitivity = {}\n",
                profile.look_sensitivity
            ));
            out.push_str(&format!(
                "look_toggle_key = {}\n",
                canonical_binding(&profile.look_toggle_key)
            ));
            for (key, (x, y)) in &profile.taps {
                out.push_str(&format!("tap.{} = {x}, {y}\n", canonical_binding(key)));
            }
            for control in &profile.controls {
                let id = control.id();
                out.push_str(&format!("control.{id}.type = {}\n", control.kind_name()));
                if let Some(binding) = control.gamepad_binding() {
                    out.push_str(&format!(
                        "control.{id}.gamepad_binding = {}\n",
                        canonical_binding(binding)
                    ));
                }
                match control {
                    KeymapControl::Joystick {
                        center,
                        radius,
                        label,
                        ..
                    } => {
                        out.push_str(&format!("control.{id}.center_x = {}\n", center.0));
                        out.push_str(&format!("control.{id}.center_y = {}\n", center.1));
                        out.push_str(&format!("control.{id}.radius = {radius}\n"));
                        out.push_str(&format!("control.{id}.label = {label}\n"));
                    }
                    KeymapControl::TapHold {
                        binding,
                        target,
                        hold,
                        repeat_ms,
                        label,
                        ..
                    } => {
                        out.push_str(&format!(
                            "control.{id}.binding = {}\n",
                            canonical_binding(binding)
                        ));
                        out.push_str(&format!("control.{id}.target_x = {}\n", target.0));
                        out.push_str(&format!("control.{id}.target_y = {}\n", target.1));
                        out.push_str(&format!("control.{id}.hold = {hold}\n"));
                        if let Some(repeat) = repeat_ms {
                            out.push_str(&format!("control.{id}.repeat_ms = {repeat}\n"));
                        }
                        out.push_str(&format!("control.{id}.label = {label}\n"));
                    }
                    KeymapControl::MouseLook {
                        center,
                        sensitivity,
                        toggle_key,
                        ..
                    } => {
                        out.push_str(&format!("control.{id}.center_x = {}\n", center.0));
                        out.push_str(&format!("control.{id}.center_y = {}\n", center.1));
                        out.push_str(&format!("control.{id}.sensitivity = {sensitivity}\n"));
                        out.push_str(&format!(
                            "control.{id}.toggle_key = {}\n",
                            canonical_binding(toggle_key)
                        ));
                    }
                    KeymapControl::AutoClickIf {
                        target,
                        sample_x,
                        sample_y,
                        sample_w,
                        sample_h,
                        color,
                        tolerance,
                        priority,
                        cooldown_ms,
                        interval_ms,
                        enabled,
                        label,
                        ..
                    } => {
                        out.push_str(&format!("control.{id}.target_x = {}\n", target.0));
                        out.push_str(&format!("control.{id}.target_y = {}\n", target.1));
                        out.push_str(&format!("control.{id}.sample_x = {sample_x}\n"));
                        out.push_str(&format!("control.{id}.sample_y = {sample_y}\n"));
                        out.push_str(&format!("control.{id}.sample_w = {sample_w}\n"));
                        out.push_str(&format!("control.{id}.sample_h = {sample_h}\n"));
                        out.push_str(&format!(
                            "control.{id}.color = {}, {}, {}\n",
                            color[0], color[1], color[2]
                        ));
                        out.push_str(&format!("control.{id}.tolerance = {tolerance}\n"));
                        out.push_str(&format!("control.{id}.priority = {priority}\n"));
                        out.push_str(&format!("control.{id}.cooldown_ms = {cooldown_ms}\n"));
                        out.push_str(&format!("control.{id}.interval_ms = {interval_ms}\n"));
                        out.push_str(&format!("control.{id}.enabled = {enabled}\n"));
                        out.push_str(&format!("control.{id}.label = {label}\n"));
                    }
                }
            }
        }
        out
    }

    /// Validates every profile and the active-profile reference.
    ///
    /// # Errors
    ///
    /// Returns a human-readable message describing the first invalid field.
    pub fn validate(&self) -> Result<(), String> {
        if let Some(name) = self.active_profile.as_deref() {
            validate_profile_name(name)?;
            if !self.profiles.contains_key(name) {
                return Err(format!("active_profile {name:?} does not exist"));
            }
        }
        for (name, profile) in &self.profiles {
            validate_profile_name(name)?;
            if profile.name != *name {
                return Err(format!(
                    "profile key {name:?} does not match profile name {:?}",
                    profile.name
                ));
            }
            profile.validate()?;
        }
        Ok(())
    }

    /// Inserts or replaces a profile by its global name.
    pub fn insert(&mut self, mut profile: KeymapProfile) {
        let name = if profile.name.trim().is_empty() {
            profile.package.trim().to_string()
        } else {
            profile.name.trim().to_string()
        };
        profile.name = name.clone();
        profile.package = profile.package.trim().to_string();
        self.profiles.insert(name, profile);
    }

    /// Validates and saves a profile by its global name.
    ///
    /// # Errors
    ///
    /// Returns a validation message when the profile is invalid.
    pub fn save_profile(&mut self, profile: KeymapProfile) -> Result<(), String> {
        profile.validate()?;
        self.insert(profile);
        Ok(())
    }

    /// Deletes a profile by name, clearing `active_profile` when it pointed at
    /// the deleted profile.
    pub fn delete_profile(&mut self, name: &str) -> Option<KeymapProfile> {
        let removed = self.profiles.remove(name)?;
        if self.active_profile.as_deref() == Some(name) {
            self.active_profile = None;
        }
        Some(removed)
    }

    /// Alias for [`Self::delete_profile`].
    pub fn remove_profile(&mut self, name: &str) -> Option<KeymapProfile> {
        self.delete_profile(name)
    }

    /// Renames an existing profile.
    ///
    /// # Errors
    ///
    /// Returns a message when `old` does not exist, `new` is invalid or
    /// already taken.
    pub fn rename_profile(&mut self, old: &str, new: &str) -> Result<(), String> {
        validate_profile_name(new)?;
        if old == new {
            if self.profiles.contains_key(old) {
                return Ok(());
            }
            return Err(format!("profile {old:?} does not exist"));
        }
        let Some(mut profile) = self.profiles.remove(old) else {
            return Err(format!("profile {old:?} does not exist"));
        };
        if self.profiles.contains_key(new) {
            self.profiles.insert(old.to_string(), profile);
            return Err(format!("profile {new:?} already exists"));
        }
        if profile.package == old {
            profile.package = if validate_profile_package(new).is_ok() {
                new.to_string()
            } else {
                String::new()
            };
        }
        profile.name = new.to_string();
        self.profiles.insert(new.to_string(), profile);
        if self.active_profile.as_deref() == Some(old) {
            self.active_profile = Some(new.to_string());
        }
        Ok(())
    }

    /// Sets or clears the active profile after validating the reference.
    ///
    /// # Errors
    ///
    /// Returns a message when `name` is not a saved profile.
    pub fn set_active_profile(&mut self, name: Option<&str>) -> Result<(), String> {
        if let Some(name) = name {
            validate_profile_name(name)?;
            if !self.profiles.contains_key(name) {
                return Err(format!("profile {name:?} does not exist"));
            }
            self.active_profile = Some(name.to_string());
        } else {
            self.active_profile = None;
        }
        Ok(())
    }

    /// Resolves the active profile, falling back to `default` or the first
    /// saved profile when `active_profile` is unset.
    #[must_use]
    pub fn active_profile_definition(&self) -> Option<&KeymapProfile> {
        if let Some(name) = self.active_profile.as_deref()
            && let Some(profile) = self.profiles.get(name)
        {
            return Some(profile);
        }
        self.profiles
            .get("default")
            .or_else(|| self.profiles.values().next())
    }

    /// Returns the profile with `name`.
    #[must_use]
    pub fn profile(&self, name: &str) -> Option<&KeymapProfile> {
        self.profiles.get(name)
    }

    /// Returns the mutable profile with `name`.
    pub fn profile_mut(&mut self, name: &str) -> Option<&mut KeymapProfile> {
        self.profiles.get_mut(name)
    }

    /// Loads a keymapper config from `path`, returning defaults when the file
    /// does not exist.
    ///
    /// # Errors
    ///
    /// Returns a message when the file cannot be read or parsed.
    pub fn load_from_path(path: &Path) -> Result<Self, String> {
        match std::fs::read_to_string(path) {
            Ok(text) => Self::parse(&text).map_err(|error| format!("{}: {error}", path.display())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(format!("could not read {}: {error}", path.display())),
        }
    }

    /// Validates and writes the keymapper config atomically to `path`.
    ///
    /// # Errors
    ///
    /// Returns a message when validation or the write fails.
    pub fn save_to_path(&self, path: &Path) -> Result<(), String> {
        self.validate()?;
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("could not create {}: {error}", parent.display()))?;
        }
        let temp = path.with_extension(format!("tmp.{}", std::process::id()));
        std::fs::write(&temp, self.serialize())
            .map_err(|error| format!("could not write {}: {error}", temp.display()))?;
        std::fs::rename(&temp, path)
            .map_err(|error| format!("could not replace {}: {error}", path.display()))
    }
}

/// Auto-workspace/fullscreen toggles from `waydroid.conf`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WaydroidSettings {
    /// Move a newly mapped Waydroid window to a dedicated fullscreen workspace.
    pub auto_fullscreen_workspace: bool,
}

impl Default for WaydroidSettings {
    fn default() -> Self {
        Self {
            auto_fullscreen_workspace: true,
        }
    }
}

fn parse_bool(value: &str, line: usize, key: &str) -> Result<bool, ConfigError> {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Ok(true),
        "false" | "0" | "no" | "off" => Ok(false),
        _ => Err(ConfigError::new(
            line,
            format!("{key}: expected true or false"),
        )),
    }
}

impl WaydroidSettings {
    /// Parses `waydroid.conf` (`key = value`, `#`/`;` comments).
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError`] for malformed lines, unknown keys or invalid
    /// boolean values.
    pub fn parse(text: &str) -> Result<Self, ConfigError> {
        let mut auto_fullscreen: Option<bool> = None;
        let mut legacy_workspace: Option<bool> = None;
        let mut legacy_fullscreen: Option<bool> = None;
        for (index, raw) in text.lines().enumerate() {
            let line = index + 1;
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
                continue;
            }
            if trimmed.starts_with('[') {
                return Err(ConfigError::new(line, "unexpected section header"));
            }
            let (key, value) = trimmed
                .split_once('=')
                .ok_or_else(|| ConfigError::new(line, "expected `key = value`"))?;
            match key.trim() {
                "auto_fullscreen_workspace" => {
                    auto_fullscreen = Some(parse_bool(value, line, "auto_fullscreen_workspace")?);
                }
                "auto_workspace" => {
                    legacy_workspace = Some(parse_bool(value, line, "auto_workspace")?);
                }
                "fullscreen" => {
                    legacy_fullscreen = Some(parse_bool(value, line, "fullscreen")?);
                }
                "hide_android_apps_in_launcher" => {
                    let _ = parse_bool(value, line, "hide_android_apps_in_launcher")?;
                }
                other => {
                    return Err(ConfigError::new(line, format!("unknown key {other:?}")));
                }
            }
        }
        let auto_fullscreen_workspace = if let Some(value) = auto_fullscreen {
            value
        } else if legacy_workspace.is_some() || legacy_fullscreen.is_some() {
            legacy_workspace.unwrap_or(true) && legacy_fullscreen.unwrap_or(true)
        } else {
            true
        };
        Ok(Self {
            auto_fullscreen_workspace,
        })
    }

    /// Serializes the settings in fixed order.
    #[must_use]
    #[allow(dead_code)]
    pub fn serialize(&self) -> String {
        format!(
            "auto_fullscreen_workspace = {}\n",
            self.auto_fullscreen_workspace
        )
    }
}

fn config_dir_with(xdg_config_home: Option<&Path>, home: Option<&Path>) -> Option<PathBuf> {
    let base = xdg_config_home
        .filter(|path| path.is_absolute())
        .map(Path::to_path_buf)
        .or_else(|| home.map(|home| home.join(".config")))?;
    Some(base.join(CONFIG_DIR))
}

/// `$XDG_CONFIG_HOME/delima/waydroid-keymapper.conf` from environment.
#[must_use]
pub fn default_keymapper_config_path() -> PathBuf {
    let xdg = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
    let home = std::env::var_os("HOME").map(PathBuf::from);
    config_dir_with(xdg.as_deref(), home.as_deref())
        .map(|dir| dir.join(KEYMAPPER_CONFIG_FILE))
        .unwrap_or_default()
}

/// `$XDG_CONFIG_HOME/delima/waydroid.conf` from environment.
#[must_use]
pub fn default_waydroid_config_path() -> PathBuf {
    let xdg = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
    let home = std::env::var_os("HOME").map(PathBuf::from);
    config_dir_with(xdg.as_deref(), home.as_deref())
        .map(|dir| dir.join(WAYDROID_CONFIG_FILE))
        .unwrap_or_default()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Stamp {
    modified: Option<SystemTime>,
    len: u64,
}

fn stamp_of(path: &Path) -> Option<Stamp> {
    if path.as_os_str().is_empty() {
        return None;
    }
    std::fs::metadata(path).ok().map(|metadata| Stamp {
        modified: metadata.modified().ok(),
        len: metadata.len(),
    })
}

struct WatchedFile<T> {
    path: PathBuf,
    current: T,
    stamp: Option<Stamp>,
    checked: Instant,
    load: fn(&str) -> Result<T, String>,
    default: fn() -> T,
    label: &'static str,
}

impl<T: Clone + PartialEq> WatchedFile<T> {
    fn at(
        path: PathBuf,
        load: fn(&str) -> Result<T, String>,
        default: fn() -> T,
        label: &'static str,
    ) -> Self {
        let mut watched = Self {
            stamp: stamp_of(&path),
            path,
            current: default(),
            checked: Instant::now(),
            load,
            default,
            label,
        };
        watched.current = watched.read_initial();
        watched
    }

    fn read_initial(&self) -> T {
        if self.path.as_os_str().is_empty() {
            return (self.default)();
        }
        match std::fs::read_to_string(&self.path) {
            Ok(text) => match (self.load)(&text) {
                Ok(value) => value,
                Err(error) => {
                    warn!(path = %self.path.display(), %error, "ignoring malformed {}", self.label);
                    (self.default)()
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (self.default)(),
            Err(error) => {
                warn!(path = %self.path.display(), %error, "failed to read {}", self.label);
                (self.default)()
            }
        }
    }

    fn reload_inner(&mut self) -> Option<T> {
        let stamp = stamp_of(&self.path);
        if stamp == self.stamp {
            return None;
        }
        self.stamp = stamp;
        let next = if self.path.as_os_str().is_empty() {
            (self.default)()
        } else {
            match std::fs::read_to_string(&self.path) {
                Ok(text) => match (self.load)(&text) {
                    Ok(value) => value,
                    Err(error) => {
                        warn!(path = %self.path.display(), %error, "ignoring malformed {}", self.label);
                        return None;
                    }
                },
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => (self.default)(),
                Err(error) => {
                    warn!(path = %self.path.display(), %error, "failed to read {}", self.label);
                    return None;
                }
            }
        };
        if next == self.current {
            return None;
        }
        self.current = next.clone();
        Some(next)
    }

    fn poll(&mut self) -> Option<T> {
        if self.checked.elapsed() < POLL_INTERVAL {
            return None;
        }
        self.checked = Instant::now();
        self.reload_inner()
    }

    fn reload_now(&mut self) -> Option<T> {
        self.checked = Instant::now();
        self.reload_inner()
    }

    fn retarget(&mut self, path: PathBuf) {
        self.path = path;
        self.stamp = stamp_of(&self.path);
        self.checked = Instant::now();
        self.current = self.read_initial();
    }

    fn set_current(&mut self, value: T) {
        self.current = value;
        self.stamp = stamp_of(&self.path);
        self.checked = Instant::now();
    }
}

/// Polls `waydroid.conf` for the auto-workspace/fullscreen toggle.
pub struct WaydroidConfigWatcher(WatchedFile<WaydroidSettings>);

impl Default for WaydroidConfigWatcher {
    fn default() -> Self {
        Self::new()
    }
}

impl WaydroidConfigWatcher {
    /// Watches the environment's standard path.
    #[must_use]
    pub fn new() -> Self {
        Self::at(default_waydroid_config_path())
    }

    /// Watches `path`, reading it once up front.
    #[must_use]
    pub fn at(path: PathBuf) -> Self {
        Self(WatchedFile::at(
            path,
            |text| WaydroidSettings::parse(text).map_err(|error| error.to_string()),
            WaydroidSettings::default,
            "waydroid.conf",
        ))
    }

    /// Configuration currently in force.
    #[must_use]
    pub fn current(&self) -> WaydroidSettings {
        self.0.current
    }

    /// Polls at most once per [`POLL_INTERVAL`].
    pub fn poll(&mut self) -> Option<WaydroidSettings> {
        self.0.poll()
    }

    /// Re-reads immediately (window map / tests).
    pub fn reload_now(&mut self) -> Option<WaydroidSettings> {
        self.0.reload_now()
    }

    /// Points the watcher at another file and reloads it.
    pub fn retarget(&mut self, path: PathBuf) {
        self.0.retarget(path);
    }

    /// Sets the in-memory configuration for tests.
    pub fn set_current(&mut self, settings: WaydroidSettings) {
        self.0.set_current(settings);
    }
}

/// Polls `waydroid-keymapper.conf` for the global keymapper configuration.
pub struct KeymapperConfigWatcher(WatchedFile<KeymapperConfig>);

impl Default for KeymapperConfigWatcher {
    fn default() -> Self {
        Self::new()
    }
}

impl KeymapperConfigWatcher {
    /// Watches the environment's standard path.
    #[must_use]
    pub fn new() -> Self {
        Self::at(default_keymapper_config_path())
    }

    /// Watches `path`, reading it once up front.
    #[must_use]
    pub fn at(path: PathBuf) -> Self {
        Self(WatchedFile::at(
            path,
            |text| KeymapperConfig::parse(text).map_err(|error| error.to_string()),
            KeymapperConfig::default,
            "waydroid-keymapper.conf",
        ))
    }

    /// Configuration currently in force.
    #[must_use]
    pub fn current(&self) -> &KeymapperConfig {
        &self.0.current
    }

    /// Mutable access for runtime toggles without touching the file stamp.
    pub fn current_mut(&mut self) -> &mut KeymapperConfig {
        &mut self.0.current
    }

    /// Polls at most once per [`POLL_INTERVAL`].
    pub fn poll(&mut self) -> Option<KeymapperConfig> {
        self.0.poll()
    }

    /// Re-reads immediately (window map / tests).
    pub fn reload_now(&mut self) -> Option<KeymapperConfig> {
        self.0.reload_now()
    }

    /// Points the watcher at another file and reloads it.
    pub fn retarget(&mut self, path: PathBuf) {
        self.0.retarget(path);
    }

    /// Sets the in-memory configuration for tests.
    pub fn set_current(&mut self, config: KeymapperConfig) {
        self.0.set_current(config);
    }
}

/// One real `wl_touch` action emitted by the keymapper.
#[derive(Clone, Debug, PartialEq)]
pub enum TouchAction {
    /// New touch point at a normalized location on the Waydroid window.
    Down {
        /// Reserved slot id.
        slot: u32,
        /// Normalized `(x, y)` inside the Waydroid window.
        point: NormPoint,
    },
    /// Move an existing touch point.
    Motion {
        /// Reserved slot id.
        slot: u32,
        /// Normalized `(x, y)` inside the Waydroid window.
        point: NormPoint,
    },
    /// Release a touch point.
    Up {
        /// Reserved slot id.
        slot: u32,
    },
}

/// Minimum interval between synthetic `wl_touch.motion` frames per slot.
///
/// A 1000 Hz mouse would otherwise push one Wayland motion event per raw
/// report into Android's `InputDispatcher`, whose queue backs up until clicks
/// and drags visibly lag. 4 ms (~240 Hz) is below the refresh interval of a
/// 144/240 Hz panel, so the cursor still moves every frame while the input
/// queue stays bounded.
pub const KEYMAPPER_MOTION_MIN_INTERVAL: Duration = Duration::from_millis(4);

/// One synthetic motion retained until its slot's rate-limit window opens.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct PendingTouchMotion {
    pub slot: u32,
    pub point: NormPoint,
    pub time: u32,
}

/// Rate-limits synthetic keymapper touch motion per slot.
///
/// The newest point of a slot replaces older buffered ones, so a burst of raw
/// input collapses into a single event that carries the final position. A
/// slot's first motion (after [`TouchMotionCoalescer::clear_slot`]) and any
/// motion past the interval are emitted immediately; the rest wait for
/// [`TouchMotionCoalescer::flush_due`] or a `Down`/`Up` flush.
#[derive(Debug)]
pub(crate) struct TouchMotionCoalescer {
    min_interval: Duration,
    last_emit: HashMap<u32, Instant>,
    pending: BTreeMap<u32, PendingTouchMotion>,
    /// Motions deferred instead of written to Wayland, for the perf log.
    coalesced: u64,
}

impl Default for TouchMotionCoalescer {
    fn default() -> Self {
        Self::new()
    }
}

impl TouchMotionCoalescer {
    pub fn new() -> Self {
        Self::with_interval(KEYMAPPER_MOTION_MIN_INTERVAL)
    }

    pub fn with_interval(min_interval: Duration) -> Self {
        Self {
            min_interval,
            last_emit: HashMap::new(),
            pending: BTreeMap::new(),
            coalesced: 0,
        }
    }

    fn can_emit(&self, slot: u32, now: Instant) -> bool {
        self.last_emit
            .get(&slot)
            .is_none_or(|at| now.saturating_duration_since(*at) >= self.min_interval)
    }

    /// Offers one motion. Returns it when the slot's interval has elapsed;
    /// otherwise keeps only the newest point for that slot.
    pub fn push(
        &mut self,
        slot: u32,
        point: NormPoint,
        time: u32,
        now: Instant,
    ) -> Option<TouchAction> {
        if self.can_emit(slot, now) {
            // The new point supersedes anything still buffered for this slot.
            self.pending.remove(&slot);
            self.last_emit.insert(slot, now);
            return Some(TouchAction::Motion { slot, point });
        }
        self.pending.insert(slot, PendingTouchMotion { slot, point, time });
        self.coalesced += 1;
        None
    }

    /// Removes and returns a slot's buffered motion, ignoring the interval.
    ///
    /// `Down`/`Up` call this so a fast click-drag-release cannot lose the
    /// drag's endpoint or reorder it after the release.
    pub fn flush_slot(&mut self, slot: u32, now: Instant) -> Option<PendingTouchMotion> {
        let pending = self.pending.remove(&slot)?;
        self.last_emit.insert(slot, now);
        Some(pending)
    }

    /// Removes every buffered motion whose slot's interval has elapsed.
    ///
    /// Ordered by slot so one frame is deterministic when several synthetic
    /// contacts are moving at once.
    pub fn flush_due(&mut self, now: Instant) -> Vec<PendingTouchMotion> {
        let due: Vec<u32> = self
            .pending
            .keys()
            .copied()
            .filter(|slot| self.can_emit(*slot, now))
            .collect();
        let mut flushed = Vec::with_capacity(due.len());
        for slot in due {
            if let Some(pending) = self.pending.remove(&slot) {
                self.last_emit.insert(slot, now);
                flushed.push(pending);
            }
        }
        flushed
    }

    /// Earliest instant a buffered motion may be emitted.
    pub fn next_deadline(&self) -> Option<Instant> {
        self.pending
            .keys()
            .filter_map(|slot| {
                self.last_emit
                    .get(slot)
                    .map(|at| *at + self.min_interval)
            })
            .min()
    }

    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    /// Drops a slot's throttle and buffered motion (contact started/ended).
    pub fn clear_slot(&mut self, slot: u32) {
        self.pending.remove(&slot);
        self.last_emit.remove(&slot);
    }

    pub fn clear(&mut self) {
        self.pending.clear();
        self.last_emit.clear();
    }

    /// Takes the number of motions collapsed since the last call.
    pub fn take_coalesced(&mut self) -> u64 {
        std::mem::take(&mut self.coalesced)
    }
}

/// Opt-in counters appended to `DELIMA_PERF_LOG`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct TouchInputStats {
    pub down_up: u64,
    pub motion_sent: u64,
    pub motion_coalesced: u64,
    pub physical_events: u64,
    pub max_physical_age_ms: u32,
    pub max_mapped_age_ms: u32,
}

impl TouchInputStats {
    pub(crate) fn record_physical(&mut self, time: u32) {
        self.physical_events += 1;
        self.max_physical_age_ms = self.max_physical_age_ms.max(event_age_ms(time));
    }

    fn record_mapped(&mut self, time: u32) {
        self.max_mapped_age_ms = self.max_mapped_age_ms.max(event_age_ms(time));
    }
}

// libinput timestamps use CLOCK_MONOTONIC and Wayland truncates to u32 ms.
// Zero also denotes internally generated releases without a device timestamp.
fn event_age_ms(time: u32) -> u32 {
    use smithay::utils::{Clock, Monotonic};
    if time == 0 {
        return 0;
    }
    let now: Duration = Clock::<Monotonic>::new().now().into();
    (now.as_millis() as u32).wrapping_sub(time)
}

/// Result of one key event handled by the keymapper.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct KeyOutcome {
    /// Whether the raw key event was consumed by the keymapper.
    pub consumed: bool,
    /// Touch actions to deliver to the focused Waydroid window.
    pub actions: Vec<TouchAction>,
}

/// Directions of the virtual D-Pad.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum DpadDirection {
    /// W key (negative Y).
    Up,
    /// S key (positive Y).
    Down,
    /// A key (negative X).
    Left,
    /// D key (positive X).
    Right,
}

/// Combined unit-clamped vector for the currently held D-Pad directions.
///
/// Screen coordinates have Y pointing down, so W is `(0, -1)` and S is
/// `(0, 1)`. Diagonals such as W+D are normalized to length 1.
#[must_use]
pub fn dpad_vector(up: bool, down: bool, left: bool, right: bool) -> (f64, f64) {
    let x = f64::from(u8::from(right)) - f64::from(u8::from(left));
    let y = f64::from(u8::from(down)) - f64::from(u8::from(up));
    let length = (x * x + y * y).sqrt();
    if length > 1.0 {
        (x / length, y / length)
    } else {
        (x, y)
    }
}

fn dpad_point_from(center: NormPoint, radius: f64, directions: &BTreeSet<DpadDirection>) -> NormPoint {
    let (vx, vy) = dpad_vector(
        directions.contains(&DpadDirection::Up),
        directions.contains(&DpadDirection::Down),
        directions.contains(&DpadDirection::Left),
        directions.contains(&DpadDirection::Right),
    );
    (
        (center.0 + vx * radius).clamp(0.0, 1.0),
        (center.1 + vy * radius).clamp(0.0, 1.0),
    )
}

/// Normalized point for the given held D-Pad directions.
#[must_use]
pub fn dpad_point(
    profile: &KeymapProfile,
    up: bool,
    down: bool,
    left: bool,
    right: bool,
) -> NormPoint {
    let (vx, vy) = dpad_vector(up, down, left, right);
    (
        (profile.dpad_center.0 + vx * profile.dpad_radius).clamp(0.0, 1.0),
        (profile.dpad_center.1 + vy * profile.dpad_radius).clamp(0.0, 1.0),
    )
}

/// Parses a canonical pointer/pen binding token, accepting the compact display
/// aliases and hyphen/underscore spellings used by `waydroid-keymapper.conf`.
#[must_use]
pub fn canonical_pointer_pen_binding(binding: &str) -> Option<&'static str> {
    let normalized = binding
        .trim()
        .to_ascii_lowercase()
        .chars()
        .filter(|character| !matches!(character, '_' | '-' | ' '))
        .collect::<String>();
    match normalized.as_str() {
        "mouseleft" | "mousebtnleft" | "mousebuttonleft" | "lmb" => Some("MouseLeft"),
        "mouseright" | "mousebtnright" | "mousebuttonright" | "rmb" => Some("MouseRight"),
        "mousemiddle" | "mousebtnmiddle" | "mousebuttonmiddle" | "mmb" => Some("MouseMiddle"),
        "mouseside" | "mouse4" | "m4" | "mouseback" => Some("MouseSide"),
        "mouseextra" | "mouse5" | "m5" | "mouseforward" => Some("MouseExtra"),
        "penbtn1" | "penbutton1" | "pen1" => Some("PenBtn1"),
        "penbtn2" | "penbutton2" | "pen2" | "penbarrel" => Some("PenBtn2"),
        "peneraser" | "penbutton3" | "eraser" => Some("PenEraser"),
        _ => None,
    }
}

/// Canonical spelling for a pointer/pen binding token; keyboard keys are
/// returned trimmed and unchanged.
#[must_use]
pub fn canonical_binding(binding: &str) -> String {
    canonical_pointer_pen_binding(binding).map_or_else(
        || binding.trim().to_string(),
        |pointer| pointer.to_string(),
    )
}

/// Stable synthetic key id for a canonical pointer/pen binding. These values
/// live far above evdev keycodes so token presses and keyboard presses can
/// share the runtime's held-binding map without ever colliding.
#[must_use]
pub fn pointer_pen_binding_code(binding: &str) -> Option<u32> {
    let canonical = canonical_pointer_pen_binding(binding)?;
    let index = match canonical {
        "MouseLeft" => 0,
        "MouseRight" => 1,
        "MouseMiddle" => 2,
        "MouseSide" => 3,
        "MouseExtra" => 4,
        "PenBtn1" => 5,
        "PenBtn2" => 6,
        "PenEraser" => 7,
        _ => return None,
    };
    Some(0xE000_0000 + index)
}

/// Normalized travel of one synthetic wheel swipe.
pub const WHEEL_SWIPE_DISTANCE: f64 = 0.08;

/// Builds the `Down -> Motion -> Up` touch sequence for one vertical wheel
/// notch. A positive wheel delta swipes the finger upward (scrolling content
/// down), matching Android's touch-scroll convention.
#[must_use]
pub fn wheel_swipe_actions(point: NormPoint, vertical: f64) -> Vec<TouchAction> {
    let x = point.0.clamp(0.0, 1.0);
    let y = point.1.clamp(0.0, 1.0);
    let (start_y, end_y) = if vertical >= 0.0 {
        let start = (y + WHEEL_SWIPE_DISTANCE * 0.5).min(1.0);
        let end = (start - WHEEL_SWIPE_DISTANCE).max(0.0);
        (start, end)
    } else {
        let start = (y - WHEEL_SWIPE_DISTANCE * 0.5).max(0.0);
        let end = (start + WHEEL_SWIPE_DISTANCE).min(1.0);
        (start, end)
    };
    vec![
        TouchAction::Down {
            slot: WHEEL_TOUCH_SLOT,
            point: (x, start_y),
        },
        TouchAction::Motion {
            slot: WHEEL_TOUCH_SLOT,
            point: (x, end_y),
        },
        TouchAction::Up {
            slot: WHEEL_TOUCH_SLOT,
        },
    ]
}

/// Normalizes a configured key name to match XKB keysym names and characters.
#[must_use]
pub fn normalize_key_name(name: &str) -> String {
    let mut normalized = name.trim().to_ascii_lowercase();
    if let Some(rest) = normalized
        .strip_prefix("key_")
        .or_else(|| normalized.strip_prefix("xk_"))
        .or_else(|| normalized.strip_prefix("xkb_"))
    {
        normalized = rest.to_string();
    }
    match normalized.as_str() {
        "esc" => "escape".to_string(),
        "enter" | "kp_enter" => "return".to_string(),
        "backtick" | "`" => "grave".to_string(),
        "spacebar" => "space".to_string(),
        "lctrl" | "leftctrl" => "control_l".to_string(),
        "rctrl" | "rightctrl" => "control_r".to_string(),
        "lshift" | "leftshift" => "shift_l".to_string(),
        "rshift" | "rightshift" => "shift_r".to_string(),
        "lalt" | "leftalt" => "alt_l".to_string(),
        "ralt" | "rightalt" => "alt_r".to_string(),
        _ => normalized,
    }
}

/// Key symbols collected from one keyboard event, normalized for matching.
#[derive(Clone, Debug, Default)]
pub struct KeySymbols {
    names: Vec<String>,
    chars: Vec<char>,
}

impl KeySymbols {
    /// Builds the matcher from the keysyms carried by one key event.
    #[must_use]
    pub fn from_syms(syms: &[Keysym]) -> Self {
        let mut symbols = Self::default();
        for sym in syms {
            if let Some(name) = sym.name() {
                let normalized = normalize_key_name(name);
                if !normalized.is_empty() && !symbols.names.contains(&normalized) {
                    symbols.names.push(normalized);
                }
            }
            if let Some(ch) = sym.key_char() {
                let ch = ch.to_ascii_lowercase();
                if !symbols.chars.contains(&ch) {
                    symbols.chars.push(ch);
                }
                let text = ch.to_string();
                if !symbols.names.contains(&text) {
                    symbols.names.push(text);
                }
            }
        }
        symbols
    }

    /// Whether any collected symbol matches a configured key name.
    #[must_use]
    pub fn matches(&self, configured: &str) -> bool {
        let target = normalize_key_name(configured);
        if target.is_empty() {
            return false;
        }
        if self.names.iter().any(|name| name == &target) {
            return true;
        }
        let mut chars = target.chars();
        if let (Some(ch), None) = (chars.next(), chars.next())
            && self.chars.contains(&ch.to_ascii_lowercase())
        {
            return true;
        }
        false
    }

    fn dpad_direction(&self) -> Option<DpadDirection> {
        if self.matches("w") {
            Some(DpadDirection::Up)
        } else if self.matches("s") {
            Some(DpadDirection::Down)
        } else if self.matches("a") {
            Some(DpadDirection::Left)
        } else if self.matches("d") {
            Some(DpadDirection::Right)
        } else {
            None
        }
    }
}

/// The input spelling currently being matched against profile controls.
enum BindingMatch<'a> {
    Symbols(&'a KeySymbols),
    Token(&'a str),
}

impl BindingMatch<'_> {
    fn matches(&self, configured: &str) -> bool {
        match self {
            Self::Symbols(symbols) => {
                // Pointer/pen tokens are never keyboard keysyms.
                if canonical_pointer_pen_binding(configured).is_some() {
                    return false;
                }
                symbols.matches(configured)
            }
            Self::Token(token) => {
                match (
                    canonical_pointer_pen_binding(token),
                    canonical_pointer_pen_binding(configured),
                ) {
                    (Some(left), Some(right)) => left == right,
                    (None, None) => token.trim().eq_ignore_ascii_case(configured.trim()),
                    _ => false,
                }
            }
        }
    }

    fn dpad_direction(&self) -> Option<DpadDirection> {
        match self {
            Self::Symbols(symbols) => symbols.dpad_direction(),
            Self::Token(_) => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BoundKey {
    Joystick {
        control: usize,
        direction: DpadDirection,
    },
    TapHold {
        control: usize,
        slot: u32,
    },
    MouseLook {
        control: usize,
    },
}

/// Effective controls for a profile, including legacy-only profiles.
fn effective_controls(profile: &KeymapProfile) -> Vec<KeymapControl> {
    if !profile.controls.is_empty() {
        return profile.controls.clone();
    }
    let mut controls = Vec::with_capacity(profile.taps.len() + 2);
    controls.push(KeymapControl::Joystick {
        id: "legacy_dpad".to_string(),
        gamepad_binding: None,
        center: profile.dpad_center,
        radius: profile.dpad_radius,
        label: "WASD".to_string(),
    });
    controls.push(KeymapControl::MouseLook {
        id: "legacy_look".to_string(),
        gamepad_binding: None,
        center: profile.look_center,
        sensitivity: profile.look_sensitivity,
        toggle_key: profile.look_toggle_key.clone(),
    });
    for (key, point) in &profile.taps {
        controls.push(KeymapControl::TapHold {
            id: format!("legacy_{key}"),
            gamepad_binding: None,
            binding: key.clone(),
            target: *point,
            hold: true,
            repeat_ms: None,
            label: key.clone(),
        });
    }
    controls
}

fn control_slot(controls: &[KeymapControl], index: usize) -> Option<u32> {
    let control = controls.get(index)?;
    match control {
        KeymapControl::Joystick { .. } => {
            let ordinal = controls[..index]
                .iter()
                .filter(|item| matches!(item, KeymapControl::Joystick { .. }))
                .count();
            Some(joystick_slot(ordinal))
        }
        KeymapControl::TapHold { .. } => {
            let ordinal = controls[..index]
                .iter()
                .filter(|item| matches!(item, KeymapControl::TapHold { .. }))
                .count();
            Some(tap_touch_slot(ordinal))
        }
        KeymapControl::MouseLook { .. } => {
            let ordinal = controls[..index]
                .iter()
                .filter(|item| matches!(item, KeymapControl::MouseLook { .. }))
                .count();
            Some(look_slot(ordinal))
        }
        KeymapControl::AutoClickIf { .. } => Some(auto_touch_slot(index)),
    }
}

#[derive(Debug, Default)]
struct JoystickState {
    directions: BTreeSet<DpadDirection>,
    active: bool,
    slot: u32,
}

/// Runtime state of the built-in keymapper.
#[derive(Debug, Default)]
pub struct Keymapper {
    pressed: HashMap<u32, BoundKey>,
    joysticks: HashMap<usize, JoystickState>,
    active_taps: BTreeMap<u32, usize>,
    looks: BTreeMap<usize, (u32, Option<NormPoint>)>,
    mouse_active: bool,
    mouse_point: Option<NormPoint>,
    pen_active: bool,
    pen_point: Option<NormPoint>,
    gamepad_buttons: u32,
    gamepad_taps: HashMap<u32, u32>,
    gamepad_joysticks: HashMap<usize, u32>,
    gamepad_looks: HashMap<usize, (u32, NormPoint)>,
    auto_click_last_fired: HashMap<String, Instant>,
    auto_click_last_sample: HashMap<String, Instant>,
}

impl Keymapper {
    /// Creates an idle keymapper.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether any mouse-look control is currently active.
    #[must_use]
    pub fn look_active(&self) -> bool {
        self.looks.values().any(|(_, point)| point.is_some())
    }

    /// Normalized anchor of the first active mouse-look touch, if any.
    #[must_use]
    pub fn look_point(&self) -> Option<NormPoint> {
        self.looks.values().find_map(|(_, point)| *point)
    }

    /// Whether mouse-to-touch is holding a synthetic touch.
    #[must_use]
    pub fn mouse_active(&self) -> bool {
        self.mouse_active
    }

    /// Whether pen-to-touch is holding a synthetic touch.
    #[must_use]
    pub fn pen_active(&self) -> bool {
        self.pen_active
    }

    /// Whether any key is held or synthetic touch is active.
    #[must_use]
    pub fn has_active_state(&self) -> bool {
        !self.pressed.is_empty()
            || self.joysticks.values().any(|state| state.active)
            || !self.active_taps.is_empty()
            || self.look_active()
            || self.mouse_active
            || self.pen_active
            || !self.gamepad_taps.is_empty()
            || !self.gamepad_joysticks.is_empty()
            || !self.gamepad_looks.is_empty()
    }

    /// Maps one raw gamepad sample onto active keymapper controls.
    ///
    /// - Buttons fire `TapHold` controls matching `gamepad_binding` (or a
    ///   `pad:`/`gamepad:` prefixed `binding`).
    /// - The left stick drives the active `Joystick` control around its
    ///   center within its radius, releasing inside `deadzone`.
    /// - The right stick drives `MouseLook` when configured (or the sole
    ///   `MouseLook` control in the profile), releasing inside `deadzone`.
    pub fn handle_gamepad_sample(
        &mut self,
        profile: Option<&KeymapProfile>,
        sample: crate::gamepad::PadSample,
        deadzone: f32,
    ) -> Vec<TouchAction> {
        let Some(profile) = profile else {
            return Vec::new();
        };
        let controls = effective_controls(profile);
        let deadzone = deadzone.clamp(0.05, 0.8);
        let mut actions = Vec::new();

        // 1. Buttons -> TapHold controls.
        let prev = self.gamepad_buttons;
        let next = sample.buttons;
        self.gamepad_buttons = next;
        for button in crate::gamepad::PadButton::ALL {
            let mask = 1u32 << (button as u8);
            let was_down = (prev & mask) != 0;
            let is_down = (next & mask) != 0;
            if was_down == is_down {
                continue;
            }
            if is_down {
                let matched = controls.iter().enumerate().find_map(|(index, control)| {
                    let KeymapControl::TapHold {
                        gamepad_binding,
                        binding,
                        target,
                        ..
                    } = control
                    else {
                        return None;
                    };
                    let hit = gamepad_binding
                        .as_deref()
                        .is_some_and(|spec| gamepad_button_matches(spec, button))
                        || ((binding.to_ascii_lowercase().starts_with("pad:")
                            || binding.to_ascii_lowercase().starts_with("gamepad:"))
                            && gamepad_button_matches(binding, button));
                    if hit {
                        Some((control_slot(&controls, index)?, *target))
                    } else {
                        None
                    }
                });
                if let Some((slot, target)) = matched {
                    self.gamepad_taps.insert(mask, slot);
                    actions.push(TouchAction::Down {
                        slot,
                        point: (target.0.clamp(0.0, 1.0), target.1.clamp(0.0, 1.0)),
                    });
                }
            } else if let Some(slot) = self.gamepad_taps.remove(&mask) {
                actions.push(TouchAction::Up { slot });
            }
        }

        // 2. Left stick -> Joystick control.
        let (lx, ly) = sample.left;
        let lmag = (lx * lx + ly * ly).sqrt();
        let joystick = controls.iter().enumerate().find_map(|(index, control)| {
            let KeymapControl::Joystick {
                center,
                radius,
                gamepad_binding,
                ..
            } = control
            else {
                return None;
            };
            let allowed = gamepad_binding.as_deref().is_none_or(|spec| {
                let s = spec.trim().to_ascii_lowercase();
                let s = s.strip_prefix("pad:").or_else(|| s.strip_prefix("gamepad:")).unwrap_or(&s);
                matches!(s, "" | "left_stick" | "lstick" | "leftstick" | "ls")
            });
            if allowed {
                Some((index, control_slot(&controls, index)?, *center, *radius))
            } else {
                None
            }
        });
        if let Some((index, slot, center, radius)) = joystick {
            if lmag >= deadzone {
                let scale = radius * f64::from(lmag.min(1.0) / lmag.max(f32::EPSILON));
                let point = (
                    (center.0 + f64::from(lx) * scale).clamp(0.0, 1.0),
                    (center.1 + f64::from(ly) * scale).clamp(0.0, 1.0),
                );
                if self.gamepad_joysticks.insert(index, slot).is_some() {
                    actions.push(TouchAction::Motion { slot, point });
                } else {
                    actions.push(TouchAction::Down { slot, point });
                }
            } else if let Some(slot) = self.gamepad_joysticks.remove(&index) {
                actions.push(TouchAction::Up { slot });
            }
        } else {
            for (_, slot) in self.gamepad_joysticks.drain() {
                actions.push(TouchAction::Up { slot });
            }
        }

        // 3. Right stick -> MouseLook control.
        let (rx, ry) = sample.right;
        let rmag = (rx * rx + ry * ry).sqrt();
        let look = controls.iter().enumerate().find_map(|(index, control)| {
            let KeymapControl::MouseLook {
                center,
                sensitivity,
                gamepad_binding,
                ..
            } = control
            else {
                return None;
            };
            let allowed = gamepad_binding.as_deref().is_none_or(|spec| {
                let s = spec.trim().to_ascii_lowercase();
                let s = s.strip_prefix("pad:").or_else(|| s.strip_prefix("gamepad:")).unwrap_or(&s);
                matches!(s, "" | "right_stick" | "rstick" | "rightstick" | "rs")
            });
            if allowed {
                Some((index, control_slot(&controls, index)?, *center, *sensitivity))
            } else {
                None
            }
        });
        if let Some((index, slot, center, sensitivity)) = look {
            if rmag >= deadzone {
                let step = 0.018 * sensitivity.clamp(0.2, 4.0);
                let prev = self
                    .gamepad_looks
                    .get(&index)
                    .map_or(center, |(_, point)| *point);
                let point = (
                    (prev.0 + f64::from(rx) * step).clamp(0.0, 1.0),
                    (prev.1 + f64::from(ry) * step).clamp(0.0, 1.0),
                );
                let existed = self.gamepad_looks.insert(index, (slot, point)).is_some();
                if existed {
                    actions.push(TouchAction::Motion { slot, point });
                } else {
                    actions.push(TouchAction::Down {
                        slot,
                        point: (center.0.clamp(0.0, 1.0), center.1.clamp(0.0, 1.0)),
                    });
                    actions.push(TouchAction::Motion { slot, point });
                }
            } else if let Some((slot, _)) = self.gamepad_looks.remove(&index) {
                actions.push(TouchAction::Up { slot });
            }
        } else {
            for (_, (slot, _)) in self.gamepad_looks.drain() {
                actions.push(TouchAction::Up { slot });
            }
        }

        actions
    }

    /// Handles one key event for the active global profile.
    ///
    /// F1/F2 master toggles are handled by the compositor state before this
    /// method is called; this method maps profile controls.
    pub fn handle_key(
        &mut self,
        profile: Option<&KeymapProfile>,
        syms: &[Keysym],
        keycode: u32,
        pressed: bool,
    ) -> KeyOutcome {
        let symbols = KeySymbols::from_syms(syms);
        self.handle_matched(profile, &BindingMatch::Symbols(&symbols), keycode, pressed)
    }

    /// Handles one canonical pointer/pen binding token (`MouseRight`,
    /// `PenBtn1`, …) exactly like a keyboard key.
    pub fn handle_binding(
        &mut self,
        profile: Option<&KeymapProfile>,
        binding: &str,
        code: u32,
        pressed: bool,
    ) -> KeyOutcome {
        self.handle_matched(profile, &BindingMatch::Token(binding), code, pressed)
    }

    fn handle_matched(
        &mut self,
        profile: Option<&KeymapProfile>,
        matcher: &BindingMatch<'_>,
        keycode: u32,
        pressed: bool,
    ) -> KeyOutcome {
        if pressed {
            let Some(profile) = profile else {
                return KeyOutcome::default();
            };
            if self.pressed.contains_key(&keycode) {
                return KeyOutcome {
                    consumed: true,
                    actions: Vec::new(),
                };
            }
            let controls = effective_controls(profile);
            let mut actions = Vec::new();

            // Joystick controls consume WASD directions.
            if let Some(direction) = matcher.dpad_direction() {
                let found = controls.iter().enumerate().find_map(|(index, control)| {
                    let KeymapControl::Joystick {
                        center, radius, ..
                    } = control
                    else {
                        return None;
                    };
                    Some((index, *center, *radius))
                });
                if let Some((index, center, radius)) = found {
                    let Some(slot) = control_slot(&controls, index) else {
                        return KeyOutcome::default();
                    };
                    self.pressed.insert(
                        keycode,
                        BoundKey::Joystick {
                            control: index,
                            direction,
                        },
                    );
                    let state = self.joysticks.entry(index).or_default();
                    state.slot = slot;
                    state.directions.insert(direction);
                    if !state.active {
                        state.active = true;
                        actions.push(TouchAction::Down {
                            slot,
                            point: (center.0.clamp(0.0, 1.0), center.1.clamp(0.0, 1.0)),
                        });
                    }
                    let point = dpad_point_from(center, radius, &state.directions);
                    actions.push(TouchAction::Motion { slot, point });
                    return KeyOutcome {
                        consumed: true,
                        actions,
                    };
                }
            }

            // Mouse-look toggle keys.
            if let Some((index, center)) = controls.iter().enumerate().find_map(|(index, control)| {
                let KeymapControl::MouseLook {
                    center,
                    toggle_key,
                    ..
                } = control
                else {
                    return None;
                };
                matcher
                    .matches(toggle_key)
                    .then_some((index, *center))
            }) {
                let Some(slot) = control_slot(&controls, index) else {
                    return KeyOutcome::default();
                };
                self.pressed
                    .insert(keycode, BoundKey::MouseLook { control: index });
                if self.looks.get(&index).and_then(|(_, point)| *point).is_some() {
                    self.looks.insert(index, (slot, None));
                    actions.push(TouchAction::Up { slot });
                } else {
                    let center = (center.0.clamp(0.0, 1.0), center.1.clamp(0.0, 1.0));
                    self.looks.insert(index, (slot, Some(center)));
                    actions.push(TouchAction::Down {
                        slot,
                        point: center,
                    });
                }
                return KeyOutcome {
                    consumed: true,
                    actions,
                };
            }

            // Tap/Hold controls.
            if let Some((index, slot, target)) = controls.iter().enumerate().find_map(|(index, control)| {
                let KeymapControl::TapHold {
                    binding, target, ..
                } = control
                else {
                    return None;
                };
                matcher
                    .matches(binding)
                    .then(|| (index, control_slot(&controls, index).unwrap_or(0), *target))
            }) {
                if slot == 0 {
                    return KeyOutcome::default();
                }
                self.pressed.insert(
                    keycode,
                    BoundKey::TapHold {
                        control: index,
                        slot,
                    },
                );
                if self.active_taps.insert(slot, index).is_none() {
                    actions.push(TouchAction::Down {
                        slot,
                        point: (target.0.clamp(0.0, 1.0), target.1.clamp(0.0, 1.0)),
                    });
                }
                return KeyOutcome {
                    consumed: true,
                    actions,
                };
            }
            return KeyOutcome::default();
        }

        let Some(bound) = self.pressed.remove(&keycode) else {
            return KeyOutcome::default();
        };
        let controls = profile.map(effective_controls).unwrap_or_default();
        let mut actions = Vec::new();
        match bound {
            BoundKey::Joystick {
                control: index,
                direction,
            } => {
                let (slot, center, radius) = match controls.get(index) {
                    Some(KeymapControl::Joystick {
                        center, radius, ..
                    }) => (
                        control_slot(&controls, index).unwrap_or(DPAD_TOUCH_SLOT),
                        *center,
                        *radius,
                    ),
                    _ => (
                        DPAD_TOUCH_SLOT,
                        profile.map_or(DEFAULT_DPAD_CENTER, |p| p.dpad_center),
                        profile.map_or(DEFAULT_DPAD_RADIUS, |p| p.dpad_radius),
                    ),
                };
                let state = self.joysticks.entry(index).or_default();
                state.slot = slot;
                state.directions.remove(&direction);
                if state.directions.is_empty() {
                    if state.active {
                        state.active = false;
                        actions.push(TouchAction::Up { slot });
                    }
                    self.joysticks.remove(&index);
                } else if state.active && profile.is_some() {
                    let point = dpad_point_from(center, radius, &state.directions);
                    actions.push(TouchAction::Motion { slot, point });
                } else if state.active {
                    state.active = false;
                    state.directions.clear();
                    self.pressed.retain(|_, action| {
                        !matches!(action, BoundKey::Joystick { control, .. } if *control == index)
                    });
                    actions.push(TouchAction::Up { slot });
                }
            }
            BoundKey::TapHold { control, slot } => {
                let _ = control;
                self.active_taps.remove(&slot);
                actions.push(TouchAction::Up { slot });
            }
            BoundKey::MouseLook { control } => {
                let _ = control;
            }
        }
        KeyOutcome {
            consumed: true,
            actions,
        }
    }

    /// Converts a relative pointer delta into mouse-look touch motion.
    pub fn relative_motion(
        &mut self,
        profile: &KeymapProfile,
        dx: f64,
        dy: f64,
        width: f64,
        height: f64,
    ) -> Option<TouchAction> {
        if width <= 0.0 || height <= 0.0 || !dx.is_finite() || !dy.is_finite() {
            return None;
        }
        let controls = effective_controls(profile);
        let (index, slot, _center, sensitivity, old) = controls
            .iter()
            .enumerate()
            .find_map(|(index, control)| {
                let KeymapControl::MouseLook {
                    center,
                    sensitivity,
                    ..
                } = control
                else {
                    return None;
                };
                let slot = control_slot(&controls, index)?;
                let old = self
                    .looks
                    .get(&index)
                    .and_then(|(_, point)| *point)?;
                Some((index, slot, *center, *sensitivity, old))
            })?;
        let nx = (old.0 + dx * sensitivity / width).clamp(0.0, 1.0);
        let ny = (old.1 + dy * sensitivity / height).clamp(0.0, 1.0);
        self.looks.insert(index, (slot, Some((nx, ny))));
        if (nx - old.0).abs() < f64::EPSILON && (ny - old.1).abs() < f64::EPSILON {
            return None;
        }
        Some(TouchAction::Motion {
            slot,
            point: (nx, ny),
        })
    }

    /// Starts mouse-to-touch on [`MOUSE_TOUCH_SLOT`].
    pub fn mouse_down(&mut self, point: NormPoint) -> Option<TouchAction> {
        if self.mouse_active {
            return None;
        }
        let point = (point.0.clamp(0.0, 1.0), point.1.clamp(0.0, 1.0));
        self.mouse_active = true;
        self.mouse_point = Some(point);
        Some(TouchAction::Down {
            slot: MOUSE_TOUCH_SLOT,
            point,
        })
    }

    /// Moves an active mouse-to-touch point.
    pub fn mouse_motion(&mut self, point: NormPoint) -> Option<TouchAction> {
        if !self.mouse_active {
            return None;
        }
        let point = (point.0.clamp(0.0, 1.0), point.1.clamp(0.0, 1.0));
        if self.mouse_point == Some(point) {
            return None;
        }
        self.mouse_point = Some(point);
        Some(TouchAction::Motion {
            slot: MOUSE_TOUCH_SLOT,
            point,
        })
    }

    /// Ends mouse-to-touch on [`MOUSE_TOUCH_SLOT`].
    pub fn mouse_up(&mut self) -> Option<TouchAction> {
        if !self.mouse_active {
            return None;
        }
        self.mouse_active = false;
        self.mouse_point = None;
        Some(TouchAction::Up {
            slot: MOUSE_TOUCH_SLOT,
        })
    }

    /// Starts pen-to-touch on [`PEN_TOUCH_SLOT`].
    pub fn pen_down(&mut self, point: NormPoint) -> Option<TouchAction> {
        if self.pen_active {
            return None;
        }
        let point = (point.0.clamp(0.0, 1.0), point.1.clamp(0.0, 1.0));
        self.pen_active = true;
        self.pen_point = Some(point);
        Some(TouchAction::Down {
            slot: PEN_TOUCH_SLOT,
            point,
        })
    }

    /// Moves an active pen-to-touch point.
    pub fn pen_motion(&mut self, point: NormPoint) -> Option<TouchAction> {
        if !self.pen_active {
            return None;
        }
        let point = (point.0.clamp(0.0, 1.0), point.1.clamp(0.0, 1.0));
        if self.pen_point == Some(point) {
            return None;
        }
        self.pen_point = Some(point);
        Some(TouchAction::Motion {
            slot: PEN_TOUCH_SLOT,
            point,
        })
    }

    /// Ends pen-to-touch on [`PEN_TOUCH_SLOT`].
    pub fn pen_up(&mut self) -> Option<TouchAction> {
        if !self.pen_active {
            return None;
        }
        self.pen_active = false;
        self.pen_point = None;
        Some(TouchAction::Up {
            slot: PEN_TOUCH_SLOT,
        })
    }

    /// Builds the synthetic vertical swipe for one wheel notch.
    #[must_use]
    pub fn wheel_swipe(&mut self, point: NormPoint, vertical: f64) -> Vec<TouchAction> {
        wheel_swipe_actions(point, vertical)
    }

    /// AutoClickIf rules whose sampling interval elapsed at `now`, ordered by
    /// descending priority. Returns `(rule_id, sample_center)`.
    pub fn auto_click_rules_due(
        &mut self,
        profile: &KeymapProfile,
        now: Instant,
    ) -> Vec<(String, NormPoint)> {
        self.prune_auto_click_state(profile);
        let mut due = Vec::new();
        for rule in profile.active_auto_clicks() {
            let KeymapControl::AutoClickIf {
                id,
                interval_ms,
                sample_x,
                sample_y,
                sample_w,
                sample_h,
                ..
            } = rule
            else {
                continue;
            };
            // Explicit non-zero values are honoured above the floor; an
            // unset/zero value or any faster interval is clamped so a config
            // cannot force a full output readback on every tick.
            let interval_ms = (*interval_ms).max(MIN_AUTO_CLICK_INTERVAL_MS);
            let ready = self.auto_click_last_sample.get(id).is_none_or(|last| {
                now.saturating_duration_since(*last)
                    >= Duration::from_millis(u64::from(interval_ms))
            });
            if ready {
                self.auto_click_last_sample.insert(id.clone(), now);
                due.push((
                    id.clone(),
                    (sample_x + sample_w / 2.0, sample_y + sample_h / 2.0),
                ));
            }
        }
        due
    }

    /// Evaluates the profile's AutoClickIf rules against the supplied sampled
    /// colors. Matching rules are considered in descending priority order and
    /// gated by each rule's `cooldown_ms`. Returns a brief down/up tap for the
    /// first eligible rule.
    pub fn evaluate_auto_clicks(
        &mut self,
        profile: &KeymapProfile,
        samples: &BTreeMap<String, [u8; 3]>,
        now: Instant,
    ) -> Vec<TouchAction> {
        self.prune_auto_click_state(profile);
        for rule in profile.active_auto_clicks() {
            let KeymapControl::AutoClickIf {
                id,
                target,
                cooldown_ms,
                ..
            } = rule
            else {
                continue;
            };
            let Some(rgb) = samples.get(id).copied() else {
                continue;
            };
            if !rule.matches_color(rgb).unwrap_or(false) {
                continue;
            }
            let cooled = self.auto_click_last_fired.get(id).is_none_or(|last| {
                now.saturating_duration_since(*last)
                    >= Duration::from_millis(u64::from(*cooldown_ms))
            });
            if !cooled {
                // The highest-priority matching rule gates the result even
                // while its own cooldown is still running.
                return Vec::new();
            }
            self.auto_click_last_fired.insert(id.clone(), now);
            let index = profile
                .controls
                .iter()
                .position(|control| control.id() == id)
                .unwrap_or(0);
            let slot = auto_touch_slot(index);
            let point = (target.0.clamp(0.0, 1.0), target.1.clamp(0.0, 1.0));
            return vec![
                TouchAction::Down { slot, point },
                TouchAction::Up { slot },
            ];
        }
        Vec::new()
    }

    /// Alias for [`Self::evaluate_auto_clicks`].
    pub fn tick_auto_clicks(
        &mut self,
        profile: &KeymapProfile,
        samples: &BTreeMap<String, [u8; 3]>,
        now: Instant,
    ) -> Vec<TouchAction> {
        self.evaluate_auto_clicks(profile, samples, now)
    }

    /// Drops cached sampling and cooldown timestamps for AutoClickIf rules
    /// that are no longer present in `profile`.
    ///
    /// Called before each sampling/evaluation pass so a rule removed and
    /// later re-added cannot inherit a stale cooldown or sampling timestamp,
    /// and the maps stay bounded by the active profile's rule count.
    fn prune_auto_click_state(&mut self, profile: &KeymapProfile) {
        let live: BTreeSet<&str> = profile
            .controls
            .iter()
            .filter(|control| matches!(control, KeymapControl::AutoClickIf { .. }))
            .map(KeymapControl::id)
            .collect();
        self.auto_click_last_sample
            .retain(|id, _| live.contains(id.as_str()));
        self.auto_click_last_fired
            .retain(|id, _| live.contains(id.as_str()));
    }

    /// Releases every active keymapper touch and clears all held state.
    ///
    /// Also clears the AutoClickIf sampling/cooldown timestamps: config
    /// reloads release through here before the new profile's rules run, so a
    /// removed rule cannot leave an unbounded entry or give a re-added id a
    /// stale cooldown.
    pub fn release_all(&mut self) -> Vec<TouchAction> {
        let mut slots = BTreeSet::new();
        slots.extend(self.active_taps.keys().copied());
        for (_, state) in &self.joysticks {
            if state.active {
                slots.insert(state.slot);
            }
        }
        for (slot, point) in self.looks.values() {
            if point.is_some() {
                slots.insert(*slot);
            }
        }
        if self.mouse_active {
            slots.insert(MOUSE_TOUCH_SLOT);
        }
        if self.pen_active {
            slots.insert(PEN_TOUCH_SLOT);
        }
        slots.extend(self.gamepad_taps.values().copied());
        slots.extend(self.gamepad_joysticks.values().copied());
        slots.extend(self.gamepad_looks.values().map(|(slot, _)| *slot));
        let actions = slots
            .into_iter()
            .map(|slot| TouchAction::Up { slot })
            .collect();
        self.pressed.clear();
        self.joysticks.clear();
        self.active_taps.clear();
        self.looks.clear();
        self.mouse_active = false;
        self.mouse_point = None;
        self.pen_active = false;
        self.pen_point = None;
        self.gamepad_buttons = 0;
        self.gamepad_taps.clear();
        self.gamepad_joysticks.clear();
        self.gamepad_looks.clear();
        self.auto_click_last_fired.clear();
        self.auto_click_last_sample.clear();
        actions
    }
}

/// Returns whether a configured `gamepad_binding` string matches `button`.
///
/// Accepts case-insensitive aliases with optional `pad:` or `gamepad:` prefix
/// (for example `A`, `south`, `cross`, `pad:RB`, `gamepad:dpad_up`).
#[must_use]
pub fn gamepad_button_matches(binding: &str, button: crate::gamepad::PadButton) -> bool {
    use crate::gamepad::PadButton;
    let raw = binding.trim().to_ascii_lowercase();
    let name = raw
        .strip_prefix("gamepad:")
        .or_else(|| raw.strip_prefix("pad:"))
        .unwrap_or(&raw)
        .trim();
    match button {
        PadButton::South => matches!(name, "south" | "a" | "cross" | "btn_south"),
        PadButton::East => matches!(name, "east" | "b" | "circle" | "btn_east"),
        PadButton::West => matches!(name, "west" | "x" | "square" | "btn_west"),
        PadButton::North => matches!(name, "north" | "y" | "triangle" | "btn_north"),
        PadButton::LB => matches!(name, "lb" | "l1" | "left_bumper" | "btn_tl"),
        PadButton::RB => matches!(name, "rb" | "r1" | "right_bumper" | "btn_tr"),
        PadButton::LT => matches!(name, "lt" | "l2" | "left_trigger" | "btn_tl2"),
        PadButton::RT => matches!(name, "rt" | "r2" | "right_trigger" | "btn_tr2"),
        PadButton::Start => matches!(name, "start" | "menu" | "options" | "btn_start"),
        PadButton::Select => matches!(name, "select" | "back" | "share" | "view" | "btn_select"),
        PadButton::DPadUp => matches!(name, "dpad_up" | "dpadup" | "up"),
        PadButton::DPadDown => matches!(name, "dpad_down" | "dpaddown" | "down"),
        PadButton::DPadLeft => matches!(name, "dpad_left" | "dpadleft" | "left"),
        PadButton::DPadRight => matches!(name, "dpad_right" | "dpadright" | "right"),
        PadButton::LeftStickClick => matches!(name, "l3" | "ls" | "left_stick_click" | "btn_thumbl"),
        PadButton::RightStickClick => matches!(name, "r3" | "rs" | "right_stick_click" | "btn_thumbr"),
    }
}

/// Geometry of the focused Waydroid window used to turn normalized points
/// into global compositor coordinates for Smithay's touch handle.
#[derive(Clone, Debug)]
pub(crate) struct TouchTarget {
    /// Surface origin Smithay subtracts from a global touch location.
    pub surface: WlSurface,
    pub origin: Point<f64, Logical>,
    /// Origin of the window content (its geometry) for normalized mapping.
    ///
    /// A CSD client's `geometry().loc` puts its content inside the surface;
    /// the protocol anchor stays the surface origin while `global_point` and
    /// `normalized_point` must cover the content the user actually sees.
    pub content_origin: Point<f64, Logical>,
    pub width: f64,
    pub height: f64,
}

impl TouchTarget {
    pub fn global_point(&self, point: NormPoint) -> Point<f64, Logical> {
        Point::from((
            self.content_origin.x + point.0.clamp(0.0, 1.0) * self.width,
            self.content_origin.y + point.1.clamp(0.0, 1.0) * self.height,
        ))
    }

    pub fn normalized_point(&self, location: Point<f64, Logical>) -> NormPoint {
        if self.width <= 0.0 || self.height <= 0.0 {
            return (0.0, 0.0);
        }
        (
            ((location.x - self.content_origin.x) / self.width).clamp(0.0, 1.0),
            ((location.y - self.content_origin.y) / self.height).clamp(0.0, 1.0),
        )
    }
}

/// Delivers one buffered motion for `target`.
fn deliver_pending_motion(
    touch: &smithay::input::touch::TouchHandle<State>,
    state: &mut State,
    target: &TouchTarget,
    pending: PendingTouchMotion,
) {
    touch.motion(
        state,
        Some((target.surface.clone(), target.origin)),
        &TouchMotion {
            slot: reserved_touch_slot(pending.slot),
            location: target.global_point(pending.point),
            time: pending.time,
        },
    );
    if state.input_diagnostics {
        state.touch_input_stats.motion_sent += 1;
        state.touch_input_stats.record_mapped(pending.time);
    }
}

/// Delivers keymapper touch actions through Smithay's real `TouchHandle`.
///
/// Synthetic motion is rate-limited per slot; `Down`/`Up` are never delayed
/// and flush the slot's buffered motion first, so the final point of a fast
/// click-drag-release reaches the client in order.
pub(crate) fn apply_touch_actions(state: &mut State, actions: &[TouchAction], time: u32) {
    if actions.is_empty() {
        return;
    }
    let Some(touch) = state.seat().get_touch() else {
        return;
    };
    let target = state.keymapper_touch_target();
    let now = Instant::now();
    let mut sent = false;
    for action in actions {
        match action {
            TouchAction::Down { slot, point } => {
                if let Some(pending) = state.keymapper_motion_coalescer.flush_slot(*slot, now)
                    && let Some(target) = target.as_ref()
                {
                    deliver_pending_motion(&touch, state, target, pending);
                    sent = true;
                }
                // A new contact starts a fresh throttle window.
                state.keymapper_motion_coalescer.clear_slot(*slot);
                if let Some(target) = target.as_ref() {
                    touch.down(
                        state,
                        Some((target.surface.clone(), target.origin)),
                        &TouchDown {
                            slot: reserved_touch_slot(*slot),
                            location: target.global_point(*point),
                            serial: SERIAL_COUNTER.next_serial(),
                            time,
                        },
                    );
                    sent = true;
                    if state.input_diagnostics {
                        state.touch_input_stats.down_up += 1;
                        state.touch_input_stats.record_mapped(time);
                    }
                }
            }
            TouchAction::Motion { slot, point } => {
                if let Some(action) =
                    state
                        .keymapper_motion_coalescer
                        .push(*slot, *point, time, now)
                {
                    let TouchAction::Motion { slot, point } = action else {
                        continue;
                    };
                    if let Some(target) = target.as_ref() {
                        touch.motion(
                            state,
                            Some((target.surface.clone(), target.origin)),
                            &TouchMotion {
                                slot: reserved_touch_slot(slot),
                                location: target.global_point(point),
                                time,
                            },
                        );
                        sent = true;
                        if state.input_diagnostics {
                            state.touch_input_stats.motion_sent += 1;
                            state.touch_input_stats.record_mapped(time);
                        }
                    }
                }
            }
            TouchAction::Up { slot } => {
                if let Some(pending) = state.keymapper_motion_coalescer.flush_slot(*slot, now)
                    && let Some(target) = target.as_ref()
                {
                    deliver_pending_motion(&touch, state, target, pending);
                }
                touch.up(
                    state,
                    &TouchUp {
                        slot: reserved_touch_slot(*slot),
                        serial: SERIAL_COUNTER.next_serial(),
                        time,
                    },
                );
                sent = true;
                if state.input_diagnostics {
                    state.touch_input_stats.down_up += 1;
                    state.touch_input_stats.record_mapped(time);
                }
                state.keymapper_motion_coalescer.clear_slot(*slot);
            }
        }
    }
    if sent {
        touch.frame(state);
        state.touch_flush_pending = true;
    }
}

/// Emits buffered synthetic motion whose per-slot interval has elapsed.
///
/// Returns the next wakeup the backend must arm while motion is still held:
/// without it the finger would freeze at whatever point fell inside the last
/// throttle window instead of reaching its final resting position.
pub(crate) fn flush_pending_touch_motion(state: &mut State, now: Instant) -> Option<Instant> {
    if !state.keymapper_motion_coalescer.has_pending() {
        return None;
    }
    let due = state.keymapper_motion_coalescer.flush_due(now);
    if !due.is_empty() {
        let Some(target) = state.keymapper_touch_target() else {
            // Focus left Waydroid: stale synthetic motion must never leak to
            // whichever surface the pointer lands on next.
            state.keymapper_motion_coalescer.clear();
            return None;
        };
        let Some(touch) = state.seat().get_touch() else {
            state.keymapper_motion_coalescer.clear();
            return None;
        };
        for pending in due {
            deliver_pending_motion(&touch, state, &target, pending);
        }
        touch.frame(state);
        state.touch_flush_pending = true;
    }
    state.keymapper_motion_coalescer.next_deadline()
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::input::keyboard::keysyms;

    fn profile() -> KeymapProfile {
        let mut profile = KeymapProfile::new("default");
        profile.dpad_center = (0.5, 0.5);
        profile.dpad_radius = 0.2;
        profile.look_center = (0.75, 0.5);
        profile.look_sensitivity = 1.0;
        profile.look_toggle_key = "F10".to_string();
        profile.taps.insert("E".to_string(), (0.9, 0.2));
        profile.taps.insert("Space".to_string(), (0.1, 0.8));
        profile
    }

    fn press(k: &mut Keymapper, p: &KeymapProfile, keycode: u32, sym: Keysym) -> KeyOutcome {
        k.handle_key(Some(p), &[sym], keycode, true)
    }

    fn release(k: &mut Keymapper, p: &KeymapProfile, keycode: u32, sym: Keysym) -> KeyOutcome {
        k.handle_key(Some(p), &[sym], keycode, false)
    }

    #[test]
    fn dpad_vector_single_and_diagonal() {
        assert_eq!(dpad_vector(true, false, false, false), (0.0, -1.0));
        assert_eq!(dpad_vector(false, true, false, false), (0.0, 1.0));
        assert_eq!(dpad_vector(false, false, true, false), (-1.0, 0.0));
        assert_eq!(dpad_vector(false, false, false, true), (1.0, 0.0));
        let (x, y) = dpad_vector(true, false, false, true);
        let expected = std::f64::consts::FRAC_1_SQRT_2;
        assert!((x - expected).abs() < 1e-9);
        assert!((y + expected).abs() < 1e-9);
        assert!((x * x + y * y - 1.0).abs() < 1e-9);
        assert_eq!(dpad_vector(true, true, false, false), (0.0, 0.0));

        let p = profile();
        assert_eq!(dpad_point(&p, true, false, false, false), (0.5, 0.3));
        let (px, py) = dpad_point(&p, true, false, false, true);
        assert!((px - (0.5 + expected * 0.2)).abs() < 1e-9);
        assert!((py - (0.5 - expected * 0.2)).abs() < 1e-9);
    }

    #[test]
    fn dpad_emits_center_down_then_diagonal_motion_and_up() {
        let p = profile();
        let mut k = Keymapper::new();
        let down = press(&mut k, &p, 25, Keysym::new(keysyms::KEY_w));
        assert!(down.consumed);
        assert_eq!(
            down.actions,
            vec![
                TouchAction::Down {
                    slot: DPAD_TOUCH_SLOT,
                    point: (0.5, 0.5),
                },
                TouchAction::Motion {
                    slot: DPAD_TOUCH_SLOT,
                    point: (0.5, 0.3),
                },
            ]
        );

        let diagonal = press(&mut k, &p, 40, Keysym::new(keysyms::KEY_d));
        let expected = std::f64::consts::FRAC_1_SQRT_2;
        match &diagonal.actions[..] {
            [TouchAction::Motion { slot, point }] => {
                assert_eq!(*slot, DPAD_TOUCH_SLOT);
                assert!((point.0 - (0.5 + expected * 0.2)).abs() < 1e-9);
                assert!((point.1 - (0.5 - expected * 0.2)).abs() < 1e-9);
            }
            other => panic!("unexpected diagonal actions: {other:?}"),
        }

        let up_w = release(&mut k, &p, 25, Keysym::new(keysyms::KEY_w));
        assert_eq!(
            up_w.actions,
            vec![TouchAction::Motion {
                slot: DPAD_TOUCH_SLOT,
                point: (0.7, 0.5),
            }]
        );
        let up_d = release(&mut k, &p, 40, Keysym::new(keysyms::KEY_d));
        assert_eq!(
            up_d.actions,
            vec![TouchAction::Up {
                slot: DPAD_TOUCH_SLOT,
            }]
        );
        assert!(!k.has_active_state());
    }

    #[test]
    fn tap_bindings_use_distinct_down_and_up_slots() {
        let p = profile();
        let mut k = Keymapper::new();
        let e_down = press(&mut k, &p, 18, Keysym::new(keysyms::KEY_e));
        assert!(e_down.consumed);
        let space_down = press(&mut k, &p, 57, Keysym::new(keysyms::KEY_space));
        assert!(space_down.consumed);
        let (e_slot, space_slot) = match (&e_down.actions[..], &space_down.actions[..]) {
            (
                [TouchAction::Down {
                    slot: e_slot,
                    point: e_point,
                }],
                [TouchAction::Down {
                    slot: space_slot,
                    point: space_point,
                }],
            ) => {
                assert_eq!(*e_point, (0.9, 0.2));
                assert_eq!(*space_point, (0.1, 0.8));
                (*e_slot, *space_slot)
            }
            other => panic!("unexpected tap actions: {other:?}"),
        };
        assert_ne!(e_slot, space_slot, "each tap key gets its own slot");
        assert_ne!(e_slot, DPAD_TOUCH_SLOT);
        assert_ne!(e_slot, LOOK_TOUCH_SLOT);
        assert!(e_slot >= TAP_TOUCH_SLOT_BASE);
        assert!(space_slot >= TAP_TOUCH_SLOT_BASE);

        let e_up = release(&mut k, &p, 18, Keysym::new(keysyms::KEY_e));
        assert_eq!(e_up.actions, vec![TouchAction::Up { slot: e_slot }]);
        let space_up = release(&mut k, &p, 57, Keysym::new(keysyms::KEY_space));
        assert_eq!(
            space_up.actions,
            vec![TouchAction::Up {
                slot: space_slot
            }]
        );
        assert!(!k.has_active_state());
    }

    #[test]
    fn simultaneous_control_holds_use_distinct_slots() {
        let mut p = KeymapProfile::named("default");
        p.controls.push(KeymapControl::joystick(
            "move",
            (0.2, 0.8),
            0.1,
            "WASD",
        ));
        p.controls.push(KeymapControl::tap_hold(
            "skill_e", "E", (0.8, 0.2), true, None, "E",
        ));
        p.controls.push(KeymapControl::tap_hold(
            "skill_q", "Q", (0.9, 0.2), true, None, "Q",
        ));
        let mut k = Keymapper::new();
        let w = press(&mut k, &p, 25, Keysym::new(keysyms::KEY_w));
        let e = press(&mut k, &p, 18, Keysym::new(keysyms::KEY_e));
        let q = press(&mut k, &p, 24, Keysym::new(keysyms::KEY_q));
        let down_slots: Vec<u32> = [&w, &e, &q]
            .into_iter()
            .flat_map(|outcome| outcome.actions.iter())
            .filter_map(|action| match action {
                TouchAction::Down { slot, .. } => Some(*slot),
                _ => None,
            })
            .collect();
        assert_eq!(down_slots.len(), 3, "three simultaneous downs");
        let unique: BTreeSet<u32> = down_slots.iter().copied().collect();
        assert_eq!(unique.len(), 3, "each active control owns a distinct slot");
        assert!(k.has_active_state());
        assert_eq!(k.release_all().len(), 3);
        assert!(!k.has_active_state());
    }

    #[test]
    fn unbound_keys_are_not_consumed() {
        let p = profile();
        let mut k = Keymapper::new();
        let outcome = press(&mut k, &p, 30, Keysym::new(keysyms::KEY_a));
        assert!(outcome.consumed);
        let unbound = press(&mut k, &p, 19, Keysym::new(keysyms::KEY_r));
        assert!(!unbound.consumed);
        assert!(unbound.actions.is_empty());
        let release_unbound = release(&mut k, &p, 19, Keysym::new(keysyms::KEY_r));
        assert!(!release_unbound.consumed);
    }

    #[test]
    fn mouse_look_toggle_and_edge_reanchoring() {
        let p = profile();
        let mut k = Keymapper::new();
        assert!(!k.look_active());
        assert!(k.relative_motion(&p, 10.0, 10.0, 1000.0, 500.0).is_none());

        let on = press(&mut k, &p, 68, Keysym::new(keysyms::KEY_F10));
        assert!(on.consumed);
        assert!(k.look_active());
        assert_eq!(
            on.actions,
            vec![TouchAction::Down {
                slot: LOOK_TOUCH_SLOT,
                point: (0.75, 0.5),
            }]
        );
        assert_eq!(k.look_point(), Some((0.75, 0.5)));

        let motion = k
            .relative_motion(&p, 100.0, 0.0, 1000.0, 500.0)
            .expect("motion");
        assert_eq!(
            motion,
            TouchAction::Motion {
                slot: LOOK_TOUCH_SLOT,
                point: (0.85, 0.5),
            }
        );
        let _ = k.relative_motion(&p, 500.0, 0.0, 1000.0, 500.0);
        assert_eq!(k.look_point(), Some((1.0, 0.5)));
        let back = k
            .relative_motion(&p, -50.0, 0.0, 1000.0, 500.0)
            .expect("reverse motion");
        assert_eq!(
            back,
            TouchAction::Motion {
                slot: LOOK_TOUCH_SLOT,
                point: (0.95, 0.5),
            }
        );

        let off_release = release(&mut k, &p, 68, Keysym::new(keysyms::KEY_F10));
        assert!(off_release.consumed);
        assert!(off_release.actions.is_empty());
        assert!(k.look_active());
        let off = press(&mut k, &p, 68, Keysym::new(keysyms::KEY_F10));
        assert_eq!(
            off.actions,
            vec![TouchAction::Up {
                slot: LOOK_TOUCH_SLOT,
            }]
        );
        assert!(!k.look_active());
        assert_eq!(k.look_point(), None);
        assert!(k.relative_motion(&p, 10.0, 10.0, 1000.0, 500.0).is_none());
    }

    #[test]
    fn mouse_and_pen_to_touch_use_distinct_slots() {
        let mut k = Keymapper::new();
        assert_eq!(
            k.mouse_down((0.25, 0.25)),
            Some(TouchAction::Down {
                slot: MOUSE_TOUCH_SLOT,
                point: (0.25, 0.25)
            })
        );
        assert_eq!(
            k.pen_down((0.5, 0.5)),
            Some(TouchAction::Down {
                slot: PEN_TOUCH_SLOT,
                point: (0.5, 0.5)
            })
        );
        assert_ne!(MOUSE_TOUCH_SLOT, PEN_TOUCH_SLOT);
        assert_ne!(MOUSE_TOUCH_SLOT, DPAD_TOUCH_SLOT);
        assert_eq!(
            k.mouse_motion((0.5, 0.5)),
            Some(TouchAction::Motion {
                slot: MOUSE_TOUCH_SLOT,
                point: (0.5, 0.5)
            })
        );
        assert_eq!(
            k.pen_motion((0.75, 0.5)),
            Some(TouchAction::Motion {
                slot: PEN_TOUCH_SLOT,
                point: (0.75, 0.5)
            })
        );
        let ups = k.release_all();
        assert!(ups.contains(&TouchAction::Up {
            slot: MOUSE_TOUCH_SLOT
        }));
        assert!(ups.contains(&TouchAction::Up {
            slot: PEN_TOUCH_SLOT
        }));
        assert!(!k.mouse_active());
        assert!(!k.pen_active());
    }

    #[test]
    fn release_all_lifts_every_active_touch() {
        let p = profile();
        let mut k = Keymapper::new();
        let _ = press(&mut k, &p, 25, Keysym::new(keysyms::KEY_w));
        let _ = press(&mut k, &p, 18, Keysym::new(keysyms::KEY_e));
        let _ = press(&mut k, &p, 68, Keysym::new(keysyms::KEY_F10));
        let _ = k.mouse_down((0.1, 0.1));
        let _ = k.pen_down((0.2, 0.2));
        assert!(k.has_active_state());
        let actions = k.release_all();
        assert_eq!(actions.len(), 5);
        assert!(!k.has_active_state());
        assert!(!k.look_active());
        assert!(actions.contains(&TouchAction::Up {
            slot: DPAD_TOUCH_SLOT,
        }));
        assert!(actions.contains(&TouchAction::Up {
            slot: LOOK_TOUCH_SLOT,
        }));
        assert!(actions.contains(&TouchAction::Up {
            slot: MOUSE_TOUCH_SLOT,
        }));
        assert!(actions.contains(&TouchAction::Up {
            slot: PEN_TOUCH_SLOT,
        }));
    }

    fn auto_profile() -> KeymapProfile {
        let mut profile = KeymapProfile::named("default");
        profile.controls.push(KeymapControl::auto_click_if(
            "low",
            (0.2, 0.2),
            (0.1, 0.1, 0.01, 0.01),
            [255, 0, 0],
            10,
            1,
            100,
            100,
            true,
            "low",
        ));
        profile.controls.push(KeymapControl::auto_click_if(
            "high",
            (0.8, 0.8),
            (0.5, 0.5, 0.01, 0.01),
            [255, 0, 0],
            10,
            10,
            100,
            100,
            true,
            "high",
        ));
        profile
    }

    #[test]
    fn auto_click_interval_defaults_to_floor_and_zero_is_clamped() {
        let config = KeymapperConfig::parse(
            "\
[profile default]
control.auto1.type = auto_click_if
control.auto1.target = 0.5, 0.5
control.auto1.sample_box = 0.1, 0.1, 0.02, 0.02
control.auto1.color = #FF0000
",
        )
        .expect("parse without interval");
        let auto = config
            .profile("default")
            .expect("profile")
            .control("auto1")
            .expect("auto");
        let KeymapControl::AutoClickIf { interval_ms, .. } = auto else {
            panic!("expected auto_click_if");
        };
        assert_eq!(*interval_ms, MIN_AUTO_CLICK_INTERVAL_MS);

        let mut profile = KeymapProfile::named("default");
        profile.controls.push(KeymapControl::auto_click_if(
            "zero",
            (0.5, 0.5),
            (0.1, 0.1, 0.02, 0.02),
            [255, 0, 0],
            0,
            0,
            0,
            0,
            true,
            "zero",
        ));
        let now = Instant::now();
        let mut keymapper = Keymapper::new();
        assert_eq!(keymapper.auto_click_rules_due(&profile, now).len(), 1);
        assert!(
            keymapper
                .auto_click_rules_due(
                    &profile,
                    now + Duration::from_millis(u64::from(
                        MIN_AUTO_CLICK_INTERVAL_MS - 1
                    )),
                )
                .is_empty(),
            "a zero interval must not sample on the next tick"
        );
        assert_eq!(
            keymapper
                .auto_click_rules_due(
                    &profile,
                    now + Duration::from_millis(u64::from(MIN_AUTO_CLICK_INTERVAL_MS)),
                )
                .len(),
            1
        );
    }

    #[test]
    fn auto_click_explicit_interval_below_floor_is_clamped() {
        let mut profile = KeymapProfile::named("default");
        profile.controls.push(KeymapControl::auto_click_if(
            "fast",
            (0.5, 0.5),
            (0.1, 0.1, 0.02, 0.02),
            [255, 0, 0],
            0,
            0,
            0,
            50,
            true,
            "fast",
        ));
        let now = Instant::now();
        let mut keymapper = Keymapper::new();
        assert_eq!(keymapper.auto_click_rules_due(&profile, now).len(), 1);
        assert!(
            keymapper
                .auto_click_rules_due(&profile, now + Duration::from_millis(99))
                .is_empty(),
            "a 50 ms interval is clamped to the 100 ms floor"
        );
        assert_eq!(
            keymapper
                .auto_click_rules_due(&profile, now + Duration::from_millis(100))
                .len(),
            1
        );
    }

    #[test]
    fn auto_click_state_prunes_removed_rules_and_release_all_clears_timestamps() {
        let profile = auto_profile();
        let now = Instant::now();
        let mut samples = BTreeMap::new();
        samples.insert("low".to_string(), [255, 0, 0]);
        samples.insert("high".to_string(), [255, 0, 0]);
        let mut k = Keymapper::new();
        assert_eq!(k.auto_click_rules_due(&profile, now).len(), 2);
        assert!(!k.evaluate_auto_clicks(&profile, &samples, now).is_empty());
        assert!(k.auto_click_last_fired.contains_key("high"));

        // A profile that dropped "high" prunes both maps on the next pass.
        let mut narrowed = KeymapProfile::named("default");
        narrowed
            .controls
            .push(profile.control("low").expect("low rule").clone());
        let _ = k.auto_click_rules_due(&narrowed, now + Duration::from_millis(10));
        assert!(!k.auto_click_last_sample.contains_key("high"));
        assert!(!k.auto_click_last_fired.contains_key("high"));

        // Re-adding the same id cannot inherit the old sample or cooldown.
        let due = k.auto_click_rules_due(&profile, now + Duration::from_millis(10));
        assert!(due.iter().any(|(id, _)| id == "high"));
        assert!(
            !k.evaluate_auto_clicks(&profile, &samples, now + Duration::from_millis(10))
                .is_empty(),
            "the re-added rule's cooldown did not survive the prune"
        );

        // `release_all` (the config-reload path) drops every timestamp.
        let _ = k.release_all();
        assert!(k.auto_click_last_sample.is_empty());
        assert!(k.auto_click_last_fired.is_empty());
        assert!(
            !k.evaluate_auto_clicks(&profile, &samples, now + Duration::from_millis(10))
                .is_empty(),
            "release_all clears the cooldown of rules still in the profile"
        );
    }

    #[test]
    fn auto_click_priority_and_cooldown_gating() {
        let profile = auto_profile();
        let now = Instant::now();
        let mut samples = BTreeMap::new();
        samples.insert("low".to_string(), [255, 0, 0]);
        samples.insert("high".to_string(), [255, 0, 0]);
        let mut k = Keymapper::new();
        let actions = k.evaluate_auto_clicks(&profile, &samples, now);
        match actions.as_slice() {
            [TouchAction::Down { slot, point }, TouchAction::Up { slot: up }] => {
                assert_eq!(slot, up);
                assert_eq!(*slot, auto_touch_slot(1), "highest priority rule fires");
                assert_eq!(*point, (0.8, 0.8));
            }
            other => panic!("unexpected auto-click actions: {other:?}"),
        }
        // Cooldown blocks the next tap immediately.
        assert!(k
            .evaluate_auto_clicks(&profile, &samples, now + Duration::from_millis(50))
            .is_empty());
        // After the high rule's cooldown it fires again.
        assert!(!k
            .evaluate_auto_clicks(&profile, &samples, now + Duration::from_millis(101))
            .is_empty());
    }

    #[test]
    fn config_parser_supports_profiles_controls_and_defaults() {
        let text = "\
enabled = true
overlay_mode = labels_only
mouse_to_touch = true
pen_to_touch = true
[profile default]
dpad_center_x = 0.25
dpad_center_y = 0.75
dpad_radius = 0.1
tap.E = 0.9, 0.1
look_toggle_key = F10
control.btn1.type = tap_hold
control.btn1.binding = Q
control.btn1.target_x = 0.4
control.btn1.target_y = 0.6
control.btn1.hold = true
control.auto1.type = auto_click_if
control.auto1.target = 0.5, 0.5
control.auto1.sample_box = 0.1, 0.1, 0.02, 0.02
control.auto1.color = #FF0000
control.auto1.tolerance = 12
control.auto1.priority = 3
control.auto1.cooldown_ms = 250
control.auto1.interval_ms = 50
";
        let config = KeymapperConfig::parse(text).expect("parse");
        assert!(config.enabled);
        assert_eq!(config.overlay_mode, KeymapOverlayMode::LabelsOnly);
        assert!(config.mouse_to_touch);
        assert!(config.pen_to_touch);
        let profile = config.profile("default").expect("profile");
        assert_eq!(profile.dpad_center, (0.25, 0.75));
        assert_eq!(profile.taps.get("E"), Some(&(0.9, 0.1)));
        assert_eq!(profile.controls.len(), 2);
        let auto = profile.control("auto1").expect("auto");
        assert_eq!(auto.priority(), Some(3));
        assert_eq!(auto.matches_color([255, 0, 10]), Some(true));
        let KeymapControl::AutoClickIf { interval_ms, .. } = auto else {
            panic!("expected auto_click_if");
        };
        assert_eq!(*interval_ms, 50, "explicit non-zero intervals are kept");
        let roundtrip = KeymapperConfig::parse(&config.serialize()).expect("roundtrip");
        assert_eq!(roundtrip, config);
    }

    #[test]
    fn config_supports_pointer_pen_options_and_canonical_tokens() {
        let defaults = KeymapperConfig::default();
        assert!(!defaults.right_click_back);
        assert!(defaults.wheel_to_swipe);
        assert_eq!(
            KeymapperConfig::parse("")
                .expect("empty")
                .right_click_back,
            false
        );
        assert!(
            KeymapperConfig::parse("")
                .expect("empty")
                .wheel_to_swipe
        );

        let text = "\
right_click_back = true
wheel_to_swipe = false
[profile default]
control.tap.type = tap_hold
control.tap.binding = mouse_right
control.tap.target_x = 0.5
control.tap.target_y = 0.5
control.tap.hold = true
control.look.type = mouse_look
control.look.center_x = 0.5
control.look.center_y = 0.5
control.look.toggle_key = pen-eraser
";
        let config = KeymapperConfig::parse(text).expect("parse");
        assert!(config.right_click_back);
        assert!(!config.wheel_to_swipe);
        let profile = config.profile("default").expect("profile");
        let tap = profile.control("tap").expect("tap");
        let KeymapControl::TapHold { binding, .. } = tap else {
            panic!("expected tap_hold");
        };
        assert_eq!(binding, "MouseRight");
        let look = profile.control("look").expect("look");
        let KeymapControl::MouseLook { toggle_key, .. } = look else {
            panic!("expected mouse_look");
        };
        assert_eq!(toggle_key, "PenEraser");
        let serialized = config.serialize();
        assert!(serialized.contains("right_click_back = true\n"));
        assert!(serialized.contains("wheel_to_swipe = false\n"));
        assert!(serialized.contains("control.tap.binding = MouseRight\n"));
        assert!(serialized.contains("control.look.toggle_key = PenEraser\n"));
        assert_eq!(
            KeymapperConfig::parse(&serialized).expect("roundtrip"),
            config
        );
        assert!(KeymapperConfig::parse("right_click_back = maybe\n").is_err());
        assert!(KeymapperConfig::parse("wheel_to_swipe = maybe\n").is_err());
    }

    #[test]
    fn runtime_binds_pointer_and_pen_token_controls() {
        let mut profile = KeymapProfile::named("default");
        profile.controls.push(KeymapControl::tap_hold(
            "rmb",
            "MouseRight",
            (0.25, 0.75),
            true,
            None,
            "RMB",
        ));
        profile.controls.push(KeymapControl::MouseLook {
            id: "look".to_string(),
            gamepad_binding: None,
            center: (0.5, 0.5),
            sensitivity: 1.0,
            toggle_key: "PenBtn1".to_string(),
        });
        let mut keymapper = Keymapper::new();
        let rmb = pointer_pen_binding_code("MouseRight").expect("RMB code");
        let down = keymapper.handle_binding(Some(&profile), "MouseRight", rmb, true);
        assert!(down.consumed);
        assert!(matches!(
            down.actions.as_slice(),
            [TouchAction::Down {
                point: (0.25, 0.75),
                ..
            }]
        ));
        let up = keymapper.handle_binding(Some(&profile), "MouseRight", rmb, false);
        assert!(up.consumed);
        assert!(matches!(
            up.actions.as_slice(),
            [TouchAction::Up { .. }]
        ));

        let pen = pointer_pen_binding_code("PenBtn1").expect("pen code");
        let toggle = keymapper.handle_binding(Some(&profile), "PenBtn1", pen, true);
        assert!(toggle.consumed);
        assert!(keymapper.look_active());
        assert!(keymapper.handle_binding(Some(&profile), "PenBtn1", pen, false).consumed);
    }

    #[test]
    fn wheel_swipe_emits_down_motion_up_on_dedicated_slot() {
        let actions = wheel_swipe_actions((0.5, 0.5), 15.0);
        assert_eq!(actions.len(), 3, "Down -> Motion -> Up");
        assert_eq!(
            actions,
            vec![
                TouchAction::Down {
                    slot: WHEEL_TOUCH_SLOT,
                    point: (0.5, 0.54),
                },
                TouchAction::Motion {
                    slot: WHEEL_TOUCH_SLOT,
                    point: (0.5, 0.46),
                },
                TouchAction::Up {
                    slot: WHEEL_TOUCH_SLOT,
                },
            ]
        );
        assert_ne!(WHEEL_TOUCH_SLOT, MOUSE_TOUCH_SLOT);
        assert_ne!(WHEEL_TOUCH_SLOT, PEN_TOUCH_SLOT);
        let reversed = wheel_swipe_actions((0.5, 0.5), -15.0);
        assert!(matches!(
            reversed.as_slice(),
            [
                TouchAction::Down { point: (_, sy), .. },
                TouchAction::Motion { point: (_, ey), .. },
                TouchAction::Up { .. }
            ] if *sy < *ey
        ));
    }

    #[test]
    fn motion_coalescer_caps_rapid_reports_and_keeps_latest() {
        let mut coalescer = TouchMotionCoalescer::with_interval(Duration::from_millis(4));
        let start = Instant::now();
        assert_eq!(
            coalescer.push(MOUSE_TOUCH_SLOT, (0.1, 0.1), 1, start),
            Some(TouchAction::Motion {
                slot: MOUSE_TOUCH_SLOT,
                point: (0.1, 0.1),
            })
        );
        // 40 reports at 1 kHz over 2 ms: every one after the first is inside
        // the 4 ms window and must collapse.
        for step in 1..=40u32 {
            let point = (f64::from(step) / 40.0, 0.5);
            let at = start + Duration::from_micros(u64::from(step) * 50);
            assert_eq!(
                coalescer.push(MOUSE_TOUCH_SLOT, point, step, at),
                None,
                "report {step} must not flood Wayland"
            );
        }
        assert_eq!(coalescer.take_coalesced(), 40);
        assert_eq!(
            coalescer.next_deadline(),
            Some(start + Duration::from_millis(4))
        );
        assert!(coalescer.flush_due(start + Duration::from_micros(3_900)).is_empty());
        let flushed = coalescer.flush_due(start + Duration::from_millis(4));
        assert_eq!(flushed.len(), 1, "one motion per slot per interval");
        assert_eq!(flushed[0].point, (1.0, 0.5));
        assert_eq!(flushed[0].time, 40);
        assert!(!coalescer.has_pending());
        assert_eq!(coalescer.next_deadline(), None);
    }

    #[test]
    fn motion_coalescer_keeps_final_resting_position() {
        let mut coalescer = TouchMotionCoalescer::with_interval(Duration::from_millis(4));
        let start = Instant::now();
        let _ = coalescer.push(PEN_TOUCH_SLOT, (0.2, 0.2), 1, start);
        let _ = coalescer.push(PEN_TOUCH_SLOT, (0.4, 0.4), 2, start + Duration::from_millis(1));
        let _ = coalescer.push(PEN_TOUCH_SLOT, (0.9, 0.8), 3, start + Duration::from_millis(2));
        // Not due yet: the timer path must wait, never drop the point.
        assert!(coalescer.flush_due(start + Duration::from_millis(3)).is_empty());
        assert_eq!(
            coalescer.next_deadline(),
            Some(start + Duration::from_millis(4))
        );
        let flushed = coalescer.flush_due(start + Duration::from_millis(4));
        assert_eq!(flushed.len(), 1);
        assert_eq!(flushed[0].point, (0.9, 0.8));
        assert_eq!(flushed[0].time, 3);
    }

    #[test]
    fn motion_coalescer_flush_slot_preserves_order_before_release() {
        let mut coalescer = TouchMotionCoalescer::with_interval(Duration::from_millis(4));
        let start = Instant::now();
        let _ = coalescer.push(MOUSE_TOUCH_SLOT, (0.1, 0.1), 1, start);
        assert_eq!(
            coalescer.push(
                MOUSE_TOUCH_SLOT,
                (0.7, 0.3),
                2,
                start + Duration::from_millis(1)
            ),
            None
        );
        let pending = coalescer
            .flush_slot(MOUSE_TOUCH_SLOT, start + Duration::from_millis(2))
            .expect("buffered motion flushed before Up");
        assert_eq!(pending.slot, MOUSE_TOUCH_SLOT);
        assert_eq!(pending.point, (0.7, 0.3));
        assert!(!coalescer.has_pending());
        // After the flush the slot's throttle restarts; it is not dropped.
        assert_eq!(
            coalescer.push(
                MOUSE_TOUCH_SLOT,
                (0.8, 0.4),
                3,
                start + Duration::from_millis(3)
            ),
            None
        );
        assert_eq!(coalescer.flush_slot(MOUSE_TOUCH_SLOT, start + Duration::from_millis(3)),
            Some(PendingTouchMotion {
                slot: MOUSE_TOUCH_SLOT,
                point: (0.8, 0.4),
                time: 3,
            }));
    }

    #[test]
    fn motion_coalescer_slots_are_independent() {
        let mut coalescer = TouchMotionCoalescer::with_interval(Duration::from_millis(4));
        let start = Instant::now();
        let _ = coalescer.push(MOUSE_TOUCH_SLOT, (0.1, 0.1), 1, start);
        assert!(matches!(
            coalescer.push(PEN_TOUCH_SLOT, (0.9, 0.9), 1, start),
            Some(TouchAction::Motion {
                slot: PEN_TOUCH_SLOT,
                ..
            })
        ));
        assert!(coalescer.push(MOUSE_TOUCH_SLOT, (0.2, 0.2), 2, start).is_none());
        let flushed = coalescer.flush_due(start + Duration::from_millis(4));
        assert_eq!(flushed.len(), 1);
        assert_eq!(flushed[0].slot, MOUSE_TOUCH_SLOT);
    }

    #[test]
    fn waydroid_settings_default_and_parse() {
        assert!(WaydroidSettings::default().auto_fullscreen_workspace);
        assert!(
            WaydroidSettings::parse("")
                .expect("empty")
                .auto_fullscreen_workspace
        );
        assert!(
            !WaydroidSettings::parse("auto_fullscreen_workspace = false\n")
                .expect("false")
                .auto_fullscreen_workspace
        );
        let parsed = WaydroidSettings::parse("auto_fullscreen_workspace = false\n")
            .expect("serialize parse");
        assert_eq!(
            WaydroidSettings::parse(&parsed.serialize()).expect("roundtrip"),
            parsed
        );
        assert!(
            !WaydroidSettings::parse("auto_workspace = true\nfullscreen = no\n")
                .expect("legacy")
                .auto_fullscreen_workspace
        );
        assert!(WaydroidSettings::parse("auto_fullscreen_workspace = maybe\n").is_err());
        assert!(WaydroidSettings::parse("unknown = true\n").is_err());
    }

    #[test]
    fn gamepad_button_aliases_match() {
        use crate::gamepad::PadButton;
        assert!(gamepad_button_matches("A", PadButton::South));
        assert!(gamepad_button_matches("pad:cross", PadButton::South));
        assert!(gamepad_button_matches("gamepad:RB", PadButton::RB));
        assert!(gamepad_button_matches("l1", PadButton::LB));
        assert!(gamepad_button_matches("dpad_up", PadButton::DPadUp));
        assert!(!gamepad_button_matches("B", PadButton::South));
    }

    #[test]
    fn gamepad_buttons_and_sticks_drive_keymapper_touches() {
        use crate::gamepad::{PadButton, PadSample};
        let mut profile = KeymapProfile::new("default");
        profile.controls.push(KeymapControl::joystick(
            "move",
            (0.2, 0.7),
            0.1,
            "WASD",
        ));
        profile.controls.push(KeymapControl::mouse_look(
            "cam",
            (0.7, 0.5),
            1.0,
            "F10",
        ));
        profile.controls.push(
            KeymapControl::tap_hold("attack", "j", (0.85, 0.8), true, None, "ATK")
                .with_gamepad_binding("A"),
        );

        let mut km = Keymapper::new();
        let down = PadSample {
            buttons: 1 << (PadButton::South as u8),
            left: (1.0, 0.0),
            right: (0.5, 0.0),
        };
        let actions = km.handle_gamepad_sample(Some(&profile), down, 0.15);
        assert!(actions.iter().any(|a| matches!(a, TouchAction::Down { .. })));
        assert!(km.has_active_state());

        let moved = PadSample {
            buttons: 1 << (PadButton::South as u8),
            left: (0.0, 1.0),
            right: (0.5, 0.25),
        };
        let actions = km.handle_gamepad_sample(Some(&profile), moved, 0.15);
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, TouchAction::Motion { .. }))
        );

        let released = km.handle_gamepad_sample(Some(&profile), PadSample::default(), 0.15);
        assert_eq!(released.len(), 3, "tap, joystick and look all release");
        assert!(released.iter().all(|a| matches!(a, TouchAction::Up { .. })));
        assert!(!km.has_active_state());
    }
}
