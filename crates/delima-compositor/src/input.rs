//! Shared pointer and keyboard handling.
//!
//! Both backends feed the same compositor actions: a press goes through the
//! same SSD hit test, the same focus routing and the same grab installation,
//! whether it arrived from a nested winit window or from `libinput` on a TTY.
//! The only backend-specific part is translating a raw device event into these
//! calls, which each backend does itself.
//!
//! The public `pointer_*`/`key_*` injectors exist so `--self-test`,
//! `--verify`, the input probe and the backends all drive one code path.

use smithay::backend::input::{ButtonState, KeyState};
use smithay::input::keyboard::{FilterResult, Keysym, keysyms};
use smithay::input::pointer::{
    AxisFrame, ButtonEvent, Focus as PointerFocusMode, GestureHoldBeginEvent, GestureHoldEndEvent,
    GesturePinchBeginEvent, GesturePinchEndEvent, GesturePinchUpdateEvent, GestureSwipeBeginEvent,
    GestureSwipeEndEvent, GestureSwipeUpdateEvent, MotionEvent, RelativeMotionEvent,
};
use smithay::input::touch::{
    DownEvent as TouchDown, MotionEvent as TouchMotion, UpEvent as TouchUp,
};
use smithay::utils::{Logical, Point, SERIAL_COUNTER};

use crate::grabs::{Edges, MoveGrab, MoveStart, ResizeGrab, ResizeStart};
use crate::snapping::{Rect, SnapState};
use crate::state::{State, TouchSlotBinding};
use tracing::info;

/// evdev code for the left mouse button, as `libinput` and winit both report it.
pub const BTN_LEFT: u32 = 0x110;
/// evdev code for the right mouse button.
pub const BTN_RIGHT: u32 = 0x111;
/// evdev code for the middle mouse button.
pub const BTN_MIDDLE: u32 = 0x112;
/// evdev code for the first side mouse button.
pub const BTN_SIDE: u32 = 0x113;
/// evdev code for the second extra mouse button.
pub const BTN_EXTRA: u32 = 0x114;
/// evdev code for the eraser tool type.
pub const BTN_TOOL_RUBBER: u32 = 0x140;
/// evdev code for the first pen barrel/side button.
pub const BTN_STYLUS: u32 = 0x14b;
/// evdev code for the second pen barrel/side button.
pub const BTN_STYLUS2: u32 = 0x14c;

/// Pixels a single wheel notch pans the workspace strip.
///
/// Continuous amounts arrive as 15 units per notch on the winit backend, so 8
/// keeps one notch at ~120px: enough to feel responsive, small enough that the
/// eased chase is visible rather than a jump.
pub const WHEEL_PAN_STEP: f64 = 8.0;

/// Injects one wheel notch at the current pointer location.
///
/// Used by the input probe; the real path is `handle_input`'s `PointerAxis`,
/// and this calls the same dispatcher so a scroll behaves identically.
pub fn pointer_wheel(state: &mut State, notches: i32) {
    dispatch_pointer_axis(
        state,
        0.0,
        f64::from(notches) * 15.0,
        true,
        Some((0, notches * 120)),
        None,
        (
            smithay::backend::input::AxisRelativeDirection::Identical,
            smithay::backend::input::AxisRelativeDirection::Identical,
        ),
        0,
    );
}

/// Injects a key press and release through the seat's keyboard.
///
/// `keycode` is the raw evdev code (so `30` is `a`), matching what the winit
/// backend delivers.
pub fn key_tap(state: &mut State, keycode: u32) {
    let Some(keyboard) = state.seat().get_keyboard() else {
        return;
    };
    for key_state in [KeyState::Pressed, KeyState::Released] {
        let _ = keyboard.input::<(), _>(
            state,
            keycode.into(),
            key_state,
            SERIAL_COUNTER.next_serial(),
            0,
            |_, _, _| {
                // The probe drives the focused client, so no compositor
                // shortcut may claim the key.
                FilterResult::Forward
            },
        );
    }
}

/// Injects one key press or release through the seat's keyboard.
///
/// Unlike [`key_tap`], this leaves the key in the requested state so a caller
/// can hold it across events. `keycode` is the raw evdev code (converted to
/// Smithay/XKB with the standard `+ 8` offset), and no compositor shortcut may
/// claim the key.
pub fn key_press(state: &mut State, keycode: u32, pressed: bool) {
    let Some(keyboard) = state.seat().get_keyboard() else {
        return;
    };
    let key_state = if pressed {
        KeyState::Pressed
    } else {
        KeyState::Released
    };
    let xkb_keycode = keycode.saturating_add(8);
    let _ = keyboard.input::<(), _>(
        state,
        xkb_keycode.into(),
        key_state,
        SERIAL_COUNTER.next_serial(),
        0,
        |_, _, _| FilterResult::Forward,
    );
}

/// Injects a `modifier + key` chord through the seat's keyboard, forwarding
/// directly to the focused client.
pub fn key_chord(state: &mut State, modifier_keycode: u32, keycode: u32) {
    let Some(keyboard) = state.seat().get_keyboard() else {
        return;
    };
    for (code, key_state) in [
        (modifier_keycode, KeyState::Pressed),
        (keycode, KeyState::Pressed),
        (keycode, KeyState::Released),
        (modifier_keycode, KeyState::Released),
    ] {
        let _ = keyboard.input::<(), _>(
            state,
            code.into(),
            key_state,
            SERIAL_COUNTER.next_serial(),
            0,
            |_, _, _| FilterResult::Forward,
        );
    }
}

/// Injects a pointer motion through the same path as real input.
///
/// Used by `--self-test` and by the compositor's own input handling.
pub fn pointer_motion(state: &mut State, location: Point<f64, Logical>) {
    pointer_motion_with_relative(state, location, None);
}

/// Injects pointer motion with an optional relative-pointer delta.
///
/// Applies any active `zwp_pointer_constraints_v1` constraint first: a locked
/// pointer keeps its visual location pinned while the relative delta is still
/// delivered to the focused client; a confined pointer is clamped into the
/// constraint region.
pub fn pointer_motion_with_relative(
    state: &mut State,
    location: Point<f64, Logical>,
    relative: Option<RelativeMotionEvent>,
) {
    let motion_time = relative
        .as_ref()
        .map_or(0, |event| (event.utime / 1000) as u32);
    if let Some(event) = &relative {
        let time = (event.utime / 1000) as u32;
        if state.keymapper_handle_relative_motion(event.delta.x, event.delta.y, time) {
            return;
        }
    }
    let before = state.pointer_location();
    state.reconcile_game_lock();
    let location = if relative.is_some() {
        state.pointer_location() + (location - before)
    } else {
        location
    };
    let effective = state.apply_pointer_constraint(location);
    if !state.session_lock_active() && state.keymapper_mouse_motion(effective, motion_time) {
        // Stealth mouse-to-touch conversion consumes motion without emitting a
        // `wl_pointer` event, so advance Smithay's pointer location silently to
        // keep it in step with the compositor's authoritative location. A
        // subsequent click/wheel would otherwise hit at the stale position.
        if let Some(pointer) = state.seat().get_pointer() {
            pointer.set_location(effective);
        }
        return;
    }
    state.mark_pointer_moved_by_user();
    let Some(pointer) = state.seat().get_pointer() else {
        return;
    };
    state.set_pointer_location(effective);
    let ssd_captured = state.update_ssd_press_motion(effective);
    let target = if ssd_captured && !state.grab_active() {
        None
    } else {
        state.focus_target_under(effective)
    };
    let target = state.suppress_waydroid_pointer_target(target);
    state.set_pointer_focus_target(target.clone());
    let time = relative
        .as_ref()
        .map_or(0, |event| (event.utime / 1000) as u32);
    pointer.motion(
        state,
        target.clone(),
        &MotionEvent {
            location: effective,
            serial: SERIAL_COUNTER.next_serial(),
            time,
        },
    );
    if let Some(event) = relative {
        pointer.relative_motion(state, target, &event);
    }
    pointer.frame(state);
    // Titlebar / SSD border cursor runs after pointer focus updates so moving
    // over the 6px border halo doesn't have its resize icon overwritten.
    if !state.session_lock_active() && state.update_ssd_hover(effective) {
        state.mark_needs_redraw();
    }
}

/// Releases any stale held pointer button and active pointer grab before a
/// fresh press or after host window focus loss.
pub fn release_stale_pointer_state(state: &mut State, time: u32) {
    let Some(pointer) = state.seat().get_pointer() else {
        return;
    };
    state.clear_waydroid_pointer_focus_if_needed(pointer.current_location(), time);
    if let Some(prev) = state.pressed_button() {
        state.set_pressed_button(prev, false);
        pointer.button(
            state,
            &ButtonEvent {
                serial: SERIAL_COUNTER.next_serial(),
                time,
                button: prev,
                state: ButtonState::Released,
            },
        );
        pointer.frame(state);
    }
    state.clear_ssd_interaction();
    // A popup grab (button 0 in its start data) belongs to the client popup
    // and must survive the next press inside it: unsetting it here would
    // dismiss every GtkDropDown/context menu on its first item click.
    let popup_grab = pointer
        .grab_start_data()
        .is_some_and(|start| start.button == 0);
    if pointer.is_grabbed() && !popup_grab {
        pointer.unset_grab(state, SERIAL_COUNTER.next_serial(), time);
    }
}

/// Handles host winit window focus transitions.
///
/// On focus loss, synthesizes any missed button release, drops any active
/// compositor/implicit grab, and clears pointer focus (`wl_pointer.leave`) so
/// client hover states and clicks never remain stuck when dragging or moving
/// the cursor outside the nested window. On focus return, re-syncs pointer
/// focus to whatever surface sits under the cursor.
pub fn handle_host_focus(state: &mut State, focused: bool) {
    if focused {
        state.sync_pointer_focus();
        return;
    }
    state.release_keymapper_all();
    state.disarm_super_tap();
    state.reset_raw_pointer_motion();
    state.alt_tab_cancel();
    state.release_xwayland_keyboard_grab();
    if let Some(keyboard) = state.seat().get_keyboard() {
        for keycode in keyboard.pressed_keys() {
            // A key whose press was intercepted must not leak a release to the
            // client just because the host window lost focus while it was held.
            let suppressed = state.take_suppressed_key(keycode.raw());
            let result: FilterResult<()> = if suppressed {
                FilterResult::Intercept(())
            } else {
                FilterResult::Forward
            };
            let _ = keyboard.input::<(), _>(
                state,
                keycode,
                KeyState::Released,
                SERIAL_COUNTER.next_serial(),
                0,
                |_, _, _| result,
            );
        }
    }
    state.clear_suppressed_keys();
    release_stale_pointer_state(state, 0);
    state.clear_hover_cursor();
    let Some(pointer) = state.seat().get_pointer() else {
        return;
    };
    let location = pointer.current_location();
    state.set_pointer_focus_target(None);
    pointer.motion(
        state,
        None,
        &MotionEvent {
            location,
            serial: SERIAL_COUNTER.next_serial(),
            time: 0,
        },
    );
    pointer.frame(state);
}

/// Height of the screen's bottom edge that arms a drawer swipe, in pixels.
pub const EDGE_SWIPE_EDGE: f64 = 24.0;

/// Upward travel that completes a drawer swipe, in pixels.
pub const EDGE_SWIPE_TRIGGER: f64 = 64.0;

/// What the edge-swipe recognizer decided for one touch event.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SwipeOutcome {
    /// Not part of a gesture: the event belongs to the client.
    Ignored,
    /// A gesture touch that has not travelled far enough yet.
    Tracking,
    /// The swipe completed.
    Triggered,
}

/// One in-progress edge swipe.
#[derive(Clone, Copy, Debug)]
struct ActiveSwipe {
    slot: i32,
    start_y: f64,
    last_y: f64,
}

/// Recognizes a single-finger swipe up from the bottom screen edge.
///
/// A touch that starts inside the bottom [`EDGE_SWIPE_EDGE`] band and then
/// travels [`EDGE_SWIPE_TRIGGER`] pixels upward becomes a compositor gesture:
/// the client's touch sequence is cancelled and the drawer toggles. Every other
/// touch is forwarded untouched, and only one finger can ever start a gesture,
/// so a two-finger pinch keeps reaching the application.
///
/// Pure state, no Wayland: [`touch_motion`] is the only caller that acts on the
/// outcome.
#[derive(Debug)]
pub struct BottomEdgeSwipe {
    edge: f64,
    trigger: f64,
    active: Option<ActiveSwipe>,
    /// Slot whose client sequence this gesture already cancelled.
    consumed: Option<i32>,
}

impl Default for BottomEdgeSwipe {
    fn default() -> Self {
        Self::new()
    }
}

impl BottomEdgeSwipe {
    /// A recognizer with the standard edge and trigger distances.
    #[must_use]
    pub fn new() -> Self {
        Self::with_thresholds(EDGE_SWIPE_EDGE, EDGE_SWIPE_TRIGGER)
    }

    /// A recognizer with explicit distances, for tests and tuning.
    #[must_use]
    pub fn with_thresholds(edge: f64, trigger: f64) -> Self {
        Self {
            edge: edge.max(0.0),
            trigger: trigger.max(0.0),
            active: None,
            consumed: None,
        }
    }

    /// Records a touch down. Returns whether this touch started a gesture.
    ///
    /// `height` is the logical height of the desktop, so the edge band follows
    /// the real bottom of the screen on any output layout.
    pub fn begin(&mut self, slot: i32, location: Point<f64, Logical>, height: f64) -> bool {
        if self.active.is_some() || self.consumed.is_some() || height <= 0.0 {
            return false;
        }
        if location.y < height - self.edge {
            return false;
        }
        self.active = Some(ActiveSwipe {
            slot,
            start_y: location.y,
            last_y: location.y,
        });
        true
    }

    /// Records touch motion for `slot`.
    pub fn motion(&mut self, slot: i32, location: Point<f64, Logical>) -> SwipeOutcome {
        if self.consumed == Some(slot) {
            return SwipeOutcome::Ignored;
        }
        let Some(active) = self.active.as_mut() else {
            return SwipeOutcome::Ignored;
        };
        if active.slot != slot {
            return SwipeOutcome::Ignored;
        }
        // Only upward travel counts: a downward or purely horizontal drag must
        // never open the drawer, and the gesture has to complete before the
        // finger lifts.
        let upward = location.y < active.last_y;
        active.last_y = location.y;
        if upward && active.start_y - location.y >= self.trigger {
            self.active = None;
            self.consumed = Some(slot);
            return SwipeOutcome::Triggered;
        }
        SwipeOutcome::Tracking
    }

    /// Records a touch up. Returns whether the event belonged to a gesture.
    pub fn end(&mut self, slot: i32) -> bool {
        if self.consumed == Some(slot) {
            self.consumed = None;
            return true;
        }
        if self.active.is_some_and(|active| active.slot == slot) {
            self.active = None;
        }
        false
    }

    /// Whether `slot` was claimed by a completed gesture.
    #[must_use]
    pub fn is_consumed(&self, slot: i32) -> bool {
        self.consumed == Some(slot)
    }

    /// Drops every in-progress gesture, e.g. on a touch cancel.
    pub fn cancel(&mut self) {
        self.active = None;
        self.consumed = None;
    }

    /// Whether a gesture touch is currently being tracked.
    #[cfg(test)]
    #[must_use]
    pub fn is_tracking(&self) -> bool {
        self.active.is_some()
    }
}

/// Finger count claimed by compositor-level touchpad swipes.
pub const THREE_FINGER_SWIPE_FINGERS: u32 = 3;

/// Total travel in logical pixels before a three-finger swipe is claimed.
pub const THREE_FINGER_SWIPE_TRIGGER: f64 = 120.0;

/// Dominant axis must exceed the other by this factor to count as directional.
pub const THREE_FINGER_SWIPE_AXIS_RATIO: f64 = 1.5;

/// What a claimed three-finger swipe asks the compositor to do.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ThreeFingerSwipeAction {
    /// Swipe right: step to the previous workspace on the ring.
    PreviousWorkspace,
    /// Swipe left: step to the next workspace on the ring.
    NextWorkspace,
    /// Swipe up: toggle the fullscreen Workspace Overview.
    ToggleOverview,
    /// Swipe down: close the Workspace Overview when one is open.
    CloseOverview,
}

/// Outcome of feeding one swipe delta to the recognizer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ThreeFingerSwipeOutcome {
    /// Not a tracked three-finger gesture, or the gesture was already claimed.
    Ignored,
    /// Still accumulating travel below the trigger or along a diagonal.
    Tracking,
    /// Crossed the threshold along a clear axis; act once for this gesture.
    Claimed(ThreeFingerSwipeAction),
}

/// One in-progress three-finger swipe.
#[derive(Clone, Copy, Debug)]
struct ActiveThreeFingerSwipe {
    dx: f64,
    dy: f64,
    enabled: bool,
    claimed: bool,
}

/// Recognizes a compositor-level three-finger touchpad swipe.
///
/// Only an eligible three-finger gesture is accumulated, and it is claimed at
/// most once after crossing [`THREE_FINGER_SWIPE_TRIGGER`] with one clearly
/// dominant axis. The recognizer is pure state; the gesture handlers apply the
/// returned action and cancel the client-side swipe once claimed.
#[derive(Debug)]
pub struct ThreeFingerSwipe {
    trigger: f64,
    axis_ratio: f64,
    active: Option<ActiveThreeFingerSwipe>,
}

impl Default for ThreeFingerSwipe {
    fn default() -> Self {
        Self::new()
    }
}

impl ThreeFingerSwipe {
    /// A recognizer with the standard trigger and axis-dominance settings.
    #[must_use]
    pub fn new() -> Self {
        Self::with_thresholds(THREE_FINGER_SWIPE_TRIGGER, THREE_FINGER_SWIPE_AXIS_RATIO)
    }

    /// A recognizer with explicit settings, for tests and tuning.
    #[must_use]
    pub fn with_thresholds(trigger: f64, axis_ratio: f64) -> Self {
        Self {
            trigger: trigger.max(0.0),
            axis_ratio: axis_ratio.max(1.0),
            active: None,
        }
    }

    /// Starts tracking a new gesture.
    ///
    /// Non-three-finger gestures, and gestures begun while compositor
    /// navigation is suppressed, are never claimed.
    pub fn begin(&mut self, fingers: u32, eligible: bool) {
        self.active = (fingers == THREE_FINGER_SWIPE_FINGERS).then_some(ActiveThreeFingerSwipe {
            dx: 0.0,
            dy: 0.0,
            enabled: eligible,
            claimed: false,
        });
    }

    /// Accumulates one swipe delta and reports whether it claims the gesture.
    pub fn update(
        &mut self,
        delta: Point<f64, Logical>,
        eligible: bool,
    ) -> ThreeFingerSwipeOutcome {
        let Some(active) = self.active.as_mut() else {
            return ThreeFingerSwipeOutcome::Ignored;
        };
        if active.claimed {
            return ThreeFingerSwipeOutcome::Ignored;
        }
        if !active.enabled || !eligible {
            active.enabled = false;
            return ThreeFingerSwipeOutcome::Ignored;
        }
        if !delta.x.is_finite() || !delta.y.is_finite() {
            return ThreeFingerSwipeOutcome::Tracking;
        }
        active.dx += delta.x;
        active.dy += delta.y;
        let ax = active.dx.abs();
        let ay = active.dy.abs();
        if ax >= self.trigger && ax >= ay * self.axis_ratio {
            active.claimed = true;
            let action = if active.dx < 0.0 {
                ThreeFingerSwipeAction::NextWorkspace
            } else {
                ThreeFingerSwipeAction::PreviousWorkspace
            };
            return ThreeFingerSwipeOutcome::Claimed(action);
        }
        if ay >= self.trigger && ay >= ax * self.axis_ratio {
            active.claimed = true;
            let action = if active.dy < 0.0 {
                ThreeFingerSwipeAction::ToggleOverview
            } else {
                ThreeFingerSwipeAction::CloseOverview
            };
            return ThreeFingerSwipeOutcome::Claimed(action);
        }
        ThreeFingerSwipeOutcome::Tracking
    }

    /// Ends the current gesture, returning whether the compositor claimed it.
    pub fn end(&mut self) -> bool {
        let claimed = self.is_claimed();
        self.active = None;
        claimed
    }

    /// Drops any in-progress gesture, e.g. on a lock transition.
    pub fn cancel(&mut self) {
        self.active = None;
    }

    /// Whether the current gesture has already been claimed by the compositor.
    #[must_use]
    pub fn is_claimed(&self) -> bool {
        self.active.as_ref().is_some_and(|active| active.claimed)
    }

    /// Whether a gesture is still accumulating travel.
    #[cfg(test)]
    #[must_use]
    pub fn is_tracking(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|active| active.enabled && !active.claimed)
    }
}

/// Routes a pointer-motion update into an active touch/pen-driven SSD grab.
///
/// The move/resize grabs are Smithay pointer grabs, so they consume pointer
/// motion events. Touch and pen events that started SSD chrome translate their
/// own coordinates into that same pointer path while the compositor owns them.
pub(crate) fn ssd_pointer_motion(state: &mut State, location: Point<f64, Logical>, time: u32) {
    state.set_pointer_location(location);
    let _ = state.update_ssd_press_motion(location);
    if !state.grab_active() {
        return;
    }
    let Some(pointer) = state.seat().get_pointer() else {
        return;
    };
    pointer.motion(
        state,
        None,
        &smithay::input::pointer::MotionEvent {
            location,
            serial: SERIAL_COUNTER.next_serial(),
            time,
        },
    );
    pointer.frame(state);
}

/// Completes an SSD press or releases the grab it started.
///
/// Returns whether `handle_ssd_release` consumed the release itself (a control
/// click or titlebar double-click). An active move/resize grab gets the
/// matching pointer button release so it unsets itself instead of leaking.
pub(crate) fn ssd_pointer_release(
    state: &mut State,
    location: Point<f64, Logical>,
    button: u32,
    time: u32,
) -> bool {
    let consumed = state.handle_ssd_release(location, button);
    if !consumed
        && state.grab_active()
        && let Some(pointer) = state.seat().get_pointer()
    {
        pointer.button(
            state,
            &ButtonEvent {
                serial: SERIAL_COUNTER.next_serial(),
                time,
                button,
                state: ButtonState::Released,
            },
        );
        pointer.frame(state);
    }
    state.sync_pointer_focus_with_time(time);
    consumed
}

/// Aborts an SSD press/grab without activating its pending control action.
pub(crate) fn ssd_pointer_cancel(state: &mut State, button: u32, time: u32) {
    let had_grab = state.grab_active();
    state.clear_ssd_interaction();
    if had_grab && let Some(pointer) = state.seat().get_pointer() {
        pointer.button(
            state,
            &ButtonEvent {
                serial: SERIAL_COUNTER.next_serial(),
                time,
                button,
                state: ButtonState::Released,
            },
        );
        pointer.frame(state);
    }
    state.sync_pointer_focus_with_time(time);
}

/// Releases every touch slot binding, ending any SSD grab they own.
fn cleanup_touch_slots(state: &mut State, time: u32) {
    for (_, binding) in state.drain_touch_slot_bindings() {
        if let TouchSlotBinding::Ssd { button, .. } = binding {
            ssd_pointer_cancel(state, button, time);
        }
    }
}

/// Forwards a touch down to the client under it, arming an edge swipe first.
///
/// Touch follows the same compositor chrome and focus routing as a pointer
/// press: SSD titlebars/controls consume the sequence, a touch outside open
/// shell popovers dismisses them, and a touch on an unfocused window or
/// interactive layer focuses it. The slot is bound to the resulting target once
/// here so later motion cannot slide onto another surface mid-drag.
pub fn touch_down(
    state: &mut State,
    slot: smithay::backend::input::TouchSlot,
    location: Point<f64, Logical>,
    time: u32,
) {
    let slot_id = i32::from(slot);
    state.forget_touch_motion(slot_id);
    let height = state.global_bounds().1;
    if !state.session_lock_active() {
        state
            .bottom_edge_swipe_mut()
            .begin(slot_id, location, height);
    }
    state.mark_pointer_moved_by_user();
    let Some(touch) = state.seat().get_touch() else {
        return;
    };
    if !state.session_lock_active() {
        if state.touch_slot_has_ssd() {
            // Another finger already owns an SSD drag: never start a second
            // press (that would overwrite the active grab), but a second finger
            // landing on chrome is suppressed instead of clicking a window
            // behind the titlebar.
            if state.ssd_hit(location).is_some() || state.ssd_resize_hit(location).is_some() {
                state.set_touch_slot_binding(slot_id, TouchSlotBinding::Suppressed);
                return;
            }
        } else {
            if state.handle_ssd_press(location, BTN_LEFT) {
                state.set_touch_slot_binding(
                    slot_id,
                    TouchSlotBinding::Ssd {
                        button: BTN_LEFT,
                        location,
                    },
                );
                return;
            }
            focus_on_press(state, location, None);
            dismiss_shell_overlays_for_press(state, location);
        }
    }
    let focus = state.focus_target_under(location);
    state.set_touch_slot_binding(
        slot_id,
        TouchSlotBinding::Client {
            focus: focus.clone(),
        },
    );
    if state.input_diagnostics {
        state.touch_input_stats.record_physical(time);
    }
    touch.down(
        state,
        focus,
        &TouchDown {
            slot,
            location,
            serial: SERIAL_COUNTER.next_serial(),
            time,
        },
    );
}

/// Forwards touch motion, or completes an edge swipe into a drawer toggle.
pub fn touch_motion(
    state: &mut State,
    slot: smithay::backend::input::TouchSlot,
    location: Point<f64, Logical>,
    time: u32,
) {
    let slot_id = i32::from(slot);
    // libinput can report the same position more than once in a dispatch
    // batch (and a finger at rest repeats it); the client cannot observe a
    // difference, so drop only exact duplicates. Multi-point gestures and
    // `Down`/`Up`/`Cancel` are untouched.
    if state.drop_duplicate_touch_motion(slot_id, location) {
        return;
    }
    if !state.session_lock_active() {
        let outcome = state.bottom_edge_swipe_mut().motion(slot_id, location);
        if outcome == SwipeOutcome::Triggered {
            // The gesture owns this sequence now: cancel so the client never
            // sees a drag it cannot complete, then open the drawer.
            if let Some(touch) = state.seat().get_touch() {
                touch.cancel(state);
            }
            cleanup_touch_slots(state, time);
            state.broadcast(&crate::ipc::Command::ToggleDrawer);
            return;
        }
        if state.bottom_edge_swipe().is_consumed(slot_id) {
            return;
        }
    }
    let Some(binding) = state.touch_slot_binding(slot_id).cloned() else {
        return;
    };
    match binding {
        TouchSlotBinding::Client { focus } => {
            let Some(touch) = state.seat().get_touch() else {
                return;
            };
            // The focus passed to Smithay is the down-target anchor; the
            // default grab routes to its own stored slot focus, and custom
            // grabs keep seeing the original surface origin during DnD.
            if state.input_diagnostics {
                state.touch_input_stats.record_physical(time);
            }
            touch.motion(
                state,
                focus,
                &TouchMotion {
                    slot,
                    location,
                    time,
                },
            );
        }
        TouchSlotBinding::Ssd { .. } => {
            state.update_touch_ssd_location(slot_id, location);
            ssd_pointer_motion(state, location, time);
        }
        TouchSlotBinding::Suppressed => {}
    }
}

/// Forwards a touch up unless the sequence belonged to an edge swipe or SSD.
pub fn touch_up(state: &mut State, slot: smithay::backend::input::TouchSlot, time: u32) {
    let slot_id = i32::from(slot);
    state.forget_touch_motion(slot_id);
    if state.bottom_edge_swipe_mut().end(slot_id) {
        if let Some(TouchSlotBinding::Ssd { button, .. }) = state.take_touch_slot_binding(slot_id) {
            ssd_pointer_cancel(state, button, time);
        }
        return;
    }
    match state.take_touch_slot_binding(slot_id) {
        Some(TouchSlotBinding::Ssd { button, location }) => {
            let _ = ssd_pointer_release(state, location, button, time);
        }
        Some(TouchSlotBinding::Suppressed) => {}
        Some(TouchSlotBinding::Client { .. }) | None => {
            let Some(touch) = state.seat().get_touch() else {
                return;
            };
            if state.input_diagnostics {
                state.touch_input_stats.record_physical(time);
            }
            touch.up(
                state,
                &TouchUp {
                    slot,
                    serial: SERIAL_COUNTER.next_serial(),
                    time,
                },
            );
        }
    }
}

/// Ends the current touch frame, so clients see one atomic update.
pub fn touch_frame(state: &mut State) {
    if let Some(touch) = state.seat().get_touch() {
        touch.frame(state);
        state.touch_flush_pending = true;
    }
}

/// Cancels the whole touch sequence and any in-progress edge swipe.
pub fn touch_cancel(state: &mut State) {
    state.bottom_edge_swipe_mut().cancel();
    state.clear_physical_touch_motion();
    cleanup_touch_slots(state, 0);
    if let Some(touch) = state.seat().get_touch() {
        touch.cancel(state);
    }
}

/// Applies one claimed three-finger swipe action to the compositor.
fn perform_three_finger_swipe(state: &mut State, action: ThreeFingerSwipeAction) {
    match action {
        ThreeFingerSwipeAction::PreviousWorkspace => state.step_workspace(-1),
        ThreeFingerSwipeAction::NextWorkspace => state.step_workspace(1),
        ThreeFingerSwipeAction::ToggleOverview => {
            state.broadcast(&crate::ipc::Command::ToggleWorkspaceOverview);
        }
        ThreeFingerSwipeAction::CloseOverview => {
            if state.drawer_open() {
                state.broadcast(&crate::ipc::Command::CloseWorkspaceOverview);
            }
        }
    }
}

/// Routes a swipe gesture begin to the recognizer and focused client.
pub fn gesture_swipe_begin(state: &mut State, fingers: u32, time: u32) {
    let eligible = !state.session_lock_active() && !state.grab_active();
    state.three_finger_swipe_mut().begin(fingers, eligible);
    let Some(pointer) = state.seat().get_pointer() else {
        return;
    };
    pointer.gesture_swipe_begin(
        state,
        &GestureSwipeBeginEvent {
            serial: SERIAL_COUNTER.next_serial(),
            time,
            fingers,
        },
    );
}

/// Routes a swipe gesture update, claiming three-finger swipes once.
pub fn gesture_swipe_update(state: &mut State, delta: Point<f64, Logical>, time: u32) {
    let eligible = !state.session_lock_active() && !state.grab_active();
    if let ThreeFingerSwipeOutcome::Claimed(action) =
        state.three_finger_swipe_mut().update(delta, eligible)
    {
        perform_three_finger_swipe(state, action);
    }
    // A claimed gesture belongs to the compositor: suppress remaining updates
    // so the client never also scrolls or navigates.
    if state.three_finger_swipe().is_claimed() {
        return;
    }
    let Some(pointer) = state.seat().get_pointer() else {
        return;
    };
    pointer.gesture_swipe_update(state, &GestureSwipeUpdateEvent { time, delta });
}

/// Routes a swipe gesture end, cancelling the client side when claimed.
pub fn gesture_swipe_end(state: &mut State, cancelled: bool, time: u32) {
    let claimed = state.three_finger_swipe_mut().end();
    let Some(pointer) = state.seat().get_pointer() else {
        return;
    };
    pointer.gesture_swipe_end(
        state,
        &GestureSwipeEndEvent {
            serial: SERIAL_COUNTER.next_serial(),
            time,
            cancelled: cancelled || claimed,
        },
    );
}

/// Routes a pinch gesture begin to the focused client.
pub fn gesture_pinch_begin(state: &mut State, fingers: u32, time: u32) {
    let Some(pointer) = state.seat().get_pointer() else {
        return;
    };
    pointer.gesture_pinch_begin(
        state,
        &GesturePinchBeginEvent {
            serial: SERIAL_COUNTER.next_serial(),
            time,
            fingers,
        },
    );
}

/// Routes a pinch gesture update to the focused client.
pub fn gesture_pinch_update(
    state: &mut State,
    delta: Point<f64, Logical>,
    scale: f64,
    rotation: f64,
    time: u32,
) {
    let Some(pointer) = state.seat().get_pointer() else {
        return;
    };
    pointer.gesture_pinch_update(
        state,
        &GesturePinchUpdateEvent {
            time,
            delta,
            scale,
            rotation,
        },
    );
}

/// Routes a pinch gesture end to the focused client.
pub fn gesture_pinch_end(state: &mut State, cancelled: bool, time: u32) {
    let Some(pointer) = state.seat().get_pointer() else {
        return;
    };
    pointer.gesture_pinch_end(
        state,
        &GesturePinchEndEvent {
            serial: SERIAL_COUNTER.next_serial(),
            time,
            cancelled,
        },
    );
}

/// Routes a hold gesture begin to the focused client.
pub fn gesture_hold_begin(state: &mut State, fingers: u32, time: u32) {
    let Some(pointer) = state.seat().get_pointer() else {
        return;
    };
    pointer.gesture_hold_begin(
        state,
        &GestureHoldBeginEvent {
            serial: SERIAL_COUNTER.next_serial(),
            time,
            fingers,
        },
    );
}

/// Routes a hold gesture end to the focused client.
pub fn gesture_hold_end(state: &mut State, cancelled: bool, time: u32) {
    let Some(pointer) = state.seat().get_pointer() else {
        return;
    };
    pointer.gesture_hold_end(
        state,
        &GestureHoldEndEvent {
            serial: SERIAL_COUNTER.next_serial(),
            time,
            cancelled,
        },
    );
}

/// Injects a pointer button through the same path as real input.
pub fn pointer_button(state: &mut State, button: u32, pressed: bool) {
    pointer_button_with_time(state, button, pressed, 0);
}

/// Injects a pointer button carrying the backend event's timestamp.
///
/// The bare-metal backend passes `event.time_msec()` so client-side gesture
/// and double-click tracking sees real timestamps; the test helpers keep the
/// zero-time `pointer_button` wrapper.
pub fn pointer_button_with_time(state: &mut State, button: u32, pressed: bool, time: u32) {
    let allow_alt_grab = state.input_config().alt_drag;
    pointer_button_event(state, button, pressed, time, allow_alt_grab);
}

/// Shared pointer-button path, optionally allowing the nested backend's
/// `Alt`+drag shortcut. Returns `true` when the event was consumed by
/// compositor chrome and must not be forwarded to a client.
pub fn pointer_button_event(
    state: &mut State,
    button: u32,
    pressed: bool,
    time: u32,
    allow_alt_grab: bool,
) -> bool {
    let Some(pointer) = state.seat().get_pointer() else {
        return false;
    };
    state.reconcile_game_lock();
    let location = state.pointer_location();
    pointer.set_location(location);
    let locked = state.session_lock_active();
    if !locked {
        state.clear_waydroid_pointer_focus_if_needed(location, time);
        if button == BTN_LEFT {
            if pressed && state.keymapper_mouse_press(location, time) {
                return true;
            }
            if !pressed && state.keymapper_mouse_release(time) {
                return true;
            }
        } else if state.keymapper_mouse_extra_button(button, pressed, location, time) {
            return true;
        }
    }
    if pressed {
        let mut consumed = false;
        if !locked {
            if !state.focused_x11_game() {
                release_stale_pointer_state(state, time);
            }
            // A press on an SSD titlebar or control belongs to the compositor,
            // not to any client surface.
            consumed = state.handle_ssd_press(location, button);
            if !consumed {
                handle_pointer_press_with_time(state, location, time);
                let alt_held = !state.focused_x11_game()
                    && state
                        .seat()
                        .get_keyboard()
                        .is_some_and(|keyboard| keyboard.modifier_state().alt);
                if alt_held && button == BTN_MIDDLE && !state.grab_active() {
                    state.snap_workspace_to_nearest();
                    return true;
                }
                let alt = allow_alt_grab && alt_held;
                if alt && !state.grab_active() {
                    state.set_pressed_button(button, true);
                    start_alt_grab(state, location, button);
                    return true;
                }
            } else {
                // Focus moved to the SSD window; make sure pointer enter/leave
                // reaches the right surface before the (suppressed) press.
                state.sync_pointer_focus_with_time(time);
            }
        }
        state.set_pressed_button(button, true);
        if !consumed {
            pointer.button(
                state,
                &ButtonEvent {
                    serial: SERIAL_COUNTER.next_serial(),
                    time,
                    button,
                    state: ButtonState::Pressed,
                },
            );
            pointer.frame(state);
        }
        consumed
    } else {
        let consumed = !locked && state.handle_ssd_release(location, button);
        state.set_pressed_button(button, false);
        if !consumed {
            pointer.button(
                state,
                &ButtonEvent {
                    serial: SERIAL_COUNTER.next_serial(),
                    time,
                    button,
                    state: ButtonState::Released,
                },
            );
            pointer.frame(state);
        }
        if locked {
            state.lock_refresh_focus();
        } else {
            state.sync_pointer_focus_with_time(time);
        }
        consumed
    }
}

/// Syncs pointer focus, updates keyboard focus, and dismisses open popovers
/// or the side panel when a pointer press lands outside their triggers.
pub fn handle_pointer_press_with_time(state: &mut State, location: Point<f64, Logical>, time: u32) {
    if state.session_lock_active() {
        state.lock_refresh_focus();
        return;
    }
    state.sync_pointer_focus_with_time(time);
    focus_on_press(state, location, Some(time));
    dismiss_shell_overlays_for_press(state, location);
}

/// Dismisses open shell popovers, side panel, and drawer when a press lands
/// outside their surfaces. Shared by pointer, touch and tablet tip-down.
pub(crate) fn dismiss_shell_overlays_for_press(state: &mut State, location: Point<f64, Logical>) {
    let layer_ns = state
        .focus_target_under(location)
        .and_then(|(surface, _)| state.layer_surface_for(&surface))
        .map(|layer| layer.namespace().to_string());
    let keep_quick = matches!(
        layer_ns.as_deref(),
        Some("delima-tray-popover" | "delima-quick-popover" | "delima-shell")
    );
    let keep_sidepanel = matches!(
        layer_ns.as_deref(),
        Some("delima-sidepanel" | "delima-shell" | "delima-overlay")
    );
    let keep_shell_overlay = matches!(
        layer_ns.as_deref(),
        Some(
            "delima-shell"
                | "delima-overlay"
                | "delima-tray-popover"
                | "delima-quick-popover"
                | "delima-sidepanel"
        )
    );
    if !keep_quick {
        state.broadcast(&crate::ipc::Command::CloseQuick);
    }
    if !keep_sidepanel {
        state.broadcast(&crate::ipc::Command::CloseSidePanel);
    }
    if !keep_shell_overlay {
        // A FullscreenPeek island can be up while the fullscreen app still
        // holds a locked pointer; dismissing it by clicking the app must
        // release that constraint so the click and later input reach the app.
        let fullscreen_peek = state.fullscreen_active() && state.has_visible_layer("delima-shell");
        if state.drawer_open()
            || state.has_visible_layer("delima-overlay")
            || state.has_visible_layer("delima-tray-popover")
            || state.has_visible_layer("delima-sidepanel")
            || (fullscreen_peek && !state.focused_x11_game())
        {
            state.release_pointer_constraint();
        }
        state.broadcast(&crate::ipc::Command::CloseDrawer);
    }
}

/// Transfers keyboard focus on a pointer/touch/pen press to match click
/// routing. `pointer_time` is `Some` only on the real pointer path, where a
/// non-focusable layer click also re-syncs pointer enter at the event time.
pub(crate) fn focus_on_press(
    state: &mut State,
    location: Point<f64, Logical>,
    pointer_time: Option<u32>,
) {
    if state.session_lock_active() {
        return;
    }
    let Some((surface, _)) = state.focus_target_under(location) else {
        if state.keyboard_focus_on_layer() {
            state.apply_focus();
        }
        return;
    };
    if let Some(layer) = state.layer_surface_for(&surface) {
        if layer.can_receive_keyboard_focus() {
            state.focus_layer_surface(&surface);
        } else if state.keyboard_focus_on_layer()
            && (layer.namespace() != "delima-shell" || state.keyboard_focus_layer_released())
        {
            // Clicking the wallpaper or another non-focusable layer while a
            // transient popover holds keyboard focus returns focus to windows;
            // clicking the bottom panel keeps open tray/sidepanel Esc-dismissible
            // unless the focused layer already gave its focus up (a closed
            // overlay), which would otherwise leave the seat stuck on it and
            // make the panel unclickable until an app window was clicked.
            state.apply_focus();
            if let Some(time) = pointer_time {
                state.sync_pointer_focus_with_time(time);
            }
        }
    } else {
        state.focus_surface(&surface);
    }
}

/// Routes pointer scroll events cleanly by target and modifier state:
///
/// - `Super/Alt + Scroll` anywhere free-scrolls the workspace strip
///   (`Super/Alt + Ctrl + Scroll` snaps per workspace).
/// - Plain scroll over empty desktop or the wallpaper layer free-scrolls the
///   workspace strip (`Ctrl + Scroll` snaps per workspace).
/// - Plain scroll over an app window or `Top`/`Overlay` shell surface always
///   forwards directly to the surface under the cursor after syncing pointer focus.
#[allow(clippy::too_many_arguments)]
pub fn dispatch_pointer_axis(
    state: &mut State,
    horizontal: f64,
    vertical: f64,
    discrete: bool,
    v120: Option<(i32, i32)>,
    source: Option<smithay::backend::input::AxisSource>,
    relative_direction: (
        smithay::backend::input::AxisRelativeDirection,
        smithay::backend::input::AxisRelativeDirection,
    ),
    time: u32,
) {
    let Some(pointer) = state.seat().get_pointer() else {
        return;
    };
    let location = state.pointer_location();
    pointer.set_location(location);
    if state.session_lock_active() {
        state.lock_refresh_focus();
        pointer.axis(
            state,
            AxisFrame {
                source,
                relative_direction,
                time,
                axis: (horizontal, vertical),
                v120,
                stop: (false, false),
            },
        );
        pointer.frame(state);
        return;
    }
    if state.keymapper_wheel_to_swipe(location, vertical, time) {
        return;
    }
    let target = state.focus_target_under(location);
    let over_desktop = match &target {
        None => true,
        Some((surface, _)) => state.layer_surface_for(surface).is_some_and(|layer| {
            layer.layer() == smithay::wayland::shell::wlr_layer::Layer::Background
                || layer.namespace() == "delima-wallpaper"
        }),
    };
    let modifiers = state
        .seat()
        .get_keyboard()
        .map(|keyboard| keyboard.modifier_state());
    let alt_held = modifiers.is_some_and(|m| m.alt && !state.focused_x11_game());
    let super_or_alt = alt_held || modifiers.is_some_and(|m| m.logo);
    let ctrl = modifiers.is_some_and(|m| m.ctrl);

    // Scrolling while dragging a window carries it across workspaces:
    // plain scroll free-pans the strip; Alt+scroll snaps directly to the next
    // workspace with focus.
    if state.move_grab_window().is_some() {
        let primary = if horizontal.abs() > vertical.abs() {
            horizontal
        } else {
            vertical
        };
        if primary != 0.0 {
            if alt_held || ctrl {
                if let Some(step) = state.take_workspace_scroll_step(primary, discrete) {
                    state.step_workspace(step);
                }
            } else {
                state.pan_workspace(primary * WHEEL_PAN_STEP);
            }
        }
        return;
    }

    if super_or_alt || over_desktop {
        if modifiers.is_some_and(|m| m.logo) {
            state.disarm_super_tap();
        }
        let primary = if horizontal.abs() > vertical.abs() {
            horizontal
        } else {
            vertical
        };
        if primary != 0.0 {
            if ctrl {
                if let Some(step) = state.take_workspace_scroll_step(primary, discrete) {
                    state.step_workspace(step);
                }
            } else {
                state.pan_workspace(primary * WHEEL_PAN_STEP);
            }
        }
        return;
    }

    state.sync_pointer_focus();
    pointer.axis(
        state,
        AxisFrame {
            source,
            relative_direction,
            time,
            axis: (horizontal, vertical),
            v120,
            stop: (false, false),
        },
    );
    // Clients ignore axis events that are not terminated by a frame.
    pointer.frame(state);
}

/// Injects a wheel scroll through the same path as real input.
///
/// Used by `--self-test`; `horizontal`/`vertical` are continuous amounts in
/// the same units the winit backend reports.
pub fn pointer_axis(state: &mut State, horizontal: f64, vertical: f64) {
    dispatch_pointer_axis(
        state,
        horizontal,
        vertical,
        true,
        Some((
            (horizontal * 8.0).round() as i32,
            (vertical * 8.0).round() as i32,
        )),
        Some(smithay::backend::input::AxisSource::Wheel),
        (
            smithay::backend::input::AxisRelativeDirection::Identical,
            smithay::backend::input::AxisRelativeDirection::Identical,
        ),
        0,
    );
}

/// Installs a move grab for the window under `location`.
///
/// Returns `false` when there is no window there. Shared by the `Alt`+drag
/// shortcut and the interactive self-test so both exercise identical code.
pub fn start_move_grab(state: &mut State, location: Point<f64, Logical>, button: u32) -> bool {
    if state.session_lock_active() {
        return false;
    }
    state.release_pointer_constraint();
    let Some(surface) = state.surface_under(location) else {
        return false;
    };
    let Some(id) = state.window_id_for_surface(&surface) else {
        return false;
    };
    state.focus_window(id);
    // Dragging a snapped/maximized window restores it first, anchored under
    // the cursor, so the drag continues naturally from the current pointer.
    let rebased = state.begin_drag_unmaximize(id, location);
    let Some(entry) = state.window(id) else {
        return false;
    };
    let window = entry.clone();
    let origin = match rebased {
        Some(origin) => origin,
        None => match state.space().element_location(&window) {
            Some(origin) => origin,
            None => return false,
        },
    };
    let Some(pointer) = state.seat().get_pointer() else {
        return false;
    };
    let grab_start = smithay::input::pointer::GrabStartData {
        focus: Some((surface, location)),
        button,
        location,
    };
    state.begin_move_grab_window(id);
    pointer.set_grab(
        state,
        MoveGrab::new(MoveStart {
            window,
            origin,
            // `Alt`+drag and the self-test grab from arbitrary content, not a
            // titlebar, so they never arm the top-edge maximize preview.
            from_titlebar: false,
            start: grab_start,
        }),
        SERIAL_COUNTER.next_serial(),
        PointerFocusMode::Clear,
    );
    true
}

/// Installs a resize grab for the window under `location`.
///
/// Uses the same `ResizeGrab` the protocol and `Alt`+drag paths use, so the
/// commit-driven repositioning is exercised exactly as in production.
pub fn start_resize_grab(
    state: &mut State,
    location: Point<f64, Logical>,
    edges: Edges,
    button: u32,
) -> bool {
    if state.session_lock_active() {
        return false;
    }
    state.release_pointer_constraint();
    let Some(surface) = state.surface_under(location) else {
        return false;
    };
    let Some(id) = state.window_id_for_surface(&surface) else {
        return false;
    };
    state.focus_window(id);
    let Some(entry) = state.window(id).cloned() else {
        return false;
    };
    let Some(managed) = state.managed(id).cloned() else {
        return false;
    };
    let Some(geometry) = state
        .space()
        .element_geometry(&entry)
        .map(|g| Rect::new(g.loc.x, g.loc.y, g.size.w, g.size.h))
    else {
        return false;
    };
    let Some(pointer) = state.seat().get_pointer() else {
        return false;
    };
    pointer.set_grab(
        state,
        ResizeGrab::new(ResizeStart {
            toplevel: managed,
            window_id: id,
            start_geometry: geometry,
            edges,
            start_buffer_size: (entry.bbox().size.w, entry.bbox().size.h),
            // The button that actually started the drag: `ResizeGrab` ends on
            // the release of this button, so a mismatch here leaves the grab
            // installed forever and silently swallows every later click.
            start: smithay::input::pointer::GrabStartData {
                focus: Some((surface, location)),
                button,
                location,
            },
        }),
        SERIAL_COUNTER.next_serial(),
        PointerFocusMode::Clear,
    );
    true
}

/// Chooses the resize edges for an `Alt+Right-drag` at `pointer`.
///
/// The quadrant relative to the window center picks the matching corner; a
/// small deadzone around the center axes narrows that to a single edge, and
/// the exact center falls back to the legacy bottom-right resize.
#[must_use]
pub fn alt_resize_edges(pointer: Point<f64, Logical>, bounds: Rect) -> Edges {
    const DEADZONE: f64 = 8.0;
    let center_x = f64::from(bounds.x) + f64::from(bounds.width) / 2.0;
    let center_y = f64::from(bounds.y) + f64::from(bounds.height) / 2.0;
    let dx = pointer.x - center_x;
    let dy = pointer.y - center_y;
    if dx.abs() <= DEADZONE && dy.abs() <= DEADZONE {
        return Edges {
            right: true,
            bottom: true,
            ..Edges::default()
        };
    }
    let mut edges = Edges::default();
    if dx < -DEADZONE {
        edges.left = true;
    } else if dx > DEADZONE {
        edges.right = true;
    }
    if dy < -DEADZONE {
        edges.top = true;
    } else if dy > DEADZONE {
        edges.bottom = true;
    }
    if edges == Edges::default() {
        edges.right = true;
        edges.bottom = true;
    }
    edges
}

/// Starts an Alt+drag move (left) or resize (right) grab.
pub fn start_alt_grab(state: &mut State, location: Point<f64, Logical>, button: u32) {
    if state.session_lock_active() {
        return;
    }
    state.release_pointer_constraint();
    let Some(surface) = state.surface_under(location) else {
        return;
    };
    let Some(id) = state.window_id_for_surface(&surface) else {
        return;
    };
    state.focus_window(id);
    let Some(entry) = state.window(id) else {
        return;
    };
    let window = entry.clone();
    let Some(origin) = state.space().element_location(&window) else {
        return;
    };
    let Some(pointer) = state.seat().get_pointer() else {
        return;
    };
    let geometry = state
        .space()
        .element_geometry(&window)
        .map(|g| Rect::new(g.loc.x, g.loc.y, g.size.w, g.size.h))
        .unwrap_or_default();
    let grab_start = smithay::input::pointer::GrabStartData {
        focus: Some((surface, location)),
        button,
        location,
    };

    if button == BTN_LEFT {
        state.set_grab_cursor(smithay::input::pointer::CursorIcon::Grabbing);
        state.begin_move_grab_window(id);
        pointer.set_grab(
            state,
            MoveGrab::new(MoveStart {
                window,
                origin,
                from_titlebar: false,
                start: grab_start,
            }),
            SERIAL_COUNTER.next_serial(),
            PointerFocusMode::Clear,
        );
    } else if button == BTN_RIGHT {
        let Some(managed) = state.managed(id).cloned() else {
            return;
        };
        let start_buffer_size = (window.bbox().size.w, window.bbox().size.h);
        let outline = if state.is_server_decorated(id) {
            Rect::new(
                geometry.x,
                geometry.y - crate::state::SSD_TITLEBAR_HEIGHT,
                geometry.width,
                geometry.height + crate::state::SSD_TITLEBAR_HEIGHT,
            )
        } else {
            geometry
        };
        let edges = alt_resize_edges(location, outline);
        state.set_grab_cursor(State::cursor_for_edges(edges));
        let grab = ResizeGrab::new(ResizeStart {
            toplevel: managed,
            window_id: id,
            start_geometry: geometry,
            edges,
            start_buffer_size,
            start: grab_start,
        });
        pointer.set_grab(
            state,
            grab,
            SERIAL_COUNTER.next_serial(),
            PointerFocusMode::Clear,
        );
    }
}

/// Keyboard shortcut filter. `Intercept` keeps the key away from clients.
///
/// Keys whose press the compositor swallowed are tracked by keycode so their
/// matching release is swallowed too: a client must never receive an orphan
/// release, and a forwarded press must always be paired with its release.
pub fn shortcut(
    state: &mut State,
    modifiers: &smithay::input::keyboard::ModifiersState,
    keysym: smithay::input::keyboard::KeysymHandle<'_>,
    key_state: KeyState,
) -> FilterResult<()> {
    shortcut_at(state, modifiers, keysym, key_state, 0)
}

/// Keep the libinput timestamp when a keyboard binding generates touch.
pub(crate) fn shortcut_at(
    state: &mut State,
    modifiers: &smithay::input::keyboard::ModifiersState,
    keysym: smithay::input::keyboard::KeysymHandle<'_>,
    key_state: KeyState,
    time: u32,
) -> FilterResult<()> {
    if state.session_lock_active() {
        // No desktop shortcut may run while locked. Only an active lock
        // surface may receive keys; a client popup grab that stole focus is
        // swallowed until the next lock focus refresh replaces it.
        let on_lock_surface = state
            .keyboard_focus()
            .is_some_and(|surface| state.session_lock.active_lock_surface(surface));
        return if on_lock_surface {
            FilterResult::Forward
        } else {
            FilterResult::Intercept(())
        };
    }
    if state.recording_shortcut() && !is_exit_chord(modifiers, &keysym) {
        state.disarm_super_tap();
        return FilterResult::Forward;
    }
    let keycode = keysym.raw_code().raw();
    if state.keymapper_handle_key(modifiers, &keysym, key_state, time) {
        if key_state == KeyState::Pressed {
            state.suppress_key(keycode);
        } else {
            state.take_suppressed_key(keycode);
        }
        return FilterResult::Intercept(());
    }
    if key_state == KeyState::Released && state.take_suppressed_key(keycode) {
        return FilterResult::Intercept(());
    }
    state.prune_alt_tab();
    let result = shortcut_inner(state, modifiers, keysym, key_state);
    if key_state == KeyState::Pressed && matches!(result, FilterResult::Intercept(())) {
        state.suppress_key(keycode);
    }
    result
}

fn shortcut_inner(
    state: &mut State,
    modifiers: &smithay::input::keyboard::ModifiersState,
    keysym: smithay::input::keyboard::KeysymHandle<'_>,
    key_state: KeyState,
) -> FilterResult<()> {
    let sym = keysym.modified_sym();
    let raw_syms = keysym.raw_syms();

    // Super is forwarded to clients, so a tap is detected on release: press
    // arms it, any other key disarms it, release toggles the drawer. This works
    // without stealing every Super shortcut from applications.
    //
    // The check has to look at the *raw* symbols: `modified_sym()` applies the
    // active modifiers, so with Super held down it reports the modifier
    // itself for some layouts and a shifted variant for others, which would
    // make the tap detector miss the release entirely.
    let is_super = matches!(sym.raw(), keysyms::KEY_Super_L | keysyms::KEY_Super_R)
        || raw_syms
            .iter()
            .any(|raw| matches!(raw.raw(), keysyms::KEY_Super_L | keysyms::KEY_Super_R));
    if is_super {
        match key_state {
            KeyState::Pressed => {
                state.arm_super_tap();
                return FilterResult::Forward;
            }
            KeyState::Released => {
                if state.take_super_tap() {
                    state.broadcast(&crate::ipc::Command::ToggleDrawer);
                }
                // The press was forwarded to the focused client, so its
                // release and cleared Logo modifier must reach the client too.
                return FilterResult::Forward;
            }
        }
    }
    if key_state == KeyState::Pressed {
        // Any other key means this was a Super chord, not a bare tap.
        state.disarm_super_tap();
    }
    // Genshin uses bare Alt to switch to its menu cursor. Alt+Tab and
    // Super still release immediately, even when a game owns the pointer.
    if key_state == KeyState::Pressed
        && (modifiers.logo
            || (modifiers.alt && (!state.focused_x11_game() || is_tab_key(sym, &raw_syms))))
    {
        state.release_pointer_constraint();
    }

    // The Alt+Tab switcher owns the Alt release: commit the highlighted
    // window before the generic release pass-through below.
    if state.alt_tab_active() {
        let is_alt = matches!(sym.raw(), keysyms::KEY_Alt_L | keysyms::KEY_Alt_R)
            || raw_syms
                .iter()
                .any(|raw| matches!(raw.raw(), keysyms::KEY_Alt_L | keysyms::KEY_Alt_R));
        if is_alt && key_state == KeyState::Released {
            state.alt_tab_commit();
            return FilterResult::Forward;
        }
        if !modifiers.alt {
            // Alt was released under a keysym we do not recognise, or its
            // modifier bit was cleared by a focus/grab handoff. Never leave
            // the switcher (and its Escape interception) armed forever.
            if key_state == KeyState::Released {
                state.alt_tab_commit();
                return FilterResult::Forward;
            }
            state.alt_tab_cancel();
        }
    }

    // `Print` captures the whole output; `Super+Print` opens the region picker.
    if has_keysym(sym, &raw_syms, &[keysyms::KEY_Print]) {
        if key_state == KeyState::Pressed {
            state.request_screenshot(modifiers.logo);
        }
        return FilterResult::Intercept(());
    }

    // Hardware function keys are compositor notifications. They are
    // independent of modifiers; only the press broadcasts, the release is
    // swallowed so the client never sees a stray release.
    if let Some(action) = hardware_action_for(sym, &raw_syms) {
        if key_state == KeyState::Pressed {
            state.broadcast(&crate::ipc::Command::HardwareAction(action.to_owned()));
        }
        return FilterResult::Intercept(());
    }

    let is_escape = sym.raw() == keysyms::KEY_Escape
        || raw_syms.iter().any(|raw| raw.raw() == keysyms::KEY_Escape);
    if is_escape && key_state == KeyState::Pressed && state.alt_tab_active() {
        state.alt_tab_cancel();
        return FilterResult::Intercept(());
    }

    if key_state == KeyState::Released {
        // Swallow the release of a repeated Tab press while Alt+Tab is held.
        if state.alt_tab_active() && modifiers.alt && !modifiers.logo && is_tab_key(sym, &raw_syms)
        {
            return FilterResult::Intercept(());
        }
        return FilterResult::Forward;
    }

    // The panic chords come first, before every other binding and before any
    // client: `Ctrl+Alt+Backspace` (the X11 server-zap spelling) and
    // `Alt+Shift+Q` must always release the VT, even with a grab active, a
    // fullscreen client focused, or a shortcut table that disagrees. One
    // keypress is the point.
    if is_exit_chord(modifiers, &keysym) {
        info!("exit chord pressed; releasing the session");
        state.request_exit();
        return FilterResult::Intercept(());
    }

    // The Super Overview is a compositor overlay, not a focused layer: an app
    // or game may still own keyboard focus while it is open. Escape must close
    // the Overview regardless of who the keyboard focus is on.
    if is_escape && state.drawer_open() {
        state.broadcast(&crate::ipc::Command::CloseDrawer);
        state.broadcast(&crate::ipc::Command::CloseWorkspaceOverview);
        return FilterResult::Intercept(());
    }

    if !modifiers.alt && !modifiers.logo && !modifiers.ctrl {
        return FilterResult::Forward;
    }

    // Alt+Tab / Alt+Shift+Tab run the compositor-side MRU switcher. Super+Tab
    // remains the Workspace Overview.
    if modifiers.alt && !modifiers.logo && !modifiers.ctrl && is_tab_key(sym, &raw_syms) {
        state.alt_tab_step(modifiers.shift);
        return FilterResult::Intercept(());
    }

    // `Super+Space` cycles keyboard layouts, but only when the keymap actually
    // has more than one: with a single layout the chord stays with the client,
    // where input methods use it to switch their own engine. `Alt+Space`
    // remains the drawer toggle in both cases.
    if modifiers.logo
        && !modifiers.alt
        && !modifiers.shift
        && !modifiers.ctrl
        && sym.raw() == keysyms::KEY_space
        && state.keyboard_layout_count() > 1
    {
        state.switch_keyboard_layout();
        return FilterResult::Intercept(());
    }

    // Super+Shift+1..9 move the focused window to a
    // workspace; the shifted digit produces the punctuation keysym on most
    // layouts, so both spellings are accepted.
    if modifiers.logo
        && !modifiers.ctrl
        && !modifiers.alt
        && modifiers.shift
        && let Some(workspace) = workspace_for_keysym(sym)
        && workspace <= state.workspace_count()
    {
        if state.focused().is_some() {
            state.move_focused_to_workspace(workspace);
            info!(
                workspace,
                focused = ?state.focused(),
                "window moved to workspace"
            );
        }
        return FilterResult::Intercept(());
    }

    // Super+1..9 snaps smoothly along the shortest modular arc.
    if modifiers.logo
        && !modifiers.ctrl
        && !modifiers.alt
        && !modifiers.shift
        && let Some(workspace) = workspace_for_keysym(sym)
        && workspace <= state.workspace_count()
    {
        state.switch_workspace(workspace);
        info!(workspace = state.active_workspace(), "workspace switched");
        return FilterResult::Intercept(());
    }

    let base = raw_syms.first().copied().unwrap_or(sym);
    let Some(action) = chord_action(modifiers, base) else {
        return FilterResult::Forward;
    };
    match action {
        ChordAction::Clipboard => state.broadcast(&crate::ipc::Command::ToggleClipboard),
        ChordAction::Record => {
            state.broadcast(&crate::ipc::Command::HardwareAction("record-toggle".into()))
        }
        ChordAction::Region => state.request_screenshot(true),
        ChordAction::Edge => state.toggle_fullscreen_edge_lock(),
        ChordAction::Fullscreen => state.toggle_focused_fullscreen(),
        // Ask the shell to check for a locker and launch it via the same
        // path as the session menu. A bare isolation request has no unlock UI.
        ChordAction::Lock => state.broadcast(&crate::ipc::Command::RequestLock),
        ChordAction::ToggleDrawer => {
            state.broadcast(&crate::ipc::Command::ToggleDrawer);
        }
        ChordAction::ToggleWorkspaceOverview => {
            state.broadcast(&crate::ipc::Command::ToggleWorkspaceOverview);
        }
        ChordAction::Snap(snap) => {
            snap_focused(state, snap);
        }
        ChordAction::FocusNext => {
            state.focus_next();
        }
        ChordAction::CloseFocused => {
            state.close_focused();
        }
        ChordAction::MinimizeFocused => {
            minimize_focused(state);
        }
        ChordAction::Terminal => {
            crate::process::spawn_terminal();
        }
        ChordAction::Files => {
            crate::process::spawn_files();
        }
        ChordAction::Settings => {
            crate::process::spawn_settings();
        }
    }
    FilterResult::Intercept(())
}

/// A compositor action a keyboard chord maps to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ChordAction {
    Clipboard,
    Record,
    Region,
    Edge,
    Fullscreen,
    Lock,
    /// Toggle the shell drawer.
    ToggleDrawer,
    /// Toggle the fullscreen workspace overview.
    ToggleWorkspaceOverview,
    /// Snap the focused window.
    Snap(SnapState),
    /// Cycle keyboard focus.
    FocusNext,
    /// Ask the focused window to close.
    CloseFocused,
    /// Minimize the focused window.
    MinimizeFocused,
    /// Launch a terminal.
    Terminal,
    /// Launch `delima-files`.
    Files,
    /// Launch `delima-settings`.
    Settings,
}

fn chord_action(m: &smithay::input::keyboard::ModifiersState, sym: Keysym) -> Option<ChordAction> {
    use ChordAction::*;
    if m.alt && !m.logo && !m.ctrl && sym.raw() == keysyms::KEY_Tab {
        return Some(FocusNext);
    }
    let key = delima_ipc::prefs::chord(
        m.logo,
        m.ctrl,
        m.alt,
        m.shift,
        sym.name()?.trim_start_matches("XK_"),
    );
    Some(match delima_ipc::prefs::binding(&key)? {
        "terminal" => Terminal,
        "files" => Files,
        "settings" => Settings,
        "drawer" => ToggleDrawer,
        "overview" => ToggleWorkspaceOverview,
        "clipboard" => Clipboard,
        "lock" => Lock,
        "left" => Snap(SnapState::LeftHalf),
        "right" => Snap(SnapState::RightHalf),
        "maximize" => Snap(SnapState::Maximized),
        "restore" => Snap(SnapState::Floating),
        "minimize" => MinimizeFocused,
        "close" => CloseFocused,
        "fullscreen" => Fullscreen,
        "edge" => Edge,
        "region" => Region,
        "record" => Record,
        _ => return None,
    })
}

/// Whether the event is a Tab keysym, including the shifted spelling XKB
/// reports for `Shift+Tab`.
fn is_tab_key(sym: Keysym, raw_syms: &[Keysym]) -> bool {
    has_keysym(
        sym,
        raw_syms,
        &[keysyms::KEY_Tab, keysyms::KEY_ISO_Left_Tab],
    )
}

/// Whether any spelling of the event (modified or raw) matches `codes`.
fn has_keysym(sym: Keysym, raw_syms: &[Keysym], codes: &[u32]) -> bool {
    codes.contains(&sym.raw()) || raw_syms.iter().any(|raw| codes.contains(&raw.raw()))
}

/// Maps hardware function keysyms to shell `HardwareAction` names.
fn hardware_action_for(sym: Keysym, raw_syms: &[Keysym]) -> Option<&'static str> {
    let action_for = |code: u32| match code {
        keysyms::KEY_XF86AudioRaiseVolume => Some("volume-up"),
        keysyms::KEY_XF86AudioLowerVolume => Some("volume-down"),
        keysyms::KEY_XF86AudioMute => Some("volume-mute"),
        keysyms::KEY_XF86AudioMicMute => Some("mic-mute"),
        keysyms::KEY_XF86MonBrightnessUp => Some("brightness-up"),
        keysyms::KEY_XF86MonBrightnessDown => Some("brightness-down"),
        keysyms::KEY_XF86AudioPlay | keysyms::KEY_XF86AudioPause => Some("media-play-pause"),
        keysyms::KEY_XF86AudioNext => Some("media-next"),
        keysyms::KEY_XF86AudioPrev => Some("media-prev"),
        _ => None,
    };
    action_for(sym.raw()).or_else(|| raw_syms.iter().find_map(|raw| action_for(raw.raw())))
}

/// Minimizes the focused window through the shared minimize path.
fn minimize_focused(state: &mut State) {
    if let Some(id) = state.focused() {
        state.set_minimized(id, true);
        info!(id, "window minimized");
    }
}

/// Whether a key event is the compositor's exit chord.
///
/// Three spellings are accepted, because XKB may already have consumed the
/// modifiers before the filter sees the event:
///
/// - the stock `evdev` keymap turns `Ctrl+Alt+Backspace` into
///   `Terminate_Server` (`0xfed5`), which therefore exits on its own;
/// - a layout that leaves Backspace raw still reports it, so `Ctrl+Alt` plus
///   `KEY_BackSpace` is checked across the modified *and* the raw symbols;
/// - `Alt+Shift+Q` arrives as uppercase `Q` through `modified_sym()` on most
///   layouts while the raw symbol stays `q`, so both spellings are accepted.
fn is_exit_chord(
    modifiers: &smithay::input::keyboard::ModifiersState,
    keysym: &smithay::input::keyboard::KeysymHandle<'_>,
) -> bool {
    let sym = keysym.modified_sym();
    let raw_syms = keysym.raw_syms();
    let is = |wanted: &[u32]| {
        wanted.contains(&sym.raw()) || raw_syms.iter().any(|raw| wanted.contains(&raw.raw()))
    };

    // XKB consumed `Ctrl+Alt` and produced the terminate keysym itself.
    if is(&[keysyms::KEY_Terminate_Server]) {
        return true;
    }
    if modifiers.ctrl && modifiers.alt && is(&[keysyms::KEY_BackSpace]) {
        return true;
    }
    modifiers.alt && modifiers.shift && is(&[keysyms::KEY_q, keysyms::KEY_Q])
}

/// Applies a snap to the focused window.
fn snap_focused(state: &mut State, snap: SnapState) {
    if let Some(id) = state.focused() {
        state.snap_window(id, snap);
        info!(id, ?snap, "window snapped");
    }
}

/// Maps digit keysyms (`1..=9`) to workspace numbers.
///
/// Shifted digits arrive as punctuation (`!@#$%^&*(` on a US layout), so the
/// shifted spellings map to the same workspace.
fn workspace_for_keysym(sym: Keysym) -> Option<usize> {
    match sym.raw() {
        keysyms::KEY_1 | keysyms::KEY_exclam => Some(1),
        keysyms::KEY_2 | keysyms::KEY_at => Some(2),
        keysyms::KEY_3 | keysyms::KEY_numbersign => Some(3),
        keysyms::KEY_4 | keysyms::KEY_dollar => Some(4),
        keysyms::KEY_5 | keysyms::KEY_percent => Some(5),
        keysyms::KEY_6 | keysyms::KEY_asciicircum => Some(6),
        keysyms::KEY_7 | keysyms::KEY_ampersand => Some(7),
        keysyms::KEY_8 | keysyms::KEY_asterisk => Some(8),
        keysyms::KEY_9 | keysyms::KEY_parenleft => Some(9),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::backend::input::KeyState;
    use smithay::input::keyboard::ModifiersState;
    use smithay::input::pointer::{GrabStartData, PointerGrab, PointerInnerHandle};
    use smithay::output::{Mode, Output, PhysicalProperties, Subpixel};
    use smithay::reexports::wayland_server::Display;
    use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
    use smithay::utils::{Logical, Point, SERIAL_COUNTER};

    /// A pointer grab that simply holds the pointer away from the default
    /// path, so compositor gesture suppression can be tested without a window.
    struct TestGrab {
        start: GrabStartData<State>,
    }

    impl PointerGrab<State> for TestGrab {
        fn motion(
            &mut self,
            _data: &mut State,
            _handle: &mut PointerInnerHandle<'_, State>,
            _focus: Option<(WlSurface, Point<f64, Logical>)>,
            _event: &MotionEvent,
        ) {
        }

        fn relative_motion(
            &mut self,
            _data: &mut State,
            _handle: &mut PointerInnerHandle<'_, State>,
            _focus: Option<(WlSurface, Point<f64, Logical>)>,
            _event: &RelativeMotionEvent,
        ) {
        }

        fn button(
            &mut self,
            _data: &mut State,
            _handle: &mut PointerInnerHandle<'_, State>,
            _event: &ButtonEvent,
        ) {
        }

        fn axis(
            &mut self,
            _data: &mut State,
            _handle: &mut PointerInnerHandle<'_, State>,
            _details: AxisFrame,
        ) {
        }

        fn frame(&mut self, _data: &mut State, _handle: &mut PointerInnerHandle<'_, State>) {}

        fn gesture_swipe_begin(
            &mut self,
            _data: &mut State,
            _handle: &mut PointerInnerHandle<'_, State>,
            _event: &GestureSwipeBeginEvent,
        ) {
        }

        fn gesture_swipe_update(
            &mut self,
            _data: &mut State,
            _handle: &mut PointerInnerHandle<'_, State>,
            _event: &GestureSwipeUpdateEvent,
        ) {
        }

        fn gesture_swipe_end(
            &mut self,
            _data: &mut State,
            _handle: &mut PointerInnerHandle<'_, State>,
            _event: &GestureSwipeEndEvent,
        ) {
        }

        fn gesture_pinch_begin(
            &mut self,
            _data: &mut State,
            _handle: &mut PointerInnerHandle<'_, State>,
            _event: &GesturePinchBeginEvent,
        ) {
        }

        fn gesture_pinch_update(
            &mut self,
            _data: &mut State,
            _handle: &mut PointerInnerHandle<'_, State>,
            _event: &GesturePinchUpdateEvent,
        ) {
        }

        fn gesture_pinch_end(
            &mut self,
            _data: &mut State,
            _handle: &mut PointerInnerHandle<'_, State>,
            _event: &GesturePinchEndEvent,
        ) {
        }

        fn gesture_hold_begin(
            &mut self,
            _data: &mut State,
            _handle: &mut PointerInnerHandle<'_, State>,
            _event: &GestureHoldBeginEvent,
        ) {
        }

        fn gesture_hold_end(
            &mut self,
            _data: &mut State,
            _handle: &mut PointerInnerHandle<'_, State>,
            _event: &GestureHoldEndEvent,
        ) {
        }

        fn start_data(&self) -> &GrabStartData<State> {
            &self.start
        }

        fn unset(&mut self, _data: &mut State) {}
    }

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

    fn modifiers(alt: bool, logo: bool) -> ModifiersState {
        ModifiersState {
            alt,
            logo,
            ..ModifiersState::default()
        }
    }

    fn key_event(state: &mut State, keycode: u32, key_state: KeyState) {
        let Some(keyboard) = state.seat().get_keyboard() else {
            panic!("seat has no keyboard");
        };
        let _ = keyboard.input::<(), _>(
            state,
            keycode.into(),
            key_state,
            smithay::utils::SERIAL_COUNTER.next_serial(),
            0,
            |data, modifiers, keysym| shortcut(data, modifiers, keysym, key_state),
        );
    }

    #[test]
    fn alt_right_resize_edges_follow_the_pointer_quadrant() {
        let bounds = Rect::new(100, 100, 800, 600);
        let edges = |x: f64, y: f64| alt_resize_edges(Point::from((x, y)), bounds);
        assert_eq!(
            edges(200.0, 200.0),
            Edges {
                left: true,
                top: true,
                ..Edges::default()
            }
        );
        assert_eq!(
            edges(800.0, 200.0),
            Edges {
                right: true,
                top: true,
                ..Edges::default()
            }
        );
        assert_eq!(
            edges(200.0, 650.0),
            Edges {
                left: true,
                bottom: true,
                ..Edges::default()
            }
        );
        assert_eq!(
            edges(800.0, 650.0),
            Edges {
                right: true,
                bottom: true,
                ..Edges::default()
            }
        );
        // Deadzone around the horizontal center axis selects one edge.
        assert_eq!(
            edges(900.0, 400.0),
            Edges {
                right: true,
                ..Edges::default()
            }
        );
        assert_eq!(
            edges(500.0, 100.0),
            Edges {
                top: true,
                ..Edges::default()
            }
        );
        // Exact center falls back to the legacy bottom-right corner.
        assert_eq!(
            edges(500.0, 400.0),
            Edges {
                right: true,
                bottom: true,
                ..Edges::default()
            }
        );
    }

    #[test]
    fn client_alt_shortcuts_are_forwarded() {
        for key in [
            keysyms::KEY_Left,
            keysyms::KEY_Right,
            keysyms::KEY_Return,
            keysyms::KEY_v,
        ] {
            assert_eq!(
                chord_action(&modifiers(true, false), Keysym::new(key)),
                None
            );
        }
        assert_eq!(
            chord_action(&modifiers(false, true), Keysym::new(keysyms::KEY_Left)),
            Some(ChordAction::Snap(SnapState::LeftHalf))
        );
        assert_eq!(
            chord_action(&modifiers(true, false), Keysym::new(keysyms::KEY_F4)),
            Some(ChordAction::CloseFocused)
        );
    }

    #[test]
    fn launcher_chords_map_to_their_helpers() {
        let logo = modifiers(false, true);
        let alt = modifiers(true, false);
        assert_eq!(
            chord_action(&logo, Keysym::new(keysyms::KEY_Return)),
            Some(ChordAction::Terminal)
        );
        assert_eq!(
            chord_action(&logo, Keysym::new(keysyms::KEY_t)),
            Some(ChordAction::Terminal)
        );
        assert_eq!(
            chord_action(&logo, Keysym::new(keysyms::KEY_e)),
            Some(ChordAction::Files)
        );
        assert_eq!(
            chord_action(&logo, Keysym::new(keysyms::KEY_i)),
            Some(ChordAction::Settings)
        );
        assert_eq!(chord_action(&alt, Keysym::new(keysyms::KEY_e)), None);
        assert_eq!(chord_action(&alt, Keysym::new(keysyms::KEY_i)), None);
        assert_eq!(chord_action(&alt, Keysym::new(keysyms::KEY_t)), None);
    }

    #[test]
    fn alt_space_is_the_drawer_but_super_space_is_forwarded() {
        assert_eq!(
            chord_action(&modifiers(true, false), Keysym::new(keysyms::KEY_space)),
            Some(ChordAction::ToggleDrawer)
        );
        assert_eq!(
            chord_action(&modifiers(false, true), Keysym::new(keysyms::KEY_space)),
            None
        );
    }

    /// The old filter returned early for every Super chord, so these launchers
    /// never reached the process layer even though the mapping existed.
    #[test]
    fn super_launchers_reach_the_process_layer() {
        let (_display, mut state) = test_state();
        let _ = crate::process::take_test_launches();
        let super_l = 125 + 8;

        for (keycode, expected) in [
            (18 + 8, "delima-files"),    // E
            (23 + 8, "delima-settings"), // I
            (20 + 8, "terminal"),        // T
            (28 + 8, "terminal"),        // Return
        ] {
            key_event(&mut state, super_l, KeyState::Pressed);
            key_event(&mut state, keycode, KeyState::Pressed);
            key_event(&mut state, keycode, KeyState::Released);
            key_event(&mut state, super_l, KeyState::Released);
            assert_eq!(
                crate::process::take_test_launches(),
                vec![expected],
                "Super+{keycode} must launch {expected}"
            );
        }
    }

    #[test]
    fn super_tiling_chords_are_intercepted_and_snap_the_focused_window() {
        let (_display, mut state) = test_state();
        let super_l = 125 + 8;
        key_event(&mut state, super_l, KeyState::Pressed);
        key_event(&mut state, 105 + 8, KeyState::Pressed); // Left
        // With no focused window the action is still ours; the key must not
        // reach a client.
        key_event(&mut state, 105 + 8, KeyState::Released);
        key_event(&mut state, super_l, KeyState::Released);
        assert!(state.focused().is_none());
    }

    /// A Super tap release must be forwarded (pairing the forwarded press and
    /// clearing Logo), and every intercepted press must pair its release.
    #[test]
    fn super_tap_release_is_forwarded_and_chords_pair_their_release() {
        let (_display, mut state) = test_state();
        let (_server, mut shell) = connect_shell(&mut state);
        let _ = drain_shell(&mut shell);
        let super_l = 125 + 8;

        assert!(!key_event_intercepted(
            &mut state,
            super_l,
            KeyState::Pressed
        ));
        assert!(
            !key_event_intercepted(&mut state, super_l, KeyState::Released),
            "Super release pairs the press forwarded to the client"
        );
        assert_eq!(
            drain_shell(&mut shell),
            vec![crate::ipc::Command::ToggleDrawer]
        );

        // Super+Left: the chord key's press and release are both swallowed so
        // the client never sees a stray release.
        let left = 105 + 8;
        assert!(!key_event_intercepted(
            &mut state,
            super_l,
            KeyState::Pressed
        ));
        assert!(key_event_intercepted(&mut state, left, KeyState::Pressed));
        assert!(
            key_event_intercepted(&mut state, left, KeyState::Released),
            "suppressed chord press pairs its release"
        );
        assert!(!key_event_intercepted(
            &mut state,
            super_l,
            KeyState::Released
        ));

        // Escape closing the overview: press and release swallowed; the next
        // Escape passes through normally.
        state.broadcast(&crate::ipc::Command::OpenDrawer);
        let escape = 1 + 8;
        assert!(key_event_intercepted(&mut state, escape, KeyState::Pressed));
        assert!(
            key_event_intercepted(&mut state, escape, KeyState::Released),
            "the Escape closing the overview must not leak its release"
        );
        assert!(!state.drawer_open());
        assert!(!key_event_intercepted(
            &mut state,
            escape,
            KeyState::Pressed
        ));
        assert!(!key_event_intercepted(
            &mut state,
            escape,
            KeyState::Released
        ));
    }

    /// A Super tap still toggles the drawer, and a chord disarms it.
    #[test]
    fn super_tap_and_chord_disarm_still_work() {
        let (_display, mut state) = test_state();
        let super_l = 125 + 8;
        key_event(&mut state, super_l, KeyState::Pressed);
        key_event(&mut state, super_l, KeyState::Released);
        assert!(
            !state.take_super_tap(),
            "the tap was consumed by the drawer"
        );

        key_event(&mut state, super_l, KeyState::Pressed);
        key_event(&mut state, 18 + 8, KeyState::Pressed); // E disarms
        key_event(&mut state, super_l, KeyState::Released);
        assert!(!state.take_super_tap(), "a chord must not also toggle");
        let _ = crate::process::take_test_launches();
    }

    #[test]
    fn a_touch_in_the_bottom_edge_starts_a_gesture() {
        let mut swipe = BottomEdgeSwipe::new();
        // The last 24 px of a 1080 px desktop arm the gesture.
        assert!(swipe.begin(0, (400.0, 1080.0).into(), 1080.0));
        assert!(swipe.is_tracking());
        assert!(!swipe.begin(1, (400.0, 1000.0).into(), 1080.0));
    }

    #[test]
    fn a_touch_above_the_bottom_edge_belongs_to_the_client() {
        let mut swipe = BottomEdgeSwipe::new();
        // 25 px above the bottom: outside the band.
        assert!(!swipe.begin(0, (400.0, 1055.0).into(), 1080.0));
        assert!(!swipe.is_tracking());
        // A mid-screen touch is not even close.
        assert!(!swipe.begin(0, (400.0, 540.0).into(), 1080.0));
        // And the gesture never triggers from those touches.
        assert_eq!(
            swipe.motion(0, (400.0, 400.0).into()),
            SwipeOutcome::Ignored
        );
    }

    #[test]
    fn a_short_swipe_never_opens_the_drawer() {
        let mut swipe = BottomEdgeSwipe::new();
        assert!(swipe.begin(0, (400.0, 1070.0).into(), 1080.0));
        // 63 px up: one pixel short of the trigger.
        assert_eq!(
            swipe.motion(0, (400.0, 1007.0).into()),
            SwipeOutcome::Tracking
        );
        // Releasing there ends the gesture without a trigger.
        assert!(!swipe.end(0));
        assert!(!swipe.is_tracking());
        assert!(!swipe.is_consumed(0));
    }

    #[test]
    fn downward_and_horizontal_drags_never_trigger() {
        let mut swipe = BottomEdgeSwipe::new();
        assert!(swipe.begin(0, (400.0, 1070.0).into(), 1080.0));
        // Downward: 70 px below the start.
        assert_eq!(
            swipe.motion(0, (400.0, 1080.0).into()),
            SwipeOutcome::Tracking
        );
        // Purely horizontal travel does not count as upward progress either,
        // even with a large total displacement.
        assert_eq!(
            swipe.motion(0, (1400.0, 1070.0).into()),
            SwipeOutcome::Tracking
        );
        assert!(!swipe.is_consumed(0));

        // A fresh gesture that only moves sideways and down is the same.
        let mut sideways = BottomEdgeSwipe::new();
        assert!(sideways.begin(0, (400.0, 1070.0).into(), 1080.0));
        assert_eq!(
            sideways.motion(0, (900.0, 1075.0).into()),
            SwipeOutcome::Tracking
        );
        assert!(!sideways.is_consumed(0));
    }

    #[test]
    fn a_long_upward_swipe_triggers_and_claims_the_slot() {
        let mut swipe = BottomEdgeSwipe::new();
        assert!(swipe.begin(0, (400.0, 1070.0).into(), 1080.0));
        // Up in several steps, as a finger actually moves.
        assert_eq!(
            swipe.motion(0, (400.0, 1050.0).into()),
            SwipeOutcome::Tracking
        );
        assert_eq!(
            swipe.motion(0, (402.0, 1030.0).into()),
            SwipeOutcome::Tracking
        );
        assert_eq!(
            swipe.motion(0, (402.0, 1000.0).into()),
            SwipeOutcome::Triggered
        );
        // The sequence now belongs to the gesture: motion is swallowed and the
        // final up is swallowed with it.
        assert!(swipe.is_consumed(0));
        assert_eq!(
            swipe.motion(0, (402.0, 980.0).into()),
            SwipeOutcome::Ignored
        );
        assert!(swipe.end(0));
        assert!(!swipe.is_consumed(0));
    }

    #[test]
    fn only_one_touch_can_start_a_gesture() {
        let mut swipe = BottomEdgeSwipe::new();
        assert!(swipe.begin(0, (100.0, 1070.0).into(), 1080.0));
        // A second finger in the band is a normal client touch.
        assert!(!swipe.begin(1, (500.0, 1070.0).into(), 1080.0));
        // Motion on the other slot never triggers.
        assert_eq!(
            swipe.motion(1, (500.0, 900.0).into()),
            SwipeOutcome::Ignored
        );
        assert_eq!(
            swipe.motion(0, (100.0, 1000.0).into()),
            SwipeOutcome::Triggered
        );
    }

    #[test]
    fn a_cancel_drops_the_gesture() {
        let mut swipe = BottomEdgeSwipe::new();
        assert!(swipe.begin(0, (400.0, 1070.0).into(), 1080.0));
        swipe.cancel();
        assert!(!swipe.is_tracking());
        assert_eq!(
            swipe.motion(0, (400.0, 900.0).into()),
            SwipeOutcome::Ignored
        );
    }

    #[test]
    fn a_degenerate_desktop_never_arms_a_gesture() {
        let mut swipe = BottomEdgeSwipe::new();
        // No output geometry yet: there is no bottom edge to start from.
        assert!(!swipe.begin(0, (0.0, 0.0).into(), 0.0));
    }

    #[test]
    fn super_space_switches_layout_only_with_multiple_layouts() {
        let (_display, mut state) = test_state();
        let super_l = 125 + 8;
        let space = 57 + 8;
        let _ = crate::process::take_test_launches();

        // One layout: the chord must stay with the client, so the drawer is
        // untouched and no layout command is broadcast.
        assert_eq!(state.keyboard_layout_count(), 1);
        key_event(&mut state, super_l, KeyState::Pressed);
        key_event(&mut state, space, KeyState::Pressed);
        key_event(&mut state, space, KeyState::Released);
        key_event(&mut state, super_l, KeyState::Released);
        assert!(!state.take_super_tap(), "Super+Space is a chord, not a tap");

        // Two layouts: Super+Space cycles instead of reaching the client.
        let mut config = state.input_config().clone();
        config.layouts = "us,de".into();
        state.force_input_config(config);
        assert_eq!(state.keyboard_layout_count(), 2);
        let before = state.keyboard_layout_command().expect("a keyboard exists");
        let crate::ipc::Command::KeyboardLayout {
            active,
            count,
            code,
            ..
        } = before
        else {
            panic!("a layout command is expected");
        };
        assert_eq!(count, 2);
        assert_eq!(code, "us");

        key_event(&mut state, super_l, KeyState::Pressed);
        key_event(&mut state, space, KeyState::Pressed);
        key_event(&mut state, space, KeyState::Released);
        key_event(&mut state, super_l, KeyState::Released);
        let after = state.keyboard_layout_command().expect("a keyboard exists");
        let crate::ipc::Command::KeyboardLayout {
            active: next, code, ..
        } = after
        else {
            panic!("a layout command is expected");
        };
        assert_eq!(next, (active + 1) % count, "the layout cycles forward");
        assert_eq!(code, "de", "the reported code follows the keymap");
        let _ = crate::process::take_test_launches();
    }

    #[test]
    fn pointer_motion_still_updates_the_hover_state() {
        // A small guard that the shared pointer path used by the probe still
        // works after the shortcut table was widened.
        let (_display, mut state) = test_state();
        pointer_motion(&mut state, Point::<f64, Logical>::from((10.0, 10.0)));
        assert!(state.pointer_focus().is_none());
    }

    /// Escape closes the Super Overview even while an application still owns
    /// keyboard focus.
    #[test]
    fn escape_closes_the_open_overview_from_application_focus() {
        let (_display, mut state) = test_state();
        state.broadcast(&crate::ipc::Command::OpenDrawer);
        assert!(state.drawer_open(), "OpenDrawer opens the overview gate");
        // KEY_ESC = 1, evdev keycodes are offset by 8.
        key_event(&mut state, 1 + 8, KeyState::Pressed);
        assert!(
            !state.drawer_open(),
            "Escape must broadcast CloseDrawer and clear the overlay gate"
        );
    }

    fn connect_shell(state: &mut State) -> (crate::ipc::Server, crate::ipc::Connection) {
        let path = std::env::temp_dir().join(format!(
            "delima-input-ipc-{}-{}.sock",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        let server = crate::ipc::Server::bind(&path).expect("bind ipc test server");
        let connection = crate::ipc::Connection::connect(&path).expect("connect shell");
        let mut accepted = Vec::new();
        for _ in 0..100 {
            accepted = server.accept();
            if !accepted.is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(!accepted.is_empty(), "test shell connected");
        state.add_ipc_clients(accepted);
        (server, connection)
    }

    fn drain_shell(connection: &mut crate::ipc::Connection) -> Vec<crate::ipc::Command> {
        let mut commands = Vec::new();
        for _ in 0..100 {
            let batch = connection.poll();
            if !batch.is_empty() {
                commands.extend(batch);
                continue;
            }
            if !commands.is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        commands
    }

    fn key_event_intercepted(state: &mut State, keycode: u32, key_state: KeyState) -> bool {
        let Some(keyboard) = state.seat().get_keyboard() else {
            panic!("seat has no keyboard");
        };
        keyboard
            .input::<(), _>(
                state,
                keycode.into(),
                key_state,
                smithay::utils::SERIAL_COUNTER.next_serial(),
                0,
                |data, modifiers, keysym| shortcut(data, modifiers, keysym, key_state),
            )
            .is_some()
    }

    #[test]
    fn hardware_action_keysyms_map_to_shell_names() {
        for (keysym, expected) in [
            (keysyms::KEY_XF86AudioRaiseVolume, "volume-up"),
            (keysyms::KEY_XF86AudioLowerVolume, "volume-down"),
            (keysyms::KEY_XF86AudioMute, "volume-mute"),
            (keysyms::KEY_XF86AudioMicMute, "mic-mute"),
            (keysyms::KEY_XF86MonBrightnessUp, "brightness-up"),
            (keysyms::KEY_XF86MonBrightnessDown, "brightness-down"),
            (keysyms::KEY_XF86AudioPlay, "media-play-pause"),
            (keysyms::KEY_XF86AudioPause, "media-play-pause"),
            (keysyms::KEY_XF86AudioNext, "media-next"),
            (keysyms::KEY_XF86AudioPrev, "media-prev"),
        ] {
            assert_eq!(
                hardware_action_for(Keysym::new(keysym), &[]),
                Some(expected),
                "{keysym:?}"
            );
        }
        assert_eq!(
            hardware_action_for(Keysym::new(keysyms::KEY_F11), &[]),
            None
        );
    }

    #[test]
    fn hardware_keys_broadcast_and_plain_function_keys_pass_through() {
        let (_display, mut state) = test_state();
        let (_server, mut shell) = connect_shell(&mut state);
        let _ = drain_shell(&mut shell);

        // Plain F1..F12 must remain available to apps.
        for evdev in (59..=68).chain([87, 88]) {
            let keycode = evdev + 8;
            assert!(
                !key_event_intercepted(&mut state, keycode, KeyState::Pressed),
                "plain evdev {evdev} must pass through"
            );
            assert!(
                !key_event_intercepted(&mut state, keycode, KeyState::Released),
                "plain evdev {evdev} release must pass through"
            );
        }
        assert!(drain_shell(&mut shell).is_empty());

        // XF86 volume-up (evdev 115) broadcasts once on press, release swallowed.
        assert!(key_event_intercepted(
            &mut state,
            115 + 8,
            KeyState::Pressed
        ));
        assert!(key_event_intercepted(
            &mut state,
            115 + 8,
            KeyState::Released
        ));
        assert_eq!(
            drain_shell(&mut shell),
            vec![crate::ipc::Command::HardwareAction("volume-up".into())]
        );

        // Brightness up (evdev 225) and next-track (evdev 163).
        assert!(key_event_intercepted(
            &mut state,
            225 + 8,
            KeyState::Pressed
        ));
        assert!(key_event_intercepted(
            &mut state,
            225 + 8,
            KeyState::Released
        ));
        assert!(key_event_intercepted(
            &mut state,
            163 + 8,
            KeyState::Pressed
        ));
        assert!(key_event_intercepted(
            &mut state,
            163 + 8,
            KeyState::Released
        ));
        assert_eq!(
            drain_shell(&mut shell),
            vec![
                crate::ipc::Command::HardwareAction("brightness-up".into()),
                crate::ipc::Command::HardwareAction("media-next".into()),
            ]
        );

        // Print captures the output; Super+Print requests the region picker.
        let print = 210 + 8;
        assert!(key_event_intercepted(&mut state, print, KeyState::Pressed));
        assert!(key_event_intercepted(&mut state, print, KeyState::Released));
        assert_eq!(drain_shell(&mut shell), Vec::<crate::ipc::Command>::new());
        assert_eq!(state.take_screenshot_request(), Some(false));

        let super_l = 125 + 8;
        assert!(!key_event_intercepted(
            &mut state,
            super_l,
            KeyState::Pressed
        ));
        assert!(key_event_intercepted(&mut state, print, KeyState::Pressed));
        assert!(key_event_intercepted(&mut state, print, KeyState::Released));
        assert!(!key_event_intercepted(
            &mut state,
            super_l,
            KeyState::Released
        ));
        assert_eq!(drain_shell(&mut shell), Vec::<crate::ipc::Command>::new());
        assert_eq!(state.take_screenshot_request(), Some(true));
        assert_eq!(state.take_screenshot_request(), None);

        // Super+F11 is a compositor chord; plain F11 passed through above.
        let f11 = 87 + 8;
        assert!(!key_event_intercepted(
            &mut state,
            super_l,
            KeyState::Pressed
        ));
        assert!(key_event_intercepted(&mut state, f11, KeyState::Pressed));
        assert!(!key_event_intercepted(
            &mut state,
            super_l,
            KeyState::Released
        ));
    }

    #[test]
    fn super_shift_r_broadcasts_record_toggle_and_swallows_both_events() {
        let (_display, mut state) = test_state();
        let (_server, mut shell) = connect_shell(&mut state);
        let _ = drain_shell(&mut shell);

        let super_l = 125 + 8;
        let shift_l = 42 + 8;
        let r = 19 + 8;
        assert!(!key_event_intercepted(
            &mut state,
            super_l,
            KeyState::Pressed
        ));
        assert!(!key_event_intercepted(
            &mut state,
            shift_l,
            KeyState::Pressed
        ));
        assert!(key_event_intercepted(&mut state, r, KeyState::Pressed));
        assert!(key_event_intercepted(&mut state, r, KeyState::Released));
        assert!(!key_event_intercepted(
            &mut state,
            shift_l,
            KeyState::Released
        ));
        assert!(!key_event_intercepted(
            &mut state,
            super_l,
            KeyState::Released
        ));
        assert_eq!(
            drain_shell(&mut shell),
            vec![crate::ipc::Command::HardwareAction("record-toggle".into())]
        );
    }

    #[test]
    fn three_finger_recognizer_ignores_wrong_finger_counts_and_diagonals() {
        let mut swipe = ThreeFingerSwipe::new();
        for fingers in [2, 4] {
            swipe.begin(fingers, true);
            assert_eq!(
                swipe.update(Point::from((-500.0, 0.0)), true),
                ThreeFingerSwipeOutcome::Ignored
            );
            assert!(!swipe.is_claimed());
            assert!(!swipe.is_tracking());
            assert!(!swipe.end());
        }
        swipe.begin(3, true);
        assert!(swipe.is_tracking());
        // Diagonal travel below the trigger stays tracked and unclaimed.
        assert_eq!(
            swipe.update(Point::from((80.0, 80.0)), true),
            ThreeFingerSwipeOutcome::Tracking
        );
        assert_eq!(
            swipe.update(Point::from((0.0, 20.0)), true),
            ThreeFingerSwipeOutcome::Tracking
        );
        assert!(swipe.is_tracking());
        assert!(!swipe.is_claimed());
        assert!(!swipe.end());
    }

    #[test]
    fn three_finger_horizontal_swipe_steps_workspace_once_and_resets() {
        let (_display, mut state) = test_state();
        assert_eq!(state.active_workspace(), 1);

        gesture_swipe_begin(&mut state, 3, 0);
        // Below the trigger: no navigation yet.
        gesture_swipe_update(&mut state, Point::from((-60.0, 4.0)), 10);
        assert_eq!(state.active_workspace(), 1);
        // Crossing the trigger left moves to the next workspace once.
        gesture_swipe_update(&mut state, Point::from((-70.0, 0.0)), 20);
        assert_eq!(state.active_workspace(), 2);
        assert!(state.three_finger_swipe().is_claimed());
        // Further travel in the same gesture must not step again.
        gesture_swipe_update(&mut state, Point::from((-200.0, 0.0)), 30);
        assert_eq!(state.active_workspace(), 2);

        // Ending the gesture resets the recognizer for the next one.
        gesture_swipe_end(&mut state, false, 40);
        assert!(!state.three_finger_swipe().is_claimed());
        gesture_swipe_begin(&mut state, 3, 50);
        gesture_swipe_update(&mut state, Point::from((150.0, 0.0)), 60);
        assert_eq!(state.active_workspace(), 1, "swipe right steps back");
        gesture_swipe_end(&mut state, false, 70);

        // Cancelling after a claim also resets so a later gesture works.
        gesture_swipe_begin(&mut state, 3, 80);
        gesture_swipe_update(&mut state, Point::from((-150.0, 0.0)), 90);
        assert_eq!(state.active_workspace(), 2);
        state.three_finger_swipe_mut().cancel();
        assert!(!state.three_finger_swipe().is_claimed());
        gesture_swipe_begin(&mut state, 3, 100);
        gesture_swipe_update(&mut state, Point::from((-150.0, 0.0)), 110);
        assert_eq!(state.active_workspace(), 3);
        gesture_swipe_end(&mut state, true, 120);
        assert!(!state.three_finger_swipe().is_claimed());
    }

    #[test]
    fn three_finger_vertical_swipe_up_toggles_workspace_overview() {
        let (_display, mut state) = test_state();
        let (_server, mut shell) = connect_shell(&mut state);
        let _ = drain_shell(&mut shell);

        gesture_swipe_begin(&mut state, 3, 0);
        gesture_swipe_update(&mut state, Point::from((0.0, -80.0)), 10);
        assert!(drain_shell(&mut shell).is_empty());
        gesture_swipe_update(&mut state, Point::from((0.0, -60.0)), 20);
        assert_eq!(
            drain_shell(&mut shell),
            vec![crate::ipc::Command::ToggleWorkspaceOverview]
        );
        assert!(state.three_finger_swipe().is_claimed());
        // A single gesture triggers at most once.
        gesture_swipe_update(&mut state, Point::from((0.0, -100.0)), 30);
        assert!(drain_shell(&mut shell).is_empty());
        gesture_swipe_end(&mut state, false, 40);

        // Swipe down closes the open overview.
        state.broadcast(&crate::ipc::Command::OpenDrawer);
        let _ = drain_shell(&mut shell);
        assert!(state.drawer_open());
        gesture_swipe_begin(&mut state, 3, 50);
        gesture_swipe_update(&mut state, Point::from((0.0, 150.0)), 60);
        assert_eq!(
            drain_shell(&mut shell),
            vec![crate::ipc::Command::CloseWorkspaceOverview]
        );
        assert!(!state.drawer_open());
        gesture_swipe_end(&mut state, false, 70);

        // Nothing open: swipe down broadcasts nothing.
        gesture_swipe_begin(&mut state, 3, 80);
        gesture_swipe_update(&mut state, Point::from((0.0, 150.0)), 90);
        assert!(drain_shell(&mut shell).is_empty());
        gesture_swipe_end(&mut state, false, 100);
    }

    #[test]
    fn session_lock_and_active_grab_suppress_three_finger_swipes() {
        let (_display, mut state) = test_state();
        let (_server, mut shell) = connect_shell(&mut state);
        let _ = drain_shell(&mut shell);

        state.request_internal_lock();
        assert!(state.session_lock_active());
        gesture_swipe_begin(&mut state, 3, 0);
        gesture_swipe_update(&mut state, Point::from((-200.0, 0.0)), 10);
        gesture_swipe_update(&mut state, Point::from((0.0, -200.0)), 20);
        gesture_swipe_end(&mut state, false, 30);
        assert_eq!(state.active_workspace(), 1);
        assert!(drain_shell(&mut shell).is_empty());
        assert!(!state.three_finger_swipe().is_claimed());

        let (_display, mut state) = test_state();
        let (_server, mut shell) = connect_shell(&mut state);
        let _ = drain_shell(&mut shell);
        let pointer = state.seat().get_pointer().expect("seat has pointer");
        pointer.set_grab(
            &mut state,
            TestGrab {
                start: GrabStartData {
                    focus: None,
                    button: BTN_LEFT,
                    location: Point::from((0.0, 0.0)),
                },
            },
            SERIAL_COUNTER.next_serial(),
            PointerFocusMode::Clear,
        );
        assert!(state.grab_active());
        gesture_swipe_begin(&mut state, 3, 0);
        gesture_swipe_update(&mut state, Point::from((-200.0, 0.0)), 10);
        gesture_swipe_update(&mut state, Point::from((0.0, -200.0)), 20);
        gesture_swipe_end(&mut state, false, 30);
        assert_eq!(state.active_workspace(), 1);
        assert!(drain_shell(&mut shell).is_empty());
        assert!(!state.three_finger_swipe().is_claimed());
    }
}
