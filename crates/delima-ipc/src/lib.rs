//! Compositor ⇄ shell IPC seam, shared by both sides.
//!
//! A newline-delimited text protocol over a Unix socket: simple, dependency
//! free, and trivially testable. The compositor listens; `delima-shell`
//! connects and both sides send commands at will. Both crates link this one
//! implementation so the wire format cannot drift.
//!
//! Window records travel as a framed list (`windows-begin`, one `window` line
//! per entry, `windows-end`) so the shell can rebuild its taskbar from a single
//! atomic snapshot instead of guessing when a partial update is complete.

use std::io::{Read, Write};
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};

pub mod launch;
pub mod prefs;

/// Workspace-local window bounds, normalized to permille (`0..=1000`).
///
/// `x`/`width` are permille of the workspace's output width, `y`/`height` of
/// its work-area height, both relative to the window's own workspace. The
/// shell can therefore scale an accurate miniature of the layout without ever
/// learning the output's pixel size.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct WindowGeometry {
    /// Left edge inside the workspace.
    pub x: i32,
    /// Top edge inside the workspace.
    pub y: i32,
    /// Window width.
    pub width: i32,
    /// Window height.
    pub height: i32,
}

impl WindowGeometry {
    /// Normalization denominator: permille.
    pub const PERMILLE: i32 = 1000;

    /// Normalizes a workspace-local rectangle against its workspace area.
    #[must_use]
    pub fn from_rect(x: f64, y: f64, width: f64, height: f64, area_w: f64, area_h: f64) -> Self {
        fn permille(value: f64, extent: f64) -> i32 {
            if !value.is_finite() || extent <= 0.0 {
                return 0;
            }
            // `as` saturates, so a huge/NaN product can never wrap.
            (value / extent * f64::from(WindowGeometry::PERMILLE)).round() as i32
        }
        fn clamp(value: i32) -> i32 {
            value.clamp(0, WindowGeometry::PERMILLE)
        }
        Self {
            x: clamp(permille(x, area_w)),
            y: clamp(permille(y, area_h)),
            width: clamp(permille(width, area_w)),
            height: clamp(permille(height, area_h)),
        }
    }

    /// Normalizes a workspace-local rectangle while preserving cross-workspace
    /// horizontal overhang (`x` may be negative and `x + width` may exceed `PERMILLE`).
    #[must_use]
    pub fn from_continuous_rect(
        x: f64,
        y: f64,
        width: f64,
        height: f64,
        area_w: f64,
        area_h: f64,
    ) -> Self {
        fn permille(value: f64, extent: f64) -> i32 {
            if !value.is_finite() || extent <= 0.0 {
                return 0;
            }
            (value / extent * f64::from(WindowGeometry::PERMILLE)).round() as i32
        }
        Self {
            x: permille(x, area_w).clamp(-Self::PERMILLE, Self::PERMILLE),
            y: permille(y, area_h).clamp(0, Self::PERMILLE),
            width: permille(width, area_w).clamp(0, Self::PERMILLE * 2),
            height: permille(height, area_h).clamp(0, Self::PERMILLE),
        }
    }

    /// Scales the rectangle into an `area_w` x `area_h` canvas.
    #[must_use]
    pub fn scaled(self, area_w: i32, area_h: i32) -> (i32, i32, i32, i32) {
        fn scale(value: i32, extent: i32) -> i32 {
            if extent <= 0 {
                return 0;
            }
            // Widen before multiplying: a permille value times a 4K extent
            // overflows nothing, but the intermediate stays exact.
            (i64::from(value) * i64::from(extent) / i64::from(WindowGeometry::PERMILLE)) as i32
        }
        (
            scale(self.x, area_w),
            scale(self.y, area_h),
            scale(self.width, area_w),
            scale(self.height, area_h),
        )
    }
}

/// One running toplevel as the taskbar sees it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WindowRecord {
    /// Compositor-side window id.
    pub id: u32,
    /// Workspace the window lives on (`1..=count`).
    pub workspace: usize,
    /// Whether the window currently holds keyboard focus.
    pub focused: bool,
    /// Whether the window is minimized (hidden from its workspace).
    pub minimized: bool,
    /// Whether the window is actually on screen: on the active workspace and
    /// not minimized. The taskbar uses it to dim background workspaces.
    pub visible: bool,
    /// Workspace-local bounds, for miniature layout previews.
    pub geometry: WindowGeometry,
    /// `xdg_toplevel.app_id`, empty when the client has not set one.
    pub app_id: String,
    /// `xdg_toplevel.title`, empty when the client has not set one.
    pub title: String,
    /// Parent toplevel id for transient/child dialogs.
    ///
    /// Child windows stay stacked above their parent and the taskbar groups
    /// them into the parent's slot, even when the client never set an app id.
    pub parent_id: Option<u32>,
    /// Whether the X11 client asked to stay out of the taskbar
    /// (`_NET_WM_STATE_SKIP_TASKBAR`). Always false for Wayland windows.
    pub skip_taskbar: bool,
}

/// One advertised mode of a monitor, as the settings UI lists it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MonitorMode {
    /// Horizontal pixels.
    pub width: u32,
    /// Vertical pixels.
    pub height: u32,
    /// Refresh rate in millihertz (60000 = 60Hz).
    pub refresh_mhz: u32,
    /// The connector marked this mode preferred.
    pub preferred: bool,
}

/// One monitor as the settings UI and the shell see it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MonitorRecord {
    /// Connector name, e.g. `HDMI-A-1`, `DP-1`, `WINIT-1`.
    pub connector: String,
    /// Make and model, e.g. `DELIMA Nested`.
    pub make_model: String,
    /// Whether the output is enabled and scanning out.
    pub enabled: bool,
    /// Active mode width in physical pixels.
    pub width: u32,
    /// Active mode height in physical pixels.
    pub height: u32,
    /// Active mode refresh in millihertz.
    pub refresh_mhz: u32,
    /// Active scale in milli-units (1000 = 1.0x, 1500 = 1.5x).
    pub scale_milli: u32,
    /// Logical x position in the global layout.
    pub x: i32,
    /// Logical y position in the global layout.
    pub y: i32,
    /// Physical dimensions in millimetres, `(0, 0)` when unknown.
    pub physical_mm: (u32, u32),
    /// Every mode the connector advertises.
    pub modes: Vec<MonitorMode>,
}

/// One keyboard and pointing-device configuration, as both sides see it.
///
/// Every field mirrors one `key = value` line of
/// `~/.config/delima/input.conf`; the compositor is the only writer, the shell
/// only reads the current values back and sends a modified copy.
///
/// `pointer_speed`/`touchpad_speed` are `f64`, so this record (and therefore
/// [`Command`]) is `PartialEq` but not `Eq`: a float has no total equivalence.
#[derive(Clone, Debug, PartialEq)]
pub struct InputConfigRecord {
    /// Comma-separated XKB layouts, e.g. `us,de`.
    pub layouts: String,
    /// Comma-separated variants, one per layout (empty entries allowed).
    pub variants: String,
    /// Index of the active layout inside `layouts`.
    pub active_layout: usize,
    /// Compose key name: `none`, `ralt`, `caps`, `menu`, `lwin`, `rwin`, `scroll`.
    pub compose_key: String,
    /// Key repeat delay in milliseconds.
    pub repeat_delay: u32,
    /// Key repeat rate in hertz.
    pub repeat_rate: u32,
    /// Pointer acceleration speed in `-1.0..=1.0` (`0.0` is neutral).
    pub pointer_speed: f64,
    /// Touchpad acceleration speed in `-1.0..=1.0` (`0.0` is neutral).
    pub touchpad_speed: f64,
    /// Touchpad natural (inverted) scrolling.
    pub natural_scroll: bool,
    /// Touchpad tap-to-click.
    pub tap_to_click: bool,
    /// Tablet left-handed (button-swapped) mode.
    pub tablet_left_handed: bool,
    /// Hold `Alt` and drag anywhere on a window to move (left) or resize (right).
    pub alt_drag: bool,
}

/// What the running backend and its hardware can do.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HardwareCapsRecord {
    /// Backend name: `drm` or `winit`.
    pub backend: String,
    /// DRM card node, empty when not applicable.
    pub gpu_node: String,
    /// Render node used for dmabuf feedback, empty when unknown.
    pub render_node: String,
    /// The device accepted the atomic KMS API.
    pub atomic: bool,
    /// A hardware cursor plane is usable.
    pub hardware_cursor: bool,
    /// Opaque fullscreen buffers can be scanned out directly.
    pub direct_scanout: bool,
    /// `zwp_linux_dmabuf_v1` was advertised.
    pub dmabuf: bool,
    /// Number of usable overlay planes.
    pub overlay_planes: u32,
    /// Number of cursor planes.
    pub cursor_planes: u32,
    /// Number of negotiated format modifiers.
    pub modifiers: u32,
}

/// The compositor's gamepad control mode, as it crosses the IPC wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ControlModeWire {
    /// No gamepad output; the activation chord is watched.
    Normal,
    /// The activation chord fired and Start is awaited.
    Armed,
    /// The gamepad drives the pointer, wheel, buttons and navigation keys.
    Control,
}

impl ControlModeWire {
    /// The wire token encoding this mode.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Armed => "armed",
            Self::Control => "control",
        }
    }

    /// Parses a wire token; unknown tokens are rejected.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "normal" => Some(Self::Normal),
            "armed" => Some(Self::Armed),
            "control" => Some(Self::Control),
            _ => None,
        }
    }
}

/// A command travelling either direction.
///
/// `PartialEq` only: [`InputConfigRecord`] carries acceleration speeds as
/// `f64`, which has no total equivalence.
#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    /// Toggle the shell drawer.
    ToggleDrawer,
    /// Open the drawer.
    OpenDrawer,
    /// Close the drawer.
    CloseDrawer,
    /// Report the active workspace (`1..=count`).
    Workspace(usize),
    /// Request a workspace switch.
    SwitchWorkspace(usize),
    /// Snap the current viewport, resolving ties in the compositor.
    SnapDominant,
    /// Temporarily allow Settings to record an accelerator.
    RecordShortcut(bool),
    /// Ask for a full state snapshot.
    RequestState,
    /// Full state snapshot: active workspace.
    State {
        /// Active workspace, `1..=count`.
        workspace: usize,
    },
    /// Start of a window-list snapshot.
    WindowsBegin,
    /// One window inside a snapshot.
    Window(WindowRecord),
    /// End of a window-list snapshot.
    WindowsEnd {
        /// Number of records sent between begin and end.
        count: usize,
    },
    /// Ask for a window-list snapshot.
    RequestWindows,
    /// Shell -> compositor: capture live window thumbnails now.
    ///
    /// Sent only when the Workspace Overview opens; the compositor performs no
    /// thumbnail work on an idle desktop.
    RequestThumbnails,
    /// Compositor -> shell: one window's freshly captured thumbnail.
    ///
    /// `path` names a top-down RGBA8 file in the compositor's runtime
    /// directory, `width * height * 4` bytes long. `generation` is monotonically
    /// increasing so a late frame can never replace a newer thumbnail.
    WindowThumbnail {
        /// Compositor-side window id.
        id: u32,
        /// Capture generation for this window.
        generation: u64,
        /// Pixel width of the file.
        width: u32,
        /// Pixel height of the file.
        height: u32,
        /// File containing the pixels.
        path: PathBuf,
    },
    /// Compositor -> shell: the window closed; drop its cached thumbnail.
    ThumbnailRemoved(u32),
    /// Shell -> compositor: capture the active output.
    ///
    /// `region: true` asks the shell to open the crop/region picker overlay
    /// once the capture arrives.
    RequestScreenshot {
        /// Whether the shell should open the region picker.
        region: bool,
    },
    /// Compositor -> shell: a captured screenshot.
    ///
    /// `path` names a top-down RGBA8 file (`width * height * 4` bytes) written
    /// atomically to `$XDG_RUNTIME_DIR/delima-shots-<pid>/shot-<gen>.rgba`.
    ScreenshotCaptured {
        /// Pixel width of the file.
        width: u32,
        /// Pixel height of the file.
        height: u32,
        /// File containing the pixels.
        path: PathBuf,
        /// Whether the shell should open the region picker.
        region: bool,
    },
    /// Focus a window: restores it if minimized and switches workspace.
    FocusWindow(u32),
    /// Minimize a window without closing it.
    MinimizeWindow(u32),
    /// Focus a running window of `app_id`, or ask the shell to launch it.
    LaunchOrFocus(String),
    /// Shell-side launch request for an app with no running window.
    Launch(String),
    /// Shell -> compositor: a launch started and may need a placeholder.
    ///
    /// `icon` is an icon hint: a path to a 72x72 straight-alpha RGBA file when
    /// the shell resolved one, otherwise the desktop icon name.
    LaunchPending {
        /// Unique launch attempt token.
        token: u64,
        /// Desktop entry id or program id of the launched app.
        app_id: String,
        /// Display name shown on the placeholder card.
        name: String,
        /// Resolved icon pixel path or icon theme name.
        icon: String,
        /// Target workspace (`1..=count`).
        workspace: usize,
    },
    /// Compositor -> shell: the launched window mapped with its final geometry.
    LaunchMapped {
        /// Launch attempt token.
        token: u64,
        /// Output-local logical left edge.
        x: i32,
        /// Output-local logical top edge.
        y: i32,
        /// Logical width.
        w: i32,
        /// Logical height.
        h: i32,
    },
    /// Either side: a launch attempt was abandoned (spawn error, focus
    /// activated an existing window, or the placeholder timed out).
    LaunchCancelled {
        /// Launch attempt token.
        token: u64,
    },
    /// Grow the workspace set by one.
    AddWorkspace,
    /// Remove a workspace, migrating its windows to the previous one.
    RemoveWorkspace(usize),
    /// Report the number of workspaces.
    WorkspaceCount(usize),
    /// Continuously pan the workspace strip by logical pixels.
    PanWorkspace(i32),
    /// Compositor -> shell: normalized camera position for the workspace
    /// indicator.
    ///
    /// `pos_permille` is `(camera_x / output_width) * 1000` wrapped into
    /// `0..(count * 1000)`, so the shell can draw a proportional pill without
    /// learning the output's pixel size. Coalesced: an idle desktop sends
    /// nothing.
    CameraPos {
        /// Normalized camera position in `0..(count * 1000)`.
        pos_permille: u32,
        /// Active workspace (`1..=count`).
        active: usize,
        /// Number of workspaces on the ring.
        count: usize,
    },
    /// Shell -> compositor: seek the camera to a normalized position.
    ///
    /// The shell's workspace indicator pill pans the strip continuously;
    /// values outside the ring wrap instead of being rejected.
    SetCameraPos(u32),
    /// Ask for a monitor snapshot.
    RequestMonitors,
    /// Start of a monitor-list snapshot.
    MonitorsBegin,
    /// One monitor inside a snapshot.
    Monitor(MonitorRecord),
    /// End of a monitor-list snapshot.
    MonitorsEnd {
        /// Number of records sent between begin and end.
        count: usize,
    },
    /// Hardware capabilities of the running backend.
    HardwareCaps(HardwareCapsRecord),
    /// Shell -> compositor: apply and persist one monitor configuration.
    ApplyMonitor {
        /// Connector name, e.g. `HDMI-A-1`.
        name: String,
        /// Whether the output should scan out.
        enabled: bool,
        /// Mode width in pixels.
        width: u32,
        /// Mode height in pixels.
        height: u32,
        /// Mode refresh in millihertz.
        refresh_mhz: u32,
        /// Scale in milli-units (1000 = 1.0x).
        scale_milli: u32,
        /// Logical x position in the global layout.
        x: i32,
        /// Logical y position in the global layout.
        y: i32,
    },
    /// Dismiss transient popovers such as the tray Quick Popover.
    CloseQuick,
    /// Dismiss the right-edge Side Panel.
    CloseSidePanel,
    /// Report whether an application is fullscreen. The shell answers by
    /// showing its fullscreen quick-control island instead of the bottom panel.
    SetFullscreen(bool),
    /// Shell -> compositor: authoritative interactive state of the shell's
    /// `Layer::Overlay` surfaces so closed/fading layers never swallow input.
    LayerState {
        /// Interactive fullscreen overlay (`Super` drawer or peek).
        overlay: bool,
        /// Tray Quick Popover (`delima-tray-popover`).
        tray: bool,
        /// Right-edge Side Panel (`delima-sidepanel`).
        sidepanel: bool,
    },
    /// Compositor -> shell: a client set a new clipboard selection.
    ///
    /// The payload is the selection's text, so a clipboard history can be
    /// recorded without the shell ever touching a `wl_data_device`.
    ClipboardCopied(String),
    /// Shell -> compositor: serve `text` as the clipboard selection, so any
    /// Wayland client can paste it immediately.
    SetClipboard(String),
    /// Shell asks the compositor to offer a locally saved PNG.
    SetClipboardPng(String),
    /// Compositor -> shell: `Super+V` / `Alt+V` was pressed.
    ToggleClipboard,
    /// Ask for the current keyboard and pointing-device configuration.
    RequestInputConfig,
    /// Compositor -> shell: the configuration currently in force.
    InputConfig(InputConfigRecord),
    /// Shell -> compositor: persist and apply this configuration immediately.
    ApplyInputConfig(InputConfigRecord),
    /// Compositor -> shell: the active keyboard layout.
    ///
    /// Sent when the layout or the layout list changes, and as part of every
    /// state snapshot, so a freshly connected shell always knows it.
    KeyboardLayout {
        /// Active layout index in `layouts`.
        active: usize,
        /// Number of layouts in the keymap.
        count: usize,
        /// XKB layout code of the active layout, e.g. `us`.
        code: String,
        /// Human readable name of the active layout.
        name: String,
    },
    /// Shell -> compositor: cycle to the next keyboard layout.
    SwitchKeyboardLayout,
    /// Compositor -> shell: toggle the Workspace Overview (`Super+Tab`).
    ToggleWorkspaceOverview,
    /// Compositor -> shell: close the Workspace Overview.
    CloseWorkspaceOverview,
    /// Compositor -> shell: pointer entered or left the bottom fullscreen hot-edge.
    IslandEdgeHover(bool),
    /// Compositor -> shell: the fullscreen bottom-edge lock state changed.
    ///
    /// When locked, Waydroid keeps a fullscreen bottom-edge input barrier active.
    FullscreenEdgeLockChanged {
        /// Whether the fullscreen bottom-edge lock is active.
        locked: bool,
    },
    /// Shell -> compositor: toggle the fullscreen bottom-edge lock.
    ///
    /// Sent from Waydroid `F3`, the Fullscreen Island lock button, or a global
    /// shortcut.
    ToggleFullscreenEdgeLock,
    /// Compositor -> shell: XWayland display number (`DISPLAY=:N`) is ready.
    X11Display(u32),
    /// Shell -> compositor: move window `id` to the 1-based `workspace`.
    MoveWindowToWorkspace {
        /// Compositor window id.
        id: u32,
        /// Target workspace, `1..=count`.
        workspace: usize,
    },
    /// Shell -> compositor: focus window `id`, or pull it to the active
    /// workspace first when Ctrl is physically held (used by layer-shell
    /// panels/islands that run with `KeyboardMode::None`).
    BringOrFocusWindow(u32),
    /// Shell -> compositor: forcibly terminate the client owning window `id`.
    ForceKillWindow(u32),
    /// Shell -> compositor: cleanly end the compositor session.
    SessionLogout,
    /// Compositor -> shell: the Alt+Tab switcher is showing `windows` with
    /// `selected` highlighted.
    AltTabOpen {
        /// MRU-ordered window ids, including minimized windows.
        windows: Vec<u32>,
        /// Highlighted index into `windows`.
        selected: usize,
    },
    /// Compositor -> shell: Alt was released; the selected window is active.
    AltTabCommit,
    /// Compositor -> shell: Escape cancelled the Alt+Tab switcher.
    AltTabCancel,
    /// Compositor -> shell: a hardware function key was pressed.
    HardwareAction(String),
    /// Shell -> compositor: enter lock isolation immediately.
    ///
    /// The compositor blanks every output with a protected fallback frame
    /// until an authorized `ext_session_lock_v1` client claims the session.
    /// Receiving this request alone never unlocks anything.
    RequestLock,
    /// Compositor -> shell: the session lock state changed.
    ///
    /// `locked` becomes `true` only after a protected frame has been presented
    /// on every output. It becomes `false` only after a live locker that
    /// received its `locked` event sends `unlock_and_destroy`.
    LockState {
        /// Whether the session is locked.
        locked: bool,
    },
    /// Compositor -> shell: Waydroid gained or lost keyboard focus.
    ///
    /// The shell shows the unobtrusive `F1 Activate · F2 Edit` hint pill and
    /// anchors the keymapper overlay over the Waydroid window while focused.
    WaydroidFocusChanged {
        /// Whether a Waydroid window currently holds focus.
        focused: bool,
        /// Waydroid window logical width.
        width: i32,
        /// Waydroid window logical height.
        height: i32,
    },
    /// Bidirectional keymapper runtime state shared between compositor and
    /// shell so the overlay and F1/F2 toggles never drift.
    WaydroidKeymapperState {
        /// Whether the keymapper is active.
        active: bool,
        /// Whether the edit overlay is open.
        editing: bool,
        /// Active keymap profile name, empty when none is selected.
        profile: String,
        /// Overlay mode label (`full_buttons`, `labels_only`, `hidden`).
        overlay_mode: String,
        /// Mouse-to-touch conversion enabled.
        mouse_to_touch: bool,
        /// Pen-to-touch conversion enabled.
        pen_to_touch: bool,
    },
    /// Shell -> compositor: toggle the keymapper master switch (`F1`).
    ToggleKeymapperActive,
    /// Shell -> compositor: toggle the keymapper edit overlay (`F2`).
    ToggleKeymapperEdit,
    /// Shell -> compositor: sample the Waydroid screen color at a normalized
    /// point, used by the edit overlay's "Pick Screen Color" button.
    SampleWaydroidPixel {
        /// Normalized X coordinate inside the Waydroid window.
        x: f64,
        /// Normalized Y coordinate inside the Waydroid window.
        y: f64,
        /// Request correlation id echoed in [`Command::WaydroidPixelSampled`].
        request_id: u64,
    },
    /// Compositor -> shell: exact RGB color sampled for
    /// [`Command::SampleWaydroidPixel`].
    WaydroidPixelSampled {
        /// Request correlation id from [`Command::SampleWaydroidPixel`].
        request_id: u64,
        /// Red channel.
        r: u8,
        /// Green channel.
        g: u8,
        /// Blue channel.
        b: u8,
    },
    /// Compositor -> shell: ask the user to press Start to activate gamepad
    /// control mode.
    GamepadPrompt,
    /// Compositor -> shell: the gamepad control mode changed.
    ///
    /// Emitted only on change, so an idle desktop sends nothing.
    GamepadMode(ControlModeWire),
    /// Shell -> compositor: inject one key press or release.
    InjectKey {
        /// Raw evdev key code.
        keycode: u32,
        /// Whether the key is pressed (`true`) or released (`false`).
        pressed: bool,
    },
}

impl Command {
    /// Encodes a command as one protocol line (without the newline).
    #[must_use]
    pub fn encode(&self) -> String {
        match self {
            Self::ToggleDrawer => "drawer-toggle".into(),
            Self::OpenDrawer => "drawer-open".into(),
            Self::CloseDrawer => "drawer-close".into(),
            Self::Workspace(workspace) => format!("workspace {workspace}"),
            Self::SnapDominant => "snap-dominant".into(),
            Self::RecordShortcut(on) => format!("record-shortcut {on}"),
            Self::SwitchWorkspace(workspace) => format!("switch-workspace {workspace}"),
            Self::RequestState => "state?".into(),
            Self::State { workspace } => format!("state {workspace}"),
            Self::WindowsBegin => "windows-begin".into(),
            Self::Window(record) => format!(
                "window {} {} {} {} {} {} {} {} {} {} {} {} {}",
                record.id,
                record.workspace,
                u8::from(record.focused),
                u8::from(record.minimized),
                u8::from(record.visible),
                record.geometry.x,
                record.geometry.y,
                record.geometry.width,
                record.geometry.height,
                encode_field(&record.app_id),
                encode_field(&record.title),
                record
                    .parent_id
                    .map_or_else(|| "-".to_string(), |parent| parent.to_string()),
                u8::from(record.skip_taskbar),
            ),
            Self::WindowsEnd { count } => format!("windows-end {count}"),
            Self::RequestWindows => "windows?".into(),
            Self::RequestThumbnails => "thumbnails?".into(),
            Self::WindowThumbnail {
                id,
                generation,
                width,
                height,
                path,
            } => format!(
                "thumbnail {id} {generation} {width} {height} {}",
                encode_field(&path.to_string_lossy())
            ),
            Self::ThumbnailRemoved(id) => format!("thumbnail-removed {id}"),
            Self::RequestScreenshot { region } => {
                format!("screenshot? {}", u8::from(*region))
            }
            Self::ScreenshotCaptured {
                width,
                height,
                path,
                region,
            } => format!(
                "screenshot {width} {height} {} {}",
                u8::from(*region),
                encode_field(&path.to_string_lossy())
            ),
            Self::FocusWindow(id) => format!("focus-window {id}"),
            Self::MinimizeWindow(id) => format!("minimize-window {id}"),
            Self::LaunchOrFocus(app_id) => format!("launch-or-focus {}", encode_field(app_id)),
            Self::Launch(app_id) => format!("launch {}", encode_field(app_id)),
            Self::LaunchPending {
                token,
                app_id,
                name,
                icon,
                workspace,
            } => format!(
                "launch-pending {token} {workspace} {} {} {}",
                encode_field(app_id),
                encode_field(name),
                encode_field(icon)
            ),
            Self::LaunchMapped { token, x, y, w, h } => {
                format!("launch-mapped {token} {x} {y} {w} {h}")
            }
            Self::LaunchCancelled { token } => format!("launch-cancelled {token}"),
            Self::AddWorkspace => "add-workspace".into(),
            Self::RemoveWorkspace(workspace) => format!("remove-workspace {workspace}"),
            Self::WorkspaceCount(count) => format!("workspace-count {count}"),
            Self::PanWorkspace(delta_px) => format!("workspace-pan {delta_px}"),
            Self::CameraPos {
                pos_permille,
                active,
                count,
            } => format!("camera-pos {pos_permille} {active} {count}"),
            Self::SetCameraPos(permille) => format!("set-camera-pos {permille}"),
            Self::RequestMonitors => "monitors?".into(),
            Self::MonitorsBegin => "monitors-begin".into(),
            Self::Monitor(record) => {
                let mut line = format!(
                    "monitor {} {} {} {} {} {} {} {} {} {} {} {}",
                    encode_field(&record.connector),
                    encode_field(&record.make_model),
                    u8::from(record.enabled),
                    record.width,
                    record.height,
                    record.refresh_mhz,
                    record.scale_milli,
                    record.x,
                    record.y,
                    record.physical_mm.0,
                    record.physical_mm.1,
                    record.modes.len(),
                );
                for mode in &record.modes {
                    line.push(' ');
                    line.push_str(&format!(
                        "{}:{}:{}:{}",
                        mode.width,
                        mode.height,
                        mode.refresh_mhz,
                        u8::from(mode.preferred)
                    ));
                }
                line
            }
            Self::MonitorsEnd { count } => format!("monitors-end {count}"),
            Self::HardwareCaps(caps) => format!(
                "hardware-caps {} {} {} {} {} {} {} {} {} {}",
                encode_field(&caps.backend),
                encode_field(&caps.gpu_node),
                encode_field(&caps.render_node),
                u8::from(caps.atomic),
                u8::from(caps.hardware_cursor),
                u8::from(caps.direct_scanout),
                u8::from(caps.dmabuf),
                caps.overlay_planes,
                caps.cursor_planes,
                caps.modifiers,
            ),
            Self::ApplyMonitor {
                name,
                enabled,
                width,
                height,
                refresh_mhz,
                scale_milli,
                x,
                y,
            } => format!(
                "apply-monitor {} {} {width} {height} {refresh_mhz} {scale_milli} {x} {y}",
                encode_field(name),
                u8::from(*enabled),
            ),
            Self::CloseQuick => "quick-close".into(),
            Self::CloseSidePanel => "sidepanel-close".into(),
            Self::SetFullscreen(fullscreen) => format!("fullscreen {}", u8::from(*fullscreen)),
            Self::ClipboardCopied(text) => format!("clipboard-copied {}", encode_field(text)),
            Self::SetClipboard(text) => format!("set-clipboard {}", encode_field(text)),
            Self::SetClipboardPng(path) => format!("set-clipboard-png {}", encode_field(path)),
            Self::ToggleClipboard => "clipboard-toggle".into(),
            Self::RequestInputConfig => "input?".into(),
            Self::InputConfig(record) => format!("input-config {}", encode_input_config(record)),
            Self::ApplyInputConfig(record) => {
                format!("apply-input-config {}", encode_input_config(record))
            }
            Self::KeyboardLayout {
                active,
                count,
                code,
                name,
            } => format!(
                "keyboard-layout {active} {count} {} {}",
                encode_field(code),
                encode_field(name)
            ),
            Self::SwitchKeyboardLayout => "switch-keyboard-layout".into(),
            Self::ToggleWorkspaceOverview => "ws-overview-toggle".into(),
            Self::CloseWorkspaceOverview => "ws-overview-close".into(),
            Self::IslandEdgeHover(hovered) => format!("island-edge {}", u8::from(*hovered)),
            Self::FullscreenEdgeLockChanged { locked } => {
                format!("fullscreen-edge-lock {}", u8::from(*locked))
            }
            Self::ToggleFullscreenEdgeLock => "toggle-fullscreen-edge-lock".into(),
            Self::X11Display(display) => format!("x11-display {display}"),
            Self::MoveWindowToWorkspace { id, workspace } => {
                format!("move-window-to-workspace {id} {workspace}")
            }
            Self::BringOrFocusWindow(id) => format!("bring-or-focus-window {id}"),
            Self::ForceKillWindow(id) => format!("force-kill-window {id}"),
            Self::SessionLogout => "session-logout".into(),
            Self::AltTabOpen { windows, selected } => {
                let mut line = format!("alt-tab-open {selected} {}", windows.len());
                for id in windows {
                    line.push(' ');
                    line.push_str(&id.to_string());
                }
                line
            }
            Self::AltTabCommit => "alt-tab-commit".into(),
            Self::AltTabCancel => "alt-tab-cancel".into(),
            Self::HardwareAction(action) => {
                format!("hardware-action {}", encode_field(action))
            }
            Self::RequestLock => "lock-request".into(),
            Self::LockState { locked } => format!("lock-state {}", u8::from(*locked)),
            Self::LayerState {
                overlay,
                tray,
                sidepanel,
            } => format!(
                "layer-state {} {} {}",
                u8::from(*overlay),
                u8::from(*tray),
                u8::from(*sidepanel)
            ),
            Self::WaydroidFocusChanged {
                focused,
                width,
                height,
            } => format!("waydroid-focus {} {width} {height}", u8::from(*focused)),
            Self::WaydroidKeymapperState {
                active,
                editing,
                profile,
                overlay_mode,
                mouse_to_touch,
                pen_to_touch,
            } => format!(
                "waydroid-keymapper-state {} {} {} {} {} {}",
                u8::from(*active),
                u8::from(*editing),
                encode_field(profile),
                encode_field(overlay_mode),
                u8::from(*mouse_to_touch),
                u8::from(*pen_to_touch)
            ),
            Self::ToggleKeymapperActive => "toggle-keymapper-active".into(),
            Self::ToggleKeymapperEdit => "toggle-keymapper-edit".into(),
            Self::SampleWaydroidPixel { x, y, request_id } => {
                format!("sample-waydroid-pixel {x} {y} {request_id}")
            }
            Self::WaydroidPixelSampled {
                request_id,
                r,
                g,
                b,
            } => format!("waydroid-pixel-sampled {request_id} {r} {g} {b}"),
            Self::GamepadPrompt => "gamepad-prompt".into(),
            Self::GamepadMode(mode) => format!("gamepad-mode {}", mode.as_str()),
            Self::InjectKey { keycode, pressed } => {
                format!("inject-key {keycode} {}", u8::from(*pressed))
            }
        }
    }

    /// Parses one protocol line.
    #[must_use]
    pub fn parse(line: &str) -> Option<Self> {
        let line = line.trim_end_matches(['\n', '\r']);
        if line.trim().is_empty() {
            return None;
        }
        let mut parts = line.split_whitespace();
        let head = parts.next()?;
        match head {
            "drawer-toggle" => Some(Self::ToggleDrawer),
            "drawer-open" => Some(Self::OpenDrawer),
            "drawer-close" => Some(Self::CloseDrawer),
            "quick-close" => Some(Self::CloseQuick),
            "sidepanel-close" => Some(Self::CloseSidePanel),
            "state?" => Some(Self::RequestState),
            "windows-begin" => Some(Self::WindowsBegin),
            "windows?" => Some(Self::RequestWindows),
            "thumbnails?" => Some(Self::RequestThumbnails),
            "thumbnail" => {
                let id = parts.next()?.parse().ok()?;
                let generation = parts.next()?.parse().ok()?;
                let width = parts.next()?.parse().ok()?;
                let height = parts.next()?.parse().ok()?;
                let path = PathBuf::from(decode_field(parts.next()?));
                Some(Self::WindowThumbnail {
                    id,
                    generation,
                    width,
                    height,
                    path,
                })
            }
            "thumbnail-removed" => Some(Self::ThumbnailRemoved(parts.next()?.parse().ok()?)),
            "screenshot?" => Some(Self::RequestScreenshot {
                region: matches!(parts.next()?, "1" | "true" | "on"),
            }),
            "screenshot" => {
                // The path may be empty (a blocked capture reports zero
                // dimensions and no file), so split by field count instead of
                // dropping a trailing empty token.
                let mut fields = line.splitn(5, ' ');
                let _ = fields.next()?;
                let width = fields.next()?.parse().ok()?;
                let height = fields.next()?.parse().ok()?;
                let region = matches!(fields.next()?, "1" | "true" | "on");
                let path = PathBuf::from(decode_field(fields.next().unwrap_or_default()));
                Some(Self::ScreenshotCaptured {
                    width,
                    height,
                    path,
                    region,
                })
            }
            "add-workspace" => Some(Self::AddWorkspace),
            "fullscreen" => {
                let value = parts.next()?;
                Some(Self::SetFullscreen(matches!(value, "1" | "true" | "on")))
            }
            "layer-state" => {
                let overlay = matches!(parts.next()?, "1" | "true" | "on");
                let tray = matches!(parts.next()?, "1" | "true" | "on");
                let sidepanel = matches!(parts.next()?, "1" | "true" | "on");
                Some(Self::LayerState {
                    overlay,
                    tray,
                    sidepanel,
                })
            }
            "workspace" => {
                let workspace = parts.next()?.parse().ok()?;
                Some(Self::Workspace(workspace))
            }
            "snap-dominant" => Some(Self::SnapDominant),
            "record-shortcut" => Some(Self::RecordShortcut(parts.next()?.parse().ok()?)),
            "switch-workspace" => {
                let workspace = parts.next()?.parse().ok()?;
                Some(Self::SwitchWorkspace(workspace))
            }
            "remove-workspace" => {
                let workspace = parts.next()?.parse().ok()?;
                Some(Self::RemoveWorkspace(workspace))
            }
            "workspace-count" => {
                let count = parts.next()?.parse().ok()?;
                Some(Self::WorkspaceCount(count))
            }
            "workspace-pan" => {
                let delta_px = parts.next()?.parse().ok()?;
                Some(Self::PanWorkspace(delta_px))
            }
            "camera-pos" => {
                let pos_permille = parts.next()?.parse().ok()?;
                let active = parts.next()?.parse().ok()?;
                let count = parts.next()?.parse().ok()?;
                Some(Self::CameraPos {
                    pos_permille,
                    active,
                    count,
                })
            }
            "set-camera-pos" => Some(Self::SetCameraPos(parts.next()?.parse().ok()?)),
            "monitors?" => Some(Self::RequestMonitors),
            "monitors-begin" => Some(Self::MonitorsBegin),
            "monitors-end" => {
                let count = parts.next()?.parse().ok()?;
                Some(Self::MonitorsEnd { count })
            }
            "monitor" => {
                // Two encoded leading fields and a variable mode tail, so the
                // fixed prefix is split instead of whitespace-tokenizing: an
                // empty make/model must survive.
                let mut fields = line.splitn(14, ' ');
                let _ = fields.next()?;
                let connector = decode_field(fields.next()?);
                let make_model = decode_field(fields.next()?);
                let enabled = matches!(fields.next()?, "1" | "true" | "on");
                let width = fields.next()?.parse().ok()?;
                let height = fields.next()?.parse().ok()?;
                let refresh_mhz = fields.next()?.parse().ok()?;
                let scale_milli = fields.next()?.parse().ok()?;
                let x = fields.next()?.parse().ok()?;
                let y = fields.next()?.parse().ok()?;
                let physical_mm = (fields.next()?.parse().ok()?, fields.next()?.parse().ok()?);
                let mode_count: usize = fields.next()?.parse().ok()?;
                let mut modes = Vec::with_capacity(mode_count);
                for token in fields.next().unwrap_or_default().split_whitespace() {
                    let mut parts = token.split(':');
                    let mode = MonitorMode {
                        width: parts.next()?.parse().ok()?,
                        height: parts.next()?.parse().ok()?,
                        refresh_mhz: parts.next()?.parse().ok()?,
                        preferred: matches!(parts.next().unwrap_or("0"), "1" | "true" | "on"),
                    };
                    modes.push(mode);
                }
                if modes.len() != mode_count {
                    return None;
                }
                Some(Self::Monitor(MonitorRecord {
                    connector,
                    make_model,
                    enabled,
                    width,
                    height,
                    refresh_mhz,
                    scale_milli,
                    x,
                    y,
                    physical_mm,
                    modes,
                }))
            }
            "hardware-caps" => {
                let mut fields = line.splitn(11, ' ');
                let _ = fields.next()?;
                let backend = decode_field(fields.next()?);
                let gpu_node = decode_field(fields.next()?);
                let render_node = decode_field(fields.next()?);
                let atomic = matches!(fields.next()?, "1" | "true" | "on");
                let hardware_cursor = matches!(fields.next()?, "1" | "true" | "on");
                let direct_scanout = matches!(fields.next()?, "1" | "true" | "on");
                let dmabuf = matches!(fields.next()?, "1" | "true" | "on");
                let overlay_planes = fields.next()?.parse().ok()?;
                let cursor_planes = fields.next()?.parse().ok()?;
                let modifiers = fields.next()?.parse().ok()?;
                Some(Self::HardwareCaps(HardwareCapsRecord {
                    backend,
                    gpu_node,
                    render_node,
                    atomic,
                    hardware_cursor,
                    direct_scanout,
                    dmabuf,
                    overlay_planes,
                    cursor_planes,
                    modifiers,
                }))
            }
            "apply-monitor" => {
                let name = decode_field(parts.next()?);
                let enabled = matches!(parts.next()?, "1" | "true" | "on");
                let width = parts.next()?.parse().ok()?;
                let height = parts.next()?.parse().ok()?;
                let refresh_mhz = parts.next()?.parse().ok()?;
                let scale_milli = parts.next()?.parse().ok()?;
                let x = parts.next()?.parse().ok()?;
                let y = parts.next()?.parse().ok()?;
                Some(Self::ApplyMonitor {
                    name,
                    enabled,
                    width,
                    height,
                    refresh_mhz,
                    scale_milli,
                    x,
                    y,
                })
            }
            "state" => {
                let workspace = parts.next()?.parse().ok()?;
                Some(Self::State { workspace })
            }
            "windows-end" => {
                let count = parts.next()?.parse().ok()?;
                Some(Self::WindowsEnd { count })
            }
            "window" => {
                // Two encoded trailing fields may be empty, so split by the
                // fixed prefix and never trim the payload. The parent and
                // skip_taskbar tokens are optional, so older lines still parse.
                let mut fields = line.splitn(14, ' ');
                let _ = fields.next()?;
                let id = fields.next()?.parse().ok()?;
                let workspace = fields.next()?.parse().ok()?;
                let focused = matches!(fields.next()?, "1" | "true" | "on");
                let minimized = matches!(fields.next()?, "1" | "true" | "on");
                let visible = matches!(fields.next()?, "1" | "true" | "on");
                let geometry = WindowGeometry {
                    x: fields.next()?.parse().ok()?,
                    y: fields.next()?.parse().ok()?,
                    width: fields.next()?.parse().ok()?,
                    height: fields.next()?.parse().ok()?,
                };
                let app_id = decode_field(fields.next()?);
                let title = decode_field(fields.next().unwrap_or_default());
                let parent_id = fields.next().and_then(|raw| raw.trim().parse().ok());
                let skip_taskbar = matches!(
                    fields.next().unwrap_or_default().trim(),
                    "1" | "true" | "on"
                );
                Some(Self::Window(WindowRecord {
                    id,
                    workspace,
                    focused,
                    minimized,
                    visible,
                    geometry,
                    app_id,
                    title,
                    parent_id,
                    skip_taskbar,
                }))
            }
            "clipboard-toggle" => Some(Self::ToggleClipboard),
            "input?" => Some(Self::RequestInputConfig),
            "input-config" => Some(Self::InputConfig(decode_input_config(line, head)?)),
            "apply-input-config" => Some(Self::ApplyInputConfig(decode_input_config(line, head)?)),
            "keyboard-layout" => {
                let active = parts.next()?.parse().ok()?;
                let count = parts.next()?.parse().ok()?;
                let code = decode_field(parts.next().unwrap_or_default());
                let name = decode_field(parts.next().unwrap_or_default());
                Some(Self::KeyboardLayout {
                    active,
                    count,
                    code,
                    name,
                })
            }
            "switch-keyboard-layout" => Some(Self::SwitchKeyboardLayout),
            "ws-overview-toggle" => Some(Self::ToggleWorkspaceOverview),
            "ws-overview-close" => Some(Self::CloseWorkspaceOverview),
            "island-edge" => {
                let value = parts.next()?;
                Some(Self::IslandEdgeHover(matches!(value, "1" | "true" | "on")))
            }
            "fullscreen-edge-lock" => {
                let value = parts.next()?;
                Some(Self::FullscreenEdgeLockChanged {
                    locked: matches!(value, "1" | "true" | "on"),
                })
            }
            "toggle-fullscreen-edge-lock" => Some(Self::ToggleFullscreenEdgeLock),
            "x11-display" => Some(Self::X11Display(parts.next()?.parse().ok()?)),
            "move-window-to-workspace" => {
                let id = parts.next()?.parse().ok()?;
                let workspace = parts.next()?.parse().ok()?;
                Some(Self::MoveWindowToWorkspace { id, workspace })
            }
            "bring-or-focus-window" => Some(Self::BringOrFocusWindow(parts.next()?.parse().ok()?)),
            "force-kill-window" => Some(Self::ForceKillWindow(parts.next()?.parse().ok()?)),
            "session-logout" => Some(Self::SessionLogout),
            "alt-tab-open" => {
                let selected = parts.next()?.parse().ok()?;
                let count: usize = parts.next()?.parse().ok()?;
                let mut windows = Vec::with_capacity(count);
                for _ in 0..count {
                    windows.push(parts.next()?.parse().ok()?);
                }
                if parts.next().is_some() {
                    return None;
                }
                Some(Self::AltTabOpen { windows, selected })
            }
            "alt-tab-commit" => Some(Self::AltTabCommit),
            "alt-tab-cancel" => Some(Self::AltTabCancel),
            "hardware-action" => Some(Self::HardwareAction(payload(line, head))),
            "lock-request" => Some(Self::RequestLock),
            "lock-state" => Some(Self::LockState {
                locked: matches!(parts.next()?, "1" | "true" | "on"),
            }),
            "waydroid-focus" => {
                let focused = matches!(parts.next()?, "1" | "true" | "on");
                let width = parts.next()?.parse().ok()?;
                let height = parts.next()?.parse().ok()?;
                Some(Self::WaydroidFocusChanged {
                    focused,
                    width,
                    height,
                })
            }
            "waydroid-keymapper-state" => {
                let rest = line
                    .trim_start()
                    .strip_prefix("waydroid-keymapper-state")?
                    .strip_prefix(' ')?;
                let mut fields = rest.splitn(6, ' ');
                let active = matches!(fields.next()?, "1" | "true" | "on");
                let editing = matches!(fields.next()?, "1" | "true" | "on");
                let profile = decode_field(fields.next()?);
                let overlay_mode = decode_field(fields.next()?);
                let mouse_to_touch = matches!(fields.next()?, "1" | "true" | "on");
                let pen_to_touch = matches!(fields.next()?, "1" | "true" | "on");
                Some(Self::WaydroidKeymapperState {
                    active,
                    editing,
                    profile,
                    overlay_mode,
                    mouse_to_touch,
                    pen_to_touch,
                })
            }
            "toggle-keymapper-active" => Some(Self::ToggleKeymapperActive),
            "toggle-keymapper-edit" => Some(Self::ToggleKeymapperEdit),
            "sample-waydroid-pixel" => {
                let x: f64 = parts.next()?.parse().ok()?;
                let y: f64 = parts.next()?.parse().ok()?;
                if !x.is_finite() || !y.is_finite() {
                    return None;
                }
                let request_id = parts.next()?.parse().ok()?;
                Some(Self::SampleWaydroidPixel { x, y, request_id })
            }
            "waydroid-pixel-sampled" => {
                let request_id = parts.next()?.parse().ok()?;
                let r = parts.next()?.parse().ok()?;
                let g = parts.next()?.parse().ok()?;
                let b = parts.next()?.parse().ok()?;
                Some(Self::WaydroidPixelSampled {
                    request_id,
                    r,
                    g,
                    b,
                })
            }
            "gamepad-prompt" => Some(Self::GamepadPrompt),
            "gamepad-mode" => Some(Self::GamepadMode(ControlModeWire::parse(parts.next()?)?)),
            "inject-key" => {
                let keycode = parts.next()?.parse().ok()?;
                let pressed = matches!(parts.next()?, "1" | "true" | "on");
                Some(Self::InjectKey { keycode, pressed })
            }
            // The payload is one encoded token, and it may be *empty*: an
            // empty clipboard is legal, so the split must not reject it.
            "clipboard-copied" => Some(Self::ClipboardCopied(payload(line, head))),
            "set-clipboard" => Some(Self::SetClipboard(payload(line, head))),
            "set-clipboard-png" => Some(Self::SetClipboardPng(payload(line, head))),
            "focus-window" => Some(Self::FocusWindow(parts.next()?.parse().ok()?)),
            "minimize-window" => Some(Self::MinimizeWindow(parts.next()?.parse().ok()?)),
            "launch-or-focus" => Some(Self::LaunchOrFocus(decode_field(parts.next()?))),
            "launch" => Some(Self::Launch(decode_field(parts.next()?))),
            "launch-pending" => {
                let mut fields = line.splitn(6, ' ');
                let _ = fields.next()?;
                let token = fields.next()?.parse().ok()?;
                let workspace = fields.next()?.parse().ok()?;
                let app_id = decode_field(fields.next()?);
                let name = decode_field(fields.next().unwrap_or_default());
                let icon = decode_field(fields.next().unwrap_or_default());
                Some(Self::LaunchPending {
                    token,
                    app_id,
                    name,
                    icon,
                    workspace,
                })
            }
            "launch-mapped" => Some(Self::LaunchMapped {
                token: parts.next()?.parse().ok()?,
                x: parts.next()?.parse().ok()?,
                y: parts.next()?.parse().ok()?,
                w: parts.next()?.parse().ok()?,
                h: parts.next()?.parse().ok()?,
            }),
            "launch-cancelled" => Some(Self::LaunchCancelled {
                token: parts.next()?.parse().ok()?,
            }),
            _ => None,
        }
    }
}

/// Encodes an [`InputConfigRecord`] as the shared tail of the two commands that
/// carry one.
///
/// Fields are space-separated; the three strings are percent-encoded so an
/// empty layouts list or a variant list of empty entries still round-trips.
fn encode_input_config(record: &InputConfigRecord) -> String {
    format!(
        "{} {} {} {} {} {} {} {} {} {} {} {}",
        encode_field(&record.layouts),
        encode_field(&record.variants),
        record.active_layout,
        encode_field(&record.compose_key),
        record.repeat_delay,
        record.repeat_rate,
        sanitize_speed(record.pointer_speed),
        sanitize_speed(record.touchpad_speed),
        u8::from(record.natural_scroll),
        u8::from(record.tap_to_click),
        u8::from(record.tablet_left_handed),
        u8::from(record.alt_drag),
    )
}

/// Clamps an acceleration speed into the accepted range.
///
/// A non-finite value would print as `NaN`/`inf`, which no parser accepts, and
/// the range is what libinput takes anyway.
fn sanitize_speed(speed: f64) -> f64 {
    if speed.is_finite() {
        speed.clamp(-1.0, 1.0)
    } else {
        0.0
    }
}

/// Inverse of [`encode_input_config`].
///
/// Split by the fixed field count instead of whitespace tokens: an empty
/// layouts or variants field is legal and must not shift the remaining fields.
fn decode_input_config(line: &str, head: &str) -> Option<InputConfigRecord> {
    let mut fields = line.strip_prefix(head)?.strip_prefix(' ')?.splitn(12, ' ');
    let layouts = decode_field(fields.next()?);
    let variants = decode_field(fields.next()?);
    let active_layout = fields.next()?.parse().ok()?;
    let compose_key = decode_field(fields.next()?);
    let repeat_delay = fields.next()?.parse().ok()?;
    let repeat_rate = fields.next()?.parse().ok()?;
    let pointer_speed = fields.next()?.parse().ok()?;
    let touchpad_speed = fields.next()?.parse().ok()?;
    let natural_scroll = matches!(fields.next()?, "1" | "true" | "on");
    let tap_to_click = matches!(fields.next()?, "1" | "true" | "on");
    let tablet_left_handed = matches!(fields.next().unwrap_or("0"), "1" | "true" | "on");
    let alt_drag = matches!(fields.next().unwrap_or("0"), "1" | "true" | "on");
    Some(InputConfigRecord {
        layouts,
        variants,
        active_layout,
        compose_key,
        repeat_delay,
        repeat_rate,
        pointer_speed,
        touchpad_speed,
        natural_scroll,
        tap_to_click,
        tablet_left_handed,
        alt_drag,
    })
}

/// Decodes the single encoded token that follows `head` in `line`.
///
/// Unlike `split_whitespace().next()`, this accepts an empty payload, and it
/// keeps trailing spaces: they are part of the copied text.
fn payload(line: &str, head: &str) -> String {
    let rest = line
        .strip_prefix(head)
        .and_then(|rest| rest.strip_prefix(' '))
        .unwrap_or_default();
    decode_field(rest)
}

/// Percent-encodes everything outside a small safe alphabet.
///
/// Titles and app IDs contain spaces, and a newline would split the protocol
/// frame, so both are encoded before they reach the wire.
#[must_use]
pub fn encode_field(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~' | b':' | b'/') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Inverse of [`encode_field`].
#[must_use]
pub fn decode_field(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hex = &text[index + 1..index + 3];
            if let Ok(byte) = u8::from_str_radix(hex, 16) {
                out.push(byte);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Whether two application identities refer to the same app.
///
/// `xdg_toplevel.app_id` and a desktop id disagree in punctuation and case in
/// practice (`tupai-showcase` versus `io.delima.TupaiShowcase`), so both
/// sides of the protocol use this one rule: equal after stripping
/// non-alphanumerics and lowercasing, or equal final dotted segments.
#[must_use]
pub fn app_ids_match(left: &str, right: &str) -> bool {
    if normalize_id(left) == normalize_id(right) {
        return true;
    }
    last_segment(left) == last_segment(right)
}

/// Lowercased alphanumerics only.
fn normalize_id(value: &str) -> String {
    value
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .map(|ch| ch.to_ascii_lowercase())
        .collect()
}

/// Normalized last dotted segment of an id.
fn last_segment(value: &str) -> String {
    normalize_id(value.rsplit('.').next().unwrap_or(value))
}

/// Default socket path for a given uid.
///
/// Prefers an absolute, non-empty `$XDG_RUNTIME_DIR` when set; otherwise falls
/// back to `/run/user/<uid>`, matching the other runtime-path helpers.
#[must_use]
pub fn default_socket_path() -> PathBuf {
    if let Some(runtime_dir) = std::env::var_os("XDG_RUNTIME_DIR")
        && !runtime_dir.is_empty()
    {
        let directory = PathBuf::from(runtime_dir);
        if directory.is_absolute() {
            return directory.join("delima-shell.sock");
        }
    }
    let uid = uid();
    PathBuf::from(format!("/run/user/{uid}/delima-shell.sock"))
}

/// Numeric uid, falling back to 0 when unavailable.
fn uid() -> u32 {
    // `uid` is not exposed without libc; read it from the environment-safe
    // source `/proc/self/status`.
    let Ok(status) = std::fs::read_to_string("/proc/self/status") else {
        return 0;
    };
    status
        .lines()
        .find_map(|line| line.strip_prefix("Uid:"))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|value| value.parse().ok())
        .unwrap_or(0)
}

/// Server side: accepts shell connections.
pub struct Server {
    listener: UnixListener,
    path: PathBuf,
}

impl Server {
    /// Binds the socket, replacing a stale one from a previous run.
    ///
    /// A second compositor must never unlink a live session's listener. Bind
    /// first, and only reclaim the path when it is a socket no listener owns.
    pub fn bind(path: &Path) -> std::io::Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let listener = match UnixListener::bind(path) {
            Ok(listener) => listener,
            Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => {
                match UnixStream::connect(path) {
                    // A live listener owns the path.
                    Ok(_probe) => return Err(error),
                    Err(probe) if probe.kind() == std::io::ErrorKind::ConnectionRefused => {
                        let is_socket = std::fs::symlink_metadata(path)
                            .is_ok_and(|meta| meta.file_type().is_socket());
                        if !is_socket {
                            return Err(error);
                        }
                        std::fs::remove_file(path)?;
                        UnixListener::bind(path)?
                    }
                    Err(_) => return Err(error),
                }
            }
            Err(error) => return Err(error),
        };
        listener.set_nonblocking(true)?;
        Ok(Self {
            listener,
            path: path.to_path_buf(),
        })
    }

    /// Path of the bound socket.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Duplicates the listener fd so it can be registered with an event loop.
    ///
    /// Without this the compositor only notices a shell connection while it is
    /// already awake, so an idle desktop would never accept one.
    pub fn try_clone_fd(&self) -> std::io::Result<std::os::fd::OwnedFd> {
        use std::os::fd::AsFd;
        self.listener.as_fd().try_clone_to_owned()
    }

    /// Accepts pending connections without blocking.
    pub fn accept(&self) -> Vec<Client> {
        let mut clients = Vec::new();
        loop {
            match self.listener.accept() {
                Ok((stream, _)) => {
                    let _ = stream.set_nonblocking(true);
                    clients.push(Client::new(stream));
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }
        clients
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// One connected peer.
pub struct Client {
    stream: UnixStream,
    pending_rx: Vec<u8>,
    /// Bytes accepted by [`Self::send`] that the socket has not taken yet.
    ///
    /// The socket is non-blocking, so a full send buffer can swallow only part
    /// of a line. Writing the remainder later (instead of dropping it) is what
    /// keeps the newline-delimited protocol framed: a truncated line would
    /// splice the next command onto it and both would be lost.
    pending_tx: Vec<u8>,
    disconnected: bool,
}

impl Client {
    /// Wraps an accepted stream.
    fn new(stream: UnixStream) -> Self {
        Self {
            stream,
            pending_rx: Vec::new(),
            pending_tx: Vec::new(),
            disconnected: false,
        }
    }

    /// True once the peer closed its end or the pipe broke.
    #[must_use]
    pub fn is_disconnected(&self) -> bool {
        self.disconnected
    }

    /// Raw descriptor of this client's socket, for event-loop bookkeeping.
    #[must_use]
    pub fn raw_fd(&self) -> std::os::fd::RawFd {
        use std::os::fd::AsRawFd;
        self.stream.as_raw_fd()
    }

    /// Duplicates the client socket so it can be registered with an event
    /// loop, so an already-connected peer's command wakes the compositor
    /// instead of waiting for the next input event.
    pub fn try_clone_fd(&self) -> std::io::Result<std::os::fd::OwnedFd> {
        use std::os::fd::AsFd;
        self.stream.as_fd().try_clone_to_owned()
    }

    /// Reads whatever complete lines are available without dropping partial frames.
    pub fn poll(&mut self) -> Vec<Command> {
        // A full send buffer is drained here too: both sides poll regularly, so
        // a queued tail goes out on the next tick instead of waiting for
        // another command to be sent.
        self.flush_pending();
        let mut buf = [0_u8; 4096];
        loop {
            match self.stream.read(&mut buf) {
                Ok(0) => {
                    self.disconnected = true;
                    break;
                }
                Ok(n) => self.pending_rx.extend_from_slice(&buf[..n]),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(_) => {
                    self.disconnected = true;
                    break;
                }
            }
        }
        let mut commands = Vec::new();
        while let Some(pos) = self.pending_rx.iter().position(|&b| b == b'\n') {
            let line = String::from_utf8_lossy(&self.pending_rx[..pos]).into_owned();
            self.pending_rx.drain(..=pos);
            if let Some(command) = Command::parse(&line) {
                commands.push(command);
            }
        }
        commands
    }

    /// Sends one command without blocking on a full socket buffer.
    ///
    /// Anything the socket cannot take now stays queued and goes out on the
    /// next call, so a slow peer never truncates a line.
    pub fn send(&mut self, command: &Command) {
        if self.disconnected {
            return;
        }
        let mut line = command.encode();
        line.push('\n');
        self.pending_tx.extend_from_slice(line.as_bytes());
        self.flush_pending();
    }

    /// Pushes queued bytes at the socket, stopping at the first `WouldBlock`.
    fn flush_pending(&mut self) {
        while !self.pending_tx.is_empty() {
            match self.stream.write(&self.pending_tx) {
                Ok(0) => {
                    // The peer closed its read end; nothing more can be sent.
                    self.pending_tx.clear();
                    self.disconnected = true;
                    return;
                }
                Ok(n) => {
                    self.pending_tx.drain(..n);
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return,
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset
                    ) =>
                {
                    self.pending_tx.clear();
                    self.disconnected = true;
                    return;
                }
                Err(_) => {
                    self.pending_tx.clear();
                    return;
                }
            }
        }
        let _ = self.stream.flush();
    }

    /// True while a partially written command is still queued.
    #[must_use]
    pub fn has_pending_output(&self) -> bool {
        !self.pending_tx.is_empty()
    }
}

/// Client side used by the shell.
pub struct Connection {
    client: Client,
}

impl Connection {
    /// Connects to the compositor's socket.
    pub fn connect(path: &Path) -> std::io::Result<Self> {
        let stream = UnixStream::connect(path)?;
        stream.set_nonblocking(true)?;
        Ok(Self {
            client: Client::new(stream),
        })
    }

    /// Reads pending commands from the compositor.
    pub fn poll(&mut self) -> Vec<Command> {
        self.client.poll()
    }

    /// True once the compositor closed the IPC socket.
    #[must_use]
    pub fn is_disconnected(&self) -> bool {
        self.client.is_disconnected()
    }

    /// Sends a command to the compositor.
    pub fn send(&mut self, command: &Command) {
        self.client.send(command);
    }

    /// Duplicates the underlying socket descriptor for event-driven loop integration.
    pub fn try_clone_fd(&self) -> std::io::Result<std::os::fd::OwnedFd> {
        use std::os::fd::AsFd;
        self.client.stream.as_fd().try_clone_to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::io::Read;

    fn test_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "delima-ipc-socket-test-{}-{label}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    #[test]
    fn second_bind_keeps_live_listener_and_accepts_afterwards() {
        let dir = test_dir("live");
        let path = dir.join("delima-shell.sock");
        let server = Server::bind(&path).expect("first bind");

        let error = Server::bind(&path).err().expect("second bind must fail");
        assert_eq!(error.kind(), std::io::ErrorKind::AddrInUse);
        assert!(
            std::fs::symlink_metadata(&path)
                .expect("socket still linked")
                .file_type()
                .is_socket(),
            "failed second bind must not unlink the live socket"
        );

        // The failed bind probes the live listener with one connection.
        let probe = server.accept();
        assert_eq!(probe.len(), 1, "failed bind probes the live listener");
        drop(probe);

        let _connection = Connection::connect(&path).expect("connect after failed bind");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let mut accepted = Vec::new();
        while accepted.is_empty() && std::time::Instant::now() < deadline {
            accepted.extend(server.accept());
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(
            accepted.len(),
            1,
            "first listener still accepts connections"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bind_replaces_stale_socket() {
        let dir = test_dir("stale");
        let path = dir.join("delima-shell.sock");
        {
            let stale = UnixListener::bind(&path).expect("bind stale socket");
            drop(stale);
        }
        assert!(
            std::fs::symlink_metadata(&path)
                .expect("stale socket exists")
                .file_type()
                .is_socket()
        );

        let _server = Server::bind(&path).expect("replace stale socket");
        let _connection = Connection::connect(&path).expect("connect to replacement");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bind_does_not_remove_regular_file() {
        let dir = test_dir("regular");
        let path = dir.join("delima-shell.sock");
        std::fs::write(&path, b"keep").expect("write regular file");

        assert!(
            Server::bind(&path).is_err(),
            "bind over regular file must fail"
        );
        assert_eq!(
            std::fs::read(&path).expect("regular file preserved"),
            b"keep"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bind_does_not_remove_directory() {
        let dir = test_dir("directory");
        let path = dir.join("delima-shell.sock");
        std::fs::create_dir(&path).expect("create directory at path");

        assert!(
            Server::bind(&path).is_err(),
            "bind over directory must fail"
        );
        assert!(
            std::fs::symlink_metadata(&path)
                .expect("directory preserved")
                .file_type()
                .is_dir()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    const ENV_CHILD: &str = "DELIMA_IPC_SOCKET_ENV_CHILD";

    #[test]
    fn default_socket_path_honours_xdg_runtime_dir() {
        if let Some(expected) = std::env::var_os(ENV_CHILD) {
            assert_eq!(
                default_socket_path(),
                PathBuf::from(expected),
                "XDG_RUNTIME_DIR={:?}",
                std::env::var_os("XDG_RUNTIME_DIR")
            );
            return;
        }

        let dir = test_dir("xdg");
        let runtime_dir = dir.clone();
        assert!(runtime_dir.is_absolute(), "temp path must be absolute");
        let fallback = PathBuf::from(format!("/run/user/{}/delima-shell.sock", uid()));
        let cases: [(&str, Option<OsString>, PathBuf); 4] = [
            (
                "absolute XDG_RUNTIME_DIR",
                Some(runtime_dir.clone().into_os_string()),
                runtime_dir.join("delima-shell.sock"),
            ),
            ("unset XDG_RUNTIME_DIR", None, fallback.clone()),
            (
                "relative XDG_RUNTIME_DIR",
                Some(OsString::from("relative/runtime")),
                fallback.clone(),
            ),
            ("empty XDG_RUNTIME_DIR", Some(OsString::from("")), fallback),
        ];

        let exe = std::env::current_exe().expect("current test binary");
        for (label, xdg_runtime_dir, expected) in cases {
            let mut command = std::process::Command::new(&exe);
            command
                .args([
                    "--exact",
                    "tests::default_socket_path_honours_xdg_runtime_dir",
                    "--nocapture",
                ])
                .env(ENV_CHILD, &expected)
                .env_remove("XDG_RUNTIME_DIR");
            if let Some(value) = xdg_runtime_dir {
                command.env("XDG_RUNTIME_DIR", value);
            }
            let output = command.output().expect("run env test in child");
            assert!(
                output.status.success(),
                "{label} failed:\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn server_client_broadcast_reaches_a_connection() {
        let path = std::env::temp_dir().join(format!(
            "delima-ipc-test-{}-{:?}.sock",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        let server = Server::bind(&path).expect("bind");
        let mut connection = Connection::connect(&path).expect("connect");
        let mut clients = Vec::new();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while clients.is_empty() && std::time::Instant::now() < deadline {
            clients.extend(server.accept());
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(clients.len(), 1, "server accepts the connection");
        let mut client = clients.remove(0);
        client.send(&Command::HardwareAction("test-ping".into()));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            if connection
                .poll()
                .into_iter()
                .any(|command| matches!(command, Command::HardwareAction(action) if action == "test-ping"))
            {
                let _ = std::fs::remove_file(&path);
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        panic!("connection did not receive the broadcast");
    }

    fn monitor_record() -> MonitorRecord {
        MonitorRecord {
            connector: "DP-1".into(),
            make_model: "DELIMA X24".into(),
            enabled: true,
            width: 2560,
            height: 1440,
            refresh_mhz: 143_981,
            scale_milli: 1250,
            x: 1920,
            y: 0,
            physical_mm: (597, 336),
            modes: vec![
                MonitorMode {
                    width: 2560,
                    height: 1440,
                    refresh_mhz: 143_981,
                    preferred: true,
                },
                MonitorMode {
                    width: 1920,
                    height: 1080,
                    refresh_mhz: 60_000,
                    preferred: false,
                },
            ],
        }
    }

    fn input_record() -> InputConfigRecord {
        InputConfigRecord {
            layouts: "us,de".into(),
            variants: ",nodeadkeys".into(),
            active_layout: 1,
            compose_key: "ralt".into(),
            repeat_delay: 200,
            repeat_rate: 25,
            pointer_speed: 0.35,
            touchpad_speed: -0.75,
            natural_scroll: true,
            tap_to_click: false,
            tablet_left_handed: true,
            alt_drag: true,
        }
    }

    fn caps_record() -> HardwareCapsRecord {
        HardwareCapsRecord {
            backend: "drm".into(),
            gpu_node: "/dev/dri/card1".into(),
            render_node: "/dev/dri/renderD128".into(),
            atomic: true,
            hardware_cursor: true,
            direct_scanout: true,
            dmabuf: true,
            overlay_planes: 2,
            cursor_planes: 1,
            modifiers: 12,
        }
    }

    fn record() -> WindowRecord {
        WindowRecord {
            id: 7,
            workspace: 2,
            focused: true,
            minimized: false,
            visible: true,
            geometry: WindowGeometry {
                x: 125,
                y: 90,
                width: 500,
                height: 640,
            },
            app_id: "io.delima.TupaiShowcase".into(),
            title: "Tupai Showcase — 100% done".into(),
            parent_id: None,
            skip_taskbar: false,
        }
    }

    #[test]
    fn every_command_round_trips() {
        let cases = vec![
            Command::ToggleDrawer,
            Command::OpenDrawer,
            Command::CloseDrawer,
            Command::Workspace(3),
            Command::SwitchWorkspace(5),
            Command::BringOrFocusWindow(42),
            Command::RequestState,
            Command::State { workspace: 2 },
            Command::WindowsBegin,
            Command::Window(record()),
            Command::WindowsEnd { count: 1 },
            Command::RequestWindows,
            Command::RequestThumbnails,
            Command::WindowThumbnail {
                id: 7,
                generation: 3,
                width: 360,
                height: 202,
                path: PathBuf::from("/run/user/1000/delima-thumbs-42/win-7.rgba"),
            },
            Command::ThumbnailRemoved(7),
            Command::RequestScreenshot { region: false },
            Command::RequestScreenshot { region: true },
            Command::ScreenshotCaptured {
                width: 1920,
                height: 1080,
                path: PathBuf::from("/run/user/1000/delima-shots-42/shot-1.rgba"),
                region: true,
            },
            Command::FocusWindow(7),
            Command::MinimizeWindow(7),
            Command::LaunchOrFocus("io.delima.TupaiShowcase".into()),
            Command::Launch("firefox".into()),
            Command::LaunchPending {
                token: 42,
                app_id: "org.gnome.Nautilus".into(),
                name: "Files".into(),
                icon: "/run/user/1000/delima-launch-icon-1-42.rgba".into(),
                workspace: 2,
            },
            Command::LaunchPending {
                token: 43,
                app_id: "firefox".into(),
                name: String::new(),
                icon: String::new(),
                workspace: 1,
            },
            Command::LaunchMapped {
                token: 42,
                x: 120,
                y: 90,
                w: 800,
                h: 520,
            },
            Command::LaunchCancelled { token: 42 },
            Command::AddWorkspace,
            Command::RemoveWorkspace(4),
            Command::WorkspaceCount(6),
            Command::PanWorkspace(180),
            Command::PanWorkspace(-240),
            Command::PanWorkspace(0),
            Command::CameraPos {
                pos_permille: 2500,
                active: 3,
                count: 4,
            },
            Command::SetCameraPos(2500),
            Command::SetCameraPos(0),
            Command::RequestMonitors,
            Command::MonitorsBegin,
            Command::Monitor(monitor_record()),
            Command::MonitorsEnd { count: 1 },
            Command::HardwareCaps(caps_record()),
            Command::ApplyMonitor {
                name: "HDMI-A-1".into(),
                enabled: true,
                width: 1920,
                height: 1080,
                refresh_mhz: 60_000,
                scale_milli: 1500,
                x: 0,
                y: 0,
            },
            Command::CloseQuick,
            Command::CloseSidePanel,
            Command::SetFullscreen(true),
            Command::SetFullscreen(false),
            Command::LayerState {
                overlay: true,
                tray: false,
                sidepanel: true,
            },
            Command::ClipboardCopied("hello".into()),
            Command::SetClipboard("hello".into()),
            Command::SetClipboardPng("/tmp/a b.png".into()),
            Command::ToggleClipboard,
            Command::RequestInputConfig,
            Command::InputConfig(input_record()),
            Command::ApplyInputConfig(input_record()),
            Command::KeyboardLayout {
                active: 1,
                count: 2,
                code: "de".into(),
                name: "German".into(),
            },
            Command::SwitchKeyboardLayout,
            Command::ToggleWorkspaceOverview,
            Command::CloseWorkspaceOverview,
            Command::IslandEdgeHover(true),
            Command::IslandEdgeHover(false),
            Command::FullscreenEdgeLockChanged { locked: true },
            Command::FullscreenEdgeLockChanged { locked: false },
            Command::ToggleFullscreenEdgeLock,
            Command::X11Display(0),
            Command::MoveWindowToWorkspace {
                id: 7,
                workspace: 3,
            },
            Command::ForceKillWindow(7),
            Command::SessionLogout,
            Command::AltTabOpen {
                windows: vec![7, 9, 3],
                selected: 1,
            },
            Command::AltTabOpen {
                windows: Vec::new(),
                selected: 0,
            },
            Command::AltTabCommit,
            Command::AltTabCancel,
            Command::HardwareAction("volume-up".into()),
            Command::HardwareAction("screenshot".into()),
            Command::RequestLock,
            Command::LockState { locked: true },
            Command::LockState { locked: false },
            Command::WaydroidFocusChanged {
                focused: true,
                width: 1280,
                height: 720,
            },
            Command::WaydroidFocusChanged {
                focused: false,
                width: 0,
                height: 0,
            },
            Command::WaydroidKeymapperState {
                active: true,
                editing: false,
                profile: "Main Profile".into(),
                overlay_mode: "full_buttons".into(),
                mouse_to_touch: true,
                pen_to_touch: false,
            },
            Command::WaydroidKeymapperState {
                active: false,
                editing: true,
                profile: String::new(),
                overlay_mode: String::new(),
                mouse_to_touch: false,
                pen_to_touch: true,
            },
            Command::ToggleKeymapperActive,
            Command::ToggleKeymapperEdit,
            Command::SampleWaydroidPixel {
                x: 0.25,
                y: 0.75,
                request_id: 42,
            },
            Command::WaydroidPixelSampled {
                request_id: 42,
                r: 10,
                g: 20,
                b: 30,
            },
            Command::GamepadPrompt,
            Command::GamepadMode(ControlModeWire::Normal),
            Command::GamepadMode(ControlModeWire::Armed),
            Command::GamepadMode(ControlModeWire::Control),
            Command::InjectKey {
                keycode: 30,
                pressed: true,
            },
            Command::InjectKey {
                keycode: 30,
                pressed: false,
            },
        ];
        for command in cases {
            assert_eq!(Command::parse(&command.encode()), Some(command));
        }
    }

    #[test]
    fn gamepad_commands_use_expected_wire_names() {
        assert_eq!(Command::GamepadPrompt.encode(), "gamepad-prompt");
        assert_eq!(
            Command::GamepadMode(ControlModeWire::Normal).encode(),
            "gamepad-mode normal"
        );
        assert_eq!(
            Command::GamepadMode(ControlModeWire::Armed).encode(),
            "gamepad-mode armed"
        );
        assert_eq!(
            Command::GamepadMode(ControlModeWire::Control).encode(),
            "gamepad-mode control"
        );
        assert_eq!(
            Command::InjectKey {
                keycode: 30,
                pressed: true,
            }
            .encode(),
            "inject-key 30 1"
        );
        assert_eq!(
            Command::InjectKey {
                keycode: 30,
                pressed: false,
            }
            .encode(),
            "inject-key 30 0"
        );
        assert_eq!(Command::parse("gamepad-mode unknown"), None);
        assert_eq!(Command::parse("gamepad-mode"), None);
        assert_eq!(Command::parse("gamepad-unknown"), None);
    }

    #[test]
    fn empty_screenshot_path_round_trips() {
        let command = Command::ScreenshotCaptured {
            width: 0,
            height: 0,
            path: PathBuf::new(),
            region: false,
        };
        assert_eq!(Command::parse(&command.encode()), Some(command));
    }

    #[test]
    fn screenshot_paths_survive_spaces_and_framing() {
        let command = Command::ScreenshotCaptured {
            width: 4,
            height: 2,
            path: PathBuf::from("/run/user/1000/delima shots/shot 1.rgba"),
            region: false,
        };
        let encoded = command.encode();
        assert!(!encoded.contains('\n'));
        assert_eq!(Command::parse(&encoded), Some(command));
        assert_eq!(Command::parse("screenshot? "), None);
    }

    #[test]
    fn thumbnail_paths_survive_spaces_and_do_not_break_framing() {
        let command = Command::WindowThumbnail {
            id: 12,
            generation: 9,
            width: 320,
            height: 180,
            path: PathBuf::from("/run/user/1000/delima thumbs/win 12.rgba"),
        };
        let encoded = command.encode();
        assert!(!encoded.contains('\n'));
        // The path is one encoded token: its own spaces must not split it.
        let path_token = encoded.rsplit(' ').next().unwrap_or_default();
        assert!(!path_token.contains(' '));
        assert!(path_token.contains("%20"));
        assert_eq!(Command::parse(&encoded), Some(command));
        // A thumbnail frame followed by another command stays two frames.
        let mut stream = encoded;
        stream.push('\n');
        stream.push_str(&Command::RequestThumbnails.encode());
        stream.push('\n');
        let parsed: Vec<Command> = stream.lines().filter_map(Command::parse).collect();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[1], Command::RequestThumbnails);
    }

    #[test]
    fn clipboard_text_survives_multiline_and_special_characters() {
        // Everything the wire format could misread: newlines (the frame
        // delimiter), carriage returns, tabs, NUL, '%' escapes, spaces at both
        // ends, and multi-byte UTF-8.
        for text in [
            "single line",
            "two\nlines",
            "three\nlines\nwith trailing\n",
            "crlf\r\nendings\r\n",
            "\ttabbed\ttext\t",
            "  padded  ",
            "100% done",
            "already%20escaped",
            "%00 not a null",
            "ünïcødé ✓ 日本語 🍒",
            "a\n\n\nb",
            "mixed\n\ttabs and\r\nnewlines ünï",
            "",
        ] {
            for command in [
                Command::ClipboardCopied(text.to_string()),
                Command::SetClipboard(text.to_string()),
            ] {
                let encoded = command.encode();
                assert!(
                    !encoded.contains('\n'),
                    "a newline would split the frame: {encoded:?}"
                );
                assert_eq!(Command::parse(&encoded), Some(command.clone()));
            }
        }
    }

    #[test]
    fn clipboard_frames_do_not_bleed_into_the_next_command() {
        let mut stream = Command::ClipboardCopied("line one\nline two".into()).encode();
        stream.push('\n');
        stream.push_str(&Command::State { workspace: 2 }.encode());
        stream.push('\n');
        let parsed: Vec<Command> = stream.lines().filter_map(Command::parse).collect();
        assert_eq!(
            parsed,
            vec![
                Command::ClipboardCopied("line one\nline two".into()),
                Command::State { workspace: 2 },
            ]
        );
    }

    #[test]
    fn monitor_records_survive_empty_and_unicode_fields() {
        let mut record = monitor_record();
        record.connector = "eDP-1".into();
        record.make_model = "  Delima  Über  ".into();
        record.modes = Vec::new();
        let encoded = Command::Monitor(record.clone()).encode();
        assert!(!encoded.contains('\n'));
        assert_eq!(Command::parse(&encoded), Some(Command::Monitor(record)));

        // A make/model that contains spaces is one encoded token.
        let mut record = monitor_record();
        record.make_model = String::new();
        let encoded = Command::Monitor(record.clone()).encode();
        assert_eq!(Command::parse(&encoded), Some(Command::Monitor(record)));
    }

    #[test]
    fn monitor_mode_count_must_match_the_tail() {
        let line =
            "monitor DP-1 DELIMA%20X24 1 2560 1440 143981 1250 1920 0 597 336 1 2560:1440:143981:1";
        let Some(Command::Monitor(record)) = Command::parse(line) else {
            panic!("a well-formed monitor line must parse");
        };
        assert_eq!(record.modes.len(), 1);
        // A corrupted count must reject the whole record instead of silently
        // reporting a partial mode list.
        let corrupted = line.replace(" 336 1 ", " 336 2 ");
        assert_eq!(Command::parse(&corrupted), None);
    }

    #[test]
    fn window_records_survive_spaces_and_unicode() {
        let mut record = record();
        record.title = "  spaced  ·  ünïcode  ".into();
        record.app_id = String::new();
        let encoded = Command::Window(record.clone()).encode();
        assert!(!encoded.contains('\n'));
        assert_eq!(Command::parse(&encoded), Some(Command::Window(record)));
    }

    #[test]
    fn empty_fields_round_trip() {
        let record = WindowRecord {
            id: 1,
            workspace: 1,
            focused: false,
            minimized: true,
            visible: false,
            geometry: WindowGeometry::default(),
            app_id: String::new(),
            title: String::new(),
            parent_id: Some(3),
            skip_taskbar: false,
        };
        assert_eq!(
            Command::parse(&Command::Window(record.clone()).encode()),
            Some(Command::Window(record))
        );
    }

    #[test]
    fn window_records_without_a_parent_still_parse() {
        // Wire compatibility with a compositor/shell from before the parent
        // field: a twelve-field line decodes with `parent_id = None`.
        let line = "window 7 2 1 0 1 125 90 500 640 app title";
        let Some(Command::Window(record)) = Command::parse(line) else {
            panic!("legacy window line must parse");
        };
        assert_eq!(record.parent_id, None);
        assert!(!record.skip_taskbar);
        assert_eq!(record.title, "title");

        // A line from before skip_taskbar, but with a parent, also parses.
        let line = "window 7 2 1 0 1 125 90 500 640 app title 3";
        let Some(Command::Window(record)) = Command::parse(line) else {
            panic!("legacy parent window line must parse");
        };
        assert_eq!(record.parent_id, Some(3));
        assert!(!record.skip_taskbar);
    }

    #[test]
    fn window_record_skip_taskbar_round_trips() {
        for skip_taskbar in [false, true] {
            let mut record = record();
            record.skip_taskbar = skip_taskbar;
            let encoded = Command::Window(record.clone()).encode();
            assert_eq!(
                Command::parse(&encoded),
                Some(Command::Window(record)),
                "skip_taskbar={skip_taskbar} must survive the wire"
            );
        }
    }

    #[test]
    fn window_geometry_round_trips_and_scales() {
        let geometry = WindowGeometry {
            x: 250,
            y: 125,
            width: 500,
            height: 750,
        };
        let mut record = record();
        record.geometry = geometry;
        assert_eq!(
            Command::parse(&Command::Window(record.clone()).encode()),
            Some(Command::Window(record))
        );
        // Permille scales exactly into the miniature canvas.
        assert_eq!(geometry.scaled(400, 200), (100, 25, 200, 150));
        // Degenerate canvases never divide by zero.
        assert_eq!(geometry.scaled(0, 0), (0, 0, 0, 0));
    }

    #[test]
    fn window_geometry_normalizes_workspace_local_bounds() {
        // A window filling the right half of a 1920x1080 workspace.
        let geometry = WindowGeometry::from_rect(960.0, 0.0, 960.0, 1080.0, 1920.0, 1080.0);
        assert_eq!(
            geometry,
            WindowGeometry {
                x: 500,
                y: 0,
                width: 500,
                height: 1000,
            }
        );
        // A window overhanging the workspace clamps instead of going negative
        // or past the canvas.
        let overhang = WindowGeometry::from_rect(-40.0, -10.0, 4000.0, 2000.0, 1920.0, 1080.0);
        assert_eq!(
            overhang,
            WindowGeometry {
                x: 0,
                y: 0,
                width: 1000,
                height: 1000,
            }
        );
        // An unknown area yields the neutral zero rectangle.
        assert_eq!(
            WindowGeometry::from_rect(10.0, 10.0, 10.0, 10.0, 0.0, 0.0),
            WindowGeometry::default()
        );
        // Continuous normalization preserves cross-workspace overhang.
        assert_eq!(
            WindowGeometry::from_continuous_rect(-250.0, 100.0, 1000.0, 500.0, 1000.0, 1000.0),
            WindowGeometry {
                x: -250,
                y: 100,
                width: 1000,
                height: 500,
            }
        );
    }

    #[test]
    fn input_config_records_survive_empty_fields_and_extreme_speeds() {
        // The default file has one layout and no variants: both strings are
        // legal as empty tokens and must not shift the numeric fields.
        let mut record = input_record();
        record.layouts = "us".into();
        record.variants = String::new();
        record.active_layout = 0;
        record.compose_key = "none".into();
        record.pointer_speed = 0.0;
        record.touchpad_speed = 0.0;
        assert_eq!(
            Command::parse(&Command::InputConfig(record.clone()).encode()),
            Some(Command::InputConfig(record.clone()))
        );
        assert_eq!(
            Command::parse(&Command::ApplyInputConfig(record.clone()).encode()),
            Some(Command::ApplyInputConfig(record))
        );

        // Speeds outside the accepted range are clamped, and a non-finite one
        // falls back to neutral instead of printing `NaN`.
        let mut extreme = input_record();
        extreme.pointer_speed = 9.0;
        extreme.touchpad_speed = f64::NAN;
        let Some(Command::InputConfig(parsed)) =
            Command::parse(&Command::InputConfig(extreme.clone()).encode())
        else {
            panic!("a clamped record must still parse");
        };
        assert_eq!(parsed.pointer_speed, 1.0);
        assert_eq!(parsed.touchpad_speed, 0.0);

        // Empty layout lists stay empty rather than becoming `None`.
        let mut empty = input_record();
        empty.layouts = String::new();
        empty.variants = String::new();
        assert_eq!(
            Command::parse(&Command::InputConfig(empty.clone()).encode()),
            Some(Command::InputConfig(empty))
        );
    }

    #[test]
    fn keyboard_layout_tolerates_empty_names() {
        for (code, name) in [("us", "English (US)"), ("", ""), ("de", "  spaced  ")] {
            let command = Command::KeyboardLayout {
                active: 0,
                count: 1,
                code: code.into(),
                name: name.into(),
            };
            assert_eq!(Command::parse(&command.encode()), Some(command));
        }
    }

    #[test]
    fn field_encoding_is_reversible() {
        for text in [
            "",
            "plain",
            "with space",
            "tab\there",
            "line\nbreak",
            "100%",
            "üñïcødé",
            "%41",
        ] {
            assert_eq!(decode_field(&encode_field(text)), text);
        }
        // A literal '%' is escaped so it can never be mistaken for an escape.
        assert_eq!(encode_field("100%"), "100%25");
    }

    #[test]
    fn app_ids_match_across_punctuation_and_case() {
        assert!(app_ids_match("tupai-showcase", "io.delima.TupaiShowcase"));
        assert!(app_ids_match("org.gnome.Nautilus", "org.gnome.Nautilus"));
        assert!(app_ids_match("foot", "foot"));
        assert!(!app_ids_match("firefox", "foot"));
        assert!(!app_ids_match("", "foot"));
    }

    #[test]
    fn parses_boolean_spellings() {
        assert_eq!(
            Command::parse("fullscreen on"),
            Some(Command::SetFullscreen(true))
        );
        assert_eq!(
            Command::parse("fullscreen 0"),
            Some(Command::SetFullscreen(false))
        );
        assert_eq!(Command::parse("fullscreen"), None);
    }

    #[test]
    fn rejects_malformed_lines() {
        assert_eq!(Command::parse(""), None);
        assert_eq!(Command::parse("   "), None);
        assert_eq!(Command::parse("nonsense"), None);
        assert_eq!(Command::parse("workspace"), None);
        assert_eq!(Command::parse("workspace abc"), None);
        assert_eq!(Command::parse("workspace-pan"), None);
        assert_eq!(Command::parse("workspace-pan abc"), None);
        assert_eq!(Command::parse("window 1 2 0"), None);
        assert_eq!(Command::parse("focus-window"), None);
    }

    #[test]
    fn tolerates_surrounding_whitespace() {
        assert_eq!(
            Command::parse("  workspace 4 \n"),
            Some(Command::Workspace(4))
        );
    }

    #[test]
    fn partial_writes_keep_the_protocol_framed() {
        // A socket that accepts only a few bytes per call stands in for a peer
        // whose receive buffer is nearly full. Dropping the tail would splice
        // the next command onto the truncated line and lose both.
        let (near, mut far) = UnixStream::pair().expect("socket pair");
        near.set_nonblocking(true).expect("non-blocking");
        let mut client = Client::new(near);
        client.send(&Command::SwitchWorkspace(3));
        client.send(&Command::State { workspace: 2 });

        // Drain from the far end in small chunks until nothing is queued.
        far.set_read_timeout(Some(std::time::Duration::from_secs(2)))
            .expect("timeout");
        let mut received = Vec::new();
        let mut buf = [0_u8; 8];
        loop {
            client.poll();
            match far.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => received.extend_from_slice(&buf[..n]),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
            if !client.has_pending_output() && received.ends_with(b"\n") {
                break;
            }
        }
        let text = String::from_utf8(received).expect("utf8");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2, "unframed stream: {text:?}");
        assert_eq!(Command::parse(lines[0]), Some(Command::SwitchWorkspace(3)));
        assert_eq!(
            Command::parse(lines[1]),
            Some(Command::State { workspace: 2 })
        );
    }

    #[test]
    fn workspace_out_of_range_still_parses() {
        // Range policy belongs to the compositor, not the wire format.
        assert_eq!(Command::parse("workspace 9"), Some(Command::Workspace(9)));
    }
}
