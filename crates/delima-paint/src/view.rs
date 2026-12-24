//! Pan/zoom/rotate/mirror coordinate transform for the paint canvas.
//!
//! Document space is continuous pixels with the origin at the top-left and
//! pixel centers at `(px + 0.5, py + 0.5)`. Screen space is widget-local
//! logical pixels. No rounding happens here: pointer positions become
//! continuous `StrokeSample` coordinates directly.
//!
//! Rotation and mirroring are applied around the document center, so a point
//! under a stationary pointer stays under that pointer while the view turns.
//! That is what lets a held stylus trace a circle when the view is rotated.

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

/// Wraps an angle in radians into `[-pi, pi]`.
#[must_use]
pub fn wrap_angle(mut angle: f64) -> f64 {
    if !angle.is_finite() {
        return 0.0;
    }
    let tau = std::f64::consts::TAU;
    while angle > std::f64::consts::PI {
        angle -= tau;
    }
    while angle < -std::f64::consts::PI {
        angle += tau;
    }
    angle
}

/// Maps continuous document pixels to widget-local screen coordinates.
///
/// `origin_x`/`origin_y` are where the unrotated document top-left lands on
/// screen. Rotation and mirroring pivot on the document center, which is
/// derived from `doc_w`/`doc_h` and `scale`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ViewTransform {
    /// Screen x of the unrotated document origin.
    pub origin_x: f64,
    /// Screen y of the unrotated document origin.
    pub origin_y: f64,
    /// Screen pixels per document pixel.
    pub scale: f64,
    /// Document width in document pixels.
    pub doc_w: f64,
    /// Document height in document pixels.
    pub doc_h: f64,
    /// View rotation in radians around the document center.
    pub rotation: f64,
    /// Horizontal mirror around the document center.
    pub mirror: bool,
}

impl ViewTransform {
    /// Builds a transform at `(origin_x, origin_y)` with a clamped scale.
    ///
    /// The document size is zero, which makes the origin itself the pivot;
    /// use [`ViewTransform::with_doc_size`] when rotation or mirroring is
    /// needed around a real document center.
    #[must_use]
    pub fn new(origin_x: f64, origin_y: f64, scale: f64) -> Self {
        Self {
            origin_x: if origin_x.is_finite() { origin_x } else { 0.0 },
            origin_y: if origin_y.is_finite() { origin_y } else { 0.0 },
            scale: clamp_scale(scale),
            doc_w: 0.0,
            doc_h: 0.0,
            rotation: 0.0,
            mirror: false,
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
            doc_w,
            doc_h,
            rotation: 0.0,
            mirror: false,
        }
    }

    /// Sets the document dimensions used for the rotation/mirror pivot.
    #[must_use]
    pub fn with_doc_size(mut self, doc_w: f64, doc_h: f64) -> Self {
        self.doc_w = doc_w.max(0.0);
        self.doc_h = doc_h.max(0.0);
        self
    }

    /// Sets the view rotation in radians.
    #[must_use]
    pub fn with_rotation(mut self, rotation: f64) -> Self {
        self.rotation = wrap_angle(rotation);
        self
    }

    /// Sets horizontal mirroring.
    #[must_use]
    pub fn with_mirror(mut self, mirror: bool) -> Self {
        self.mirror = mirror;
        self
    }

    /// Screen position of the document center.
    #[must_use]
    pub fn center_on_screen(&self) -> (f64, f64) {
        (
            self.origin_x + self.doc_w * 0.5 * self.scale,
            self.origin_y + self.doc_h * 0.5 * self.scale,
        )
    }

    /// Maps a document point to widget-local screen coordinates.
    #[must_use]
    pub fn doc_to_screen(&self, doc_x: f64, doc_y: f64) -> (f64, f64) {
        let (cx, cy) = self.center_on_screen();
        let mirror = if self.mirror { -1.0 } else { 1.0 };
        let dx = (doc_x - self.doc_w * 0.5) * self.scale * mirror;
        let dy = (doc_y - self.doc_h * 0.5) * self.scale;
        let (sin_r, cos_r) = self.rotation.sin_cos();
        (cx + dx * cos_r - dy * sin_r, cy + dx * sin_r + dy * cos_r)
    }

    /// Maps widget-local screen coordinates to continuous document pixels.
    #[must_use]
    pub fn screen_to_doc(&self, screen_x: f64, screen_y: f64) -> (f64, f64) {
        let (cx, cy) = self.center_on_screen();
        let px = screen_x - cx;
        let py = screen_y - cy;
        let (sin_r, cos_r) = self.rotation.sin_cos();
        let rx = px * cos_r + py * sin_r;
        let ry = -px * sin_r + py * cos_r;
        let mirror = if self.mirror { -1.0 } else { 1.0 };
        (
            rx / (self.scale * mirror) + self.doc_w * 0.5,
            ry / self.scale + self.doc_h * 0.5,
        )
    }

    /// Axis-aligned screen bounding box of a document rectangle.
    #[must_use]
    pub fn doc_rect_to_screen(&self, x: f64, y: f64, w: f64, h: f64) -> (f64, f64, f64, f64) {
        let corners = [
            self.doc_to_screen(x, y),
            self.doc_to_screen(x + w, y),
            self.doc_to_screen(x + w, y + h),
            self.doc_to_screen(x, y + h),
        ];
        let mut min_x = f64::INFINITY;
        let mut min_y = f64::INFINITY;
        let mut max_x = f64::NEG_INFINITY;
        let mut max_y = f64::NEG_INFINITY;
        for (sx, sy) in corners {
            min_x = min_x.min(sx);
            min_y = min_y.min(sy);
            max_x = max_x.max(sx);
            max_y = max_y.max(sy);
        }
        (min_x, min_y, max_x - min_x, max_y - min_y)
    }

    /// Zooms by `factor` around the widget point `(screen_x, screen_y)`.
    ///
    /// The document point under the anchor stays fixed even when the view is
    /// rotated or mirrored.
    #[must_use]
    pub fn zoom_at(self, screen_x: f64, screen_y: f64, factor: f64) -> Self {
        if !factor.is_finite() || factor <= 0.0 {
            return self;
        }
        let new_scale = clamp_scale(self.scale * factor);
        if (new_scale - self.scale).abs() < 1.0e-12 {
            return self;
        }
        let (doc_x, doc_y) = self.screen_to_doc(screen_x, screen_y);
        let mirror = if self.mirror { -1.0 } else { 1.0 };
        let dx = (doc_x - self.doc_w * 0.5) * new_scale * mirror;
        let dy = (doc_y - self.doc_h * 0.5) * new_scale;
        let (sin_r, cos_r) = self.rotation.sin_cos();
        let center_x = screen_x - (dx * cos_r - dy * sin_r);
        let center_y = screen_y - (dx * sin_r + dy * cos_r);
        Self {
            origin_x: center_x - self.doc_w * 0.5 * new_scale,
            origin_y: center_y - self.doc_h * 0.5 * new_scale,
            scale: new_scale,
            ..self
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
            ..self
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

    #[test]
    fn rotation_and_mirror_round_trip_around_document_center() {
        let view = ViewTransform::fit(900.0, 600.0, 400.0, 200.0)
            .with_rotation(0.7)
            .with_mirror(true);
        let center = view.doc_to_screen(200.0, 100.0);
        assert!((center.0 - 450.0).abs() < 1.0e-6);
        assert!((center.1 - 300.0).abs() < 1.0e-6);
        for &(x, y) in &[(0.0, 0.0), (123.5, 45.25), (400.0, 200.0)] {
            let (sx, sy) = view.doc_to_screen(x, y);
            let (rx, ry) = view.screen_to_doc(sx, sy);
            assert!((rx - x).abs() < 1.0e-9, "{rx} != {x}");
            assert!((ry - y).abs() < 1.0e-9, "{ry} != {y}");
        }
    }

    #[test]
    fn zoom_anchor_stays_fixed_under_rotation_and_mirror() {
        let view = ViewTransform::fit(900.0, 600.0, 400.0, 200.0)
            .with_rotation(-0.9)
            .with_mirror(true);
        let anchor = (310.0, 240.0);
        let before = view.screen_to_doc(anchor.0, anchor.1);
        let zoomed = view.zoom_at(anchor.0, anchor.1, 1.8);
        let after = zoomed.screen_to_doc(anchor.0, anchor.1);
        assert!((before.0 - after.0).abs() < 1.0e-9);
        assert!((before.1 - after.1).abs() < 1.0e-9);
        assert_eq!(zoomed.rotation, view.rotation);
        assert_eq!(zoomed.mirror, view.mirror);
    }

    #[test]
    fn stationary_pointer_traces_circle_when_view_rotates() {
        let view = ViewTransform::fit(900.0, 600.0, 400.0, 200.0);
        let pointer = (600.0, 250.0);
        let (x0, y0) = view.screen_to_doc(pointer.0, pointer.1);
        let rotated = view.with_rotation(std::f64::consts::FRAC_PI_2);
        let (x1, y1) = rotated.screen_to_doc(pointer.0, pointer.1);
        let r0 = ((x0 - 200.0).powi(2) + (y0 - 100.0).powi(2)).sqrt();
        let r1 = ((x1 - 200.0).powi(2) + (y1 - 100.0).powi(2)).sqrt();
        assert!((r0 - r1).abs() < 1.0e-9);
    }
}
