//! Windows-style snapping geometry.
//!
//! The calculator is pure: callers pass the current output/work-area size and a
//! [`SnapState`], and get back the exact target geometry. A snapped window
//! remembers the floating geometry it had beforehand so restoring is lossless.

/// Integer rectangle in logical compositor coordinates.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Rect {
    /// Creates a rectangle from position and size.
    #[must_use]
    pub const fn new(x: i32, y: i32, width: i32, height: i32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    /// Creates a rectangle anchored at the origin.
    #[must_use]
    pub const fn from_size(width: i32, height: i32) -> Self {
        Self::new(0, 0, width, height)
    }

    /// True when the rectangle has no area.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.width <= 0 || self.height <= 0
    }

    /// Right edge (exclusive).
    #[must_use]
    pub const fn right(&self) -> i32 {
        self.x + self.width
    }

    /// Bottom edge (exclusive).
    #[must_use]
    pub const fn bottom(&self) -> i32 {
        self.y + self.height
    }

    /// Clamps the rectangle inside `bounds`, preserving size where possible.
    #[must_use]
    pub fn clamp_to(self, bounds: Rect) -> Self {
        let width = self.width.min(bounds.width);
        let height = self.height.min(bounds.height);
        let x = self.x.clamp(bounds.x, bounds.right() - width);
        let y = self.y.clamp(bounds.y, bounds.bottom() - height);
        Self::new(x, y, width, height)
    }
}

/// A snap state for a single window.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SnapState {
    /// Free-floating window.
    #[default]
    Floating,
    /// Occupies the left half of the work area.
    LeftHalf,
    /// Occupies the right half of the work area.
    RightHalf,
    /// Fills the whole work area.
    Maximized,
}

impl SnapState {
    /// The `xdg_toplevel` tiled edges this state implies, or `None` when free.
    ///
    /// Returned as `(left, right, top, bottom)` like the protocol states.
    #[must_use]
    #[cfg_attr(not(test), allow(dead_code))]
    pub const fn tiled_edges(self) -> Option<(bool, bool, bool, bool)> {
        match self {
            Self::Floating => None,
            Self::LeftHalf => Some((true, false, true, true)),
            Self::RightHalf => Some((false, true, true, true)),
            Self::Maximized => Some((true, true, true, true)),
        }
    }

    /// True when the window should drop its rounded frame.
    #[must_use]
    pub const fn is_snapped(self) -> bool {
        !matches!(self, Self::Floating)
    }
}

/// The `xdg_toplevel` state bits a snap state implies.
///
/// Maximized and tiled are mutually exclusive: a client that receives both
/// draws maximized chrome with tiled corners, which is the CSD/GTK4 bug this
/// type exists to prevent.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ToplevelFlags {
    /// `xdg_toplevel::State::Maximized`.
    pub maximized: bool,
    /// `xdg_toplevel::State::TiledLeft`.
    pub tiled_left: bool,
    /// `xdg_toplevel::State::TiledRight`.
    pub tiled_right: bool,
    /// `xdg_toplevel::State::TiledTop`.
    pub tiled_top: bool,
    /// `xdg_toplevel::State::TiledBottom`.
    pub tiled_bottom: bool,
}

impl ToplevelFlags {
    /// True when the window is drawn as a full maximized window.
    #[must_use]
    #[cfg_attr(not(test), allow(dead_code))]
    pub const fn is_maximized(self) -> bool {
        self.maximized
    }

    /// True when any edge is tiled.
    #[must_use]
    #[cfg_attr(not(test), allow(dead_code))]
    pub const fn is_tiled(self) -> bool {
        self.tiled_left || self.tiled_right || self.tiled_top || self.tiled_bottom
    }
}

/// The protocol state bits for `state`.
#[must_use]
pub const fn toplevel_flags(state: SnapState) -> ToplevelFlags {
    match state {
        SnapState::Floating => ToplevelFlags {
            maximized: false,
            tiled_left: false,
            tiled_right: false,
            tiled_top: false,
            tiled_bottom: false,
        },
        SnapState::LeftHalf => ToplevelFlags {
            maximized: false,
            tiled_left: true,
            tiled_right: false,
            tiled_top: true,
            tiled_bottom: true,
        },
        SnapState::RightHalf => ToplevelFlags {
            maximized: false,
            tiled_left: false,
            tiled_right: true,
            tiled_top: true,
            tiled_bottom: true,
        },
        SnapState::Maximized => ToplevelFlags {
            maximized: true,
            tiled_left: false,
            tiled_right: false,
            tiled_top: false,
            tiled_bottom: false,
        },
    }
}

/// The workspace-local x a snapped window is painted at.
///
/// A client may clamp its configure at its own minimum width (`delima-settings`
/// asks for 760px), leaving a `RightHalf` window wider than half the output. It
/// must then slide left so its right edge stays inside the work area instead of
/// clipping off-screen.
#[must_use]
pub fn snapped_local_x(state: SnapState, work_area: Rect, committed_width: i32) -> i32 {
    let target = snapped_geometry(state, work_area);
    if state == SnapState::RightHalf && committed_width > target.width {
        (work_area.right() - committed_width).max(work_area.x)
    } else {
        target.x
    }
}

/// The content size to park in `restore_size` after a snap transition.
///
/// Entering a snapped state must leave `restore_size` alone (`None`): the true
/// pre-snap float already lives in [`Snap`], and overwriting it with the
/// half-screen target is what made restores grow or shrink.
#[must_use]
pub fn restore_size_after_snap(state: SnapState, content_target: Rect) -> Option<(i32, i32)> {
    if state.is_snapped() {
        None
    } else {
        Some((content_target.width, content_target.height))
    }
}

/// Snapping state machine for one window.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Snap {
    state: SnapState,
    /// Geometry to restore when leaving the snapped state.
    floating: Option<Rect>,
}

impl Snap {
    /// A fresh floating window with no saved geometry.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            state: SnapState::Floating,
            floating: None,
        }
    }

    /// Current snap state.
    #[must_use]
    pub const fn state(&self) -> SnapState {
        self.state
    }

    /// Geometry to restore after unsnapping, if any.
    #[must_use]
    pub const fn floating_geometry(&self) -> Option<Rect> {
        self.floating
    }

    /// Records the current geometry as the restore target.
    ///
    /// Ignored while snapped so re-snapping cannot overwrite the original
    /// floating placement with an already-snapped rectangle.
    pub fn remember_floating(&mut self, geometry: Rect) {
        if self.state == SnapState::Floating && !geometry.is_empty() {
            self.floating = Some(geometry);
        }
    }

    /// Consumes the saved floating geometry once a floating configure applied it.
    ///
    /// A floating window that keeps a restore target forever replays its old
    /// size on every later `configure_window`, undoing user/CSD resizes.
    pub fn take_floating(&mut self) -> Option<Rect> {
        self.floating.take()
    }

    /// Applies a snap state and returns the geometry the window must take.
    ///
    /// `current` is the window's present geometry; it is saved when entering a
    /// snapped state from floating. Snapping to the same state twice is
    /// idempotent.
    pub fn set(&mut self, state: SnapState, work_area: Rect, current: Rect) -> Option<Rect> {
        if state == SnapState::Floating {
            return self.restore(work_area);
        }
        // Save the floating geometry whenever we do not already hold one. A
        // window that was snapped, restored and snapped again must still be
        // able to return to its original floating placement (or to the
        // placement it had right before this snap, if none was saved).
        if self.state == SnapState::Floating || self.floating.is_none() {
            self.remember_floating(current);
        }
        self.state = state;
        Some(snapped_geometry(state, work_area))
    }

    /// Returns to floating, restoring the exact saved geometry.
    ///
    /// The rectangle is returned verbatim: clamping it would silently drift the
    /// window away from where the user left it. Only a completely off-screen
    /// rectangle is nudged back into view.
    ///
    /// `None` means there was nothing to restore (the window was never snapped).
    pub fn restore(&mut self, work_area: Rect) -> Option<Rect> {
        if self.state == SnapState::Floating {
            return None;
        }
        self.state = SnapState::Floating;
        self.floating.take().map(|geometry| {
            let visible = geometry.right() > work_area.x
                && geometry.x < work_area.right()
                && geometry.bottom() > work_area.y
                && geometry.y < work_area.bottom();
            if visible {
                geometry
            } else {
                geometry.clamp_to(work_area)
            }
        })
    }
}

/// Distance from the usable area's top edge within which a titlebar drag
/// arms the maximize preview, in logical pixels.
pub const MAXIMIZE_DRAG_EDGE: f64 = 8.0;

/// Whether a titlebar drag at `(pointer_x, pointer_y)` should preview
/// maximizing into `work_area`.
///
/// The pointer must be inside the usable area horizontally and no further than
/// [`MAXIMIZE_DRAG_EDGE`] below its top edge. Everything above the usable area
/// still counts: the work area is what a maximize *fills*, while the trigger is
/// the top of the output. A bottom panel therefore never creates a fake edge,
/// and a top-docked exclusive layer keeps the whole strip above it armed.
#[must_use]
pub fn reaches_maximize_edge(work_area: Rect, pointer_x: f64, pointer_y: f64) -> bool {
    !work_area.is_empty()
        && pointer_x >= f64::from(work_area.x)
        && pointer_x < f64::from(work_area.right())
        && pointer_y <= f64::from(work_area.y) + MAXIMIZE_DRAG_EDGE
}

/// Computes the target geometry for a snap state within `work_area`.
///
/// Odd widths give the extra pixel to the left/right half respectively, so the
/// two halves always tile the work area exactly with no gap or overlap.
#[must_use]
pub fn snapped_geometry(state: SnapState, work_area: Rect) -> Rect {
    match state {
        SnapState::Floating => work_area,
        SnapState::Maximized => work_area,
        SnapState::LeftHalf => Rect::new(
            work_area.x,
            work_area.y,
            half_running(work_area.width),
            work_area.height,
        ),
        SnapState::RightHalf => {
            let left = half_running(work_area.width);
            Rect::new(
                work_area.x + left,
                work_area.y,
                work_area.width - left,
                work_area.height,
            )
        }
    }
}

/// Ceiling halving without unstable integer rounding APIs.
#[must_use]
fn half_running(value: i32) -> i32 {
    (value + 1) / 2
}

#[cfg(test)]
mod tests {
    use super::*;

    const WORK: Rect = Rect::new(0, 0, 1920, 1080);

    #[test]
    fn left_half_covers_exact_left_half() {
        assert_eq!(
            snapped_geometry(SnapState::LeftHalf, WORK),
            Rect::new(0, 0, 960, 1080)
        );
    }

    #[test]
    fn right_half_starts_where_left_ends() {
        assert_eq!(
            snapped_geometry(SnapState::RightHalf, WORK),
            Rect::new(960, 0, 960, 1080)
        );
    }

    #[test]
    fn halves_tile_odd_widths_without_gap_or_overlap() {
        let work = Rect::new(0, 0, 1365, 768);
        let left = snapped_geometry(SnapState::LeftHalf, work);
        let right = snapped_geometry(SnapState::RightHalf, work);
        assert_eq!(left.width + right.width, work.width);
        assert_eq!(right.x, left.right());
        assert_eq!(left.height, work.height);
        assert_eq!(right.height, work.height);
    }

    #[test]
    fn maximized_fills_work_area_including_offset() {
        let work = Rect::new(0, 32, 2560, 1408);
        assert_eq!(snapped_geometry(SnapState::Maximized, work), work);
    }

    #[test]
    fn take_floating_consumes_the_restore_target() {
        let mut snap = Snap::new();
        let floating = Rect::new(200, 150, 800, 600);
        snap.set(SnapState::Maximized, WORK, floating);
        assert_eq!(snap.take_floating(), Some(floating));
        assert_eq!(snap.floating_geometry(), None);
        // While still maximized, restoring has no stale target left.
        assert_eq!(snap.restore(WORK), None);
        assert_eq!(snap.state(), SnapState::Floating);
        assert!(snap.take_floating().is_none());
    }

    #[test]
    fn snap_saves_floating_geometry_and_restores_it() {
        let mut snap = Snap::new();
        let floating = Rect::new(200, 150, 800, 600);

        assert_eq!(
            snap.set(SnapState::LeftHalf, WORK, floating),
            Some(Rect::new(0, 0, 960, 1080))
        );
        assert_eq!(snap.floating_geometry(), Some(floating));

        // Moving to another snap must not overwrite the original geometry.
        snap.set(SnapState::RightHalf, WORK, Rect::new(960, 0, 960, 1080));
        assert_eq!(snap.floating_geometry(), Some(floating));

        assert_eq!(snap.restore(WORK), Some(floating));
        assert_eq!(snap.state(), SnapState::Floating);
        assert_eq!(snap.floating_geometry(), None);
    }

    #[test]
    fn restore_clamps_to_shrunk_work_area() {
        let mut snap = Snap::new();
        snap.set(SnapState::Maximized, WORK, Rect::new(1700, 900, 800, 600));
        let smaller = Rect::new(0, 0, 1280, 720);
        let restored = snap.restore(smaller).expect("saved geometry");
        assert_eq!(restored, Rect::new(1280 - 800, 720 - 600, 800, 600));
        assert_eq!(restored.right(), 1280);
        assert_eq!(restored.bottom(), 720);
    }

    #[test]
    fn restore_while_floating_is_a_noop() {
        let mut snap = Snap::new();
        assert_eq!(snap.restore(WORK), None);
        assert_eq!(snap.state(), SnapState::Floating);
    }

    #[test]
    fn maximized_and_tiled_bits_are_mutually_exclusive() {
        let maximized = toplevel_flags(SnapState::Maximized);
        assert!(maximized.is_maximized());
        assert!(!maximized.is_tiled(), "maximized must not also be tiled");

        // Maximized -> LeftHalf must drop Maximized while keeping TiledLeft.
        let left = toplevel_flags(SnapState::LeftHalf);
        assert!(!left.is_maximized());
        assert!(left.tiled_left && left.tiled_top && left.tiled_bottom);
        assert!(!left.tiled_right);

        let right = toplevel_flags(SnapState::RightHalf);
        assert!(!right.is_maximized());
        assert!(right.tiled_right && right.tiled_top && right.tiled_bottom);
        assert!(!right.tiled_left);

        let floating = toplevel_flags(SnapState::Floating);
        assert!(!floating.is_maximized());
        assert!(!floating.is_tiled());
    }

    #[test]
    fn an_oversized_right_half_slides_inside_the_work_area() {
        // The live regression: a 1280x704 panel, a client whose minimum width
        // is 760px, snapped to the right half (640px wide).
        let work = Rect::new(0, 0, 1280, 704);
        assert_eq!(
            snapped_geometry(SnapState::RightHalf, work),
            Rect::new(640, 0, 640, 704)
        );
        assert_eq!(snapped_local_x(SnapState::RightHalf, work, 760), 520);
        assert_eq!(
            snapped_local_x(SnapState::RightHalf, work, 760) + 760,
            work.right(),
            "the right edge must not clip off-screen"
        );
        // A window that fits keeps the exact half position.
        assert_eq!(snapped_local_x(SnapState::RightHalf, work, 640), 640);
        assert_eq!(snapped_local_x(SnapState::RightHalf, work, 400), 640);
        // The left half never moves: its overflow goes right, not off-screen.
        assert_eq!(snapped_local_x(SnapState::LeftHalf, work, 760), 0);
        // A window wider than the whole output pins to the left edge.
        assert_eq!(snapped_local_x(SnapState::RightHalf, work, 1400), 0);
    }

    #[test]
    fn entering_a_snap_never_overwrites_the_saved_float_size() {
        let work = Rect::new(0, 0, 1280, 704);
        let half = snapped_geometry(SnapState::RightHalf, work);
        assert_eq!(restore_size_after_snap(SnapState::RightHalf, half), None);
        assert_eq!(restore_size_after_snap(SnapState::Maximized, work), None);
        let restored = Rect::new(120, 90, 800, 600);
        assert_eq!(
            restore_size_after_snap(SnapState::Floating, restored),
            Some((800, 600))
        );
    }

    #[test]
    fn tiled_edges_match_protocol_states() {
        assert_eq!(SnapState::Floating.tiled_edges(), None);
        assert_eq!(
            SnapState::LeftHalf.tiled_edges(),
            Some((true, false, true, true))
        );
        assert_eq!(
            SnapState::RightHalf.tiled_edges(),
            Some((false, true, true, true))
        );
        assert_eq!(
            SnapState::Maximized.tiled_edges(),
            Some((true, true, true, true))
        );
        assert!(SnapState::Maximized.is_snapped());
        assert!(!SnapState::Floating.is_snapped());
    }

    #[test]
    fn restore_geometry_keeps_original_size() {
        let mut snap = Snap::new();
        snap.set(SnapState::RightHalf, WORK, Rect::new(300, 200, 1024, 700));
        let restored = snap.restore(WORK).expect("saved geometry");
        assert_eq!(restored.width, 1024);
        assert_eq!(restored.height, 700);
        assert!(WORK.width >= restored.right());
    }

    #[test]
    fn maximize_unmaximize_restores_exact_location_and_size() {
        let mut snap = Snap::new();
        let floating = Rect::new(120, 90, 1172, 764);
        let work = Rect::new(0, 0, 1278, 692);

        // Maximize: must fill the work area and remember the float exactly.
        let maximized = snap
            .set(SnapState::Maximized, work, floating)
            .expect("target");
        assert_eq!(maximized, work);
        assert_eq!(snap.floating_geometry(), Some(floating));

        // Unmaximize: exact (loc, size), no clamping or drift.
        let restored = snap.restore(work).expect("saved geometry");
        assert_eq!(restored, floating);
        assert_eq!((restored.x, restored.y), (120, 90));
        assert_eq!((restored.width, restored.height), (1172, 764));
        assert_eq!(snap.state(), SnapState::Floating);
    }

    #[test]
    fn repeated_maximize_cycles_do_not_drift() {
        let mut snap = Snap::new();
        let floating = Rect::new(240, 180, 900, 600);
        let work = Rect::new(0, 0, 1920, 1080);
        snap.set(SnapState::Maximized, work, floating);

        for _ in 0..5 {
            let restored = snap.restore(work).expect("saved geometry");
            assert_eq!(restored, floating, "drifted across cycles");
            snap.set(SnapState::Maximized, work, restored);
        }
        assert_eq!(snap.restore(work), Some(floating));
    }

    #[test]
    fn maximize_from_snapped_state_still_restores_the_float() {
        let mut snap = Snap::new();
        let floating = Rect::new(100, 100, 800, 500);
        let work = Rect::new(0, 0, 1278, 692);

        snap.set(SnapState::LeftHalf, work, floating);
        snap.set(
            SnapState::Maximized,
            work,
            snapped_geometry(SnapState::LeftHalf, work),
        );

        // The original float survives the intermediate snap.
        assert_eq!(snap.restore(work), Some(floating));
    }

    #[test]
    fn restore_keeps_a_partially_offscreen_float_verbatim() {
        let mut snap = Snap::new();
        let floating = Rect::new(1100, 500, 800, 600);
        let work = Rect::new(0, 0, 1278, 692);
        snap.set(SnapState::Maximized, work, floating);
        // Still partially visible, so it must not be nudged.
        assert_eq!(snap.restore(work), Some(floating));
    }

    #[test]
    fn fully_offscreen_float_is_brought_back_into_view() {
        let mut snap = Snap::new();
        let offscreen = Rect::new(4000, 3000, 400, 300);
        let work = Rect::new(0, 0, 1278, 692);
        snap.set(SnapState::Maximized, work, offscreen);
        let restored = snap.restore(work).expect("saved geometry");
        assert!(restored.right() <= work.right());
        assert!(restored.bottom() <= work.bottom());
        assert_eq!((restored.width, restored.height), (400, 300));
    }

    #[test]
    fn maximize_edge_arms_only_inside_the_usable_top_band() {
        // A bottom panel shrinks the work area; its top edge is still y = 0.
        let work = Rect::new(0, 0, 1920, 1040);
        assert!(reaches_maximize_edge(work, 0.0, 0.0));
        assert!(reaches_maximize_edge(work, 1919.0, 8.0));
        assert!(!reaches_maximize_edge(work, 960.0, 8.5));
        // Outside the output horizontally.
        assert!(!reaches_maximize_edge(work, -0.5, 0.0));
        assert!(!reaches_maximize_edge(work, 1920.0, 0.0));
    }

    #[test]
    fn maximize_edge_follows_a_top_docked_reservation() {
        // A top exclusive layer moves the usable top down. Everything above it
        // (the layer's own strip and the raw output top) is still the top of
        // the output, so only the band below the usable edge is limited.
        let work = Rect::new(0, 48, 1920, 1032);
        assert!(reaches_maximize_edge(work, 960.0, 0.0));
        assert!(reaches_maximize_edge(work, 960.0, 40.0));
        assert!(reaches_maximize_edge(work, 960.0, 56.0));
        assert!(!reaches_maximize_edge(work, 960.0, 56.5));
    }

    #[test]
    fn maximize_edge_ignores_an_empty_work_area() {
        assert!(!reaches_maximize_edge(Rect::new(0, 0, 0, 0), 0.0, 0.0));
        assert!(!reaches_maximize_edge(Rect::new(0, 0, 1920, 0), 960.0, 0.0));
    }
}
