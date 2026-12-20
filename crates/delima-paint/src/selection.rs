//! Rectangular and freehand selection masks in document pixel space.
//!
//! Masks are binary per-pixel clip regions used by strokes, fills, gradients,
//! and transform/crop helpers. Shapes are kept in continuous document
//! coordinates for the canvas overlay.

/// Continuous document-space selection outline.
#[derive(Clone, Debug, PartialEq)]
pub enum SelectionShape {
    /// Axis-aligned rectangle `(x0, y0, x1, y1)`.
    Rect { x0: f32, y0: f32, x1: f32, y1: f32 },
    /// Closed freehand polygon vertices in document pixels.
    Polygon(Vec<(f32, f32)>),
}

impl SelectionShape {
    /// Bounding box in continuous document pixels.
    #[must_use]
    pub fn bounds(&self) -> (f32, f32, f32, f32) {
        match self {
            Self::Rect { x0, y0, x1, y1 } => (*x0, *y0, *x1, *y1),
            Self::Polygon(points) => {
                let mut min_x = f32::INFINITY;
                let mut min_y = f32::INFINITY;
                let mut max_x = f32::NEG_INFINITY;
                let mut max_y = f32::NEG_INFINITY;
                for &(x, y) in points {
                    min_x = min_x.min(x);
                    min_y = min_y.min(y);
                    max_x = max_x.max(x);
                    max_y = max_y.max(y);
                }
                if points.is_empty() {
                    (0.0, 0.0, 0.0, 0.0)
                } else {
                    (min_x, min_y, max_x, max_y)
                }
            }
        }
    }
}

/// Binary per-pixel selection clip for a document of `width` × `height`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelectionMask {
    width: u32,
    height: u32,
    bits: Vec<u8>,
}

impl SelectionMask {
    /// Empty mask.
    #[must_use]
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            bits: vec![0; (width as usize).saturating_mul(height as usize)],
        }
    }

    #[must_use]
    pub fn width(&self) -> u32 {
        self.width
    }

    #[must_use]
    pub fn height(&self) -> u32 {
        self.height
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        !self.bits.iter().any(|&value| value != 0)
    }

    #[must_use]
    pub fn count(&self) -> usize {
        self.bits.iter().filter(|&&value| value != 0).count()
    }

    #[inline]
    #[must_use]
    pub fn contains(&self, x: u32, y: u32) -> bool {
        if x >= self.width || y >= self.height {
            return false;
        }
        self.bits[(y as usize) * (self.width as usize) + (x as usize)] != 0
    }

    pub fn clear(&mut self) {
        self.bits.fill(0);
    }

    fn set(&mut self, x: u32, y: u32) {
        if x < self.width && y < self.height {
            self.bits[(y as usize) * (self.width as usize) + (x as usize)] = 1;
        }
    }

    /// Rasterizes an axis-aligned rectangle in continuous document pixels.
    pub fn from_rect(width: u32, height: u32, x0: f32, y0: f32, x1: f32, y1: f32) -> Self {
        let (min_x, max_x) = if x0 <= x1 { (x0, x1) } else { (x1, x0) };
        let (min_y, max_y) = if y0 <= y1 { (y0, y1) } else { (y1, y0) };
        let start_x = min_x.floor().max(0.0) as u32;
        let start_y = min_y.floor().max(0.0) as u32;
        let end_x = (max_x.ceil().max(0.0) as u32).min(width);
        let end_y = (max_y.ceil().max(0.0) as u32).min(height);
        let mut mask = Self::new(width, height);
        for y in start_y..end_y {
            let cy = y as f32 + 0.5;
            if cy < min_y || cy > max_y {
                continue;
            }
            for x in start_x..end_x {
                let cx = x as f32 + 0.5;
                if cx >= min_x && cx <= max_x {
                    mask.set(x, y);
                }
            }
        }
        mask
    }

    /// Rasterizes a closed polygon using even-odd scanline sampling at pixel centers.
    pub fn from_polygon(width: u32, height: u32, points: &[(f32, f32)]) -> Self {
        let mut mask = Self::new(width, height);
        if points.len() < 3 {
            return mask;
        }
        let mut min_y = f32::INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        for &(_, y) in points {
            min_y = min_y.min(y);
            max_y = max_y.max(y);
        }
        let start_y = min_y.floor().max(0.0) as u32;
        let end_y = ((max_y.ceil().max(0.0) as u32) + 1).min(height);
        let mut intersections: Vec<f32> = Vec::new();
        for y in start_y..end_y {
            let cy = y as f32 + 0.5;
            intersections.clear();
            for index in 0..points.len() {
                let (x0, y0) = points[index];
                let (x1, y1) = points[(index + 1) % points.len()];
                if (y0 <= cy && y1 > cy) || (y1 <= cy && y0 > cy) {
                    let t = (cy - y0) / (y1 - y0);
                    intersections.push(x0 + t * (x1 - x0));
                }
            }
            intersections.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            let mut pair = 0;
            while pair + 1 < intersections.len() {
                let left = intersections[pair];
                let right = intersections[pair + 1];
                let xs = left.ceil().max(0.0) as u32;
                let xe = right.floor().max(0.0) as u32;
                let start_x = left.max(0.0).floor() as u32;
                let end_x = (right.max(0.0).ceil() as u32 + 1).min(width);
                let _ = xs;
                let _ = xe;
                for x in start_x..end_x {
                    let cx = x as f32 + 0.5;
                    if cx >= left && cx < right {
                        mask.set(x, y);
                    }
                }
                pair += 2;
            }
        }
        mask
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rect_selection_is_bounded_and_uses_pixel_centers() {
        let mask = SelectionMask::from_rect(10, 10, 2.2, 3.1, 5.8, 6.8);
        assert!(mask.contains(2, 3)); // center (2.5, 3.5)
        assert!(mask.contains(5, 6));
        assert!(!mask.contains(1, 3));
        assert!(!mask.contains(6, 6));
        assert_eq!(mask.count(), 4 * 4);
    }

    #[test]
    fn polygon_scanline_fills_interior_only() {
        let points = [(2.0, 2.0), (8.0, 2.0), (8.0, 8.0), (2.0, 8.0)];
        let mask = SelectionMask::from_polygon(10, 10, &points);
        assert!(mask.contains(5, 5));
        assert!(!mask.contains(1, 1));
        assert!(!mask.contains(9, 9));
        assert_eq!(mask.count(), 36);
    }

    #[test]
    fn degenerate_polygon_is_empty() {
        let mask = SelectionMask::from_polygon(10, 10, &[(1.0, 1.0), (5.0, 5.0)]);
        assert!(mask.is_empty());
    }
}
