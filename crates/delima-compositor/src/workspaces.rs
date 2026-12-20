//! Workspace bookkeeping for the compositor.
//!
//! Pure state: no GTK, no Wayland types. The compositor maps its own window
//! identifiers (opaque `u64` handles) to workspace indices so it can decide what
//! to map into the `Space` when the active workspace changes.
//!
//! The workspace *set* is dynamic: the shell can add workspaces (up to
//! [`MAX_WORKSPACES`]) and remove them again. Removal never loses a window:
//! everything on the removed workspace migrates to the previous one, and the
//! last remaining workspace cannot be removed.

use std::time::{Duration, Instant};

/// Workspaces a fresh session starts with.
pub const WORKSPACE_COUNT: usize = 4;

/// Lower bound on the workspace set size.
pub const MIN_WORKSPACES: usize = 4;

/// Upper bound on the workspace set size.
pub const MAX_WORKSPACES: usize = 9;

/// Duration of a smooth workspace snap animation.
const SNAP_ANIM_DURATION: Duration = Duration::from_millis(220);

/// Time constant of the free-scroll chase.
///
/// An exponential ease-out with this constant is ~97% settled after 160ms, so a
/// wheel notch glides in rather than jumping, while rapid notches accumulate.
const FREE_SCROLL_TAU: Duration = Duration::from_millis(45);

/// Distance below which the free-scroll chase is considered settled, in px.
const FREE_SCROLL_EPSILON: f64 = 0.5;

/// Total horizontal circumference of the workspace ring in logical pixels.
#[must_use]
pub fn strip_width(count: usize, output_width: f64) -> f64 {
    (count.max(1) as f64) * output_width.max(1.0)
}

/// Normalizes a horizontal ring coordinate into `[0.0, strip_width)`.
#[must_use]
pub fn normalize_x(x: f64, strip_width: f64) -> f64 {
    if strip_width <= 0.0 {
        return 0.0;
    }
    let normalized = x.rem_euclid(strip_width);
    if normalized >= strip_width {
        0.0
    } else {
        normalized
    }
}

/// Normalized camera position in `0..(count * 1000)`.
///
/// `camera_x` lives on a ring `count * output_width` long, so the result wraps
/// at the seam instead of reporting `count * 1000` (which would make a
/// proportional indicator jump past its own end).
#[must_use]
pub fn camera_permille(camera_x: f64, output_width: f64, count: usize) -> u32 {
    let count = count.max(1);
    let output_width = output_width.max(1.0);
    let wrap = (count as f64) * 1000.0;
    if !camera_x.is_finite() {
        return 0;
    }
    let permille = (camera_x / output_width * 1000.0).round();
    let wrapped = permille.rem_euclid(wrap);
    // `wrapped` is in `[0, wrap)`; the cast saturates instead of wrapping.
    wrapped as u32
}

/// Signed shortest modular arc from `from` to `to` on a ring of circumference `strip_width`.
#[must_use]
pub fn shortest_ring_delta(from: f64, to: f64, strip_width: f64) -> f64 {
    if strip_width <= 0.0 {
        return 0.0;
    }
    let raw = (to - from).rem_euclid(strip_width);
    if raw > strip_width * 0.5 {
        raw - strip_width
    } else {
        raw
    }
}

/// Nearest fixed workspace (`1..=count`) for the current `camera_x`.
///
/// Switches at exact workspace midpoints (`(k + 0.5) * output_width`),
/// wrapping cleanly across the `WS count <-> WS 1` seam.
#[must_use]
pub fn nearest_workspace(camera_x: f64, count: usize, output_width: f64) -> usize {
    let count = count.max(1);
    let w = output_width.max(1.0);
    let strip = strip_width(count, w);
    let shifted = normalize_x(camera_x + w * 0.5, strip);
    ((shifted / w) as usize).min(count - 1) + 1
}

/// Logical workspace (`1..=count`) derived from a window's horizontal center.
#[must_use]
pub fn workspace_from_center(world_x: f64, win_w: f64, count: usize, output_width: f64) -> usize {
    let count = count.max(1);
    let w = output_width.max(1.0);
    let strip = strip_width(count, w);
    let center = normalize_x(world_x + win_w * 0.5, strip);
    ((center / w) as usize).min(count - 1) + 1
}

/// Screen-space X coordinate for a window on the ring, or `None` if culled.
///
/// Checks `dx`, `dx - strip_width`, and `dx + strip_width` so windows
/// overhanging across workspace boundaries — including the `WS count <-> WS 1`
/// wrap-around seam — render seamlessly while off-screen windows are culled in
/// `O(1)` time.
#[must_use]
pub fn visible_screen_x(
    world_x: f64,
    win_w: f64,
    camera_x: f64,
    strip_width: f64,
    output_width: f64,
) -> Option<f64> {
    if win_w <= 0.0 || output_width <= 0.0 || strip_width <= 0.0 {
        return None;
    }
    let dx = normalize_x(world_x, strip_width) - normalize_x(camera_x, strip_width);
    [dx, dx - strip_width, dx + strip_width]
        .into_iter()
        .find(|&candidate| candidate + win_w > 0.0 && candidate < output_width)
}

#[derive(Clone, Copy, Debug)]
struct CameraAnimation {
    start_x: f64,
    delta: f64,
    target_x: f64,
    started_at: Instant,
    duration: Duration,
}

/// In-flight free-scroll chase: `camera_x` eases towards `target_x`.
#[derive(Clone, Copy, Debug)]
struct FreeScroll {
    target_x: f64,
    last_tick: Instant,
}

/// Continuous viewport camera along the infinite workspace ring.
#[derive(Clone, Debug)]
pub struct StripCamera {
    camera_x: f64,
    output_width: f64,
    animation: Option<CameraAnimation>,
    free: Option<FreeScroll>,
}

impl StripCamera {
    /// Creates a camera positioned at workspace 1 (`x = 0.0`).
    #[must_use]
    pub fn new(output_width: f64) -> Self {
        Self {
            camera_x: 0.0,
            output_width: output_width.max(1.0),
            animation: None,
            free: None,
        }
    }

    /// Current normalized camera X position in `[0.0, strip_width)`.
    #[must_use]
    pub fn camera_x(&self) -> f64 {
        self.camera_x
    }

    /// Where a free scroll is heading, or the current position when settled.
    #[must_use]
    pub fn target_x(&self) -> f64 {
        self.free.map_or(self.camera_x, |free| free.target_x)
    }

    /// Current logical output width.
    #[must_use]
    pub fn output_width(&self) -> f64 {
        self.output_width
    }

    /// Total ring circumference for `count` workspaces.
    #[must_use]
    pub fn strip_width(&self, count: usize) -> f64 {
        strip_width(count, self.output_width)
    }

    /// True while a smooth snap or free-scroll chase is in flight.
    #[must_use]
    pub fn is_animating(&self) -> bool {
        self.animation.is_some() || self.free.is_some()
    }

    /// True while a free-scroll chase (not a workspace snap) is in flight.
    #[must_use]
    pub fn is_free_scrolling(&self) -> bool {
        self.animation.is_none() && self.free.is_some()
    }

    /// Seeks the camera directly to a normalized ring position.
    ///
    /// The workspace indicator's pill pans continuously; any value wraps into
    /// `[0, strip_width)` and cancels an in-flight animation so the drag is
    /// authoritative.
    pub fn seek_permille(&mut self, permille: u32, count: usize) {
        let strip = self.strip_width(count);
        let target = f64::from(permille) / 1000.0 * self.output_width;
        self.camera_x = normalize_x(target, strip);
        self.animation = None;
        self.free = None;
    }

    /// Queues a continuous free scroll of `delta_px`, easing into it.
    ///
    /// Rapid wheel notches accumulate into one target, so a burst of ticks
    /// glides the strip instead of jumping per notch.
    pub fn pan(&mut self, delta_px: f64, count: usize) {
        self.animation = None;
        let strip = self.strip_width(count);
        let base = self.target_x();
        let target_x = normalize_x(base + delta_px, strip);
        if (target_x - self.camera_x).abs() < FREE_SCROLL_EPSILON {
            self.camera_x = target_x;
            self.free = None;
            return;
        }
        self.free = Some(FreeScroll {
            target_x,
            last_tick: Instant::now(),
        });
    }

    /// Starts a smooth shortest-arc snap animation to `workspace` (`1..=count`).
    pub fn snap_to_workspace(&mut self, workspace: usize, count: usize, now: Instant) {
        let count = count.max(1);
        let index = workspace.clamp(1, count) - 1;
        let strip = self.strip_width(count);
        let target_x = normalize_x((index as f64) * self.output_width, strip);
        // A snap supersedes a free scroll; it starts from wherever the strip is.
        self.free = None;
        let delta = shortest_ring_delta(self.camera_x, target_x, strip);
        if delta.abs() < 0.5 {
            self.camera_x = target_x;
            self.animation = None;
            return;
        }
        self.animation = Some(CameraAnimation {
            start_x: self.camera_x,
            delta,
            target_x,
            started_at: now,
            duration: SNAP_ANIM_DURATION,
        });
    }

    /// Advances an active snap animation or free-scroll chase.
    ///
    /// Returns `true` when `camera_x` changed. The free scroll is an exponential
    /// ease-out: the remaining distance decays with [`FREE_SCROLL_TAU`], so a
    /// wheel notch glides in over ~150ms and settles exactly on its target.
    pub fn tick(&mut self, count: usize, now: Instant) -> bool {
        let strip = self.strip_width(count);
        if let Some(anim) = self.animation {
            let elapsed = now.saturating_duration_since(anim.started_at);
            let t = (elapsed.as_secs_f64() / anim.duration.as_secs_f64()).clamp(0.0, 1.0);
            if t >= 1.0 {
                self.camera_x = normalize_x(anim.target_x, strip);
                self.animation = None;
                return true;
            }
            let eased = 1.0 - (1.0 - t).powi(3);
            self.camera_x = normalize_x(anim.start_x + anim.delta * eased, strip);
            return true;
        }
        let Some(free) = &mut self.free else {
            return false;
        };
        let dt = now.saturating_duration_since(free.last_tick);
        free.last_tick = now;
        let target_x = free.target_x;
        let remaining = shortest_ring_delta(self.camera_x, target_x, strip);
        if remaining.abs() < FREE_SCROLL_EPSILON {
            self.camera_x = normalize_x(target_x, strip);
            self.free = None;
            return true;
        }
        let tau = FREE_SCROLL_TAU.as_secs_f64().max(f64::MIN_POSITIVE);
        let alpha = 1.0 - (-dt.as_secs_f64() / tau).exp();
        self.camera_x = normalize_x(self.camera_x + remaining * alpha, strip);
        true
    }

    /// Completes any in-flight snap or free scroll immediately.
    pub fn finish_animation(&mut self, count: usize) -> bool {
        let target = self
            .animation
            .take()
            .map(|anim| anim.target_x)
            .or_else(|| self.free.take().map(|free| free.target_x));
        let Some(target) = target else {
            return false;
        };
        let strip = self.strip_width(count);
        self.camera_x = normalize_x(target, strip);
        true
    }

    /// Rebases `camera_x` and any active animation when the output width changes.
    pub fn set_output_width(&mut self, new_width: f64, count: usize) {
        let new_width = new_width.max(1.0);
        if (new_width - self.output_width).abs() < f64::EPSILON {
            return;
        }
        let scale = new_width / self.output_width;
        let strip = strip_width(count, new_width);
        self.output_width = new_width;
        self.camera_x = normalize_x(self.camera_x * scale, strip);
        if let Some(anim) = &mut self.animation {
            anim.start_x = normalize_x(anim.start_x * scale, strip);
            anim.delta *= scale;
            anim.target_x = normalize_x(anim.target_x * scale, strip);
        }
        if let Some(free) = &mut self.free {
            free.target_x = normalize_x(free.target_x * scale, strip);
        }
    }

    /// Keeps `camera_x` consistent when a workspace is appended (`old_count -> old_count + 1`).
    pub fn on_workspace_added(&mut self, old_count: usize) {
        let old_strip = strip_width(old_count, self.output_width);
        let new_strip = strip_width(old_count + 1, self.output_width);
        if self.camera_x > old_strip - self.output_width * 0.5 {
            self.camera_x = normalize_x(self.camera_x + self.output_width, new_strip);
        }
        if let Some(anim) = &mut self.animation
            && anim.start_x > old_strip - self.output_width * 0.5
        {
            anim.start_x = normalize_x(anim.start_x + self.output_width, new_strip);
        }
        if let Some(free) = &mut self.free
            && free.target_x > old_strip - self.output_width * 0.5
        {
            free.target_x = normalize_x(free.target_x + self.output_width, new_strip);
        }
    }

    /// Adjusts `camera_x` cleanly when `removed_index` (`0`-based) is removed.
    pub fn on_workspace_removed(
        &mut self,
        removed_index: usize,
        new_active_index: usize,
        old_count: usize,
        now: Instant,
    ) {
        let new_count = old_count.saturating_sub(1).max(1);
        let new_strip = strip_width(new_count, self.output_width);
        let removed_x = (removed_index as f64) * self.output_width;
        if self.camera_x >= removed_x + self.output_width
            || (self.camera_x >= removed_x && removed_index > 0)
        {
            self.camera_x -= self.output_width;
        }
        self.camera_x = normalize_x(self.camera_x, new_strip);
        self.animation = None;
        self.free = None;
        self.snap_to_workspace(new_active_index + 1, new_count, now);
    }
}

/// What removing a workspace did to the windows that lived there.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkspaceRemoval {
    /// The workspace that went away, as a `1..=9` number.
    pub removed: usize,
    /// The workspace its windows were migrated to.
    pub migrated_to: usize,
    /// Window handles that were migrated.
    pub windows: Vec<u64>,
}

/// Tracks which workspace each window lives on and which one is active.
#[derive(Clone, Debug)]
pub struct Workspaces {
    /// `0`-based workspace index of each window handle.
    assignments: Vec<(u64, usize)>,
    active: usize,
    count: usize,
}

impl Default for Workspaces {
    fn default() -> Self {
        Self::new()
    }
}

impl Workspaces {
    /// Creates a set of [`WORKSPACE_COUNT`] workspaces with workspace 1 active.
    #[must_use]
    pub fn new() -> Self {
        Self {
            assignments: Vec::new(),
            active: 0,
            count: WORKSPACE_COUNT,
        }
    }

    /// Active workspace as a `1..=count` number.
    #[must_use]
    pub fn active(&self) -> usize {
        self.active + 1
    }

    /// Number of workspaces currently enabled.
    #[must_use]
    pub fn count(&self) -> usize {
        self.count
    }

    /// Assigns a window to a workspace, clamped to the enabled range.
    ///
    /// Re-assigning an existing handle moves it.
    pub fn assign(&mut self, window: u64, workspace: usize) {
        let index = self.index_of(workspace);
        if let Some(entry) = self.assignments.iter_mut().find(|(id, _)| *id == window) {
            entry.1 = index;
        } else {
            self.assignments.push((window, index));
        }
    }

    /// Workspace of a window, if known.
    #[must_use]
    pub fn workspace_of(&self, window: u64) -> Option<usize> {
        self.assignments
            .iter()
            .find(|(id, _)| *id == window)
            .map(|(_, ws)| ws + 1)
    }

    /// Removes a window (it was closed).
    pub fn remove(&mut self, window: u64) {
        self.assignments.retain(|(id, _)| *id != window);
    }

    /// Switches to a workspace (clamped) and reports whether it changed.
    pub fn activate(&mut self, workspace: usize) -> bool {
        let index = self.index_of(workspace);
        if index == self.active {
            return false;
        }
        self.active = index;
        true
    }

    #[cfg_attr(not(test), allow(dead_code))]
    /// Step the active workspace by `delta`, wrapping around the enabled range.
    pub fn cycle(&mut self, delta: i32) -> bool {
        let count = self.count as i32;
        let next = (self.active as i32 + delta).rem_euclid(count);
        let next = next as usize;
        if next == self.active {
            return false;
        }
        self.active = next;
        true
    }

    /// Handles of every window on the active workspace, in assignment order.
    #[must_use]
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn active_windows(&self) -> Vec<u64> {
        self.windows_on(self.active())
    }

    /// Handles of every window on `workspace`, in assignment order.
    #[must_use]
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn windows_on(&self, workspace: usize) -> Vec<u64> {
        let index = self.index_of(workspace);
        self.assignments
            .iter()
            .filter(|(_, ws)| *ws == index)
            .map(|(id, _)| *id)
            .collect()
    }

    /// True when a window exists on the active workspace.
    #[must_use]
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn contains_on_active(&self, window: u64) -> bool {
        self.workspace_of(window)
            .is_some_and(|ws| ws - 1 == self.active)
    }

    /// Handles that are shown on the active workspace.
    ///
    /// `windows` yields `(handle, minimized)`; minimized windows are filtered
    /// out here because they are not rendered, hit-tested or reachable with
    /// Alt+Tab even though they still belong to their workspace.
    #[must_use]
    pub fn visible_windows<I>(&self, windows: I) -> Vec<u64>
    where
        I: IntoIterator<Item = (u64, bool)>,
    {
        let active = self.active;
        let mut visible: Vec<u64> = windows
            .into_iter()
            .filter(|(handle, minimized)| {
                !minimized
                    && self
                        .assignments
                        .iter()
                        .any(|(id, ws)| id == handle && *ws == active)
            })
            .map(|(handle, _)| handle)
            .collect();
        visible.sort_unstable();
        visible
    }

    /// Total number of tracked windows.
    #[must_use]
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn len(&self) -> usize {
        self.assignments.len()
    }

    /// True when no windows are tracked.
    #[must_use]
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn is_empty(&self) -> bool {
        self.assignments.is_empty()
    }

    /// Adds one workspace, reporting whether the set grew.
    pub fn add(&mut self) -> bool {
        if self.count >= MAX_WORKSPACES {
            return false;
        }
        self.count += 1;
        true
    }

    /// Removes a workspace and migrates its windows to the previous one.
    ///
    /// Returns `None` when the workspace does not exist or is the only one
    /// left: a session always keeps at least [`MIN_WORKSPACES`] workspace.
    pub fn remove_workspace(&mut self, workspace: usize) -> Option<WorkspaceRemoval> {
        if self.count <= MIN_WORKSPACES {
            return None;
        }
        let removed_index = workspace.clamp(1, self.count) - 1;
        // Everything after the removed workspace shifts down one slot; the
        // windows on the removed workspace move to the previous workspace so
        // no application is ever hidden by a removal.
        let target = removed_index.saturating_sub(1);
        let mut migrated = Vec::new();
        for (id, ws) in &mut self.assignments {
            if *ws == removed_index {
                *ws = target;
                migrated.push(*id);
            } else if *ws > removed_index {
                *ws -= 1;
            }
        }
        self.count -= 1;
        if self.active > removed_index {
            self.active -= 1;
        } else if self.active == removed_index {
            self.active = target.min(self.count - 1);
        }
        Some(WorkspaceRemoval {
            removed: removed_index + 1,
            migrated_to: target + 1,
            windows: migrated,
        })
    }

    /// Clamps a `1..=count` workspace number to a `0`-based index.
    fn index_of(&self, workspace: usize) -> usize {
        workspace.clamp(1, self.count.max(MIN_WORKSPACES)) - 1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starts_on_workspace_one_with_nothing_tracked() {
        let workspaces = Workspaces::new();
        assert_eq!(workspaces.active(), 1);
        assert_eq!(workspaces.count(), WORKSPACE_COUNT);
        assert!(workspaces.is_empty());
        assert_eq!(workspaces.active_windows().len(), 0);
    }

    #[test]
    fn assigns_windows_and_reports_their_workspace() {
        let mut workspaces = Workspaces::new();
        workspaces.assign(10, 1);
        workspaces.assign(20, 3);
        assert_eq!(workspaces.workspace_of(10), Some(1));
        assert_eq!(workspaces.workspace_of(20), Some(3));
        assert_eq!(workspaces.workspace_of(30), None);
        assert_eq!(workspaces.len(), 2);
    }

    #[test]
    fn assignment_clamps_out_of_range_workspaces() {
        let mut workspaces = Workspaces::new();
        workspaces.assign(1, 0);
        workspaces.assign(2, 9);
        assert_eq!(workspaces.workspace_of(1), Some(1));
        assert_eq!(workspaces.workspace_of(2), Some(workspaces.count()));
    }

    #[test]
    fn reassigning_moves_a_window_without_duplicating_it() {
        let mut workspaces = Workspaces::new();
        workspaces.assign(7, 1);
        workspaces.assign(7, 4);
        assert_eq!(workspaces.len(), 1);
        assert_eq!(workspaces.workspace_of(7), Some(4));
    }

    #[test]
    fn switching_workspaces_changes_active_window_set() {
        let mut workspaces = Workspaces::new();
        workspaces.assign(1, 1);
        workspaces.assign(2, 2);
        workspaces.assign(3, 2);
        workspaces.assign(4, 4);

        assert_eq!(workspaces.active_windows(), vec![1]);

        assert!(workspaces.activate(2));
        assert_eq!(workspaces.active(), 2);
        assert_eq!(workspaces.active_windows(), vec![2, 3]);

        assert!(workspaces.activate(4));
        assert_eq!(workspaces.active_windows(), vec![4]);

        // Activating the current workspace is not a change.
        assert!(!workspaces.activate(4));
    }

    #[test]
    fn activation_is_clamped_to_the_enabled_range() {
        let mut workspaces = Workspaces::new();
        workspaces.activate(0);
        assert_eq!(workspaces.active(), 1);
        workspaces.activate(99);
        assert_eq!(workspaces.active(), workspaces.count());
    }

    #[test]
    fn cycling_wraps_in_both_directions() {
        let mut workspaces = Workspaces::new();
        assert!(workspaces.cycle(-1));
        assert_eq!(workspaces.active(), workspaces.count());
        assert!(workspaces.cycle(1));
        assert_eq!(workspaces.active(), 1);
        assert!(workspaces.cycle(2));
        assert_eq!(workspaces.active(), 3);
    }

    #[test]
    fn removing_a_window_drops_its_assignment() {
        let mut workspaces = Workspaces::new();
        workspaces.assign(5, 2);
        workspaces.remove(5);
        assert_eq!(workspaces.workspace_of(5), None);
        assert!(workspaces.is_empty());
        assert!(workspaces.windows_on(2).is_empty());
    }

    #[test]
    fn contains_on_active_only_matches_the_visible_workspace() {
        let mut workspaces = Workspaces::new();
        workspaces.assign(1, 1);
        workspaces.assign(2, 2);
        assert!(workspaces.contains_on_active(1));
        assert!(!workspaces.contains_on_active(2));
        workspaces.activate(2);
        assert!(!workspaces.contains_on_active(1));
        assert!(workspaces.contains_on_active(2));
    }

    #[test]
    fn windows_on_lists_each_workspace_independently() {
        let mut workspaces = Workspaces::new();
        workspaces.assign(1, 1);
        workspaces.assign(2, 1);
        workspaces.assign(3, 3);
        assert_eq!(workspaces.windows_on(1), vec![1, 2]);
        assert_eq!(workspaces.windows_on(3), vec![3]);
        assert!(workspaces.windows_on(2).is_empty());
    }

    #[test]
    fn visible_windows_filter_workspace_and_minimized() {
        let mut workspaces = Workspaces::new();
        workspaces.assign(1, 1);
        workspaces.assign(2, 1);
        workspaces.assign(3, 2);

        let windows = [(1, false), (2, true), (3, false)];
        assert_eq!(workspaces.visible_windows(windows), vec![1]);

        workspaces.activate(2);
        assert_eq!(workspaces.visible_windows(windows), vec![3]);

        // Restoring brings it back without touching its workspace.
        workspaces.activate(1);
        assert_eq!(
            workspaces.visible_windows([(1, false), (2, false)]),
            vec![1, 2]
        );
    }

    #[test]
    fn adding_workspaces_is_bounded() {
        let mut workspaces = Workspaces::new();
        let initial = workspaces.count();
        for _ in initial..MAX_WORKSPACES {
            assert!(workspaces.add());
        }
        assert_eq!(workspaces.count(), MAX_WORKSPACES);
        assert!(!workspaces.add());
        assert_eq!(workspaces.count(), MAX_WORKSPACES);
    }

    #[test]
    fn removing_a_workspace_migrates_its_windows_to_the_previous_one() {
        let mut workspaces = Workspaces::new();
        assert!(workspaces.add());
        workspaces.assign(1, 1);
        workspaces.assign(2, 3);
        workspaces.assign(3, 3);
        workspaces.assign(4, 4);

        let removal = workspaces.remove_workspace(3).expect("removable");
        assert_eq!(removal.removed, 3);
        assert_eq!(removal.migrated_to, 2);
        assert_eq!(removal.windows, vec![2, 3]);
        assert_eq!(workspaces.count(), WORKSPACE_COUNT);
        // Migrated windows keep existing, on the previous workspace.
        assert_eq!(workspaces.workspace_of(2), Some(2));
        assert_eq!(workspaces.workspace_of(3), Some(2));
        // Workspaces after the hole shift down.
        assert_eq!(workspaces.workspace_of(4), Some(3));
        assert_eq!(workspaces.workspace_of(1), Some(1));
    }

    #[test]
    fn removing_the_first_workspace_migrates_forward() {
        let mut workspaces = Workspaces::new();
        assert!(workspaces.add());
        workspaces.assign(1, 1);
        workspaces.assign(2, 2);

        let removal = workspaces.remove_workspace(1).expect("removable");
        assert_eq!(removal.migrated_to, 1);
        assert_eq!(workspaces.workspace_of(1), Some(1));
        assert_eq!(workspaces.workspace_of(2), Some(1));
    }

    #[test]
    fn removing_the_active_workspace_moves_activation() {
        let mut workspaces = Workspaces::new();
        assert!(workspaces.add());
        workspaces.activate(3);
        workspaces.remove_workspace(3);
        assert_eq!(workspaces.active(), 2);

        assert!(workspaces.add());
        workspaces.activate(1);
        workspaces.remove_workspace(1);
        assert_eq!(workspaces.active(), 1);
    }

    #[test]
    fn default_and_minimum_workspace_count_is_four() {
        assert_eq!(WORKSPACE_COUNT, 4);
        assert_eq!(MIN_WORKSPACES, 4);
        let mut workspaces = Workspaces::new();
        assert_eq!(workspaces.count(), 4);
        assert!(workspaces.remove_workspace(1).is_none());
        assert!(workspaces.remove_workspace(4).is_none());
        assert_eq!(workspaces.count(), 4);
        assert!(workspaces.add());
        assert_eq!(workspaces.count(), 5);
        assert!(workspaces.remove_workspace(5).is_some());
        assert_eq!(workspaces.count(), 4);
        assert!(workspaces.remove_workspace(4).is_none());
        assert_eq!(workspaces.active(), 1);
    }

    #[test]
    fn ring_wrap_around_and_shortest_arc_math() {
        let w = 1920.0;
        let strip = strip_width(4, w);
        assert_eq!(strip, 7680.0);
        assert_eq!(normalize_x(-200.0, strip), 7480.0);
        assert_eq!(normalize_x(7680.0, strip), 0.0);

        // WS 4 (5760) -> WS 1 (0) moves forward by +1920, not -5760.
        assert_eq!(shortest_ring_delta(5760.0, 0.0, strip), 1920.0);
        // WS 1 (0) -> WS 4 (5760) moves backward by -1920, not +5760.
        assert_eq!(shortest_ring_delta(0.0, 5760.0, strip), -1920.0);

        // Nearest workspace crosses at midpoints including the WS 4 <-> WS 1 seam.
        assert_eq!(nearest_workspace(0.0, 4, w), 1);
        assert_eq!(nearest_workspace(959.0, 4, w), 1);
        assert_eq!(nearest_workspace(960.0, 4, w), 2);
        assert_eq!(nearest_workspace(5760.0, 4, w), 4);
        assert_eq!(nearest_workspace(6719.0, 4, w), 4);
        assert_eq!(nearest_workspace(6720.0, 4, w), 1);
        assert_eq!(nearest_workspace(7679.0, 4, w), 1);
    }

    #[test]
    fn window_overhang_and_culling_across_edges_and_seam() {
        let w = 1920.0;
        let strip = strip_width(4, w);
        let win_w = 800.0;

        // Window on WS 1 overhanging right edge into WS 2 (1500..2300).
        let world_x = 1500.0;
        assert_eq!(workspace_from_center(world_x, win_w, 4, w), 1);
        // Visible on WS 1 (camera_x = 0) and WS 2 (camera_x = 1920).
        assert_eq!(
            visible_screen_x(world_x, win_w, 0.0, strip, w),
            Some(1500.0)
        );
        assert_eq!(
            visible_screen_x(world_x, win_w, 1920.0, strip, w),
            Some(-420.0)
        );
        // Culled on WS 3 and WS 4.
        assert_eq!(visible_screen_x(world_x, win_w, 3840.0, strip, w), None);
        assert_eq!(visible_screen_x(world_x, win_w, 5760.0, strip, w), None);

        // Window dragged past center into WS 2 belongs to WS 2.
        assert_eq!(workspace_from_center(1700.0, win_w, 4, w), 2);

        // Window on WS 4 overhanging right edge across the WS 4 -> WS 1 seam.
        let seam_x = 7480.0; // 7680 - 200 (spans 7480..8280, i.e., -200..600 on WS 1)
        assert_eq!(
            visible_screen_x(seam_x, win_w, 5760.0, strip, w),
            Some(1720.0)
        );
        assert_eq!(visible_screen_x(seam_x, win_w, 0.0, strip, w), Some(-200.0));
        assert_eq!(visible_screen_x(seam_x, win_w, 1920.0, strip, w), None);
        assert_eq!(workspace_from_center(seam_x, win_w, 4, w), 1);
    }

    #[test]
    fn free_scroll_eases_towards_its_target_and_settles() {
        let mut cam = StripCamera::new(1920.0);
        let t0 = Instant::now();

        // A notch queues a chase instead of teleporting.
        cam.pan(120.0, 4);
        assert!(cam.is_free_scrolling());
        assert_eq!(cam.camera_x(), 0.0);
        assert!((cam.target_x() - 120.0).abs() < f64::EPSILON);

        // It advances monotonically and never overshoots.
        let mut last = 0.0;
        let mut frames = 0;
        while cam.is_animating() && frames < 60 {
            frames += 1;
            assert!(cam.tick(4, t0 + Duration::from_millis(16 * frames)));
            assert!(cam.camera_x() >= last, "frame {frames}");
            assert!(cam.camera_x() <= 120.0, "overshoot at {frames}");
            last = cam.camera_x();
        }
        assert!(!cam.is_animating(), "settles within {frames} frames");
        // ~150ms of 16ms frames, i.e. the ease-out this replaces a jump with.
        assert!((5..=20).contains(&frames), "frames={frames}");
        // Settling lands exactly on the target and stops the timer.
        assert_eq!(cam.camera_x(), 120.0);
        assert!(!cam.tick(4, t0 + Duration::from_secs(2)));

        // Rapid notches accumulate into one target.
        cam.pan(120.0, 4);
        cam.pan(120.0, 4);
        cam.pan(120.0, 4);
        assert!((cam.target_x() - 480.0).abs() < f64::EPSILON);
        cam.finish_animation(4);
        assert_eq!(cam.camera_x(), 480.0);
    }

    #[test]
    fn free_scroll_wraps_and_a_snap_supersedes_it() {
        let mut cam = StripCamera::new(1920.0);
        let strip = strip_width(4, 1920.0);
        let t0 = Instant::now();

        // A backward notch from WS 1 wraps to the end of the ring.
        cam.pan(-120.0, 4);
        assert!((cam.target_x() - (strip - 120.0)).abs() < f64::EPSILON);
        // The shortest arc is backward across the seam, not forward.
        cam.tick(4, t0 + Duration::from_millis(16));
        assert!(cam.camera_x() > strip - 120.0);

        // A workspace snap cancels the chase and animates on its own.
        cam.snap_to_workspace(1, 4, t0);
        assert!(!cam.is_free_scrolling());
        assert!(cam.is_animating());
        cam.tick(4, t0 + Duration::from_millis(400));
        assert_eq!(cam.camera_x(), 0.0);
        assert!(!cam.is_animating());
    }

    #[test]
    fn camera_permille_wraps_at_the_ring_seam() {
        // Four 1920px workspaces: the ring is 4000 permille wide.
        assert_eq!(camera_permille(0.0, 1920.0, 4), 0);
        assert_eq!(camera_permille(1920.0, 1920.0, 4), 1000);
        assert_eq!(camera_permille(5760.0, 1920.0, 4), 3000);
        // Just before the seam reports the last slot, never `count * 1000`.
        assert_eq!(camera_permille(7670.0, 1920.0, 4), 3995);
        // Exactly at (or past) the seam wraps to zero.
        assert_eq!(camera_permille(7680.0, 1920.0, 4), 0);
        assert_eq!(camera_permille(9600.0, 1920.0, 4), 1000);
        // Degenerate inputs never panic or divide by zero.
        assert_eq!(camera_permille(f64::NAN, 1920.0, 4), 0);
        assert_eq!(camera_permille(10.0, 0.0, 0), 0);
    }

    #[test]
    fn seek_permille_round_trips_and_wraps() {
        let mut cam = StripCamera::new(1920.0);
        cam.seek_permille(2500, 4);
        assert_eq!(cam.camera_x(), 4800.0);
        assert_eq!(camera_permille(cam.camera_x(), 1920.0, 4), 2500);

        // A pill dragged past the end wraps to the start of the ring.
        cam.seek_permille(4000, 4);
        assert_eq!(cam.camera_x(), 0.0);
        cam.seek_permille(9500, 4);
        assert_eq!(cam.camera_x(), 2880.0);

        // Seeking cancels an in-flight animation: the drag is authoritative.
        cam.snap_to_workspace(4, 4, Instant::now());
        assert!(cam.is_animating());
        cam.seek_permille(500, 4);
        assert!(!cam.is_animating());
        assert_eq!(cam.camera_x(), 960.0);
    }

    #[test]
    fn strip_camera_pans_and_animates_along_shortest_arc() {
        let mut cam = StripCamera::new(1920.0);
        let t0 = Instant::now();
        cam.pan(-300.0, 4);
        cam.finish_animation(4);
        assert_eq!(cam.camera_x(), 7380.0);
        assert!(!cam.is_animating());

        // Snap from WS 4 (5760) to WS 1 (0) animates forward across seam.
        cam.pan(5760.0 - cam.camera_x(), 4);
        cam.finish_animation(4);
        assert_eq!(cam.camera_x(), 5760.0);
        cam.snap_to_workspace(1, 4, t0);
        assert!(cam.is_animating());
        assert!(cam.tick(4, t0 + Duration::from_millis(110)));
        // Mid-animation must be in WS 4 -> WS 1 forward arc (between 5760 and 7680).
        assert!(cam.camera_x() > 5760.0 && cam.camera_x() < 7680.0);
        assert!(cam.tick(4, t0 + Duration::from_millis(300)));
        assert_eq!(cam.camera_x(), 0.0);
        assert!(!cam.is_animating());
    }
}

/// Resolve an explicit snap against the visible viewport, including the seam.
pub fn dominant(x: f64, count: usize, width: f64, focused: Option<usize>) -> usize {
    let n = count.max(1);
    let position = (x / width.max(1.0)).rem_euclid(n as f64);
    let left = position.floor() as usize % n + 1;
    let right = left % n + 1;
    let offset = position.fract() - 0.5;
    if offset.abs() < 1e-9 {
        focused
            .filter(|id| *id == left || *id == right)
            .unwrap_or(left.min(right))
    } else if offset > 0.0 {
        right
    } else {
        left
    }
}
#[test]
fn dominant_middle_click() {
    for (x, f, want) in [
        (55., Some(1), 2),
        (45., Some(2), 1),
        (50., Some(2), 2),
        (50., None, 1),
        (350., None, 1),
        (-50., Some(4), 4),
        (350., Some(3), 1),
    ] {
        assert_eq!(dominant(x, 4, 100., f), want);
    }
}
