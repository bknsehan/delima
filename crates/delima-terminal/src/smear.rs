//! Zed-style cursor smear: a short, tapered comet that connects the previous
//! and current cursor cells.
//!
//! All geometry is pure so it can be tested without a display. The animation
//! is driven by GTK's frame clock and reports [`ControlFlow::Break`] as soon as
//! the trail reaches the destination, which keeps an idle terminal completely
//! tick-free.
//!
//! The leading edge reaches the new caret quickly with an ease-out curve while
//! the rear edge waits briefly and then retracts into it. Long jumps get a
//! longer (still short) lifetime than small ones.

use std::time::Duration;

/// Fraction of the lifetime spent moving the leading edge to its target.
const FRONT_PHASE: f64 = 0.65;
/// Fraction of the lifetime the rear edge stays at its origin before retracting.
const REAR_DELAY: f64 = 0.12;
/// Jump distance, in cells, at which the smear reaches its maximum lifetime.
const LONG_JUMP_CELLS: f64 = 10.0;

/// A rectangle in pane-local logical pixels.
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
    /// Builds a rectangle, clamping negative sizes to zero.
    #[must_use]
    pub fn new(x: f64, y: f64, width: f64, height: f64) -> Self {
        Self {
            x,
            y,
            width: width.max(0.0),
            height: height.max(0.0),
        }
    }

    /// Center point.
    #[must_use]
    pub fn center(self) -> (f64, f64) {
        (self.x + self.width / 2.0, self.y + self.height / 2.0)
    }

    /// Whether the rectangle has a visible area.
    #[must_use]
    pub fn is_visible(self) -> bool {
        self.width > 0.5 && self.height > 0.5
    }
}

/// A critically damped spring from `0.0` to `1.0`.
///
/// Kept as a small reusable primitive; the smear itself uses a bounded
/// frame-clock timeline so its lifetime is deterministic.
#[derive(Clone, Copy, Debug)]
pub struct Spring {
    value: f64,
    velocity: f64,
    target: f64,
    stiffness: f64,
}

impl Spring {
    /// Creates a settled spring.
    #[must_use]
    pub fn new(target: f64) -> Self {
        Self {
            value: target,
            velocity: 0.0,
            target,
            stiffness: 560.0,
        }
    }

    /// Current value.
    #[must_use]
    pub fn value(&self) -> f64 {
        self.value
    }

    /// Retargets the spring; an already moving spring keeps its velocity.
    pub fn retarget(&mut self, target: f64) {
        self.target = target;
    }

    /// Advances by `dt` seconds.
    ///
    /// Semi-implicit Euler with a critically damped damping coefficient; it
    /// cannot overshoot, so the smear never flashes past the new cursor.
    pub fn step(&mut self, dt: f64) {
        let dt = dt.clamp(0.0, 0.05);
        if dt == 0.0 {
            return;
        }
        let damping = 2.0 * self.stiffness.sqrt();
        let acceleration = self.stiffness * (self.target - self.value) - damping * self.velocity;
        self.velocity += acceleration * dt;
        self.value += self.velocity * dt;
        if (self.value - self.target).abs() < 0.001 && self.velocity.abs() < 0.01 {
            self.value = self.target;
            self.velocity = 0.0;
        }
    }

    /// Whether the spring has come to rest.
    #[must_use]
    pub fn is_settled(&self) -> bool {
        (self.value - self.target).abs() < 0.001 && self.velocity.abs() < 0.01
    }

    /// Snaps to the target and stops.
    pub fn settle(&mut self) {
        self.value = self.target;
        self.velocity = 0.0;
    }
}

/// Animation state for one cursor jump.
#[derive(Clone, Copy, Debug)]
pub struct Smear {
    from: Rect,
    to: Rect,
    elapsed: f64,
    duration: f64,
}

impl Smear {
    /// Longest animation lifetime, a guard against a stuck frame clock.
    pub const MAX_DURATION: Duration = Duration::from_millis(200);
    /// Shortest animation lifetime for a small explicit move.
    pub const MIN_DURATION: Duration = Duration::from_millis(90);

    /// Starts a smear from `from` toward `to`.
    #[must_use]
    pub fn new(from: Rect, to: Rect) -> Self {
        let duration = Self::duration_for(from, to).as_secs_f64();
        Self {
            from,
            to,
            elapsed: 0.0,
            duration,
        }
    }

    /// Starts a smear whose geometry runs from the current visual caret
    /// (`from`) to `to`, while its lifetime reflects the full jump from the
    /// input origin.
    ///
    /// Incremental PTY cursor updates retarget the trail from the visual head,
    /// but the jump is still measured from where navigation input began so a
    /// multi-step click or held arrow burst keeps its full strength instead of
    /// collapsing to a one-cell smear.
    #[must_use]
    pub fn with_input_origin(from: Rect, to: Rect, origin: Rect) -> Self {
        let duration = Self::duration_for(origin, to).as_secs_f64();
        Self {
            from,
            to,
            elapsed: 0.0,
            duration,
        }
    }

    /// Lifetime chosen for a jump between two cursor rectangles.
    ///
    /// Long jumps use 180–220 ms; shorter jumps scale down toward
    /// [`Self::MIN_DURATION`].
    #[must_use]
    pub fn duration_for(from: Rect, to: Rect) -> Duration {
        let (from_x, from_y) = from.center();
        let (to_x, to_y) = to.center();
        let cell_width = ((from.width + to.width) * 0.5).max(1.0);
        let cell_height = ((from.height + to.height) * 0.5).max(1.0);
        let cells = ((to_x - from_x) / cell_width).hypot((to_y - from_y) / cell_height);
        let span = ((cells - 1.0) / (LONG_JUMP_CELLS - 1.0)).clamp(0.0, 1.0);
        let min = Self::MIN_DURATION.as_secs_f64();
        let max = Self::MAX_DURATION.as_secs_f64();
        Duration::from_secs_f64(min + (max - min) * span)
    }

    /// Animation lifetime for this jump.
    #[must_use]
    pub fn duration(&self) -> Duration {
        Duration::from_secs_f64(self.duration)
    }

    /// Advances the animation; returns `true` while it still needs frames.
    pub fn advance(&mut self, dt: f64) -> bool {
        if dt.is_finite() && dt > 0.0 {
            self.elapsed = (self.elapsed + dt).min(self.duration);
        }
        if self.elapsed >= self.duration {
            self.elapsed = self.duration;
            return false;
        }
        true
    }

    /// Normalized lifetime in `0.0..=1.0`.
    #[must_use]
    pub fn progress(&self) -> f64 {
        if self.duration <= 0.0 {
            1.0
        } else {
            (self.elapsed / self.duration).clamp(0.0, 1.0)
        }
    }

    /// Ease-out progress of the leading edge in `0.0..=1.0`.
    #[must_use]
    pub fn front_progress(&self) -> f64 {
        ease_out_cubic((self.progress() / FRONT_PHASE).clamp(0.0, 1.0))
    }

    /// Delayed retraction progress of the rear edge in `0.0..=1.0`.
    #[must_use]
    pub fn rear_progress(&self) -> f64 {
        let t = self.progress();
        if t <= REAR_DELAY {
            0.0
        } else {
            ease_in_out_cubic((t - REAR_DELAY) / (1.0 - REAR_DELAY))
        }
    }

    /// The tapered quad connecting the old and new cursor bounds.
    #[must_use]
    pub fn polygon(&self) -> [Point; 4] {
        quad_between(self.from, self.to, self.front_progress(), self.rear_progress())
    }

    /// Current visual position of the leading edge, as a cursor-sized rect.
    ///
    /// A repeated jump retargets from this rect instead of snapping back to
    /// the previous cell.
    #[must_use]
    pub fn visual_head(&self) -> Rect {
        rect_at(self.from, self.to, self.front_progress())
    }
}

/// Whether a cursor move should animate: only same-row horizontal moves smear.
///
/// Retained for callers that partition coordinate systems; the smear itself
/// now supports horizontal, vertical, and diagonal jumps.
#[must_use]
pub fn same_visual_row(from: Rect, to: Rect) -> bool {
    (from.y - to.y).abs() < from.height * 0.5
}

/// Whether an explicit cursor move is large enough to animate.
///
/// A deliberate one-cell arrow tap must smear too, so the threshold sits well
/// below one cell while still ignoring sub-cell cursor-shape jitter.
#[must_use]
pub fn should_animate(from: Rect, to: Rect) -> bool {
    let (from_x, from_y) = from.center();
    let (to_x, to_y) = to.center();
    let cell_width = ((from.width + to.width) * 0.5).max(1.0);
    let cell_height = ((from.height + to.height) * 0.5).max(1.0);
    let dx = (to_x - from_x) / cell_width;
    let dy = (to_y - from_y) / cell_height;
    dx.hypot(dy) > 0.5
}

/// A point in pane-local logical pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Point {
    /// X coordinate.
    pub x: f64,
    /// Y coordinate.
    pub y: f64,
}

impl Point {
    /// Builds a point.
    #[must_use]
    pub const fn new(x: f64, y: f64) -> Self {
        Self { x, y }
    }
}

/// Geometry for the smear quad at `t`.
///
/// The head follows the new cursor bounds exactly at `t = 1.0`; the tail is a
/// narrower copy of the old cursor, so the shape reads as a comet rather than a
/// solid block. Movement is projected onto the perpendicular so horizontal,
/// vertical, and diagonal jumps all taper.
#[must_use]
pub fn smear_polygon(from: Rect, to: Rect, t: f64) -> [Point; 4] {
    let t = t.clamp(0.0, 1.0);
    quad_between(from, to, t, t)
}

/// Builds a tapered quad from `tail_t` to `head_t` along the jump axis.
fn quad_between(from: Rect, to: Rect, head_t: f64, tail_t: f64) -> [Point; 4] {
    let head_t = head_t.clamp(0.0, 1.0);
    let tail_t = tail_t.clamp(0.0, 1.0);
    let (from_x, from_y) = from.center();
    let (to_x, to_y) = to.center();
    let head_x = from_x + (to_x - from_x) * head_t;
    let head_y = from_y + (to_y - from_y) * head_t;
    let tail_x = from_x + (to_x - from_x) * tail_t;
    let tail_y = from_y + (to_y - from_y) * tail_t;

    let dx = to_x - from_x;
    let dy = to_y - from_y;
    let length = dx.hypot(dy);
    let (perp_x, perp_y) = if length > 0.5 {
        (-dy / length, dx / length)
    } else {
        (1.0, 0.0)
    };

    let head_half = (perp_x.abs() * to.width * 0.5 + perp_y.abs() * to.height * 0.5).max(1.0);
    let tail_half = head_half * (0.28 + 0.42 * tail_t);

    [
        Point::new(tail_x - perp_x * tail_half, tail_y - perp_y * tail_half),
        Point::new(tail_x + perp_x * tail_half, tail_y + perp_y * tail_half),
        Point::new(head_x + perp_x * head_half, head_y + perp_y * head_half),
        Point::new(head_x - perp_x * head_half, head_y - perp_y * head_half),
    ]
}

fn rect_at(from: Rect, to: Rect, t: f64) -> Rect {
    let (from_x, from_y) = from.center();
    let (to_x, to_y) = to.center();
    let cx = from_x + (to_x - from_x) * t;
    let cy = from_y + (to_y - from_y) * t;
    Rect::new(
        cx - to.width * 0.5,
        cy - to.height * 0.5,
        to.width,
        to.height,
    )
}

fn ease_out_cubic(t: f64) -> f64 {
    let t = t.clamp(0.0, 1.0);
    1.0 - (1.0 - t).powi(3)
}

fn ease_in_out_cubic(t: f64) -> f64 {
    let t = t.clamp(0.0, 1.0);
    if t < 0.5 {
        4.0 * t * t * t
    } else {
        1.0 - (-2.0 * t + 2.0).powi(3) / 2.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quad_head_center(quad: [Point; 4]) -> (f64, f64) {
        (
            (quad[2].x + quad[3].x) / 2.0,
            (quad[2].y + quad[3].y) / 2.0,
        )
    }

    fn quad_tail_center(quad: [Point; 4]) -> (f64, f64) {
        (
            (quad[0].x + quad[1].x) / 2.0,
            (quad[0].y + quad[1].y) / 2.0,
        )
    }

    #[test]
    fn spring_settles_cleanly_without_overshoot() {
        let mut spring = Spring::new(0.0);
        spring.retarget(1.0);
        let mut previous = 0.0;
        let mut frames = 0;
        while !spring.is_settled() {
            spring.step(1.0 / 60.0);
            assert!(spring.value() >= previous - 1e-9, "spring overshot");
            assert!(spring.value() <= 1.0 + 1e-9, "spring passed its target");
            previous = spring.value();
            frames += 1;
            assert!(frames < 240, "spring never settled");
        }
        assert!((spring.value() - 1.0).abs() < 1e-9);
    }

    #[test]
    fn smear_animation_reaches_rest_and_stops_asking_for_frames() {
        let from = Rect::new(10.0, 20.0, 8.0, 16.0);
        let to = Rect::new(90.0, 20.0, 8.0, 16.0);
        let mut smear = Smear::new(from, to);
        let mut frames = 0;
        while smear.advance(1.0 / 60.0) {
            frames += 1;
            assert!(frames < 60, "smear never settled");
        }
        assert!((smear.progress() - 1.0).abs() < 1e-6);
        assert!(frames > 0, "animation must produce moving frames");
    }

    #[test]
    fn first_real_frame_has_visible_intermediate_geometry() {
        let from = Rect::new(10.0, 20.0, 8.0, 16.0);
        let to = Rect::new(90.0, 20.0, 8.0, 16.0);
        let mut smear = Smear::new(from, to);
        assert!(smear.advance(1.0 / 60.0), "first frame should still animate");
        assert!(smear.progress() > 0.0 && smear.progress() < 1.0);
        assert!(smear.front_progress() > 0.0 && smear.front_progress() < 1.0);
        assert_eq!(smear.rear_progress(), 0.0);

        let quad = smear.polygon();
        let head = quad_head_center(quad);
        let target = to.center();
        assert!((head.0 - target.0).abs() > 0.5, "head reached target too early");
        assert!(head.0 > from.center().0 && head.0 < target.0);
        let tail = quad_tail_center(quad);
        assert!((tail.0 - from.center().0).abs() < 1e-6);
        let width = (quad[1].y - quad[0].y).abs();
        let height = (quad[3].x - quad[2].x).abs();
        assert!(width > 0.0 || height > 0.0, "trail has zero area");
        for point in quad {
            assert!(point.x.is_finite() && point.y.is_finite());
        }
    }

    #[test]
    fn head_reaches_target_before_rear_retracts_and_both_converge() {
        let from = Rect::new(0.0, 0.0, 8.0, 16.0);
        let to = Rect::new(120.0, 64.0, 8.0, 16.0);
        let mut smear = Smear::new(from, to);
        let duration = smear.duration().as_secs_f64();
        smear.advance(duration * 0.7);
        assert!((smear.front_progress() - 1.0).abs() < 1e-6);
        assert!(smear.rear_progress() > 0.0 && smear.rear_progress() < 1.0);
        let quad = smear.polygon();
        let head = quad_head_center(quad);
        let tail = quad_tail_center(quad);
        let target = to.center();
        assert!((head.0 - target.0).abs() < 1e-6);
        assert!((head.1 - target.1).abs() < 1e-6);
        assert!((tail.0 - target.0).abs() > 0.5, "rear should still trail behind");

        while smear.advance(1.0 / 60.0) {}
        assert!((smear.front_progress() - 1.0).abs() < 1e-6);
        assert!((smear.rear_progress() - 1.0).abs() < 1e-6);
        let quad = smear.polygon();
        let head = quad_head_center(quad);
        let tail = quad_tail_center(quad);
        assert!((head.0 - target.0).abs() < 1e-6 && (head.1 - target.1).abs() < 1e-6);
        assert!((tail.0 - target.0).abs() < 1e-6 && (tail.1 - target.1).abs() < 1e-6);
    }

    #[test]
    fn long_jumps_live_longer_than_small_ones_within_budget() {
        let from = Rect::new(0.0, 0.0, 8.0, 16.0);
        let small = Rect::new(16.0, 0.0, 8.0, 16.0);
        let medium = Rect::new(48.0, 0.0, 8.0, 16.0);
        let long = Rect::new(160.0, 0.0, 8.0, 16.0);
        let small = Smear::duration_for(from, small);
        let medium = Smear::duration_for(from, medium);
        let long = Smear::duration_for(from, long);
        assert!(small >= Smear::MIN_DURATION);
        assert!(small < medium && medium < long);
        assert!(long >= Duration::from_millis(180));
        assert!(long <= Duration::from_millis(220));
        assert_eq!(Smear::MAX_DURATION, Duration::from_millis(200));
    }

    #[test]
    fn visual_head_can_be_used_as_a_retarget_origin() {
        let from = Rect::new(0.0, 0.0, 8.0, 16.0);
        let to = Rect::new(80.0, 0.0, 8.0, 16.0);
        let mut smear = Smear::new(from, to);
        smear.advance(smear.duration().as_secs_f64() * 0.2);
        let head = smear.visual_head();
        assert!(head.x > from.x && head.x < to.x);
        assert_eq!((head.width, head.height), (8.0, 16.0));
        let next = Smear::new(head, Rect::new(80.0, 48.0, 8.0, 16.0));
        assert_eq!((next.from.x, next.from.y), (head.x, head.y));
    }

    #[test]
    fn diagonal_and_cross_row_moves_span_both_axes() {
        let from = Rect::new(10.0, 20.0, 8.0, 16.0);
        let to = Rect::new(90.0, 68.0, 8.0, 16.0);
        assert!(should_animate(from, to));
        let mut smear = Smear::new(from, to);
        assert!(smear.advance(1.0 / 60.0));
        let quad = smear.polygon();
        let head = quad_head_center(quad);
        assert!(head.0 > from.center().0 && head.0 < to.center().0);
        assert!(head.1 > from.center().1 && head.1 < to.center().1);
        assert!(!same_visual_row(from, to));
    }

    #[test]
    fn single_cell_moves_animate_but_zero_movement_does_not() {
        let from = Rect::new(10.0, 20.0, 8.0, 16.0);
        assert!(should_animate(from, Rect::new(18.0, 20.0, 8.0, 16.0)));
        assert!(should_animate(from, Rect::new(10.0, 36.0, 8.0, 16.0)));
        assert!(should_animate(from, Rect::new(18.0, 36.0, 8.0, 16.0)));
        assert!(should_animate(from, Rect::new(34.0, 20.0, 8.0, 16.0)));
        assert!(!should_animate(from, from));
    }

    #[test]
    fn input_origin_sets_strength_while_geometry_retargets_from_visual_head() {
        let origin = Rect::new(0.0, 0.0, 8.0, 16.0);
        let target = Rect::new(80.0, 0.0, 8.0, 16.0);
        let visual_head = Rect::new(32.0, 0.0, 8.0, 16.0);
        let smear = Smear::with_input_origin(visual_head, target, origin);
        assert_eq!(smear.duration(), Smear::duration_for(origin, target));
        assert!(smear.duration() > Smear::duration_for(visual_head, target));
        let quad = smear.polygon();
        let (tail_x, _) = quad_tail_center(quad);
        assert!((tail_x - visual_head.center().0).abs() < 1e-6);
        assert!(Smear::with_input_origin(origin, Rect::new(8.0, 0.0, 8.0, 16.0), origin)
            .duration()
            >= Smear::MIN_DURATION);
    }

    #[test]
    fn polygon_head_matches_target_at_the_end() {
        let from = Rect::new(0.0, 0.0, 8.0, 16.0);
        let to = Rect::new(40.0, 48.0, 8.0, 16.0);
        let quad = smear_polygon(from, to, 1.0);
        let (cx, cy) = to.center();
        let head_center = quad_head_center(quad);
        assert!((head_center.0 - cx).abs() < 1e-6);
        assert!((head_center.1 - cy).abs() < 1e-6);
    }

    #[test]
    fn polygon_tapers_toward_the_tail() {
        let from = Rect::new(0.0, 0.0, 10.0, 20.0);
        let to = Rect::new(100.0, 0.0, 10.0, 20.0);
        let quad = smear_polygon(from, to, 0.0);
        let tail_width = (quad[1].y - quad[0].y).abs();
        let head_width = (quad[2].y - quad[3].y).abs();
        assert!(tail_width < head_width);
        assert!(tail_width > 0.0);
        for point in quad {
            assert!(point.x.is_finite() && point.y.is_finite());
        }
    }

    #[test]
    fn zero_length_jump_still_produces_finite_geometry() {
        let rect = Rect::new(5.0, 5.0, 8.0, 16.0);
        let quad = smear_polygon(rect, rect, 0.5);
        for point in quad {
            assert!(point.x.is_finite() && point.y.is_finite());
        }
    }

    #[test]
    fn spring_catches_up_crisply() {
        let mut spring = Spring::new(0.0);
        spring.retarget(1.0);
        // Roughly 50 ms (three 60 Hz frames) should already be well under way.
        for _ in 0..3 {
            spring.step(1.0 / 60.0);
        }
        assert!(
            spring.value() > 0.4,
            "spring is still lagging: {}",
            spring.value()
        );
        let from = Rect::new(10.0, 20.0, 8.0, 16.0);
        let to = Rect::new(90.0, 20.0, 8.0, 16.0);
        let mut smear = Smear::new(from, to);
        let mut frames = 0;
        while smear.advance(1.0 / 60.0) {
            frames += 1;
            assert!(frames < 20, "smear exceeded its 200 ms budget");
        }
        assert!(Smear::MAX_DURATION <= Duration::from_millis(220));
        assert!(Smear::MAX_DURATION >= Duration::from_millis(180));
        assert!((smear.progress() - 1.0).abs() < 1e-6);
    }

    #[test]
    fn only_same_row_moves_smear() {
        let from = Rect::new(10.0, 20.0, 8.0, 16.0);
        assert!(same_visual_row(from, Rect::new(90.0, 20.0, 8.0, 16.0)));
        assert!(!same_visual_row(from, Rect::new(10.0, 37.0, 8.0, 16.0)));
        assert!(!same_visual_row(from, Rect::new(10.0, 4.0, 8.0, 16.0)));
    }
}
