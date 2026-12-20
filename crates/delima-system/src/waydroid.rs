//! Waydroid probing, output parsers, command builders and keymapper config for
//! `delima-win` and `delima-settings`.
//!
//! The module is display-free: probes and parsers only read files or parse
//! text, command builders return [`Command`] values, and the keymapper/settings
//! structs round-trip a small INI-like format under
//! `$XDG_CONFIG_HOME/delima/`.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::path::{Path, PathBuf};

use crate::session_lock::executable_on_path;
use crate::{Command, mock};

/// Waydroid command-line binary.
pub const WAYDROID_BINARY: &str = "waydroid";
/// Default Waydroid state directory checked for initialization.
pub const STATE_DIR: &str = "/var/lib/waydroid";
/// Config subdirectory under `$XDG_CONFIG_HOME`.
pub const CONFIG_DIR: &str = "delima";
/// Per-package keymapper profile file name.
pub const KEYMAPPER_CONFIG_FILE: &str = "waydroid-keymapper.conf";
/// Auto-workspace/fullscreen settings file name.
pub const WAYDROID_CONFIG_FILE: &str = "waydroid.conf";

/// Whether `waydroid` resolves to an executable on `PATH`.
#[must_use]
pub fn available() -> bool {
    executable_on_path(WAYDROID_BINARY, std::env::var_os("PATH").as_deref())
}

/// [`available`] with an explicit `PATH`, for tests and sandboxes.
#[must_use]
pub fn available_in(path: Option<&OsStr>) -> bool {
    executable_on_path(WAYDROID_BINARY, path)
}

/// Whether the Waydroid container has been initialized in the default state
/// directory.
#[must_use]
pub fn initialized() -> bool {
    initialized_at(Path::new(STATE_DIR))
}

/// Whether `state_dir` contains a Waydroid initialization marker.
#[must_use]
pub fn initialized_at(state_dir: &Path) -> bool {
    state_dir.join("waydroid.cfg").is_file()
}

/// Session/container run state reported by `waydroid status`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RunState {
    /// The session or container is running.
    Running,
    /// The session or container is stopped.
    Stopped,
    /// The session or container is starting or stopping.
    Transitioning,
}

impl RunState {
    /// Parses a status token case-insensitively.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_uppercase().as_str() {
            "RUNNING" => Some(Self::Running),
            "STOPPED" => Some(Self::Stopped),
            "STARTING" | "STOPPING" => Some(Self::Transitioning),
            _ => None,
        }
    }

    /// Canonical uppercase label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Running => "RUNNING",
            Self::Stopped => "STOPPED",
            Self::Transitioning => "TRANSITIONING",
        }
    }
}

/// Android image variant offered by `waydroid init -s`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ImageVariant {
    /// AOSP image without Google services.
    Vanilla,
    /// AOSP image with Google Play services.
    Gapps,
}

impl ImageVariant {
    /// Every supported image variant.
    pub const ALL: [Self; 2] = [Self::Vanilla, Self::Gapps];

    /// Canonical `waydroid init -s` value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Vanilla => "VANILLA",
            Self::Gapps => "GAPPS",
        }
    }

    /// Human-readable description for the setup UI.
    #[must_use]
    pub const fn description(self) -> &'static str {
        match self {
            Self::Vanilla => "AOSP image without Google services",
            Self::Gapps => "AOSP image with Google Play services",
        }
    }

    /// Parses `VANILLA` or `GAPPS` case-insensitively.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_uppercase().as_str() {
            "VANILLA" => Some(Self::Vanilla),
            "GAPPS" => Some(Self::Gapps),
            _ => None,
        }
    }
}

/// Parsed `waydroid status` output.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct WaydroidStatus {
    /// Session state.
    pub session: Option<RunState>,
    /// Container state.
    pub container: Option<RunState>,
    /// Installed image variant, when reported.
    pub image: Option<ImageVariant>,
    /// Session user as printed by Waydroid (`user (1000)`).
    pub session_user: Option<String>,
    /// Wayland display name used by the session.
    pub wayland_display: Option<String>,
}

fn non_empty(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_string())
}

/// Parses `waydroid status` key/value output.
#[must_use]
pub fn parse_status(text: &str) -> WaydroidStatus {
    let mut status = WaydroidStatus::default();
    for line in text.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        let value = value.trim();
        match key.as_str() {
            "session" => status.session = RunState::parse(value),
            "container" => status.container = RunState::parse(value),
            "vendor type" | "system type" | "image" => {
                status.image = ImageVariant::parse(value);
            }
            "session user" => status.session_user = non_empty(value),
            "wayland display" => status.wayland_display = non_empty(value),
            _ => {}
        }
    }
    status
}

/// One installed Android package from `waydroid app list`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WaydroidApp {
    /// Android package id (`com.example.app`).
    pub package: String,
    /// Optional label when the output includes one.
    pub label: Option<String>,
}

/// Whether `package` is a plausible Android package id for command arguments.
#[must_use]
pub fn is_valid_package(package: &str) -> bool {
    if package.is_empty() || package.starts_with('-') {
        return false;
    }
    let mut segments = package.split('.');
    let mut count = 0;
    for segment in segments.by_ref() {
        let mut chars = segment.chars();
        let Some(first) = chars.next() else {
            return false;
        };
        if !(first.is_ascii_alphabetic() || first == '_') {
            return false;
        }
        if !chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_') {
            return false;
        }
        count += 1;
    }
    count >= 2
}

/// Parses `waydroid app list` output.
///
/// Header lines (`Waydroid:`, `Name`) and blank lines are skipped. A line may
/// be just a package id or `<package> <label>` (tab or whitespace separated).
#[must_use]
pub fn parse_app_list(text: &str) -> Vec<WaydroidApp> {
    let mut apps = Vec::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty()
            || line.ends_with(':')
            || line.eq_ignore_ascii_case("Name")
            || line.eq_ignore_ascii_case("Package")
        {
            continue;
        }
        let (package, label) = match line.find(char::is_whitespace) {
            Some(index) => (&line[..index], non_empty(&line[index..])),
            None => (line, None),
        };
        if !is_valid_package(package) {
            continue;
        }
        apps.push(WaydroidApp {
            package: package.to_string(),
            label,
        });
    }
    apps
}

fn command_with(args: Vec<OsString>, mocked: bool, available: bool) -> Option<Command> {
    if mocked || !available {
        return None;
    }
    Some(Command::new(WAYDROID_BINARY, args))
}

/// Builds `waydroid session start` from explicit flags.
#[must_use]
pub fn session_start_command_with(mocked: bool, available: bool) -> Option<Command> {
    command_with(
        vec![OsString::from("session"), OsString::from("start")],
        mocked,
        available,
    )
}

/// Builds `waydroid session start`, or `None` when mocked or not installed.
#[must_use]
pub fn session_start_command() -> Option<Command> {
    session_start_command_with(mock(), available())
}

/// Builds `waydroid session stop` from explicit flags.
#[must_use]
pub fn session_stop_command_with(mocked: bool, available: bool) -> Option<Command> {
    command_with(
        vec![OsString::from("session"), OsString::from("stop")],
        mocked,
        available,
    )
}

/// Builds `waydroid session stop`, or `None` when mocked or not installed.
#[must_use]
pub fn session_stop_command() -> Option<Command> {
    session_stop_command_with(mock(), available())
}

/// Builds `waydroid app launch <package>` from explicit flags.
#[must_use]
pub fn app_launch_command_with(
    package: &str,
    mocked: bool,
    available: bool,
) -> Option<Command> {
    if !is_valid_package(package) {
        return None;
    }
    command_with(
        vec![
            OsString::from("app"),
            OsString::from("launch"),
            OsString::from(package),
        ],
        mocked,
        available,
    )
}

/// Builds `waydroid app launch <package>`, or `None` when mocked, invalid or
/// not installed.
#[must_use]
pub fn app_launch_command(package: &str) -> Option<Command> {
    app_launch_command_with(package, mock(), available())
}

/// Builds `waydroid show-full-ui` from explicit flags.
#[must_use]
pub fn show_full_ui_command_with(mocked: bool, available: bool) -> Option<Command> {
    command_with(vec![OsString::from("show-full-ui")], mocked, available)
}

/// Builds `waydroid show-full-ui`, or `None` when mocked or not installed.
#[must_use]
pub fn show_full_ui_command() -> Option<Command> {
    show_full_ui_command_with(mock(), available())
}

/// Builds `waydroid init -s <VANILLA|GAPPS>` from explicit flags.
#[must_use]
pub fn init_command_with(image: ImageVariant, mocked: bool, available: bool) -> Option<Command> {
    command_with(
        vec![
            OsString::from("init"),
            OsString::from("-s"),
            OsString::from(image.as_str()),
        ],
        mocked,
        available,
    )
}

/// Builds `waydroid init -s <VANILLA|GAPPS>`, or `None` when mocked or not
/// installed.
#[must_use]
pub fn init_command(image: ImageVariant) -> Option<Command> {
    init_command_with(image, mock(), available())
}

/// Normalized screen point `(x, y)` in `0.0..=1.0`.
pub type NormPoint = (f64, f64);

/// Canonical pointer or tablet-pen button bindings shared by compositor and
/// shell.
///
/// Keyboard keys are free-form XKB names; these tokens are the fixed
/// spellings the keymapper maps to pointer/pen buttons.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PointerPenBinding {
    /// Primary mouse button.
    MouseLeft,
    /// Secondary mouse button.
    MouseRight,
    /// Middle mouse button.
    MouseMiddle,
    /// First auxiliary mouse button.
    MouseSide,
    /// Second auxiliary mouse button.
    MouseExtra,
    /// First pen barrel/side button.
    PenBtn1,
    /// Second pen barrel/side button.
    PenBtn2,
    /// Pen eraser button.
    PenEraser,
}

impl PointerPenBinding {
    /// Parses a pointer/pen binding case-insensitively, accepting the compact
    /// display aliases as well as hyphen/underscore spellings.
    #[must_use]
    pub fn parse(binding: &str) -> Option<Self> {
        let normalized = binding
            .trim()
            .to_ascii_lowercase()
            .chars()
            .filter(|character| !matches!(character, '_' | '-' | ' '))
            .collect::<String>();
        match normalized.as_str() {
            "mouseleft" | "mousebtnleft" | "mousebuttonleft" | "lmb" => {
                Some(Self::MouseLeft)
            }
            "mouseright" | "mousebtnright" | "mousebuttonright" | "rmb" => {
                Some(Self::MouseRight)
            }
            "mousemiddle" | "mousebtnmiddle" | "mousebuttonmiddle" | "mmb" => {
                Some(Self::MouseMiddle)
            }
            "mouseside" | "mouse4" | "m4" | "mouseback" => Some(Self::MouseSide),
            "mouseextra" | "mouse5" | "m5" | "mouseforward" => Some(Self::MouseExtra),
            "penbtn1" | "penbutton1" | "pen1" => Some(Self::PenBtn1),
            "penbtn2" | "penbutton2" | "pen2" | "penbarrel" => Some(Self::PenBtn2),
            "peneraser" | "penbutton3" | "eraser" => Some(Self::PenEraser),
            _ => None,
        }
    }

    /// Canonical spelling written to config files and IPC.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MouseLeft => "MouseLeft",
            Self::MouseRight => "MouseRight",
            Self::MouseMiddle => "MouseMiddle",
            Self::MouseSide => "MouseSide",
            Self::MouseExtra => "MouseExtra",
            Self::PenBtn1 => "PenBtn1",
            Self::PenBtn2 => "PenBtn2",
            Self::PenEraser => "PenEraser",
        }
    }

    /// Short overlay badge label.
    #[must_use]
    pub const fn badge(self) -> &'static str {
        match self {
            Self::MouseLeft => "LMB",
            Self::MouseRight => "RMB",
            Self::MouseMiddle => "MMB",
            Self::MouseSide => "M4",
            Self::MouseExtra => "M5",
            Self::PenBtn1 => "Pen1",
            Self::PenBtn2 => "Pen2",
            Self::PenEraser => "Eraser",
        }
    }
}

/// Whether `binding` is a canonical pointer or tablet-pen button token.
#[must_use]
pub fn is_pointer_or_pen_binding(binding: &str) -> bool {
    PointerPenBinding::parse(binding).is_some()
}

/// Returns the canonical spelling of a binding.
///
/// Recognized pointer/pen tokens are normalized to their fixed spelling;
/// keyboard keys and other bindings are returned trimmed and unchanged.
#[must_use]
pub fn canonical_binding(binding: &str) -> String {
    PointerPenBinding::parse(binding).map_or_else(
        || binding.trim().to_string(),
        |pointer| pointer.as_str().to_string(),
    )
}

/// Short display badge for a binding, e.g. `MouseRight` -> `RMB`.
///
/// Keyboard keys keep their trimmed spelling.
#[must_use]
pub fn binding_badge(binding: &str) -> String {
    PointerPenBinding::parse(binding).map_or_else(
        || binding.trim().to_string(),
        |pointer| pointer.badge().to_string(),
    )
}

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
        /// Sampling interval in milliseconds.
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
        let binding = canonical_binding(&binding.into());
        Self::TapHold {
            id: id.into(),
            gamepad_binding: None,
            binding,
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
        let toggle_key = canonical_binding(&toggle_key.into());
        Self::MouseLook {
            id: id.into(),
            gamepad_binding: None,
            center,
            sensitivity,
            toggle_key,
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
                tolerance: _,
                cooldown_ms: _,
                interval_ms: _,
                enabled: _,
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
    if name.trim().is_empty()
        || name.contains(['[', ']', '=', '\n', '\r'])
    {
        return Err(format!("invalid profile name {name:?}"));
    }
    Ok(())
}

/// Global named keymap profile.
#[derive(Clone, Debug, PartialEq)]
pub struct KeymapProfile {
    /// Stable profile name used as the section key in
    /// `waydroid-keymapper.conf`.
    pub name: String,
    /// Legacy Android package id, retained for older configs and the settings
    /// page. Empty for global profiles that are not package-bound.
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

    /// Creates a named global profile. When the name is also a valid legacy
    /// package id it is mirrored into [`Self::package`].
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
    ///
    /// Equal priorities keep their original insertion order.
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
        // `Vec<&KeymapControl>` owns references; map through to `self` so the
        // returned borrow is tied to the profile.
        let id = rules[index].id();
        self.control(id)
    }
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
    Ok((
        parse_coord(x, line, field)?,
        parse_coord(y, line, field)?,
    ))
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
        return Err(ConfigError::new(line, format!("{field}: expected an RGB color")));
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

fn parse_sample_box(value: &str, line: usize, field: &str) -> Result<(f64, f64, f64, f64), ConfigError> {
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
        let kind = pending.kind.as_deref().ok_or_else(|| {
            ConfigError::new(line, format!("control {id:?}: missing type"))
        })?;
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
                    binding: canonical_binding(&binding),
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
                toggle_key: pending.toggle_key.map_or_else(
                    || DEFAULT_LOOK_TOGGLE_KEY.to_string(),
                    |key| canonical_binding(&key),
                ),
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
                    interval_ms: pending.interval_ms.unwrap_or(0),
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
    /// Map right click to Android Back.
    pub right_click_back: bool,
    /// Convert mouse wheel scrolling into touch swipes.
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
                    return Err(ConfigError::new(
                        line,
                        "expected [profile <name>]",
                    ));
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
                    config.wheel_to_swipe =
                        parse_bool(value, line, "wheel_to_swipe")?;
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
                validate_control_id(id)
                    .map_err(|message| ConfigError::new(line, message))?;
                let entry = if let Some(index) =
                    pending.iter().position(|(existing, _)| existing == id)
                {
                    &mut pending[index].1
                } else {
                    pending.push((id.to_string(), PendingControl::new(line)));
                    &mut pending
                        .last_mut()
                        .expect("just pushed pending control")
                        .1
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
                        entry.gamepad_binding =
                            (!value.is_empty()).then(|| value.to_string());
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
                        entry.binding = Some(value.to_string());
                    }
                    "target" | "target_x_y" | "point" => {
                        let (x, y) = parse_point(value, line, key)?;
                        entry.target_x = Some(x);
                        entry.target_y = Some(y);
                    }
                    "target_x" | "x" => {
                        entry.target_x = Some(parse_coord(value, line, key)?);
                    }
                    "target_y" | "y" => {
                        entry.target_y = Some(parse_coord(value, line, key)?);
                    }
                    "hold" => entry.hold = Some(parse_bool(value, line, key)?),
                    "repeat_ms" => {
                        entry.repeat_ms = Some(parse_u32(value, line, key)?);
                    }
                    "sensitivity" => {
                        entry.sensitivity = Some(parse_number(value, line, key)?);
                    }
                    "toggle_key" => entry.toggle_key = Some(value.to_string()),
                    "sample_box" | "sample" => {
                        let (x, y, w, h) = parse_sample_box(value, line, key)?;
                        entry.sample_x = Some(x);
                        entry.sample_y = Some(y);
                        entry.sample_w = Some(w);
                        entry.sample_h = Some(h);
                    }
                    "sample_x" => {
                        entry.sample_x = Some(parse_number(value, line, key)?);
                    }
                    "sample_y" => {
                        entry.sample_y = Some(parse_number(value, line, key)?);
                    }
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
                    "priority" => {
                        entry.priority = Some(parse_i32(value, line, key)?);
                    }
                    "cooldown_ms" => {
                        entry.cooldown_ms = Some(parse_u32(value, line, key)?);
                    }
                    "interval_ms" => {
                        entry.interval_ms = Some(parse_u32(value, line, key)?);
                    }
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
                "dpad_center_x" => {
                    profile.dpad_center.0 = parse_coord(value, line, key)?;
                }
                "dpad_center_y" => {
                    profile.dpad_center.1 = parse_coord(value, line, key)?;
                }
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
                "look_center_x" => {
                    profile.look_center.0 = parse_coord(value, line, key)?;
                }
                "look_center_y" => {
                    profile.look_center.1 = parse_coord(value, line, key)?;
                }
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
                        profile.taps.insert(tap_key.to_string(), point);
                    } else {
                        return Err(ConfigError::new(
                            line,
                            format!("unknown key {key:?}"),
                        ));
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

    /// Serializes top-level preferences and profiles in deterministic name,
    /// tap-key and control order.
    #[must_use]
    pub fn serialize(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!(
            "active_profile = {}\n",
            self.active_profile.as_deref().unwrap_or("")
        ));
        out.push_str(&format!("enabled = {}\n", self.enabled));
        out.push_str(&format!(
            "overlay_mode = {}\n",
            self.overlay_mode.as_str()
        ));
        out.push_str(&format!("mouse_to_touch = {}\n", self.mouse_to_touch));
        out.push_str(&format!("pen_to_touch = {}\n", self.pen_to_touch));
        out.push_str(&format!(
            "right_click_back = {}\n",
            self.right_click_back
        ));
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
                profile.look_toggle_key
            ));
            for (key, (x, y)) in &profile.taps {
                out.push_str(&format!("tap.{key} = {x}, {y}\n"));
            }
            for control in &profile.controls {
                let id = control.id();
                out.push_str(&format!(
                    "control.{id}.type = {}\n",
                    control.kind_name()
                ));
                if let Some(binding) = control.gamepad_binding() {
                    out.push_str(&format!(
                        "control.{id}.gamepad_binding = {binding}\n"
                    ));
                }
                match control {
                    KeymapControl::Joystick {
                        center,
                        radius,
                        label,
                        ..
                    } => {
                        out.push_str(&format!(
                            "control.{id}.center_x = {}\n",
                            center.0
                        ));
                        out.push_str(&format!(
                            "control.{id}.center_y = {}\n",
                            center.1
                        ));
                        out.push_str(&format!(
                            "control.{id}.radius = {radius}\n"
                        ));
                        out.push_str(&format!(
                            "control.{id}.label = {label}\n"
                        ));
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
                            "control.{id}.binding = {binding}\n"
                        ));
                        out.push_str(&format!(
                            "control.{id}.target_x = {}\n",
                            target.0
                        ));
                        out.push_str(&format!(
                            "control.{id}.target_y = {}\n",
                            target.1
                        ));
                        out.push_str(&format!(
                            "control.{id}.hold = {hold}\n"
                        ));
                        if let Some(repeat) = repeat_ms {
                            out.push_str(&format!(
                                "control.{id}.repeat_ms = {repeat}\n"
                            ));
                        }
                        out.push_str(&format!(
                            "control.{id}.label = {label}\n"
                        ));
                    }
                    KeymapControl::MouseLook {
                        center,
                        sensitivity,
                        toggle_key,
                        ..
                    } => {
                        out.push_str(&format!(
                            "control.{id}.center_x = {}\n",
                            center.0
                        ));
                        out.push_str(&format!(
                            "control.{id}.center_y = {}\n",
                            center.1
                        ));
                        out.push_str(&format!(
                            "control.{id}.sensitivity = {sensitivity}\n"
                        ));
                        out.push_str(&format!(
                            "control.{id}.toggle_key = {toggle_key}\n"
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
                        out.push_str(&format!(
                            "control.{id}.target_x = {}\n",
                            target.0
                        ));
                        out.push_str(&format!(
                            "control.{id}.target_y = {}\n",
                            target.1
                        ));
                        out.push_str(&format!(
                            "control.{id}.sample_x = {sample_x}\n"
                        ));
                        out.push_str(&format!(
                            "control.{id}.sample_y = {sample_y}\n"
                        ));
                        out.push_str(&format!(
                            "control.{id}.sample_w = {sample_w}\n"
                        ));
                        out.push_str(&format!(
                            "control.{id}.sample_h = {sample_h}\n"
                        ));
                        out.push_str(&format!(
                            "control.{id}.color = {}, {}, {}\n",
                            color[0], color[1], color[2]
                        ));
                        out.push_str(&format!(
                            "control.{id}.tolerance = {tolerance}\n"
                        ));
                        out.push_str(&format!(
                            "control.{id}.priority = {priority}\n"
                        ));
                        out.push_str(&format!(
                            "control.{id}.cooldown_ms = {cooldown_ms}\n"
                        ));
                        out.push_str(&format!(
                            "control.{id}.interval_ms = {interval_ms}\n"
                        ));
                        out.push_str(&format!(
                            "control.{id}.enabled = {enabled}\n"
                        ));
                        out.push_str(&format!(
                            "control.{id}.label = {label}\n"
                        ));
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

    /// Deletes a profile by name, clearing `active_profile` when it pointed
    /// at the deleted profile.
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

    /// Renames an existing profile, updating the map key, profile name,
    /// legacy package mirror and `active_profile`.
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
            Ok(text) => Self::parse(&text)
                .map_err(|error| format!("{}: {error}", path.display())),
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
        write_config_atomic(path, &self.serialize())
    }
}

fn write_config_atomic(path: &Path, contents: &str) -> Result<(), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("could not create {}: {error}", parent.display()))?;
    }
    let file_name = path
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or("config");
    let temp = path.with_file_name(format!(
        ".{file_name}.tmp.{}",
        std::process::id()
    ));
    std::fs::write(&temp, contents)
        .map_err(|error| format!("could not write {}: {error}", temp.display()))?;
    if let Err(error) = std::fs::rename(&temp, path) {
        let _ = std::fs::remove_file(&temp);
        return Err(format!("could not replace {}: {error}", path.display()));
    }
    Ok(())
}

/// Launcher and workspace integration settings from `waydroid.conf`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WaydroidConfig {
    /// Move a newly mapped Waydroid window to a dedicated fullscreen
    /// workspace automatically.
    pub auto_fullscreen_workspace: bool,
    /// Hide Android/Waydroid apps from the desktop launcher.
    pub hide_android_apps_in_launcher: bool,
}

impl Default for WaydroidConfig {
    fn default() -> Self {
        Self {
            auto_fullscreen_workspace: true,
            hide_android_apps_in_launcher: true,
        }
    }
}

impl WaydroidConfig {
    /// Parses `waydroid.conf` (`key = value`, `#`/`;` comments).
    ///
    /// `auto_fullscreen_workspace` is the primary key; the legacy
    /// `auto_workspace`/`fullscreen` pair is accepted for old configs.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError`] for malformed lines, unknown keys or invalid
    /// boolean values.
    pub fn parse(text: &str) -> Result<Self, ConfigError> {
        let mut auto_fullscreen: Option<bool> = None;
        let mut hide_android_apps: Option<bool> = None;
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
                    auto_fullscreen =
                        Some(parse_bool(value, line, "auto_fullscreen_workspace")?);
                }
                "hide_android_apps_in_launcher" => {
                    hide_android_apps = Some(parse_bool(
                        value,
                        line,
                        "hide_android_apps_in_launcher",
                    )?);
                }
                "auto_workspace" => {
                    legacy_workspace = Some(parse_bool(value, line, "auto_workspace")?);
                }
                "fullscreen" => {
                    legacy_fullscreen = Some(parse_bool(value, line, "fullscreen")?);
                }
                other => {
                    return Err(ConfigError::new(
                        line,
                        format!("unknown key {other:?}"),
                    ));
                }
            }
        }
        let defaults = Self::default();
        let auto_fullscreen_workspace = if let Some(value) = auto_fullscreen {
            value
        } else if legacy_workspace.is_some() || legacy_fullscreen.is_some() {
            legacy_workspace.unwrap_or(true) && legacy_fullscreen.unwrap_or(true)
        } else {
            defaults.auto_fullscreen_workspace
        };
        Ok(Self {
            auto_fullscreen_workspace,
            hide_android_apps_in_launcher: hide_android_apps
                .unwrap_or(defaults.hide_android_apps_in_launcher),
        })
    }

    /// Serializes both toggles in a fixed order.
    #[must_use]
    pub fn serialize(&self) -> String {
        format!(
            "auto_fullscreen_workspace = {}\nhide_android_apps_in_launcher = {}\n",
            self.auto_fullscreen_workspace, self.hide_android_apps_in_launcher
        )
    }

    /// Loads `waydroid.conf` from `path`, returning defaults when absent.
    ///
    /// # Errors
    ///
    /// Returns a message when the file cannot be read or parsed.
    pub fn load_from_path(path: &Path) -> Result<Self, String> {
        match std::fs::read_to_string(path) {
            Ok(text) => Self::parse(&text)
                .map_err(|error| format!("{}: {error}", path.display())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(format!("could not read {}: {error}", path.display())),
        }
    }

    /// Validates and writes `waydroid.conf` atomically to `path`.
    ///
    /// # Errors
    ///
    /// Returns a message when the write fails.
    pub fn save_to_path(&self, path: &Path) -> Result<(), String> {
        write_config_atomic(path, &self.serialize())
    }
}

/// Legacy launch-behavior helpers from `waydroid.conf`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct WaydroidSettings {
    /// Move the Waydroid window to its own workspace automatically.
    pub auto_workspace: bool,
    /// Open Waydroid fullscreen on launch.
    pub fullscreen: bool,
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
    /// Also accepts the newer `auto_fullscreen_workspace` and
    /// `hide_android_apps_in_launcher` keys so files written by
    /// [`WaydroidConfig`] stay readable here.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError`] for malformed lines, unknown keys or invalid
    /// boolean values.
    pub fn parse(text: &str) -> Result<Self, ConfigError> {
        let mut settings = Self::default();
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
                "auto_workspace" => {
                    settings.auto_workspace = parse_bool(value, line, "auto_workspace")?;
                }
                "fullscreen" => {
                    settings.fullscreen = parse_bool(value, line, "fullscreen")?;
                }
                "auto_fullscreen_workspace" => {
                    let enabled =
                        parse_bool(value, line, "auto_fullscreen_workspace")?;
                    settings.auto_workspace = enabled;
                    settings.fullscreen = enabled;
                }
                "hide_android_apps_in_launcher" => {
                    let _ = parse_bool(
                        value,
                        line,
                        "hide_android_apps_in_launcher",
                    )?;
                }
                other => {
                    return Err(ConfigError::new(
                        line,
                        format!("unknown key {other:?}"),
                    ));
                }
            }
        }
        Ok(settings)
    }

    /// Serializes both legacy toggles in a fixed order.
    #[must_use]
    pub fn serialize(&self) -> String {
        format!(
            "auto_workspace = {}\nfullscreen = {}\n",
            self.auto_workspace, self.fullscreen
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

/// `$XDG_CONFIG_HOME/delima/waydroid-keymapper.conf` from explicit values.
#[must_use]
pub fn keymapper_config_path_with(
    xdg_config_home: Option<&Path>,
    home: Option<&Path>,
) -> Option<PathBuf> {
    Some(config_dir_with(xdg_config_home, home)?.join(KEYMAPPER_CONFIG_FILE))
}

/// `$XDG_CONFIG_HOME/delima/waydroid-keymapper.conf` from the environment.
#[must_use]
pub fn keymapper_config_path() -> Option<PathBuf> {
    let xdg = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
    let home = std::env::var_os("HOME").map(PathBuf::from);
    keymapper_config_path_with(xdg.as_deref(), home.as_deref())
}

/// `$XDG_CONFIG_HOME/delima/waydroid.conf` from explicit values.
#[must_use]
pub fn waydroid_config_path_with(
    xdg_config_home: Option<&Path>,
    home: Option<&Path>,
) -> Option<PathBuf> {
    Some(config_dir_with(xdg_config_home, home)?.join(WAYDROID_CONFIG_FILE))
}

/// `$XDG_CONFIG_HOME/delima/waydroid.conf` from the environment.
#[must_use]
pub fn waydroid_config_path() -> Option<PathBuf> {
    let xdg = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
    let home = std::env::var_os("HOME").map(PathBuf::from);
    waydroid_config_path_with(xdg.as_deref(), home.as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    struct Fixture(PathBuf);

    impl Fixture {
        fn new(name: &str) -> Self {
            let base = std::env::temp_dir()
                .join(format!("delima-waydroid-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&base);
            std::fs::create_dir_all(&base).unwrap();
            Self(base)
        }

        fn dir(&self, relative: &str) -> PathBuf {
            let path = self.0.join(relative);
            std::fs::create_dir_all(&path).unwrap();
            path
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn probe_binary_and_initialization_state() {
        let fixture = Fixture::new("probe");
        let bin = fixture.dir("bin");
        let waydroid = bin.join("waydroid");
        std::fs::write(&waydroid, "#!/bin/sh\n").unwrap();
        let mut perms = std::fs::metadata(&waydroid).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&waydroid, perms).unwrap();
        let path = std::env::join_paths([&bin]).unwrap();
        assert!(available_in(Some(path.as_os_str())));
        assert!(!available_in(Some(OsStr::new(""))));
        assert!(!available_in(None));

        let state = fixture.dir("state");
        assert!(!initialized_at(&state));
        assert!(!initialized_at(&fixture.0.join("missing")));
        std::fs::write(state.join("waydroid.cfg"), "[waydroid]\n").unwrap();
        assert!(initialized_at(&state));
    }

    #[test]
    fn status_parser_reads_all_fields() {
        let status = parse_status(
            "Session:\tRUNNING\n\
             Container:\tSTOPPED\n\
             Vendor type:\tGAPPS\n\
             Session user:\tuser (1000)\n\
             Wayland display:\twayland-0\n\
             Extra: ignored\n\
             malformed line\n",
        );
        assert_eq!(status.session, Some(RunState::Running));
        assert_eq!(status.container, Some(RunState::Stopped));
        assert_eq!(status.image, Some(ImageVariant::Gapps));
        assert_eq!(status.session_user.as_deref(), Some("user (1000)"));
        assert_eq!(status.wayland_display.as_deref(), Some("wayland-0"));

        let vanilla = parse_status("Image: vanilla\nContainer: starting\n");
        assert_eq!(vanilla.image, Some(ImageVariant::Vanilla));
        assert_eq!(vanilla.container, Some(RunState::Transitioning));
        assert_eq!(vanilla.session, None);
        assert_eq!(parse_status(""), WaydroidStatus::default());
    }

    #[test]
    fn image_variants_parse_and_describe() {
        assert_eq!(ImageVariant::ALL.len(), 2);
        for image in ImageVariant::ALL {
            assert_eq!(ImageVariant::parse(image.as_str()), Some(image));
            assert!(!image.description().is_empty());
        }
        assert_eq!(ImageVariant::parse(" gapps "), Some(ImageVariant::Gapps));
        assert_eq!(ImageVariant::parse("windows"), None);
        assert_eq!(RunState::parse("runner"), None);
        assert_eq!(RunState::Running.as_str(), "RUNNING");
    }

    #[test]
    fn app_list_parser_skips_headers_and_handles_labels() {
        let apps = parse_app_list(
            "Waydroid:\n\
             Name\n\
             com.android.settings\n\
             com.example.game\tExample Game\n\
             com.example.other  Other App\n\
             \n\
             Package\n\
             bad package name\n",
        );
        assert_eq!(
            apps,
            [
                WaydroidApp {
                    package: "com.android.settings".to_string(),
                    label: None,
                },
                WaydroidApp {
                    package: "com.example.game".to_string(),
                    label: Some("Example Game".to_string()),
                },
                WaydroidApp {
                    package: "com.example.other".to_string(),
                    label: Some("Other App".to_string()),
                },
            ]
        );
        assert!(parse_app_list("").is_empty());
        assert!(is_valid_package("com.example.game"));
        assert!(!is_valid_package(""));
        assert!(!is_valid_package("-rf"));
        assert!(!is_valid_package("bad package"));
    }

    #[test]
    fn command_builders_respect_mock_availability_and_package_validation() {
        let start = session_start_command_with(false, true).unwrap();
        assert_eq!(start.display(), "waydroid session start");
        assert_eq!(
            session_stop_command_with(false, true).unwrap().display(),
            "waydroid session stop"
        );
        assert_eq!(
            app_launch_command_with("com.example.game", false, true)
                .unwrap()
                .display(),
            "waydroid app launch com.example.game"
        );
        assert_eq!(
            show_full_ui_command_with(false, true)
                .unwrap()
                .display(),
            "waydroid show-full-ui"
        );
        assert_eq!(
            init_command_with(ImageVariant::Gapps, false, true)
                .unwrap()
                .display(),
            "waydroid init -s GAPPS"
        );

        assert!(session_start_command_with(true, true).is_none());
        assert!(session_stop_command_with(false, false).is_none());
        assert!(app_launch_command_with("com.example.game", true, true).is_none());
        assert!(app_launch_command_with("com.example.game", false, false).is_none());
        assert!(app_launch_command_with("bad package", false, true).is_none());
        assert!(app_launch_command_with("", false, true).is_none());
        assert!(show_full_ui_command_with(false, false).is_none());
        assert!(init_command_with(ImageVariant::Vanilla, true, true).is_none());
    }

    #[test]
    fn public_waydroid_builders_honour_host_probe() {
        if mock() {
            assert!(session_start_command().is_none());
            assert!(show_full_ui_command().is_none());
            assert!(init_command(ImageVariant::Vanilla).is_none());
        }
        let expected = !mock() && available();
        assert_eq!(session_start_command().is_some(), expected);
        assert_eq!(session_stop_command().is_some(), expected);
        assert_eq!(
            app_launch_command("com.example.game").is_some(),
            expected
        );
        assert_eq!(show_full_ui_command().is_some(), expected);
        assert_eq!(init_command(ImageVariant::Gapps).is_some(), expected);
    }

    #[test]
    fn keymapper_config_roundtrips_through_temp_file() {
        let fixture = Fixture::new("keymapper");
        let xdg = fixture.dir("config");
        let path =
            keymapper_config_path_with(Some(&xdg), Some(&fixture.0)).unwrap();
        assert_eq!(path, xdg.join("delima/waydroid-keymapper.conf"));
        assert_eq!(
            waydroid_config_path_with(Some(&xdg), Some(&fixture.0)).unwrap(),
            xdg.join("delima/waydroid.conf")
        );

        let mut config = KeymapperConfig::default();
        let mut game = KeymapProfile::new("com.example.game");
        game.dpad_center = (0.2, 0.75);
        game.dpad_radius = 0.11;
        game.taps.insert("E".to_string(), (0.85, 0.8));
        game.taps.insert("Space".to_string(), (0.5, 0.5));
        game.look_center = (0.75, 0.4);
        game.look_sensitivity = 1.75;
        game.look_toggle_key = "F9".to_string();
        game.validate().unwrap();
        config.insert(game);
        let mut other = KeymapProfile::new("com.example.other");
        other.taps.insert("F".to_string(), (0.3, 0.4));
        config.insert(other);

        let serialized = config.serialize();
        let parsed = KeymapperConfig::parse(&serialized).unwrap();
        assert_eq!(parsed, config);
        assert_eq!(parsed.serialize(), serialized);
        assert_eq!(
            parsed.profile("com.example.game").unwrap().dpad_center,
            (0.2, 0.75)
        );

        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &serialized).unwrap();
        let from_disk = std::fs::read_to_string(&path).unwrap();
        assert_eq!(KeymapperConfig::parse(&from_disk).unwrap(), config);
    }

    #[test]
    fn keymapper_parser_accepts_comments_defaults_and_rejects_bad_values() {
        let config = KeymapperConfig::parse(
            "# comment\n\
             ; another comment\n\
             [profile com.example.game]\n\
             dpad_center_x = 0.25\n\
             tap.E = 0.9, 0.1\n",
        )
        .unwrap();
        let profile = config.profile("com.example.game").unwrap();
        assert_eq!(profile.dpad_center.0, 0.25);
        assert_eq!(profile.dpad_radius, DEFAULT_DPAD_RADIUS);
        assert_eq!(profile.look_toggle_key, DEFAULT_LOOK_TOGGLE_KEY);
        assert_eq!(profile.taps.get("E"), Some(&(0.9, 0.1)));

        assert!(KeymapperConfig::parse("dpad_center_x = 0.5\n").is_err());
        assert!(KeymapperConfig::parse("[game com.example]\n").is_err());
        assert!(KeymapperConfig::parse("[profile com.example]\n[profile com.example]\n").is_err());
        assert!(KeymapperConfig::parse("[profile com.example]\nunknown = 1\n").is_err());
        assert!(KeymapperConfig::parse("[profile com.example]\ndpad_center_x = 1.5\n").is_err());
        assert!(KeymapperConfig::parse("[profile com.example]\ndpad_radius = 0\n").is_err());
        assert!(KeymapperConfig::parse("[profile com.example]\nlook_sensitivity = -1\n").is_err());
        assert!(KeymapperConfig::parse("[profile com.example]\ntap.E = 0.5\n").is_err());
        assert!(KeymapperConfig::parse("[profile com.example]\nlook_toggle_key = \n").is_err());
    }

    #[test]
    fn waydroid_settings_roundtrip_and_errors() {
        let fixture = Fixture::new("settings");
        let path = waydroid_config_path_with(
            Some(&fixture.dir("xdg")),
            None,
        )
        .unwrap();
        assert_eq!(path, fixture.0.join("xdg/delima/waydroid.conf"));

        let settings = WaydroidSettings {
            auto_workspace: true,
            fullscreen: true,
        };
        let serialized = settings.serialize();
        assert_eq!(WaydroidSettings::parse(&serialized).unwrap(), settings);
        assert_eq!(
            WaydroidSettings::parse("# defaults\nfullscreen = off\n").unwrap(),
            WaydroidSettings::default()
        );
        assert_eq!(
            WaydroidSettings::parse("auto_workspace = yes\nfullscreen = 1\n").unwrap(),
            WaydroidSettings
            {
                auto_workspace: true,
                fullscreen: true,
            }
        );
        assert!(WaydroidSettings::parse("fullscreen = maybe\n").is_err());
        assert!(WaydroidSettings::parse("[section]\n").is_err());
        assert!(WaydroidSettings::parse("unknown = true\n").is_err());
        assert!(WaydroidSettings::parse("garbage\n").is_err());

        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &serialized).unwrap();
        assert_eq!(
            WaydroidSettings::parse(&std::fs::read_to_string(&path).unwrap()).unwrap(),
            settings
        );
    }

    #[test]
    fn config_paths_fall_back_to_home_and_ignore_relative_xdg() {
        let fixture = Fixture::new("paths");
        let home = fixture.dir("home");
        let relative = Path::new("relative/config");
        assert_eq!(
            keymapper_config_path_with(Some(relative), Some(&home)).unwrap(),
            home.join(".config/delima/waydroid-keymapper.conf")
        );
        assert_eq!(
            waydroid_config_path_with(Some(relative), Some(&home)).unwrap(),
            home.join(".config/delima/waydroid.conf")
        );
        assert!(keymapper_config_path_with(Some(relative), None).is_none());
        assert!(waydroid_config_path_with(None, None).is_none());
        assert!(keymapper_config_path().is_some() || std::env::var_os("HOME").is_none());
    }

    #[test]
    fn keymap_overlay_modes_default_and_parse_aliases() {
        assert_eq!(KeymapOverlayMode::default(), KeymapOverlayMode::FullButtons);
        assert_eq!(
            KeymapOverlayMode::FullButtons.as_str(),
            "full_buttons"
        );
        for (value, mode) in [
            ("FullButtons", KeymapOverlayMode::FullButtons),
            ("full-buttons", KeymapOverlayMode::FullButtons),
            ("labels_only", KeymapOverlayMode::LabelsOnly),
            ("Labels Only", KeymapOverlayMode::LabelsOnly),
            ("hidden", KeymapOverlayMode::Hidden),
        ] {
            assert_eq!(KeymapOverlayMode::parse(value), Some(mode));
        }
        assert_eq!(KeymapOverlayMode::parse("bogus"), None);
    }

    #[test]
    fn keymapper_global_profiles_roundtrip_controls_and_preferences() {
        let mut profile = KeymapProfile::named("Main Profile");
        profile
            .upsert_control(
                KeymapControl::joystick("move", (0.2, 0.72), 0.14, "WASD")
                    .with_gamepad_binding("left-stick"),
            )
            .unwrap();
        profile
            .upsert_control(KeymapControl::tap_hold(
                "fire",
                "MouseLeft",
                (0.85, 0.8),
                true,
                Some(120),
                "Fire",
            ))
            .unwrap();
        profile
            .upsert_control(KeymapControl::mouse_look(
                "look",
                (0.7, 0.5),
                1.75,
                "F10",
            ))
            .unwrap();
        profile
            .upsert_control(KeymapControl::auto_click_if(
                "loot",
                (0.4, 0.5),
                (0.35, 0.44, 0.1, 0.12),
                [200, 180, 20],
                12,
                5,
                250,
                100,
                true,
                "Loot",
            ))
            .unwrap();
        profile
            .upsert_control(KeymapControl::auto_click_if(
                "low",
                (0.4, 0.6),
                (0.35, 0.54, 0.1, 0.12),
                [200, 180, 20],
                40,
                -2,
                0,
                50,
                true,
                "Low",
            ))
            .unwrap();
        profile
            .upsert_control(KeymapControl::auto_click_if(
                "disabled",
                (0.4, 0.7),
                (0.35, 0.64, 0.1, 0.12),
                [200, 180, 20],
                40,
                99,
                0,
                50,
                false,
                "Disabled",
            ))
            .unwrap();
        profile.validate().unwrap();

        let mut config = KeymapperConfig::default();
        assert_eq!(config.active_profile, None);
        assert!(config.enabled);
        assert_eq!(config.overlay_mode, KeymapOverlayMode::FullButtons);
        assert!(!config.mouse_to_touch);
        assert!(!config.pen_to_touch);
        assert!(!config.right_click_back);
        assert!(config.wheel_to_swipe);

        config.save_profile(profile.clone()).unwrap();
        config.set_active_profile(Some("Main Profile")).unwrap();
        config.enabled = false;
        config.overlay_mode = KeymapOverlayMode::LabelsOnly;
        config.mouse_to_touch = true;
        config.pen_to_touch = true;
        config.right_click_back = true;
        config.wheel_to_swipe = false;

        let serialized = config.serialize();
        assert!(serialized.contains("active_profile = Main Profile"));
        assert!(serialized.contains("overlay_mode = labels_only"));
        assert!(serialized.contains("control.move.type = joystick"));
        assert!(serialized.contains("control.move.gamepad_binding = left-stick"));
        assert!(serialized.contains("control.loot.type = auto_click_if"));
        let parsed = KeymapperConfig::parse(&serialized).unwrap();
        assert_eq!(parsed, config);
        assert_eq!(parsed.serialize(), serialized);

        let loaded = parsed.profile("Main Profile").unwrap();
        assert_eq!(loaded.control("move").unwrap().gamepad_binding(), Some("left-stick"));
        assert_eq!(loaded.control("fire").unwrap().kind_name(), "tap_hold");
        assert_eq!(
            loaded.sorted_auto_clicks()
                .iter()
                .map(|control| control.id())
                .collect::<Vec<_>>(),
            ["disabled", "loot", "low"]
        );
        assert_eq!(
            loaded
                .active_auto_clicks()
                .iter()
                .map(|control| control.id())
                .collect::<Vec<_>>(),
            ["loot", "low"]
        );
        // High priority wins on a color match; tolerance is inclusive.
        assert_eq!(
            loaded.select_auto_click([200, 180, 20]).unwrap().id(),
            "loot"
        );
        assert_eq!(
            loaded.select_auto_click([212, 168, 32]).unwrap().id(),
            "loot"
        );
        assert!(loaded.select_auto_click([0, 0, 0]).is_none());
        let low = loaded.control("low").unwrap();
        assert_eq!(low.matches_color([200, 180, 20]), Some(true));
    }

    #[test]
    fn auto_click_rgb_and_tolerance_clamp_and_sample_center_works() {
        let config = KeymapperConfig::parse(
            "enabled = true\n\
             [profile Rules]\n\
             control.jump.type = tap_hold\n\
             control.jump.binding = Space\n\
             control.jump.target = 0.5, 0.9\n\
             control.jump.hold = false\n\
             control.jump.label = Jump\n\
             control.big.type = auto_click_if\n\
             control.big.target_x = 0.2\n\
             control.big.target_y = 0.3\n\
             control.big.sample_center_x = 0.5\n\
             control.big.sample_center_y = 0.5\n\
             control.big.sample_w = 0.1\n\
             control.big.sample_h = 0.2\n\
             control.big.color = 300, -5, 128\n\
             control.big.tolerance = 999\n\
             control.big.priority = 42\n\
             control.big.cooldown_ms = 10\n\
             control.big.interval_ms = 20\n\
             control.big.enabled = true\n\
             control.big.label = Big\n\
             control.hex.type = auto_click_if\n\
             control.hex.target = 0.1, 0.1\n\
             control.hex.sample_box = 0.0, 0.0, 0.1, 0.1\n\
             control.hex.color = #00ff80\n\
             control.hex.tolerance = -7\n\
             control.hex.priority = 1\n",
        )
        .unwrap();
        let profile = config.profile("Rules").unwrap();
        let Some(KeymapControl::AutoClickIf {
            sample_x,
            sample_y,
            sample_w,
            sample_h,
            color,
            tolerance,
            priority,
            ..
        }) = profile.control("big")
        else {
            panic!("big rule missing");
        };
        assert_eq!((*sample_x, *sample_y, *sample_w, *sample_h), (0.45, 0.4, 0.1, 0.2));
        assert_eq!(*color, [255, 0, 128]);
        assert_eq!(*tolerance, 255);
        assert_eq!(*priority, 42);
        let Some(KeymapControl::AutoClickIf {
            color,
            tolerance,
            ..
        }) = profile.control("hex")
        else {
            panic!("hex rule missing");
        };
        assert_eq!(*color, [0, 255, 128]);
        assert_eq!(*tolerance, 0);
        assert_eq!(
            profile
                .sorted_auto_clicks()
                .iter()
                .map(|control| control.id())
                .collect::<Vec<_>>(),
            ["big", "hex"]
        );
        // Joystick defaults still apply when only partial fields are present.
        let defaults = KeymapperConfig::parse(
            "[profile Defaults]\n\
             control.stick.type = joystick\n\
             control.stick.label = Move\n",
        )
        .unwrap();
        let stick = defaults
            .profile("Defaults")
            .unwrap()
            .control("stick")
            .unwrap();
        assert_eq!(
            stick,
            &KeymapControl::joystick("stick", DEFAULT_DPAD_CENTER, DEFAULT_DPAD_RADIUS, "Move")
        );
    }

    #[test]
    fn global_profiles_save_load_delete_rename_and_validate() {
        let fixture = Fixture::new("global-profiles");
        let path = fixture.0.join("delima/waydroid-keymapper.conf");

        let mut config = KeymapperConfig::default();
        assert_eq!(KeymapperConfig::load_from_path(&path).unwrap(), config);

        let mut main = KeymapProfile::named("Main");
        main.upsert_control(KeymapControl::joystick(
            "stick",
            (0.2, 0.7),
            0.1,
            "Move",
        ))
        .unwrap();
        let mut alt = KeymapProfile::named("Alt");
        alt.upsert_control(KeymapControl::tap_hold(
            "tap",
            "E",
            (0.8, 0.8),
            false,
            None,
            "Tap",
        ))
        .unwrap();
        config.save_profile(main.clone()).unwrap();
        config.save_profile(alt.clone()).unwrap();
        config.set_active_profile(Some("Main")).unwrap();
        config.save_to_path(&path).unwrap();

        let loaded = KeymapperConfig::load_from_path(&path).unwrap();
        assert_eq!(loaded, config);
        assert_eq!(loaded.profile("Main"), Some(&main));
        assert_eq!(loaded.profile("Alt"), Some(&alt));

        let mut renamed = loaded.clone();
        renamed.rename_profile("Main", "Primary").unwrap();
        assert_eq!(renamed.active_profile.as_deref(), Some("Primary"));
        assert!(renamed.profile("Main").is_none());
        assert_eq!(renamed.profile("Primary").unwrap().name, "Primary");
        assert_eq!(renamed.profile("Primary").unwrap().package, "Primary");
        assert!(renamed.rename_profile("Alt", "Primary").is_err());
        assert_eq!(renamed.profile("Alt").unwrap(), &alt);
        assert!(renamed.rename_profile("missing", "Nope").is_err());
        assert!(renamed.rename_profile("Primary", "Bad[Name]").is_err());

        let mut deleted = renamed.clone();
        let removed = deleted.delete_profile("Primary").unwrap();
        assert_eq!(removed.name, "Primary");
        assert_eq!(deleted.active_profile, None);
        assert!(deleted.delete_profile("Primary").is_none());
        assert_eq!(deleted.profiles.len(), 1);

        // Validation errors cover duplicate ids, ranges, missing references
        // and malformed control types.
        let mut duplicate = KeymapProfile::named("Dup");
        duplicate
            .upsert_control(KeymapControl::joystick(
                "same",
                (0.5, 0.5),
                0.1,
                "A",
            ))
            .unwrap();
        duplicate.controls.push(KeymapControl::joystick(
            "same",
            (0.4, 0.4),
            0.1,
            "B",
        ));
        assert!(duplicate.validate().is_err());

        let mut bad_radius = KeymapProfile::named("BadRadius");
        bad_radius.controls.push(KeymapControl::joystick(
            "bad",
            (0.5, 0.5),
            0.0,
            "Bad",
        ));
        let mut bad_radius_config = KeymapperConfig::default();
        bad_radius_config.insert(bad_radius);
        assert!(bad_radius_config.validate().is_err());

        let mut bad_hold = KeymapProfile::named("BadHold");
        bad_hold.controls.push(KeymapControl::tap_hold(
            "hold",
            "E",
            (0.5, 0.5),
            true,
            Some(0),
            "Bad",
        ));
        assert!(bad_hold.validate().is_err());
        assert!(
            KeymapConfig::parse(&{
                let mut cfg = KeymapperConfig::default();
                cfg.insert(bad_hold);
                cfg.serialize()
            })
            .is_err()
        );
        assert!(
            KeymapperConfig::parse(
                "active_profile = Missing\n[profile Main]\n"
            )
            .is_err()
        );
        assert!(
            KeymapperConfig::parse(
                "[profile Main]\ncontrol.a.type = nope\n"
            )
            .is_err()
        );
        assert!(
            KeymapperConfig::parse(
                "[profile Main]\ncontrol.a.type = tap_hold\n\
                 control.a.target_x = 0.5\n\
                 control.a.target_y = 0.5\n"
            )
            .is_err()
        );
        assert!(
            KeymapperConfig::parse(
                "[profile Main]\ncontrol.a.type = auto_click_if\n\
                 control.a.target = 0.5, 0.5\n\
                 control.a.sample_box = 0.9, 0.9, 0.2, 0.2\n"
            )
            .is_err()
        );
        assert!(
            KeymapperConfig::parse(
                "[profile Main]\ncontrol.a.type = auto_click_if\n\
                 control.a.target = 0.5, 0.5\n\
                 control.a.color = 1, 2\n"
            )
            .is_err()
        );
        assert!(
            KeymapperConfig::parse(
                "[profile Main]\ncontrol.a.type = joystick\n\
                 control.a.unknown = 1\n"
            )
            .is_err()
        );
    }

    #[test]
    fn waydroid_config_defaults_roundtrip_legacy_and_file() {
        let fixture = Fixture::new("waydroid-config");
        let path = fixture.0.join("delima/waydroid.conf");

        let defaults = WaydroidConfig::default();
        assert!(defaults.auto_fullscreen_workspace);
        assert!(defaults.hide_android_apps_in_launcher);
        assert_eq!(
            WaydroidConfig::parse(&defaults.serialize()).unwrap(),
            defaults
        );
        assert_eq!(
            WaydroidConfig::parse("# comment\nfullscreen = off\n").unwrap(),
            WaydroidConfig {
                auto_fullscreen_workspace: false,
                hide_android_apps_in_launcher: true,
            }
        );
        assert_eq!(
            WaydroidConfig::parse(
                "auto_workspace = yes\nfullscreen = 1\n\
                 hide_android_apps_in_launcher = false\n"
            )
            .unwrap(),
            WaydroidConfig {
                auto_fullscreen_workspace: true,
                hide_android_apps_in_launcher: false,
            }
        );
        let explicit = WaydroidConfig {
            auto_fullscreen_workspace: false,
            hide_android_apps_in_launcher: false,
        };
        assert_eq!(
            WaydroidConfig::parse(&explicit.serialize()).unwrap(),
            explicit
        );
        assert!(WaydroidConfig::parse("hide_android_apps_in_launcher = maybe\n").is_err());
        assert!(WaydroidConfig::parse("[section]\n").is_err());
        assert!(WaydroidConfig::parse("unknown = true\n").is_err());
        assert_eq!(WaydroidConfig::load_from_path(&path).unwrap(), defaults);

        explicit.save_to_path(&path).unwrap();
        assert_eq!(WaydroidConfig::load_from_path(&path).unwrap(), explicit);
        // The legacy helper still reads files written by WaydroidConfig.
        let legacy = WaydroidSettings::parse(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(!legacy.auto_workspace);
        assert!(!legacy.fullscreen);
    }

    #[test]
    fn keymapper_pointer_click_and_wheel_defaults_are_backward_compatible() {
        let defaults = KeymapperConfig::default();
        assert!(!defaults.right_click_back);
        assert!(defaults.wheel_to_swipe);

        // Existing files written before these keys existed keep the defaults.
        let legacy = KeymapperConfig::parse(
            "enabled = true\n\
             mouse_to_touch = true\n\
             [profile Main]\n\
             look_toggle_key = F10\n",
        )
        .unwrap();
        assert!(!legacy.right_click_back);
        assert!(legacy.wheel_to_swipe);

        let explicit = KeymapperConfig::parse(
            "right_click_back = true\n\
             wheel_to_swipe = false\n",
        )
        .unwrap();
        assert!(explicit.right_click_back);
        assert!(!explicit.wheel_to_swipe);
        let serialized = explicit.serialize();
        assert!(serialized.contains("right_click_back = true\n"));
        assert!(serialized.contains("wheel_to_swipe = false\n"));
        assert_eq!(KeymapperConfig::parse(&serialized).unwrap(), explicit);

        // Roundtrip through defaults too, and reject non-boolean values.
        assert_eq!(
            KeymapperConfig::parse(&defaults.serialize()).unwrap(),
            defaults
        );
        assert!(defaults.serialize().contains("right_click_back = false\n"));
        assert!(defaults.serialize().contains("wheel_to_swipe = true\n"));
        assert!(KeymapperConfig::parse("right_click_back = maybe\n").is_err());
        assert!(KeymapperConfig::parse("wheel_to_swipe = maybe\n").is_err());
    }

    #[test]
    fn keymapper_pointer_and_pen_bindings_normalize_and_validate() {
        let canonical = [
            ("MouseLeft", "MouseLeft", "LMB"),
            ("MouseRight", "MouseRight", "RMB"),
            ("MouseMiddle", "MouseMiddle", "MMB"),
            ("MouseSide", "MouseSide", "M4"),
            ("MouseExtra", "MouseExtra", "M5"),
            ("PenBtn1", "PenBtn1", "Pen1"),
            ("PenBtn2", "PenBtn2", "Pen2"),
            ("PenEraser", "PenEraser", "Eraser"),
        ];
        for (token, expected, badge) in canonical {
            assert!(is_pointer_or_pen_binding(token));
            assert_eq!(canonical_binding(token), expected);
            assert_eq!(binding_badge(token), badge);
            assert_eq!(
                PointerPenBinding::parse(token).map(PointerPenBinding::as_str),
                Some(expected)
            );
            // Loose user spellings normalize to the same canonical token.
            assert_eq!(
                canonical_binding(&token.to_ascii_lowercase()),
                expected
            );
        }
        assert_eq!(canonical_binding(" mouse_right "), "MouseRight");
        assert_eq!(canonical_binding("pen-eraser"), "PenEraser");
        assert_eq!(canonical_binding("MouseLeft"), "MouseLeft");
        assert!(!is_pointer_or_pen_binding("E"));
        assert!(!is_pointer_or_pen_binding("Space"));
        assert_eq!(canonical_binding(" E "), "E");
        assert_eq!(binding_badge("Space"), "Space");

        let mut profile = KeymapProfile::named("Inputs");
        for (index, (token, _, _)) in canonical.iter().enumerate() {
            profile
                .upsert_control(KeymapControl::tap_hold(
                    format!("tap-{index}"),
                    *token,
                    (0.5, 0.5),
                    false,
                    None,
                    "Tap",
                ))
                .unwrap();
        }
        profile
            .upsert_control(KeymapControl::tap_hold(
                "tap-lowercase",
                "mouseright",
                (0.4, 0.4),
                true,
                Some(100),
                "Lower",
            ))
            .unwrap();
        profile
            .upsert_control(KeymapControl::mouse_look(
                "look",
                (0.7, 0.5),
                1.5,
                "pen_eraser",
            ))
            .unwrap();
        profile.validate().unwrap();

        let Some(KeymapControl::TapHold { binding, .. }) =
            profile.control("tap-lowercase")
        else {
            panic!("tap-lowercase missing");
        };
        assert_eq!(binding, "MouseRight");
        let Some(KeymapControl::MouseLook { toggle_key, .. }) =
            profile.control("look")
        else {
            panic!("look missing");
        };
        assert_eq!(toggle_key, "PenEraser");

        let mut config = KeymapperConfig::default();
        config.save_profile(profile.clone()).unwrap();
        let serialized = config.serialize();
        assert!(serialized.contains("control.tap-lowercase.binding = MouseRight\n"));
        assert!(serialized.contains("control.look.toggle_key = PenEraser\n"));
        assert_eq!(KeymapperConfig::parse(&serialized).unwrap(), config);

        // Parsed configs canonicalize pointer/pen tokens in both control kinds
        // and legacy look toggles.
        let parsed = KeymapperConfig::parse(
            "[profile Inputs]\n\
             look_toggle_key = rmb\n\
             control.tap.type = tap_hold\n\
             control.tap.binding = m4\n\
             control.tap.target = 0.5, 0.5\n\
             control.look.type = mouse_look\n\
             control.look.toggle_key = pen2\n",
        )
        .unwrap();
        let parsed_profile = parsed.profile("Inputs").unwrap();
        assert_eq!(parsed_profile.look_toggle_key, "MouseRight");
        let Some(KeymapControl::TapHold { binding, .. }) =
            parsed_profile.control("tap")
        else {
            panic!("tap missing");
        };
        assert_eq!(binding, "MouseSide");
        let Some(KeymapControl::MouseLook { toggle_key, .. }) =
            parsed_profile.control("look")
        else {
            panic!("look missing");
        };
        assert_eq!(toggle_key, "PenBtn2");
    }
}
