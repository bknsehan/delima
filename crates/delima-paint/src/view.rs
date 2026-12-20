//! Pan/zoom coordinate transform for the paint canvas.
//!
//! Document space is continuous pixels with the origin at the top-left and
//! pixel centers at `(px + 0.5, py + 0.5)`. Screen space is widget-local
//! logical pixels. No rounding happens here: pointer positions become
//! continuous `StrokeSample` coordinates directly.

/// Smallest zoom factor.
pub const MIN_SCALE: f64 = 0.05;
/// Largest zoom factor.
pub const MAX_SCALE: f64 = 32.0;
/// Multiplicative zoom step for buttons and keyboard shortcuts.
pub const ZOOM_STEP: f64 = 1.25;
/// Preferred canvas margin when fitting.
pub const FIT_MARGIN: f64 = 24.0;

/// Clamps a zoom scale to the supported range.
#[must_use]
pub fn clamp_scale(scale: f64) -> f64 {
    if scale.is_finite() {
        scale.clamp(MIN_SCALE, MAX_SCALE)
    } else {
        1.0
    }
}

/// Maps continuous document pixels to widget-local screen coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ViewTransform {
    /// Screen x of the document origin.
    pub origin_x: f64,
    /// Screen y of the document origin.
    pub origin_y: f64,
    /// Screen pixels per document pixel.
    pub scale: f64,
}

impl ViewTransform {
    /// Builds a transform at `(origin_x, origin_y)` with a clamped scale.
    #[must_use]
    pub fn new(origin_x: f64, origin_y: f64, scale: f64) -> Self {
        Self {
            origin_x: if origin_x.is_finite() { origin_x } else { 0.0 },
            origin_y: if origin_y.is_finite() { origin_y } else { 0.0 },
            scale: clamp_scale(scale),
        }
    }

    /// Fits `doc_w` × `doc_h` centered inside the viewport with a margin.
    #[must_use]
    pub fn fit(viewport_w: f64, viewport_h: f64, doc_w: f64, doc_h: f64) -> Self {
        let viewport_w = viewport_w.max(1.0);
        let viewport_h = viewport_h.max(1.0);
        let doc_w = doc_w.max(1.0);
        let doc_h = doc_h.max(1.0);
        let margin = FIT_MARGIN.min(viewport_w.min(viewport_h) * 0.1);
        let available_w = (viewport_w - margin * 2.0).max(1.0);
        let available_h = (viewport_h - margin * 2.0).max(1.0);
        let scale = clamp_scale((available_w / doc_w).min(available_h / doc_h));
        let drawn_w = doc_w * scale;
        let drawn_h = doc_h * scale;
        Self {
            origin_x: (viewport_w - drawn_w) / 2.0,
            origin_y: (viewport_h - drawn_h) / 2.0,
            scale,
        }
    }

    /// Maps a document point to widget-local screen coordinates.
    #[must_use]
    pub fn doc_to_screen(&self, doc_x: f64, doc_y: f64) -> (f64, f64) {
        (
            self.origin_x + doc_x * self.scale,
            self.origin_y + doc_y * self.scale,
        )
    }

    /// Maps widget-local screen coordinates to continuous document pixels.
    #[must_use]
    pub fn screen_to_doc(&self, screen_x: f64, screen_y: f64) -> (f64, f64) {
        (
            (screen_x - self.origin_x) / self.scale,
            (screen_y - self.origin_y) / self.scale,
        )
    }

    /// Maps a document rectangle to a widget-local screen rectangle.
    #[must_use]
    pub fn doc_rect_to_screen(&self, x: f64, y: f64, w: f64, h: f64) -> (f64, f64, f64, f64) {
        let (sx, sy) = self.doc_to_screen(x, y);
        (sx, sy, w * self.scale, h * self.scale)
    }

    /// Zooms by `factor` around the widget point `(screen_x, screen_y)`.
    #[must_use]
    pub fn zoom_at(self, screen_x: f64, screen_y: f64, factor: f64) -> Self {
        if !factor.is_finite() || factor <= 0.0 {
            return self;
        }
        let new_scale = clamp_scale(self.scale * factor);
        if (new_scale - self.scale).abs() < 1.0e-12 {
            return self;
        }
        let ratio = new_scale / self.scale;
        Self {
            origin_x: screen_x - (screen_x - self.origin_x) * ratio,
            origin_y: screen_y - (screen_y - self.origin_y) * ratio,
            scale: new_scale,
        }
    }

    /// Pans by a screen-space delta.
    #[must_use]
    pub fn pan_by(self, dx: f64, dy: f64) -> Self {
        if !dx.is_finite() || !dy.is_finite() {
            return self;
        }
        Self {
            origin_x: self.origin_x + dx,
            origin_y: self.origin_y + dy,
            scale: self.scale,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_centres_and_keeps_aspect() {
        let view = ViewTransform::fit(900.0, 600.0, 1024.0, 640.0);
        let (w, h) = (1024.0 * view.scale, 640.0 * view.scale);
        assert!((w - 852.0).abs() < 1.0e-6);
        assert!((view.origin_x - 24.0).abs() < 1.0e-6);
        assert!((view.origin_y - (600.0 - h) / 2.0).abs() < 1.0e-6);
    }

    #[test]
    fn screen_doc_round_trip_is_continuous() {
        let view = ViewTransform::new(30.0, 20.0, 1.5);
        let (sx, sy) = view.doc_to_screen(10.5, 20.25);
        assert_eq!(view.screen_to_doc(sx, sy), (10.5, 20.25));
        // A pixel centre maps back to the centre, not a rounded pixel index.
        let (doc_x, doc_y) = view.screen_to_doc(view.origin_x + 10.5 * view.scale, view.origin_y + 20.5 * view.scale);
        assert!((doc_x - 10.5).abs() < 1.0e-9);
        assert!((doc_y - 20.5).abs() < 1.0e-9);
    }

    #[test]
    fn zoom_keeps_point_under_cursor_fixed_and_clamps() {
        let view = ViewTransform::new(10.0, 20.0, 1.0);
        let anchor = (200.0, 150.0);
        let before = view.screen_to_doc(anchor.0, anchor.1);
        let zoomed = view.zoom_at(anchor.0, anchor.1, 2.0);
        let after = zoomed.screen_to_doc(anchor.0, anchor.1);
        assert!((before.0 - after.0).abs() < 1.0e-9);
        assert!((before.1 - after.1).abs() < 1.0e-9);
        assert_eq!(zoomed.scale, 2.0);
        let clamped = view.zoom_at(anchor.0, anchor.1, 1.0e9);
        assert_eq!(clamped.scale, MAX_SCALE);
        let tiny = view.zoom_at(anchor.0, anchor.1, 1.0e-9);
        assert_eq!(tiny.scale, MIN_SCALE);
    }

    #[test]
    fn pan_moves_origin_in_screen_space() {
        let view = ViewTransform::new(5.0, 6.0, 2.0).pan_by(10.0, -4.0);
        assert_eq!(view.origin_x, 15.0);
        assert_eq!(view.origin_y, 2.0);
        assert_eq!(view.doc_to_screen(1.0, 1.0), (17.0, 4.0));
    }
}
