//! Persistent Start-canvas store: pinned groups, tile sizes and hidden apps.
//!
//! Separate from [`crate::pin_state::PinState`], which stays exclusively the
//! Bottom Panel's seven-slot model. This store owns the `Super` overview's
//! Windows-8.1-style Start canvas: named groups of `Compact`/`Wide` tiles and
//! the launch-wide hidden-apps list, persisted atomically (temp file + rename)
//! to `$XDG_CONFIG_HOME/delima/launcher.conf`.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use crate::desktop_apps::DesktopApp;

/// Directory under `$XDG_CONFIG_HOME` (default `$HOME/.config`) holding the
/// launcher config.
fn config_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .map(|root| root.join("delima"))
}

/// Resolves the config file path: `DELIMA_LAUNCHER_CONFIG` wins, so tests can
/// redirect persistence without touching the user's real config.
#[must_use]
pub fn launcher_config_path() -> PathBuf {
    if let Some(path) = std::env::var_os("DELIMA_LAUNCHER_CONFIG") {
        return PathBuf::from(path);
    }
    config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("launcher.conf")
}

/// Start tile size inside a group: a compact icon tile or a featured wide card.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum TileSize {
    /// Icon + name, one grid cell.
    #[default]
    Compact,
    /// Wider calm card with icon, title and an exec subtitle.
    Wide,
}

impl TileSize {
    /// Parses the persisted representation.
    #[must_use]
    pub fn parse(value: &str) -> Self {
        if value.eq_ignore_ascii_case("wide") {
            Self::Wide
        } else {
            Self::Compact
        }
    }

    /// The persisted representation.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Compact => "compact",
            Self::Wide => "wide",
        }
    }
}

/// One named Start group (Windows 8.1 pinned-group analogue).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StartGroup {
    /// Stable identity, so renames survive a round trip without breaking
    /// references.
    pub id: String,
    /// Display name ("Pinned", "Work", …).
    pub name: String,
    /// Items in display order; duplicates by `app_id` are not possible.
    pub items: Vec<(String, TileSize)>,
}

/// Persisted launcher state.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct LauncherConfig {
    /// Desktop IDs hidden from the launcher everywhere; persisted so hidden
    /// apps stay hidden across restarts.
    pub hidden_apps: Vec<String>,
    /// Named Start groups in display order.
    pub groups: Vec<StartGroup>,
}

impl LauncherConfig {
    /// Finds the group holding `app_id`, if any.
    #[must_use]
    pub fn group_of(&self, app_id: &str) -> Option<&StartGroup> {
        self.groups
            .iter()
            .find(|group| group.items.iter().any(|(id, _)| id == app_id))
    }

    /// Finds the tile size of `app_id`, if it is pinned to Start.
    #[must_use]
    pub fn tile_size(&self, app_id: &str) -> Option<TileSize> {
        for group in &self.groups {
            for (id, size) in &group.items {
                if id == app_id {
                    return Some(*size);
                }
            }
        }
        None
    }

    /// Parses one `launcher.conf` body.
    ///
    /// Format (ini-like, one section per group):
    ///
    /// ```text
    /// hidden = firefox;game.desktop
    /// [group:Pinned]
    /// firefox = compact
    /// org.gnome.Nautilus = wide
    /// ```
    #[must_use]
    pub fn parse(text: &str) -> Self {
        let mut config = LauncherConfig::default();
        let mut current: Option<usize> = None;
        for raw in text.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some(body) = line.strip_prefix("[group:") {
                let name = body.trim_end_matches(']').trim().to_string();
                let id = format!("g{}", config.groups.len());
                config.groups.push(StartGroup {
                    id,
                    name,
                    items: Vec::new(),
                });
                current = Some(config.groups.len() - 1);
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let (key, value) = (key.trim(), value.trim());
            if key == "hidden" {
                for id in value.split(';') {
                    let id = id.trim();
                    if !id.is_empty() && !config.hidden_apps.iter().any(|existing| existing == id) {
                        config.hidden_apps.push(id.to_string());
                    }
                }
            } else if let Some(index) = current {
                config.groups[index]
                    .items
                    .push((key.to_string(), TileSize::parse(value)));
            }
        }
        config
    }

    /// Serializes back to the on-disk format (round-trip stable).
    #[must_use]
    pub fn serialize(&self) -> String {
        let mut out = String::new();
        if !self.hidden_apps.is_empty() {
            out.push_str("hidden = ");
            out.push_str(&self.hidden_apps.join(";"));
            out.push('\n');
        }
        for group in &self.groups {
            out.push_str(&format!("[group:{}]\n", group.name));
            for (id, size) in &group.items {
                out.push_str(&format!("{id} = {}\n", size.as_str()));
            }
        }
        out
    }

    /// Loads from disk; a missing file yields `None` (the caller seeds).
    #[must_use]
    pub fn load_from(path: &Path) -> Option<Self> {
        let text = std::fs::read_to_string(path).ok()?;
        Some(Self::parse(&text))
    }

    /// Writes atomically: content first lands in a sibling temp file, then a
    /// rename replaces the config, so a crash never truncates it.
    pub fn save_to(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("create {}: {error}", parent.display()))?;
        }
        let temp = path.with_extension("conf.tmp");
        std::fs::write(&temp, self.serialize())
            .map_err(|error| format!("write {}: {error}", temp.display()))?;
        std::fs::rename(&temp, path)
            .map_err(|error| format!("rename {}: {error}", path.display()))?;
        Ok(())
    }

    /// Seeds a fresh config from the installed apps: one default `"Pinned"`
    /// group with the first few launchables, nothing hidden.
    ///
    /// Prefers a well-known starter set before falling back to alphabetical
    /// order, and keeps at most `SEED_ITEMS` initial tiles.
    #[must_use]
    pub fn seed(apps: &[DesktopApp]) -> Self {
        const SEED_ITEMS: usize = 8;
        let preferred = [
            "firefox",
            "org.gnome.Nautilus",
            "org.gnome.Terminal",
            "code",
            "org.gnome.TextEditor",
            "delima-settings",
        ];
        let mut items: Vec<(String, TileSize)> = Vec::new();
        for id in preferred {
            if items.len() >= SEED_ITEMS {
                break;
            }
            if let Some(app) = apps.iter().find(|app| app.id.eq_ignore_ascii_case(id))
                && !items.iter().any(|(existing, _)| existing == &app.id)
            {
                items.push((app.id.clone(), TileSize::Compact));
            }
        }
        for app in apps {
            if items.len() >= SEED_ITEMS {
                break;
            }
            if !items.iter().any(|(existing, _)| existing == &app.id) {
                items.push((app.id.clone(), TileSize::Compact));
            }
        }
        Self {
            hidden_apps: Vec::new(),
            groups: vec![StartGroup {
                id: "g0".to_string(),
                name: "Pinned".to_string(),
                items,
            }],
        }
    }
}

/// Shared, GTK-free launcher state with change notification, like `PinState`.
#[derive(Clone)]
pub struct LauncherStore {
    inner: Rc<RefCell<LauncherInner>>,
}

struct LauncherInner {
    config: LauncherConfig,
    path: PathBuf,
    listeners: Vec<Box<dyn Fn()>>,
}

impl LauncherStore {
    /// Loads or seeds the config at `path` (missing file seeds from `apps`).
    ///
    /// Pure regarding GTK; `notify` fires only for mutations.
    pub fn load(path: PathBuf, apps: &[DesktopApp]) -> Self {
        let config = LauncherConfig::load_from(&path).unwrap_or_else(|| {
            let seeded = LauncherConfig::seed(apps);
            // Persist the seed immediately so the file exists before the first
            // mutation and later loads see the same layout.
            if let Err(error) = seeded.save_to(&path) {
                eprintln!("delima-shell: seeding launcher.conf: {error}");
            }
            seeded
        });
        Self {
            inner: Rc::new(RefCell::new(LauncherInner {
                config,
                path,
                listeners: Vec::new(),
            })),
        }
    }

    /// The current config snapshot.
    #[must_use]
    pub fn config(&self) -> LauncherConfig {
        self.inner.borrow().config.clone()
    }

    /// Whether `app_id` is hidden from the launcher.
    #[must_use]
    pub fn is_hidden(&self, app_id: &str) -> bool {
        self.inner
            .borrow()
            .config
            .hidden_apps
            .iter()
            .any(|id| id == app_id)
    }

    /// Sets `app_id`'s hidden state and persists.
    pub fn set_hidden(&self, app_id: &str, hidden: bool) {
        {
            let mut inner = self.inner.borrow_mut();
            let ids = &mut inner.config.hidden_apps;
            if hidden {
                if !ids.iter().any(|id| id == app_id) {
                    ids.push(app_id.to_string());
                } else {
                    return;
                }
            } else if !ids.iter().any(|id| id == app_id) {
                return;
            } else {
                ids.retain(|id| id != app_id);
            }
        }
        self.persist();
        self.notify();
    }

    /// Sets the tile size of an existing Start item and persists.
    pub fn set_tile_size(&self, app_id: &str, size: TileSize) {
        {
            let mut inner = self.inner.borrow_mut();
            for group in &mut inner.config.groups {
                for (id, tile) in &mut group.items {
                    if id == app_id {
                        if *tile == size {
                            return;
                        }
                        *tile = size;
                    }
                }
            }
        }
        self.persist();
        self.notify();
    }

    /// Pins `app_id` to a Start group (append, `Compact`) and persists.
    /// Returns whether the pin happened.
    pub fn pin_to_group(&self, group_id: &str, app_id: &str) -> bool {
        let pinned = {
            let mut inner = self.inner.borrow_mut();
            let Some(group) = inner
                .config
                .groups
                .iter_mut()
                .find(|group| group.id == group_id)
            else {
                return false;
            };
            if group.items.iter().any(|(id, _)| id == app_id) {
                false
            } else {
                group.items.push((app_id.to_string(), TileSize::Compact));
                true
            }
        };
        if pinned {
            self.persist();
            self.notify();
        }
        pinned
    }

    /// Unpins `app_id` from whichever group holds it. Returns whether it was.
    pub fn unpin_from_groups(&self, app_id: &str) -> bool {
        let removed = {
            let mut inner = self.inner.borrow_mut();
            let mut removed = false;
            for group in &mut inner.config.groups {
                let before = group.items.len();
                group.items.retain(|(id, _)| id != app_id);
                removed |= group.items.len() != before;
            }
            removed
        };
        if removed {
            self.persist();
            self.notify();
        }
        removed
    }

    /// Renames a group and persists.
    pub fn rename_group(&self, group_id: &str, name: &str) {
        let renamed = {
            let mut inner = self.inner.borrow_mut();
            let Some(group) = inner
                .config
                .groups
                .iter_mut()
                .find(|group| group.id == group_id)
            else {
                return;
            };
            if group.name == name {
                return;
            }
            group.name = name.to_string();
            true
        };
        if renamed {
            self.persist();
            self.notify();
        }
    }

    /// Adds an empty group. Returns its id.
    pub fn add_group(&self, name: &str) -> Option<String> {
        let id = {
            let mut inner = self.inner.borrow_mut();
            let id = format!("g{}", inner.config.groups.len());
            inner.config.groups.push(StartGroup {
                id: id.clone(),
                name: name.to_string(),
                items: Vec::new(),
            });
            id
        };
        self.persist();
        self.notify();
        Some(id)
    }

    /// Removes a group (with its pins). Returns whether it existed.
    pub fn remove_group(&self, group_id: &str) -> bool {
        let removed = {
            let mut inner = self.inner.borrow_mut();
            let before = inner.config.groups.len();
            inner.config.groups.retain(|group| group.id != group_id);
            inner.config.groups.len() != before
        };
        if removed {
            self.persist();
            self.notify();
        }
        removed
    }

    /// Replaces the whole config (used by the Edit pane's batched updates).
    pub fn replace(&self, config: LauncherConfig) {
        self.inner.borrow_mut().config = config;
        self.persist();
        self.notify();
    }

    fn persist(&self) {
        let inner = self.inner.borrow();
        if let Err(error) = inner.config.save_to(&inner.path) {
            eprintln!("delima-shell: saving launcher.conf: {error}");
        }
    }

    /// Subscribes to mutations. The latest listener clones are cheap.
    pub fn connect_changed(&self, listener: impl Fn() + 'static) {
        self.inner.borrow_mut().listeners.push(Box::new(listener));
    }

    fn notify(&self) {
        for listener in self.inner.borrow().listeners.iter() {
            listener();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(id: &str) -> DesktopApp {
        DesktopApp {
            name: id.to_string(),
            icon: String::new(),
            exec: id.to_string(),
            id: id.to_string(),
            wm_class: None,
        }
    }

    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("delima-launcher-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("launcher.conf")
    }

    #[test]
    fn tile_size_round_trips() {
        assert_eq!(TileSize::parse("wide"), TileSize::Wide);
        assert_eq!(TileSize::parse("COMPACT"), TileSize::Compact);
        assert_eq!(TileSize::parse("junk"), TileSize::Compact);
        assert_eq!(TileSize::Wide.as_str(), "wide");
    }

    #[test]
    fn parse_and_serialize_round_trip() {
        let text = "hidden = firefox;game.desktop\n[group:Pinned]\nfirefox = compact\nnautilus = wide\n[group:Work]\ncode = compact\n";
        let config = LauncherConfig::parse(text);
        assert_eq!(config.hidden_apps, vec!["firefox", "game.desktop"]);
        assert_eq!(config.groups.len(), 2);
        assert_eq!(config.groups[0].name, "Pinned");
        assert_eq!(
            config.groups[0].items,
            vec![
                ("firefox".to_string(), TileSize::Compact),
                ("nautilus".to_string(), TileSize::Wide)
            ]
        );
        assert_eq!(config.groups[1].name, "Work");
        assert_eq!(LauncherConfig::parse(&config.serialize()), config);
    }

    #[test]
    fn parse_tolerates_missing_groups_and_duplicates_hidden() {
        let config = LauncherConfig::parse("hidden = a;a\nstray = line\n");
        assert_eq!(config.hidden_apps, vec!["a"]);
        assert!(config.groups.is_empty());
    }

    #[test]
    fn group_lookup_and_tile_size() {
        let config = LauncherConfig::parse("[group:Pinned]\nfirefox = wide\n");
        assert_eq!(config.tile_size("firefox"), Some(TileSize::Wide));
        assert_eq!(config.tile_size("absent"), None);
        assert_eq!(
            config.group_of("firefox").map(|g| g.name.as_str()),
            Some("Pinned")
        );
    }

    #[test]
    fn seeds_a_pinned_group_from_available_apps() {
        let apps = vec![app("firefox"), app("org.gnome.Nautilus"), app("zshell")];
        let config = LauncherConfig::seed(&apps);
        assert!(config.hidden_apps.is_empty());
        assert_eq!(config.groups.len(), 1);
        assert_eq!(config.groups[0].name, "Pinned");
        assert_eq!(
            config.groups[0].items,
            vec![
                ("firefox".to_string(), TileSize::Compact),
                ("org.gnome.Nautilus".to_string(), TileSize::Compact),
                ("zshell".to_string(), TileSize::Compact),
            ]
        );
    }

    #[test]
    fn seeding_caps_initial_items() {
        let apps: Vec<DesktopApp> = (0..20).map(|index| app(&format!("app{index}"))).collect();
        let config = LauncherConfig::seed(&apps);
        assert_eq!(config.groups[0].items.len(), 8);
    }

    #[test]
    fn seeding_survives_no_apps() {
        let config = LauncherConfig::seed(&[]);
        assert_eq!(config.groups.len(), 1);
        assert!(config.groups[0].items.is_empty());
    }

    #[test]
    fn atomic_save_and_load_round_trip() {
        let path = scratch("round-trip");
        let apps = vec![app("firefox"), app("nautilus")];
        let store = LauncherStore::load(path.clone(), &apps);
        assert_eq!(store.config().groups[0].name, "Pinned");
        store.set_hidden("nautilus", true);
        store.set_tile_size("firefox", TileSize::Wide);

        let reloaded = LauncherStore::load(path.clone(), &apps).config();
        assert_eq!(reloaded.hidden_apps, vec!["nautilus"]);
        assert_eq!(reloaded.tile_size("firefox"), Some(TileSize::Wide));
        // No temp file left behind by the atomic rename.
        assert!(!path.with_extension("conf.tmp").exists());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn hidden_toggles_and_notifies() {
        let path = scratch("hidden");
        let store = LauncherStore::load(path.clone(), &[app("firefox")]);
        let seen = Rc::new(RefCell::new(0));
        {
            let seen = seen.clone();
            store.connect_changed(move || *seen.borrow_mut() += 1);
        }
        assert!(!store.is_hidden("firefox"));
        store.set_hidden("firefox", true);
        assert!(store.is_hidden("firefox"));
        store.set_hidden("firefox", true); // idempotent, no extra notify
        assert_eq!(*seen.borrow(), 1);
        store.set_hidden("firefox", false);
        assert!(!store.is_hidden("firefox"));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn group_add_rename_remove_and_pin_round_trip() {
        let path = scratch("groups");
        let apps = vec![app("firefox"), app("code")];
        let store = LauncherStore::load(path.clone(), &apps);
        let work = store.add_group("Work").unwrap();
        assert!(store.pin_to_group(&work, "code"));
        assert!(!store.pin_to_group(&work, "code")); // no duplicate pins
        store.rename_group(&work, "Develop");
        assert_eq!(
            store.config().groups[1].name,
            "Develop",
            "rename persists to the live config"
        );
        assert!(store.unpin_from_groups("code"));
        assert!(store.remove_group(&work));
        assert!(!store.remove_group(&work));
        assert_eq!(store.config().groups.len(), 1);
        assert!(LauncherConfig::load_from(&path).unwrap().groups.len() == 1);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn unpin_across_groups_reports_whether_anything_happened() {
        let path = scratch("unpin");
        // Empty seed: no app is pinned yet.
        let store = LauncherStore::load(path.clone(), &[]);
        assert!(!store.unpin_from_groups("firefox"), "nothing pinned yet");
        store.pin_to_group("g0", "firefox");
        assert!(store.unpin_from_groups("firefox"));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
