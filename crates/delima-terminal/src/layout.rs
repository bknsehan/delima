//! Tabs and split panes.
//!
//! The layout is a binary tree: a leaf is one terminal pane, a split node holds
//! two children with an orientation. Operations are pure tree surgery so the
//! invariants (every split has two live children, closing the last pane in a
//! split promotes its sibling, focus always lands on a live pane) can be tested
//! without a window.

use std::collections::HashMap;

/// Split direction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Orientation {
    /// Panes side by side, divided by a vertical line.
    Horizontal,
    /// Panes stacked, divided by a horizontal line.
    Vertical,
}

/// Node identifier, unique for the life of the window.
pub type NodeId = u64;

/// One node of the pane tree.
#[derive(Clone, Debug, PartialEq)]
pub enum Node {
    /// A terminal pane.
    Pane(PaneId),
    /// Two children and a split direction.
    Split {
        /// Split direction.
        orientation: Orientation,
        /// Left or top child.
        first: Box<Node>,
        /// Right or bottom child.
        second: Box<Node>,
        /// Fraction of the space given to `first`, in `0.1..=0.9`.
        ratio: f64,
    },
}

/// Identifier of a terminal pane, stable across layout changes.
pub type PaneId = NodeId;

impl Node {
    /// Every pane in this subtree, left/top first.
    pub fn panes(&self) -> Vec<PaneId> {
        let mut out = Vec::new();
        self.collect(&mut out);
        out
    }

    fn collect(&self, out: &mut Vec<PaneId>) {
        match self {
            Self::Pane(id) => out.push(*id),
            Self::Split { first, second, .. } => {
                first.collect(out);
                second.collect(out);
            }
        }
    }

    /// Splits `target` and returns the new pane id.
    ///
    /// `None` when the target is not part of this tree.
    pub fn split(&mut self, target: PaneId, orientation: Orientation, new: PaneId) -> bool {
        match self {
            Self::Pane(id) if *id == target => {
                let previous = *id;
                *self = Self::Split {
                    orientation,
                    first: Box::new(Self::Pane(previous)),
                    second: Box::new(Self::Pane(new)),
                    ratio: 0.5,
                };
                true
            }
            Self::Pane(_) => false,
            Self::Split { first, second, .. } => {
                first.split(target, orientation, new) || second.split(target, orientation, new)
            }
        }
    }

    /// Removes `target`, promoting its sibling into the parent's place.
    ///
    /// Returns whether the tree still has any pane; the caller replaces the
    /// whole layout when it does not.
    pub fn close(&mut self, target: PaneId) -> bool {
        match self {
            Self::Pane(id) => *id != target,
            Self::Split { first, second, .. } => {
                let in_first = first.panes().contains(&target);
                if !in_first && !second.panes().contains(&target) {
                    return true;
                }
                // Collapse when one side is a single pane holding the target:
                // the sibling takes the split's place.
                if matches!(**first, Self::Pane(id) if id == target) {
                    *self = (**second).clone();
                    return true;
                }
                if matches!(**second, Self::Pane(id) if id == target) {
                    *self = (**first).clone();
                    return true;
                }
                if in_first {
                    first.close(target);
                } else {
                    second.close(target);
                }
                true
            }
        }
    }

    /// Pane following `current` in reading order, wrapping at the end.
    #[must_use]
    pub fn next_pane(&self, current: PaneId) -> PaneId {
        let panes = self.panes();
        if panes.is_empty() {
            return current;
        }
        match panes.iter().position(|pane| *pane == current) {
            Some(index) => panes[(index + 1) % panes.len()],
            None => panes[0],
        }
    }

    /// Pane before `current` in reading order, wrapping at the start.
    #[must_use]
    pub fn previous_pane(&self, current: PaneId) -> PaneId {
        let panes = self.panes();
        if panes.is_empty() {
            return current;
        }
        match panes.iter().position(|pane| *pane == current) {
            Some(index) => panes[(index + panes.len() - 1) % panes.len()],
            None => panes[0],
        }
    }

    /// Pane reached by moving in `direction`, or `None` at the edge.
    ///
    /// The walk uses pane rectangles, so a horizontal move in a stacked layout
    /// stays put instead of wrapping into an unrelated column.
    #[must_use]
    pub fn pane_in_direction(&self, current: PaneId, direction: Direction) -> Option<PaneId> {
        let mut rects = Vec::new();
        self.layout(0.0, 0.0, 1.0, 1.0, &mut rects);
        let origin = rects
            .iter()
            .find(|(id, _)| *id == current)
            .map(|(_, r)| *r)?;
        let mut best: Option<(PaneId, f64)> = None;
        for (id, rect) in &rects {
            if *id == current {
                continue;
            }
            let (delta, overlap) = match direction {
                Direction::Left => (origin.x - (rect.x + rect.width), rect.overlap_y(*rect)),
                Direction::Right => (rect.x - (origin.x + origin.width), rect.overlap_y(*rect)),
                Direction::Up => (origin.y - (rect.y + rect.height), rect.overlap_x(*rect)),
                Direction::Down => (rect.y - (origin.y + origin.height), rect.overlap_x(*rect)),
            };
            if delta < -0.001 || overlap <= 0.0 {
                continue;
            }
            let distance = delta.max(0.0);
            if best.is_none_or(|(_, best)| distance < best) {
                best = Some((*id, distance));
            }
        }
        best.map(|(id, _)| id)
    }

    /// Fills `out` with `(pane, rect)` for every pane.
    pub fn layout(&self, x: f64, y: f64, width: f64, height: f64, out: &mut Vec<(PaneId, Rect)>) {
        match self {
            Self::Pane(id) => out.push((*id, Rect::new(x, y, width, height))),
            Self::Split {
                orientation,
                first,
                second,
                ratio,
            } => match orientation {
                Orientation::Horizontal => {
                    let left = width * ratio;
                    first.layout(x, y, left, height, out);
                    second.layout(x + left, y, width - left, height, out);
                }
                Orientation::Vertical => {
                    let top = height * ratio;
                    first.layout(x, y, width, top, out);
                    second.layout(x, y + top, width, height - top, out);
                }
            },
        }
    }
}

/// A normalized rectangle in `0.0..=1.0` pane space.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    /// Left edge.
    pub x: f64,
    /// Top edge.
    pub y: f64,
    /// Width.
    pub width: f64,
    /// Height.
    pub height: f64,
}

impl Rect {
    /// Builds a rectangle.
    #[must_use]
    pub fn new(x: f64, y: f64, width: f64, height: f64) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    fn overlap_y(self, other: Self) -> f64 {
        let top = self.y.max(other.y);
        let bottom = (self.y + self.height).min(other.y + other.height);
        (bottom - top).max(0.0)
    }

    fn overlap_x(self, other: Self) -> f64 {
        let left = self.x.max(other.x);
        let right = (self.x + self.width).min(other.x + other.width);
        (right - left).max(0.0)
    }
}

/// Direction of a focus move.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Direction {
    /// Toward the left neighbour.
    Left,
    /// Toward the right neighbour.
    Right,
    /// Toward the pane above.
    Up,
    /// Toward the pane below.
    Down,
}

/// One tab: a pane tree plus the focused pane.
#[derive(Clone, Debug)]
pub struct Tab {
    root: Node,
    focus: PaneId,
    /// `OSC 0`/`OSC 2` titles, kept per split pane so focusing another pane
    /// shows that pane's title instead of whichever pane spoke last.
    titles: HashMap<PaneId, String>,
    /// `OSC 7` directory of the focused pane at the time it was last reported.
    cwd: Option<std::path::PathBuf>,
    /// A command is running in the focused pane, per `OSC 133`.
    running: bool,
    /// The last command exited non-zero, per `OSC 133` `D`.
    failed: bool,
}

impl Tab {
    /// Creates a tab holding a single pane.
    #[must_use]
    pub fn new(pane: PaneId) -> Self {
        Self {
            root: Node::Pane(pane),
            focus: pane,
            titles: HashMap::new(),
            cwd: None,
            running: false,
            failed: false,
        }
    }

    /// The pane tree.
    #[must_use]
    pub fn root(&self) -> &Node {
        &self.root
    }

    /// The focused pane.
    #[must_use]
    pub fn focus(&self) -> PaneId {
        self.focus
    }

    /// Title of the focused pane, empty until it emits `OSC 0`/`OSC 2`.
    #[must_use]
    pub fn title(&self) -> &str {
        self.titles
            .get(&self.focus)
            .map(String::as_str)
            .unwrap_or("")
    }

    /// Title currently remembered for one pane.
    #[must_use]
    pub fn pane_title(&self, pane: PaneId) -> &str {
        self.titles.get(&pane).map(String::as_str).unwrap_or("")
    }

    /// Updates the focused pane's title.
    pub fn set_title(&mut self, title: impl Into<String>) {
        let focus = self.focus;
        self.set_pane_title(focus, title);
    }

    /// Updates one pane's title without disturbing its siblings.
    pub fn set_pane_title(&mut self, pane: PaneId, title: impl Into<String>) {
        if self.root.panes().contains(&pane) {
            self.titles.insert(pane, title.into());
        }
    }

    /// Whether a command is running in the focused pane.
    #[must_use]
    pub fn is_running(&self) -> bool {
        self.running
    }

    /// Records the running state of the focused pane.
    pub fn set_running(&mut self, running: bool) {
        self.running = running;
    }

    /// Whether the last command exited non-zero.
    #[must_use]
    pub fn failed(&self) -> bool {
        self.failed
    }

    /// Records the last exit status; a success clears the failure mark.
    pub fn set_last_status(&mut self, status: Option<i32>) {
        self.failed = status.is_some_and(|code| code != 0);
    }

    /// Directory reported by the focused pane.
    #[must_use]
    pub fn cwd(&self) -> Option<&std::path::Path> {
        self.cwd.as_deref()
    }

    /// Records a directory for the focused pane.
    pub fn set_cwd(&mut self, cwd: std::path::PathBuf) {
        self.cwd = Some(cwd);
    }

    /// Every pane.
    #[must_use]
    pub fn panes(&self) -> Vec<PaneId> {
        self.root.panes()
    }

    /// Splits the focused pane; the new pane becomes focused.
    pub fn split(&mut self, orientation: Orientation, new: PaneId) -> bool {
        let split = self.root.split(self.focus, orientation, new);
        if split {
            self.focus = new;
        }
        split
    }

    /// Focuses `pane` when it belongs to this tab.
    pub fn focus_pane(&mut self, pane: PaneId) -> bool {
        if self.root.panes().contains(&pane) {
            self.focus = pane;
            true
        } else {
            false
        }
    }

    /// Closes `pane`, moving focus to a neighbour.
    ///
    /// Returns `false` when `pane` was the last one, which the caller turns into
    /// closing the tab.
    pub fn close(&mut self, pane: PaneId) -> bool {
        if !self.root.close(pane) {
            return false;
        }
        self.titles.remove(&pane);
        if self.focus == pane {
            self.focus = self.root.panes().first().copied().unwrap_or(pane);
        }
        true
    }

    /// Moves focus to the next pane.
    pub fn focus_next(&mut self) {
        self.focus = self.root.next_pane(self.focus);
    }

    /// Moves focus to the previous pane.
    pub fn focus_previous(&mut self) {
        self.focus = self.root.previous_pane(self.focus);
    }

    /// Moves focus in `direction`, staying put at an edge.
    pub fn focus_direction(&mut self, direction: Direction) {
        if let Some(pane) = self.root.pane_in_direction(self.focus, direction) {
            self.focus = pane;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_nest_and_focus_moves_to_the_new_pane() {
        let mut tab = Tab::new(1);
        assert!(tab.split(Orientation::Horizontal, 2));
        assert_eq!(tab.focus(), 2);
        assert!(tab.split(Orientation::Vertical, 3));
        assert_eq!(tab.panes(), vec![1, 2, 3]);
        assert_eq!(tab.focus(), 3);
    }

    #[test]
    fn closing_a_pane_promotes_its_sibling() {
        let mut tab = Tab::new(1);
        tab.split(Orientation::Horizontal, 2);
        assert!(tab.close(2));
        assert_eq!(tab.panes(), vec![1]);
        assert_eq!(tab.focus(), 1);
    }

    #[test]
    fn closing_the_last_pane_reports_empty_tab() {
        let mut tab = Tab::new(7);
        assert!(!tab.close(7));
    }

    #[test]
    fn closing_an_unknown_pane_is_a_no_op() {
        let mut tab = Tab::new(1);
        tab.split(Orientation::Horizontal, 2);
        assert!(tab.close(99));
        assert_eq!(tab.panes(), vec![1, 2]);
    }

    #[test]
    fn closing_a_deep_pane_keeps_the_other_branches() {
        let mut tab = Tab::new(1);
        tab.split(Orientation::Horizontal, 2);
        tab.split(Orientation::Vertical, 3);
        tab.split(Orientation::Horizontal, 4);
        assert_eq!(tab.panes(), vec![1, 2, 3, 4]);
        assert!(tab.close(3));
        assert_eq!(tab.panes(), vec![1, 2, 4]);
        assert!(tab.close(2));
        assert_eq!(tab.panes(), vec![1, 4]);
    }

    #[test]
    fn focus_wraps_in_reading_order() {
        let mut tab = Tab::new(1);
        tab.split(Orientation::Horizontal, 2);
        tab.split(Orientation::Vertical, 3);
        tab.focus_pane(1);
        tab.focus_previous();
        assert_eq!(tab.focus(), 3);
        tab.focus_next();
        assert_eq!(tab.focus(), 1);
    }

    #[test]
    fn directional_focus_respects_the_layout() {
        let mut tab = Tab::new(1);
        tab.split(Orientation::Horizontal, 2);
        tab.split(Orientation::Vertical, 3);
        // 1 | (2 over 3)
        tab.focus_pane(1);
        assert_eq!(tab.root().pane_in_direction(1, Direction::Right), Some(2));
        assert_eq!(tab.root().pane_in_direction(1, Direction::Up), None);
        assert_eq!(tab.root().pane_in_direction(2, Direction::Down), Some(3));
        assert_eq!(tab.root().pane_in_direction(3, Direction::Left), Some(1));
        assert_eq!(tab.root().pane_in_direction(2, Direction::Left), Some(1));
    }

    #[test]
    fn layout_rectangles_tile_the_area() {
        let mut tab = Tab::new(1);
        tab.split(Orientation::Horizontal, 2);
        tab.split(Orientation::Vertical, 3);
        let mut rects = Vec::new();
        tab.root().layout(0.0, 0.0, 100.0, 50.0, &mut rects);
        assert_eq!(rects.len(), 3);
        let total: f64 = rects.iter().map(|(_, r)| r.width * r.height).sum();
        assert!((total - 5000.0).abs() < 1e-6);
        for (_, rect) in &rects {
            assert!(rect.width > 0.0 && rect.height > 0.0);
        }
    }

    #[test]
    fn titles_are_stored_and_follow_the_focused_pane() {
        let mut tab = Tab::new(1);
        assert_eq!(tab.title(), "");
        tab.set_title("shell one");
        tab.split(Orientation::Horizontal, 2);
        assert_eq!(tab.focus(), 2);
        assert_eq!(tab.title(), "", "a fresh split has no title yet");
        tab.set_pane_title(2, "codex");
        assert_eq!(tab.title(), "codex");
        tab.focus_pane(1);
        assert_eq!(tab.title(), "shell one");
        tab.set_pane_title(2, "updated");
        assert_eq!(tab.title(), "shell one", "background titles stay hidden");
        tab.focus_pane(2);
        assert_eq!(tab.title(), "updated");
        assert!(tab.close(2));
        assert_eq!(tab.title(), "shell one");
    }

    #[test]
    fn tab_keeps_title_and_directory() {
        let mut tab = Tab::new(1);
        tab.set_title("nvim src/main.rs");
        assert_eq!(tab.title(), "nvim src/main.rs");
        assert_eq!(tab.pane_title(1), "nvim src/main.rs");
        assert!(tab.cwd().is_none());
        tab.set_cwd("/home/user/project".into());
        assert_eq!(tab.cwd(), Some(std::path::Path::new("/home/user/project")));
        assert!(!tab.is_running());
        tab.set_running(true);
        assert!(tab.is_running());
        tab.set_last_status(Some(0));
        assert!(!tab.failed());
        tab.set_last_status(Some(130));
        assert!(tab.failed());
        tab.set_last_status(None);
        assert!(!tab.failed());
    }
}
