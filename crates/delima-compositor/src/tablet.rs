//! Pure pen-tablet state: axis normalization and the tool proximity/tip
//! lifecycle.
//!
//! Nothing here touches Wayland or libinput. The `zwp_tablet_v2` protocol has
//! strict ordering rules — `proximity_in` before any axis event, `tip_up`
//! before `proximity_out`, no duplicate `proximity_in` for the same tool — and
//! getting them wrong makes a client drop the whole tool stream. Encoding those
//! rules as a pure state machine is what makes them testable without hardware;
//! [`crate::kms_input`] only maps the resulting events onto
//! [`TabletToolHandle`](smithay::wayland::tablet_manager::TabletToolHandle)
//! calls.

/// Largest tilt angle a tool can report, in degrees off the tablet's z axis.
pub const MAX_TILT_DEGREES: f64 = 90.0;

/// Clamps a normalized axis (pressure, distance, slider) into `0.0..=1.0`.
#[must_use]
pub fn normalize_axis(value: f64) -> f64 {
    if value.is_finite() {
        value.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// Clamps a tilt pair into `-90..=90` degrees.
#[must_use]
pub fn normalize_tilt(tilt: (f64, f64)) -> (f64, f64) {
    let axis = |value: f64| {
        if value.is_finite() {
            value.clamp(-MAX_TILT_DEGREES, MAX_TILT_DEGREES)
        } else {
            0.0
        }
    };
    (axis(tilt.0), axis(tilt.1))
}

/// One protocol event the lifecycle decided to send.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ToolEvent {
    /// The tool entered proximity of `surface`.
    ProximityIn,
    /// The tool left proximity.
    ProximityOut,
    /// The tip touched the tablet.
    TipDown,
    /// The tip left the tablet.
    TipUp,
}

/// At most two events, without an allocation.
///
/// Every transition emits at most `TipUp` + `ProximityOut`, so a fixed array is
/// enough and a per-event `Vec` would allocate on every stylus move.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ToolEvents {
    events: [Option<ToolEvent>; 2],
    len: usize,
}

impl ToolEvents {
    /// No events.
    #[must_use]
    pub fn empty() -> Self {
        Self::default()
    }

    fn push(&mut self, event: ToolEvent) {
        if let Some(slot) = self.events.get_mut(self.len) {
            *slot = Some(event);
            self.len += 1;
        }
    }

    /// Whether nothing happened.
    #[cfg(test)]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl IntoIterator for ToolEvents {
    type Item = ToolEvent;
    type IntoIter = std::iter::Flatten<std::array::IntoIter<Option<ToolEvent>, 2>>;

    fn into_iter(self) -> Self::IntoIter {
        self.events.into_iter().flatten()
    }
}

/// The tool currently in proximity, and whether its tip is down.
///
/// `tool` is the hardware serial of the tool: a pen and its eraser are separate
/// tools with separate serials, and libinput reports them that way.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ToolLifecycle {
    tool: Option<u64>,
    tip_down: bool,
}

impl ToolLifecycle {
    /// The tool in proximity, if any.
    #[cfg(test)]
    #[must_use]
    pub fn tool(&self) -> Option<u64> {
        self.tool
    }

    /// Whether the tip is currently in contact.
    #[must_use]
    pub fn tip_down(&self) -> bool {
        self.tip_down
    }

    /// Whether axis events should reach a client at all.
    #[cfg(test)]
    #[must_use]
    pub fn in_proximity(&self) -> bool {
        self.tool.is_some()
    }

    /// Records a proximity-in for `tool`.
    ///
    /// Re-entering with the tool that is already in proximity is a no-op: the
    /// protocol forbids a second `proximity_in` without an intervening
    /// `proximity_out`, and libinput emits repeated in-proximity reports on some
    /// hardware. A *different* tool first leaves proximity, because only one
    /// tool can be in proximity on a tablet at a time.
    pub fn proximity_in(&mut self, tool: u64) -> ToolEvents {
        if self.tool == Some(tool) {
            return ToolEvents::empty();
        }
        let mut events = self.proximity_out();
        self.tool = Some(tool);
        events.push(ToolEvent::ProximityIn);
        events
    }

    /// Records a proximity-out.
    ///
    /// A tool that leaves proximity while its tip is down sends `tip_up` first,
    /// which is the only order clients accept.
    pub fn proximity_out(&mut self) -> ToolEvents {
        let mut events = ToolEvents::empty();
        if self.tool.is_none() {
            return events;
        }
        if self.tip_down {
            self.tip_down = false;
            events.push(ToolEvent::TipUp);
        }
        self.tool = None;
        events.push(ToolEvent::ProximityOut);
        events
    }

    /// Records a tip transition; a repeated report of the same state is a no-op.
    ///
    /// A tip event with no tool in proximity is dropped: the protocol has no
    /// way to express it.
    pub fn tip(&mut self, down: bool) -> ToolEvents {
        let mut events = ToolEvents::empty();
        if self.tool.is_none() || self.tip_down == down {
            return events;
        }
        self.tip_down = down;
        events.push(if down {
            ToolEvent::TipDown
        } else {
            ToolEvent::TipUp
        });
        events
    }

    /// Whether an axis (pressure, tilt, motion) event is deliverable now.
    #[must_use]
    pub fn accepts_axes(&self) -> bool {
        self.tool.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pressure_and_distance_are_normalized() {
        assert_eq!(normalize_axis(0.0), 0.0);
        assert_eq!(normalize_axis(1.0), 1.0);
        assert_eq!(normalize_axis(0.42), 0.42);
        // libinput can report a hair over 1.0 on a badly calibrated pen.
        assert_eq!(normalize_axis(1.0001), 1.0);
        assert_eq!(normalize_axis(-3.0), 0.0);
        assert_eq!(normalize_axis(f64::NAN), 0.0);
        assert_eq!(normalize_axis(f64::INFINITY), 0.0);
    }

    #[test]
    fn tilt_is_clamped_to_ninety_degrees() {
        assert_eq!(normalize_tilt((0.0, 0.0)), (0.0, 0.0));
        assert_eq!(normalize_tilt((-45.0, 30.0)), (-45.0, 30.0));
        assert_eq!(normalize_tilt((-120.0, 120.0)), (-90.0, 90.0));
        assert_eq!(normalize_tilt((f64::NAN, 12.0)), (0.0, 12.0));
    }

    #[test]
    fn entering_proximity_reports_once() {
        let mut lifecycle = ToolLifecycle::default();
        assert!(!lifecycle.in_proximity());
        let events: Vec<ToolEvent> = lifecycle.proximity_in(7).into_iter().collect();
        assert_eq!(events, vec![ToolEvent::ProximityIn]);
        assert!(lifecycle.in_proximity());
        assert_eq!(lifecycle.tool(), Some(7));
        // Repeated reports from the same tool must not re-send proximity_in.
        assert!(lifecycle.proximity_in(7).is_empty());
        assert_eq!(lifecycle.tool(), Some(7));
    }

    #[test]
    fn a_different_tool_leaves_proximity_first() {
        let mut lifecycle = ToolLifecycle::default();
        lifecycle.proximity_in(1);
        // The eraser end of the pen has its own serial.
        let events: Vec<ToolEvent> = lifecycle.proximity_in(2).into_iter().collect();
        assert_eq!(
            events,
            vec![ToolEvent::ProximityOut, ToolEvent::ProximityIn]
        );
        assert_eq!(lifecycle.tool(), Some(2));
    }

    #[test]
    fn leaving_proximity_while_the_tip_is_down_lifts_it_first() {
        let mut lifecycle = ToolLifecycle::default();
        lifecycle.proximity_in(3);
        assert_eq!(
            lifecycle.tip(true).into_iter().collect::<Vec<_>>(),
            vec![ToolEvent::TipDown]
        );
        assert!(lifecycle.tip_down());
        let events: Vec<ToolEvent> = lifecycle.proximity_out().into_iter().collect();
        assert_eq!(events, vec![ToolEvent::TipUp, ToolEvent::ProximityOut]);
        assert!(!lifecycle.tip_down());
        assert!(!lifecycle.in_proximity());
        // A second leave is a no-op, not a stray proximity_out.
        assert!(lifecycle.proximity_out().is_empty());
    }

    #[test]
    fn tip_transitions_are_edge_triggered_and_need_proximity() {
        let mut lifecycle = ToolLifecycle::default();
        // No tool in proximity: a tip report cannot be expressed.
        assert!(lifecycle.tip(true).is_empty());
        assert!(!lifecycle.tip_down());
        assert!(!lifecycle.accepts_axes());

        lifecycle.proximity_in(9);
        assert!(lifecycle.accepts_axes());
        assert_eq!(
            lifecycle.tip(true).into_iter().collect::<Vec<_>>(),
            vec![ToolEvent::TipDown]
        );
        // Repeating the same state must not send a second down.
        assert!(lifecycle.tip(true).is_empty());
        assert_eq!(
            lifecycle.tip(false).into_iter().collect::<Vec<_>>(),
            vec![ToolEvent::TipUp]
        );
        assert!(lifecycle.tip(false).is_empty());
    }

    /// The lazy-entry contract the libinput path depends on.
    ///
    /// libinput sends one `proximity_in` per entry into range and the protocol
    /// cannot express it without a surface, so a tool that came into range over
    /// empty desktop must still be able to enter later, on the first report that
    /// lands on a window. Nothing may have been recorded in the meantime.
    #[test]
    fn a_tool_that_never_delivered_proximity_can_still_enter() {
        let mut lifecycle = ToolLifecycle::default();
        // The compositor drops a proximity-in with no surface under the tool,
        // so the machine is never told about it.
        assert!(!lifecycle.accepts_axes());
        assert!(lifecycle.tip(true).is_empty(), "no tip without proximity");
        // Once a surface appears the first report enters normally.
        assert_eq!(
            lifecycle.proximity_in(11).into_iter().collect::<Vec<_>>(),
            vec![ToolEvent::ProximityIn]
        );
        assert!(lifecycle.accepts_axes());
        assert_eq!(
            lifecycle.tip(true).into_iter().collect::<Vec<_>>(),
            vec![ToolEvent::TipDown]
        );
        // And the tool's real lifecycle still completes in order.
        let mut sequence = lifecycle.tip(false).into_iter().collect::<Vec<_>>();
        sequence.extend(lifecycle.proximity_out());
        assert_eq!(sequence, vec![ToolEvent::TipUp, ToolEvent::ProximityOut]);
    }

    /// A tool leaving range without ever having entered is a no-op, not a stray
    /// `proximity_out` for a client that never saw the tool.
    #[test]
    fn leaving_without_having_entered_emits_nothing() {
        let mut lifecycle = ToolLifecycle::default();
        assert!(lifecycle.proximity_out().is_empty());
        assert!(!lifecycle.accepts_axes());
    }

    #[test]
    fn a_full_stroke_emits_a_valid_protocol_sequence() {
        let mut lifecycle = ToolLifecycle::default();
        let mut sequence = Vec::new();
        sequence.extend(lifecycle.proximity_in(42));
        sequence.extend(lifecycle.tip(true));
        // Axis events arrive between the tip events; they emit nothing here.
        assert!(lifecycle.accepts_axes());
        sequence.extend(lifecycle.tip(false));
        sequence.extend(lifecycle.proximity_out());
        assert_eq!(
            sequence,
            vec![
                ToolEvent::ProximityIn,
                ToolEvent::TipDown,
                ToolEvent::TipUp,
                ToolEvent::ProximityOut,
            ]
        );
        assert_eq!(lifecycle, ToolLifecycle::default());
    }
}
