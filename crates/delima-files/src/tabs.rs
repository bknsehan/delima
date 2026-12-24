//! Tabs: per-tab navigation history, and the rule that decides whether a
//! `ShowItems` / `--select` request reuses a tab or opens a new one.
//!
//! Pure so the reuse rule can be tested exhaustively without windows.

use std::path::{Path, PathBuf};

use crate::entry::SortOrder;
use crate::loader::Snapshot;
use crate::path::normalize;

pub mod session;

/// How a `ShowItems` / `--select` request is satisfied.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectPlan {
    /// A tab already shows that folder: switch to it and select there.
    ReuseTab(usize),
    /// No tab shows that folder: open a new one.
    NewTab,
}

/// Decides where a select request lands.
///
/// `tabs` are the folders currently open, in tab order. The *first* matching tab
/// wins, so repeated requests stay on the tab the user already has rather than
/// hopping between duplicates.
pub fn plan_select(tabs: &[PathBuf], folder: &Path) -> SelectPlan {
    let wanted = normalize(folder);
    match tabs.iter().position(|tab| normalize(tab) == wanted) {
        Some(index) => SelectPlan::ReuseTab(index),
        None => SelectPlan::NewTab,
    }
}

/// What a tab shows and how it is ordered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TabState {
    /// Folder the tab is showing.
    pub path: PathBuf,
    /// Back/forward history, oldest first.
    history: Vec<PathBuf>,
    /// Index into `history` of the current entry.
    cursor: usize,
    /// Sort order for this tab.
    pub sort: SortOrder,
    /// Show dotfiles in this tab.
    pub show_hidden: bool,
    /// Case-insensitive filter query.
    pub query: String,
    /// The last directory read for this tab's current folder, replayed
    /// synchronously when the tab is activated and refreshed in the background.
    pub snapshot: Option<Snapshot>,
}

impl TabState {
    /// A tab rooted at `path` with no history behind it.
    pub fn new(path: PathBuf) -> Self {
        Self::restored(path, SortOrder::name_ascending(), false, String::new())
    }

    /// A tab restored at `path` with saved view settings and no history.
    pub fn restored(
        path: PathBuf,
        sort: SortOrder,
        show_hidden: bool,
        query: String,
    ) -> Self {
        let path = normalize(&path);
        Self {
            history: vec![path.clone()],
            path,
            cursor: 0,
            sort,
            show_hidden,
            query,
            snapshot: None,
        }
    }

    /// Caches the latest snapshot for this tab.
    pub fn cache_snapshot(&mut self, snapshot: Snapshot) {
        self.snapshot = Some(snapshot);
    }

    /// Drops the cached snapshot so the next load reads the folder fresh.
    pub fn clear_snapshot(&mut self) {
        self.snapshot = None;
    }

    /// The cached snapshot when it belongs to the folder this tab currently
    /// shows. A cached snapshot for another folder is a cache miss.
    pub fn cached_snapshot(&self) -> Option<&Snapshot> {
        self.snapshot
            .as_ref()
            .filter(|snapshot| normalize(&snapshot.path) == self.path)
    }

    /// Navigates to `target`, recording the move in this tab's history.
    ///
    /// Navigating to the folder already shown is a no-op, so a breadcrumb click
    /// on the current segment never grows the history.
    pub fn navigate(&mut self, target: &Path) -> bool {
        let target = normalize(target);
        if target == self.path {
            return false;
        }
        // Truncate the forward branch: a new move discards what was ahead.
        self.history.truncate(self.cursor + 1);
        self.history.push(target.clone());
        self.cursor = self.history.len() - 1;
        self.path = target;
        self.query.clear();
        true
    }

    /// Whether a Back step is available.
    pub fn can_go_back(&self) -> bool {
        self.cursor > 0
    }

    /// Whether a Forward step is available.
    pub fn can_go_forward(&self) -> bool {
        self.cursor + 1 < self.history.len()
    }

    /// Steps back in history, returning the new folder.
    pub fn go_back(&mut self) -> Option<&Path> {
        if !self.can_go_back() {
            return None;
        }
        self.cursor -= 1;
        self.path = self.history[self.cursor].clone();
        self.query.clear();
        Some(&self.path)
    }

    /// Steps forward in history, returning the new folder.
    pub fn go_forward(&mut self) -> Option<&Path> {
        if !self.can_go_forward() {
            return None;
        }
        self.cursor += 1;
        self.path = self.history[self.cursor].clone();
        self.query.clear();
        Some(&self.path)
    }

    /// The parent folder, or `None` at the root.
    pub fn up(&mut self) -> Option<&Path> {
        let parent = self.path.parent()?.to_path_buf();
        if parent == self.path {
            return None;
        }
        self.navigate(&parent);
        Some(&self.path)
    }

    /// Number of entries in this tab's history.
    pub fn history_len(&self) -> usize {
        self.history.len()
    }
}

/// The tab strip: an ordered list of tabs plus the active index.
#[derive(Clone, Debug)]
pub struct Tabs {
    tabs: Vec<TabState>,
    active: usize,
}

impl Tabs {
    /// Opens a strip with one tab at `path`.
    pub fn new(path: PathBuf) -> Self {
        Self {
            tabs: vec![TabState::new(path)],
            active: 0,
        }
    }

    /// Builds a strip from restored tabs, clamping the active index.
    ///
    /// Returns `None` when there are no tabs to restore.
    pub fn from_restored(tabs: Vec<TabState>, active: usize) -> Option<Self> {
        if tabs.is_empty() {
            return None;
        }
        let active = active.min(tabs.len() - 1);
        Some(Self { tabs, active })
    }

    /// Every tab, in strip order.
    pub fn all(&self) -> &[TabState] {
        &self.tabs
    }

    /// Index of the active tab.
    pub fn active_index(&self) -> usize {
        self.active
    }

    /// The active tab.
    pub fn active(&self) -> &TabState {
        &self.tabs[self.active]
    }

    /// The active tab, mutably.
    pub fn active_mut(&mut self) -> &mut TabState {
        &mut self.tabs[self.active]
    }

    /// Number of open tabs.
    pub fn len(&self) -> usize {
        self.tabs.len()
    }

    /// Whether the strip has no tabs (never true after `new`, but explicit).
    pub fn is_empty(&self) -> bool {
        self.tabs.is_empty()
    }

    /// Folders currently open, in strip order.
    pub fn folders(&self) -> Vec<PathBuf> {
        self.tabs.iter().map(|tab| tab.path.clone()).collect()
    }

    /// Appends a tab and activates it, returning its index.
    pub fn open(&mut self, path: PathBuf) -> usize {
        self.open_tab(path, true)
    }

    /// Appends a tab, optionally activating it, returning its index.
    pub fn open_tab(&mut self, path: PathBuf, focus: bool) -> usize {
        self.tabs.push(TabState::new(path));
        let index = self.tabs.len() - 1;
        if focus {
            self.active = index;
        }
        index
    }

    /// Appends a tab without moving focus away from the active tab.
    pub fn open_in_background(&mut self, path: PathBuf) -> usize {
        self.open_tab(path, false)
    }

    /// Closes `index`.
    ///
    /// The last remaining tab is reset to `home` rather than removed: a file
    /// manager window with no tabs has nowhere to draw. Returns the new active
    /// index, or `None` when `index` is out of range.
    pub fn close(&mut self, index: usize, home: &Path) -> Option<usize> {
        if index >= self.tabs.len() {
            return None;
        }
        if self.tabs.len() == 1 {
            self.tabs[0] = TabState::new(home.to_path_buf());
            self.active = 0;
            return Some(0);
        }
        self.tabs.remove(index);
        // Keep the same neighbour active: the tab that slid into `index`, or the
        // last one when the closed tab was at the end.
        if self.active > index {
            self.active -= 1;
        } else if self.active == index {
            self.active = index.min(self.tabs.len() - 1);
        }
        Some(self.active)
    }

    /// Activates `index`, returning whether it changed.
    pub fn activate(&mut self, index: usize) -> bool {
        if index >= self.tabs.len() || index == self.active {
            return false;
        }
        self.active = index;
        true
    }

    /// Moves to the next tab, wrapping.
    pub fn activate_next(&mut self) -> bool {
        if self.tabs.len() < 2 {
            return false;
        }
        self.active = (self.active + 1) % self.tabs.len();
        true
    }

    /// Moves to the previous tab, wrapping.
    pub fn activate_previous(&mut self) -> bool {
        if self.tabs.len() < 2 {
            return false;
        }
        self.active = (self.active + self.tabs.len() - 1) % self.tabs.len();
        true
    }

    /// Satisfies a select request: reuse a tab showing `folder`, or open one.
    pub fn select_target(&mut self, folder: &Path) -> usize {
        match plan_select(&self.folders(), folder) {
            SelectPlan::ReuseTab(index) => {
                self.active = index;
                index
            }
            SelectPlan::NewTab => self.open(folder.to_path_buf()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(text: &str) -> PathBuf {
        PathBuf::from(text)
    }

    #[test]
    fn a_new_tab_has_no_history() {
        let tab = TabState::new(path("/tmp"));
        assert!(!tab.can_go_back());
        assert!(!tab.can_go_forward());
        assert_eq!(tab.history_len(), 1);
        assert_eq!(tab.path, path("/tmp"));
    }

    #[test]
    fn navigating_records_history_and_enables_back() {
        let mut tab = TabState::new(path("/tmp"));
        assert!(tab.navigate(Path::new("/usr")));
        assert!(tab.can_go_back());
        assert!(!tab.can_go_forward());
        assert_eq!(tab.path, path("/usr"));
    }

    #[test]
    fn navigating_to_the_same_folder_is_a_no_op() {
        let mut tab = TabState::new(path("/tmp"));
        assert!(!tab.navigate(Path::new("/tmp/")));
        assert_eq!(tab.history_len(), 1);
    }

    #[test]
    fn back_and_forward_walk_the_history() {
        let mut tab = TabState::new(path("/a"));
        tab.navigate(Path::new("/b"));
        tab.navigate(Path::new("/c"));
        assert_eq!(tab.go_back(), Some(Path::new("/b")));
        assert_eq!(tab.go_back(), Some(Path::new("/a")));
        assert_eq!(tab.go_back(), None);
        assert_eq!(tab.go_forward(), Some(Path::new("/b")));
        assert_eq!(tab.go_forward(), Some(Path::new("/c")));
        assert_eq!(tab.go_forward(), None);
    }

    #[test]
    fn a_new_move_discards_the_forward_branch() {
        let mut tab = TabState::new(path("/a"));
        tab.navigate(Path::new("/b"));
        tab.navigate(Path::new("/c"));
        tab.go_back(); // at /b, /c is ahead
        assert!(tab.can_go_forward());
        tab.navigate(Path::new("/d"));
        assert!(!tab.can_go_forward());
        assert_eq!(tab.history_len(), 3);
    }

    #[test]
    fn up_walks_to_the_parent_and_stops_at_root() {
        let mut tab = TabState::new(path("/usr/share"));
        assert_eq!(tab.up(), Some(Path::new("/usr")));
        assert_eq!(tab.up(), Some(Path::new("/")));
        assert_eq!(tab.up(), None);
    }

    #[test]
    fn tabs_start_with_one_and_open_more() {
        let mut tabs = Tabs::new(path("/home"));
        assert_eq!(tabs.len(), 1);
        let index = tabs.open(path("/tmp"));
        assert_eq!(index, 1);
        assert_eq!(tabs.active_index(), 1);
        assert_eq!(tabs.active().path, path("/tmp"));
    }

    #[test]
    fn background_tab_keeps_the_active_index() {
        let mut tabs = Tabs::new(path("/a"));
        tabs.open(path("/b"));
        tabs.activate(0);
        let index = tabs.open_in_background(path("/c"));
        assert_eq!(index, 2);
        assert_eq!(tabs.len(), 3);
        assert_eq!(tabs.active_index(), 0);
        assert_eq!(tabs.active().path, path("/a"));
        assert_eq!(tabs.all()[2].path, path("/c"));
    }

    #[test]
    fn each_tab_keeps_its_own_history_and_settings() {
        let mut tabs = Tabs::new(path("/home"));
        tabs.active_mut().navigate(Path::new("/home/docs"));
        tabs.active_mut().show_hidden = true;
        let second = tabs.open(path("/tmp"));
        assert!(!tabs.all()[second].can_go_back());
        assert!(!tabs.all()[second].show_hidden);
        assert!(tabs.all()[0].show_hidden);
        assert!(tabs.all()[0].can_go_back());
    }

    #[test]
    fn closing_the_last_tab_resets_to_home() {
        let mut tabs = Tabs::new(path("/tmp"));
        tabs.active_mut().navigate(Path::new("/usr"));
        let index = tabs.close(0, Path::new("/home"));
        assert_eq!(index, Some(0));
        assert_eq!(tabs.len(), 1);
        assert_eq!(tabs.active().path, path("/home"));
        assert!(!tabs.active().can_go_back());
    }

    #[test]
    fn closing_middle_and_last_tabs_keeps_a_neighbour_active() {
        let mut tabs = Tabs::new(path("/a"));
        tabs.open(path("/b"));
        tabs.open(path("/c"));
        tabs.activate(1);
        assert_eq!(tabs.close(1, Path::new("/home")), Some(1));
        assert_eq!(tabs.active().path, path("/c"));
        assert_eq!(tabs.close(1, Path::new("/home")), Some(0));
        assert_eq!(tabs.active().path, path("/a"));
    }

    #[test]
    fn closing_an_inactive_earlier_tab_shifts_the_active_index() {
        let mut tabs = Tabs::new(path("/a"));
        tabs.open(path("/b"));
        tabs.open(path("/c"));
        tabs.activate(2);
        tabs.close(0, Path::new("/home"));
        assert_eq!(tabs.active_index(), 1);
        assert_eq!(tabs.active().path, path("/c"));
    }

    #[test]
    fn closing_out_of_range_is_rejected() {
        let mut tabs = Tabs::new(path("/a"));
        assert_eq!(tabs.close(5, Path::new("/home")), None);
    }

    #[test]
    fn tab_cycling_wraps() {
        let mut tabs = Tabs::new(path("/a"));
        tabs.open(path("/b"));
        tabs.activate(0);
        assert!(tabs.activate_next());
        assert_eq!(tabs.active().path, path("/b"));
        assert!(tabs.activate_next());
        assert_eq!(tabs.active().path, path("/a"));
        assert!(tabs.activate_previous());
        assert_eq!(tabs.active().path, path("/b"));
    }

    #[test]
    fn cycling_with_one_tab_does_nothing() {
        let mut tabs = Tabs::new(path("/a"));
        assert!(!tabs.activate_next());
        assert!(!tabs.activate_previous());
    }

    #[test]
    fn select_reuses_a_tab_already_showing_the_folder() {
        let mut tabs = Tabs::new(path("/a"));
        tabs.open(path("/b"));
        let index = tabs.select_target(Path::new("/a"));
        assert_eq!(index, 0);
        assert_eq!(tabs.active_index(), 0);
        // No duplicate was opened.
        assert_eq!(tabs.len(), 2);
    }

    #[test]
    fn select_opens_a_new_tab_when_the_folder_is_not_open() {
        let mut tabs = Tabs::new(path("/a"));
        let index = tabs.select_target(Path::new("/elsewhere"));
        assert_eq!(index, 1);
        assert_eq!(tabs.len(), 2);
        assert_eq!(tabs.active().path, path("/elsewhere"));
    }

    #[test]
    fn select_matches_after_lexical_normalisation() {
        let mut tabs = Tabs::new(path("/home/tester"));
        tabs.open(path("/tmp"));
        // `/home/tester/./` and a trailing slash must still hit the same tab.
        let index = tabs.select_target(Path::new("/home/tester/"));
        assert_eq!(index, 0);
        assert_eq!(tabs.len(), 2);
    }

    #[test]
    fn plan_prefers_the_first_matching_tab() {
        let tabs = vec![path("/a"), path("/b"), path("/a")];
        assert_eq!(plan_select(&tabs, Path::new("/a")), SelectPlan::ReuseTab(0));
        assert_eq!(plan_select(&tabs, Path::new("/b")), SelectPlan::ReuseTab(1));
        assert_eq!(plan_select(&tabs, Path::new("/c")), SelectPlan::NewTab);
    }

    #[test]
    fn switching_tabs_reuses_each_tabs_cached_snapshot() {
        use crate::entry::{Entry, Kind};
        use crate::loader::Snapshot;

        let snapshot_for = |dir: &str| Snapshot {
            path: path(dir),
            entries: vec![Entry::new(
                "file.txt".into(),
                path(dir).join("file.txt"),
                Kind::File,
                3,
                0,
                false,
            )],
            ok: true,
            error: None,
        };

        let mut tabs = Tabs::new(path("/a"));
        tabs.active_mut().cache_snapshot(snapshot_for("/a"));
        tabs.open(path("/b"));
        assert!(tabs.active().cached_snapshot().is_none());
        tabs.active_mut().cache_snapshot(snapshot_for("/b"));

        assert!(tabs.activate(0));
        let cached = tabs.active().cached_snapshot().expect("tab 0 cache hit");
        assert_eq!(cached.path, path("/a"));
        assert_eq!(cached.entries[0].name, "file.txt");

        assert!(tabs.activate(1));
        assert_eq!(tabs.active().cached_snapshot().unwrap().path, path("/b"));
    }

    #[test]
    fn cached_snapshot_is_a_miss_after_navigating_elsewhere() {
        use crate::loader::Snapshot;

        let mut tab = TabState::new(path("/a"));
        tab.cache_snapshot(Snapshot {
            path: path("/a"),
            ok: true,
            ..Snapshot::default()
        });
        assert!(tab.cached_snapshot().is_some());
        assert!(tab.navigate(Path::new("/b")));
        assert!(tab.cached_snapshot().is_none());
    }
}
