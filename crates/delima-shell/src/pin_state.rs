//! Session-level shell model: pinned launchers, hidden apps, workspaces and
//! the active workspace.
//!
//! UI code subscribes to changes; the model itself is GTK-free so its rules
//! (pin ordering, dedupe, workspace bounds) are unit-tested directly.
//!
//! The pinned list is persisted atomically (temp file + `sync_all` + rename) to
//! `$XDG_CONFIG_HOME/delima/pins.conf`, so a reboot or a shell restart keeps the
//! user's panel exactly as they arranged it.

use std::cell::RefCell;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};

use crate::desktop_apps::DesktopApp;

/// Resolves `pins.conf` from the environment values it depends on.
///
/// Split out from [`pins_file_path`] so the precedence (`DELIMA_PINS_FILE`
/// override, then `XDG_CONFIG_HOME`, then `$HOME/.config`) is testable without
/// mutating the process environment, which edition 2024 makes unsafe.
fn pins_path_from(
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
        .join("pins.conf")
}

/// The pinned-apps file: `DELIMA_PINS_FILE` wins so tests (and a nested
/// session) can redirect persistence without touching the user's config.
#[must_use]
pub fn pins_file_path() -> PathBuf {
    pins_path_from(
        std::env::var_os("DELIMA_PINS_FILE"),
        std::env::var_os("XDG_CONFIG_HOME"),
        std::env::var_os("HOME"),
    )
}

/// Parses a `pins.conf` body into pin ids (one per line, `#` comments
/// ignored), dropping duplicates and capping at [`PinState::MAX_PINNED`].
#[must_use]
pub fn parse_pin_ids(text: &str) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if ids.len() >= PinState::MAX_PINNED {
            break;
        }
        if !ids.iter().any(|id| id == line) {
            ids.push(line.to_string());
        }
    }
    ids
}

/// Serializes the pinned apps, one desktop id per line.
#[must_use]
pub fn serialize_pins(pinned: &[DesktopApp]) -> String {
    let mut out = String::new();
    for app in pinned.iter().take(PinState::MAX_PINNED) {
        out.push_str(&app.id);
        out.push('\n');
    }
    out
}

/// Writes `pins.conf` atomically: the body lands in a sibling temp file that is
/// flushed to disk, then a rename replaces the real file, so a crash can never
/// leave a truncated pin list behind.
pub fn save_pins(path: &Path, pinned: &[DesktopApp]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("create {}: {error}", parent.display()))?;
    }
    let temp = path.with_extension("conf.tmp");
    {
        let mut file = std::fs::File::create(&temp)
            .map_err(|error| format!("create {}: {error}", temp.display()))?;
        file.write_all(serialize_pins(pinned).as_bytes())
            .map_err(|error| format!("write {}: {error}", temp.display()))?;
        file.sync_all()
            .map_err(|error| format!("sync {}: {error}", temp.display()))?;
    }
    std::fs::rename(&temp, path).map_err(|error| format!("rename {}: {error}", path.display()))
}

/// Reads the persisted pins and resolves their ids against `apps`.
///
/// `None` means the file does not exist yet, which is the only case where the
/// caller seeds its defaults. An existing file whose ids no longer resolve
/// yields an empty list on purpose: the user unpinned everything, or the apps
/// were uninstalled, and resurrecting defaults would undo that.
#[must_use]
pub fn load_pins(path: &Path, apps: &[DesktopApp]) -> Option<Vec<DesktopApp>> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut pinned: Vec<DesktopApp> = Vec::new();
    for id in parse_pin_ids(&text) {
        if let Some(app) = apps.iter().find(|app| app.id == id) {
            pinned.push(app.clone());
        }
    }
    Some(pinned)
}

struct PinInner {
    pinned: RefCell<Vec<DesktopApp>>,
    workspace: RefCell<usize>,
    workspace_count: RefCell<usize>,
    /// Where the pinned list is persisted; `None` keeps the model in memory
    /// only (unit tests, and the preview surfaces built around a stub).
    path: Option<PathBuf>,
    listeners: RefCell<Vec<Box<dyn Fn()>>>,
    /// Listeners that only care about the pinned list, not workspace changes.
    pin_listeners: RefCell<Vec<Box<dyn Fn()>>>,
}

/// Shared pin/workspace state.
#[derive(Clone)]
pub struct PinState {
    inner: Rc<PinInner>,
}

impl PinState {
    /// Maximum pinned entries (the panel shows seven).
    pub const MAX_PINNED: usize = 7;
    /// Workspaces a fresh session exposes (matches the compositor).
    pub const WORKSPACES: usize = 4;
    /// A session always keeps at least four workspaces.
    pub const MIN_WORKSPACES: usize = 4;
    /// Upper bound on workspaces.
    pub const MAX_WORKSPACES: usize = 9;

    /// In-memory pins, nothing persisted.
    ///
    /// Test-only: every real shell loads or seeds `pins.conf`, so an unpinned
    /// in-memory model would be a way to silently lose the user's panel.
    #[cfg(test)]
    pub fn new(initial: Vec<DesktopApp>) -> Self {
        Self::build(initial, None)
    }

    /// Loads `path`, resolving its ids against `apps`.
    ///
    /// A missing file seeds `fallback` and writes it immediately, so the first
    /// later pin change has a file to update; an existing file is authoritative
    /// even when it lists nothing.
    pub fn load(path: PathBuf, apps: &[DesktopApp], fallback: Vec<DesktopApp>) -> Self {
        let (pinned, existed) = match load_pins(&path, apps) {
            Some(pinned) => (pinned, true),
            None => (fallback, false),
        };
        let state = Self::build(pinned, Some(path));
        if !existed {
            state.persist();
        }
        state
    }

    fn build(initial: Vec<DesktopApp>, path: Option<PathBuf>) -> Self {
        let mut pinned: Vec<DesktopApp> = Vec::new();
        for app in initial {
            if pinned.len() >= Self::MAX_PINNED {
                break;
            }
            if !pinned.iter().any(|existing| existing.id == app.id) {
                pinned.push(app);
            }
        }
        Self {
            inner: Rc::new(PinInner {
                pinned: RefCell::new(pinned),
                workspace: RefCell::new(0),
                workspace_count: RefCell::new(Self::WORKSPACES),
                path,
                listeners: RefCell::new(Vec::new()),
                pin_listeners: RefCell::new(Vec::new()),
            }),
        }
    }

    pub fn pinned(&self) -> Vec<DesktopApp> {
        self.inner.pinned.borrow().clone()
    }

    pub fn is_pinned(&self, id: &str) -> bool {
        self.inner.pinned.borrow().iter().any(|app| app.id == id)
    }

    /// Pins or unpins an app. Returns whether it is pinned afterwards.
    ///
    /// A refused pin (the panel is already full) changes nothing: no notify,
    /// no disk write, so the menus can report the bound instead of pretending.
    pub fn toggle_pin(&self, app: &DesktopApp) -> bool {
        let changed = {
            let mut pinned = self.inner.pinned.borrow_mut();
            if let Some(index) = pinned.iter().position(|existing| existing.id == app.id) {
                pinned.remove(index);
                true
            } else if pinned.len() < Self::MAX_PINNED {
                pinned.push(app.clone());
                true
            } else {
                false
            }
        };
        if changed {
            self.persist();
            self.notify_pins();
        }
        self.is_pinned(&app.id)
    }

    pub fn workspace(&self) -> usize {
        *self.inner.workspace.borrow()
    }

    pub fn workspace_count(&self) -> usize {
        *self.inner.workspace_count.borrow()
    }

    /// Switches workspace, clamped to the valid range.
    pub fn set_workspace(&self, index: usize) {
        let clamped = index.min(self.workspace_count().saturating_sub(1));
        if *self.inner.workspace.borrow() == clamped {
            return;
        }
        *self.inner.workspace.borrow_mut() = clamped;
        self.notify();
    }

    /// Adds a workspace (bounded). Returns whether the set grew.
    pub fn add_workspace(&self) -> bool {
        let mut count = self.inner.workspace_count.borrow_mut();
        if *count >= Self::MAX_WORKSPACES {
            return false;
        }
        *count += 1;
        drop(count);
        self.notify();
        true
    }

    /// Removes the workspace at `index`, keeping at least one.
    ///
    /// Returns the removed index, or `None` when the removal is refused. The
    /// compositor migrates the windows that lived there and broadcasts the
    /// authoritative workspace count; live shells therefore wait for that
    /// broadcast instead of treating this local fallback as success.
    pub fn remove_workspace(&self, index: usize) -> Option<usize> {
        let count = self.workspace_count();
        if count <= Self::MIN_WORKSPACES || index >= count {
            return None;
        }
        *self.inner.workspace_count.borrow_mut() = count - 1;
        // Keep the active workspace on a slot that still exists.
        let active = self.workspace();
        if active >= index {
            let next = active.saturating_sub(1).min(count - 2);
            *self.inner.workspace.borrow_mut() = next;
        }
        self.notify();
        Some(index)
    }

    /// Adopts the compositor's workspace count (the authoritative value).
    pub fn set_workspace_count(&self, count: usize) {
        let count = count.clamp(Self::MIN_WORKSPACES, Self::MAX_WORKSPACES);
        if *self.inner.workspace_count.borrow() == count {
            return;
        }
        *self.inner.workspace_count.borrow_mut() = count;
        let active = self.workspace().min(count - 1);
        *self.inner.workspace.borrow_mut() = active;
        self.notify();
    }

    pub fn connect_changed(&self, listener: impl Fn() + 'static) {
        self.inner.listeners.borrow_mut().push(Box::new(listener));
    }

    /// Subscribes to pin-list changes only.
    ///
    /// Workspace traffic (every scroll-pan tick) also fires
    /// [`Self::connect_changed`], and the panel must not rebuild its taskbar for
    /// that: these listeners run only when a pin is added or removed.
    pub fn connect_pins_changed(&self, listener: impl Fn() + 'static) {
        self.inner
            .pin_listeners
            .borrow_mut()
            .push(Box::new(listener));
    }

    pub fn downgrade(&self) -> WeakPinState {
        WeakPinState(Rc::downgrade(&self.inner))
    }

    fn notify(&self) {
        for listener in self.inner.listeners.borrow().iter() {
            listener();
        }
    }

    fn notify_pins(&self) {
        self.notify();
        for listener in self.inner.pin_listeners.borrow().iter() {
            listener();
        }
    }

    /// Mirrors the pinned list to `pins.conf`, when this model is persistent.
    fn persist(&self) {
        let Some(path) = self.inner.path.as_ref() else {
            return;
        };
        let pinned = self.inner.pinned.borrow();
        if let Err(error) = save_pins(path, &pinned) {
            eprintln!("delima-shell: saving pins.conf: {error}");
        }
    }
}

/// Non-owning handle handed to listeners.
#[derive(Clone)]
pub struct WeakPinState(Weak<PinInner>);

impl WeakPinState {
    pub fn upgrade(&self) -> Option<PinState> {
        self.0.upgrade().map(|inner| PinState { inner })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(id: &str) -> DesktopApp {
        DesktopApp {
            id: id.into(),
            name: id.into(),
            icon: "application-x-executable-symbolic".into(),
            exec: id.into(),
            wm_class: None,
        }
    }

    #[test]
    fn starts_with_deduped_pins() {
        let state = PinState::new(vec![app("a"), app("a"), app("b")]);
        assert_eq!(state.pinned().len(), 2);
        assert!(state.is_pinned("a"));
    }

    #[test]
    fn toggles_pins_round_trip() {
        let state = PinState::new(vec![app("a")]);
        assert!(state.toggle_pin(&app("b")));
        assert!(state.is_pinned("b"));
        assert!(!state.toggle_pin(&app("b")));
        assert!(!state.is_pinned("b"));
    }

    #[test]
    fn caps_pinned_entries() {
        let state = PinState::new(Vec::new());
        for index in 0..PinState::MAX_PINNED + 3 {
            state.toggle_pin(&app(&format!("app{index}")));
        }
        assert_eq!(state.pinned().len(), PinState::MAX_PINNED);
    }

    #[test]
    fn workspaces_can_be_added_and_removed_within_bounds() {
        assert_eq!(PinState::WORKSPACES, 4);
        assert_eq!(PinState::MIN_WORKSPACES, 4);
        let state = PinState::new(Vec::new());
        assert_eq!(state.workspace_count(), PinState::WORKSPACES);

        // Cannot shrink below MIN_WORKSPACES = 4.
        assert_eq!(state.remove_workspace(0), None);
        assert_eq!(state.workspace_count(), PinState::MIN_WORKSPACES);

        assert!(state.add_workspace());
        assert_eq!(state.workspace_count(), PinState::WORKSPACES + 1);

        assert_eq!(state.remove_workspace(1), Some(1));
        assert_eq!(state.workspace_count(), PinState::WORKSPACES);

        // Out-of-range removals are refused.
        assert_eq!(state.remove_workspace(9), None);

        assert_eq!(state.remove_workspace(0), None);
        assert_eq!(state.workspace_count(), PinState::MIN_WORKSPACES);
        assert_eq!(state.workspace(), 0);
    }

    #[test]
    fn removing_a_workspace_keeps_the_active_slot_valid() {
        let state = PinState::new(Vec::new());
        assert!(state.add_workspace());
        state.set_workspace(4);
        assert_eq!(state.remove_workspace(1), Some(1));
        assert_eq!(state.workspace(), 3);

        assert!(state.add_workspace());
        state.set_workspace(0);
        assert_eq!(state.remove_workspace(0), Some(0));
        assert_eq!(state.workspace(), 0);
    }

    #[test]
    fn adopting_the_compositor_count_clamps_the_active_slot() {
        let state = PinState::new(Vec::new());
        assert!(state.add_workspace());
        state.set_workspace(4);
        state.set_workspace_count(4);
        assert_eq!(state.workspace_count(), 4);
        assert_eq!(state.workspace(), 3);

        // Bounds are enforced in both directions.
        state.set_workspace_count(0);
        assert_eq!(state.workspace_count(), PinState::MIN_WORKSPACES);
        state.set_workspace_count(99);
        assert_eq!(state.workspace_count(), PinState::MAX_WORKSPACES);
    }

    #[test]
    fn workspace_switching_clamps_and_notifies() {
        let state = PinState::new(Vec::new());
        let hits = Rc::new(std::cell::Cell::new(0));
        let hits_clone = hits.clone();
        state.connect_changed(move || hits_clone.set(hits_clone.get() + 1));

        state.set_workspace(2);
        assert_eq!(state.workspace(), 2);
        assert_eq!(hits.get(), 1);

        // Same workspace: no notification.
        state.set_workspace(2);
        assert_eq!(hits.get(), 1);

        // Out of range clamps.
        state.set_workspace(99);
        assert_eq!(state.workspace(), PinState::WORKSPACES - 1);

        state.add_workspace();
        assert_eq!(state.workspace_count(), PinState::WORKSPACES + 1);
    }

    #[test]
    fn weak_handle_observes_state() {
        let state = PinState::new(vec![app("a")]);
        let weak = state.downgrade();
        state.toggle_pin(&app("b"));
        assert_eq!(weak.upgrade().unwrap().pinned().len(), 2);
        drop(state);
        assert!(weak.upgrade().is_none());
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("delima-pins-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("pins.conf")
    }

    #[test]
    fn pins_path_precedence_is_override_then_xdg_then_home() {
        use std::ffi::OsString;
        assert_eq!(
            pins_path_from(Some(OsString::from("/tmp/p.conf")), None, None),
            PathBuf::from("/tmp/p.conf")
        );
        assert_eq!(
            pins_path_from(
                None,
                Some(OsString::from("/xdg")),
                Some(OsString::from("/home/u"))
            ),
            PathBuf::from("/xdg/delima/pins.conf")
        );
        assert_eq!(
            pins_path_from(None, None, Some(OsString::from("/home/u"))),
            PathBuf::from("/home/u/.config/delima/pins.conf")
        );
        assert_eq!(
            pins_path_from(None, None, None),
            PathBuf::from("./delima/pins.conf")
        );
    }

    #[test]
    fn pin_ids_parse_dedupes_and_caps() {
        assert_eq!(
            parse_pin_ids("# comment\nfirefox\n\nfirefox\ncode\n"),
            ["firefox", "code"]
        );
        let body: String = (0..PinState::MAX_PINNED + 4)
            .map(|index| format!("app{index}\n"))
            .collect();
        assert_eq!(parse_pin_ids(&body).len(), PinState::MAX_PINNED);
    }

    #[test]
    fn pins_round_trip_atomically_through_pins_conf() {
        let path = scratch("round-trip");
        let apps = vec![app("firefox"), app("code"), app("nautilus")];
        // Missing file: the fallback seeds and is written immediately.
        let state = PinState::load(path.clone(), &apps, vec![app("firefox"), app("code")]);
        assert_eq!(state.pinned().len(), 2);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "firefox\ncode\n",
            "the seed lands on disk so the next pin change has a file"
        );

        assert!(state.toggle_pin(&app("nautilus")));
        assert!(!state.toggle_pin(&app("code")));
        assert_eq!(serialize_pins(&state.pinned()), "firefox\nnautilus\n");

        // A restart resolves the persisted ids back to installed entries.
        let reloaded = PinState::load(path.clone(), &apps, vec![app("firefox")]);
        assert_eq!(
            reloaded
                .pinned()
                .iter()
                .map(|app| app.id.as_str())
                .collect::<Vec<_>>(),
            ["firefox", "nautilus"]
        );

        // Atomic write leaves no temp file behind.
        assert!(!path.with_extension("conf.tmp").exists());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn an_existing_empty_file_is_authoritative() {
        // Unpinning everything must survive a restart: the defaults are only a
        // seed for the first run, never a resurrection.
        let path = scratch("empty");
        std::fs::write(&path, "").unwrap();
        let state = PinState::load(path.clone(), &[app("firefox")], vec![app("firefox")]);
        assert!(state.pinned().is_empty());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn uninstalled_ids_are_dropped_and_the_cap_holds() {
        let path = scratch("resolve");
        let body: String = (0..PinState::MAX_PINNED + 3)
            .map(|index| format!("kept{index}\n"))
            .collect::<String>()
            + "ghost\n";
        std::fs::write(&path, body).unwrap();
        let apps: Vec<DesktopApp> = (0..PinState::MAX_PINNED + 3)
            .map(|index| app(&format!("kept{index}")))
            .collect();
        let state = PinState::load(path.clone(), &apps, vec![app("seeded")]);
        assert_eq!(state.pinned().len(), PinState::MAX_PINNED);
        assert!(!state.is_pinned("ghost"));
        assert!(!state.is_pinned("seeded"), "the fallback is not merged in");

        // The bound refuses an eighth pin without touching the file.
        let before = std::fs::read_to_string(&path).unwrap();
        assert!(!state.toggle_pin(&app("extra")));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn pin_listeners_ignore_workspace_traffic() {
        let state = PinState::new(Vec::new());
        let pin_hits = Rc::new(std::cell::Cell::new(0));
        let all_hits = Rc::new(std::cell::Cell::new(0));
        {
            let pin_hits = pin_hits.clone();
            state.connect_pins_changed(move || pin_hits.set(pin_hits.get() + 1));
        }
        {
            let all_hits = all_hits.clone();
            state.connect_changed(move || all_hits.set(all_hits.get() + 1));
        }

        state.set_workspace(2);
        assert_eq!(
            pin_hits.get(),
            0,
            "a workspace switch must not rebuild the taskbar"
        );
        assert_eq!(all_hits.get(), 1);

        state.toggle_pin(&app("firefox"));
        assert_eq!(pin_hits.get(), 1);
        assert_eq!(all_hits.get(), 2);

        // A refused pin is silent on both channels.
        let full = PinState::new(Vec::new());
        let hits = Rc::new(std::cell::Cell::new(0));
        {
            let hits = hits.clone();
            full.connect_pins_changed(move || hits.set(hits.get() + 1));
        }
        for index in 0..PinState::MAX_PINNED {
            full.toggle_pin(&app(&format!("app{index}")));
        }
        let seen = hits.get();
        assert!(!full.toggle_pin(&app("overflow")));
        assert_eq!(hits.get(), seen, "a full panel must not notify");
    }
}
