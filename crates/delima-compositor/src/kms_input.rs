//! `libinput` → shared compositor actions.
//!
//! The nested backend receives already-normalized winit events; on bare metal
//! the raw `libinput` events arrive instead. This module is the only
//! backend-specific input code: it converts a device event into the same
//! [`crate::input`] calls the nested backend makes, so a click, a scroll or a
//! shortcut behaves identically on a TTY.
//!
//! Relative motion is accumulated into the global logical space and clamped to
//! the union of every mapped output, which is what keeps the pointer from
//! wandering off the right edge of the last monitor.

use smithay::backend::input::{
    AbsolutePositionEvent, Axis, ButtonState, Event, GestureBeginEvent, GestureEndEvent,
    GesturePinchUpdateEvent, GestureSwipeUpdateEvent, InputEvent, KeyState, KeyboardKeyEvent,
    PointerAxisEvent, PointerButtonEvent, PointerMotionEvent, ProximityState,
    TabletToolButtonEvent, TabletToolDescriptor, TabletToolEvent, TabletToolProximityEvent,
    TabletToolTipEvent, TabletToolTipState, TouchEvent,
};
use smithay::backend::libinput::LibinputInputBackend;
use smithay::input::keyboard::{FilterResult, Keycode, KeysymHandle};
use smithay::input::pointer::RelativeMotionEvent;
use smithay::utils::{Logical, Point, SERIAL_COUNTER};
use smithay::wayland::tablet_manager::{TabletDescriptor, TabletHandle, TabletSeatTrait};
use tracing::{debug, info};

use crate::state::{State, TouchFocus};
use crate::tablet::{ToolEvent, ToolLifecycle};

/// Pointer position in global logical coordinates, clamped to the output union.
///
/// Kept in a module-local cell because `libinput` events carry no position:
/// relative motion is cumulative, so the compositor must remember where the
/// pointer is between events.
#[derive(Debug, Default)]
pub struct PointerTracker {
    location: Point<f64, Logical>,
}

impl PointerTracker {
    /// Applies a relative motion delta, clamped to `bounds`.
    pub fn motion(&mut self, delta: (f64, f64), bounds: (f64, f64)) -> Point<f64, Logical> {
        let x = (self.location.x + delta.0).clamp(0.0, (bounds.0 - 1.0).max(0.0));
        let y = (self.location.y + delta.1).clamp(0.0, (bounds.1 - 1.0).max(0.0));
        self.location = (x, y).into();
        self.location
    }

    /// Places the pointer at an absolute position, clamped to `bounds`.
    pub fn absolute(&mut self, position: (f64, f64), bounds: (f64, f64)) -> Point<f64, Logical> {
        let x = position.0.clamp(0.0, (bounds.0 - 1.0).max(0.0));
        let y = position.1.clamp(0.0, (bounds.1 - 1.0).max(0.0));
        self.location = (x, y).into();
        self.location
    }

    /// Current position.
    #[must_use]
    pub fn location(&self) -> Point<f64, Logical> {
        self.location
    }

    /// Snaps the tracker onto the compositor's effective pointer location.
    ///
    /// A locked pointer stays pinned while relative deltas keep flowing to the
    /// client; re-syncing the accumulator keeps the first motion after unlock
    /// from jumping by the accumulated locked travel.
    pub fn set(&mut self, location: Point<f64, Logical>) {
        self.location = location;
    }
}

/// Applies a relative delta from the compositor's current pointer position.
///
/// Until real user input has marked the pointer as moved, the compositor's
/// pointer location is authoritative: startup, output hotplugs and VT resumes
/// may recenter it without touching the input thread's tracker. Syncing the
/// tracker first keeps the first motion from teleporting to `(0, 0)`.
fn apply_relative_motion(
    state: &State,
    tracker: &mut PointerTracker,
    delta: (f64, f64),
) -> Point<f64, Logical> {
    // A game may unlock and warp via a cursor hint between input reports.
    if !state.pointer_moved_by_user() || state.focused_x11_game() {
        tracker.set(state.pointer_location());
    }
    tracker.motion(delta, state.global_bounds())
}

/// Translates one `libinput` event into compositor actions.
///
/// The tracker lives in a thread-local because `calloop`'s callback signature
/// gives no place to keep it: `State` is the compositor's own state and the
/// backends share it, so the pointer position belongs to the backend that owns
/// the devices.
pub fn dispatch(state: &mut State, event: InputEvent<LibinputInputBackend>) {
    match event {
        InputEvent::Keyboard { event, .. } => {
            handle_key(state, event.key_code(), event.state(), event.time_msec());
        }
        InputEvent::PointerMotion { event, .. } => {
            let delta = event.delta();
            let delta = (delta.x, delta.y);
            let location = TRACKER.with(|tracker| {
                apply_relative_motion(state, &mut tracker.borrow_mut(), delta)
            });
            let relative = RelativeMotionEvent {
                delta: event.delta(),
                delta_unaccel: event.delta_unaccel(),
                utime: event.time(),
            };
            crate::input::pointer_motion_with_relative(state, location, Some(relative));
            let effective = state.pointer_location();
            TRACKER.with(|tracker| tracker.borrow_mut().set(effective));
        }
        InputEvent::PointerMotionAbsolute { event, .. } => {
            // Absolute devices (tablets, touchscreens) report a position in
            // device space; map it onto the output union so a tablet spanning
            // both monitors covers both.
            let bounds = state.global_bounds();
            let size = (bounds.0.round() as i32, bounds.1.round() as i32);
            let position = (
                f64::from(event.x_transformed(size.0)),
                f64::from(event.y_transformed(size.1)),
            );
            let location = TRACKER.with(|tracker| {
                let mut tracker = tracker.borrow_mut();
                tracker.absolute(position, bounds);
                tracker.location()
            });
            let previous = state.pointer_location();
            let delta = Point::from((location.x - previous.x, location.y - previous.y));
            let relative = RelativeMotionEvent {
                delta,
                delta_unaccel: delta,
                utime: event.time(),
            };
            crate::input::pointer_motion_with_relative(state, location, Some(relative));
            let effective = state.pointer_location();
            TRACKER.with(|tracker| tracker.borrow_mut().set(effective));
        }
        InputEvent::PointerButton { event, .. } => {
            let pressed = event.state() == smithay::backend::input::ButtonState::Pressed;
            crate::input::pointer_button_with_time(
                state,
                event.button_code(),
                pressed,
                event.time_msec(),
            );
        }
        InputEvent::PointerAxis { event, .. } => {
            let frame = axis_frame(&event);
            crate::input::dispatch_pointer_axis(
                state,
                frame.horizontal,
                frame.vertical,
                frame.discrete,
                frame.v120,
                Some(frame.source),
                frame.relative_direction,
                frame.time,
            );
        }
        InputEvent::GestureSwipeBegin { event, .. } => {
            crate::input::gesture_swipe_begin(state, event.fingers(), event.time_msec());
        }
        InputEvent::GestureSwipeUpdate { event, .. } => {
            crate::input::gesture_swipe_update(state, event.delta(), event.time_msec());
        }
        InputEvent::GestureSwipeEnd { event, .. } => {
            crate::input::gesture_swipe_end(state, event.cancelled(), event.time_msec());
        }
        InputEvent::GesturePinchBegin { event, .. } => {
            crate::input::gesture_pinch_begin(state, event.fingers(), event.time_msec());
        }
        InputEvent::GesturePinchUpdate { event, .. } => {
            crate::input::gesture_pinch_update(
                state,
                event.delta(),
                event.scale(),
                event.rotation(),
                event.time_msec(),
            );
        }
        InputEvent::GesturePinchEnd { event, .. } => {
            crate::input::gesture_pinch_end(state, event.cancelled(), event.time_msec());
        }
        InputEvent::GestureHoldBegin { event, .. } => {
            crate::input::gesture_hold_begin(state, event.fingers(), event.time_msec());
        }
        InputEvent::GestureHoldEnd { event, .. } => {
            crate::input::gesture_hold_end(state, event.cancelled(), event.time_msec());
        }
        InputEvent::TabletToolProximity { event, .. } => {
            handle_tablet_proximity(state, &event);
        }
        InputEvent::TabletToolAxis { event, .. } => {
            handle_tablet_axis(state, &event);
        }
        InputEvent::TabletToolTip { event, .. } => {
            handle_tablet_tip(state, &event);
        }
        InputEvent::TabletToolButton { event, .. } => {
            handle_tablet_button(state, &event);
        }
        InputEvent::TouchDown { event, .. } => {
            let location = touch_location(&event, state.global_bounds());
            crate::input::touch_down(state, event.slot(), location, event.time_msec());
        }
        InputEvent::TouchMotion { event, .. } => {
            let location = touch_location(&event, state.global_bounds());
            crate::input::touch_motion(state, event.slot(), location, event.time_msec());
        }
        InputEvent::TouchUp { event, .. } => {
            crate::input::touch_up(state, event.slot(), event.time_msec());
        }
        InputEvent::TouchCancel { .. } => crate::input::touch_cancel(state),
        InputEvent::TouchFrame { .. } => crate::input::touch_frame(state),
        InputEvent::DeviceAdded { device, .. } => track_device_added(state, device),
        InputEvent::DeviceRemoved { device, .. } => track_device_removed(state, device),
        other => debug!(?other, "unhandled input event"),
    }
    // An `ApplyInputConfig` from the shell is pushed onto the real devices here,
    // because this is the only side that holds their `libinput` handles.
    if let Some(config) = state.take_device_config() {
        apply_device_config(&config);
    }
}

/// Normalized pointer-axis values extracted from one `libinput` scroll event.
#[derive(Debug, Clone, Copy)]
struct AxisFrameData {
    horizontal: f64,
    vertical: f64,
    discrete: bool,
    v120: Option<(i32, i32)>,
    source: smithay::backend::input::AxisSource,
    relative_direction: (
        smithay::backend::input::AxisRelativeDirection,
        smithay::backend::input::AxisRelativeDirection,
    ),
    time: u32,
}

/// Extracts winit-equivalent axis values from one `libinput` scroll event.
///
/// Wheel ticks report only `amount_v120`; touchpads report only `amount`.
/// Mirroring winit means discrete wheels carry real v120 values while smooth
/// touchpads keep their continuous delta, and a v120-only frame gets the
/// matching 15-unit continuous step GTK4 needs to scroll.
fn axis_frame(event: &impl PointerAxisEvent<LibinputInputBackend>) -> AxisFrameData {
    let horizontal = event.amount(Axis::Horizontal).unwrap_or(0.0);
    let vertical = event.amount(Axis::Vertical).unwrap_or(0.0);
    let discrete = event.amount_v120(Axis::Horizontal).is_some()
        || event.amount_v120(Axis::Vertical).is_some();
    let v120 = discrete.then(|| {
        (
            event
                .amount_v120(Axis::Horizontal)
                .map_or(0, |value| value.round() as i32),
            event
                .amount_v120(Axis::Vertical)
                .map_or(0, |value| value.round() as i32),
        )
    });
    let (horizontal, vertical) = if discrete && horizontal == 0.0 && vertical == 0.0 {
        v120.map_or((horizontal, vertical), |(h, v)| {
            (f64::from(h) / 8.0, f64::from(v) / 8.0)
        })
    } else {
        (horizontal, vertical)
    };
    AxisFrameData {
        horizontal,
        vertical,
        discrete,
        v120,
        source: event.source(),
        relative_direction: (
            event.relative_direction(Axis::Horizontal),
            event.relative_direction(Axis::Vertical),
        ),
        time: event.time_msec(),
    }
}

/// Maps a device-space position onto the global logical desktop.
///
/// Absolute devices report a position over the whole digitizer, which
/// `x_transformed`/`y_transformed` scale onto the desktop. The result is clamped
/// to the union of every output, so a miscalibrated digitizer cannot park a
/// cursor or a touch outside the area the compositor draws — and the clamping is
/// pure, which is what lets it be tested without hardware.
#[must_use]
pub fn absolute_location(position: (f64, f64), bounds: (f64, f64)) -> Point<f64, Logical> {
    let axis = |value: f64, extent: f64| {
        if !value.is_finite() || !extent.is_finite() {
            return 0.0;
        }
        // The last pixel, not the first one past the edge.
        value.clamp(0.0, (extent - 1.0).max(0.0))
    };
    Point::from((axis(position.0, bounds.0), axis(position.1, bounds.1)))
}

/// Global logical position of a touch event.
///
/// Libinput's `*_transformed` helpers apply the device's calibration/rotation
/// matrix before scaling into the requested extent, so this is the single place
/// that maps a normalized touchscreen report onto the global logical desktop.
/// The extent is clamped to a positive integer because a degenerate or
/// not-yet-configured output layout would otherwise pass `0`/a saturating value
/// into libinput, and the result is finally clamped to the last logical pixel of
/// the single- or multi-output union.
fn touch_location(
    event: &impl AbsolutePositionEvent<LibinputInputBackend>,
    bounds: (f64, f64),
) -> Point<f64, Logical> {
    let extent = |value: f64| {
        if value.is_finite() {
            value.round().clamp(1.0, f64::from(i32::MAX)) as i32
        } else {
            1
        }
    };
    let size = (extent(bounds.0), extent(bounds.1));
    absolute_location(
        (
            f64::from(event.x_transformed(size.0)),
            f64::from(event.y_transformed(size.1)),
        ),
        bounds,
    )
}

/// Global logical position of a tablet tool report.
fn tablet_location(
    event: &impl AbsolutePositionEvent<LibinputInputBackend>,
    bounds: (f64, f64),
) -> Point<f64, Logical> {
    // A tablet normalizes over its own extent exactly like a touchscreen, so
    // both share one mapping.
    touch_location(event, bounds)
}

/// The tool descriptor of a tablet event.
fn tool_of(event: &impl TabletToolEvent<LibinputInputBackend>) -> TabletToolDescriptor {
    event.tool()
}

/// Handles a tool entering or leaving proximity.
fn handle_tablet_proximity(
    state: &mut State,
    event: &impl TabletToolProximityEvent<LibinputInputBackend>,
) {
    let descriptor = tool_of(event);
    let dh = state.display_handle();
    let tool = state
        .seat()
        .tablet_seat()
        .add_tool::<State>(state, &dh, &descriptor);
    // A stylus in range is real input that moves the pointer.
    state.mark_pointer_moved_by_user();
    let bounds = state.global_bounds();
    let location = tablet_location(event, bounds);
    let focus = state.focus_target_under(location);
    let leaving = event.state() == ProximityState::Out;
    let time = event.time_msec();
    if leaving {
        state.keymapper_pen_left_proximity(location, time);
    }
    if !leaving && state.keymapper_stealth_pen_at(location) {
        leave_client_proximity(state, &descriptor, time);
        state.keymapper_note_stealth_pointer(location, time);
        return;
    }
    if leaving && TABLET_SSD.with(std::cell::Cell::get).is_some() {
        TABLET_SSD.with(|ssd| ssd.set(None));
        let _ = crate::input::ssd_pointer_release(state, location, crate::input::BTN_LEFT, event.time_msec());
    }
    // A proximity-in over empty desktop cannot be delivered: the protocol
    // anchors the tool to a surface, and there is none. Recording it anyway
    // would leave the state machine claiming a proximity the client never saw,
    // and libinput sends no second `proximity_in` — the stylus would stay dead
    // until it left range again. The axis handler therefore re-enters lazily
    // once a surface appears under the tool.
    if !leaving && focus.is_none() {
        return;
    }
    let lifecycle = TOOL.with(|tool_state| {
        let mut tool_state = tool_state.borrow_mut();
        if leaving {
            tool_state.proximity_out()
        } else {
            tool_state.proximity_in(descriptor.hardware_serial)
        }
    });
    let tablet = tablet_handle(state, event);
    let serial = SERIAL_COUNTER.next_serial();
    for step in lifecycle {
        match step {
            ToolEvent::ProximityIn => {
                let Some((surface, origin)) = focus.clone() else {
                    continue;
                };
                if let Some(tablet) = tablet.as_ref() {
                    tool.proximity_in(location, (surface, origin), tablet, serial, time);
                }
            }
            ToolEvent::ProximityOut => tool.proximity_out(time),
            ToolEvent::TipDown => tool.tip_down(serial, time),
            ToolEvent::TipUp => tool.tip_up(time),
        }
    }
    state.set_pointer_location(location);
}

/// Sends `proximity_in` the first time a tool reports over a surface.
///
/// libinput sends exactly one `proximity_in` per entry into range, and the
/// protocol cannot express one without a surface. A tool that came into range
/// over empty desktop therefore has to enter lazily, on the first report that
/// lands on a window — otherwise the client never learns about the stroke and
/// the stylus stays dead until it leaves range again.
fn ensure_proximity(
    state: &mut State,
    event: &impl TabletToolEvent<LibinputInputBackend>,
    location: Point<f64, Logical>,
    focus: &Option<TouchFocus>,
) {
    let descriptor = tool_of(event);
    let tablet = tablet_handle(state, event);
    ensure_proximity_for(
        state,
        &descriptor,
        event.time_msec(),
        location,
        focus,
        tablet,
    );
}

/// Sends `proximity_in` without requiring a backend event, so the lazy
/// proximity path is shared by live input and the hardware-less tip tests.
fn ensure_proximity_for(
    state: &mut State,
    descriptor: &TabletToolDescriptor,
    time: u32,
    location: Point<f64, Logical>,
    focus: &Option<TouchFocus>,
    tablet: Option<TabletHandle>,
) {
    if TOOL.with(|tool_state| tool_state.borrow().accepts_axes()) {
        return;
    }
    let Some((surface, origin)) = focus.clone() else {
        return;
    };
    let dh = state.display_handle();
    let tool = state
        .seat()
        .tablet_seat()
        .add_tool::<State>(state, &dh, descriptor);
    let Some(tablet) = tablet else {
        return;
    };
    let entered = TOOL.with(|tool_state| {
        tool_state
            .borrow_mut()
            .proximity_in(descriptor.hardware_serial)
    });
    for step in entered {
        if step == ToolEvent::ProximityIn {
            tool.proximity_in(
                location,
                (surface.clone(), origin),
                &tablet,
                SERIAL_COUNTER.next_serial(),
                time,
            );
        }
    }
}

/// Handles a tool axis report: motion plus the queued pressure/tilt axes.
fn handle_tablet_axis(state: &mut State, event: &impl TabletToolEvent<LibinputInputBackend>) {
    let bounds = state.global_bounds();
    let location = tablet_location(event, bounds);
    if TABLET_SSD.with(std::cell::Cell::get).is_some() {
        TABLET_SSD.with(|ssd| ssd.set(Some(location)));
        crate::input::ssd_pointer_motion(state, location, event.time_msec());
        return;
    }
    let descriptor = tool_of(event);
    let time = event.time_msec();
    if state.keymapper_stealth_pen_at(location) {
        leave_client_proximity(state, &descriptor, time);
    }
    if state.keymapper_pen_axis(location, time) {
        state.set_pointer_location(location);
        return;
    }
    let focus = state.focus_target_under(location);
    ensure_proximity(state, event, location, &focus);
    if !TOOL.with(|tool_state| tool_state.borrow().accepts_axes()) {
        return;
    }
    let descriptor = tool_of(event);
    let Some(tool) = state.seat().tablet_seat().get_tool(&descriptor) else {
        return;
    };
    let Some(tablet) = tablet_handle(state, event) else {
        return;
    };
    // The axes are queued and travel with the next motion, which is why they
    // are set before `motion` and never on their own.
    if event.pressure_has_changed() {
        tool.pressure(crate::tablet::normalize_axis(event.pressure()));
    }
    if event.distance_has_changed() {
        tool.distance(crate::tablet::normalize_axis(event.distance()));
    }
    if event.tilt_has_changed() {
        tool.tilt(crate::tablet::normalize_tilt(event.tilt()));
    }
    if event.rotation_has_changed() {
        tool.rotation(normalize_rotation(event.rotation()));
    }
    if event.slider_has_changed() {
        tool.slider_position(event.slider_position().clamp(-1.0, 1.0));
    }
    tool.motion(
        location,
        focus,
        &tablet,
        SERIAL_COUNTER.next_serial(),
        event.time_msec(),
    );
    state.set_pointer_location(location);
}

/// Handles the pen touching or leaving the tablet surface.
fn handle_tablet_tip(state: &mut State, event: &impl TabletToolTipEvent<LibinputInputBackend>) {
    let down =
        TabletToolTipEvent::<LibinputInputBackend>::tip_state(event) == TabletToolTipState::Down;
    let bounds = state.global_bounds();
    let location = tablet_location(event, bounds);
    let descriptor = tool_of(event);
    let time = event.time_msec();
    let tablet = tablet_handle(state, event);
    handle_tablet_tip_core(state, &descriptor, location, down, time, tablet);
}

/// Core of [`handle_tablet_tip`], split out so focus/SSD behavior can be
/// tested against a real compositor state without synthesizing a libinput
/// device handle.
pub(crate) fn handle_tablet_tip_core(
    state: &mut State,
    descriptor: &TabletToolDescriptor,
    location: Point<f64, Logical>,
    down: bool,
    time: u32,
    tablet: Option<TabletHandle>,
) {
    if state.keymapper_stealth_pen_at(location) {
        leave_client_proximity(state, descriptor, time);
    }
    if state.keymapper_pen_tip(down, location, time) {
        return;
    }
    let ssd_active = TABLET_SSD.with(std::cell::Cell::get).is_some();
    if down {
        if ssd_active {
            TABLET_SSD.with(|ssd| ssd.set(Some(location)));
            return;
        }
        // Repeated reports of an already-down tip are not a new compositor
        // press: only the first transition reaches focus/chrome handling and
        // the protocol tip stream emits exactly one TipDown.
        let already_down = TOOL.with(|tool_state| tool_state.borrow().tip_down());
        if !already_down && !state.session_lock_active() {
            if state.handle_ssd_press(location, crate::input::BTN_LEFT) {
                TABLET_SSD.with(|ssd| ssd.set(Some(location)));
                // The tip-down belongs to SSD chrome. Keep the tablet lifecycle
                // tip-up so no client receives a stray tip_up without a down.
                return;
            }
            crate::input::focus_on_press(state, location, None);
            crate::input::dismiss_shell_overlays_for_press(state, location);
        }
    } else if let Some(last) = TABLET_SSD.with(std::cell::Cell::get) {
        TABLET_SSD.with(|ssd| ssd.set(None));
        let release = if location == last { last } else { location };
        let _ = crate::input::ssd_pointer_release(
            state,
            release,
            crate::input::BTN_LEFT,
            time,
        );
        return;
    }
    // A tip can be the first report that lands on a surface when the tool came
    // into range over empty desktop; it needs the same lazy proximity-in the
    // axis path uses, or the client never sees the touch.
    let focus = state.focus_target_under(location);
    ensure_proximity_for(state, descriptor, time, location, &focus, tablet);
    let Some(tool) = state.seat().tablet_seat().get_tool(descriptor) else {
        return;
    };
    let serial = SERIAL_COUNTER.next_serial();
    for step in TOOL.with(|tool_state| tool_state.borrow_mut().tip(down)) {
        match step {
            ToolEvent::TipDown => tool.tip_down(serial, time),
            ToolEvent::TipUp => tool.tip_up(time),
            // Proximity is driven by proximity events only.
            ToolEvent::ProximityIn | ToolEvent::ProximityOut => {}
        }
    }
}

/// Handles a tool's extra buttons (the barrel button, the eraser rocker).
fn handle_tablet_button(
    state: &mut State,
    event: &impl TabletToolButtonEvent<LibinputInputBackend>,
) {
    let descriptor = tool_of(event);
    let time = event.time_msec();
    let location = state.pointer_location();
    if state.keymapper_stealth_pen_at(location) {
        leave_client_proximity(state, &descriptor, time);
    }
    let pressed = event.button_state() == ButtonState::Pressed;
    if state.keymapper_pen_button(event.button(), pressed, location, time) {
        return;
    }
    let Some(tool) = state.seat().tablet_seat().get_tool(&descriptor) else {
        return;
    };
    tool.button(
        event.button(),
        event.button_state(),
        SERIAL_COUNTER.next_serial(),
        time,
    );
}

/// Sends `proximity_out` (and any required `tip_up`) to the client that
/// previously saw the tool, so stealth conversion leaves zero tablet presence.
fn leave_client_proximity(
    state: &mut State,
    descriptor: &TabletToolDescriptor,
    time: u32,
) {
    let steps = TOOL.with(|tool_state| tool_state.borrow_mut().proximity_out());
    let tool = state.seat().tablet_seat().get_tool(descriptor);
    for step in steps {
        match step {
            ToolEvent::TipUp => {
                if let Some(tool) = tool.as_ref() {
                    tool.tip_up(time);
                }
            }
            ToolEvent::ProximityOut => {
                if let Some(tool) = tool.as_ref() {
                    tool.proximity_out(time);
                }
            }
            ToolEvent::ProximityIn | ToolEvent::TipDown => {}
        }
    }
}

/// The tablet handle the tool belongs to, registered on first use.
///
/// A tool event carries its device, and the protocol needs the tablet that owns
/// the tool. `add_tablet` is idempotent, so a device that was never seen by
/// `DeviceAdded` (a hotplug raced the event) still gets registered.
fn tablet_handle(
    state: &mut State,
    event: &impl TabletToolEvent<LibinputInputBackend>,
) -> Option<TabletHandle> {
    let device = event.device();
    let descriptor = TabletDescriptor::from(&device);
    let dh = state.display_handle();
    let seat = state.seat().tablet_seat();
    Some(seat.add_tablet::<State>(&dh, &descriptor))
}

/// Wraps a rotation angle into `0.0..360.0`.
#[must_use]
fn normalize_rotation(degrees: f64) -> f64 {
    if !degrees.is_finite() {
        return 0.0;
    }
    degrees.rem_euclid(360.0)
}

/// Routes a key event through the shared shortcut filter, then to clients.
///
/// `Ctrl+Alt+F1..F12` is intercepted first: the compositor must change the
/// virtual terminal *before* any client sees the chord, otherwise the
/// application would swallow it.
///
/// `KeyboardHandle::input` (not `input_intercept`) is what forwards a
/// `FilterResult::Forward` key to the focused client. Using the intercept-only
/// variant updated modifiers but delivered **zero** key presses to clients on
/// bare metal.
fn handle_key(state: &mut State, keycode: Keycode, key_state: KeyState, time: u32) {
    let Some(keyboard) = state.seat().get_keyboard() else {
        return;
    };
    let _ = keyboard.input::<(), _>(
        state,
        keycode,
        key_state,
        SERIAL_COUNTER.next_serial(),
        time,
        |state, modifiers, keysym| filter_key(state, modifiers, keysym, key_state, time),
    );
}

/// The filter both `libinput` and the tests run for one key event.
fn filter_key(
    state: &mut State,
    modifiers: &smithay::input::keyboard::ModifiersState,
    keysym: KeysymHandle<'_>,
    key_state: KeyState,
    time: u32,
) -> FilterResult<()> {
    let keycode = keysym.raw_code().raw();
    // VT switches are desktop-level control and must work even while locked:
    // the compositor must intercept the chord before the lock surface or any
    // client sees it.
    if key_state == KeyState::Pressed
        && let Some(vt) = requested_vt(modifiers, &keysym)
    {
        state.suppress_key(keycode);
        state.request_vt_switch(vt);
        return FilterResult::Intercept(());
    }
    if state.session_lock_active() {
        if key_state == KeyState::Released && state.take_suppressed_key(keycode) {
            return FilterResult::Intercept(());
        }
        // While locked only the input filter decides whether the key reaches
        // the lock surface; every other desktop shortcut stays blocked.
        return crate::input::shortcut_at(state, modifiers, keysym, key_state, time);
    }
    crate::input::shortcut_at(state, modifiers, keysym, key_state, time)
}

/// The virtual terminal this event asks for, if any.
///
/// The stock `evdev` keymap reports `XF86Switch_VT_n` for `Ctrl+Alt+Fn` and
/// clears the modifiers, so the modified symbol is checked on its own first;
/// `raw_syms()` covers keymaps that leave `F1..F12` unbound.
fn requested_vt(
    modifiers: &smithay::input::keyboard::ModifiersState,
    keysym: &KeysymHandle<'_>,
) -> Option<i32> {
    crate::kms_modes::vt_for_chord(modifiers.ctrl, modifiers.alt, keysym.modified_sym()).or_else(
        || {
            (modifiers.ctrl && modifiers.alt)
                .then(|| crate::kms_modes::vt_for_syms(true, true, keysym.raw_syms()))
                .flatten()
        },
    )
}

/// What a tracked `libinput` device is, for configuration purposes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeviceKind {
    /// A plain pointing device.
    Pointer,
    /// A touchpad: tap, natural scroll and its own acceleration.
    Touchpad,
    /// A drawing tablet.
    Tablet,
    /// Anything else (touchscreen, switch): nothing to configure.
    Other,
}

impl DeviceKind {
    /// Classifies a device from its `libinput` capabilities.
    ///
    /// A touchpad is a pointer device that reports tap fingers; the distinction
    /// matters because tap-to-click and natural scrolling are touchpad-only
    /// settings, and a mouse must never receive them.
    #[must_use]
    pub fn of(device: &smithay::reexports::input::Device) -> Self {
        use smithay::reexports::input::DeviceCapability;
        if device.has_capability(DeviceCapability::TabletTool) {
            return Self::Tablet;
        }
        if device.has_capability(DeviceCapability::Pointer) {
            if device.config_tap_finger_count() > 0 {
                return Self::Touchpad;
            }
            return Self::Pointer;
        }
        Self::Other
    }
}

/// One `libinput` device the compositor has seen and may configure.
#[derive(Debug)]
pub struct TrackedDevice {
    /// The live device handle.
    pub device: smithay::reexports::input::Device,
    /// What kind of device this is.
    pub kind: DeviceKind,
}

thread_local! {
    /// Pointer position for this process's `libinput` devices.
    static TRACKER: std::cell::RefCell<PointerTracker> = std::cell::RefCell::new(PointerTracker::default());
    /// Every device that is currently attached, so an `ApplyInputConfig` can
    /// reach the ones that arrived long before it.
    static DEVICES: std::cell::RefCell<Vec<TrackedDevice>> =
        std::cell::RefCell::new(Vec::new());
    /// The tool in proximity, for the `zwp_tablet_v2` ordering rules.
    static TOOL: std::cell::RefCell<ToolLifecycle> =
        std::cell::RefCell::new(ToolLifecycle::default());
    /// Last pen position while SSD chrome owns the stroke, if any.
    static TABLET_SSD: std::cell::Cell<Option<Point<f64, Logical>>> = const {
        std::cell::Cell::new(None)
    };
}

/// Test-only probe for the tablet lifecycle and SSD ownership.
#[cfg(test)]
pub(crate) fn tablet_tip_state_for_test() -> (bool, bool, bool) {
    let (in_proximity, tip_down) = TOOL.with(|tool_state| {
        let tool_state = tool_state.borrow();
        (tool_state.in_proximity(), tool_state.tip_down())
    });
    (
        in_proximity,
        tip_down,
        TABLET_SSD.with(std::cell::Cell::get).is_some(),
    )
}

/// Test-only reset so hardware-less tests never inherit another test's slot.
#[cfg(test)]
pub(crate) fn reset_tablet_state_for_test() {
    TOOL.with(|tool_state| *tool_state.borrow_mut() = ToolLifecycle::default());
    TABLET_SSD.with(|ssd| ssd.set(None));
}

/// Records a newly attached device and advertises it to tablet clients.
fn track_device_added(state: &mut State, device: smithay::reexports::input::Device) {
    let kind = DeviceKind::of(&device);
    let name = device.name().to_string();
    info!(name, ?kind, "input device added");
    if kind == DeviceKind::Tablet {
        let descriptor = TabletDescriptor::from(&device);
        let dh = state.display_handle();
        state
            .seat()
            .tablet_seat()
            .add_tablet::<State>(&dh, &descriptor);
    }
    DEVICES.with(|devices| {
        let mut devices = devices.borrow_mut();
        // A re-added device is the same physical object; replacing the handle
        // keeps exactly one entry per device.
        devices.retain(|tracked| tracked.device.sysname() != device.sysname());
        devices.push(TrackedDevice { device, kind });
    });
    // A device that appears after the last configuration change still gets it.
    let config = state.input_config().clone();
    apply_device_config(&config);
}

/// Drops a removed device and withdraws its tablet advertisement.
fn track_device_removed(state: &mut State, device: smithay::reexports::input::Device) {
    let name = device.name().to_string();
    let sysname = device.sysname();
    let removed = DEVICES.with(|devices| {
        let mut devices = devices.borrow_mut();
        let before = devices.len();
        devices.retain(|tracked| tracked.device.sysname() != sysname);
        before != devices.len()
    });
    if !removed {
        return;
    }
    info!(name, "input device removed");
    let descriptor = TabletDescriptor::from(&device);
    state.seat().tablet_seat().remove_tablet(&descriptor);
}

/// Pushes one configuration onto every attached device.
///
/// Settings a device cannot accept are skipped: libinput reports
/// `DeviceConfigResult::Unsupported`, and treating that as an error would make
/// a single legacy touchpad look like a failure of the whole update.
pub fn apply_device_config(config: &crate::input_config::InputConfig) {
    DEVICES.with(|devices| {
        for tracked in devices.borrow_mut().iter_mut() {
            let device = &mut tracked.device;
            match tracked.kind {
                DeviceKind::Touchpad => {
                    // A device that cannot do one of these reports
                    // `Unsupported`; that is not a failure of the update.
                    let _ = device.config_tap_set_enabled(config.tap_to_click);
                    let _ = device.config_scroll_set_natural_scroll_enabled(config.natural_scroll);
                    let _ = device.config_accel_set_speed(config.touchpad_speed);
                }
                DeviceKind::Pointer => {
                    let _ = device.config_accel_set_speed(config.pointer_speed);
                }
                DeviceKind::Tablet => {
                    // `left_handed` takes `&self`: the tablet's orientation is
                    // a property of the device, not a per-event setting.
                    let _ = device.config_left_handed_set(config.tablet_left_handed);
                }
                DeviceKind::Other => {}
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::input::keyboard::{GrabStartData, KeyboardGrab, KeyboardInnerHandle};
    use smithay::output::{Mode, Output, PhysicalProperties, Subpixel};
    use smithay::reexports::wayland_server::Display;
    use smithay::utils::Serial;
    use std::cell::Cell;
    use std::rc::Rc;

    /// A real `State`, whose seat adds a keyboard with `Default::default()`
    /// (`evdev`/`pc+us`), is what makes these tests exercise the actual keymap
    /// translation instead of hand-built keysyms.
    fn test_state() -> (Display<State>, State) {
        let display: Display<State> = Display::new().expect("wayland display");
        let output = Output::new(
            "delima-test".to_string(),
            PhysicalProperties {
                size: (0, 0).into(),
                subpixel: Subpixel::Unknown,
                make: "DELIMA".into(),
                model: "Test".into(),
            },
        );
        output.change_current_state(
            Some(Mode {
                size: (1920, 1080).into(),
                refresh: 60_000,
            }),
            None,
            None,
            None,
        );
        let state = State::new_for_tests(&display.handle(), output);
        (display, state)
    }

    /// `raw` is an evdev code; `libinput` reports it offset by 8, exactly what
    /// the backend passes to `handle_key`.
    fn press(state: &mut State, raw: u32) {
        handle_key(state, Keycode::from(raw + 8), KeyState::Pressed, 0);
    }

    /// Counts keys that reached the client-facing side of the keyboard.
    #[derive(Debug)]
    struct CountingGrab {
        start: GrabStartData<State>,
        keys: Rc<Cell<usize>>,
    }

    impl KeyboardGrab<State> for CountingGrab {
        fn input(
            &mut self,
            _data: &mut State,
            _handle: &mut KeyboardInnerHandle<'_, State>,
            _keycode: Keycode,
            _state: KeyState,
            _modifiers: Option<smithay::input::keyboard::ModifiersState>,
            _serial: Serial,
            _time: u32,
        ) {
            self.keys.set(self.keys.get() + 1);
        }

        fn set_focus(
            &mut self,
            _data: &mut State,
            _handle: &mut KeyboardInnerHandle<'_, State>,
            _focus: Option<smithay::reexports::wayland_server::protocol::wl_surface::WlSurface>,
            _serial: Serial,
        ) {
        }

        fn start_data(&self) -> &GrabStartData<State> {
            &self.start
        }

        fn unset(&mut self, _data: &mut State) {}
    }

    /// `Ctrl+Alt+F2` on the stock keymap becomes `XF86Switch_VT_2`; the
    /// compositor must switch to VT 2 even though XKB already consumed the
    /// modifiers.
    #[test]
    fn ctrl_alt_f2_switches_virtual_terminal() {
        let (_display, mut state) = test_state();
        let keys = Rc::new(Cell::new(0));
        let keyboard = state.seat().get_keyboard().expect("keyboard");
        keyboard.set_grab(
            &mut state,
            CountingGrab {
                start: GrabStartData { focus: None },
                keys: keys.clone(),
            },
            SERIAL_COUNTER.next_serial(),
        );

        press(&mut state, 29); // Ctrl
        press(&mut state, 56); // Alt
        // Modifiers are ordinary keys and reach the client; the chord itself
        // must not.
        let forwarded_modifiers = keys.get();
        press(&mut state, 60); // F2
        assert_eq!(state.take_vt_switch(), Some(2), "the chord switches VT 2");
        assert_eq!(
            keys.get(),
            forwarded_modifiers,
            "the VT chord is intercepted before the client"
        );
        handle_key(&mut state, Keycode::from(60u32 + 8), KeyState::Released, 0);
        assert_eq!(
            keys.get(),
            forwarded_modifiers,
            "the VT chord release is paired and stays intercepted"
        );
    }

    /// The VT switch chord must keep working while the session is locked,
    /// while the lock surface and every regular client never see it.
    #[test]
    fn ctrl_alt_f2_switches_virtual_terminal_while_locked() {
        let (_display, mut state) = test_state();
        state.request_internal_lock();
        assert!(state.session_lock_active(), "session lock is active");
        let keys = Rc::new(Cell::new(0));
        let keyboard = state.seat().get_keyboard().expect("keyboard");
        keyboard.set_grab(
            &mut state,
            CountingGrab {
                start: GrabStartData { focus: None },
                keys: keys.clone(),
            },
            SERIAL_COUNTER.next_serial(),
        );

        press(&mut state, 29); // Ctrl
        press(&mut state, 56); // Alt
        let before_chord = keys.get();
        press(&mut state, 60); // F2
        assert_eq!(
            state.take_vt_switch(),
            Some(2),
            "Ctrl+Alt+F2 still requests VT 2 while locked"
        );
        assert_eq!(
            keys.get(),
            before_chord,
            "the locked VT chord is intercepted before any client"
        );
        handle_key(&mut state, Keycode::from(60u32 + 8), KeyState::Released, 0);
        assert_eq!(
            keys.get(),
            before_chord,
            "the locked VT chord release stays intercepted"
        );
    }

    /// The real `evdev` keymap is what rewrites the chord; this pins that
    /// translation so the compositor is never tested only against its own
    /// fallback for raw `F2`.
    #[test]
    fn the_stock_keymap_reports_the_switch_keysym() {
        let (_display, mut state) = test_state();
        let keyboard = state.seat().get_keyboard().expect("keyboard");
        press(&mut state, 29); // Ctrl
        press(&mut state, 56); // Alt

        let mut observed = None;
        let _ = keyboard.input::<(), _>(
            &mut state,
            Keycode::from(60u32 + 8), // evdev KEY_F2
            KeyState::Pressed,
            SERIAL_COUNTER.next_serial(),
            0,
            |_, modifiers, keysym| {
                observed = Some((
                    keysym.modified_sym(),
                    modifiers.ctrl,
                    modifiers.alt,
                    keysym.raw_syms(),
                ));
                FilterResult::Intercept(())
            },
        );

        let (modified, ctrl, alt, raw) = observed.expect("the filter ran");
        assert_eq!(
            modified.raw(),
            smithay::input::keyboard::keysyms::KEY_XF86Switch_VT_2,
            "pc+us translates Ctrl+Alt+F2 to XF86Switch_VT_2"
        );
        assert_eq!(
            crate::kms_modes::vt_for_chord(ctrl, alt, modified),
            Some(2),
            "the switch keysym must work whatever the modifier state reports"
        );
        assert!(
            raw.iter()
                .any(|sym| sym.raw() == smithay::input::keyboard::keysyms::KEY_F2),
            "the raw symbols still carry F2 for the fallback path"
        );
    }

    /// `Ctrl+Alt+Backspace` either arrives as `Terminate_Server` or as a raw
    /// Backspace with both modifiers held; the panic chord must fire for both.
    #[test]
    fn ctrl_alt_backspace_requests_exit() {
        let (_display, mut state) = test_state();
        press(&mut state, 29);
        press(&mut state, 56);
        assert!(!state.exit_requested());
        press(&mut state, 14); // Backspace
        assert!(state.exit_requested(), "the panic chord releases the VT");
    }

    /// With the standard `terminate:ctrl_alt_bksp` option the keymap reports
    /// `Terminate_Server` instead of `BackSpace`; the exit chord must not
    /// depend on seeing the raw Backspace keysym.
    #[test]
    fn terminate_server_requests_exit() {
        let (_display, mut state) = test_state();
        let keyboard = state.seat().get_keyboard().expect("keyboard");
        keyboard
            .set_xkb_config(
                &mut state,
                smithay::input::keyboard::XkbConfig {
                    options: Some("terminate:ctrl_alt_bksp".to_owned()),
                    ..Default::default()
                },
            )
            .expect("the terminate option is available");

        press(&mut state, 29); // Ctrl
        press(&mut state, 56); // Alt

        // Observe the translation itself, then release the key again so the
        // real filter sees a clean press.
        let mut observed = None;
        let _ = keyboard.input::<(), _>(
            &mut state,
            Keycode::from(14u32 + 8), // evdev KEY_BACKSPACE
            KeyState::Pressed,
            SERIAL_COUNTER.next_serial(),
            0,
            |_, _, keysym| {
                observed = Some(keysym.modified_sym());
                FilterResult::Intercept(())
            },
        );
        let _ = keyboard.input::<(), _>(
            &mut state,
            Keycode::from(14u32 + 8),
            KeyState::Released,
            SERIAL_COUNTER.next_serial(),
            0,
            |_, _, _| FilterResult::Forward,
        );
        assert_eq!(
            observed.map(|sym| sym.raw()),
            Some(smithay::input::keyboard::keysyms::KEY_Terminate_Server),
            "the option maps Ctrl+Alt+Backspace to Terminate_Server"
        );
        assert!(!state.exit_requested(), "the probe itself was intercepted");

        press(&mut state, 14); // Backspace
        assert!(
            state.exit_requested(),
            "Terminate_Server must release the VT on its own"
        );
    }

    /// `Alt+Shift+Q` is the second exit spelling.
    #[test]
    fn alt_shift_q_requests_exit() {
        let (_display, mut state) = test_state();
        press(&mut state, 56); // Alt
        press(&mut state, 42); // Shift
        press(&mut state, 16); // Q
        assert!(state.exit_requested());
    }

    /// An ordinary key is not intercepted: `input()` must hand it to the
    /// focused client, which on bare metal was previously never done at all.
    ///
    /// The grab stands in for an input method's `zwp_input_method_keyboard_grab_v2`:
    /// smithay installs that as an ordinary keyboard grab, so a key the filter
    /// forwards has to reach it.
    #[test]
    fn a_normal_key_is_forwarded_to_the_client() {
        let (_display, mut state) = test_state();
        let keys = Rc::new(Cell::new(0));
        let keyboard = state.seat().get_keyboard().expect("keyboard");
        keyboard.set_grab(
            &mut state,
            CountingGrab {
                start: GrabStartData { focus: None },
                keys: keys.clone(),
            },
            SERIAL_COUNTER.next_serial(),
        );

        press(&mut state, 30); // KEY_A
        assert_eq!(keys.get(), 1, "the key reached the client-facing path");
        assert_eq!(state.take_vt_switch(), None);
        assert!(!state.exit_requested());
    }

    /// Regression: the first relative motion used to start from the tracker's
    /// `(0, 0)` default instead of the centered compositor pointer, teleporting
    /// the cursor to the top-left corner on bare metal.
    #[test]
    fn first_relative_motion_starts_from_the_centered_pointer() {
        let (_display, mut state) = test_state();
        assert!(!state.pointer_moved_by_user());
        state.set_pointer_location((683.0, 384.0).into());

        let mut tracker = PointerTracker::default();
        let location = apply_relative_motion(&state, &mut tracker, (4.0, -3.0));
        assert_eq!(
            location,
            (687.0, 381.0).into(),
            "the delta must apply to the centered pointer, not (0, 0)"
        );

        crate::input::pointer_motion_with_relative(&mut state, location, None);
        assert_eq!(state.pointer_location(), location);
        assert!(state.pointer_moved_by_user());
    }

    #[test]
    fn relative_motion_accumulates_and_clamps() {
        let mut tracker = PointerTracker::default();
        assert_eq!(
            tracker.motion((10.0, 5.0), (1920.0, 1080.0)),
            (10.0, 5.0).into()
        );
        assert_eq!(
            tracker.motion((10.0, 5.0), (1920.0, 1080.0)),
            (20.0, 10.0).into()
        );
        // Moving past the right/bottom edge stops at the last pixel, not outside.
        assert_eq!(
            tracker.motion((5000.0, 5000.0), (1920.0, 1080.0)),
            (1919.0, 1079.0).into()
        );
        // And it comes back cleanly from the corner.
        assert_eq!(
            tracker.motion((-1919.0, -1079.0), (1920.0, 1080.0)),
            (0.0, 0.0).into()
        );
    }

    #[test]
    fn absolute_position_is_clamped_to_the_output_union() {
        let mut tracker = PointerTracker::default();
        assert_eq!(
            tracker.absolute((3840.0, 1080.0), (3840.0, 1080.0)),
            (3839.0, 1079.0).into()
        );
        assert_eq!(
            tracker.absolute((-5.0, -5.0), (3840.0, 1080.0)),
            (0.0, 0.0).into()
        );
    }

    /// Registers a tablet and a tool on the seat without any hardware.
    ///
    /// This is the exact path `DeviceAdded` and the first proximity event take,
    /// so a broken registration (or a duplicate one) fails here instead of on a
    /// machine with a stylus attached.
    /// With an input method holding the keyboard, the panic chord must still be
    /// intercepted first: the grab belongs to a client, and a broken IME must
    /// never be able to keep the compositor from releasing the VT.
    #[test]
    fn an_ime_keyboard_grab_cannot_swallow_the_panic_chord() {
        let (_display, mut state) = test_state();
        let keys = Rc::new(Cell::new(0));
        let keyboard = state.seat().get_keyboard().expect("keyboard");
        keyboard.set_grab(
            &mut state,
            CountingGrab {
                start: GrabStartData { focus: None },
                keys: keys.clone(),
            },
            SERIAL_COUNTER.next_serial(),
        );

        // A plain key reaches the grab, exactly as an IME expects.
        press(&mut state, 30); // KEY_A
        assert_eq!(keys.get(), 1);
        assert!(!state.exit_requested());

        // The panic chord is intercepted before the grab sees it.
        press(&mut state, 29); // Ctrl
        press(&mut state, 56); // Alt
        let before = keys.get();
        press(&mut state, 14); // Backspace
        assert!(state.exit_requested(), "the chord still releases the VT");
        assert_eq!(
            keys.get(),
            before,
            "the grab never receives the panic chord"
        );
    }

    #[test]
    fn a_tablet_and_its_tool_register_once_on_the_seat() {
        let (_display, mut state) = test_state();
        let tablet = smithay::wayland::tablet_manager::TabletDescriptor {
            name: "Test tablet".into(),
            usb_id: Some((0x056a, 0x0374)),
            syspath: None,
        };
        let dh = state.display_handle();
        let seat = state.seat().tablet_seat();
        assert_eq!(seat.count_tablets(), 0);
        assert_eq!(seat.count_tools(), 0);

        seat.add_tablet::<State>(&dh, &tablet);
        assert_eq!(seat.count_tablets(), 1);
        // A hotplug that is reported twice must not duplicate the tablet.
        seat.add_tablet::<State>(&dh, &tablet);
        assert_eq!(seat.count_tablets(), 1);
        assert!(seat.get_tablet(&tablet).is_some());

        let tool = TabletToolDescriptor {
            tool_type: smithay::backend::input::TabletToolType::Pen,
            hardware_serial: 0x1234,
            hardware_id_wacom: 0,
            capabilities: smithay::backend::input::TabletToolCapabilities::PRESSURE
                | smithay::backend::input::TabletToolCapabilities::TILT,
        };
        seat.add_tool::<State>(&mut state, &dh, &tool);
        assert_eq!(seat.count_tools(), 1);
        seat.add_tool::<State>(&mut state, &dh, &tool);
        assert_eq!(seat.count_tools(), 1, "the same tool reuses its handle");
        assert!(seat.get_tool(&tool).is_some());

        // Removal withdraws exactly the removed tablet.
        seat.remove_tablet(&tablet);
        assert_eq!(seat.count_tablets(), 0);
        assert_eq!(seat.count_tools(), 1, "a tool outlives a tablet removal");
    }

    #[test]
    fn absolute_devices_map_onto_the_output_union() {
        // A 1920x1080 panel: the far edge lands on the last pixel, not past it.
        assert_eq!(
            absolute_location((0.0, 0.0), (1920.0, 1080.0)),
            (0.0, 0.0).into()
        );
        assert_eq!(
            absolute_location((1919.0, 1079.0), (1920.0, 1080.0)),
            (1919.0, 1079.0).into()
        );
        // A digitizer that reports past its own extent is clamped on screen.
        assert_eq!(
            absolute_location((5000.0, -20.0), (1920.0, 1080.0)),
            (1919.0, 0.0).into()
        );
        // A touch at the middle of a two-monitor desktop lands in the middle.
        assert_eq!(
            absolute_location((1920.0, 540.0), (3840.0, 1080.0)),
            (1920.0, 540.0).into()
        );
        // Garbage never produces a position off screen.
        assert_eq!(
            absolute_location((f64::NAN, f64::INFINITY), (1920.0, 1080.0)),
            (0.0, 0.0).into()
        );
        assert_eq!(
            absolute_location((100.0, 100.0), (0.0, 0.0)),
            (0.0, 0.0).into()
        );
    }

    #[test]
    fn a_degenerate_union_keeps_the_pointer_at_the_origin() {
        let mut tracker = PointerTracker::default();
        assert_eq!(
            tracker.motion((100.0, 100.0), (0.0, 0.0)),
            (0.0, 0.0).into()
        );
    }

    /// A fake wheel event carrying only v120 values, mirroring libinput's
    /// discrete scroll path.
    struct FakeAxis {
        source: smithay::backend::input::AxisSource,
        amount: Option<f64>,
        v120: Option<f64>,
        time: u64,
    }

    impl Event<LibinputInputBackend> for FakeAxis {
        fn time(&self) -> u64 {
            self.time
        }

        fn device(
            &self,
        ) -> <LibinputInputBackend as smithay::backend::input::InputBackend>::Device {
            unreachable!("fake event never queries a device")
        }
    }

    impl PointerAxisEvent<LibinputInputBackend> for FakeAxis {
        fn amount(&self, axis: Axis) -> Option<f64> {
            match axis {
                Axis::Vertical => self.amount,
                Axis::Horizontal => None,
            }
        }

        fn amount_v120(&self, axis: Axis) -> Option<f64> {
            match axis {
                Axis::Vertical => self.v120,
                Axis::Horizontal => None,
            }
        }

        fn source(&self) -> smithay::backend::input::AxisSource {
            self.source
        }

        fn relative_direction(
            &self,
            _axis: Axis,
        ) -> smithay::backend::input::AxisRelativeDirection {
            smithay::backend::input::AxisRelativeDirection::Identical
        }
    }

    #[test]
    fn axis_frame_matches_winit_for_wheel_and_touchpad() {
        let wheel = FakeAxis {
            source: smithay::backend::input::AxisSource::Wheel,
            amount: None,
            v120: Some(-120.0),
            time: 42_000,
        };
        let frame = axis_frame(&wheel);
        assert!(frame.discrete);
        assert_eq!(frame.v120, Some((0, -120)));
        assert_eq!(frame.vertical, -15.0);
        assert_eq!(frame.time, 42);

        let touchpad = FakeAxis {
            source: smithay::backend::input::AxisSource::Finger,
            amount: Some(7.5),
            v120: None,
            time: 9_000,
        };
        let frame = axis_frame(&touchpad);
        assert!(!frame.discrete);
        assert_eq!(frame.v120, None);
        assert_eq!(frame.vertical, 7.5);
    }
}
