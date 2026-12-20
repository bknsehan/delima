//! Pointer-constraint policy (`zwp_pointer_constraints_v1`) and pure tests.
//!
//! Games request either a confined pointer (clamped to a region of the
//! surface) or a locked pointer (the visible cursor stays pinned while
//! `zwp_relative_pointer_v1` delivers raw deltas). The compositor must never
//! let a client trap the user, so every compositor-owned transition that
//! takes control of the pointer (focus loss, shell overlay, move/resize grab,
//! Super/Alt chord, exit/VT shortcut) releases the active constraint first.
use smithay::utils::{Logical, Point, Rectangle};
use smithay::wayland::compositor::{RectangleKind, RegionAttributes};

/// Which constraint a client holds on the pointer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConstraintKind {
    /// Pointer position is pinned; relative motion keeps flowing to the client.
    Locked,
    /// Pointer is clamped to the constraint region.
    Confined,
}

/// Why pointer constraints are suspended right now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConstraintBlock {
    /// The compositor owns an interactive move/resize grab.
    Grab,
    /// A shell overlay/tray/side panel layer is open.
    ShellOverlay,
    /// A compositor chord (Super/Alt) is held.
    HotkeyChord,
}

/// Returns the reason constraints must stay inactive, if any.
///
/// Order matters only for tests and logs; any reason blocks activation and
/// releases an already-active constraint.
#[must_use]
pub fn block_reason(
    grab_active: bool,
    shell_overlay: bool,
    hotkey_chord_held: bool,
) -> Option<ConstraintBlock> {
    if grab_active {
        Some(ConstraintBlock::Grab)
    } else if shell_overlay {
        Some(ConstraintBlock::ShellOverlay)
    } else if hotkey_chord_held {
        Some(ConstraintBlock::HotkeyChord)
    } else {
        None
    }
}

/// Clamps `local` into `region` (or the surface rectangle when no explicit
/// region was set).
///
/// Point containment follows the protocol's ordered add/subtract list; the
/// clamped result is the nearest point of the bounding add-rectangle, so a
/// pointer dragged past the edge of a confined surface stops on the edge.
#[must_use]
pub fn confine_local(
    local: Point<f64, Logical>,
    region: Option<&RegionAttributes>,
    surface_size: (i32, i32),
) -> Point<f64, Logical> {
    match region {
        Some(region) => {
            if region.contains((local.x.floor() as i32, local.y.floor() as i32)) {
                return local;
            }
            let mut best: Option<Point<f64, Logical>> = None;
            let mut best_distance = f64::INFINITY;
            for (kind, rect) in &region.rects {
                if !matches!(kind, RectangleKind::Add) || rect.size.w <= 0 || rect.size.h <= 0 {
                    continue;
                }
                let candidate = clamp_to_rect(local, *rect);
                let distance = (candidate.x - local.x).powi(2) + (candidate.y - local.y).powi(2);
                if distance < best_distance {
                    best_distance = distance;
                    best = Some(candidate);
                }
            }
            best.unwrap_or(local)
        }
        None => clamp_to_rect(
            local,
            Rectangle::<i32, Logical>::new(
                Point::from((0, 0)),
                smithay::utils::Size::from((surface_size.0.max(1), surface_size.1.max(1))),
            ),
        ),
    }
}

fn clamp_to_rect(local: Point<f64, Logical>, rect: Rectangle<i32, Logical>) -> Point<f64, Logical> {
    let min_x = f64::from(rect.loc.x);
    let min_y = f64::from(rect.loc.y);
    let max_x = f64::from(rect.loc.x + rect.size.w);
    let max_y = f64::from(rect.loc.y + rect.size.h);
    Point::from((local.x.clamp(min_x, max_x), local.y.clamp(min_y, max_y)))
}

/// Whether `local` lies inside the constraint region.
///
/// `None` means the whole surface is the constraint region, matching the
/// protocol's default when no `wl_region` is passed.
#[must_use]
pub fn inside_region(
    local: Point<f64, Logical>,
    region: Option<&RegionAttributes>,
    surface_size: (i32, i32),
) -> bool {
    match region {
        Some(region) => region.contains((local.x.floor() as i32, local.y.floor() as i32)),
        None => {
            let w = surface_size.0.max(1);
            let h = surface_size.1.max(1);
            local.x >= 0.0 && local.y >= 0.0 && local.x < f64::from(w) && local.y < f64::from(h)
        }
    }
}

/// Decides whether a motion may activate a constraint.
#[must_use]
pub fn should_activate(blocked: bool, focused: bool, inside: bool) -> bool {
    !blocked && focused && inside
}

/// Result of applying the active constraint policy to one pointer motion.
#[derive(Clone, Copy, Debug)]
pub struct ResolvedMotion {
    /// Location the visual pointer and `wl_pointer.motion` should use.
    pub location: Point<f64, Logical>,
    /// True while a locked constraint keeps the visual pointer pinned.
    pub locked: bool,
    /// True when relative deltas must still reach the focused client.
    pub relative: bool,
}

/// Resolves one pointer motion against the active constraint.
///
/// - Locked: the pinned visual location wins; relative deltas stay enabled.
/// - Confined: the requested location is clamped into the region.
/// - No active constraint: the requested location passes through unchanged.
#[must_use]
pub fn resolve_motion(
    active: Option<ConstraintKind>,
    requested: Point<f64, Logical>,
    pinned: Point<f64, Logical>,
    origin: Point<f64, Logical>,
    region: Option<&RegionAttributes>,
    surface_size: (i32, i32),
) -> ResolvedMotion {
    match active {
        Some(ConstraintKind::Locked) => ResolvedMotion {
            location: pinned,
            locked: true,
            relative: true,
        },
        Some(ConstraintKind::Confined) => {
            let local = Point::from((requested.x - origin.x, requested.y - origin.y));
            let confined = confine_local(local, region, surface_size);
            ResolvedMotion {
                location: Point::from((origin.x + confined.x, origin.y + confined.y)),
                locked: false,
                relative: true,
            }
        }
        None => ResolvedMotion {
            location: requested,
            locked: false,
            relative: false,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::utils::Size;

    fn rect(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Logical> {
        Rectangle::new(Point::from((x, y)), Size::from((w, h)))
    }

    fn region_add(rects: &[Rectangle<i32, Logical>]) -> RegionAttributes {
        RegionAttributes {
            rects: rects.iter().map(|r| (RectangleKind::Add, *r)).collect(),
        }
    }

    fn pt(x: f64, y: f64) -> Point<f64, Logical> {
        Point::from((x, y))
    }

    #[test]
    fn confinement_clamps_to_region_bounds() {
        let region = region_add(&[rect(10, 10, 100, 50)]);
        let origin = pt(100.0, 100.0);
        // Dragged far past the right/bottom edge.
        let resolved = resolve_motion(
            Some(ConstraintKind::Confined),
            pt(500.0, 400.0),
            pt(0.0, 0.0),
            origin,
            Some(&region),
            (200, 200),
        );
        assert_eq!(resolved.location, pt(210.0, 160.0));
        assert!(!resolved.locked);
        assert!(resolved.relative);

        // Inside the region is untouched.
        let inside = resolve_motion(
            Some(ConstraintKind::Confined),
            pt(150.0, 120.0),
            pt(0.0, 0.0),
            origin,
            Some(&region),
            (200, 200),
        );
        assert_eq!(inside.location, pt(150.0, 120.0));
    }

    #[test]
    fn confinement_without_region_clamps_to_surface() {
        let resolved = resolve_motion(
            Some(ConstraintKind::Confined),
            pt(-40.0, 300.0),
            pt(0.0, 0.0),
            pt(10.0, 20.0),
            None,
            (320, 200),
        );
        assert_eq!(resolved.location, pt(10.0, 220.0));
    }

    #[test]
    fn confinement_respects_the_union_of_added_rects() {
        let region = region_add(&[rect(0, 0, 10, 10), rect(50, 50, 10, 10)]);
        // Between the two islands clamps into the merged bounding box.
        let resolved = resolve_motion(
            Some(ConstraintKind::Confined),
            pt(25.0, 25.0),
            pt(0.0, 0.0),
            pt(0.0, 0.0),
            Some(&region),
            (100, 100),
        );
        assert_eq!(resolved.location, pt(10.0, 10.0));
        assert!(inside_region(pt(5.0, 5.0), Some(&region), (100, 100)));
        assert!(inside_region(pt(55.0, 55.0), Some(&region), (100, 100)));
        assert!(!inside_region(pt(25.0, 25.0), Some(&region), (100, 100)));
    }

    #[test]
    fn locked_pointer_keeps_visual_pin_and_relative_alive() {
        let pinned = pt(640.0, 360.0);
        let resolved = resolve_motion(
            Some(ConstraintKind::Locked),
            pt(900.0, 120.0),
            pinned,
            pt(0.0, 0.0),
            None,
            (1280, 720),
        );
        assert_eq!(resolved.location, pinned);
        assert!(resolved.locked);
        assert!(resolved.relative);
    }

    #[test]
    fn unconstrained_motion_passes_through() {
        let resolved = resolve_motion(
            None,
            pt(5.0, 6.0),
            pt(0.0, 0.0),
            pt(0.0, 0.0),
            None,
            (100, 100),
        );
        assert_eq!(resolved.location, pt(5.0, 6.0));
        assert!(!resolved.locked);
        assert!(!resolved.relative);
    }

    #[test]
    fn activation_requires_focus_inside_and_no_block() {
        assert!(should_activate(false, true, true));
        assert!(!should_activate(true, true, true));
        assert!(!should_activate(false, false, true));
        assert!(!should_activate(false, true, false));
        assert_eq!(block_reason(true, true, true), Some(ConstraintBlock::Grab));
        assert_eq!(
            block_reason(false, true, true),
            Some(ConstraintBlock::ShellOverlay)
        );
        assert_eq!(
            block_reason(false, false, true),
            Some(ConstraintBlock::HotkeyChord)
        );
        assert_eq!(block_reason(false, false, false), None);
    }
}
