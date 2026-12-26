//! Taskbar model: pinned launchers plus the windows that are really running.
//!
//! The compositor owns window state; this module only turns its snapshot into
//! taskbar slots and decides what a click means. Keeping that decision pure is
//! what makes the Windows taskbar rules (click to focus, click again to
//! minimize, launch when nothing runs) unit-testable without a display server.

use std::cell::RefCell;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

use delima_ipc::WindowGeometry;

use crate::desktop_apps::{
    self, DesktopApp, FALLBACK_WINDOW_ICON, display_name, window_app_identity,
};

/// One running toplevel, as reported by the compositor.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RunningWindow {
    /// Compositor-side window id, used for focus/minimize requests.
    pub id: u32,
    /// `xdg_toplevel.app_id`.
    pub app_id: String,
    /// `xdg_toplevel.title`, used for the tooltip.
    pub title: String,
    /// Workspace the window lives on.
    pub workspace: usize,
    /// Whether the window holds keyboard focus.
    pub focused: bool,
    /// Whether the window is minimized.
    pub minimized: bool,
    /// Whether the compositor currently shows it (active workspace, not
    /// minimized). Windows on another workspace are dimmed in the taskbar.
    pub visible: bool,
    /// Workspace-local bounds in permille, for miniature workspace previews.
    pub geometry: WindowGeometry,
    /// Parent toplevel id for transient/child dialogs.
    pub parent_id: Option<u32>,
    /// Mirrors the client's `_NET_WM_STATE_SKIP_TASKBAR` request. Always
    /// `false` for Wayland windows.
    pub skip_taskbar: bool,
}

/// Live window snapshot shared by the taskbar and the workspace overview.
///
/// The overview draws a miniature of every workspace, so it has to re-render
/// whenever the compositor reports a new snapshot; the feed owns both the data
/// and the listeners, and stays GTK-free so the refresh rule is testable.
#[derive(Clone, Default)]
pub struct WindowFeed {
    inner: Rc<FeedInner>,
}

#[derive(Default)]
struct FeedInner {
    windows: RefCell<Vec<RunningWindow>>,
    listeners: RefCell<Vec<Box<dyn Fn()>>>,
}

impl WindowFeed {
    /// Replaces the snapshot, notifying listeners only on a real change.
    pub fn set(&self, windows: Vec<RunningWindow>) {
        if *self.inner.windows.borrow() == windows {
            return;
        }
        *self.inner.windows.borrow_mut() = windows;
        for listener in self.inner.listeners.borrow().iter() {
            listener();
        }
    }

    #[must_use]
    pub fn get(&self) -> Vec<RunningWindow> {
        self.inner.windows.borrow().clone()
    }

    /// Snapshot for panel surfaces that never show `skip_taskbar` windows:
    /// the Workspace Overview miniatures and the `Alt+Tab` switcher.
    ///
    /// [`get`](Self::get) stays unfiltered for callers that must still see
    /// skipped windows, such as tray restore and the Waydroid workspace guard.
    #[must_use]
    pub fn get_panel_visible(&self) -> Vec<RunningWindow> {
        self.inner
            .windows
            .borrow()
            .iter()
            .filter(|window| !window.skip_taskbar)
            .cloned()
            .collect()
    }

    pub fn connect_changed(&self, listener: impl Fn() + 'static) {
        self.inner.listeners.borrow_mut().push(Box::new(listener));
    }
}

/// How long an explicit tray-hide action may take to unmap its window.
///
/// The application handles the menu event asynchronously; the marker is held
/// only until its window actually reports minimized. A later ordinary
/// minimize must never inherit the marker, so an action that leaves the
/// window visible stops counting after this bound.
const TRAY_ONLY_PENDING: std::time::Duration = std::time::Duration::from_secs(2);

/// Resolves `tray_only.conf` from the environment values it depends on.
fn tray_only_path_from(
    override_path: Option<std::ffi::OsString>,
    config_home: Option<std::ffi::OsString>,
    home: Option<std::ffi::OsString>,
) -> PathBuf {
    if let Some(path) = override_path {
        return PathBuf::from(path);
    }
    config_home
        .map(PathBuf::from)
        .or_else(|| home.map(|home| PathBuf::from(home).join(".config")))
        .unwrap_or_else(|| PathBuf::from("."))
        .join("delima")
        .join("tray_only.conf")
}

/// The tray-only identity file: `DELIMA_TRAY_ONLY_FILE` wins so tests (and a
/// nested session) can redirect persistence without touching the user's config.
#[must_use]
pub fn tray_only_file_path() -> PathBuf {
    tray_only_path_from(
        std::env::var_os("DELIMA_TRAY_ONLY_FILE"),
        std::env::var_os("XDG_CONFIG_HOME"),
        std::env::var_os("HOME"),
    )
}

/// Parses a `tray_only.conf` body into app identities (one per line, `#`
/// comments ignored), dropping blanks and duplicates.
#[must_use]
pub fn parse_tray_only(text: &str) -> Vec<String> {
    let mut identities: Vec<String> = Vec::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if !identities.iter().any(|known| known == line) {
            identities.push(line.to_string());
        }
    }
    identities
}

/// Serializes the active tray-only identities, one per line.
#[must_use]
pub fn serialize_tray_only(active: &[String]) -> String {
    let mut out = String::new();
    for identity in active {
        out.push_str(identity);
        out.push('\n');
    }
    out
}

/// Writes `tray_only.conf` atomically: a private sibling temp file is flushed
/// to disk and renamed over the target, so a crash never leaves a partial list.
pub fn save_tray_only(path: &Path, active: &[String]) -> Result<(), String> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    static TEMP_SERIAL: AtomicU64 = AtomicU64::new(0);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("create {}: {error}", parent.display()))?;
        let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
    }
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "tray_only.conf".into());
    let serial = TEMP_SERIAL.fetch_add(1, Ordering::Relaxed);
    let temp = path.with_file_name(format!(".{name}.{}.{serial}.tmp", std::process::id()));
    let result = (|| -> std::io::Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)?;
        file.write_all(serialize_tray_only(active).as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::set_permissions(&temp, fs::Permissions::from_mode(0o600))?;
        fs::rename(&temp, path)
    })();
    if let Err(error) = result {
        let _ = fs::remove_file(&temp);
        return Err(format!("write {}: {error}", path.display()));
    }
    Ok(())
}

/// Explicit tray menu actions, plus Serein's Wayland close-to-tray fallback.
/// Only explicit actions are persisted. A fallback requires a live restore icon.
#[derive(Clone, Debug, Default)]
pub struct TrayOnlyWindows {
    serein_tray: bool,
    panel_minimized: Option<u32>,
    pending: Vec<PendingTrayOnly>,
    active: Vec<String>,
    /// Where `active` is persisted; `None` keeps the model in memory only.
    path: Option<PathBuf>,
}

#[derive(Clone, Debug)]
struct PendingTrayOnly {
    identity: String,
    deadline: std::time::Instant,
}

impl TrayOnlyWindows {
    /// Loads the persisted active identities, ready to be re-applied on the
    /// first window snapshot after start.
    #[must_use]
    pub fn load(path: PathBuf) -> Self {
        let active = fs::read_to_string(&path)
            .map(|text| parse_tray_only(&text))
            .unwrap_or_default();
        Self {
            active,
            path: Some(path),
            ..Self::default()
        }
    }

    fn persist(&self) {
        let Some(path) = self.path.as_ref() else {
            return;
        };
        if let Err(error) = save_tray_only(path, &self.active) {
            eprintln!("delima-shell: saving tray_only.conf: {error}");
        }
    }

    /// Marks `identity` as explicitly hidden to tray, waiting for its window
    /// to report minimized.
    pub fn mark(&mut self, identity: &str) {
        self.mark_at(identity, std::time::Instant::now());
    }

    fn mark_at(&mut self, identity: &str, now: std::time::Instant) {
        let identity = identity.trim();
        if identity.is_empty() {
            return;
        }
        if self.active.iter().any(|known| known == identity) {
            return;
        }
        if let Some(pending) = self
            .pending
            .iter_mut()
            .find(|pending| pending.identity == identity)
        {
            pending.deadline = now + TRAY_ONLY_PENDING;
            return;
        }
        self.pending.push(PendingTrayOnly {
            identity: identity.to_string(),
            deadline: now + TRAY_ONLY_PENDING,
        });
    }

    /// A minimize initiated by the panel should keep its own restore button.
    pub fn panel_minimize(&mut self, id: u32, feed: &WindowFeed) {
        if self.serein_tray
            && feed.inner.windows.borrow().iter().any(|w| w.id == id && is_serein_main(w))
        {
            self.panel_minimized = Some(id);
        }
    }

    /// Re-evaluates pending/active markers against a fresh window snapshot.
    pub fn observe(&mut self, windows: &[RunningWindow]) {
        self.observe_at(windows, std::time::Instant::now());
    }

    fn observe_at(&mut self, windows: &[RunningWindow], now: std::time::Instant) {
        if let Some(id) = self.panel_minimized
            && !windows.iter().any(|w| w.id == id && w.minimized)
        {
            self.panel_minimized = None;
        }
        if self.pending.is_empty() && self.active.is_empty() {
            return;
        }
        let previous_active = self.active.clone();
        let pending = std::mem::take(&mut self.pending);
        for mark in pending {
            let mut any = false;
            let mut hidden = true;
            for window in windows {
                if !identity_matches(&mark.identity, window) {
                    continue;
                }
                any = true;
                if window.focused || window.visible || !window.minimized {
                    hidden = false;
                }
            }
            if !any {
                continue;
            }
            if hidden {
                if !self.active.iter().any(|known| known == &mark.identity) {
                    self.active.push(mark.identity.clone());
                }
            } else if now < mark.deadline {
                self.pending.push(mark);
            }
        }
        // A focused or visible window clears the marker. An identity with no
        // matching toplevel yet is kept until `retain_trays` drops it, so a
        // persisted tray-only app survives the first snapshot after start.
        self.active.retain(|identity| {
            for window in windows {
                if identity_matches(identity, window) && (window.focused || window.visible) {
                    return false;
                }
            }
            true
        });
        if self.active != previous_active {
            self.persist();
        }
    }

    /// Whether this window should be absent from the taskbar running set.
    #[must_use]
    pub fn hides(&self, window: &RunningWindow) -> bool {
        if !window.minimized || window.focused || window.visible {
            return false;
        }
        // Serein's custom close button sends a plain Wayland minimize.
        // Keep the full window record for the sidebar's Show action.
        if self.serein_tray && self.panel_minimized != Some(window.id) && is_serein_main(window) {
            return true;
        }
        self.active.iter().any(|identity| identity_matches(identity, window))
    }

    /// Windows the taskbar may render. A pinned launcher is added separately
    /// by `Taskbar`, so filtering here keeps the pin and drops only its running
    /// marker.
    #[must_use]
    pub fn taskbar_windows(&self, windows: &[RunningWindow]) -> Vec<RunningWindow> {
        windows
            .iter()
            .filter(|window| !window.skip_taskbar && !self.hides(window))
            .cloned()
            .collect()
    }

    /// Drops markers for tray items that are no longer registered.
    ///
    /// The taskbar entry reappears on the next snapshot, which is the recovery
    /// path when an application removes its tray icon while its window is
    /// hidden.
    pub fn retain_trays(&mut self, live: &[String]) {
        self.serein_tray = live.iter().any(|id| id.eq_ignore_ascii_case("serein"));
        if !self.serein_tray {
            self.panel_minimized = None;
        }
        let previous_active = self.active.clone();
        self.pending
            .retain(|mark| live.iter().any(|identity| identity == &mark.identity));
        self.active
            .retain(|identity| live.iter().any(|known| known == identity));
        if self.active != previous_active {
            self.persist();
        }
    }

    /// Whether window snapshots can skip tray filtering.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        !self.serein_tray && self.pending.is_empty() && self.active.is_empty()
    }
}

fn is_serein_main(window: &RunningWindow) -> bool {
    window.parent_id.is_none()
        && (window.app_id.eq_ignore_ascii_case("cz.viceverse.serein")
            || window.app_id.eq_ignore_ascii_case("serein"))
}

fn identity_matches(identity: &str, window: &RunningWindow) -> bool {
    delima_ipc::app_ids_match(&window.app_id, identity)
}

/// Maximum characters kept in one preview row title before clamping.
///
/// The GTK label also ellipsizes at the popup width, so this clamp only stops
/// pathological titles from making layout measure the whole string.
pub const PREVIEW_TITLE_MAX_CHARS: usize = 64;

/// One taskbar slot: an app, with the windows it currently owns.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TaskbarEntry {
    /// Desktop id the slot is keyed by (the pinned app's id, or the window's
    /// app id when nothing is pinned).
    pub app_id: String,
    /// Display name.
    pub name: String,
    /// Icon name or absolute path.
    pub icon: String,
    /// Whether the app is pinned to the panel.
    pub pinned: bool,
    /// Running windows of this app, in compositor order.
    pub windows: Vec<RunningWindow>,
}

impl TaskbarEntry {
    /// Whether any window of this app is running.
    #[must_use]
    pub fn running(&self) -> bool {
        !self.windows.is_empty()
    }

    /// Whether one of its windows is focused and visible.
    #[must_use]
    pub fn focused(&self) -> bool {
        self.windows
            .iter()
            .any(|window| window.focused && !window.minimized)
    }

    /// Whether every running window is minimized.
    #[must_use]
    pub fn minimized(&self) -> bool {
        self.running() && self.windows.iter().all(|window| window.minimized)
    }

    /// Whether none of its windows is on screen (other workspace, or all
    /// minimized).
    #[must_use]
    pub fn hidden(&self) -> bool {
        self.running() && !self.windows.iter().any(|window| window.visible)
    }

    /// The window a context-menu action should target: the focused one,
    /// otherwise the first non-minimized window, otherwise the first window.
    #[must_use]
    pub fn primary_window(&self) -> Option<&RunningWindow> {
        self.windows
            .iter()
            .find(|window| window.focused && !window.minimized)
            .or_else(|| self.windows.iter().find(|window| !window.minimized))
            .or_else(|| self.windows.first())
    }

    /// Tooltip text: the focused window's title, else the app name.
    #[must_use]
    pub fn tooltip(&self) -> String {
        let title = self
            .windows
            .iter()
            .find(|window| window.focused && !window.title.is_empty())
            .or_else(|| self.windows.iter().find(|window| !window.title.is_empty()))
            .map(|window| window.title.clone());
        match title {
            Some(title) if title != self.name => format!("{title}\n{}", self.name),
            _ => self.name.clone(),
        }
    }

    /// Accessible name for the taskbar slot.
    ///
    /// Multi-window slots announce their count even though the visual tooltip
    /// is suppressed in favour of the hover switcher.
    #[must_use]
    pub fn accessible_label(&self) -> String {
        if self.windows.len() > 1 {
            format!("{} — {} windows", self.name, self.windows.len())
        } else {
            self.tooltip()
        }
    }

    /// Rows for the hover multi-window preview, or `None` for 0 or 1 windows.
    #[must_use]
    pub fn preview_items(&self) -> Option<Vec<WindowPreviewItem>> {
        if !uses_multi_window_preview(self) {
            return None;
        }
        let fallback = if self.name.trim().is_empty() {
            "Window"
        } else {
            self.name.as_str()
        };
        Some(
            self.windows
                .iter()
                .map(|window| {
                    let focused = window.focused && !window.minimized;
                    let workspace = window.workspace.max(1);
                    WindowPreviewItem {
                        id: window.id,
                        title: format_preview_title(&window.title, fallback),
                        workspace,
                        workspace_tag: format_workspace_tag(workspace),
                        focused,
                        minimized: window.minimized,
                        visible: window.visible,
                        state_label: preview_state_label(focused, window.minimized, window.visible),
                    }
                })
                .collect(),
        )
    }
}

/// Whether a taskbar slot should use the hover preview/switcher.
#[must_use]
pub fn uses_multi_window_preview(entry: &TaskbarEntry) -> bool {
    entry.windows.len() > 1
}

/// Compact badge text for a multi-window slot, or `None` for 0/1 windows.
#[must_use]
pub fn multi_window_badge(window_count: usize) -> Option<String> {
    match window_count {
        0 | 1 => None,
        2..=9 => Some(window_count.to_string()),
        _ => Some("9+".to_string()),
    }
}

/// Collapses whitespace and clamps a window title to a safe one-line length.
#[must_use]
pub fn format_preview_title(title: &str, fallback: &str) -> String {
    fn collapse(text: &str) -> String {
        text.split_whitespace().collect::<Vec<_>>().join(" ")
    }
    let mut text = collapse(title);
    if text.is_empty() {
        text = collapse(fallback);
    }
    if text.is_empty() {
        text = "Window".to_string();
    }
    let mut chars = text.chars();
    let mut clamped: String = chars.by_ref().take(PREVIEW_TITLE_MAX_CHARS).collect();
    if chars.next().is_some() {
        clamped.push('…');
    }
    clamped
}

/// Workspace badge text for a preview row (`WS 1`, `WS 2`, …).
#[must_use]
pub fn format_workspace_tag(workspace: usize) -> String {
    format!("WS {}", workspace.max(1))
}

/// Human-readable state badge for a preview row, if it needs one.
#[must_use]
pub fn preview_state_label(focused: bool, minimized: bool, visible: bool) -> Option<&'static str> {
    if focused && !minimized {
        Some("Focused")
    } else if minimized {
        Some("Minimized")
    } else if !visible {
        Some("Other workspace")
    } else {
        None
    }
}

/// One row in the hover window switcher.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WindowPreviewItem {
    /// Compositor-side window id.
    pub id: u32,
    /// Clamped, single-line window title with a non-empty fallback.
    pub title: String,
    /// `1`-based workspace the window lives on.
    pub workspace: usize,
    /// Pre-formatted workspace tag (`WS n`).
    pub workspace_tag: String,
    /// Whether the window holds focus and is not minimized.
    pub focused: bool,
    /// Whether the window is minimized.
    pub minimized: bool,
    /// Whether the compositor currently shows the window.
    pub visible: bool,
    /// Optional state badge text.
    pub state_label: Option<&'static str>,
}

impl WindowPreviewItem {
    /// Clicking a row focuses that exact window (the compositor restores it
    /// and switches to its workspace as needed).
    #[must_use]
    pub fn focus_action(&self) -> TaskbarAction {
        TaskbarAction::Focus(self.id)
    }

    /// The per-row minimize/restore button.
    ///
    /// A minimized window is restored through focus, matching the compositor's
    /// restore-on-focus contract; any other row minimizes that exact window
    /// without first stealing focus.
    #[must_use]
    pub fn toggle_action(&self) -> TaskbarAction {
        if self.minimized {
            TaskbarAction::Focus(self.id)
        } else {
            TaskbarAction::Minimize(self.id)
        }
    }

    /// The per-row close button asks the compositor to close this window.
    #[must_use]
    pub fn close_action(&self) -> TaskbarAction {
        TaskbarAction::CloseWindow(self.id)
    }
}

/// What a taskbar slot click asks the panel to do.
///
/// Single-window slots keep the classic launch/focus/minimize rules. A group
/// with more than one window asks the panel to toggle its window list instead
/// of immediately minimizing the focused member or guessing a target window.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TaskbarClick {
    /// Run the direct single-window action.
    Activate(TaskbarAction),
    /// Open or toggle the slot's window list popover.
    ToggleWindowList,
}

/// What a click on a taskbar slot asks for.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TaskbarAction {
    /// Nothing is running: start the app.
    Launch(String),
    /// Focus (restoring and switching workspace as needed).
    Focus(u32),
    /// Focus window `id`, or pull it onto the active workspace first when the
    /// compositor sees Ctrl held (layer-shell surfaces have `KeyboardMode::None`
    /// and therefore never receive Wayland modifier events).
    BringOrFocus(u32),
    /// Minimize the window that currently has focus.
    Minimize(u32),
    /// Move window `id` to the 1-based `workspace`.
    MoveWindow {
        /// Compositor window id.
        id: u32,
        /// Target workspace, `1..=count`.
        workspace: usize,
    },
    /// Ask the compositor to close window `id`.
    CloseWindow(u32),
    /// Force-quit the client owning window `id`.
    ForceQuit(u32),
}

/// Taskbar contents: pinned apps and the compositor's window snapshot.
#[derive(Clone, Debug, Default)]
pub struct Taskbar {
    pinned: Vec<DesktopApp>,
    /// Full installed application list, used to resolve unpinned windows.
    apps: Vec<DesktopApp>,
    windows: Vec<RunningWindow>,
    active_workspace: usize,
}

impl Taskbar {
    /// Creates an empty taskbar for the given pinned apps.
    #[must_use]
    pub fn new(pinned: Vec<DesktopApp>) -> Self {
        Self {
            pinned,
            apps: Vec::new(),
            windows: Vec::new(),
            active_workspace: 1,
        }
    }

    /// Replaces the pinned apps.
    pub fn set_pinned(&mut self, pinned: Vec<DesktopApp>) {
        self.pinned = pinned;
    }

    /// Replaces the installed apps available for unpinned window resolution.
    pub fn set_apps(&mut self, apps: Vec<DesktopApp>) {
        self.apps = apps;
    }

    /// Replaces the window snapshot.
    ///
    /// `skip_taskbar` clients never produce a running-window entry. Filtering
    /// here as well as in `taskbar_windows()` keeps them off the panel even
    /// when the caller passes the raw snapshot (the tray-only list is empty).
    pub fn set_windows(&mut self, windows: Vec<RunningWindow>) {
        let mut windows = windows;
        windows.retain(|window| !window.skip_taskbar);
        self.windows = windows;
    }

    /// Records the compositor's active workspace (`1`-based).
    pub fn set_active_workspace(&mut self, workspace: usize) {
        self.active_workspace = workspace;
    }

    /// The compositor's active workspace (`1`-based, at least `1`).
    #[must_use]
    pub const fn active_workspace(&self) -> usize {
        if self.active_workspace == 0 {
            1
        } else {
            self.active_workspace
        }
    }

    /// Slots in display order: pinned apps first, then running apps that are
    /// not pinned, each grouping all of its windows.
    ///
    /// A child window is grouped into the slot of the topmost ancestor present
    /// in the snapshot, even when its own `app_id` is empty. A window with no
    /// app id and no parent still gets a slot keyed `window:<id>`, so a client
    /// that never set an app id can never disappear from the taskbar.
    #[must_use]
    pub fn entries(&self) -> Vec<TaskbarEntry> {
        let owners = self.owner_keys();
        let mut entries: Vec<TaskbarEntry> = Vec::new();
        let mut claimed: Vec<bool> = vec![false; self.windows.len()];

        for app in &self.pinned {
            let mut windows: Vec<RunningWindow> = Vec::new();
            for (index, window) in self.windows.iter().enumerate() {
                if claimed[index] || !owner_matches(&app.id, &owners[index]) {
                    continue;
                }
                claimed[index] = true;
                windows.push(window.clone());
            }
            entries.push(TaskbarEntry {
                app_id: app.id.clone(),
                name: app.name.clone(),
                icon: app.icon.clone(),
                pinned: true,
                windows,
            });
        }

        let mut seen: Vec<String> = Vec::new();
        for index in 0..self.windows.len() {
            if claimed[index] {
                continue;
            }
            let owner = owners[index].clone();
            if seen.iter().any(|key| owner_matches(key, &owner)) {
                continue;
            }
            seen.push(owner.clone());
            let mut windows: Vec<RunningWindow> = Vec::new();
            for (index, window) in self.windows.iter().enumerate() {
                if claimed[index] || !owner_matches(&owner, &owners[index]) {
                    continue;
                }
                claimed[index] = true;
                windows.push(window.clone());
            }
            if owner.starts_with("window:") {
                let title = windows
                    .iter()
                    .find(|window| !window.title.is_empty())
                    .map(|window| window.title.clone())
                    .unwrap_or_else(|| "Window".to_string());
                entries.push(TaskbarEntry {
                    app_id: owner,
                    name: title,
                    icon: FALLBACK_WINDOW_ICON.to_string(),
                    pinned: false,
                    windows,
                });
                continue;
            }
            let app = self
                .desktop_app(&owner)
                .or_else(|| self.desktop_app_by_win_title(&owner, &windows));
            let identity = window_app_identity(app.as_ref(), &owner);
            entries.push(TaskbarEntry {
                app_id: identity.app_id,
                name: identity.name,
                icon: identity.icon,
                pinned: false,
                windows,
            });
        }
        entries
    }

    /// Resolves what clicking the slot keyed by `app_id` should do.
    #[must_use]
    pub fn activate(&self, app_id: &str) -> Option<TaskbarAction> {
        let entry = self
            .entries()
            .into_iter()
            .find(|entry| entry.app_id == app_id)?;
        Some(Self::action_for(&entry, self.active_workspace))
    }

    /// Resolves the panel click behaviour for the slot keyed by `app_id`.
    #[must_use]
    pub fn click(&self, app_id: &str) -> Option<TaskbarClick> {
        let entry = self
            .entries()
            .into_iter()
            .find(|entry| entry.app_id == app_id)?;
        Some(Self::click_for(&entry, self.active_workspace))
    }

    /// Click rule for one slot.
    ///
    /// Single-window slots keep the classic launch/focus/minimize toggle.
    /// Multi-window groups open their window list instead: minimizing the
    /// focused member would bury the other windows and focusing one blindly
    /// would ignore the user's intent to pick. The list rows then expose exact
    /// focus, minimize/restore and close actions for every window, including
    /// groups where nothing is focused or every window is minimized.
    ///
    /// Transient-child priority stays in [`Self::action_for`] for direct
    /// actions (context menu, DnD hover, keyboard activation), so a focused
    /// parent with an active dialog never gets minimized over the dialog.
    #[must_use]
    pub fn click_for(entry: &TaskbarEntry, active_workspace: usize) -> TaskbarClick {
        if uses_multi_window_preview(entry) {
            TaskbarClick::ToggleWindowList
        } else {
            TaskbarClick::Activate(Self::action_for(entry, active_workspace))
        }
    }

    /// Direct activation rules for one slot.
    ///
    /// This is the action used by explicit menu rows and other callers that
    /// already chose a window. Panel slot clicks go through [`Self::click_for`]
    /// so multi-window groups get the window list instead.
    ///
    /// A transient child always wins over its parent: while the app group is
    /// active, activating the slot focuses the topmost child dialog instead of
    /// minimizing the parent and burying the dialog behind it.
    #[must_use]
    pub fn action_for(entry: &TaskbarEntry, active_workspace: usize) -> TaskbarAction {
        if !entry.running() {
            return TaskbarAction::Launch(entry.app_id.clone());
        }
        let child = topmost_transient(entry, false);
        if let Some(focused) = entry
            .windows
            .iter()
            .find(|window| window.focused && !window.minimized)
        {
            if let Some(child) = child
                && child.id != focused.id
            {
                return TaskbarAction::Focus(child.id);
            }
            return TaskbarAction::Minimize(focused.id);
        }
        if let Some(child) = child
            && child.workspace == active_workspace
        {
            return TaskbarAction::Focus(child.id);
        }
        let target = child
            .or_else(|| {
                entry
                    .windows
                    .iter()
                    .rfind(|window| !window.minimized && window.workspace == active_workspace)
            })
            .or_else(|| entry.windows.iter().find(|window| !window.minimized))
            // Everything is minimized: the compositor restores on focus.
            .or_else(|| topmost_transient(entry, true))
            .or_else(|| entry.windows.first());
        match target {
            Some(window) => TaskbarAction::Focus(window.id),
            None => TaskbarAction::Launch(entry.app_id.clone()),
        }
    }

    /// Taskbar slot key for every window, in snapshot order.
    ///
    /// Walks the parent chain to the topmost ancestor present in the snapshot,
    /// so grandchildren group with their root application. A cycle in
    /// malformed client state stops at the first repeated id instead of
    /// looping, and an empty app id falls back to `window:<id>`.
    fn owner_keys(&self) -> Vec<String> {
        let by_id: std::collections::HashMap<u32, usize> = self
            .windows
            .iter()
            .enumerate()
            .map(|(index, window)| (window.id, index))
            .collect();
        self.windows
            .iter()
            .enumerate()
            .map(|(index, _window)| {
                let mut current = index;
                let mut visited = vec![index];
                while let Some(parent) = self.windows[current].parent_id
                    && let Some(&parent_index) = by_id.get(&parent)
                {
                    if visited.contains(&parent_index) {
                        break;
                    }
                    visited.push(parent_index);
                    current = parent_index;
                }
                let root = &self.windows[current];
                if root.app_id.is_empty() {
                    format!("window:{}", root.id)
                } else {
                    root.app_id.clone()
                }
            })
            .collect()
    }

    /// Desktop entry matching a window's app id, pinned apps first.
    fn desktop_app(&self, app_id: &str) -> Option<DesktopApp> {
        desktop_apps::find_app(&self.pinned, app_id)
            .or_else(|| desktop_apps::find_app(&self.apps, app_id))
            .cloned()
    }

    /// Fallback for generic Wine/Proton `WM_CLASS` values (`steam_proton`,
    /// `wine`, etc.) that hide the real app identity: matches the window title
    /// against installed `delima-win-*` desktop shortcuts.
    fn desktop_app_by_win_title(
        &self,
        owner: &str,
        windows: &[RunningWindow],
    ) -> Option<DesktopApp> {
        let lower = owner.trim().to_ascii_lowercase();
        let generic_wine = matches!(lower.as_str(), "steam_proton" | "wine" | "wine64" | "proton")
            || lower.starts_with("steam_proton");
        if !generic_wine {
            return None;
        }
        let norm = |text: &str| -> String {
            text.chars()
                .filter(char::is_ascii_alphanumeric)
                .map(|ch| ch.to_ascii_lowercase())
                .collect()
        };
        for window in windows {
            let title = norm(&window.title);
            if title.len() < 4 {
                continue;
            }
            if let Some(app) = self.pinned.iter().chain(self.apps.iter()).find(|app| {
                if !app.id.starts_with("delima-win-") {
                    return false;
                }
                let name = norm(&app.name);
                name.len() >= 4 && (title == name || title.starts_with(&name) || name.starts_with(&title))
            }) {
                return Some(app.clone());
            }
        }
        None
    }
}

/// Whether two taskbar slot keys name the same group.
///
/// Real app ids match through the shared punctuation/case rule; the
/// `window:<id>` fallback keys are compared literally so two id-less windows
/// never collapse into one slot.
fn owner_matches(left: &str, right: &str) -> bool {
    if left.starts_with("window:") || right.starts_with("window:") {
        left == right
    } else {
        entry_matches(left, right)
    }
}

/// Topmost active transient child inside an entry.
///
/// "Topmost" is the last window in compositor order whose parent also belongs
/// to the entry, which is exactly the dialog the compositor stacked above its
/// parent. `include_minimized` lets recovery fall back to a hidden dialog when
/// the whole group is minimized.
fn topmost_transient(entry: &TaskbarEntry, include_minimized: bool) -> Option<&RunningWindow> {
    let ids: Vec<u32> = entry.windows.iter().map(|window| window.id).collect();
    entry.windows.iter().rev().find(|window| {
        (include_minimized || !window.minimized)
            && window.parent_id.is_some_and(|parent| ids.contains(&parent))
    })
}

/// Whether a taskbar key and a window's app id refer to the same application.
///
/// The rule lives in `delima-ipc` so the compositor's `LaunchOrFocus` resolves
/// apps exactly the way the taskbar groups them.
fn entry_matches(key: &str, app_id: &str) -> bool {
    delima_ipc::app_ids_match(key, app_id)
}


/// Picks the best window in `entry` to pull onto `current_ws` (`1`-based).
///
/// Prefers a focused or non-minimized window on another workspace, falling back
/// to the first off-workspace window. Returns `None` when every window in the
/// group is already on `current_ws` (or the app is not running).
#[must_use]
pub fn bring_here_target(entry: &TaskbarEntry, current_ws: usize) -> Option<u32> {
    let target_ws = current_ws.max(1);
    entry
        .windows
        .iter()
        .rfind(|w| w.workspace.max(1) != target_ws && w.focused)
        .or_else(|| {
            entry
                .windows
                .iter()
                .rfind(|w| w.workspace.max(1) != target_ws && !w.minimized)
        })
        .or_else(|| {
            entry
                .windows
                .iter()
                .find(|w| w.workspace.max(1) != target_ws)
        })
        .map(|w| w.id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn panel_visible_snapshot_hides_skipped_windows_but_get_keeps_them() {
        let skipped = {
            let mut window = window(1, "cz.viceverse.serein", 1);
            window.skip_taskbar = true;
            window
        };
        let normal = window(2, "firefox", 1);
        let feed = WindowFeed::default();
        feed.set(vec![skipped.clone(), normal.clone()]);
        assert_eq!(feed.get(), vec![skipped.clone(), normal.clone()]);
        assert_eq!(feed.get_panel_visible(), vec![normal]);
    }

    #[test]
    fn skip_taskbar_windows_never_reach_the_taskbar_in_any_state() {
        for minimized in [false, true] {
            for focused in [false, true] {
                for visible in [false, true] {
                    let mut skipped = window(1, "cz.viceverse.serein", 1);
                    skipped.minimized = minimized;
                    skipped.focused = focused;
                    skipped.visible = visible;
                    skipped.skip_taskbar = true;

                    let tray_only = TrayOnlyWindows::default();
                    assert!(
                        tray_only.taskbar_windows(&[skipped.clone()]).is_empty(),
                        "skip_taskbar must filter minimized={minimized} focused={focused} visible={visible}"
                    );

                    let mut marked = TrayOnlyWindows::default();
                    marked.mark("serein");
                    marked.observe(&[skipped.clone()]);
                    assert!(
                        marked.taskbar_windows(&[skipped]).is_empty(),
                        "the tray-only active list must not re-admit a skipped window"
                    );
                }
            }
        }
    }

    #[test]
    fn skip_taskbar_keeps_a_pinned_launcher_without_a_running_marker() {
        let mut skipped = window(1, "cz.viceverse.serein", 1);
        skipped.skip_taskbar = true;
        let mut taskbar = Taskbar::new(vec![app("serein", "Serein")]);

        // The filtered tray path drops only the running marker.
        taskbar.set_windows(TrayOnlyWindows::default().taskbar_windows(&[skipped.clone()]));
        let entries = taskbar.entries();
        assert_eq!(entries.len(), 1, "the pinned shortcut stays");
        assert!(entries[0].pinned);
        assert!(!entries[0].running(), "the running marker is gone");
        assert_eq!(
            taskbar.activate("serein"),
            Some(TaskbarAction::Launch("serein".into()))
        );

        // The raw snapshot path (empty tray-only list) behaves the same.
        taskbar.set_windows(vec![skipped]);
        let entries = taskbar.entries();
        assert_eq!(entries.len(), 1);
        assert!(entries[0].pinned);
        assert!(!entries[0].running());
    }

    #[test]
    fn skip_taskbar_absent_unpinned_entry_when_set_directly() {
        let mut skipped = window(1, "cz.viceverse.serein", 1);
        skipped.skip_taskbar = true;
        let taskbar = taskbar(Vec::new(), vec![skipped]);
        assert!(taskbar.entries().is_empty());
    }

    #[test]
    fn serein_close_requires_live_tray_and_preserves_panel_minimize() {
        let mut tray = TrayOnlyWindows::default();
        let mut hidden = window(5, "cz.viceverse.serein", 1);
        hidden.focused = false;
        hidden.visible = false;
        hidden.minimized = true;
        assert!(!tray.hides(&hidden));
        tray.retain_trays(&["serein".into()]);
        assert!(!tray.is_empty());
        assert!(tray.hides(&hidden));
        let mut other = hidden.clone();
        other.id = 6;
        other.app_id = "other".into();
        assert!(!tray.hides(&other));
        let feed = WindowFeed::default();
        feed.set(vec![hidden.clone(), other.clone()]);
        tray.panel_minimize(hidden.id, &feed);
        tray.panel_minimize(other.id, &feed);
        tray.observe(std::slice::from_ref(&hidden));
        assert!(!tray.hides(&hidden));
        hidden.minimized = false;
        hidden.visible = true;
        tray.observe(std::slice::from_ref(&hidden));
        assert!(!tray.hides(&hidden));
        hidden.visible = false;
        hidden.minimized = true;
        assert!(tray.hides(&hidden));
        tray.retain_trays(&[]);
        assert!(!tray.hides(&hidden));
    }

    #[test]
    fn tray_only_requires_an_explicit_mark_and_a_minimized_window() {
        let mut ordinary = window(1, "cz.viceverse.serein", 1);
        ordinary.focused = false;
        ordinary.minimized = true;
        ordinary.visible = false;
        let mut tray_only = TrayOnlyWindows::default();
        // An ordinary minimize never hides the running marker.
        assert!(!tray_only.hides(&ordinary));
        assert_eq!(tray_only.taskbar_windows(&[ordinary.clone()]), vec![ordinary.clone()]);

        tray_only.mark("serein");
        tray_only.observe(&[ordinary.clone()]);
        assert!(
            tray_only.hides(&ordinary),
            "the app's own hide row marks the minimized window tray-only"
        );
        assert!(tray_only.taskbar_windows(&[ordinary]).is_empty());
    }

    #[test]
    fn tray_only_clears_when_the_window_is_restored_or_the_tray_disappears() {
        let mut hidden = window(1, "cz.viceverse.serein", 1);
        hidden.minimized = true;
        hidden.visible = false;
        let now = std::time::Instant::now();
        let mut tray_only = TrayOnlyWindows::default();
        tray_only.mark_at("serein", now);
        tray_only.observe_at(&[hidden.clone()], now + std::time::Duration::from_millis(100));
        assert!(tray_only.hides(&hidden));

        // Restoring the window drops the marker; a later ordinary minimize is
        // not hidden.
        let mut restored = hidden.clone();
        restored.minimized = false;
        restored.visible = true;
        tray_only.observe_at(&[restored.clone()], now + std::time::Duration::from_millis(200));
        assert!(!tray_only.hides(&restored));
        tray_only.observe_at(&[hidden.clone()], now + std::time::Duration::from_millis(300));
        assert!(!tray_only.hides(&hidden));

        // A vanished tray item is the recovery path: clear the marker so the
        // taskbar entry returns.
        tray_only.mark_at("serein", now);
        tray_only.observe_at(&[hidden.clone()], now + std::time::Duration::from_millis(400));
        assert!(tray_only.hides(&hidden));
        tray_only.retain_trays(&[]);
        assert!(!tray_only.hides(&hidden));
    }

    fn tray_scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "delima-tray-only-{name}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn tray_only_identity_survives_a_simulated_restart() {
        let dir = tray_scratch("restart");
        let path = dir.join("tray_only.conf");
        let mut hidden = window(1, "cz.viceverse.serein", 1);
        hidden.minimized = true;
        hidden.visible = false;
        let now = std::time::Instant::now();

        let mut first = TrayOnlyWindows::load(path.clone());
        first.mark_at("serein", now);
        first.observe_at(&[hidden.clone()], now + std::time::Duration::from_millis(100));
        assert!(first.hides(&hidden));
        assert_eq!(
            parse_tray_only(&fs::read_to_string(&path).unwrap()),
            vec!["serein".to_string()]
        );

        // Simulated restart: the saved identity is re-applied on the first
        // window snapshot, even if that snapshot initially lacks the window.
        let mut restarted = TrayOnlyWindows::load(path.clone());
        let unrelated = window(2, "firefox", 1);
        restarted.observe(&[unrelated]);
        restarted.observe(&[hidden.clone()]);
        assert!(restarted.hides(&hidden));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn restored_visible_window_clears_the_saved_marker() {
        let dir = tray_scratch("restore");
        let path = dir.join("tray_only.conf");
        let mut hidden = window(1, "cz.viceverse.serein", 1);
        hidden.minimized = true;
        hidden.visible = false;
        save_tray_only(&path, &["serein".to_string()]).unwrap();

        let mut restarted = TrayOnlyWindows::load(path.clone());
        restarted.observe(&[hidden.clone()]);
        assert!(restarted.hides(&hidden));

        let mut restored = hidden;
        restored.minimized = false;
        restored.visible = true;
        restarted.observe(&[restored.clone()]);
        assert!(!restarted.hides(&restored));
        assert!(parse_tray_only(&fs::read_to_string(&path).unwrap()).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unregistered_tray_identity_is_dropped() {
        let dir = tray_scratch("unregistered");
        let path = dir.join("tray_only.conf");
        let mut hidden = window(1, "cz.viceverse.serein", 1);
        hidden.minimized = true;
        hidden.visible = false;
        save_tray_only(&path, &["serein".to_string(), "ghost".to_string()]).unwrap();

        let mut restarted = TrayOnlyWindows::load(path.clone());
        restarted.observe(&[hidden.clone()]);
        assert!(restarted.hides(&hidden));
        restarted.retain_trays(&["serein".to_string()]);
        let mut ghost = hidden.clone();
        ghost.app_id = "ghost".into();
        assert!(!restarted.hides(&ghost));
        assert_eq!(
            parse_tray_only(&fs::read_to_string(&path).unwrap()),
            vec!["serein".to_string()]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn tray_only_path_precedence_is_override_then_xdg_then_home() {
        let override_path = tray_only_path_from(
            Some("/tmp/override.conf".into()),
            Some("/xdg".into()),
            Some("/home/user".into()),
        );
        assert_eq!(override_path, PathBuf::from("/tmp/override.conf"));
        assert_eq!(
            tray_only_path_from(None, Some("/xdg".into()), Some("/home/user".into())),
            PathBuf::from("/xdg/delima/tray_only.conf")
        );
        assert_eq!(
            tray_only_path_from(None, None, Some("/home/user".into())),
            PathBuf::from("/home/user/.config/delima/tray_only.conf")
        );
    }

    #[test]
    fn tray_only_save_is_atomic_and_missing_files_start_empty() {
        let dir = tray_scratch("atomic");
        let path = dir.join("tray_only.conf");
        assert!(TrayOnlyWindows::load(path.clone()).is_empty());
        save_tray_only(&path, &["serein".to_string()]).unwrap();
        let names: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["tray_only.conf"], "no temp file survives the rename");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn pinned_slot_survives_a_tray_only_window_without_a_running_marker() {
        let mut hidden = window(1, "cz.viceverse.serein", 1);
        hidden.minimized = true;
        hidden.visible = false;
        let mut tray_only = TrayOnlyWindows::default();
        tray_only.mark("serein");
        tray_only.observe(&[hidden.clone()]);

        let mut taskbar = Taskbar::new(vec![app("serein", "Serein")]);
        taskbar.set_windows(tray_only.taskbar_windows(&[hidden]));
        let entries = taskbar.entries();
        assert_eq!(entries.len(), 1, "the pinned shortcut stays");
        assert_eq!(entries[0].app_id, "serein");
        assert!(!entries[0].running(), "the running marker is gone");
        assert_eq!(
            taskbar.activate("serein"),
            Some(TaskbarAction::Launch("serein".into()))
        );
    }

    #[test]
    fn app_titles_drop_the_internal_prefix() {
        // User-facing titles must read as the app, never as its id namespace.
        assert_eq!(display_name("io.delima.DelimaSettings"), "Settings");
        assert_eq!(display_name("delima-settings"), "Settings");
        assert_eq!(display_name("io.delima.TupaiShowcase"), "TupaiShowcase");
        assert_eq!(display_name("org.gnome.Nautilus"), "Nautilus");
        assert_eq!(display_name("firefox"), "Firefox");
        assert_eq!(display_name("delima"), "Delima");
        assert_eq!(display_name(""), "Application");
    }

    fn app(id: &str, name: &str) -> DesktopApp {
        DesktopApp {
            id: id.into(),
            name: name.into(),
            icon: "application-x-executable-symbolic".into(),
            exec: id.into(),
            wm_class: None,
        }
    }

    fn window(id: u32, app_id: &str, workspace: usize) -> RunningWindow {
        RunningWindow {
            id,
            app_id: app_id.into(),
            title: format!("{app_id} #{id}"),
            workspace,
            focused: false,
            minimized: false,
            visible: true,
            geometry: WindowGeometry {
                x: 0,
                y: 0,
                width: 500,
                height: 500,
            },
            parent_id: None,
            skip_taskbar: false,
        }
    }

    fn child(id: u32, parent: u32, app_id: &str, workspace: usize) -> RunningWindow {
        let mut window = self::window(id, app_id, workspace);
        window.parent_id = Some(parent);
        window
    }

    fn taskbar(pinned: Vec<DesktopApp>, windows: Vec<RunningWindow>) -> Taskbar {
        let mut taskbar = Taskbar::new(pinned);
        taskbar.set_windows(windows);
        taskbar
    }

    fn taskbar_with_apps(
        pinned: Vec<DesktopApp>,
        apps: Vec<DesktopApp>,
        windows: Vec<RunningWindow>,
    ) -> Taskbar {
        let mut taskbar = Taskbar::new(pinned);
        taskbar.set_apps(apps);
        taskbar.set_windows(windows);
        taskbar
    }

    fn installed(id: &str, name: &str, icon: &str) -> DesktopApp {
        DesktopApp {
            id: id.into(),
            name: name.into(),
            icon: icon.into(),
            exec: id.into(),
            wm_class: Some(id.into()),
        }
    }

    #[test]
    fn pinned_apps_without_windows_are_listed_but_not_running() {
        let taskbar = taskbar(vec![app("firefox", "Firefox")], Vec::new());
        let entries = taskbar.entries();
        assert_eq!(entries.len(), 1);
        assert!(entries[0].pinned);
        assert!(!entries[0].running());
        assert_eq!(
            taskbar.activate("firefox"),
            Some(TaskbarAction::Launch("firefox".into()))
        );
    }

    #[test]
    fn running_window_fills_its_pinned_slot() {
        let taskbar = taskbar(
            vec![app("tupai-showcase", "Tupai Showcase")],
            vec![window(7, "io.delima.TupaiShowcase", 1)],
        );
        let entries = taskbar.entries();
        assert_eq!(entries.len(), 1);
        assert!(entries[0].running());
        assert_eq!(entries[0].name, "Tupai Showcase");
        assert_eq!(entries[0].windows.len(), 1);
    }

    #[test]
    fn unpinned_running_apps_follow_the_pinned_ones() {
        let taskbar = taskbar(
            vec![app("firefox", "Firefox")],
            vec![window(1, "org.gnome.Nautilus", 1)],
        );
        let entries = taskbar.entries();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].app_id, "firefox");
        assert_eq!(entries[1].app_id, "org.gnome.Nautilus");
        assert!(!entries[1].pinned);
        assert_eq!(entries[1].name, "Nautilus");
    }

    #[test]
    fn windows_of_one_app_share_a_single_slot() {
        let taskbar = taskbar(
            Vec::new(),
            vec![
                window(1, "foot", 1),
                window(2, "foot", 1),
                window(3, "other", 1),
            ],
        );
        let entries = taskbar.entries();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].windows.len(), 2);
        assert_eq!(entries[1].windows.len(), 1);
    }

    #[test]
    fn clicking_the_focused_window_minimizes_it() {
        let mut running = window(4, "foot", 1);
        running.focused = true;
        let taskbar = taskbar(vec![app("foot", "Foot")], vec![running]);
        assert_eq!(taskbar.activate("foot"), Some(TaskbarAction::Minimize(4)));
    }

    #[test]
    fn clicking_a_background_window_focuses_it() {
        let taskbar = taskbar(
            vec![app("foot", "Foot")],
            vec![window(4, "foot", 1), window(5, "foot", 1)],
        );
        assert_eq!(taskbar.activate("foot"), Some(TaskbarAction::Focus(5)));
    }

    #[test]
    fn clicking_a_single_window_keeps_launch_focus_and_minimize_rules() {
        let idle = taskbar(vec![app("foot", "Foot")], Vec::new());
        assert_eq!(
            idle.click("foot"),
            Some(TaskbarClick::Activate(TaskbarAction::Launch(
                "foot".into()
            )))
        );

        let background = taskbar(vec![app("foot", "Foot")], vec![window(4, "foot", 1)]);
        assert_eq!(
            background.click("foot"),
            Some(TaskbarClick::Activate(TaskbarAction::Focus(4)))
        );

        let mut focused = window(4, "foot", 1);
        focused.focused = true;
        let focused = taskbar(vec![app("foot", "Foot")], vec![focused]);
        assert_eq!(
            focused.click("foot"),
            Some(TaskbarClick::Activate(TaskbarAction::Minimize(4)))
        );

        let mut minimized = window(9, "foot", 2);
        minimized.minimized = true;
        minimized.visible = false;
        let minimized = taskbar(vec![app("foot", "Foot")], vec![minimized]);
        assert_eq!(
            minimized.click("foot"),
            Some(TaskbarClick::Activate(TaskbarAction::Focus(9)))
        );
        assert_eq!(minimized.click("missing"), None);
    }

    #[test]
    fn clicking_a_multi_window_group_toggles_the_window_list() {
        // Focused, unfocused, and all-minimized groups all open the list; the
        // focused member is never minimized by the slot click itself.
        let mut focused = window(4, "foot", 1);
        focused.focused = true;
        let group = taskbar(
            vec![app("foot", "Foot")],
            vec![focused.clone(), window(5, "foot", 2)],
        );
        assert_eq!(group.click("foot"), Some(TaskbarClick::ToggleWindowList));

        let unfocused = taskbar(
            vec![app("foot", "Foot")],
            vec![window(4, "foot", 1), window(5, "foot", 2)],
        );
        assert_eq!(
            unfocused.click("foot"),
            Some(TaskbarClick::ToggleWindowList)
        );

        let mut minimized_a = window(4, "foot", 1);
        minimized_a.minimized = true;
        minimized_a.visible = false;
        let mut minimized_b = window(5, "foot", 2);
        minimized_b.minimized = true;
        minimized_b.visible = false;
        let minimized = taskbar(
            vec![app("foot", "Foot")],
            vec![minimized_a, minimized_b],
        );
        assert_eq!(
            minimized.click("foot"),
            Some(TaskbarClick::ToggleWindowList)
        );

        // The active workspace never changes the click intent for a group.
        let mut cross = taskbar(
            vec![app("foot", "Foot")],
            vec![window(4, "foot", 1), window(5, "foot", 2)],
        );
        cross.set_active_workspace(2);
        assert_eq!(cross.click("foot"), Some(TaskbarClick::ToggleWindowList));
    }

    #[test]
    fn transient_child_priority_is_preserved_for_direct_actions_and_safe_on_click() {
        let mut parent = window(1, "io.delima.DelimaFiles", 1);
        parent.focused = true;
        let group = taskbar(Vec::new(), vec![parent, child(2, 1, "", 1)]);
        // Direct activation still hands focus to the dialog instead of
        // minimizing the focused parent over it.
        assert_eq!(
            group.activate("io.delima.DelimaFiles"),
            Some(TaskbarAction::Focus(2))
        );
        // A slot click opens the list without minimizing anything, so the
        // active dialog cannot be buried behind its parent.
        assert_eq!(
            group.click("io.delima.DelimaFiles"),
            Some(TaskbarClick::ToggleWindowList)
        );
    }

    #[test]
    fn focus_prefers_windows_on_the_active_workspace() {
        let mut taskbar = taskbar(
            vec![app("foot", "Foot")],
            vec![window(4, "foot", 1), window(5, "foot", 2)],
        );
        assert_eq!(taskbar.activate("foot"), Some(TaskbarAction::Focus(4)));

        taskbar.set_active_workspace(2);
        assert_eq!(taskbar.activate("foot"), Some(TaskbarAction::Focus(5)));
    }

    #[test]
    fn clicking_a_minimized_slot_restores_it() {
        let mut running = window(9, "foot", 2);
        running.minimized = true;
        let taskbar = taskbar(vec![app("foot", "Foot")], vec![running]);
        assert!(taskbar.entries()[0].minimized());
        // The compositor restores on focus, so the action is a plain focus.
        assert_eq!(taskbar.activate("foot"), Some(TaskbarAction::Focus(9)));
    }

    #[test]
    fn a_minimized_focused_window_does_not_count_as_focused() {
        let mut running = window(9, "foot", 1);
        running.focused = true;
        running.minimized = true;
        let entry = taskbar(vec![app("foot", "Foot")], vec![running]).entries()[0].clone();
        assert!(!entry.focused());
        assert_eq!(Taskbar::action_for(&entry, 1), TaskbarAction::Focus(9));
    }

    #[test]
    fn tooltip_prefers_the_window_title() {
        let entry =
            taskbar(vec![app("foot", "Foot")], vec![window(1, "foot", 1)]).entries()[0].clone();
        assert_eq!(entry.tooltip(), "foot #1\nFoot");

        let entry = taskbar(vec![app("foot", "Foot")], Vec::new()).entries()[0].clone();
        assert_eq!(entry.tooltip(), "Foot");
    }

    #[test]
    fn windows_without_app_id_still_get_a_fallback_slot() {
        let mut orphan = window(1, "", 1);
        orphan.title = "Untitled dialog".into();
        let taskbar = taskbar(Vec::new(), vec![orphan]);
        let entries = taskbar.entries();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].app_id, "window:1");
        assert_eq!(entries[0].name, "Untitled dialog");
        assert_eq!(taskbar.activate("window:1"), Some(TaskbarAction::Focus(1)));
    }

    #[test]
    fn child_windows_group_with_their_parent_even_without_an_app_id() {
        let taskbar = taskbar(
            vec![app("delima-files", "Files")],
            vec![window(1, "io.delima.DelimaFiles", 1), child(2, 1, "", 1)],
        );
        let entries = taskbar.entries();
        assert_eq!(entries.len(), 1, "the child must not be dropped");
        assert_eq!(entries[0].windows.len(), 2);
        assert!(entries[0].windows.iter().any(|window| window.id == 2));
    }

    #[test]
    fn activating_a_parent_group_focuses_its_transient_child() {
        let mut parent = window(1, "io.delima.DelimaFiles", 1);
        parent.focused = true;
        let taskbar = taskbar(Vec::new(), vec![parent, child(2, 1, "", 1)]);
        assert_eq!(
            taskbar.activate("io.delima.DelimaFiles"),
            Some(TaskbarAction::Focus(2)),
            "a focused parent must hand focus to its dialog, never minimize it"
        );
    }

    #[test]
    fn a_minimized_group_recovers_its_transient_child() {
        let mut parent = window(1, "io.delima.DelimaFiles", 1);
        parent.minimized = true;
        let mut dialog = child(2, 1, "", 1);
        dialog.minimized = true;
        let taskbar = taskbar(Vec::new(), vec![parent, dialog]);
        assert_eq!(
            taskbar.activate("io.delima.DelimaFiles"),
            Some(TaskbarAction::Focus(2))
        );
    }

    #[test]
    fn nested_grandchildren_group_with_the_root_and_cycles_terminate() {
        let taskbar = taskbar(
            Vec::new(),
            vec![window(1, "foot", 1), child(2, 1, "", 1), child(3, 2, "", 1)],
        );
        let entries = taskbar.entries();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].windows.len(), 3);

        // A malformed client loop must not hang the grouping walk.
        let mut first = window(10, "", 1);
        first.parent_id = Some(11);
        let mut second = window(11, "", 1);
        second.parent_id = Some(10);
        let cyclic = self::taskbar(Vec::new(), vec![first, second]);
        assert_eq!(cyclic.entries().len(), 2);
    }

    #[test]
    fn primary_window_prefers_focused_then_unminimized() {
        let mut focused = window(1, "foot", 1);
        focused.focused = true;
        let mut minimized = window(2, "foot", 1);
        minimized.minimized = true;
        let entry = taskbar(Vec::new(), vec![minimized, focused]).entries();
        assert_eq!(entry[0].primary_window().map(|w| w.id), Some(1));

        let entry = taskbar(Vec::new(), vec![window(3, "foot", 1)]).entries();
        assert_eq!(entry[0].primary_window().map(|w| w.id), Some(3));

        let pinned = DesktopApp {
            name: "Foot".into(),
            icon: String::new(),
            exec: "foot".into(),
            id: "foot".into(),
            wm_class: None,
        };
        let idle = taskbar(vec![pinned], Vec::new());
        assert!(idle.entries()[0].primary_window().is_none());
    }

    #[test]
    fn app_ids_match_across_punctuation_and_case() {
        assert!(entry_matches("tupai-showcase", "io.delima.TupaiShowcase"));
        assert!(entry_matches("org.gnome.Nautilus", "org.gnome.Nautilus"));
        assert!(!entry_matches("firefox", "foot"));
    }

    #[test]
    fn steam_proton_window_resolves_delima_win_icon_by_title() {
        let apps = vec![DesktopApp {
            id: "delima-win-silver-palace".into(),
            name: "Silver Palace".into(),
            icon: "/home/u/.local/share/delima-win/icons/silver-palace.png".into(),
            exec: "delima-win /games/SilverPalace.exe".into(),
            wm_class: None,
        }];
        let mut win = window(7, "steam_proton", 1);
        win.title = "SilverPalace_1".into();
        let taskbar = taskbar_with_apps(Vec::new(), apps, vec![win]);
        let entries = taskbar.entries();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "Silver Palace");
        assert_eq!(
            entries[0].icon,
            "/home/u/.local/share/delima-win/icons/silver-palace.png"
        );
    }

    #[test]
    fn unpinned_running_windows_resolve_installed_desktop_icons() {
        let apps = vec![
            installed("delima-files", "File Manager", "delima-files"),
            installed("delima-settings", "Settings", "delima-settings"),
            installed("delima-terminal", "Terminal", "delima-terminal"),
        ];
        let taskbar = taskbar_with_apps(
            Vec::new(),
            apps,
            vec![
                window(1, "io.delima.DelimaSettings", 1),
                window(2, "io.delima.DelimaFiles", 1),
                window(3, "dev.delima.Terminal", 1),
            ],
        );
        let entries = taskbar.entries();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].app_id, "delima-settings");
        assert_eq!(entries[0].name, "Settings");
        assert_eq!(entries[0].icon, "delima-settings");
        assert_eq!(entries[1].app_id, "delima-files");
        assert_eq!(entries[1].name, "File Manager");
        assert_eq!(entries[1].icon, "delima-files");
        assert_eq!(entries[2].app_id, "delima-terminal");
        assert_eq!(entries[2].name, "Terminal");
        assert_eq!(entries[2].icon, "delima-terminal");
    }

    #[test]
    fn unknown_windows_get_the_neutral_non_terminal_fallback_icon() {
        let taskbar = taskbar_with_apps(
            Vec::new(),
            vec![installed("firefox", "Firefox", "firefox")],
            vec![window(5, "com.example.Unknown", 1)],
        );
        let entries = taskbar.entries();
        assert_eq!(entries[0].name, "Unknown");
        assert_eq!(entries[0].icon, FALLBACK_WINDOW_ICON);
        assert_ne!(entries[0].icon, "application-x-executable-symbolic");
    }

    #[test]
    fn multi_window_preview_appears_only_above_one_window() {
        let none = taskbar(vec![app("foot", "Foot")], Vec::new()).entries();
        assert!(none[0].preview_items().is_none());
        assert!(!uses_multi_window_preview(&none[0]));
        assert_eq!(multi_window_badge(0), None);
        assert_eq!(multi_window_badge(1), None);

        let one = taskbar(vec![app("foot", "Foot")], vec![window(1, "foot", 1)]).entries();
        assert!(one[0].preview_items().is_none());
        assert!(!uses_multi_window_preview(&one[0]));

        let two = taskbar(
            vec![app("foot", "Foot")],
            vec![window(1, "foot", 1), window(2, "foot", 2)],
        )
        .entries();
        assert!(uses_multi_window_preview(&two[0]));
        assert_eq!(two[0].preview_items().map(|items| items.len()), Some(2));
        assert_eq!(multi_window_badge(2), Some("2".into()));
        assert_eq!(multi_window_badge(9), Some("9".into()));
        assert_eq!(multi_window_badge(10), Some("9+".into()));
    }

    #[test]
    fn preview_items_format_titles_workspaces_and_states() {
        let mut focused = window(1, "foot", 3);
        focused.title = "  Editor\n\twith   spaces  ".into();
        focused.focused = true;
        let mut minimized = window(2, "foot", 1);
        minimized.title = String::new();
        minimized.focused = true;
        minimized.minimized = true;
        minimized.visible = false;
        let entry =
            taskbar(vec![app("foot", "Foot")], vec![focused, minimized]).entries()[0].clone();

        let items = entry.preview_items().expect("two windows preview");
        assert_eq!(items[0].title, "Editor with spaces");
        assert_eq!(items[0].workspace, 3);
        assert_eq!(items[0].workspace_tag, "WS 3");
        assert!(items[0].focused);
        assert!(!items[0].minimized);
        assert_eq!(items[0].state_label, Some("Focused"));

        // Empty titles fall back to the slot name, and a minimized window is
        // never reported as focused even if the raw flag says so.
        assert_eq!(items[1].title, "Foot");
        assert_eq!(items[1].workspace_tag, "WS 1");
        assert!(!items[1].focused);
        assert!(items[1].minimized);
        assert_eq!(items[1].state_label, Some("Minimized"));

        let long = "x".repeat(PREVIEW_TITLE_MAX_CHARS + 8);
        let clamped = format_preview_title(&long, "Foot");
        assert_eq!(clamped.chars().count(), PREVIEW_TITLE_MAX_CHARS + 1);
        assert!(clamped.ends_with('…'));
        assert_eq!(format_preview_title("\n\t", ""), "Window");
        assert_eq!(format_workspace_tag(0), "WS 1");
        assert_eq!(
            preview_state_label(false, false, false),
            Some("Other workspace")
        );
        assert_eq!(preview_state_label(false, false, true), None);
    }

    #[test]
    fn preview_rows_select_focus_and_close_actions_for_their_window() {
        let mut focused = window(7, "foot", 1);
        focused.focused = true;
        let mut minimized = window(8, "foot", 2);
        minimized.minimized = true;
        minimized.visible = false;
        let entry = taskbar(
            vec![app("foot", "Foot")],
            vec![focused, minimized],
        )
        .entries()[0]
            .clone();
        let items = entry.preview_items().expect("multi-window preview");
        assert_eq!(items[0].focus_action(), TaskbarAction::Focus(7));
        assert_eq!(items[0].toggle_action(), TaskbarAction::Minimize(7));
        assert_eq!(items[0].close_action(), TaskbarAction::CloseWindow(7));
        assert_eq!(items[1].focus_action(), TaskbarAction::Focus(8));
        assert_eq!(
            items[1].toggle_action(),
            TaskbarAction::Focus(8),
            "a minimized row restores through focus"
        );
        assert_eq!(items[1].close_action(), TaskbarAction::CloseWindow(8));
        assert_eq!(entry.accessible_label(), "Foot — 2 windows");
        // Single-window slots keep the plain tooltip label.
        let single = taskbar(vec![app("foot", "Foot")], vec![window(9, "foot", 1)]).entries();
        assert_eq!(single[0].accessible_label(), "foot #9\nFoot");
    }

    #[test]
    fn cross_workspace_multi_window_state_and_indicators_stay_accurate() {
        let mut active = window(1, "foot", 1);
        active.focused = true;
        active.visible = true;
        let mut elsewhere = window(2, "foot", 2);
        elsewhere.visible = false;
        let mut minimized = window(3, "foot", 3);
        minimized.minimized = true;
        minimized.visible = false;
        let taskbar = taskbar(
            vec![app("foot", "Foot")],
            vec![active, elsewhere, minimized],
        );
        let entry = taskbar.entries()[0].clone();
        assert!(entry.focused());
        assert!(!entry.minimized());
        assert!(!entry.hidden());
        assert_eq!(taskbar.click("foot"), Some(TaskbarClick::ToggleWindowList));

        let items = entry.preview_items().expect("three windows");
        assert_eq!(items[0].workspace_tag, "WS 1");
        assert_eq!(items[0].state_label, Some("Focused"));
        assert!(items[0].focused);
        assert!(!items[0].minimized);

        assert_eq!(items[1].workspace_tag, "WS 2");
        assert_eq!(items[1].state_label, Some("Other workspace"));
        assert!(!items[1].focused);
        assert!(!items[1].minimized);

        assert_eq!(items[2].workspace_tag, "WS 3");
        assert_eq!(items[2].state_label, Some("Minimized"));
        assert!(!items[2].focused);
        assert!(items[2].minimized);
    }

    #[test]
    fn bring_here_target_prefers_focused_or_visible_off_workspace_window() {
        let same_ws = window(1, "foot", 2);
        let tb = taskbar(vec![app("foot", "Foot")], vec![same_ws]);
        assert_eq!(bring_here_target(&tb.entries()[0], 2), None);
        assert_eq!(bring_here_target(&tb.entries()[0], 1), Some(1));

        let mut min_ws1 = window(10, "foot", 1);
        min_ws1.minimized = true;
        min_ws1.visible = false;
        let vis_ws1 = window(11, "foot", 1);
        let cur_ws2 = window(12, "foot", 2);
        let tb = taskbar(vec![app("foot", "Foot")], vec![min_ws1, vis_ws1, cur_ws2]);
        assert_eq!(bring_here_target(&tb.entries()[0], 2), Some(11));

        let mut focused_ws3 = window(13, "foot", 3);
        focused_ws3.focused = true;
        let vis_ws1_b = window(14, "foot", 1);
        let tb = taskbar(
            vec![app("foot", "Foot")],
            vec![vis_ws1_b, focused_ws3],
        );
        assert_eq!(bring_here_target(&tb.entries()[0], 2), Some(13));
    }
}
