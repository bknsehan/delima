//! Direct `/dev/input/event*` gamepad reader for DELIMA.
//!
//! libinput has no joystick support and the `input` crate Smithay binds has no
//! joystick type, so this module opens gamepad evdev nodes directly, folds
//! their events into a [`PadSample`], and runs the pure decision layer in
//! [`crate::gamepad`]. It stops at producing [`PadOutput`]; pointer and key
//! injection is wired by a later slice.
//!
//! The reader is deliberately non-exclusive and non-blocking: games keep
//! reading `/dev/input` directly, and the compositor only polls the fds it is
//! handed by [`GamepadDevices::fds`].

// The public device API is consumed by the later wiring slice; until then its
// items are intentionally unused in the non-test build.
#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::fs::OpenOptions;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use evdev::{AbsoluteAxisCode, Device, EventType, KeyCode, PropType};

use crate::gamepad::{GamepadConfig, GamepadState, PadButton, PadOutput, PadSample, step};

const EVENT_TYPE_KEY: u16 = EventType::KEY.0;
const EVENT_TYPE_ABSOLUTE: u16 = EventType::ABSOLUTE.0;

const AXIS_X: u16 = AbsoluteAxisCode::ABS_X.0;
const AXIS_Y: u16 = AbsoluteAxisCode::ABS_Y.0;
const AXIS_RX: u16 = AbsoluteAxisCode::ABS_RX.0;
const AXIS_RY: u16 = AbsoluteAxisCode::ABS_RY.0;
const AXIS_Z: u16 = AbsoluteAxisCode::ABS_Z.0;
const AXIS_RZ: u16 = AbsoluteAxisCode::ABS_RZ.0;
const AXIS_BRAKE: u16 = AbsoluteAxisCode::ABS_BRAKE.0;
const AXIS_GAS: u16 = AbsoluteAxisCode::ABS_GAS.0;
const AXIS_HAT0X: u16 = AbsoluteAxisCode::ABS_HAT0X.0;
const AXIS_HAT0Y: u16 = AbsoluteAxisCode::ABS_HAT0Y.0;

const KEY_BTN_SOUTH: u16 = KeyCode::BTN_SOUTH.code();
const KEY_BTN_EAST: u16 = KeyCode::BTN_EAST.code();
const KEY_BTN_NORTH: u16 = KeyCode::BTN_NORTH.code();
const KEY_BTN_WEST: u16 = KeyCode::BTN_WEST.code();
const KEY_BTN_TL: u16 = KeyCode::BTN_TL.code();
const KEY_BTN_TR: u16 = KeyCode::BTN_TR.code();
const KEY_BTN_TL2: u16 = KeyCode::BTN_TL2.code();
const KEY_BTN_TR2: u16 = KeyCode::BTN_TR2.code();
const KEY_BTN_START: u16 = KeyCode::BTN_START.code();
const KEY_BTN_SELECT: u16 = KeyCode::BTN_SELECT.code();
const KEY_BTN_DPAD_UP: u16 = KeyCode::BTN_DPAD_UP.code();
const KEY_BTN_DPAD_DOWN: u16 = KeyCode::BTN_DPAD_DOWN.code();
const KEY_BTN_DPAD_LEFT: u16 = KeyCode::BTN_DPAD_LEFT.code();
const KEY_BTN_DPAD_RIGHT: u16 = KeyCode::BTN_DPAD_RIGHT.code();
const KEY_BTN_THUMBL: u16 = KeyCode::BTN_THUMBL.code();
const KEY_BTN_THUMBR: u16 = KeyCode::BTN_THUMBR.code();

/// Threshold above which an analog trigger sets its button bit.
const TRIGGER_THRESHOLD: f32 = 0.5;

/// The `(minimum, maximum, flat)` values of one absolute axis.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AxisRange {
    /// Minimum reported value.
    pub minimum: i32,
    /// Maximum reported value.
    pub maximum: i32,
    /// Flat (deadzone) value reported by the kernel.
    pub flat: i32,
}

/// Absolute-axis capabilities for one gamepad.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AxisCaps {
    axes: BTreeMap<u16, AxisRange>,
}

impl AxisCaps {
    /// Creates an empty capability set.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Records the range of one absolute axis.
    pub fn insert(&mut self, code: u16, minimum: i32, maximum: i32, flat: i32) {
        self.axes.insert(
            code,
            AxisRange {
                minimum,
                maximum,
                flat,
            },
        );
    }

    /// Returns the range of an absolute axis, if the device advertises it.
    #[must_use]
    pub fn range(&self, code: u16) -> Option<AxisRange> {
        self.axes.get(&code).copied()
    }
}

/// The capability flags used by device selection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct DeviceCaps {
    abs_x: bool,
    abs_y: bool,
    btn_south: bool,
    btn_stylus: bool,
    btn_tool_pen: bool,
    prop_direct: bool,
    prop_pointer: bool,
}

/// Checks the selection rules, naming the first rejecting rule on failure.
fn qualifies(caps: &DeviceCaps) -> Result<(), &'static str> {
    if !caps.abs_x {
        return Err("missing ABS_X");
    }
    if !caps.abs_y {
        return Err("missing ABS_Y");
    }
    if !caps.btn_south {
        return Err("missing BTN_SOUTH");
    }
    if caps.btn_stylus {
        return Err("tablet button BTN_STYLUS present");
    }
    if caps.btn_tool_pen {
        return Err("tablet button BTN_TOOL_PEN present");
    }
    if caps.prop_direct {
        return Err("INPUT_PROP_DIRECT (touchscreen) present");
    }
    if caps.prop_pointer {
        return Err("INPUT_PROP_POINTER present");
    }
    Ok(())
}

/// Extracts the selection flags from an open evdev device.
fn device_caps(device: &Device) -> DeviceCaps {
    let absolute = device.supported_absolute_axes();
    let keys = device.supported_keys();
    let properties = device.properties();
    let has_abs = |code: AbsoluteAxisCode| absolute.is_some_and(|set| set.contains(code));
    let has_key = |code: KeyCode| keys.is_some_and(|set| set.contains(code));
    DeviceCaps {
        abs_x: has_abs(AbsoluteAxisCode::ABS_X),
        abs_y: has_abs(AbsoluteAxisCode::ABS_Y),
        btn_south: has_key(KeyCode::BTN_SOUTH),
        btn_stylus: has_key(KeyCode::BTN_STYLUS),
        btn_tool_pen: has_key(KeyCode::BTN_TOOL_PEN),
        prop_direct: properties.contains(PropType::DIRECT),
        prop_pointer: properties.contains(PropType::POINTER),
    }
}

/// Applies the selection rules to an open evdev device.
fn classify_device(device: &Device) -> Result<(), &'static str> {
    qualifies(&device_caps(device))
}

/// Normalises a stick axis from its kernel range to `-1.0..=1.0`.
///
/// The axis minimum maps to `-1.0` and maximum to `1.0`, including when the
/// range is inverted (`minimum > maximum`). A zero-width range maps to `0.0`.
fn normalize_stick(range: AxisRange, value: i32) -> f32 {
    let span = f64::from(range.maximum) - f64::from(range.minimum);
    if span == 0.0 {
        return 0.0;
    }
    let fraction = (f64::from(value) - f64::from(range.minimum)) / span;
    let scaled = fraction * 2.0 - 1.0;
    let clamped = scaled.clamp(-1.0, 1.0);
    if clamped.is_finite() {
        clamped as f32
    } else {
        0.0
    }
}

/// Normalises a trigger axis from its kernel range to `0.0..=1.0`.
fn normalize_trigger(range: AxisRange, value: i32) -> f32 {
    let span = f64::from(range.maximum) - f64::from(range.minimum);
    if span == 0.0 {
        return 0.0;
    }
    let fraction = (f64::from(value) - f64::from(range.minimum)) / span;
    let clamped = fraction.clamp(0.0, 1.0);
    if clamped.is_finite() {
        clamped as f32
    } else {
        0.0
    }
}

/// Sets or clears one button bit, returning whether the sample changed.
fn set_button_bit(sample: &mut PadSample, button: PadButton, pressed: bool) -> bool {
    let bit = button.bit();
    let was_pressed = sample.buttons & bit != 0;
    if was_pressed == pressed {
        return false;
    }
    if pressed {
        sample.buttons |= bit;
    } else {
        sample.buttons &= !bit;
    }
    true
}

/// Updates one stick component, returning whether the sample changed.
fn set_axis(slot: &mut f32, value: f32) -> bool {
    if *slot == value {
        false
    } else {
        *slot = value;
        true
    }
}

/// Maps a `BTN_*` key code to its [`PadButton`].
fn key_button(code: u16) -> Option<PadButton> {
    match code {
        KEY_BTN_SOUTH => Some(PadButton::South),
        KEY_BTN_EAST => Some(PadButton::East),
        KEY_BTN_NORTH => Some(PadButton::North),
        KEY_BTN_WEST => Some(PadButton::West),
        KEY_BTN_TL => Some(PadButton::LB),
        KEY_BTN_TR => Some(PadButton::RB),
        KEY_BTN_TL2 => Some(PadButton::LT),
        KEY_BTN_TR2 => Some(PadButton::RT),
        KEY_BTN_START => Some(PadButton::Start),
        KEY_BTN_SELECT => Some(PadButton::Select),
        KEY_BTN_DPAD_UP => Some(PadButton::DPadUp),
        KEY_BTN_DPAD_DOWN => Some(PadButton::DPadDown),
        KEY_BTN_DPAD_LEFT => Some(PadButton::DPadLeft),
        KEY_BTN_DPAD_RIGHT => Some(PadButton::DPadRight),
        KEY_BTN_THUMBL => Some(PadButton::LeftStickClick),
        KEY_BTN_THUMBR => Some(PadButton::RightStickClick),
        _ => None,
    }
}

/// Applies one raw input event to a sample.
///
/// Returns whether the sample changed. Events that are not part of the
/// gamepad mapping, autorepeat events, and values equal to the current sample
/// return `false`. Non-finite axis results are treated as zero.
pub fn apply_event(
    caps: &AxisCaps,
    sample: &mut PadSample,
    event_type: u16,
    code: u16,
    value: i32,
) -> bool {
    match event_type {
        EVENT_TYPE_ABSOLUTE => apply_abs_event(caps, sample, code, value),
        EVENT_TYPE_KEY => {
            let Some(button) = key_button(code) else {
                return false;
            };
            match value {
                0 => set_button_bit(sample, button, false),
                1 => set_button_bit(sample, button, true),
                // 2 is autorepeat; other values are not a state change.
                _ => false,
            }
        }
        _ => false,
    }
}

fn apply_abs_event(caps: &AxisCaps, sample: &mut PadSample, code: u16, value: i32) -> bool {
    let Some(range) = caps.range(code) else {
        return false;
    };
    match code {
        AXIS_X => set_axis(&mut sample.left.0, normalize_stick(range, value)),
        AXIS_Y => set_axis(&mut sample.left.1, normalize_stick(range, value)),
        AXIS_RX => set_axis(&mut sample.right.0, normalize_stick(range, value)),
        AXIS_RY => set_axis(&mut sample.right.1, normalize_stick(range, value)),
        AXIS_Z => {
            if caps.range(AXIS_X).is_some()
                && caps.range(AXIS_Y).is_some()
                && caps.range(AXIS_RX).is_none()
                && caps.range(AXIS_BRAKE).is_some()
            {
                set_axis(&mut sample.right.0, normalize_stick(range, value))
            } else {
                let pressed = normalize_trigger(range, value) > TRIGGER_THRESHOLD;
                set_button_bit(sample, PadButton::LT, pressed)
            }
        }
        AXIS_BRAKE => {
            let pressed = normalize_trigger(range, value) > TRIGGER_THRESHOLD;
            set_button_bit(sample, PadButton::LT, pressed)
        }
        AXIS_RZ => {
            if caps.range(AXIS_X).is_some()
                && caps.range(AXIS_Y).is_some()
                && caps.range(AXIS_RY).is_none()
                && caps.range(AXIS_GAS).is_some()
            {
                set_axis(&mut sample.right.1, normalize_stick(range, value))
            } else {
                let pressed = normalize_trigger(range, value) > TRIGGER_THRESHOLD;
                set_button_bit(sample, PadButton::RT, pressed)
            }
        }
        AXIS_GAS => {
            let pressed = normalize_trigger(range, value) > TRIGGER_THRESHOLD;
            set_button_bit(sample, PadButton::RT, pressed)
        }
        AXIS_HAT0X => {
            let mut changed = set_button_bit(sample, PadButton::DPadLeft, value < 0);
            changed |= set_button_bit(sample, PadButton::DPadRight, value > 0);
            changed
        }
        AXIS_HAT0Y => {
            let mut changed = set_button_bit(sample, PadButton::DPadUp, value < 0);
            changed |= set_button_bit(sample, PadButton::DPadDown, value > 0);
            changed
        }
        _ => false,
    }
}

/// One open, selected gamepad and its per-device decision state.
struct OpenPad {
    device: Device,
    caps: AxisCaps,
    sample: PadSample,
    state: GamepadState,
}

impl OpenPad {
    fn open(path: &Path) -> Option<Self> {
        // NEVER call `.grab()` / `EVIOCGRAB` here. Games read `/dev/input`
        // directly today, and an exclusive grab would make the pad invisible
        // to them. Multiple non-grabbing readers are fine, so this handle is
        // opened read-only and never grabbed.
        let file = OpenOptions::new()
            .read(true)
            // Rule: every fd is non-blocking from the moment it is opened.
            .custom_flags(libc::O_NONBLOCK)
            .open(path)
            .ok()?;
        let device = Device::from_fd(file.into()).ok()?;
        classify_device(&device).ok()?;
        let mut caps = AxisCaps::new();
        for (code, info) in device.get_absinfo().ok()? {
            caps.insert(code.0, info.minimum(), info.maximum(), info.flat());
        }
        Some(Self {
            device,
            caps,
            sample: PadSample::default(),
            state: GamepadState::new(),
        })
    }
}

/// The set of open gamepad devices.
#[derive(Default)]
pub struct GamepadDevices {
    pads: BTreeMap<PathBuf, OpenPad>,
}

impl GamepadDevices {
    /// Creates an empty set without touching the filesystem.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Re-reads `/dev/input`, opening newly appeared gamepads and dropping
    /// vanished ones. Returns the number of newly opened devices.
    pub fn rescan(&mut self) -> usize {
        let entries = match fs::read_dir("/dev/input") {
            Ok(entries) => entries,
            Err(_) => return 0,
        };
        let mut present = BTreeSet::new();
        for entry in entries.flatten() {
            let path = entry.path();
            let is_event_node = path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("event"));
            if is_event_node {
                present.insert(path);
            }
        }
        // Dropping the entry closes the fd and drops the GamepadState.
        self.pads.retain(|path, _| present.contains(path));
        let mut opened = 0;
        for path in present {
            if self.pads.contains_key(&path) {
                continue;
            }
            if let Some(pad) = OpenPad::open(&path) {
                self.pads.insert(path, pad);
                opened += 1;
            }
        }
        opened
    }

    /// Raw file descriptors of every open gamepad, for calloop registration.
    #[must_use]
    pub fn fds(&self) -> Vec<RawFd> {
        self.pads
            .values()
            .map(|pad| pad.device.as_raw_fd())
            .collect()
    }

    /// Drains pending events from every open device and runs [`step`] once for
    /// each device whose sample changed. Never blocks.
    pub fn poll(&mut self, now: Duration, suspend: bool, config: &GamepadConfig) -> Vec<PadOutput> {
        self.poll_with_samples(now, suspend, config).0
    }

    /// Reads every pending evdev event from every open gamepad, returning both
    /// desktop control-mode outputs and any changed raw [`PadSample`]s (used by
    /// the Waydroid keymapper when a gamepad is bound to touch controls).
    pub fn poll_with_samples(
        &mut self,
        now: Duration,
        suspend: bool,
        config: &GamepadConfig,
    ) -> (Vec<PadOutput>, Vec<PadSample>) {
        let mut outputs = Vec::new();
        let mut samples = Vec::new();
        let mut dead = Vec::new();
        for (path, pad) in &mut self.pads {
            let mut changed = false;
            loop {
                let events = match pad.device.fetch_events() {
                    Ok(events) => events,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => {
                        dead.push(path.clone());
                        break;
                    }
                };
                let mut saw_events = false;
                for event in events {
                    saw_events = true;
                    if apply_event(
                        &pad.caps,
                        &mut pad.sample,
                        event.event_type().0,
                        event.code(),
                        event.value(),
                    ) {
                        changed = true;
                    }
                }
                if !saw_events {
                    break;
                }
            }
            if changed {
                samples.push(pad.sample);
                outputs.push(step(&mut pad.state, pad.sample, now, suspend, config));
            }
        }
        for path in dead {
            self.pads.remove(&path);
        }
        (outputs, samples)
    }

    /// Advances time-based gamepad state (chord hold, armed timeout, and
    /// continuous control-mode stick/repeat output) without waiting for new
    /// evdev events.
    pub fn tick(&mut self, now: Duration, suspend: bool, config: &GamepadConfig) -> Vec<PadOutput> {
        let mut outputs = Vec::new();
        for pad in self.pads.values_mut() {
            let active = pad.state.chord_pending()
                || pad.state.mode() == crate::gamepad::ControlMode::Armed
                || pad.state.mode() == crate::gamepad::ControlMode::Control;
            if active {
                outputs.push(step(&mut pad.state, pad.sample, now, suspend, config));
            }
        }
        outputs
    }

    /// Suggested calloop tick interval while any pad needs time-based updates,
    /// or `None` when every pad is idle.
    #[must_use]
    pub fn next_tick_interval(&self) -> Option<Duration> {
        let mut waiting = false;
        for pad in self.pads.values() {
            match pad.state.mode() {
                crate::gamepad::ControlMode::Control => {
                    return Some(Duration::from_millis(16));
                }
                crate::gamepad::ControlMode::Armed => waiting = true,
                crate::gamepad::ControlMode::Normal if pad.state.chord_pending() => waiting = true,
                crate::gamepad::ControlMode::Normal => {}
            }
        }
        waiting.then_some(Duration::from_millis(50))
    }

    /// Number of open gamepads.
    #[must_use]
    pub fn device_count(&self) -> usize {
        self.pads.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caps(entries: &[(u16, i32, i32)]) -> AxisCaps {
        let mut caps = AxisCaps::new();
        for &(code, minimum, maximum) in entries {
            caps.insert(code, minimum, maximum, 0);
        }
        caps
    }

    fn assert_approx(actual: f32, expected: f32, context: &str) {
        assert!(
            (actual - expected).abs() < 1e-5,
            "{context}: expected {expected}, got {actual}"
        );
    }

    fn hori_caps() -> DeviceCaps {
        DeviceCaps {
            abs_x: true,
            abs_y: true,
            btn_south: true,
            ..DeviceCaps::default()
        }
    }

    #[test]
    fn selection_accepts_hori_gamepad() {
        assert_eq!(
            qualifies(&hori_caps()),
            Ok(()),
            "HORI gamepad capability set must be accepted"
        );
    }

    #[test]
    fn selection_rejects_consumer_control() {
        let consumer_control = DeviceCaps::default();
        assert_eq!(
            qualifies(&consumer_control),
            Err("missing ABS_X"),
            "Consumer Control has no ABS_X/ABS_Y and must be rejected by the ABS rule"
        );
    }

    #[test]
    fn selection_rejects_mouse() {
        let mouse = DeviceCaps {
            btn_south: false,
            ..DeviceCaps::default()
        };
        assert_eq!(
            qualifies(&mouse),
            Err("missing ABS_X"),
            "mouse has no absolute axes and must be rejected by the ABS rule"
        );
    }

    #[test]
    fn selection_rejects_touchscreen() {
        let touchscreen = DeviceCaps {
            prop_direct: true,
            ..hori_caps()
        };
        assert_eq!(
            qualifies(&touchscreen),
            Err("INPUT_PROP_DIRECT (touchscreen) present"),
            "touchscreen must be rejected by the INPUT_PROP_DIRECT rule"
        );
    }

    #[test]
    fn selection_rejects_tablet_stylus() {
        let tablet = DeviceCaps {
            btn_stylus: true,
            ..hori_caps()
        };
        assert_eq!(
            qualifies(&tablet),
            Err("tablet button BTN_STYLUS present"),
            "tablet must be rejected by the BTN_STYLUS rule"
        );
    }

    #[test]
    fn selection_rejects_tablet_pen() {
        let tablet = DeviceCaps {
            btn_tool_pen: true,
            ..hori_caps()
        };
        assert_eq!(
            qualifies(&tablet),
            Err("tablet button BTN_TOOL_PEN present"),
            "tablet must be rejected by the BTN_TOOL_PEN rule"
        );
    }

    #[test]
    fn selection_rejects_pointer_property() {
        let pointer = DeviceCaps {
            prop_pointer: true,
            ..hori_caps()
        };
        assert_eq!(
            qualifies(&pointer),
            Err("INPUT_PROP_POINTER present"),
            "device advertising INPUT_PROP_POINTER must be rejected"
        );
    }

    #[test]
    fn selection_rejects_abs_only_without_btn_south() {
        let abs_only = DeviceCaps {
            btn_south: false,
            ..hori_caps()
        };
        assert_eq!(
            qualifies(&abs_only),
            Err("missing BTN_SOUTH"),
            "EV_ABS-only device without BTN_SOUTH must be rejected by the button rule"
        );
    }

    #[test]
    fn stick_normalisation_min_centre_max() {
        let axis_caps = caps(&[(AXIS_X, -100, 100), (AXIS_Y, -100, 100)]);
        let mut sample = PadSample::default();
        assert!(apply_event(
            &axis_caps,
            &mut sample,
            EVENT_TYPE_ABSOLUTE,
            AXIS_X,
            -100
        ));
        assert_approx(sample.left.0, -1.0, "minimum maps to -1");
        assert!(apply_event(
            &axis_caps,
            &mut sample,
            EVENT_TYPE_ABSOLUTE,
            AXIS_X,
            0
        ));
        assert_approx(sample.left.0, 0.0, "centre maps to 0");
        assert!(apply_event(
            &axis_caps,
            &mut sample,
            EVENT_TYPE_ABSOLUTE,
            AXIS_X,
            100
        ));
        assert_approx(sample.left.0, 1.0, "maximum maps to 1");

        assert!(apply_event(
            &axis_caps,
            &mut sample,
            EVENT_TYPE_ABSOLUTE,
            AXIS_Y,
            -100
        ));
        assert_approx(sample.left.1, -1.0, "Y minimum maps to -1");

        let right_caps = caps(&[(AXIS_RX, 0, 100), (AXIS_RY, 0, 100)]);
        assert!(apply_event(
            &right_caps,
            &mut sample,
            EVENT_TYPE_ABSOLUTE,
            AXIS_RX,
            100
        ));
        assert_approx(sample.right.0, 1.0, "right stick maximum maps to 1");
        assert!(apply_event(
            &right_caps,
            &mut sample,
            EVENT_TYPE_ABSOLUTE,
            AXIS_RX,
            50
        ));
        assert_approx(sample.right.0, 0.0, "right stick centre maps to 0");
        assert!(apply_event(
            &right_caps,
            &mut sample,
            EVENT_TYPE_ABSOLUTE,
            AXIS_RY,
            100
        ));
        assert_approx(sample.right.1, 1.0, "right stick maximum maps to 1");
    }

    #[test]
    fn stick_normalisation_inverted_range() {
        let axis_caps = caps(&[(AXIS_X, 100, -100)]);
        let mut sample = PadSample::default();
        assert!(apply_event(
            &axis_caps,
            &mut sample,
            EVENT_TYPE_ABSOLUTE,
            AXIS_X,
            100
        ));
        assert_approx(sample.left.0, -1.0, "inverted range minimum maps to -1");
        assert!(apply_event(
            &axis_caps,
            &mut sample,
            EVENT_TYPE_ABSOLUTE,
            AXIS_X,
            0
        ));
        assert_approx(sample.left.0, 0.0, "inverted range centre maps to 0");
        assert!(apply_event(
            &axis_caps,
            &mut sample,
            EVENT_TYPE_ABSOLUTE,
            AXIS_X,
            -100
        ));
        assert_approx(sample.left.0, 1.0, "inverted range maximum maps to 1");
    }

    #[test]
    fn trigger_threshold_and_release() {
        let axis_caps = caps(&[
            (AXIS_Z, 0, 100),
            (AXIS_RZ, 0, 100),
            (AXIS_BRAKE, 0, 100),
            (AXIS_GAS, 0, 100),
        ]);
        let mut sample = PadSample::default();
        assert!(!apply_event(
            &axis_caps,
            &mut sample,
            EVENT_TYPE_ABSOLUTE,
            AXIS_Z,
            49
        ));
        assert_eq!(
            sample.buttons & PadButton::LT.bit(),
            0,
            "0.49 must not set LT"
        );
        assert!(apply_event(
            &axis_caps,
            &mut sample,
            EVENT_TYPE_ABSOLUTE,
            AXIS_Z,
            51
        ));
        assert_ne!(sample.buttons & PadButton::LT.bit(), 0, "0.51 must set LT");
        assert!(apply_event(
            &axis_caps,
            &mut sample,
            EVENT_TYPE_ABSOLUTE,
            AXIS_Z,
            49
        ));
        assert_eq!(
            sample.buttons & PadButton::LT.bit(),
            0,
            "dropping back to 0.49 must release LT"
        );

        assert!(apply_event(
            &axis_caps,
            &mut sample,
            EVENT_TYPE_ABSOLUTE,
            AXIS_RZ,
            100
        ));
        assert_ne!(sample.buttons & PadButton::RT.bit(), 0, "ABS_RZ sets RT");
        assert!(apply_event(
            &axis_caps,
            &mut sample,
            EVENT_TYPE_ABSOLUTE,
            AXIS_GAS,
            0
        ));
        assert_eq!(sample.buttons & PadButton::RT.bit(), 0, "ABS_GAS clears RT");
        assert!(apply_event(
            &axis_caps,
            &mut sample,
            EVENT_TYPE_ABSOLUTE,
            AXIS_BRAKE,
            100
        ));
        assert_ne!(sample.buttons & PadButton::LT.bit(), 0, "ABS_BRAKE sets LT");
    }

    #[test]
    fn dpad_hat_thresholds_both_directions() {
        let axis_caps = caps(&[(AXIS_HAT0X, -1, 1), (AXIS_HAT0Y, -1, 1)]);
        let mut sample = PadSample::default();
        assert!(apply_event(
            &axis_caps,
            &mut sample,
            EVENT_TYPE_ABSOLUTE,
            AXIS_HAT0X,
            -1
        ));
        assert_ne!(sample.buttons & PadButton::DPadLeft.bit(), 0);
        assert_eq!(sample.buttons & PadButton::DPadRight.bit(), 0);

        assert!(apply_event(
            &axis_caps,
            &mut sample,
            EVENT_TYPE_ABSOLUTE,
            AXIS_HAT0X,
            1
        ));
        assert_eq!(sample.buttons & PadButton::DPadLeft.bit(), 0);
        assert_ne!(sample.buttons & PadButton::DPadRight.bit(), 0);

        assert!(apply_event(
            &axis_caps,
            &mut sample,
            EVENT_TYPE_ABSOLUTE,
            AXIS_HAT0X,
            0
        ));
        assert_eq!(
            sample.buttons & (PadButton::DPadLeft.bit() | PadButton::DPadRight.bit()),
            0
        );

        assert!(apply_event(
            &axis_caps,
            &mut sample,
            EVENT_TYPE_ABSOLUTE,
            AXIS_HAT0Y,
            -1
        ));
        assert_ne!(sample.buttons & PadButton::DPadUp.bit(), 0);
        assert_eq!(sample.buttons & PadButton::DPadDown.bit(), 0);

        assert!(apply_event(
            &axis_caps,
            &mut sample,
            EVENT_TYPE_ABSOLUTE,
            AXIS_HAT0Y,
            1
        ));
        assert_eq!(sample.buttons & PadButton::DPadUp.bit(), 0);
        assert_ne!(sample.buttons & PadButton::DPadDown.bit(), 0);

        assert!(apply_event(
            &axis_caps,
            &mut sample,
            EVENT_TYPE_ABSOLUTE,
            AXIS_HAT0Y,
            0
        ));
        assert_eq!(
            sample.buttons & (PadButton::DPadUp.bit() | PadButton::DPadDown.bit()),
            0
        );
    }

    #[test]
    fn key_press_release_and_autorepeat() {
        let axis_caps = AxisCaps::new();
        let mut sample = PadSample::default();
        assert!(apply_event(
            &axis_caps,
            &mut sample,
            EVENT_TYPE_KEY,
            KEY_BTN_SOUTH,
            1
        ));
        assert_ne!(sample.buttons & PadButton::South.bit(), 0);

        assert!(
            !apply_event(&axis_caps, &mut sample, EVENT_TYPE_KEY, KEY_BTN_SOUTH, 2),
            "autorepeat must report no change"
        );
        assert_ne!(
            sample.buttons & PadButton::South.bit(),
            0,
            "autorepeat must leave the button pressed"
        );

        assert!(apply_event(
            &axis_caps,
            &mut sample,
            EVENT_TYPE_KEY,
            KEY_BTN_SOUTH,
            0
        ));
        assert_eq!(sample.buttons & PadButton::South.bit(), 0);
        assert!(
            !apply_event(&axis_caps, &mut sample, EVENT_TYPE_KEY, KEY_BTN_SOUTH, 0),
            "releasing an already-released button reports no change"
        );
        assert!(
            !apply_event(
                &axis_caps,
                &mut sample,
                EVENT_TYPE_KEY,
                KeyCode::BTN_MODE.code(),
                1
            ),
            "unmapped keys are ignored"
        );
        assert!(
            !apply_event(&axis_caps, &mut sample, 0x00, KEY_BTN_SOUTH, 1),
            "non-key event types are ignored"
        );
    }

    #[test]
    fn key_mapping_covers_every_button() {
        let axis_caps = AxisCaps::new();
        let mappings = [
            (KEY_BTN_SOUTH, PadButton::South),
            (KEY_BTN_EAST, PadButton::East),
            (KEY_BTN_NORTH, PadButton::North),
            (KEY_BTN_WEST, PadButton::West),
            (KEY_BTN_TL, PadButton::LB),
            (KEY_BTN_TR, PadButton::RB),
            (KEY_BTN_START, PadButton::Start),
            (KEY_BTN_SELECT, PadButton::Select),
            (KEY_BTN_DPAD_UP, PadButton::DPadUp),
            (KEY_BTN_DPAD_DOWN, PadButton::DPadDown),
            (KEY_BTN_DPAD_LEFT, PadButton::DPadLeft),
            (KEY_BTN_DPAD_RIGHT, PadButton::DPadRight),
            (KEY_BTN_THUMBL, PadButton::LeftStickClick),
            (KEY_BTN_THUMBR, PadButton::RightStickClick),
        ];
        for (code, button) in mappings {
            let mut sample = PadSample::default();
            assert!(apply_event(
                &axis_caps,
                &mut sample,
                EVENT_TYPE_KEY,
                code,
                1
            ));
            assert_eq!(
                sample.buttons,
                button.bit(),
                "key code {code:#x} must map to {button:?}"
            );
        }
    }

    #[test]
    fn zero_width_range_and_out_of_range_are_safe() {
        let axis_caps = caps(&[(AXIS_X, 5, 5), (AXIS_Y, -100, 100), (AXIS_Z, 5, 5)]);
        let mut sample = PadSample::default();
        assert!(!apply_event(
            &axis_caps,
            &mut sample,
            EVENT_TYPE_ABSOLUTE,
            AXIS_X,
            999
        ));
        assert!(sample.left.0.is_finite());
        assert_approx(sample.left.0, 0.0, "zero-width range maps to zero");

        assert!(apply_event(
            &axis_caps,
            &mut sample,
            EVENT_TYPE_ABSOLUTE,
            AXIS_Y,
            9999
        ));
        assert!(sample.left.1.is_finite());
        assert_approx(sample.left.1, 1.0, "out-of-range value clamps to 1");
        assert!(apply_event(
            &axis_caps,
            &mut sample,
            EVENT_TYPE_ABSOLUTE,
            AXIS_Y,
            -9999
        ));
        assert!(sample.left.1.is_finite());
        assert_approx(sample.left.1, -1.0, "out-of-range value clamps to -1");

        assert!(!apply_event(
            &axis_caps,
            &mut sample,
            EVENT_TYPE_ABSOLUTE,
            AXIS_Z,
            999
        ));
        assert_eq!(
            sample.buttons & PadButton::LT.bit(),
            0,
            "zero-width trigger range must stay released"
        );
        assert!(sample.left.0.is_finite() && sample.left.1.is_finite());
    }

    #[test]
    fn poll_on_empty_devices_is_empty_without_filesystem() {
        let mut devices = GamepadDevices::new();
        assert_eq!(devices.device_count(), 0);
        assert!(devices.fds().is_empty());
        let outputs = devices.poll(Duration::ZERO, false, &GamepadConfig::default());
        assert!(outputs.is_empty());
        assert_eq!(devices.device_count(), 0);
    }

    #[test]
    fn digital_triggers_map_to_lt_and_rt() {
        let caps = AxisCaps::new();
        let mut sample = PadSample::default();
        assert!(apply_event(&caps, &mut sample, EVENT_TYPE_KEY, KEY_BTN_TL2, 1));
        assert!(apply_event(&caps, &mut sample, EVENT_TYPE_KEY, KEY_BTN_TR2, 1));
        assert_ne!(sample.buttons & PadButton::LT.bit(), 0);
        assert_ne!(sample.buttons & PadButton::RT.bit(), 0);
        assert!(apply_event(&caps, &mut sample, EVENT_TYPE_KEY, KEY_BTN_TL2, 0));
        assert_eq!(sample.buttons & PadButton::LT.bit(), 0);
    }

    #[test]
    fn abs_z_rz_map_to_right_stick_when_brake_gas_present_without_rx_ry() {
        let caps = caps(&[
            (AXIS_X, 0, 255),
            (AXIS_Y, 0, 255),
            (AXIS_Z, 0, 255),
            (AXIS_RZ, 0, 255),
            (AXIS_BRAKE, 0, 255),
            (AXIS_GAS, 0, 255),
        ]);
        let mut sample = PadSample::default();
        assert!(apply_event(
            &caps,
            &mut sample,
            EVENT_TYPE_ABSOLUTE,
            AXIS_Z,
            255
        ));
        assert!(apply_event(
            &caps,
            &mut sample,
            EVENT_TYPE_ABSOLUTE,
            AXIS_RZ,
            0
        ));
        assert_approx(sample.right.0, 1.0, "right stick x");
        assert_approx(sample.right.1, -1.0, "right stick y");
        assert_eq!(
            sample.buttons & (PadButton::LT.bit() | PadButton::RT.bit()),
            0
        );
        assert!(apply_event(
            &caps,
            &mut sample,
            EVENT_TYPE_ABSOLUTE,
            AXIS_BRAKE,
            255
        ));
        assert!(apply_event(
            &caps,
            &mut sample,
            EVENT_TYPE_ABSOLUTE,
            AXIS_GAS,
            255
        ));
        assert_ne!(sample.buttons & PadButton::LT.bit(), 0);
        assert_ne!(sample.buttons & PadButton::RT.bit(), 0);
    }

    #[test]
    fn chord_hold_sets_pending_and_fires_on_tick_without_new_events() {
        let mut state = GamepadState::new();
        let config = GamepadConfig::default();
        let sample = PadSample {
            buttons: PadButton::CHORD_MASK,
            ..PadSample::default()
        };
        let first = step(&mut state, sample, Duration::ZERO, false, &config);
        assert!(state.chord_pending());
        assert_eq!(first.prompt, None);
        let armed = step(
            &mut state,
            sample,
            crate::gamepad::CHORD_HOLD,
            false,
            &config,
        );
        assert!(!state.chord_pending());
        assert_eq!(armed.mode, crate::gamepad::ControlMode::Armed);
        assert_eq!(armed.prompt, Some(crate::gamepad::Prompt::PressStartToActivate));
    }
}
