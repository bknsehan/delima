//! Interactive pointer grabs: window move and resize.
//!
//! Both client-requested (`xdg_toplevel.move` / `.resize`) and compositor
//! shortcuts (`Alt`+drag) route through these grabs, so window movement behaves
//! identically however it was started.

use crate::managed::ManagedSurface;
use crate::snapping::Rect;
use crate::state::State;
#[allow(unused_imports)]
use smithay::backend::input::ButtonState;
use smithay::desktop::Window;
use smithay::input::SeatHandler;
use smithay::input::pointer::{
    AxisFrame, ButtonEvent, GestureHoldBeginEvent, GestureHoldEndEvent, GesturePinchBeginEvent,
    GesturePinchEndEvent, GesturePinchUpdateEvent, GestureSwipeBeginEvent, GestureSwipeEndEvent,
    GestureSwipeUpdateEvent, GrabStartData, MotionEvent, PointerGrab, PointerInnerHandle,
    RelativeMotionEvent,
};
use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::ResizeEdge;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{Logical, Point};

/// Window location for a move grab.
///
/// Mirrors anvil: the initial window location plus the rounded pointer delta.
/// Deliberately has no clamping or size logic so a window dragged past an
/// output edge keeps its size and clips naturally.
#[must_use]
pub fn moved_location(
    initial_window_location: Point<i32, Logical>,
    initial_pointer_location: Point<f64, Logical>,
    current_pointer_location: Point<f64, Logical>,
) -> Point<i32, Logical> {
    let delta = current_pointer_location - initial_pointer_location;
    initial_window_location + delta.to_i32_round()
}

/// Target size for a resize grab, clamped to the minimum window size.
#[must_use]
pub fn resized_size(
    initial_size: (i32, i32),
    edges: Edges,
    initial_pointer_location: Point<f64, Logical>,
    current_pointer_location: Point<f64, Logical>,
) -> (i32, i32) {
    let delta: Point<i32, Logical> =
        (current_pointer_location - initial_pointer_location).to_i32_round();
    let mut width = initial_size.0;
    let mut height = initial_size.1;
    if edges.left {
        width -= delta.x;
    }
    if edges.right {
        width += delta.x;
    }
    if edges.top {
        height -= delta.y;
    }
    if edges.bottom {
        height += delta.y;
    }
    (width.max(MIN_RESIZE_WIDTH), height.max(MIN_RESIZE_HEIGHT))
}

/// Location after a resize commits a new buffer.
///
/// Sizes here are committed *buffer* sizes, which include any client-side
/// decoration margins. Using the delta between the committed buffer and the
/// buffer at grab start keeps the shift correct even when those margins make
/// the buffer larger than the configured window size.
///
/// Only dragged edges move the origin: a left/top drag shifts it so the
/// opposite corner stays pinned; right/bottom drags leave it untouched.
#[must_use]
pub fn resize_committed_location(
    initial_rect: Rect,
    initial_buffer_size: (i32, i32),
    committed_buffer_size: (i32, i32),
    edges: Edges,
) -> Point<i32, Logical> {
    let dx = if edges.left {
        initial_buffer_size.0 - committed_buffer_size.0
    } else {
        0
    };
    let dy = if edges.top {
        initial_buffer_size.1 - committed_buffer_size.1
    } else {
        0
    };
    Point::from((initial_rect.x + dx, initial_rect.y + dy))
}

/// Resize edges in a backend-agnostic bitfield.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Edges {
    /// Left edge is being dragged.
    pub left: bool,
    /// Right edge is being dragged.
    pub right: bool,
    /// Top edge is being dragged.
    pub top: bool,
    /// Bottom edge is being dragged.
    pub bottom: bool,
}

impl Edges {
    /// Converts a protocol resize edge, treating corners as two edges.
    #[must_use]
    pub fn from_resize_edge(edge: ResizeEdge) -> Self {
        match edge {
            ResizeEdge::Top => Self {
                top: true,
                ..Self::default()
            },
            ResizeEdge::Bottom => Self {
                bottom: true,
                ..Self::default()
            },
            ResizeEdge::Left => Self {
                left: true,
                ..Self::default()
            },
            ResizeEdge::Right => Self {
                right: true,
                ..Self::default()
            },
            ResizeEdge::TopLeft => Self {
                top: true,
                left: true,
                ..Self::default()
            },
            ResizeEdge::TopRight => Self {
                top: true,
                right: true,
                ..Self::default()
            },
            ResizeEdge::BottomLeft => Self {
                bottom: true,
                left: true,
                ..Self::default()
            },
            ResizeEdge::BottomRight => Self {
                bottom: true,
                right: true,
                ..Self::default()
            },
            _ => Self::default(),
        }
    }
}

/// Converts a protocol resize edge into backend-agnostic edges.
#[must_use]
pub fn edges_from_xdg(edge: ResizeEdge) -> Edges {
    Edges::from_resize_edge(edge)
}

/// Parameters captured when a move grab starts.
pub struct MoveStart {
    /// The window being moved.
    pub window: Window,
    /// Window origin at grab start.
    pub origin: Point<i32, Logical>,
    /// Whether the drag started from a titlebar.
    ///
    /// Only titlebar drags (the compositor's SSD bar and a client's
    /// `xdg_toplevel.move` from its headerbar) arm the top-edge maximize
    /// preview. `Alt`+drag and the scripted self-test grab from arbitrary
    /// content and must not.
    pub from_titlebar: bool,
    /// Standard grab metadata (its `location` is the initial pointer position).
    pub start: GrabStartData<State>,
}

/// Moves a window with the pointer.
///
/// Mirrors anvil's `MoveSurfaceGrab`: the window location is always
/// `initial_window_location + (current_pointer - initial_pointer)`, rounded
/// once. No size mutation, no edge clamping — a window dragged past the output
/// edge keeps its size and simply clips.
pub struct MoveGrab {
    start: GrabStartData<State>,
    window: Window,
    initial_window_location: Point<i32, Logical>,
    initial_pointer_location: Point<f64, Logical>,
    /// Titlebar drag, so moving into the work area's top band previews a
    /// maximize and releasing there applies it.
    from_titlebar: bool,
}

impl MoveGrab {
    /// Creates a grab from captured start data.
    #[must_use]
    pub fn new(start_data: MoveStart) -> Self {
        let initial_pointer_location = start_data.start.location;
        Self {
            start: start_data.start,
            window: start_data.window,
            initial_window_location: start_data.origin,
            initial_pointer_location,
            from_titlebar: start_data.from_titlebar,
        }
    }

    /// Computes the window location for a pointer position.
    #[must_use]
    pub fn window_location(&self, current: Point<f64, Logical>) -> Point<i32, Logical> {
        moved_location(
            self.initial_window_location,
            self.initial_pointer_location,
            current,
        )
    }
}

impl PointerGrab<State> for MoveGrab {
    fn motion(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        _focus: Option<(WlSurface, Point<f64, Logical>)>,
        event: &MotionEvent,
    ) {
        let location = self.window_location(event.location);
        if let Some(id) = data.window_id_of(&self.window) {
            data.move_window_during_grab(id, location);
            if self.from_titlebar {
                // Re-evaluated on every motion, so dragging back off the edge
                // cancels the preview before any release can apply it.
                data.update_drag_maximize_preview(id, event.location);
            }
        }
        // Keep the grab silent for clients: no surface motion while moving.
        handle.motion(data, None, event);
    }

    fn relative_motion(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        focus: Option<(WlSurface, Point<f64, Logical>)>,
        event: &RelativeMotionEvent,
    ) {
        handle.relative_motion(data, focus, event);
    }

    fn button(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &ButtonEvent,
    ) {
        handle.button(data, event);
        // Release the grab as soon as the initiating button is released.
        // Waiting for *all* buttons to be up lets the grab stick until a
        // second click, and leaking the release into the client makes the
        // window resize instead of simply ending the drag.
        if event.state == ButtonState::Released && event.button == self.start.button {
            // Snapshot the preview before `unset` clears it: a release at the
            // edge is the only moment the maximize may be applied.
            let maximize = self.from_titlebar
                && data
                    .window_id_of(&self.window)
                    .is_some_and(|id| data.drag_maximize_preview_window() == Some(id));
            handle.unset_grab(self, data, event.serial, event.time, true);
            if maximize {
                // `unset` already settled the drop workspace and cleared the
                // float restore, so this saves exactly the dragged geometry.
                data.maximize_after_drag(&self.window);
            }
        }
    }

    fn axis(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        details: AxisFrame,
    ) {
        handle.axis(data, details);
    }

    fn frame(&mut self, data: &mut State, handle: &mut PointerInnerHandle<'_, State>) {
        handle.frame(data);
    }

    fn gesture_swipe_begin(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GestureSwipeBeginEvent,
    ) {
        handle.gesture_swipe_begin(data, event);
    }

    fn gesture_swipe_update(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GestureSwipeUpdateEvent,
    ) {
        handle.gesture_swipe_update(data, event);
    }

    fn gesture_swipe_end(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GestureSwipeEndEvent,
    ) {
        handle.gesture_swipe_end(data, event);
    }

    fn gesture_pinch_begin(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GesturePinchBeginEvent,
    ) {
        handle.gesture_pinch_begin(data, event);
    }

    fn gesture_pinch_update(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GesturePinchUpdateEvent,
    ) {
        handle.gesture_pinch_update(data, event);
    }

    fn gesture_pinch_end(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GesturePinchEndEvent,
    ) {
        handle.gesture_pinch_end(data, event);
    }

    fn gesture_hold_begin(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GestureHoldBeginEvent,
    ) {
        handle.gesture_hold_begin(data, event);
    }

    fn gesture_hold_end(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GestureHoldEndEvent,
    ) {
        handle.gesture_hold_end(data, event);
    }

    fn start_data(&self) -> &GrabStartData<State> {
        &self.start
    }

    fn unset(&mut self, data: &mut State) {
        data.clear_grab_cursor();
        // A cancelled grab (focus loss, unmap, lock) must never leave the
        // preview on screen; only a release that ran `button` maximizes.
        data.clear_drag_maximize_preview();
        data.finish_window_move(&self.window);
    }
}

/// Minimum window width enforced while resizing.
pub const MIN_RESIZE_WIDTH: i32 = 200;
/// Minimum window height enforced while resizing.
pub const MIN_RESIZE_HEIGHT: i32 = 120;

/// Parameters captured when a resize grab starts.
pub struct ResizeStart {
    /// The resized Wayland or X11 toplevel.
    pub toplevel: ManagedSurface,
    /// Compositor window id.
    pub window_id: usize,
    /// Geometry at grab start.
    pub start_geometry: Rect,
    /// Edges being dragged.
    pub edges: Edges,
    /// Committed buffer size at grab start.
    pub start_buffer_size: (i32, i32),
    /// Standard grab metadata (its `location` is the initial pointer position).
    pub start: GrabStartData<State>,
}

/// Pending resize bookkeeping stored on the toplevel's surface.
///
/// The window's `Space` location is only shifted when the client commits the
/// resized buffer; moving it earlier is what produced the jitter. Stored as a
/// `Cell` because surface state is only reachable immutably.
#[derive(Clone, Copy, Debug)]
pub struct PendingResizeState {
    /// Edges being dragged.
    pub edges: Edges,
    /// Geometry the resize started from.
    pub initial_rect: Rect,
    /// Committed buffer size when the grab started.
    pub start_buffer_size: (i32, i32),
}

/// Resizes a window by sending xdg configure requests.
pub struct ResizeGrab {
    start: GrabStartData<State>,
    toplevel: ManagedSurface,
    window_id: usize,
    start_geometry: Rect,
    edges: Edges,
    initial_pointer_location: Point<f64, Logical>,
    start_buffer_size: (i32, i32),
    last_size: (i32, i32),
}

impl ResizeGrab {
    /// Creates a grab from captured start data.
    #[must_use]
    pub fn new(start_data: ResizeStart) -> Self {
        let initial_pointer_location = start_data.start.location;
        Self {
            start: start_data.start,
            toplevel: start_data.toplevel,
            window_id: start_data.window_id,
            start_geometry: start_data.start_geometry,
            edges: start_data.edges,
            initial_pointer_location,
            start_buffer_size: start_data.start_buffer_size,
            last_size: (
                start_data.start_geometry.width,
                start_data.start_geometry.height,
            ),
        }
    }

    /// Computes the target size for a pointer location.
    ///
    /// Only the size is computed: the position shift for left/top-edge resizes
    /// happens on commit, once the client's new buffer is known.
    #[must_use]
    pub fn target_size(&self, current: Point<f64, Logical>) -> (i32, i32) {
        resized_size(
            (self.start_geometry.width, self.start_geometry.height),
            self.edges,
            self.initial_pointer_location,
            current,
        )
    }

    /// Pending state to record on the surface for the commit handler.
    fn pending(&self) -> PendingResizeState {
        PendingResizeState {
            edges: self.edges,
            initial_rect: self.start_geometry,
            start_buffer_size: self.start_buffer_size,
        }
    }
}

impl PointerGrab<State> for ResizeGrab {
    fn motion(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        _focus: Option<(WlSurface, Point<f64, Logical>)>,
        event: &MotionEvent,
    ) {
        let size = self.target_size(event.location);
        if size == self.last_size {
            handle.motion(data, None, event);
            return;
        }
        self.last_size = size;
        match &self.toplevel {
            ManagedSurface::Wayland(toplevel) => {
                // Record the intent on the surface so `commit` can shift the window's
                // space location for left/top edge resizes - after, and only after, the
                // client committed the new geometry.
                let surface = toplevel.wl_surface().clone();
                let pending = self.pending();
                smithay::wayland::compositor::with_states(&surface, |states| {
                    states
                        .data_map
                        .get_or_insert(|| std::cell::Cell::new(None::<PendingResizeState>))
                        .set(Some(pending));
                });

                toplevel.with_pending_state(|state| {
                    state.size = Some(size.into());
                    state.states.unset(smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::State::TiledTop);
                    state.states.unset(smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::State::TiledBottom);
                    state.states.unset(smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::State::TiledLeft);
                    state.states.unset(smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::State::TiledRight);
                    state.states.unset(smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::State::Maximized);
                    // Advertise bounds well above the target: clients clamp a configure
                    // to the last bounds they saw, which freezes one axis otherwise.
                    state.bounds = Some((state.size.map_or(4096, |s| s.w.max(4096)), 4096).into());
                });
                toplevel.send_configure();
            }
            ManagedSurface::X11(_) => {
                let mut x = self.start_geometry.x;
                let mut y = self.start_geometry.y;
                if self.edges.left {
                    x = self.start_geometry.x + self.start_geometry.width - size.0;
                }
                if self.edges.top {
                    y = self.start_geometry.y + self.start_geometry.height - size.1;
                }
                data.apply_x11_resize(self.window_id, Rect::new(x, y, size.0, size.1));
            }
        }
        handle.motion(data, None, event);
    }

    fn relative_motion(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        focus: Option<(WlSurface, Point<f64, Logical>)>,
        event: &RelativeMotionEvent,
    ) {
        handle.relative_motion(data, focus, event);
    }

    fn button(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &ButtonEvent,
    ) {
        handle.button(data, event);
        // Release the grab as soon as the initiating button is released.
        // Waiting for *all* buttons to be up lets the grab stick until a
        // second click, and leaking the release into the client makes the
        // window resize instead of simply ending the drag.
        if event.state == ButtonState::Released && event.button == self.start.button {
            handle.unset_grab(self, data, event.serial, event.time, true);
        }
    }

    fn axis(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        details: AxisFrame,
    ) {
        handle.axis(data, details);
    }

    fn frame(&mut self, data: &mut State, handle: &mut PointerInnerHandle<'_, State>) {
        handle.frame(data);
    }

    fn gesture_swipe_begin(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GestureSwipeBeginEvent,
    ) {
        handle.gesture_swipe_begin(data, event);
    }

    fn gesture_swipe_update(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GestureSwipeUpdateEvent,
    ) {
        handle.gesture_swipe_update(data, event);
    }

    fn gesture_swipe_end(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GestureSwipeEndEvent,
    ) {
        handle.gesture_swipe_end(data, event);
    }

    fn gesture_pinch_begin(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GesturePinchBeginEvent,
    ) {
        handle.gesture_pinch_begin(data, event);
    }

    fn gesture_pinch_update(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GesturePinchUpdateEvent,
    ) {
        handle.gesture_pinch_update(data, event);
    }

    fn gesture_pinch_end(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GesturePinchEndEvent,
    ) {
        handle.gesture_pinch_end(data, event);
    }

    fn gesture_hold_begin(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GestureHoldBeginEvent,
    ) {
        handle.gesture_hold_begin(data, event);
    }

    fn gesture_hold_end(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GestureHoldEndEvent,
    ) {
        handle.gesture_hold_end(data, event);
    }

    fn start_data(&self) -> &GrabStartData<State> {
        &self.start
    }

    fn unset(&mut self, data: &mut State) {
        data.clear_grab_cursor();
        data.finish_window_resize(self.window_id);
    }
}

/// Compile-time guard that `State` satisfies the seat bounds the grabs need.
fn _assert_seat_handler<S: SeatHandler>() {}
#[allow(dead_code)]
fn _assert_state() {
    _assert_seat_handler::<State>();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pt(x: f64, y: f64) -> Point<f64, Logical> {
        Point::from((x, y))
    }

    #[test]
    fn move_follows_pointer_delta_exactly() {
        let origin = Point::from((100, 200));
        let start = pt(300.0, 300.0);
        assert_eq!(
            moved_location(origin, start, pt(350.0, 340.0)),
            Point::from((150, 240))
        );
    }

    /// A transient dialog is moved by the same `MoveGrab` a normal window
    /// uses, so its geometry must track the pointer exactly and never depend on
    /// the window's size, position or parent.
    #[test]
    fn transient_dialog_drag_matches_window_drag() {
        // A dialog sitting over its parent, grabbed by its header band.
        let dialog_origin = Point::from((420, 260));
        let header = pt(610.0, 274.0);
        let drag = pt(700.0, 330.0);
        let moved = moved_location(dialog_origin, header, drag);
        assert_eq!(moved, Point::from((510, 316)));
        // The offset is the pointer delta alone: the same delta from a
        // different origin moves by exactly the same amount.
        let elsewhere = moved_location(Point::from((0, 0)), header, drag);
        assert_eq!(elsewhere, Point::from((90, 56)));
        assert_eq!(moved.x - dialog_origin.x, elsewhere.x);
        assert_eq!(moved.y - dialog_origin.y, elsewhere.y);
    }

    #[test]
    fn move_is_monotonic_with_no_feedback_jitter() {
        // A window must never oscillate for monotonic pointer motion.
        let origin = Point::from((0, 0));
        let start = pt(500.0, 500.0);
        let mut previous = moved_location(origin, start, start);
        for step in 1..=200 {
            let current = moved_location(origin, start, pt(500.0 + step as f64, 500.0));
            assert!(current.x >= previous.x, "moved backwards at step {step}");
            previous = current;
        }
        assert_eq!(previous.x, 200);
    }

    #[test]
    fn move_past_edge_keeps_size_and_goes_negative() {
        let origin = Point::from((10, 10));
        let start = pt(100.0, 100.0);
        let outside = moved_location(origin, start, pt(-400.0, -300.0));
        assert_eq!(outside, Point::from((-490, -390)));
        // Off-screen, and the move helper never touches size: the window keeps
        // its dimensions and simply clips at the output edge.
        assert!(outside.x < 0 && outside.y < 0);
    }

    #[test]
    fn move_rounds_subpixel_motion_once() {
        let origin = Point::from((0, 0));
        let start = pt(10.0, 10.0);
        assert_eq!(
            moved_location(origin, start, pt(10.4, 10.6)),
            Point::from((0, 1))
        );
        assert_eq!(
            moved_location(origin, start, pt(10.6, 10.4)),
            Point::from((1, 0))
        );
    }

    #[test]
    fn resize_right_grows_without_moving_origin() {
        let size = resized_size(
            (800, 600),
            Edges {
                right: true,
                ..Edges::default()
            },
            pt(0.0, 0.0),
            pt(120.0, 0.0),
        );
        assert_eq!(size, (920, 600));
        // Right-edge resize keeps the top-left corner fixed.
        let rect = Rect::new(50, 60, 800, 600);
        let edges = Edges {
            right: true,
            ..Edges::default()
        };
        assert_eq!(
            resize_committed_location(rect, (800, 600), size, edges),
            Point::from((50, 60))
        );
    }

    #[test]
    fn resize_left_moves_origin_by_the_size_delta() {
        let rect = Rect::new(50, 60, 800, 600);
        let edges = Edges {
            left: true,
            ..Edges::default()
        };
        let size = resized_size((800, 600), edges, pt(0.0, 0.0), pt(-100.0, 0.0));
        assert_eq!(size, (900, 600));
        assert_eq!(
            resize_committed_location(rect, (800, 600), size, edges),
            Point::from((-50, 60))
        );
    }

    #[test]
    fn resize_top_moves_origin_and_corner_stays_pinned() {
        let rect = Rect::new(50, 60, 800, 600);
        let edges = Edges {
            top: true,
            ..Edges::default()
        };
        let size = resized_size((800, 600), edges, pt(0.0, 0.0), pt(0.0, -80.0));
        assert_eq!(size, (800, 680));
        let moved = resize_committed_location(rect, (800, 600), size, edges);
        assert_eq!(moved, Point::from((50, -20)));
        // Bottom edge is unchanged: new y + new height == old y + old height.
        assert_eq!(moved.y + size.1, rect.y + rect.height);
    }

    #[test]
    fn resize_clamps_to_minimum_in_both_axes() {
        let too_small = resized_size(
            (800, 600),
            Edges {
                right: true,
                bottom: true,
                ..Edges::default()
            },
            pt(0.0, 0.0),
            pt(-10_000.0, -10_000.0),
        );
        assert_eq!(too_small, (MIN_RESIZE_WIDTH, MIN_RESIZE_HEIGHT));
    }

    #[test]
    fn corner_resize_moves_origin_by_both_deltas() {
        let rect = Rect::new(100, 100, 800, 600);
        let edges = Edges {
            left: true,
            top: true,
            ..Edges::default()
        };
        let size = resized_size((800, 600), edges, pt(0.0, 0.0), pt(-50.0, -50.0));
        assert_eq!(size, (850, 650));
        assert_eq!(
            resize_committed_location(rect, (800, 600), size, edges),
            Point::from((50, 50))
        );
    }

    #[test]
    fn resize_committed_location_is_idempotent_for_repeated_commits() {
        // GTK may commit the same size twice; the location must not drift.
        let rect = Rect::new(10, 20, 400, 300);
        let edges = Edges {
            left: true,
            top: true,
            ..Edges::default()
        };
        let first = resize_committed_location(rect, (400, 300), (450, 300), edges);
        let second = resize_committed_location(rect, (400, 300), (450, 300), edges);
        assert_eq!(first, second);
    }
}
