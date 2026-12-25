//! Pure gamepad decision layer for DELIMA.
//!
//! DELIMA cannot see a gamepad through libinput, and the `input` crate Smithay
//! binds has no joystick type. This module is the device-independent core that
//! a later reader will feed with [`PadSample`]s: it owns the activation chord,
//! the mode state machine, stick-to-pointer synthesis, scrolling, keyboard
//! navigation events, and the remappable button table. It reads no device,
//! touches no compositor state, and uses no clock; [`step`] is a pure function
//! of its arguments.
//!
//! # Face-button mapping
//!
//! The face buttons are named by position, not by vendor label:
//!
//! | [`PadButton`] | Xbox | PlayStation |
//! |---------------|------|-------------|
//! | `South`       | A    | Cross       |
//! | `East`        | B    | Circle      |
//! | `West`        | X    | Square      |
//! | `North`       | Y    | Triangle    |
//!
//! `West` (PlayStation Square) is the default scroll-up button. Both the
//! button and the action are remappable in `~/.config/delima/gamepad.conf`:
//! `west = scroll_down` moves that button to scroll-down, and
//! `east = scroll_up` moves scroll-up to another button.
//!
//! # Axes
//!
//! Stick coordinates are screen-oriented: `x` grows to the right and `y` grows
//! downward. Non-finite axes are treated as zero and out-of-range axes are
//! clamped to `-1.0..=1.0`.

// The public decision API is consumed by the later device-reader and wiring
// prompts; until then its items are intentionally unused in the non-test build.
#![allow(dead_code)]

use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

/// Time the four-button activation/exit chord must be held.
pub const CHORD_HOLD: Duration = Duration::from_millis(1500);
/// Time [`ControlMode::Armed`] waits for Start before returning to normal.
pub const ARMED_TIMEOUT: Duration = Duration::from_millis(5000);

/// Default radial deadzone for pointer motion.
pub const DEFAULT_DEADZONE: f64 = 0.15;
/// Default radial deadzone for left-stick navigation keys.
pub const DEFAULT_NAVIGATION_DEADZONE: f64 = 0.5;
/// Default pointer speed at full deflection, in logical pixels per second.
pub const DEFAULT_POINTER_SPEED: f64 = 800.0;
/// Default output scale applied to logical pointer motion.
pub const DEFAULT_OUTPUT_SCALE: f64 = 1.0;
/// Default initial delay before scroll notches repeat, in milliseconds.
pub const DEFAULT_SCROLL_DELAY_MS: u64 = 250;
/// Default scroll repeat rate in notches per second.
pub const DEFAULT_SCROLL_RATE_HZ: f64 = 12.0;
/// Default initial delay before navigation keys repeat, in milliseconds.
pub const DEFAULT_KEY_DELAY_MS: u64 = 250;
/// Default navigation key repeat rate in hertz.
pub const DEFAULT_KEY_RATE_HZ: f64 = 12.0;

/// Abstract navigation key ids emitted in [`PadOutput::key_events`].
///
/// Values are Linux `input-event-codes.h` key codes so a later compositor
/// binding can forward them directly; the core itself treats them as opaque.
/// Up-arrow navigation key.
pub const KEY_UP: u32 = 103;
/// Page-up navigation key.
pub const KEY_PAGE_UP: u32 = 104;
/// Left-arrow navigation key.
pub const KEY_LEFT: u32 = 105;
/// Right-arrow navigation key.
pub const KEY_RIGHT: u32 = 106;
/// Down-arrow navigation key.
pub const KEY_DOWN: u32 = 108;
/// Page-down navigation key.
pub const KEY_PAGE_DOWN: u32 = 109;

/// Pointer button ids emitted in [`PadOutput::button_events`].
///
/// Values are Linux `input-event-codes.h` `BTN_*` codes.
/// Left pointer button.
pub const POINTER_BTN_LEFT: u32 = 0x110;
/// Right pointer button.
pub const POINTER_BTN_RIGHT: u32 = 0x111;
/// Middle pointer button.
pub const POINTER_BTN_MIDDLE: u32 = 0x112;

/// A gamepad button bit index.
///
/// [`PadSample::buttons`] is a bitmask whose bit `n` corresponds to the
/// discriminant of the variant below. Unknown bits are ignored.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PadButton {
    /// Bottom face button (Xbox A, PlayStation Cross).
    South = 0,
    /// Right face button (Xbox B, PlayStation Circle).
    East,
    /// Left face button (Xbox X, PlayStation Square).
    West,
    /// Top face button (Xbox Y, PlayStation Triangle).
    North,
    /// Left shoulder bumper (L1).
    LB,
    /// Right shoulder bumper (R1).
    RB,
    /// Left trigger (L2).
    LT,
    /// Right trigger (R2).
    RT,
    /// Start / menu button; reserved for the activation chord.
    Start,
    /// Select / back / share button.
    Select,
    /// D-pad up.
    DPadUp,
    /// D-pad down.
    DPadDown,
    /// D-pad left.
    DPadLeft,
    /// D-pad right.
    DPadRight,
    /// Left stick click (L3).
    LeftStickClick,
    /// Right stick click (R3).
    RightStickClick,
}

impl PadButton {
    /// Number of defined buttons.
    pub const COUNT: usize = 16;
    /// Every defined button in bit order.
    pub const ALL: [Self; Self::COUNT] = [
        Self::South,
        Self::East,
        Self::West,
        Self::North,
        Self::LB,
        Self::RB,
        Self::LT,
        Self::RT,
        Self::Start,
        Self::Select,
        Self::DPadUp,
        Self::DPadDown,
        Self::DPadLeft,
        Self::DPadRight,
        Self::LeftStickClick,
        Self::RightStickClick,
    ];
    /// Bitmask of every defined button.
    pub const MASK: u32 = 0xFFFF;
    /// Bitmask of the four activation/exit chord buttons.
    pub const CHORD_MASK: u32 = Self::LT.bit() | Self::LB.bit() | Self::RT.bit() | Self::RB.bit();

    /// The bit representing this button in [`PadSample::buttons`].
    #[must_use]
    pub const fn bit(self) -> u32 {
        1_u32 << (self as u32)
    }

    /// Index into binding tables.
    #[must_use]
    pub const fn index(self) -> usize {
        self as usize
    }

    /// Parses a button name used as a `gamepad.conf` key.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        let normalized = name.trim().to_ascii_lowercase().replace(['-', ' '], "_");
        match normalized.as_str() {
            "south" | "a" | "cross" => Some(Self::South),
            "east" | "b" | "circle" => Some(Self::East),
            "west" | "x" | "square" => Some(Self::West),
            "north" | "y" | "triangle" => Some(Self::North),
            "lb" | "l1" | "left_bumper" | "bumper_left" => Some(Self::LB),
            "rb" | "r1" | "right_bumper" | "bumper_right" => Some(Self::RB),
            "lt" | "l2" | "left_trigger" | "trigger_left" => Some(Self::LT),
            "rt" | "r2" | "right_trigger" | "trigger_right" => Some(Self::RT),
            "start" | "menu" => Some(Self::Start),
            "select" | "back" | "share" => Some(Self::Select),
            "dpad_up" | "up" => Some(Self::DPadUp),
            "dpad_down" | "down" => Some(Self::DPadDown),
            "dpad_left" | "left" => Some(Self::DPadLeft),
            "dpad_right" | "right" => Some(Self::DPadRight),
            "left_stick_click" | "left_stick" | "l3" | "ls_click" => Some(Self::LeftStickClick),
            "right_stick_click" | "right_stick" | "r3" | "rs_click" => Some(Self::RightStickClick),
            _ => None,
        }
    }
}

/// A remappable control-mode action.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// The button does nothing.
    None = 0,
    /// Scroll up (positive wheel notches).
    ScrollUp,
    /// Scroll down (negative wheel notches).
    ScrollDown,
    /// Left pointer button (press on down, release on up).
    LeftClick,
    /// Right pointer button.
    RightClick,
    /// Middle pointer button.
    MiddleClick,
    /// Up-arrow navigation key.
    ArrowUp,
    /// Down-arrow navigation key.
    ArrowDown,
    /// Left-arrow navigation key.
    ArrowLeft,
    /// Right-arrow navigation key.
    ArrowRight,
    /// Page-up navigation key.
    PageUp,
    /// Page-down navigation key.
    PageDown,
    /// Leave control mode without a prompt.
    ExitControl,
}

/// Number of [`Action`] variants.
pub const ACTION_COUNT: usize = 13;

impl Action {
    /// Every action in stable output order.
    pub const ALL: [Self; ACTION_COUNT] = [
        Self::None,
        Self::ScrollUp,
        Self::ScrollDown,
        Self::LeftClick,
        Self::RightClick,
        Self::MiddleClick,
        Self::ArrowUp,
        Self::ArrowDown,
        Self::ArrowLeft,
        Self::ArrowRight,
        Self::PageUp,
        Self::PageDown,
        Self::ExitControl,
    ];

    /// Index into action state tables.
    #[must_use]
    pub const fn index(self) -> usize {
        self as usize
    }

    /// Parses an action name used as a `gamepad.conf` value.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        let normalized = name.trim().to_ascii_lowercase().replace(['-', ' '], "_");
        match normalized.as_str() {
            "none" | "off" | "disabled" => Some(Self::None),
            "scroll_up" | "scrollup" | "wheel_up" => Some(Self::ScrollUp),
            "scroll_down" | "scrolldown" | "wheel_down" => Some(Self::ScrollDown),
            "left_click" | "leftclick" | "click_left" | "lmb" => Some(Self::LeftClick),
            "right_click" | "rightclick" | "click_right" | "rmb" => Some(Self::RightClick),
            "middle_click" | "middleclick" | "click_middle" | "mmb" => Some(Self::MiddleClick),
            "arrow_up" | "up" => Some(Self::ArrowUp),
            "arrow_down" | "down" => Some(Self::ArrowDown),
            "arrow_left" | "left" => Some(Self::ArrowLeft),
            "arrow_right" | "right" => Some(Self::ArrowRight),
            "page_up" | "pageup" | "pgup" => Some(Self::PageUp),
            "page_down" | "pagedown" | "pgdn" => Some(Self::PageDown),
            "exit_control" | "exit" | "exit_control_mode" | "leave_control" => {
                Some(Self::ExitControl)
            }
            _ => None,
        }
    }

    /// Wheel direction for scroll actions.
    #[must_use]
    pub const fn wheel_sign(self) -> Option<i32> {
        match self {
            Self::ScrollUp => Some(1),
            Self::ScrollDown => Some(-1),
            _ => None,
        }
    }

    /// Pointer button id for click actions.
    #[must_use]
    pub const fn pointer_button(self) -> Option<u32> {
        match self {
            Self::LeftClick => Some(POINTER_BTN_LEFT),
            Self::RightClick => Some(POINTER_BTN_RIGHT),
            Self::MiddleClick => Some(POINTER_BTN_MIDDLE),
            _ => None,
        }
    }

    /// Navigation key id for key actions.
    #[must_use]
    pub const fn key_code(self) -> Option<u32> {
        match self {
            Self::ArrowUp => Some(KEY_UP),
            Self::ArrowDown => Some(KEY_DOWN),
            Self::ArrowLeft => Some(KEY_LEFT),
            Self::ArrowRight => Some(KEY_RIGHT),
            Self::PageUp => Some(KEY_PAGE_UP),
            Self::PageDown => Some(KEY_PAGE_DOWN),
            _ => None,
        }
    }
}

/// The button-to-action table.
///
/// `Start` is deliberately not remappable: it is reserved for confirming
/// [`ControlMode::Armed`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GamepadBindings {
    entries: [Action; PadButton::COUNT],
}

impl Default for GamepadBindings {
    fn default() -> Self {
        let mut entries = [Action::None; PadButton::COUNT];
        entries[PadButton::South.index()] = Action::LeftClick;
        entries[PadButton::East.index()] = Action::RightClick;
        entries[PadButton::West.index()] = Action::ScrollUp;
        entries[PadButton::North.index()] = Action::MiddleClick;
        entries[PadButton::LB.index()] = Action::PageUp;
        entries[PadButton::RB.index()] = Action::PageDown;
        entries[PadButton::Select.index()] = Action::ExitControl;
        entries[PadButton::DPadUp.index()] = Action::ArrowUp;
        entries[PadButton::DPadDown.index()] = Action::ArrowDown;
        entries[PadButton::DPadLeft.index()] = Action::ArrowLeft;
        entries[PadButton::DPadRight.index()] = Action::ArrowRight;
        Self { entries }
    }
}

impl GamepadBindings {
    /// The action bound to `button`.
    #[must_use]
    pub const fn action(&self, button: PadButton) -> Action {
        self.entries[button.index()]
    }

    /// Rebinds `button` to `action`.
    pub fn set(&mut self, button: PadButton, action: Action) {
        self.entries[button.index()] = action;
    }

    /// The default action for `button`.
    #[must_use]
    pub fn default_action(button: PadButton) -> Action {
        Self::default().action(button)
    }
}

/// Pointer response curve applied after the radial deadzone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResponseCurve {
    /// Linear response.
    Linear,
    /// Quadratic response (the default): slow deflection is precise, full
    /// deflection is faster.
    Quadratic,
    /// Cubic response.
    Cubic,
}

impl Default for ResponseCurve {
    fn default() -> Self {
        Self::Quadratic
    }
}

impl ResponseCurve {
    /// Parses a curve name from `gamepad.conf`.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        let normalized = name.trim().to_ascii_lowercase();
        match normalized.as_str() {
            "linear" | "1" => Some(Self::Linear),
            "quadratic" | "quad" | "2" => Some(Self::Quadratic),
            "cubic" | "3" => Some(Self::Cubic),
            _ => None,
        }
    }

    fn apply(self, value: f64) -> f64 {
        match self {
            Self::Linear => value,
            Self::Quadratic => value * value,
            Self::Cubic => value * value * value,
        }
    }
}

/// The typed form of `~/.config/delima/gamepad.conf`.
#[derive(Clone, Debug, PartialEq)]
pub struct GamepadConfig {
    /// Radial deadzone for right-stick pointer motion, in `0.0..=1.0`.
    pub deadzone: f64,
    /// Radial deadzone for left-stick navigation keys, in `0.0..=1.0`.
    pub navigation_deadzone: f64,
    /// Pointer response curve.
    pub curve: ResponseCurve,
    /// Pointer speed at full deflection, in logical pixels per second.
    pub pointer_speed: f64,
    /// Output scale the caller applies to logical pointer motion.
    pub output_scale: f64,
    /// Initial delay before scroll notches repeat, in milliseconds.
    pub scroll_delay_ms: u64,
    /// Scroll repeat rate in notches per second.
    pub scroll_rate_hz: f64,
    /// Initial delay before navigation keys repeat, in milliseconds.
    pub key_delay_ms: u64,
    /// Navigation key repeat rate in hertz.
    pub key_rate_hz: f64,
    /// Button-to-action bindings.
    pub bindings: GamepadBindings,
}

impl Default for GamepadConfig {
    fn default() -> Self {
        Self {
            deadzone: DEFAULT_DEADZONE,
            navigation_deadzone: DEFAULT_NAVIGATION_DEADZONE,
            curve: ResponseCurve::default(),
            pointer_speed: DEFAULT_POINTER_SPEED,
            output_scale: DEFAULT_OUTPUT_SCALE,
            scroll_delay_ms: DEFAULT_SCROLL_DELAY_MS,
            scroll_rate_hz: DEFAULT_SCROLL_RATE_HZ,
            key_delay_ms: DEFAULT_KEY_DELAY_MS,
            key_rate_hz: DEFAULT_KEY_RATE_HZ,
            bindings: GamepadBindings::default(),
        }
    }
}

impl GamepadConfig {
    /// Parses `gamepad.conf` text.
    ///
    /// The file is the same flat `key = value` shape as `input.conf`:
    /// comments start with `#` or `;`, blank lines are ignored, unknown keys
    /// are ignored, and a malformed value falls back to the default for that
    /// key only. Parsing therefore never fails on malformed input; the
    /// [`ConfigError`] result type is kept for the shared config-error shape.
    pub fn parse(text: &str) -> Result<Self, ConfigError> {
        let defaults = Self::default();
        let mut config = defaults.clone();
        for line in text.lines() {
            let Some(key) = line_key(line) else {
                continue;
            };
            let Some((_, value)) = line.trim().split_once('=') else {
                continue;
            };
            let value = value.trim();
            match key {
                "deadzone" => {
                    config.deadzone = parse_unit(value).unwrap_or(defaults.deadzone);
                }
                "navigation_deadzone" => {
                    config.navigation_deadzone =
                        parse_unit(value).unwrap_or(defaults.navigation_deadzone);
                }
                "curve" => {
                    config.curve = ResponseCurve::from_name(value).unwrap_or(defaults.curve);
                }
                "pointer_speed" => {
                    config.pointer_speed =
                        parse_non_negative(value).unwrap_or(defaults.pointer_speed);
                }
                "output_scale" => {
                    config.output_scale = parse_positive(value).unwrap_or(defaults.output_scale);
                }
                "scroll_delay_ms" => {
                    config.scroll_delay_ms =
                        parse_millis(value).unwrap_or(defaults.scroll_delay_ms);
                }
                "scroll_rate_hz" => {
                    config.scroll_rate_hz =
                        parse_positive(value).unwrap_or(defaults.scroll_rate_hz);
                }
                "key_delay_ms" => {
                    config.key_delay_ms = parse_millis(value).unwrap_or(defaults.key_delay_ms);
                }
                "key_rate_hz" => {
                    config.key_rate_hz = parse_positive(value).unwrap_or(defaults.key_rate_hz);
                }
                _ => {
                    if let Some(button) = PadButton::from_name(key) {
                        if button == PadButton::Start {
                            continue;
                        }
                        let action = Action::from_name(value)
                            .unwrap_or_else(|| defaults.bindings.action(button));
                        config.bindings.set(button, action);
                    }
                }
            }
        }
        Ok(config)
    }
}

/// Configuration parse/validation error with a 1-based line number.
///
/// Mirrors `keymapper::ConfigError`: [`GamepadConfig::parse`] falls back per
/// key, so it currently never returns `Err`, but callers can keep the shared
/// error shape.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConfigError {
    /// 1-based source line, or `0` for whole-value validation.
    pub line: usize,
    /// Human-readable description.
    pub message: String,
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

/// Default path of `gamepad.conf`.
#[must_use]
pub fn default_config_path() -> PathBuf {
    if let Some(path) = std::env::var_os("DELIMA_GAMEPAD_FILE").filter(|value| !value.is_empty()) {
        return PathBuf::from(path);
    }
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|value| !value.is_empty())
                .map(|home| PathBuf::from(home).join(".config"))
        })
        .unwrap_or_else(|| PathBuf::from(".config"));
    base.join("delima").join("gamepad.conf")
}

/// The key of a `key = value` line, if it has one.
fn line_key(line: &str) -> Option<&str> {
    let trimmed = line.trim();
    if trimmed.starts_with('#') || trimmed.starts_with(';') || trimmed.starts_with('[') {
        return None;
    }
    let (key, _) = trimmed.split_once('=')?;
    let key = key.trim();
    (!key.is_empty()).then_some(key)
}

fn parse_unit(value: &str) -> Option<f64> {
    let parsed: f64 = value.trim().parse().ok()?;
    (parsed.is_finite() && (0.0..=1.0).contains(&parsed)).then_some(parsed)
}

fn parse_non_negative(value: &str) -> Option<f64> {
    let parsed: f64 = value.trim().parse().ok()?;
    (parsed.is_finite() && parsed >= 0.0).then_some(parsed)
}

fn parse_positive(value: &str) -> Option<f64> {
    let parsed: f64 = value.trim().parse().ok()?;
    (parsed.is_finite() && parsed > 0.0).then_some(parsed)
}

fn parse_millis(value: &str) -> Option<u64> {
    value.trim().parse().ok()
}

/// One abstract input sample.
///
/// `buttons` is a bitmask over [`PadButton`]; bits outside [`PadButton::MASK`]
/// are ignored. `left` and `right` are `(x, y)` axes in `-1.0..=1.0`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PadSample {
    /// Button bitmask.
    pub buttons: u32,
    /// Left stick `(x, y)`.
    pub left: (f32, f32),
    /// Right stick `(x, y)`.
    pub right: (f32, f32),
}

/// The control layer's mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ControlMode {
    /// No gamepad output; the activation chord is watched.
    #[default]
    Normal,
    /// The activation chord fired and Start is awaited.
    Armed,
    /// Right stick drives the pointer and buttons drive actions.
    Control,
}

/// A user-facing notification the caller may show.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Prompt {
    /// The activation chord armed control mode; ask the user to press Start.
    PressStartToActivate,
}

/// The result of one [`step`] call.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PadOutput {
    /// Whole-pixel pointer motion for this step.
    pub pointer_delta: (f64, f64),
    /// Signed wheel notches for this step (positive is scroll up).
    pub wheel_notches: i32,
    /// Pointer button events `(BTN_* code, pressed)`.
    pub button_events: Vec<(u32, bool)>,
    /// Abstract navigation key events `(key code, pressed)`.
    pub key_events: Vec<(u32, bool)>,
    /// Mode after this step.
    pub mode: ControlMode,
    /// Notification raised by this step.
    pub prompt: Option<Prompt>,
}

impl PadOutput {
    fn empty(mode: ControlMode) -> Self {
        Self {
            pointer_delta: (0.0, 0.0),
            wheel_notches: 0,
            button_events: Vec::new(),
            key_events: Vec::new(),
            mode,
            prompt: None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct ActionState {
    active: bool,
    next_due: Duration,
}

/// Persistent decision state.
#[derive(Clone, Debug)]
pub struct GamepadState {
    mode: ControlMode,
    prev_buttons: u32,
    chord_start: Option<Duration>,
    chord_latched: bool,
    armed_since: Option<Duration>,
    last_now: Duration,
    pointer_remainder: (f64, f64),
    actions: [ActionState; ACTION_COUNT],
}

impl Default for GamepadState {
    fn default() -> Self {
        Self {
            mode: ControlMode::Normal,
            prev_buttons: 0,
            chord_start: None,
            chord_latched: false,
            armed_since: None,
            last_now: Duration::ZERO,
            pointer_remainder: (0.0, 0.0),
            actions: [ActionState::default(); ACTION_COUNT],
        }
    }
}

impl GamepadState {
    /// Creates a fresh state in [`ControlMode::Normal`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The current mode.
    #[must_use]
    pub const fn mode(&self) -> ControlMode {
        self.mode
    }

    /// Whether the activation/exit chord is currently held and awaiting `CHORD_HOLD`.
    #[must_use]
    pub const fn chord_pending(&self) -> bool {
        self.chord_start.is_some() && !self.chord_latched
    }

    fn enter_control(&mut self) {
        self.pointer_remainder = (0.0, 0.0);
        self.actions = [ActionState::default(); ACTION_COUNT];
    }

    fn release_actions(&mut self, output: &mut PadOutput, emit: bool) {
        for action in Action::ALL {
            let index = action.index();
            if emit && self.actions[index].active {
                if let Some(button) = action.pointer_button() {
                    output.button_events.push((button, false));
                } else if let Some(key) = action.key_code() {
                    output.key_events.push((key, false));
                }
            }
            self.actions[index] = ActionState::default();
        }
    }
}

/// Advances the pure gamepad state machine by one sample.
///
/// `now` is a caller-supplied monotonic timestamp. `suspend` suppresses
/// control-mode pointer, wheel, button, and key output while preserving the
/// mode; the chord still runs, so the user can leave control mode. The core
/// touches no clock, thread, device, or compositor state.
pub fn step(
    state: &mut GamepadState,
    sample: PadSample,
    now: Duration,
    suspend: bool,
    config: &GamepadConfig,
) -> PadOutput {
    let dt = now.saturating_sub(state.last_now);
    state.last_now = now;
    let buttons = sample.buttons & PadButton::MASK;
    let mut output = PadOutput::empty(state.mode);

    let chord_held = (buttons & PadButton::CHORD_MASK) == PadButton::CHORD_MASK;
    if !chord_held {
        state.chord_start = None;
        state.chord_latched = false;
    }

    let mut entered_armed = false;
    if chord_held
        && !state.chord_latched
        && matches!(state.mode, ControlMode::Normal | ControlMode::Control)
    {
        let start = match state.chord_start {
            Some(start) => start,
            None => {
                state.chord_start = Some(now);
                now
            }
        };
        if now.saturating_sub(start) >= CHORD_HOLD {
            state.chord_latched = true;
            state.chord_start = None;
            match state.mode {
                ControlMode::Control => {
                    state.mode = ControlMode::Normal;
                    state.armed_since = None;
                    state.release_actions(&mut output, !suspend);
                    state.pointer_remainder = (0.0, 0.0);
                }
                _ => {
                    state.mode = ControlMode::Armed;
                    state.armed_since = Some(now);
                    output.prompt = Some(Prompt::PressStartToActivate);
                    entered_armed = true;
                }
            }
        }
    }

    let mut entered_control = false;
    if state.mode == ControlMode::Armed {
        let pressed_edges = buttons & !state.prev_buttons;
        if pressed_edges & PadButton::Start.bit() != 0 {
            state.mode = ControlMode::Control;
            state.armed_since = None;
            state.enter_control();
            entered_control = true;
        } else if !entered_armed && pressed_edges != 0 {
            state.mode = ControlMode::Normal;
            state.armed_since = None;
        } else if !entered_armed
            && state
                .armed_since
                .is_some_and(|since| now.saturating_sub(since) >= ARMED_TIMEOUT)
        {
            state.mode = ControlMode::Normal;
            state.armed_since = None;
        }
    }

    if state.mode == ControlMode::Control && !suspend {
        let mut active = [false; ACTION_COUNT];
        for button in PadButton::ALL {
            if buttons & button.bit() == 0 {
                continue;
            }
            let action = config.bindings.action(button);
            if action != Action::None {
                active[action.index()] = true;
            }
        }

        let (left_x, left_y) = sanitize_pair(sample.left);
        let navigation_deadzone =
            safe_deadzone(config.navigation_deadzone, DEFAULT_NAVIGATION_DEADZONE);
        if left_x <= -navigation_deadzone {
            active[Action::ArrowLeft.index()] = true;
        }
        if left_x >= navigation_deadzone {
            active[Action::ArrowRight.index()] = true;
        }
        if left_y <= -navigation_deadzone {
            active[Action::ArrowUp.index()] = true;
        }
        if left_y >= navigation_deadzone {
            active[Action::ArrowDown.index()] = true;
        }

        // While the exit chord is being held, do not spray page-up/page-down
        // repeats from the chord's LB/RB members.
        if !chord_held {
            if active[Action::ExitControl.index()]
                && !state.actions[Action::ExitControl.index()].active
            {
                state.mode = ControlMode::Normal;
                state.armed_since = None;
                state.release_actions(&mut output, true);
                state.pointer_remainder = (0.0, 0.0);
                state.prev_buttons = buttons;
                output.mode = state.mode;
                return output;
            }

            let scroll_period = period_for_rate(config.scroll_rate_hz, DEFAULT_SCROLL_RATE_HZ);
            let key_period = period_for_rate(config.key_rate_hz, DEFAULT_KEY_RATE_HZ);
            let scroll_delay = Duration::from_millis(config.scroll_delay_ms);
            let key_delay = Duration::from_millis(config.key_delay_ms);

            for action in Action::ALL {
                if matches!(action, Action::None | Action::ExitControl) {
                    continue;
                }
                let index = action.index();
                let held_now = active[index];
                let was_active = state.actions[index].active;
                if let Some(sign) = action.wheel_sign() {
                    if held_now {
                        if !was_active {
                            output.wheel_notches = output.wheel_notches.saturating_add(sign);
                            state.actions[index].next_due = add_duration(now, scroll_delay);
                        } else {
                            let ticks =
                                repeat_ticks(now, state.actions[index].next_due, scroll_period);
                            if ticks > 0 {
                                output.wheel_notches = output
                                    .wheel_notches
                                    .saturating_add(sign.saturating_mul(ticks as i32));
                                state.actions[index].next_due = add_duration(
                                    state.actions[index].next_due,
                                    mul_duration(scroll_period, ticks),
                                );
                            }
                        }
                    }
                } else if let Some(button) = action.pointer_button() {
                    if held_now && !was_active {
                        output.button_events.push((button, true));
                    } else if !held_now && was_active {
                        output.button_events.push((button, false));
                    }
                } else if let Some(key) = action.key_code() {
                    if held_now {
                        if !was_active {
                            output.key_events.push((key, true));
                            state.actions[index].next_due = add_duration(now, key_delay);
                        } else {
                            let ticks =
                                repeat_ticks(now, state.actions[index].next_due, key_period);
                            if ticks > 0 {
                                for _ in 0..ticks {
                                    output.key_events.push((key, true));
                                }
                                state.actions[index].next_due = add_duration(
                                    state.actions[index].next_due,
                                    mul_duration(key_period, ticks),
                                );
                            }
                        }
                    } else if was_active {
                        output.key_events.push((key, false));
                    }
                }
                state.actions[index].active = held_now;
            }
            state.actions[Action::ExitControl.index()].active = active[Action::ExitControl.index()];
        }

        let control_dt = if entered_control { Duration::ZERO } else { dt };
        if control_dt > Duration::ZERO {
            let (right_x, right_y) = sanitize_pair(sample.right);
            let deadzone = safe_deadzone(config.deadzone, DEFAULT_DEADZONE);
            let magnitude = (right_x * right_x + right_y * right_y).sqrt();
            if magnitude > deadzone {
                let effective = ((magnitude - deadzone) / (1.0 - deadzone)).clamp(0.0, 1.0);
                let curved = config.curve.apply(effective);
                let speed = if config.pointer_speed.is_finite() && config.pointer_speed > 0.0 {
                    config.pointer_speed
                } else {
                    0.0
                };
                let scale = if config.output_scale.is_finite() && config.output_scale > 0.0 {
                    config.output_scale
                } else {
                    1.0
                };
                let distance = curved * speed * scale * control_dt.as_secs_f64();
                if distance > 0.0 && distance.is_finite() {
                    let dx = (right_x / magnitude) * distance;
                    let dy = (right_y / magnitude) * distance;
                    let total_x = state.pointer_remainder.0 + dx;
                    let total_y = state.pointer_remainder.1 + dy;
                    let whole_x = total_x.trunc();
                    let whole_y = total_y.trunc();
                    if whole_x.is_finite() && whole_y.is_finite() {
                        state.pointer_remainder = (total_x - whole_x, total_y - whole_y);
                        output.pointer_delta = (whole_x, whole_y);
                    }
                }
            }
        }
    }

    state.prev_buttons = buttons;
    output.mode = state.mode;
    output
}

fn sanitize_axis(value: f32) -> f64 {
    let value = f64::from(value);
    if value.is_finite() {
        value.clamp(-1.0, 1.0)
    } else {
        0.0
    }
}

fn sanitize_pair(pair: (f32, f32)) -> (f64, f64) {
    (sanitize_axis(pair.0), sanitize_axis(pair.1))
}

fn safe_deadzone(value: f64, default: f64) -> f64 {
    if value.is_finite() {
        value.clamp(0.0, 0.99)
    } else {
        default
    }
}

fn period_for_rate(rate_hz: f64, default_hz: f64) -> Duration {
    let rate = if rate_hz.is_finite() && rate_hz > 0.0 {
        rate_hz
    } else {
        default_hz
    };
    let nanos = (1_000_000_000.0 / rate).round();
    if !nanos.is_finite() || nanos < 1.0 {
        Duration::from_nanos(1)
    } else if nanos >= u64::MAX as f64 {
        Duration::from_nanos(u64::MAX)
    } else {
        Duration::from_nanos(nanos as u64)
    }
}

const MAX_REPEAT_TICKS_PER_STEP: u32 = 1000;

fn repeat_ticks(now: Duration, next_due: Duration, period: Duration) -> u32 {
    if period.is_zero() || now < next_due {
        return 0;
    }
    let elapsed = now - next_due;
    let count = elapsed.as_nanos() / period.as_nanos() + 1;
    count.min(u128::from(MAX_REPEAT_TICKS_PER_STEP)) as u32
}

fn add_duration(left: Duration, right: Duration) -> Duration {
    left.checked_add(right).unwrap_or(Duration::MAX)
}

fn mul_duration(duration: Duration, count: u32) -> Duration {
    duration.checked_mul(count).unwrap_or(Duration::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHORD: u32 = PadButton::CHORD_MASK;

    fn sample(buttons: u32) -> PadSample {
        PadSample {
            buttons,
            left: (0.0, 0.0),
            right: (0.0, 0.0),
        }
    }

    fn step_ms(
        state: &mut GamepadState,
        sample: PadSample,
        ms: u64,
        suspend: bool,
        config: &GamepadConfig,
    ) -> PadOutput {
        step(state, sample, Duration::from_millis(ms), suspend, config)
    }

    fn armed_state(config: &GamepadConfig) -> GamepadState {
        let mut state = GamepadState::default();
        let _ = step_ms(&mut state, sample(CHORD), 0, false, config);
        let out = step(&mut state, sample(CHORD), CHORD_HOLD, false, config);
        assert_eq!(out.mode, ControlMode::Armed);
        assert_eq!(out.prompt, Some(Prompt::PressStartToActivate));
        state
    }

    fn control_state(config: &GamepadConfig) -> GamepadState {
        let mut state = armed_state(config);
        let hold_ms = CHORD_HOLD.as_millis() as u64;
        let out = step_ms(
            &mut state,
            sample(PadButton::Start.bit()),
            hold_ms + 100,
            false,
            config,
        );
        assert_eq!(out.mode, ControlMode::Control);
        let out = step_ms(&mut state, sample(0), hold_ms + 200, false, config);
        assert_eq!(out.mode, ControlMode::Control);
        state
    }

    #[test]
    fn chord_four_buttons_three_seconds_arms() {
        let config = GamepadConfig::default();
        let mut state = GamepadState::default();
        let hold_ms = CHORD_HOLD.as_millis() as u64;
        let out = step_ms(&mut state, sample(CHORD), 0, false, &config);
        assert_eq!(out.mode, ControlMode::Normal);
        assert_eq!(out.prompt, None);
        let out = step_ms(&mut state, sample(CHORD), hold_ms - 1, false, &config);
        assert_eq!(out.mode, ControlMode::Normal);
        assert_eq!(out.prompt, None);
        let out = step_ms(&mut state, sample(CHORD), hold_ms, false, &config);
        assert_eq!(out.mode, ControlMode::Armed);
        assert_eq!(out.prompt, Some(Prompt::PressStartToActivate));
    }

    #[test]
    fn three_button_chord_never_arms() {
        let config = GamepadConfig::default();
        let mut state = GamepadState::default();
        let partial = PadButton::LT.bit() | PadButton::LB.bit() | PadButton::RT.bit();
        let out = step_ms(&mut state, sample(partial), 0, false, &config);
        assert_eq!(out.mode, ControlMode::Normal);
        for t in (1000_u64..=10_000).step_by(1000) {
            let out = step_ms(&mut state, sample(partial), t, false, &config);
            assert_eq!(out.mode, ControlMode::Normal);
            assert_eq!(out.prompt, None);
        }
    }

    #[test]
    fn chord_released_before_threshold_cancels() {
        let config = GamepadConfig::default();
        let mut state = GamepadState::default();
        let hold_ms = CHORD_HOLD.as_millis() as u64;
        let _ = step_ms(&mut state, sample(CHORD), 0, false, &config);
        let out = step_ms(&mut state, sample(CHORD), hold_ms - 100, false, &config);
        assert_eq!(out.mode, ControlMode::Normal);
        let out = step_ms(
            &mut state,
            sample(CHORD & !PadButton::RB.bit()),
            hold_ms - 50,
            false,
            &config,
        );
        assert_eq!(out.mode, ControlMode::Normal);
        let out = step_ms(&mut state, sample(CHORD), hold_ms, false, &config);
        assert_eq!(out.mode, ControlMode::Normal);
        let out = step_ms(&mut state, sample(CHORD), hold_ms * 2 - 1, false, &config);
        assert_eq!(out.mode, ControlMode::Normal);
        let out = step_ms(&mut state, sample(CHORD), hold_ms * 2, false, &config);
        assert_eq!(out.mode, ControlMode::Armed);
        assert_eq!(out.prompt, Some(Prompt::PressStartToActivate));
    }

    #[test]
    fn start_confirms_armed() {
        let config = GamepadConfig::default();
        let mut state = armed_state(&config);
        let out = step_ms(
            &mut state,
            sample(PadButton::Start.bit()),
            3100,
            false,
            &config,
        );
        assert_eq!(out.mode, ControlMode::Control);
        assert_eq!(out.prompt, None);
    }

    #[test]
    fn armed_times_out_after_five_seconds() {
        let config = GamepadConfig::default();
        let mut state = armed_state(&config);
        let hold_ms = CHORD_HOLD.as_millis() as u64;
        let timeout_ms = ARMED_TIMEOUT.as_millis() as u64;
        let out = step_ms(&mut state, sample(0), hold_ms + 100, false, &config);
        assert_eq!(out.mode, ControlMode::Armed);
        let out = step_ms(
            &mut state,
            sample(0),
            hold_ms + timeout_ms - 1,
            false,
            &config,
        );
        assert_eq!(out.mode, ControlMode::Armed);
        let out = step_ms(&mut state, sample(0), hold_ms + timeout_ms, false, &config);
        assert_eq!(out.mode, ControlMode::Normal);
        assert_eq!(out.prompt, None);
    }

    #[test]
    fn other_button_in_armed_returns_to_normal() {
        let config = GamepadConfig::default();
        let mut state = armed_state(&config);
        let hold_ms = CHORD_HOLD.as_millis() as u64;
        let out = step_ms(&mut state, sample(0), hold_ms + 100, false, &config);
        assert_eq!(out.mode, ControlMode::Armed);
        let out = step_ms(
            &mut state,
            sample(PadButton::East.bit()),
            hold_ms + 200,
            false,
            &config,
        );
        assert_eq!(out.mode, ControlMode::Normal);
        assert_eq!(out.prompt, None);
    }

    #[test]
    fn chord_in_control_exits_without_prompt() {
        let config = GamepadConfig::default();
        let mut state = control_state(&config);
        let hold_ms = CHORD_HOLD.as_millis() as u64;
        let out = step_ms(&mut state, sample(CHORD), 10_000, false, &config);
        assert_eq!(out.mode, ControlMode::Control);
        let out = step_ms(&mut state, sample(CHORD), 10_000 + hold_ms - 1, false, &config);
        assert_eq!(out.mode, ControlMode::Control);
        let out = step_ms(&mut state, sample(CHORD), 10_000 + hold_ms, false, &config);
        assert_eq!(out.mode, ControlMode::Normal);
        assert_eq!(out.prompt, None);
    }

    #[test]
    fn suspend_suppresses_output_and_preserves_mode() {
        let config = GamepadConfig::default();
        let mut state = control_state(&config);
        let moving = PadSample {
            buttons: PadButton::West.bit() | PadButton::South.bit() | PadButton::DPadRight.bit(),
            left: (1.0, 0.0),
            right: (1.0, 1.0),
        };
        let out = step_ms(&mut state, moving, 4200, true, &config);
        assert_eq!(out.mode, ControlMode::Control);
        assert_eq!(out.pointer_delta, (0.0, 0.0));
        assert_eq!(out.wheel_notches, 0);
        assert!(out.button_events.is_empty());
        assert!(out.key_events.is_empty());
        assert_eq!(out.prompt, None);

        let out = step_ms(&mut state, sample(CHORD), 5000, true, &config);
        assert_eq!(out.mode, ControlMode::Control);
        let out = step_ms(&mut state, sample(CHORD), 8000, true, &config);
        assert_eq!(out.mode, ControlMode::Normal);
        assert_eq!(out.prompt, None);
        assert_eq!(out.pointer_delta, (0.0, 0.0));
        assert_eq!(out.wheel_notches, 0);
        assert!(out.button_events.is_empty());
        assert!(out.key_events.is_empty());
    }

    #[test]
    fn pointer_inside_deadzone_is_zero() {
        let config = GamepadConfig::default();
        let mut state = control_state(&config);
        let input = PadSample {
            buttons: 0,
            left: (0.0, 0.0),
            right: (0.1, 0.1),
        };
        let out = step_ms(&mut state, input, 4200, false, &config);
        assert_eq!(out.pointer_delta, (0.0, 0.0));
    }

    #[test]
    fn pointer_is_monotonic_in_deflection() {
        let config = GamepadConfig {
            pointer_speed: 1000.0,
            output_scale: 1.0,
            ..GamepadConfig::default()
        };
        let mut deltas = Vec::new();
        for deflection in [0.3_f32, 0.6, 1.0] {
            let mut state = control_state(&config);
            let input = PadSample {
                buttons: 0,
                left: (0.0, 0.0),
                right: (deflection, 0.0),
            };
            let out = step_ms(&mut state, input, 4200, false, &config);
            deltas.push(out.pointer_delta.0);
        }
        assert!(deltas[0] > 0.0);
        assert!(deltas[0] <= deltas[1]);
        assert!(deltas[1] <= deltas[2]);
        assert!(deltas[0] < deltas[2]);
    }

    #[test]
    fn pointer_subpixel_accumulates_across_steps() {
        let config = GamepadConfig {
            pointer_speed: 10.0,
            output_scale: 1.0,
            ..GamepadConfig::default()
        };
        let mut state = control_state(&config);
        let input = PadSample {
            buttons: 0,
            left: (0.0, 0.0),
            right: (0.3, 0.0),
        };
        let mut emitted = Vec::new();
        let base_ms = CHORD_HOLD.as_millis() as u64 + 200;
        for step_index in 1..=4_u64 {
            let out = step_ms(&mut state, input, base_ms + step_index * 1000, false, &config);
            emitted.push(out.pointer_delta.0);
        }
        assert_eq!(emitted[..3], [0.0, 0.0, 0.0]);
        assert_eq!(emitted[3], 1.0);
    }

    #[test]
    fn pointer_left_right_mirror_exactly() {
        let config = GamepadConfig {
            pointer_speed: 500.0,
            ..GamepadConfig::default()
        };
        let mut right_state = control_state(&config);
        let mut left_state = control_state(&config);
        let right_input = PadSample {
            buttons: 0,
            left: (0.0, 0.0),
            right: (0.7, 0.2),
        };
        let left_input = PadSample {
            buttons: 0,
            left: (0.0, 0.0),
            right: (-0.7, 0.2),
        };
        let right_out = step_ms(&mut right_state, right_input, 4200, false, &config);
        let left_out = step_ms(&mut left_state, left_input, 4200, false, &config);
        assert_eq!(right_out.pointer_delta.0, -left_out.pointer_delta.0);
        assert_eq!(right_out.pointer_delta.1, left_out.pointer_delta.1);
        for t in [5200_u64, 6200, 7200] {
            let right_out = step_ms(&mut right_state, right_input, t, false, &config);
            let left_out = step_ms(&mut left_state, left_input, t, false, &config);
            assert_eq!(right_out.pointer_delta.0, -left_out.pointer_delta.0);
            assert_eq!(right_out.pointer_delta.1, left_out.pointer_delta.1);
        }
    }

    #[test]
    fn scroll_repeat_initial_delay_rate_and_release() {
        let config = GamepadConfig::default();
        let mut state = control_state(&config);
        let west = sample(PadButton::West.bit());
        let out = step_ms(&mut state, west, 4000, false, &config);
        assert_eq!(out.wheel_notches, 1);
        let out = step_ms(&mut state, west, 4100, false, &config);
        assert_eq!(out.wheel_notches, 0);
        let out = step_ms(&mut state, west, 4249, false, &config);
        assert_eq!(out.wheel_notches, 0);
        let out = step_ms(&mut state, west, 4250, false, &config);
        assert_eq!(out.wheel_notches, 1);
        let out = step_ms(&mut state, west, 4260, false, &config);
        assert_eq!(out.wheel_notches, 0);
        let out = step_ms(&mut state, west, 4334, false, &config);
        assert_eq!(out.wheel_notches, 1);
        let out = step_ms(&mut state, west, 4334, false, &config);
        assert_eq!(out.wheel_notches, 0);
        let out = step_ms(&mut state, sample(0), 4400, false, &config);
        assert_eq!(out.wheel_notches, 0);
        let out = step_ms(&mut state, sample(0), 9000, false, &config);
        assert_eq!(out.wheel_notches, 0);
    }

    #[test]
    fn remapping_west_to_scroll_down_changes_output() {
        let default_config = GamepadConfig::default();
        let mut default_state = control_state(&default_config);
        let out = step_ms(
            &mut default_state,
            sample(PadButton::West.bit()),
            4000,
            false,
            &default_config,
        );
        assert_eq!(out.wheel_notches, 1);

        let remapped = GamepadConfig::parse("west = scroll_down\n").expect("parse");
        let mut remapped_state = control_state(&remapped);
        let out = step_ms(
            &mut remapped_state,
            sample(PadButton::West.bit()),
            4000,
            false,
            &remapped,
        );
        assert_eq!(out.wheel_notches, -1);
    }

    #[test]
    fn malformed_config_line_only_affects_that_key() {
        let config = GamepadConfig::parse(
            "deadzone = 0.3\n\
             west = not_an_action\n\
             pointer_speed = NaN\n\
             curve = linear\n\
             scroll_rate_hz = fast\n\
             unknown_key = 42\n",
        )
        .expect("parse");
        let defaults = GamepadConfig::default();
        assert_eq!(config.deadzone, 0.3);
        assert_eq!(config.curve, ResponseCurve::Linear);
        assert_eq!(config.bindings.action(PadButton::West), Action::ScrollUp);
        assert_eq!(config.pointer_speed, defaults.pointer_speed);
        assert_eq!(config.scroll_rate_hz, defaults.scroll_rate_hz);
        assert_eq!(config.output_scale, defaults.output_scale);
        assert_eq!(config.navigation_deadzone, defaults.navigation_deadzone);
        assert_eq!(config.bindings.action(PadButton::South), Action::LeftClick);
    }

    #[test]
    fn config_parses_all_keys_and_remaps_bindings() {
        let config = GamepadConfig::parse(
            "# DELIMA gamepad configuration\n\
             deadzone = 0.25\n\
             navigation_deadzone = 0.6\n\
             curve = cubic\n\
             pointer_speed = 1200\n\
             output_scale = 2.0\n\
             scroll_delay_ms = 300\n\
             scroll_rate_hz = 10\n\
             key_delay_ms = 200\n\
             key_rate_hz = 8\n\
             south = middle_click\n\
             east = left_click\n\
             west = scroll_down\n\
             north = none\n\
             lb = page_down\n\
             rb = page_up\n\
             dpad_up = arrow_left\n\
             dpad_down = arrow_right\n\
             dpad_left = arrow_down\n\
             dpad_right = arrow_up\n\
             select = exit_control\n\
             start = left_click\n\
             vendor_note = ignored\n",
        )
        .expect("parse");
        assert_eq!(config.deadzone, 0.25);
        assert_eq!(config.navigation_deadzone, 0.6);
        assert_eq!(config.curve, ResponseCurve::Cubic);
        assert_eq!(config.pointer_speed, 1200.0);
        assert_eq!(config.output_scale, 2.0);
        assert_eq!(config.scroll_delay_ms, 300);
        assert_eq!(config.scroll_rate_hz, 10.0);
        assert_eq!(config.key_delay_ms, 200);
        assert_eq!(config.key_rate_hz, 8.0);
        assert_eq!(
            config.bindings.action(PadButton::South),
            Action::MiddleClick
        );
        assert_eq!(config.bindings.action(PadButton::East), Action::LeftClick);
        assert_eq!(config.bindings.action(PadButton::West), Action::ScrollDown);
        assert_eq!(config.bindings.action(PadButton::North), Action::None);
        assert_eq!(config.bindings.action(PadButton::LB), Action::PageDown);
        assert_eq!(config.bindings.action(PadButton::RB), Action::PageUp);
        assert_eq!(config.bindings.action(PadButton::DPadUp), Action::ArrowLeft);
        assert_eq!(
            config.bindings.action(PadButton::DPadDown),
            Action::ArrowRight
        );
        assert_eq!(
            config.bindings.action(PadButton::DPadLeft),
            Action::ArrowDown
        );
        assert_eq!(
            config.bindings.action(PadButton::DPadRight),
            Action::ArrowUp
        );
        assert_eq!(config.bindings.action(PadButton::Start), Action::None);
    }

    #[test]
    fn left_stick_repeats_navigation_keys() {
        let config = GamepadConfig::default();
        let mut state = control_state(&config);
        let stick = PadSample {
            buttons: 0,
            left: (1.0, 0.0),
            right: (0.0, 0.0),
        };
        let out = step_ms(&mut state, stick, 4000, false, &config);
        assert_eq!(out.key_events, vec![(KEY_RIGHT, true)]);
        let out = step_ms(&mut state, stick, 4100, false, &config);
        assert!(out.key_events.is_empty());
        let out = step_ms(&mut state, stick, 4250, false, &config);
        assert_eq!(out.key_events, vec![(KEY_RIGHT, true)]);
        let out = step_ms(&mut state, sample(0), 4300, false, &config);
        assert_eq!(out.key_events, vec![(KEY_RIGHT, false)]);
    }

    #[test]
    fn dpad_and_bumpers_emit_arrow_and_page_keys() {
        let config = GamepadConfig::default();
        let mut state = control_state(&config);
        let input = sample(PadButton::DPadUp.bit() | PadButton::LB.bit());
        let out = step_ms(&mut state, input, 4000, false, &config);
        assert_eq!(out.key_events, vec![(KEY_UP, true), (KEY_PAGE_UP, true)]);
        let out = step_ms(&mut state, sample(0), 4100, false, &config);
        assert_eq!(out.key_events, vec![(KEY_UP, false), (KEY_PAGE_UP, false)]);
    }

    #[test]
    fn face_buttons_emit_pointer_button_edges() {
        let config = GamepadConfig::default();
        let mut state = control_state(&config);
        let input = sample(PadButton::South.bit() | PadButton::East.bit() | PadButton::North.bit());
        let out = step_ms(&mut state, input, 4000, false, &config);
        assert_eq!(
            out.button_events,
            vec![
                (POINTER_BTN_LEFT, true),
                (POINTER_BTN_RIGHT, true),
                (POINTER_BTN_MIDDLE, true)
            ]
        );
        let out = step_ms(&mut state, sample(0), 4100, false, &config);
        assert_eq!(
            out.button_events,
            vec![
                (POINTER_BTN_LEFT, false),
                (POINTER_BTN_RIGHT, false),
                (POINTER_BTN_MIDDLE, false)
            ]
        );
    }

    #[test]
    fn select_exits_control_mode() {
        let config = GamepadConfig::default();
        let mut state = control_state(&config);
        let out = step_ms(
            &mut state,
            sample(PadButton::Select.bit()),
            4000,
            false,
            &config,
        );
        assert_eq!(out.mode, ControlMode::Normal);
        assert_eq!(out.prompt, None);
    }

    #[test]
    fn non_finite_and_out_of_range_inputs_do_not_panic() {
        let config = GamepadConfig::default();
        let mut state = control_state(&config);
        let inputs = [
            PadSample {
                buttons: 1 << 31,
                left: (f32::NAN, f32::INFINITY),
                right: (f32::NAN, f32::NEG_INFINITY),
            },
            PadSample {
                buttons: (1 << 30) | PadButton::West.bit(),
                left: (f32::MAX, f32::MIN),
                right: (f32::MAX, f32::MIN),
            },
            PadSample {
                buttons: u32::MAX,
                left: (-f32::INFINITY, f32::NAN),
                right: (f32::MIN_POSITIVE, -f32::MIN_POSITIVE),
            },
        ];
        for (index, input) in inputs.into_iter().enumerate() {
            let now = Duration::from_millis(4200 + index as u64 * 1000);
            let out = step(&mut state, input, now, false, &config);
            assert!(out.pointer_delta.0.is_finite());
            assert!(out.pointer_delta.1.is_finite());
        }
        let out = step(
            &mut state,
            PadSample {
                buttons: 1 << 31,
                left: (f32::NAN, f32::INFINITY),
                right: (f32::NAN, f32::NEG_INFINITY),
            },
            Duration::from_millis(9000),
            false,
            &config,
        );
        assert_eq!(out.pointer_delta, (0.0, 0.0));

        let mut armed = armed_state(&config);
        let _ = step_ms(&mut armed, sample(0), 3100, false, &config);
        let out = step_ms(&mut armed, sample(1 << 31), 3200, false, &config);
        assert_eq!(out.mode, ControlMode::Armed);
    }
}
