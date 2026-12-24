//! Window session persistence: open tabs and their per-tab view settings.
//!
//! Stored in `$XDG_CONFIG_HOME/delima/files-session.conf` as plain text. Writes
//! go through a temporary file beside the target and an atomic rename, so a
//! crash mid-write can never truncate the saved session.
//!
//! Directory snapshots and back/forward history are deliberately not stored:
//! the snapshot is stale directory data and history is rebuilt per launch.

use std::path::{Path, PathBuf};

use crate::entry::{DateOrder, SortDirection, SortKey, SortOrder};
use crate::path::normalize;

use super::{TabState, Tabs};

/// Maximum number of tabs restored from a session file.
///
/// A window can open more tabs than this; the cap only bounds how many a
/// session file can bring back on the next launch.
pub const MAX_RESTORED_TABS: usize = 32;

/// A tab's persisted state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TabSession {
    /// Folder the tab was showing.
    pub path: PathBuf,
    /// Sort order for the tab.
    pub sort: SortOrder,
    /// Whether dotfiles were shown in the tab.
    pub show_hidden: bool,
    /// Filter query committed in the tab.
    pub query: String,
}

/// The persisted window session.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Session {
    /// Open tabs in strip order.
    pub tabs: Vec<TabSession>,
    /// Index of the active tab.
    pub active: usize,
}

impl Session {
    /// Captures the current tab strip, excluding snapshots and history.
    #[must_use]
    pub fn from_tabs(tabs: &Tabs) -> Self {
        let saved = tabs
            .all()
            .iter()
            .map(|tab| TabSession {
                path: tab.path.clone(),
                sort: tab.sort,
                show_hidden: tab.show_hidden,
                query: tab.query.clone(),
            })
            .collect();
        Self {
            tabs: saved,
            active: tabs.active_index(),
        }
    }

    /// Parses `files-session.conf` content.
    ///
    /// Returns `None` when the file is malformed or carries no tabs. Unknown
    /// keys are ignored; blank lines and `#` comments are skipped.
    #[must_use]
    pub fn parse(content: &str) -> Option<Self> {
        let mut tabs: Vec<TabSession> = Vec::new();
        let mut active: Option<usize> = None;
        for raw in content.lines() {
            let line = raw.strip_suffix('\r').unwrap_or(raw);
            if line.trim().is_empty() || line.trim_start().starts_with('#') {
                continue;
            }
            let (key, value) = line.split_once('=')?;
            let key = key.trim();
            match key {
                "version" => {
                    if value.trim() != "1" {
                        return None;
                    }
                }
                "active" => {
                    active = Some(value.trim().parse::<usize>().ok()?);
                }
                "tab" => {
                    let path = unescape(value);
                    if path.is_empty() {
                        return None;
                    }
                    tabs.push(TabSession {
                        path: PathBuf::from(path),
                        sort: SortOrder::name_ascending(),
                        show_hidden: false,
                        query: String::new(),
                    });
                }
                "sort" => {
                    let tab = tabs.last_mut()?;
                    tab.sort = parse_sort(value.trim())?;
                }
                "show_hidden" => {
                    let tab = tabs.last_mut()?;
                    tab.show_hidden = match value.trim() {
                        "true" => true,
                        "false" => false,
                        _ => return None,
                    };
                }
                "query" => {
                    let tab = tabs.last_mut()?;
                    tab.query = unescape(value);
                }
                // Unknown keys are forward-compatible noise.
                _ => {}
            }
        }
        if tabs.is_empty() {
            return None;
        }
        Some(Self {
            tabs,
            active: active.unwrap_or(0),
        })
    }

    /// Renders the session back to `files-session.conf` form.
    #[must_use]
    pub fn render(&self) -> String {
        let mut out = String::from("# delima-files session\nversion=1\n");
        out.push_str(&format!("active={}\n", self.active));
        for tab in &self.tabs {
            out.push_str("tab=");
            out.push_str(&escape(&tab.path.to_string_lossy()));
            out.push('\n');
            out.push_str("sort=");
            out.push_str(&render_sort(tab.sort));
            out.push('\n');
            out.push_str(&format!("show_hidden={}\n", tab.show_hidden));
            out.push_str("query=");
            out.push_str(&escape(&tab.query));
            out.push('\n');
        }
        out
    }
}

/// The session file under `$XDG_CONFIG_HOME/delima/files-session.conf`.
#[must_use]
pub fn session_path(config_home: &Path) -> PathBuf {
    config_home.join("delima").join("files-session.conf")
}

/// Reads and parses the session file.
///
/// `None` means absent, unreadable, or malformed; callers fall back to their
/// normal single-tab launch.
#[must_use]
pub fn load_session(config_home: &Path) -> Option<Session> {
    let text = std::fs::read_to_string(session_path(config_home)).ok()?;
    Session::parse(&text)
}

/// Writes the session file atomically.
pub fn save_session(config_home: &Path, session: &Session) -> std::io::Result<()> {
    let path = session_path(config_home);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temporary = path.with_extension("conf.tmp");
    std::fs::write(&temporary, session.render())?;
    std::fs::rename(&temporary, &path)
}

/// Restores a session as a live tab strip.
///
/// Entries whose folder no longer exists or is not a directory are skipped;
/// the active tab is preserved when it survives and otherwise clamped to the
/// restored range. At most [`MAX_RESTORED_TABS`] tabs are restored. Returns
/// `None` when nothing valid remains.
pub fn restore_session(session: &Session, is_dir: impl Fn(&Path) -> bool) -> Option<Tabs> {
    let mut states = Vec::new();
    let mut restored_active = None;
    for (index, saved) in session.tabs.iter().enumerate() {
        if states.len() >= MAX_RESTORED_TABS {
            break;
        }
        let path = normalize(&saved.path);
        if !path.is_absolute() || !is_dir(&path) {
            continue;
        }
        if index == session.active {
            restored_active = Some(states.len());
        }
        states.push(TabState::restored(
            path,
            saved.sort,
            saved.show_hidden,
            saved.query.clone(),
        ));
    }
    if states.is_empty() {
        return None;
    }
    let active = restored_active.unwrap_or_else(|| session.active.min(states.len() - 1));
    Tabs::from_restored(states, active)
}

/// Restores the saved session for a window launch.
///
/// With no session file the window keeps today's behaviour: one tab at `start`.
/// A malformed file does the same. When a file exists but none of its folders
/// are usable, the window falls back to `home`.
#[must_use]
pub fn restore_tabs(config_home: &Path, start: &Path, home: &Path) -> Tabs {
    let Some(session) = load_session(config_home) else {
        return Tabs::new(start.to_path_buf());
    };
    restore_session(&session, |path| path.is_dir())
        .unwrap_or_else(|| Tabs::new(home.to_path_buf()))
}

fn escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other => out.push(other),
        }
    }
    out
}

fn unescape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('t') => out.push('\t'),
            Some('\\') => out.push('\\'),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

fn render_sort(order: SortOrder) -> String {
    let key = match order.key {
        SortKey::Name => "name",
        SortKey::Size => "size",
        SortKey::Modified => "modified",
        SortKey::Type => "type",
    };
    let direction = match order.direction {
        SortDirection::Normal => "normal",
        SortDirection::Reversed => "reversed",
    };
    let date = match order.date_order {
        DateOrder::NewestFirst => "newest_first",
        DateOrder::OldestFirst => "oldest_first",
    };
    format!("{key}:{direction}:{date}:{}", order.folders_first)
}

fn parse_sort(value: &str) -> Option<SortOrder> {
    let mut parts = value.split(':');
    let key = match parts.next()? {
        "name" => SortKey::Name,
        "size" => SortKey::Size,
        "modified" => SortKey::Modified,
        "type" => SortKey::Type,
        _ => return None,
    };
    let direction = match parts.next()? {
        "normal" => SortDirection::Normal,
        "reversed" => SortDirection::Reversed,
        _ => return None,
    };
    let date_order = match parts.next()? {
        "newest_first" => DateOrder::NewestFirst,
        "oldest_first" => DateOrder::OldestFirst,
        _ => return None,
    };
    let folders_first = match parts.next()? {
        "true" => true,
        "false" => false,
        _ => return None,
    };
    if parts.next().is_some() {
        return None;
    }
    Some(SortOrder {
        key,
        direction,
        date_order,
        folders_first,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entry::{Entry, Kind};
    use crate::loader::{Cancel, Snapshot, read_directory};
    use crate::tabs::plan_select;
    use crate::tabs::SelectPlan;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "delima-files-session-{name}-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("scratch dir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn tab(path: &str, sort: SortOrder, show_hidden: bool, query: &str) -> TabSession {
        TabSession {
            path: PathBuf::from(path),
            sort,
            show_hidden,
            query: query.to_string(),
        }
    }

    #[test]
    fn round_trip_preserves_order_active_and_flags() {
        let mut size_desc = SortOrder::name_ascending();
        size_desc.set_key_direction(SortKey::Size, SortDirection::Reversed);
        size_desc.folders_first = false;
        let date_oldest = SortOrder::oldest_first();
        let mut type_order = SortOrder::name_ascending();
        type_order.set_key(SortKey::Type);

        let session = Session {
            tabs: vec![
                tab("/home/tester/Documents", SortOrder::name_ascending(), false, ""),
                tab("/home/tester/Downloads", size_desc, true, "report 2026"),
                tab("/tmp/a=b\\c", date_oldest, false, "x = y"),
                tab("/home/tester/Pictures", type_order, true, "café"),
            ],
            active: 2,
        };
        let rendered = session.render();
        assert_eq!(Session::parse(&rendered), Some(session));
    }

    #[test]
    fn written_file_omits_snapshot_and_history() {
        let mut tabs = Tabs::new(PathBuf::from("/a"));
        tabs.active_mut().navigate(Path::new("/b"));
        tabs.active_mut().cache_snapshot(Snapshot {
            path: PathBuf::from("/b"),
            entries: vec![Entry::new(
                "secret.txt".into(),
                PathBuf::from("/b/secret.txt"),
                Kind::File,
                1,
                0,
                false,
            )],
            ok: true,
            error: None,
        });
        tabs.open(PathBuf::from("/c"));
        let session = Session::from_tabs(&tabs);
        let rendered = session.render();
        assert!(!rendered.contains("snapshot"), "{rendered}");
        assert!(!rendered.contains("history"), "{rendered}");
        assert!(!rendered.contains("secret.txt"), "{rendered}");
        // The tab count and folders survive even though the internals do not.
        assert_eq!(Session::parse(&rendered).unwrap().tabs.len(), 2);
    }

    #[test]
    fn save_and_load_use_atomic_config_file() {
        let scratch = Scratch::new("persist");
        let config = scratch.path();
        assert_eq!(load_session(config), None);

        let session = Session {
            tabs: vec![
                tab("/home/tester/Projects", SortOrder::name_ascending(), true, "alpha"),
                tab("/home/tester/Pictures", SortOrder::newest_first(), false, ""),
            ],
            active: 1,
        };
        save_session(config, &session).expect("save session");

        let path = session_path(config);
        assert_eq!(path, config.join("delima/files-session.conf"));
        assert!(!path.with_extension("conf.tmp").exists());
        assert_eq!(load_session(config), Some(session));
    }

    #[test]
    fn malformed_file_falls_back_to_single_default_tab() {
        let scratch = Scratch::new("malformed");
        let config = scratch.path();
        let start = scratch.path().join("start");
        let home = scratch.path().join("home");
        std::fs::create_dir_all(&start).unwrap();
        std::fs::create_dir_all(&home).unwrap();

        for garbage in [
            "this is not a session file\n",
            "version=1\nactive=zero\ntab=/tmp\n",
            "version=1\ntab=/tmp\nsort=bogus\n",
            "version=99\ntab=/tmp\n",
        ] {
            save_session(config, &Session::default()).ok();
            std::fs::write(session_path(config), garbage).unwrap();
            let tabs = restore_tabs(config, &start, &home);
            assert_eq!(tabs.len(), 1, "{garbage}");
            assert_eq!(tabs.active().path, normalize(&start), "{garbage}");
        }
    }

    #[test]
    fn restore_skips_missing_and_non_directory_paths() {
        let scratch = Scratch::new("skip");
        let first = scratch.path().join("first");
        let second = scratch.path().join("second");
        let file = scratch.path().join("file.txt");
        std::fs::create_dir_all(&first).unwrap();
        std::fs::create_dir_all(&second).unwrap();
        std::fs::write(&file, b"not a folder").unwrap();

        let session = Session {
            tabs: vec![
                tab(first.to_str().unwrap(), SortOrder::name_ascending(), false, ""),
                tab(
                    scratch.path().join("missing").to_str().unwrap(),
                    SortOrder::name_ascending(),
                    false,
                    "",
                ),
                tab(file.to_str().unwrap(), SortOrder::name_ascending(), false, ""),
                tab(
                    second.to_str().unwrap(),
                    SortOrder::name_ascending(),
                    true,
                    "keep",
                ),
            ],
            active: 3,
        };
        let tabs = restore_session(&session, |path| path.is_dir()).expect("restored");
        assert_eq!(tabs.len(), 2);
        assert_eq!(tabs.all()[0].path, normalize(&first));
        assert_eq!(tabs.all()[1].path, normalize(&second));
        // The active tab survived the skips and kept its index mapping.
        assert_eq!(tabs.active_index(), 1);
        assert!(tabs.active().show_hidden);
        assert_eq!(tabs.active().query, "keep");
    }

    #[test]
    fn restore_enforces_tab_cap() {
        let session = Session {
            tabs: (0..MAX_RESTORED_TABS + 5)
                .map(|index| {
                    tab(
                        &format!("/tabs/{index}"),
                        SortOrder::name_ascending(),
                        false,
                        "",
                    )
                })
                .collect(),
            active: MAX_RESTORED_TABS + 2,
        };
        let tabs = restore_session(&session, |_| true).expect("restored");
        assert_eq!(tabs.len(), MAX_RESTORED_TABS);
        assert_eq!(tabs.all()[0].path, PathBuf::from("/tabs/0"));
        assert_eq!(
            tabs.all()[MAX_RESTORED_TABS - 1].path,
            PathBuf::from(format!("/tabs/{}", MAX_RESTORED_TABS - 1))
        );
        assert_eq!(tabs.active_index(), MAX_RESTORED_TABS - 1);
    }

    #[test]
    fn restore_clamps_active_index() {
        let session = Session {
            tabs: vec![
                tab("/a", SortOrder::name_ascending(), false, ""),
                tab("/b", SortOrder::name_ascending(), false, ""),
                tab("/c", SortOrder::name_ascending(), false, ""),
            ],
            active: 99,
        };
        let tabs = restore_session(&session, |_| true).expect("restored");
        assert_eq!(tabs.active_index(), 2);
        assert_eq!(tabs.active().path, PathBuf::from("/c"));

        // When the active tab itself is skipped, the index clamps into range.
        let session = Session {
            tabs: vec![
                tab("/a", SortOrder::name_ascending(), false, ""),
                tab("/gone", SortOrder::name_ascending(), false, ""),
                tab("/c", SortOrder::name_ascending(), false, ""),
            ],
            active: 2,
        };
        let tabs = restore_session(&session, |path| path != Path::new("/gone")).unwrap();
        assert_eq!(tabs.len(), 2);
        assert_eq!(tabs.active_index(), 1);
    }

    #[test]
    fn restore_falls_back_to_home_when_nothing_valid_remains() {
        let scratch = Scratch::new("fallback-home");
        let config = scratch.path();
        let start = scratch.path().join("start");
        let home = scratch.path().join("home");
        std::fs::create_dir_all(&start).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        let session = Session {
            tabs: vec![
                tab("/definitely/missing/one", SortOrder::name_ascending(), false, ""),
                tab("/definitely/missing/two", SortOrder::name_ascending(), false, ""),
            ],
            active: 0,
        };
        save_session(config, &session).unwrap();
        let tabs = restore_tabs(config, &start, &home);
        assert_eq!(tabs.len(), 1);
        assert_eq!(tabs.active().path, normalize(&home));
    }

    #[test]
    fn plan_select_behaviour_is_unchanged_after_restore() {
        let session = Session {
            tabs: vec![
                tab("/a", SortOrder::name_ascending(), false, ""),
                tab("/b", SortOrder::name_ascending(), false, ""),
            ],
            active: 0,
        };
        let tabs = restore_session(&session, |_| true).expect("restored");
        assert_eq!(plan_select(&tabs.folders(), Path::new("/a")), SelectPlan::ReuseTab(0));
        assert_eq!(plan_select(&tabs.folders(), Path::new("/b")), SelectPlan::ReuseTab(1));
        assert_eq!(plan_select(&tabs.folders(), Path::new("/c")), SelectPlan::NewTab);
        // Trailing slash and dot segments still match the restored tab.
        assert_eq!(
            plan_select(&tabs.folders(), Path::new("/a/./")),
            SelectPlan::ReuseTab(0)
        );
    }

    #[test]
    fn unreadable_directory_is_restored_and_rest_of_session_survives() {
        use std::os::unix::fs::PermissionsExt;

        let scratch = Scratch::new("unreadable");
        let readable = scratch.path().join("readable");
        let unreadable = scratch.path().join("unreadable");
        std::fs::create_dir_all(&readable).unwrap();
        std::fs::create_dir_all(&unreadable).unwrap();
        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o000)).unwrap();

        let session = Session {
            tabs: vec![
                tab(
                    readable.to_str().unwrap(),
                    SortOrder::name_ascending(),
                    false,
                    "",
                ),
                tab(
                    unreadable.to_str().unwrap(),
                    SortOrder::name_ascending(),
                    true,
                    "",
                ),
            ],
            active: 1,
        };
        let tabs = restore_session(&session, |path| path.is_dir()).expect("restored");
        assert_eq!(tabs.len(), 2);
        assert_eq!(tabs.active().path, normalize(&unreadable));

        // Reading the unreadable folder produces an error snapshot instead of
        // panicking, exactly like any other unreadable folder.
        let snapshot = read_directory(&unreadable, &Cancel::new());
        assert_eq!(snapshot.path, unreadable);
        assert_eq!(snapshot.ok, snapshot.error.is_none());
        assert!(snapshot.entries.is_empty());

        // Restore permissions so the scratch directory can be removed.
        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}
