//! Window open/close animation curves.
//!
//! A window is never moved while it animates: the render path scales and fades
//! its elements about the *outer* rectangle's center, so the client's geometry
//! (and every hit test, snap target and workspace offset) stays exactly where
//! the compositor thinks it is. The curves here are pure, so the endpoints,
//! the centered rect maths and the overshoot bound are unit-tested without a
//! renderer or a clock.

use std::time::{Duration, Instant};

use crate::appearance::WindowAnimation;
use crate::snapping::Rect;

/// Duration of a smooth open.
pub const OPEN_SMOOTH: Duration = Duration::from_millis(195);
/// Duration of a smooth close.
pub const CLOSE_SMOOTH: Duration = Duration::from_millis(170);
/// Duration of a bouncy open (the spring needs room to settle).
pub const OPEN_BOUNCY: Duration = Duration::from_millis(250);
/// Duration of a bouncy close.
pub const CLOSE_BOUNCY: Duration = Duration::from_millis(210);

/// Scale a smooth open starts from.
pub const OPEN_SCALE: f64 = 0.90;
/// Scale a close ends at.
pub const CLOSE_SCALE: f64 = 0.90;
/// Peak scale of a bouncy open.
pub const BOUNCY_OPEN_PEAK: f64 = 1.025;
/// Peak of [`back_out`], i.e. how far the spring overshoots its target.
pub const BACK_OUT_PEAK: f64 = 1.25;
/// Scale a bouncy close starts from.
pub const BOUNCY_CLOSE_START: f64 = 1.02;
/// Scale a bouncy close settles to.
pub const BOUNCY_CLOSE_END: f64 = 0.89;

/// Whether an animation is mapping or unmapping a window.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AnimKind {
    /// The window just became visible.
    Open,
    /// The window is gone; its frozen snapshot shrinks away.
    Close,
}

/// One animation's scale and alpha at a point in time.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AnimFrame {
    /// Scale about the outer rectangle's center.
    pub scale: f64,
    /// Opacity multiplier, always inside `0.0..=1.0`.
    pub alpha: f32,
}

impl AnimFrame {
    /// The identity frame: no scaling, fully opaque.
    pub const IDENTITY: Self = Self {
        scale: 1.0,
        alpha: 1.0,
    };
}

/// Ease-out cubic: fast start, gentle settle.
#[must_use]
pub fn ease_out_cubic(t: f64) -> f64 {
    let t = t.clamp(0.0, 1.0);
    1.0 - (1.0 - t).powi(3)
}

/// Ease-in-out cubic: symmetric acceleration and deceleration.
#[must_use]
pub fn ease_in_out_cubic(t: f64) -> f64 {
    let t = t.clamp(0.0, 1.0);
    if t < 0.5 {
        4.0 * t * t * t
    } else {
        let u = -2.0 * t + 2.0;
        1.0 - u * u * u / 2.0
    }
}

/// Back-out overshoot, calibrated so its peak is exactly `1.25`.
///
/// With `c1 = 3.0` the maximum of `1 + c1·u² + (c1+1)·u³` (`u = t - 1`) is
/// `1.25`, so an open that maps `0.90 + 0.10·back_out` peaks at
/// [`BOUNCY_OPEN_PEAK`] and lands exactly on `1.0`.
#[must_use]
pub fn back_out(t: f64) -> f64 {
    const C1: f64 = 3.0;
    const C3: f64 = C1 + 1.0;
    let t = t.clamp(0.0, 1.0);
    let u = t - 1.0;
    1.0 + C3 * u * u * u + C1 * u * u
}

/// Duration of one style/kind pair.
#[must_use]
pub fn duration(style: WindowAnimation, kind: AnimKind) -> Duration {
    match (style, kind) {
        (WindowAnimation::Bouncy, AnimKind::Open) => OPEN_BOUNCY,
        (WindowAnimation::Bouncy, AnimKind::Close) => CLOSE_BOUNCY,
        (_, AnimKind::Open) => OPEN_SMOOTH,
        (_, AnimKind::Close) => CLOSE_SMOOTH,
    }
}

/// Scale and alpha for `style`/`kind` at normalized progress `t`.
///
/// `t` is clamped, so a late tick or a negative clock skew can never produce a
/// NaN, a negative size or an out-of-range alpha. `Off` reports the identity.
#[must_use]
pub fn frame(style: WindowAnimation, kind: AnimKind, t: f64) -> AnimFrame {
    let t = if t.is_finite() {
        t.clamp(0.0, 1.0)
    } else {
        1.0
    };
    match (style, kind) {
        (WindowAnimation::Off, _) => AnimFrame::IDENTITY,
        (WindowAnimation::Smooth, AnimKind::Open) => {
            let eased = ease_out_cubic(t);
            AnimFrame {
                scale: OPEN_SCALE + (1.0 - OPEN_SCALE) * eased,
                alpha: eased as f32,
            }
        }
        (WindowAnimation::Smooth, AnimKind::Close) => {
            let eased = ease_in_out_cubic(t);
            AnimFrame {
                scale: 1.0 - (1.0 - CLOSE_SCALE) * eased,
                alpha: (1.0 - eased) as f32,
            }
        }
        (WindowAnimation::Bouncy, AnimKind::Open) => {
            // The spring only moves the scale; alpha fades monotonically so a
            // bouncing window never flickers brighter than opaque.
            let eased = ease_out_cubic(t);
            // Normalizing the spring by its own peak makes the overshoot land
            // exactly on [`BOUNCY_OPEN_PEAK`] and settle on 1.0.
            AnimFrame {
                scale: OPEN_SCALE + (BOUNCY_OPEN_PEAK - OPEN_SCALE) * (back_out(t) / BACK_OUT_PEAK),
                alpha: eased as f32,
            }
        }
        (WindowAnimation::Bouncy, AnimKind::Close) => {
            let eased = ease_in_out_cubic(t);
            AnimFrame {
                scale: BOUNCY_CLOSE_START + (BOUNCY_CLOSE_END - BOUNCY_CLOSE_START) * eased,
                alpha: (1.0 - eased) as f32,
            }
        }
    }
}

/// Duration of a smooth maximize.
pub const MAXIMIZE_SMOOTH: Duration = Duration::from_millis(190);
/// Duration of a smooth minimize.
pub const MINIMIZE_SMOOTH: Duration = Duration::from_millis(150);
/// Duration of the bouncy anticipation/swell phase before the main motion.
pub const BOUNCY_ANTICIPATION: Duration = Duration::from_millis(50);
/// Peak inward dip of a bouncy maximize, as a fraction of the starting size.
pub const BOUNCY_DIP: f64 = 0.025;
/// Peak outward swell of a bouncy minimize, as a fraction of the starting size.
pub const BOUNCY_SWELL: f64 = 0.025;

/// A geometry-changing window transition.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TransitionKind {
    /// Entering a maximized or tiled slot.
    Maximize,
    /// Returning to the saved floating rectangle.
    Unmaximize,
    /// Leaving the desktop for the panel/taskbar slot.
    Minimize,
    /// Returning from the panel/taskbar slot.
    Restore,
}

/// One geometry transition's rectangle and opacity at a point in time.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GeometryFrame {
    /// Outer (decorated) rectangle in logical output coordinates.
    pub rect: Rect,
    /// Opacity multiplier, always inside `0.0..=1.0`.
    pub alpha: f32,
}

/// Linearly interpolates two rectangles at clamped progress `t`.
///
/// Endpoints are returned verbatim so the final frame lands exactly on the
/// configured geometry instead of drifting by rounding.
#[must_use]
pub fn lerp_rect(from: Rect, to: Rect, t: f64) -> Rect {
    let t = if t.is_finite() {
        t.clamp(0.0, 1.0)
    } else {
        1.0
    };
    if t <= 0.0 {
        return from;
    }
    if t >= 1.0 {
        return to;
    }
    let x = f64::from(from.x) + (f64::from(to.x) - f64::from(from.x)) * t;
    let y = f64::from(from.y) + (f64::from(to.y) - f64::from(from.y)) * t;
    let width = f64::from(from.width) + (f64::from(to.width) - f64::from(from.width)) * t;
    let height = f64::from(from.height) + (f64::from(to.height) - f64::from(from.height)) * t;
    Rect::new(
        x.round() as i32,
        y.round() as i32,
        width.round().max(1.0) as i32,
        height.round().max(1.0) as i32,
    )
}

/// Maps `rect` through the axis-aligned transform taking `from` onto `to`.
///
/// Used to draw a window's current visual rectangle into an interpolated
/// transition rectangle without changing the client's logical geometry.
#[must_use]
pub fn map_rect(rect: Rect, from: Rect, to: Rect) -> Rect {
    if from.is_empty() || rect.is_empty() {
        return rect;
    }
    let sx = f64::from(to.width) / f64::from(from.width);
    let sy = f64::from(to.height) / f64::from(from.height);
    if !sx.is_finite() || !sy.is_finite() {
        return rect;
    }
    let x = f64::from(to.x) + (f64::from(rect.x) - f64::from(from.x)) * sx;
    let y = f64::from(to.y) + (f64::from(rect.y) - f64::from(from.y)) * sy;
    let width = f64::from(rect.width) * sx;
    let height = f64::from(rect.height) * sy;
    if !x.is_finite() || !y.is_finite() || !width.is_finite() || !height.is_finite() {
        return rect;
    }
    Rect::new(
        x.round() as i32,
        y.round() as i32,
        width.round().max(0.0) as i32,
        height.round().max(0.0) as i32,
    )
}

fn lerp_alpha(from: f32, to: f32, eased: f64) -> f32 {
    let eased = eased.clamp(0.0, 1.0);
    (f64::from(from) + (f64::from(to) - f64::from(from)) * eased).clamp(0.0, 1.0) as f32
}

/// Duration of a geometry transition for `style`/`kind`.
///
/// `reduced_motion` (and `Off`) collapse to zero: the transition lands on its
/// final state immediately, without the bouncy anticipation/swell phase.
#[must_use]
pub fn transition_duration(
    style: WindowAnimation,
    kind: TransitionKind,
    reduced_motion: bool,
) -> Duration {
    if reduced_motion || !style.animates() {
        return Duration::ZERO;
    }
    match (style, kind) {
        (WindowAnimation::Bouncy, TransitionKind::Maximize) => {
            MAXIMIZE_SMOOTH + BOUNCY_ANTICIPATION
        }
        (WindowAnimation::Bouncy, TransitionKind::Minimize)
        | (WindowAnimation::Bouncy, TransitionKind::Restore) => {
            MINIMIZE_SMOOTH + BOUNCY_ANTICIPATION
        }
        (_, TransitionKind::Maximize | TransitionKind::Unmaximize) => MAXIMIZE_SMOOTH,
        (_, TransitionKind::Minimize | TransitionKind::Restore) => MINIMIZE_SMOOTH,
    }
}

fn maximize_frame(
    style: WindowAnimation,
    from: Rect,
    to: Rect,
    from_alpha: f32,
    to_alpha: f32,
    t: f64,
) -> GeometryFrame {
    if style == WindowAnimation::Bouncy && t < 1.0 {
        let duration = MAXIMIZE_SMOOTH + BOUNCY_ANTICIPATION;
        let split = BOUNCY_ANTICIPATION.as_secs_f64() / duration.as_secs_f64();
        if t < split {
            let u = if split > 0.0 { t / split } else { 1.0 };
            let dip = 1.0 - BOUNCY_DIP * ease_in_out_cubic(u);
            return GeometryFrame {
                rect: scaled_about(from, dip),
                alpha: from_alpha,
            };
        }
        let dipped = scaled_about(from, 1.0 - BOUNCY_DIP);
        let u = ((t - split) / (1.0 - split)).clamp(0.0, 1.0);
        let eased = ease_out_cubic(u);
        return GeometryFrame {
            rect: lerp_rect(dipped, to, eased),
            alpha: lerp_alpha(from_alpha, to_alpha, eased),
        };
    }
    let eased = ease_out_cubic(t);
    GeometryFrame {
        rect: lerp_rect(from, to, eased),
        alpha: lerp_alpha(from_alpha, to_alpha, eased),
    }
}

fn minimize_frame(
    style: WindowAnimation,
    from: Rect,
    to: Rect,
    from_alpha: f32,
    to_alpha: f32,
    t: f64,
) -> GeometryFrame {
    if style == WindowAnimation::Bouncy && t < 1.0 {
        let duration = MINIMIZE_SMOOTH + BOUNCY_ANTICIPATION;
        let split = BOUNCY_ANTICIPATION.as_secs_f64() / duration.as_secs_f64();
        if t < split {
            let u = if split > 0.0 { t / split } else { 1.0 };
            let swell = 1.0 + BOUNCY_SWELL * ease_in_out_cubic(u);
            return GeometryFrame {
                rect: scaled_about(from, swell),
                alpha: from_alpha,
            };
        }
        let swelled = scaled_about(from, 1.0 + BOUNCY_SWELL);
        let u = ((t - split) / (1.0 - split)).clamp(0.0, 1.0);
        let eased = ease_in_out_cubic(u);
        return GeometryFrame {
            rect: lerp_rect(swelled, to, eased),
            alpha: lerp_alpha(from_alpha, to_alpha, eased),
        };
    }
    let eased = ease_in_out_cubic(t);
    GeometryFrame {
        rect: lerp_rect(from, to, eased),
        alpha: lerp_alpha(from_alpha, to_alpha, eased),
    }
}

/// Geometry and opacity for `style`/`kind` at normalized progress `t`.
///
/// `to_alpha` is the settled opacity; `t` is clamped and non-finite input lands
/// on the final state. `Off` and reduced motion return the final state
/// immediately, so no anticipation or swell runs.
#[must_use]
pub fn transition_frame(
    style: WindowAnimation,
    kind: TransitionKind,
    reduced_motion: bool,
    from: Rect,
    to: Rect,
    from_alpha: f32,
    to_alpha: f32,
    t: f64,
) -> GeometryFrame {
    let from_alpha = if from_alpha.is_finite() {
        from_alpha.clamp(0.0, 1.0)
    } else {
        1.0
    };
    let to_alpha = if to_alpha.is_finite() {
        to_alpha.clamp(0.0, 1.0)
    } else {
        1.0
    };
    let t = if t.is_finite() {
        t.clamp(0.0, 1.0)
    } else {
        1.0
    };
    if reduced_motion || !style.animates() {
        return GeometryFrame {
            rect: to,
            alpha: to_alpha,
        };
    }
    match kind {
        TransitionKind::Maximize => maximize_frame(style, from, to, from_alpha, to_alpha, t),
        TransitionKind::Unmaximize => {
            // Unmaximize uses the same decelerating curve for Smooth and Bouncy.
            let eased = ease_out_cubic(t);
            GeometryFrame {
                rect: lerp_rect(from, to, eased),
                alpha: lerp_alpha(from_alpha, to_alpha, eased),
            }
        }
        TransitionKind::Minimize => minimize_frame(style, from, to, from_alpha, to_alpha, t),
        TransitionKind::Restore => {
            // Restore plays the minimize transition backwards, including the
            // bouncy swell, so a taskbar restore retraces the same path.
            let reversed = minimize_frame(style, to, from, to_alpha, from_alpha, 1.0 - t);
            GeometryFrame {
                rect: reversed.rect,
                alpha: reversed.alpha,
            }
        }
    }
}

/// Terminal rectangle a minimizing window shrinks toward.
///
/// The compositor does not know taskbar icon slots, so it targets the panel
/// strip at the bottom of the output under the window's horizontal center.
/// With no bottom panel, the same slot sits against the output's bottom edge.
#[must_use]
pub fn minimize_target_rect(window: Rect, work_area: Rect, output_size: (i32, i32)) -> Rect {
    const SLOT_W: i32 = 40;
    const SLOT_H: i32 = 4;
    let width = SLOT_W.min(work_area.width.max(1));
    let height = SLOT_H.min(work_area.height.max(1));
    let center_x = window.x + window.width / 2;
    let min_x = work_area.x + width / 2;
    let max_x = work_area.right() - width / 2;
    let anchor_x = if min_x <= max_x {
        center_x.clamp(min_x, max_x)
    } else {
        work_area.x + work_area.width / 2
    };
    let panel_height = (output_size.1 - work_area.bottom()).max(0);
    let center_y = if panel_height > 0 {
        work_area.bottom() + panel_height / 2
    } else {
        (work_area.bottom() - height / 2).max(work_area.y)
    };
    Rect::new(anchor_x - width / 2, center_y - height / 2, width, height)
}

/// A running geometry transition, anchored to a start instant.
#[derive(Clone, Copy, Debug)]
pub struct GeometryTransition {
    style: WindowAnimation,
    kind: TransitionKind,
    reduced_motion: bool,
    from: Rect,
    to: Rect,
    from_alpha: f32,
    to_alpha: f32,
    started: Instant,
}

impl GeometryTransition {
    /// Starts a transition, or `None` when `style`/reduced motion is instant.
    #[must_use]
    pub fn start(
        style: WindowAnimation,
        kind: TransitionKind,
        reduced_motion: bool,
        from: Rect,
        to: Rect,
        from_alpha: f32,
        to_alpha: f32,
        now: Instant,
    ) -> Option<Self> {
        let duration = transition_duration(style, kind, reduced_motion);
        (duration > Duration::ZERO).then_some(Self {
            style,
            kind,
            reduced_motion,
            from,
            to,
            from_alpha,
            to_alpha,
            started: now,
        })
    }

    /// Wall time the transition spans.
    #[must_use]
    pub fn duration(&self) -> Duration {
        transition_duration(self.style, self.kind, self.reduced_motion)
    }

    /// Which transition this is.
    #[must_use]
    pub fn kind(&self) -> TransitionKind {
        self.kind
    }

    /// Progress in `0.0..=1.0` at `now`.
    #[must_use]
    pub fn progress(&self, now: Instant) -> f64 {
        let span = self.duration().as_secs_f64();
        if span <= f64::EPSILON {
            return 1.0;
        }
        let elapsed = now.saturating_duration_since(self.started).as_secs_f64();
        (elapsed / span).clamp(0.0, 1.0)
    }

    /// Geometry and opacity at `now`.
    #[must_use]
    pub fn frame(&self, now: Instant) -> GeometryFrame {
        transition_frame(
            self.style,
            self.kind,
            self.reduced_motion,
            self.from,
            self.to,
            self.from_alpha,
            self.to_alpha,
            self.progress(now),
        )
    }

    /// Whether the transition has reached its end.
    #[must_use]
    pub fn finished(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.started) >= self.duration()
    }
}

/// A running animation, anchored to a start instant.
#[derive(Clone, Copy, Debug)]
pub struct Animation {
    style: WindowAnimation,
    kind: AnimKind,
    started: Instant,
}

impl Animation {
    /// Starts an animation, or `None` when the style is `off`.
    #[must_use]
    pub fn start(style: WindowAnimation, kind: AnimKind, now: Instant) -> Option<Self> {
        style.animates().then_some(Self {
            style,
            kind,
            started: now,
        })
    }

    /// Wall time the animation spans.
    #[must_use]
    pub fn duration(&self) -> Duration {
        duration(self.style, self.kind)
    }

    /// Progress in `0.0..=1.0` at `now`.
    #[must_use]
    pub fn progress(&self, now: Instant) -> f64 {
        let span = self.duration().as_secs_f64();
        if span <= f64::EPSILON {
            return 1.0;
        }
        let elapsed = now.saturating_duration_since(self.started).as_secs_f64();
        (elapsed / span).clamp(0.0, 1.0)
    }

    /// Scale and alpha at `now`.
    #[must_use]
    pub fn frame(&self, now: Instant) -> AnimFrame {
        frame(self.style, self.kind, self.progress(now))
    }

    /// Whether the animation has reached its end.
    #[must_use]
    pub fn finished(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.started) >= self.duration()
    }
}

/// Center of a rectangle, in logical coordinates.
#[must_use]
pub fn center_of(rect: Rect) -> (f64, f64) {
    (
        f64::from(rect.x) + f64::from(rect.width) / 2.0,
        f64::from(rect.y) + f64::from(rect.height) / 2.0,
    )
}

/// Scales `rect` about `center`, rounding to whole pixels.
///
/// Every rectangle of one window (its outline and chrome patches) must be
/// scaled about the *same* point, or a shrinking window leaves its chrome
/// behind. Degenerate input (non-finite or non-positive scale, an
/// empty rect) falls back to the original rectangle, so a bad frame can never
/// produce a negative size or a NaN coordinate.
#[must_use]
pub fn scaled_about_point(rect: Rect, center: (f64, f64), scale: f64) -> Rect {
    if !scale.is_finite() || scale <= 0.0 || rect.is_empty() {
        return rect;
    }
    if !center.0.is_finite() || !center.1.is_finite() {
        return rect;
    }
    let scale = scale.clamp(0.05, 4.0);
    let width = (f64::from(rect.width) * scale).round().max(1.0) as i32;
    let height = (f64::from(rect.height) * scale).round().max(1.0) as i32;
    let left = center.0 + (f64::from(rect.x) - center.0) * scale;
    let top = center.1 + (f64::from(rect.y) - center.1) * scale;
    Rect::new(left.round() as i32, top.round() as i32, width, height)
}

/// Scales `rect` about its own center.
#[must_use]
pub fn scaled_about(rect: Rect, scale: f64) -> Rect {
    scaled_about_point(rect, center_of(rect), scale)
}

// ----------------------------------------------------------------- launch placeholder

/// Delay before a pending launch shows its placeholder card.
pub const LAUNCH_SHOW_DELAY: Duration = Duration::from_millis(200);
/// How long a pending launch may wait for its window before cancellation.
pub const LAUNCH_TIMEOUT: Duration = Duration::from_secs(12);
/// Duration of the card-to-window placeholder morph.
pub const LAUNCH_MORPH_DURATION: Duration = Duration::from_millis(180);
/// Duration of the placeholder card's appearance fade after the delay gate.
pub const LAUNCH_APPEAR_DURATION: Duration = Duration::from_millis(120);
/// Period of the indeterminate progress pill glide.
pub const LAUNCH_PILL_PERIOD: Duration = Duration::from_millis(1100);
/// Placeholder card dimensions in logical pixels.
pub const LAUNCH_CARD_WIDTH: i32 = 136;
/// Placeholder card height in logical pixels.
pub const LAUNCH_CARD_HEIGHT: i32 = 100;
/// Indeterminate pill track width in logical pixels.
pub const LAUNCH_PILL_TRACK_WIDTH: i32 = 40;
/// Indeterminate pill track height in logical pixels.
pub const LAUNCH_PILL_HEIGHT: i32 = 4;
/// Width of the gliding pill indicator in logical pixels.
pub const LAUNCH_PILL_INDICATOR_WIDTH: i32 = 16;

/// Whether a launch placeholder card is visible at `elapsed` since launch.
#[must_use]
pub fn launch_card_visible(elapsed: Duration) -> bool {
    elapsed >= LAUNCH_SHOW_DELAY
}

/// Opacity of the placeholder card at `elapsed` since launch.
///
/// Hidden during the 200ms timing gate; fades in after it unless motion is
/// disabled, in which case the card appears at full opacity immediately.
#[must_use]
pub fn launch_card_alpha(elapsed: Duration, motion: bool) -> f32 {
    if elapsed < LAUNCH_SHOW_DELAY {
        return 0.0;
    }
    if !motion {
        return 1.0;
    }
    let span = LAUNCH_APPEAR_DURATION.as_secs_f64();
    let t = if span <= f64::EPSILON {
        1.0
    } else {
        (elapsed - LAUNCH_SHOW_DELAY).as_secs_f64() / span
    };
    ease_out_cubic(t) as f32
}

/// Horizontal offset of the indeterminate pill indicator inside its track.
///
/// With motion disabled the indicator stays centered, keeping a static subtle
/// pill instead of gliding.
#[must_use]
pub fn launch_pill_offset(phase: f64, motion: bool) -> f64 {
    let travel = f64::from(LAUNCH_PILL_TRACK_WIDTH - LAUNCH_PILL_INDICATOR_WIDTH);
    if !motion || !phase.is_finite() {
        return travel * 0.5;
    }
    let wrapped = phase.rem_euclid(1.0);
    let wave = 0.5 - 0.5 * (wrapped * std::f64::consts::TAU).cos();
    travel * wave.clamp(0.0, 1.0)
}

/// Normalized phase (`0.0..1.0`) of the pill glide at `elapsed` since show.
#[must_use]
pub fn launch_pill_phase(elapsed: Duration) -> f64 {
    let period = LAUNCH_PILL_PERIOD.as_secs_f64();
    if period <= f64::EPSILON {
        return 0.0;
    }
    (elapsed.as_secs_f64() / period).rem_euclid(1.0)
}

/// One frame of the card-to-window placeholder morph.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LaunchMorphFrame {
    /// Card background rectangle, interpolating to the window's outer rect.
    pub rect: Rect,
    /// Background surface opacity (`1 -> 0`).
    pub background_alpha: f32,
    /// Icon/label/pill opacity (`1 -> 0`).
    pub content_alpha: f32,
    /// Real window content opacity (`0 -> 1`, 1:1 scale).
    pub window_alpha: f32,
    /// Raw clamped progress.
    pub progress: f64,
}

/// A running placeholder card → window morph.
#[derive(Clone, Copy, Debug)]
pub struct LaunchMorph {
    style: WindowAnimation,
    reduced_motion: bool,
    from: Rect,
    to: Rect,
    started: Instant,
}

impl LaunchMorph {
    /// Starts a morph, or `None` when motion is disabled (instant handoff).
    #[must_use]
    pub fn start(
        style: WindowAnimation,
        reduced_motion: bool,
        from: Rect,
        to: Rect,
        now: Instant,
    ) -> Option<Self> {
        (style.animates() && !reduced_motion).then_some(Self {
            style,
            reduced_motion,
            from,
            to,
            started: now,
        })
    }

    /// Duration for this morph's motion policy.
    #[must_use]
    pub fn duration(&self) -> Duration {
        if self.reduced_motion || !self.style.animates() {
            Duration::ZERO
        } else {
            LAUNCH_MORPH_DURATION
        }
    }

    /// Progress in `0.0..=1.0` at `now`.
    #[must_use]
    pub fn progress(&self, now: Instant) -> f64 {
        let span = self.duration().as_secs_f64();
        if span <= f64::EPSILON {
            return 1.0;
        }
        (now.saturating_duration_since(self.started).as_secs_f64() / span).clamp(0.0, 1.0)
    }

    /// Geometry and opacity at `now`.
    #[must_use]
    pub fn frame(&self, now: Instant) -> LaunchMorphFrame {
        let t = self.progress(now);
        let eased = ease_out_cubic(t);
        LaunchMorphFrame {
            rect: lerp_rect(self.from, self.to, eased),
            background_alpha: (1.0 - t) as f32,
            content_alpha: (1.0 - eased) as f32,
            window_alpha: eased as f32,
            progress: t,
        }
    }

    /// Whether the morph has finished at `now`.
    #[must_use]
    pub fn finished(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.started) >= self.duration()
    }
}

/// Opacity of the real window content fading in during a launch morph.
#[must_use]
pub fn launch_window_alpha(
    style: WindowAnimation,
    reduced_motion: bool,
    started: Instant,
    now: Instant,
) -> f32 {
    if reduced_motion || !style.animates() {
        return 1.0;
    }
    let span = LAUNCH_MORPH_DURATION.as_secs_f64();
    let t = if span <= f64::EPSILON {
        1.0
    } else {
        (now.saturating_duration_since(started).as_secs_f64() / span).clamp(0.0, 1.0)
    };
    ease_out_cubic(t) as f32
}

#[cfg(test)]
mod tests {
    use super::*;

    const STYLES: [WindowAnimation; 3] = [
        WindowAnimation::Smooth,
        WindowAnimation::Bouncy,
        WindowAnimation::Off,
    ];

    #[test]
    fn smooth_open_and_close_hit_their_endpoints() {
        let open_start = frame(WindowAnimation::Smooth, AnimKind::Open, 0.0);
        assert!((open_start.scale - 0.90).abs() < 1e-9);
        assert_eq!(open_start.alpha, 0.0);
        let open_end = frame(WindowAnimation::Smooth, AnimKind::Open, 1.0);
        assert!((open_end.scale - 1.0).abs() < 1e-9);
        assert_eq!(open_end.alpha, 1.0);

        let close_start = frame(WindowAnimation::Smooth, AnimKind::Close, 0.0);
        assert!((close_start.scale - 1.0).abs() < 1e-9);
        assert_eq!(close_start.alpha, 1.0);
        let close_end = frame(WindowAnimation::Smooth, AnimKind::Close, 1.0);
        assert!((close_end.scale - 0.90).abs() < 1e-9);
        assert_eq!(close_end.alpha, 0.0);
    }

    #[test]
    fn smooth_curves_are_monotone() {
        for kind in [AnimKind::Open, AnimKind::Close] {
            let mut last = frame(WindowAnimation::Smooth, kind, 0.0);
            for step in 1..=100 {
                let next = frame(WindowAnimation::Smooth, kind, f64::from(step) / 100.0);
                if kind == AnimKind::Open {
                    assert!(next.scale >= last.scale - 1e-12, "open scale regressed");
                    assert!(next.alpha >= last.alpha - 1e-6, "open alpha regressed");
                } else {
                    assert!(next.scale <= last.scale + 1e-12, "close scale regressed");
                    assert!(next.alpha <= last.alpha + 1e-6, "close alpha regressed");
                }
                last = next;
            }
        }
    }

    #[test]
    fn bouncy_open_overshoots_only_within_bounds() {
        let mut peak: f64 = 0.0;
        for step in 0..=200 {
            let t = f64::from(step) / 200.0;
            let current = frame(WindowAnimation::Bouncy, AnimKind::Open, t);
            assert!((0.0..=1.0).contains(&current.alpha), "alpha escaped range");
            assert!(current.scale >= 0.90 - 1e-9);
            assert!(
                current.scale <= BOUNCY_OPEN_PEAK + 1e-9,
                "overshoot {:.4} exceeds the bound",
                current.scale
            );
            peak = peak.max(current.scale);
        }
        assert!(
            (peak - BOUNCY_OPEN_PEAK).abs() < 2e-3,
            "the spring should reach ~{BOUNCY_OPEN_PEAK}, peaked at {peak:.4}"
        );
        let end = frame(WindowAnimation::Bouncy, AnimKind::Open, 1.0);
        assert!((end.scale - 1.0).abs() < 1e-9);
        assert_eq!(end.alpha, 1.0);
    }

    #[test]
    fn bouncy_close_settles_between_its_bounds() {
        for step in 0..=200 {
            let t = f64::from(step) / 200.0;
            let current = frame(WindowAnimation::Bouncy, AnimKind::Close, t);
            assert!((0.0..=1.0).contains(&current.alpha));
            assert!(current.scale >= BOUNCY_CLOSE_END - 1e-9);
            assert!(current.scale <= BOUNCY_CLOSE_START + 1e-9);
        }
        let end = frame(WindowAnimation::Bouncy, AnimKind::Close, 1.0);
        assert!((end.scale - BOUNCY_CLOSE_END).abs() < 1e-9);
        assert_eq!(end.alpha, 0.0);
    }

    #[test]
    fn off_is_the_identity_and_never_animates() {
        for kind in [AnimKind::Open, AnimKind::Close] {
            for step in [0.0, 0.3, 1.0] {
                assert_eq!(frame(WindowAnimation::Off, kind, step), AnimFrame::IDENTITY);
            }
            assert!(
                Animation::start(WindowAnimation::Off, kind, Instant::now()).is_none(),
                "off must not arm a timer"
            );
        }
    }

    #[test]
    fn hostile_progress_cannot_produce_nan_or_negative_sizes() {
        for style in STYLES {
            for kind in [AnimKind::Open, AnimKind::Close] {
                for t in [f64::NAN, f64::INFINITY, -5.0, 42.0] {
                    let current = frame(style, kind, t);
                    assert!(current.scale.is_finite() && current.scale > 0.0);
                    assert!(current.alpha.is_finite());
                    assert!((0.0..=1.0).contains(&current.alpha));
                }
            }
        }
        let rect = Rect::new(100, 200, 320, 240);
        for scale in [f64::NAN, 0.0, -1.0, 1e-9, 1e9] {
            let scaled = scaled_about(rect, scale);
            assert!(scaled.width >= 1 && scaled.height >= 1, "{scaled:?}");
        }
        assert_eq!(scaled_about(Rect::new(0, 0, 0, 0), 0.9).width, 0);
    }

    #[test]
    fn scaling_keeps_the_outer_center_fixed() {
        let rect = Rect::new(100, 200, 320, 240);
        for scale in [0.90, 0.95, 1.025] {
            let scaled = scaled_about(rect, scale);
            let center = |r: Rect| f64::from(r.x) + f64::from(r.width) / 2.0;
            let center_y = |r: Rect| f64::from(r.y) + f64::from(r.height) / 2.0;
            assert!((center(scaled) - center(rect)).abs() <= 0.5);
            assert!((center_y(scaled) - center_y(rect)).abs() <= 0.5);
            if scale <= 1.0 {
                assert!(scaled.width <= rect.width, "scaled down, never up");
            }
            assert_eq!(scaled.width, (f64::from(rect.width) * scale).round() as i32);
        }
        // A rect with an odd size still keeps its center within half a pixel.
        let odd = Rect::new(0, 0, 101, 77);
        let scaled = scaled_about(odd, 0.90);
        assert!(((scaled.x + scaled.width / 2) - 50).abs() <= 1);
        assert!(((scaled.y + scaled.height / 2) - 38).abs() <= 1);
    }

    #[test]
    fn every_rect_of_one_window_scales_about_the_same_point() {
        // The outline and a chrome patch must shrink together about the
        // window's center; scaling a patch about its own center would leave
        // chrome behind while the window shrinks.
        let outline = Rect::new(100, 200, 400, 300);
        let center = center_of(outline);
        let glass = Rect::new(140, 260, 120, 90);
        let scale = 0.9;
        let scaled_outline = scaled_about_point(outline, center, scale);
        let scaled_glass = scaled_about_point(glass, center, scale);
        assert_eq!(scaled_outline, scaled_about(outline, scale));
        // The patch keeps its offset relative to the outline's left edge, scaled.
        let dx = f64::from(glass.x - outline.x) * scale;
        assert!(((scaled_glass.x - scaled_outline.x) as f64 - dx).abs() <= 1.0);
        // Scaling the patch about itself would put it 6px off.
        assert_ne!(scaled_glass, scaled_about(glass, scale));
        // A non-finite center is rejected rather than producing NaN pixels.
        assert_eq!(scaled_about_point(glass, (f64::NAN, 0.0), scale), glass);
    }

    #[test]
    fn durations_match_the_spec() {
        assert_eq!(
            duration(WindowAnimation::Smooth, AnimKind::Open).as_millis(),
            195
        );
        assert_eq!(
            duration(WindowAnimation::Smooth, AnimKind::Close).as_millis(),
            170
        );
        assert_eq!(
            duration(WindowAnimation::Bouncy, AnimKind::Open).as_millis(),
            250
        );
        assert_eq!(
            duration(WindowAnimation::Bouncy, AnimKind::Close).as_millis(),
            210
        );
        assert!((180..=210).contains(&(OPEN_SMOOTH.as_millis() as u32)));
        assert!((160..=180).contains(&(CLOSE_SMOOTH.as_millis() as u32)));
    }

    #[test]
    fn animation_progress_is_clamped_and_finishes_on_time() {
        let start = Instant::now();
        let animation = Animation::start(WindowAnimation::Smooth, AnimKind::Open, start)
            .expect("smooth animates");
        assert_eq!(animation.frame(start).alpha, 0.0);
        assert!(!animation.finished(start));
        let middle = start + OPEN_SMOOTH / 2;
        let middle_frame = animation.frame(middle);
        assert!(middle_frame.alpha > 0.5, "ease-out front-loads the fade");
        assert!(middle_frame.alpha < 1.0);
        let end = start + OPEN_SMOOTH;
        assert!(animation.finished(end));
        assert_eq!(animation.progress(end), 1.0);
        // A tick long after the end reports the final frame, never past it.
        assert_eq!(
            animation.frame(end + Duration::from_secs(5)),
            AnimFrame {
                scale: 1.0,
                alpha: 1.0
            }
        );
    }

    const WORK: Rect = Rect::new(0, 0, 1280, 674);
    const FLOAT: Rect = Rect::new(120, 90, 800, 520);
    const SLOT: Rect = Rect::new(620, 674, 40, 4);

    #[test]
    fn maximize_and_unmaximize_use_the_spec_durations_and_endpoints() {
        assert_eq!(
            transition_duration(WindowAnimation::Smooth, TransitionKind::Maximize, false)
                .as_millis(),
            190
        );
        assert_eq!(
            transition_duration(WindowAnimation::Smooth, TransitionKind::Minimize, false)
                .as_millis(),
            150
        );
        for kind in [TransitionKind::Maximize, TransitionKind::Unmaximize] {
            let start = transition_frame(
                WindowAnimation::Smooth,
                kind,
                false,
                FLOAT,
                WORK,
                1.0,
                1.0,
                0.0,
            );
            let end = transition_frame(
                WindowAnimation::Smooth,
                kind,
                false,
                FLOAT,
                WORK,
                1.0,
                1.0,
                1.0,
            );
            assert_eq!(end.rect, WORK);
            assert_eq!(end.alpha, 1.0);
            if kind == TransitionKind::Maximize {
                assert_eq!(start.rect, FLOAT);
            } else {
                assert_eq!(start.rect, FLOAT, "from is returned verbatim");
            }
            // Unmaximize decelerates toward the end: more than half the
            // distance is covered by the midpoint.
            let middle = transition_frame(
                WindowAnimation::Smooth,
                TransitionKind::Unmaximize,
                false,
                WORK,
                FLOAT,
                1.0,
                1.0,
                0.5,
            );
            let moved = f64::from(middle.rect.x - WORK.x) / f64::from(FLOAT.x - WORK.x);
            assert!(
                moved > 0.75,
                "ease-out covers most of the path by half time, got {moved:.3}"
            );
        }
    }

    #[test]
    fn smooth_maximize_expands_monotonically_to_the_work_area() {
        let mut last_width = FLOAT.width;
        for step in 0..=100 {
            let frame = transition_frame(
                WindowAnimation::Smooth,
                TransitionKind::Maximize,
                false,
                FLOAT,
                WORK,
                1.0,
                1.0,
                f64::from(step) / 100.0,
            );
            assert!(frame.rect.width >= last_width);
            assert!(frame.rect.width <= WORK.width);
            assert!(frame.alpha >= 0.0 && frame.alpha <= 1.0);
            last_width = frame.rect.width;
        }
        let end = transition_frame(
            WindowAnimation::Smooth,
            TransitionKind::Maximize,
            false,
            FLOAT,
            WORK,
            1.0,
            1.0,
            1.0,
        );
        assert_eq!(end.rect, WORK);
    }

    #[test]
    fn bouncy_maximize_dips_then_expands_to_the_work_area() {
        let duration = transition_duration(WindowAnimation::Bouncy, TransitionKind::Maximize, false);
        assert_eq!(duration, MAXIMIZE_SMOOTH + BOUNCY_ANTICIPATION);
        let split = BOUNCY_ANTICIPATION.as_secs_f64() / duration.as_secs_f64();
        let mut min_width = FLOAT.width;
        for step in 0..=200 {
            let t = split * f64::from(step) / 200.0;
            let frame = transition_frame(
                WindowAnimation::Bouncy,
                TransitionKind::Maximize,
                false,
                FLOAT,
                WORK,
                1.0,
                1.0,
                t,
            );
            min_width = min_width.min(frame.rect.width);
            assert!(frame.alpha >= 0.0 && frame.alpha <= 1.0);
        }
        let ratio = f64::from(min_width) / f64::from(FLOAT.width);
        assert!(
            (1.0 - ratio) >= 0.02 - 1e-3 && (1.0 - ratio) <= 0.03 + 1e-3,
            "dip {:.3}% is outside the 2-3% spec",
            (1.0 - ratio) * 100.0
        );
        let after_dip = transition_frame(
            WindowAnimation::Bouncy,
            TransitionKind::Maximize,
            false,
            FLOAT,
            WORK,
            1.0,
            1.0,
            split * 1.5,
        );
        assert!(after_dip.rect.width > min_width);
        let end = transition_frame(
            WindowAnimation::Bouncy,
            TransitionKind::Maximize,
            false,
            FLOAT,
            WORK,
            1.0,
            1.0,
            1.0,
        );
        assert_eq!(end.rect, WORK);
    }

    #[test]
    fn smooth_and_bouncy_minimize_shrink_and_fade_to_the_target() {
        for style in [WindowAnimation::Smooth, WindowAnimation::Bouncy] {
            let start = transition_frame(
                style,
                TransitionKind::Minimize,
                false,
                FLOAT,
                SLOT,
                1.0,
                0.0,
                0.0,
            );
            assert_eq!(start.rect, FLOAT);
            assert_eq!(start.alpha, 1.0);
            let end = transition_frame(
                style,
                TransitionKind::Minimize,
                false,
                FLOAT,
                SLOT,
                1.0,
                0.0,
                1.0,
            );
            assert_eq!(end.rect, SLOT);
            assert_eq!(end.alpha, 0.0);
        }

        // Bouncy swells outward in place before shrinking.
        let duration = transition_duration(WindowAnimation::Bouncy, TransitionKind::Minimize, false);
        let split = BOUNCY_ANTICIPATION.as_secs_f64() / duration.as_secs_f64();
        let mut max_width = FLOAT.width;
        for step in 0..=100 {
            let t = split * f64::from(step) / 100.0;
            let frame = transition_frame(
                WindowAnimation::Bouncy,
                TransitionKind::Minimize,
                false,
                FLOAT,
                SLOT,
                1.0,
                0.0,
                t,
            );
            max_width = max_width.max(frame.rect.width);
            assert_eq!(frame.alpha, 1.0, "swell keeps full opacity");
        }
        let ratio = f64::from(max_width) / f64::from(FLOAT.width);
        assert!(
            (ratio - 1.0) >= 0.02 - 1e-3 && (ratio - 1.0) <= 0.03 + 1e-3,
            "swell {:.3}% is outside the 2-3% spec",
            (ratio - 1.0) * 100.0
        );
        let mid = transition_frame(
            WindowAnimation::Bouncy,
            TransitionKind::Minimize,
            false,
            FLOAT,
            SLOT,
            1.0,
            0.0,
            split + (1.0 - split) * 0.5,
        );
        assert!(mid.rect.width < FLOAT.width);
        assert!(mid.alpha < 1.0 && mid.alpha > 0.0);
    }

    #[test]
    fn restore_reverses_the_minimize_path_for_both_styles() {
        for style in [WindowAnimation::Smooth, WindowAnimation::Bouncy] {
            for step in 0..=20 {
                let t = f64::from(step) / 20.0;
                let minimize = transition_frame(
                    style,
                    TransitionKind::Minimize,
                    false,
                    FLOAT,
                    SLOT,
                    1.0,
                    0.0,
                    t,
                );
                let restore = transition_frame(
                    style,
                    TransitionKind::Restore,
                    false,
                    SLOT,
                    FLOAT,
                    0.0,
                    1.0,
                    1.0 - t,
                );
                assert_eq!(restore.rect, minimize.rect, "rect mismatch at t={t}");
                assert!(
                    (restore.alpha - minimize.alpha).abs() <= f32::EPSILON,
                    "alpha mismatch at t={t}"
                );
            }
            let start = transition_frame(
                style,
                TransitionKind::Restore,
                false,
                SLOT,
                FLOAT,
                0.0,
                1.0,
                0.0,
            );
            assert_eq!(start.rect, SLOT);
            assert_eq!(start.alpha, 0.0);
            let end = transition_frame(
                style,
                TransitionKind::Restore,
                false,
                SLOT,
                FLOAT,
                0.0,
                1.0,
                1.0,
            );
            assert_eq!(end.rect, FLOAT);
            assert_eq!(end.alpha, 1.0);
        }
    }

    #[test]
    fn off_and_reduced_motion_land_instantly_without_anticipation() {
        for style in STYLES {
            let duration = transition_duration(style, TransitionKind::Maximize, true);
            assert_eq!(duration, Duration::ZERO);
            for kind in [
                TransitionKind::Maximize,
                TransitionKind::Unmaximize,
                TransitionKind::Minimize,
                TransitionKind::Restore,
            ] {
                for t in [0.0, 0.1, 0.5, 1.0] {
                    let frame = transition_frame(
                        style,
                        kind,
                        true,
                        FLOAT,
                        WORK,
                        0.2,
                        1.0,
                        t,
                    );
                    assert_eq!(frame.rect, WORK, "reduced motion jumps to the end");
                    assert_eq!(frame.alpha, 1.0);
                }
            }
        }
        assert_eq!(
            transition_duration(WindowAnimation::Off, TransitionKind::Maximize, false),
            Duration::ZERO
        );
        assert_eq!(
            transition_duration(WindowAnimation::Off, TransitionKind::Minimize, false),
            Duration::ZERO
        );
        assert_eq!(
            transition_frame(
                WindowAnimation::Off,
                TransitionKind::Minimize,
                false,
                FLOAT,
                SLOT,
                1.0,
                0.0,
                0.0
            ),
            GeometryFrame {
                rect: SLOT,
                alpha: 0.0
            }
        );
    }

    #[test]
    fn retargeting_starts_from_the_visible_interpolated_geometry() {
        let now = Instant::now();
        let first = GeometryTransition::start(
            WindowAnimation::Smooth,
            TransitionKind::Maximize,
            false,
            FLOAT,
            WORK,
            1.0,
            1.0,
            now,
        )
        .expect("smooth maximize runs");
        let middle = first.frame(now + first.duration() / 2);
        assert_ne!(middle.rect, FLOAT);
        assert_ne!(middle.rect, WORK);
        let second = GeometryTransition::start(
            WindowAnimation::Smooth,
            TransitionKind::Minimize,
            false,
            middle.rect,
            SLOT,
            middle.alpha,
            0.0,
            now + first.duration() / 2,
        )
        .expect("minimize runs");
        let second_start = second.frame(now + first.duration() / 2);
        assert_eq!(second_start.rect, middle.rect, "no snap on retarget");
        assert_eq!(second_start.alpha, middle.alpha);
        assert!(second.finished(now + first.duration() / 2 + second.duration()));
    }

    #[test]
    fn mapping_a_rect_through_a_transition_preserves_relative_geometry() {
        let mapped = map_rect(Rect::new(200, 150, 400, 260), FLOAT, WORK);
        assert_eq!(map_rect(FLOAT, FLOAT, WORK), WORK);
        let fraction_x = f64::from(mapped.x - WORK.x) / f64::from(WORK.width);
        let expected =
            f64::from(200 - FLOAT.x) / f64::from(FLOAT.width);
        assert!((fraction_x - expected).abs() < 1e-3);
        // Degenerate inputs stay finite instead of producing NaN rects.
        assert_eq!(
            map_rect(Rect::new(1, 2, 3, 4), Rect::new(0, 0, 0, 0), WORK),
            Rect::new(1, 2, 3, 4)
        );
    }

    #[test]
    fn minimize_target_sits_on_the_panel_edge_under_the_window() {
        let work = Rect::new(0, 0, 1280, 1040);
        let output = (1280, 1080);
        let window = Rect::new(900, 100, 300, 400);
        let target = minimize_target_rect(window, work, output);
        assert_eq!(target.width, 40);
        assert_eq!(target.height, 4);
        let center_x = target.x + target.width / 2;
        assert!((900..=1200).contains(&center_x));
        assert!(center_x <= work.right() - target.width / 2);
        assert!(
            target.y >= work.bottom() && target.bottom() <= 1080,
            "slot sits inside the bottom panel strip: {target:?}"
        );
        // With no panel the slot hugs the bottom edge of the work area.
        let no_panel = minimize_target_rect(window, work, (1280, 1040));
        assert!(no_panel.bottom() <= work.bottom());
        assert!(no_panel.y >= work.bottom() - no_panel.height);
    }

    #[test]
    fn geometry_transition_handles_hostile_progress() {
        for style in STYLES {
            for kind in [
                TransitionKind::Maximize,
                TransitionKind::Unmaximize,
                TransitionKind::Minimize,
                TransitionKind::Restore,
            ] {
                for t in [f64::NAN, f64::INFINITY, -3.0, 9.0] {
                    let frame = transition_frame(
                        style,
                        kind,
                        false,
                        FLOAT,
                        WORK,
                        0.5,
                        0.5,
                        t,
                    );
                    assert!(frame.rect.width >= 1 && frame.rect.height >= 1);
                    assert!((0.0..=1.0).contains(&frame.alpha));
                }
            }
        }
    }

    #[test]
    fn launch_card_gates_for_200ms_and_fades_in() {
        assert!(!launch_card_visible(Duration::from_millis(199)));
        assert_eq!(launch_card_alpha(Duration::from_millis(199), true), 0.0);
        assert!(launch_card_visible(Duration::from_millis(200)));
        assert!(launch_card_alpha(Duration::from_millis(200), true) < 0.05);
        assert_eq!(
            launch_card_alpha(Duration::from_millis(200), false),
            1.0,
            "motion off shows the static card immediately at the gate"
        );
        let settled = Duration::from_millis(200) + LAUNCH_APPEAR_DURATION;
        assert_eq!(launch_card_alpha(settled, true), 1.0);
    }

    #[test]
    fn launch_pill_is_static_when_motion_is_off() {
        let static_offset = launch_pill_offset(0.0, false);
        let static_quarter = launch_pill_offset(0.25, false);
        assert_eq!(static_offset, static_quarter);
        let travel = f64::from(LAUNCH_PILL_TRACK_WIDTH - LAUNCH_PILL_INDICATOR_WIDTH);
        assert!((static_offset - travel * 0.5).abs() < 1e-9);
        assert_eq!(launch_pill_offset(0.0, true), 0.0);
        assert!((launch_pill_offset(0.5, true) - travel).abs() < 1e-9);
        let quarter = launch_pill_offset(0.25, true);
        assert!((quarter - travel * 0.5).abs() < 1e-9);
        for phase in [0.0, 0.1, 0.25, 0.5, 0.9, 1.3] {
            let moving = launch_pill_offset(phase, true);
            assert!((0.0..=travel).contains(&moving));
        }
    }

    #[test]
    fn launch_morph_endpoints_and_window_fade() {
        let start = Instant::now();
        let from = Rect::new(892, 490, LAUNCH_CARD_WIDTH, LAUNCH_CARD_HEIGHT);
        let to = Rect::new(320, 180, 800, 520);
        let morph = LaunchMorph::start(WindowAnimation::Smooth, false, from, to, start)
            .expect("smooth morphs");
        let first = morph.frame(start);
        assert_eq!(first.rect, from);
        assert_eq!(first.background_alpha, 1.0);
        assert_eq!(first.content_alpha, 1.0);
        assert_eq!(first.window_alpha, 0.0);
        let end_at = start + LAUNCH_MORPH_DURATION;
        assert!(morph.finished(end_at));
        let last = morph.frame(end_at);
        assert_eq!(last.rect, to);
        assert_eq!(last.background_alpha, 0.0);
        assert_eq!(last.content_alpha, 0.0);
        assert_eq!(last.window_alpha, 1.0);
        assert_eq!(launch_window_alpha(WindowAnimation::Smooth, false, start, end_at), 1.0);
        assert!(LAUNCH_MORPH_DURATION.as_millis() >= 150);
        assert!(LAUNCH_MORPH_DURATION.as_millis() <= 200);
    }

    #[test]
    fn launch_morph_is_instant_with_animation_off_or_reduced_motion() {
        let start = Instant::now();
        let from = Rect::new(0, 0, LAUNCH_CARD_WIDTH, LAUNCH_CARD_HEIGHT);
        let to = Rect::new(100, 100, 500, 400);
        assert!(
            LaunchMorph::start(WindowAnimation::Off, false, from, to, start).is_none(),
            "animation off skips the morph timer"
        );
        assert!(LaunchMorph::start(WindowAnimation::Smooth, true, from, to, start).is_none());
        assert_eq!(
            launch_window_alpha(WindowAnimation::Off, false, start, start),
            1.0
        );
    }
}
