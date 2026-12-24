//! Rectangular and freehand selection masks in document pixel space.
//!
//! Masks are binary per-pixel clip regions used by strokes, fills, gradients,
//! and transform/crop helpers. Shapes are kept in continuous document
//! coordinates for the canvas overlay.

use std::collections::{HashMap, HashSet};

use crate::pixel::Rgba8;

/// Default visited-pixel cap for auto-catch boundary tracing.
pub const AUTO_CATCH_MAX_VISITED_PIXELS: usize = 1_048_576;
/// Default iteration cap for auto-catch flood fill plus contour tracing.
pub const AUTO_CATCH_MAX_ITERATIONS: usize = 4_194_304;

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

    /// Rasterizes several closed contour loops using one even-odd scanline
    /// pass, so nested hole contours subtract from outer contours.
    pub fn from_polygons(width: u32, height: u32, polygons: &[Vec<(f32, f32)>]) -> Self {
        let mut mask = Self::new(width, height);
        if polygons.iter().all(|polygon| polygon.len() < 3) {
            return mask;
        }
        let mut min_y = f32::INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        for polygon in polygons {
            if polygon.len() < 3 {
                continue;
            }
            for &(_, y) in polygon {
                min_y = min_y.min(y);
                max_y = max_y.max(y);
            }
        }
        if !min_y.is_finite() || !max_y.is_finite() {
            return mask;
        }
        let start_y = min_y.floor().max(0.0) as u32;
        let end_y = ((max_y.ceil().max(0.0) as u32) + 1).min(height);
        let mut intersections: Vec<f32> = Vec::new();
        for y in start_y..end_y {
            let cy = y as f32 + 0.5;
            intersections.clear();
            for polygon in polygons {
                if polygon.len() < 3 {
                    continue;
                }
                for index in 0..polygon.len() {
                    let (x0, y0) = polygon[index];
                    let (x1, y1) = polygon[(index + 1) % polygon.len()];
                    if (y0 <= cy && y1 > cy) || (y1 <= cy && y0 > cy) {
                        let t = (cy - y0) / (y1 - y0);
                        intersections.push(x0 + t * (x1 - x0));
                    }
                }
            }
            intersections.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            let mut pair = 0;
            while pair + 1 < intersections.len() {
                let left = intersections[pair];
                let right = intersections[pair + 1];
                let start_x = left.max(0.0).floor() as u32;
                let end_x = (right.max(0.0).ceil() as u32 + 1).min(width);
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

    /// Bounding box of selected pixels as `(x0, y0, x1, y1)` with exclusive
    /// upper bounds, or `None` when the mask is empty.
    #[must_use]
    pub fn bounds(&self) -> Option<(u32, u32, u32, u32)> {
        let mut min_x = u32::MAX;
        let mut min_y = u32::MAX;
        let mut max_x = 0u32;
        let mut max_y = 0u32;
        let mut any = false;
        for y in 0..self.height {
            let row = (y as usize) * (self.width as usize);
            for x in 0..self.width {
                if self.bits[row + x as usize] != 0 {
                    any = true;
                    min_x = min_x.min(x);
                    min_y = min_y.min(y);
                    max_x = max_x.max(x + 1);
                    max_y = max_y.max(y + 1);
                }
            }
        }
        any.then_some((min_x, min_y, max_x, max_y))
    }
}

/// Result of a bounded auto-catch region trace.
#[derive(Clone, Debug, PartialEq)]
pub struct AutoCatchResult {
    /// Selection mask rasterized from the traced contour loops.
    pub mask: SelectionMask,
    /// Closed contour loops in document coordinates (grid-corner vertices).
    pub contours: Vec<Vec<(f32, f32)>>,
    /// Pixels whose colour was inspected during the flood fill.
    pub visited_pixels: usize,
    /// Flood pops plus contour trace steps executed.
    pub iterations: usize,
    /// True when either cap stopped the trace early; the mask is then a
    /// deterministic partial contour of the region discovered so far.
    pub truncated: bool,
}

fn channel_diff(a: Rgba8, b: Rgba8) -> u8 {
    a.r.abs_diff(b.r)
        .max(a.g.abs_diff(b.g))
        .max(a.b.abs_diff(b.b))
        .max(a.a.abs_diff(b.a))
}

fn edge_key(width: u32, x: u32, y: u32, dir: u8) -> u64 {
    (u64::from(y) * (u64::from(width) + 1) + u64::from(x)) * 4 + u64::from(dir)
}

fn step_vertex(x: u32, y: u32, dir: u8) -> (u32, u32) {
    match dir {
        0 => (x + 1, y),
        1 => (x, y + 1),
        2 => (x.saturating_sub(1), y),
        _ => (x, y.saturating_sub(1)),
    }
}

/// Flood-fills the contiguous region at `(seed_x, seed_y)` whose colour is
/// within `tolerance` (max channel/alpha difference) of the seed colour, then
/// traces its pixel-boundary contour loops. Work is bounded by
/// `max_visited_pixels` and `max_iterations`; no recursion is used and output
/// is deterministic for the same input.
#[must_use]
pub fn auto_catch_region<F>(
    width: u32,
    height: u32,
    seed_x: u32,
    seed_y: u32,
    tolerance: u8,
    max_visited_pixels: usize,
    max_iterations: usize,
    mut sample: F,
) -> AutoCatchResult
where
    F: FnMut(u32, u32) -> Rgba8,
{
    let empty = || AutoCatchResult {
        mask: SelectionMask::new(width, height),
        contours: Vec::new(),
        visited_pixels: 0,
        iterations: 0,
        truncated: false,
    };
    if width == 0 || height == 0 || seed_x >= width || seed_y >= height {
        return empty();
    }
    let total = (width as usize).saturating_mul(height as usize);
    // 0 = unseen, 1 = rejected, 2 = accepted region.
    let mut state = vec![0u8; total];
    let seed_color = sample(seed_x, seed_y);
    let mut stack = vec![(seed_x, seed_y)];
    let mut visited_pixels = 0usize;
    let mut iterations = 0usize;
    let mut truncated = false;
    let mut min_x = u32::MAX;
    let mut min_y = u32::MAX;
    let mut max_x = 0u32;
    let mut max_y = 0u32;
    while let Some((px, py)) = stack.pop() {
        if visited_pixels >= max_visited_pixels || iterations >= max_iterations {
            truncated = true;
            break;
        }
        iterations += 1;
        let index = (py as usize) * (width as usize) + px as usize;
        if state[index] != 0 {
            continue;
        }
        state[index] = 1;
        visited_pixels += 1;
        if channel_diff(sample(px, py), seed_color) > tolerance {
            continue;
        }
        state[index] = 2;
        min_x = min_x.min(px);
        min_y = min_y.min(py);
        max_x = max_x.max(px + 1);
        max_y = max_y.max(py + 1);
        if px > 0 {
            stack.push((px - 1, py));
        }
        if px + 1 < width {
            stack.push((px + 1, py));
        }
        if py > 0 {
            stack.push((px, py - 1));
        }
        if py + 1 < height {
            stack.push((px, py + 1));
        }
    }
    if min_x == u32::MAX {
        return AutoCatchResult {
            mask: SelectionMask::new(width, height),
            contours: Vec::new(),
            visited_pixels,
            iterations,
            truncated,
        };
    }

    // Collect directed pixel-boundary edges with the accepted region on the
    // right. Scanning the region's bounding box keeps this proportional to the
    // traced area rather than the full document.
    let scan_x0 = min_x.saturating_sub(1);
    let scan_y0 = min_y.saturating_sub(1);
    let scan_x1 = (max_x + 1).min(width);
    let scan_y1 = (max_y + 1).min(height);
    let mut edges: Vec<(u32, u32, u8)> = Vec::new();
    let mut outgoing: HashMap<(u32, u32), u8> = HashMap::new();
    for y in scan_y0..scan_y1 {
        let row = (y as usize) * (width as usize);
        for x in scan_x0..scan_x1 {
            if state[row + x as usize] != 2 {
                continue;
            }
            let mut add = |sx: u32, sy: u32, dir: u8| {
                edges.push((sx, sy, dir));
                *outgoing.entry((sx, sy)).or_insert(0) |= 1 << dir;
            };
            if y == 0 || state[(y as usize - 1) * (width as usize) + x as usize] != 2 {
                add(x, y, 0);
            }
            if x + 1 >= width || state[row + x as usize + 1] != 2 {
                add(x + 1, y, 1);
            }
            if y + 1 >= height || state[(y as usize + 1) * (width as usize) + x as usize] != 2 {
                add(x + 1, y + 1, 2);
            }
            if x == 0 || state[row + x as usize - 1] != 2 {
                add(x, y + 1, 3);
            }
        }
    }

    let mut visited_edges: HashSet<u64> = HashSet::new();
    let mut contours: Vec<Vec<(f32, f32)>> = Vec::new();
    'edges: for &(start_x, start_y, start_dir) in &edges {
        let first_key = edge_key(width, start_x, start_y, start_dir);
        if visited_edges.contains(&first_key) {
            continue;
        }
        let mut points: Vec<(f32, f32)> = Vec::new();
        let mut vx = start_x;
        let mut vy = start_y;
        let mut dir = start_dir;
        loop {
            if iterations >= max_iterations {
                truncated = true;
                break 'edges;
            }
            iterations += 1;
            let key = edge_key(width, vx, vy, dir);
            if !visited_edges.insert(key) {
                break;
            }
            points.push((vx as f32, vy as f32));
            let (nx, ny) = step_vertex(vx, vy, dir);
            if nx == start_x && ny == start_y {
                break;
            }
            let Some(&mask) = outgoing.get(&(nx, ny)) else {
                break;
            };
            // Right-hand wall follower: prefer right turn, straight, left,
            // then back. Directions are clockwise: 0 right, 1 down, 2 left,
            // 3 up.
            let candidates = [dir.wrapping_add(1) & 3, dir, dir.wrapping_sub(1) & 3, dir.wrapping_add(2) & 3];
            let Some(next_dir) = candidates.into_iter().find(|&d| mask & (1 << d) != 0) else {
                break;
            };
            vx = nx;
            vy = ny;
            dir = next_dir;
        }
        if points.len() >= 3 {
            contours.push(points);
        }
    }

    let mask = if contours.is_empty() {
        SelectionMask::new(width, height)
    } else {
        SelectionMask::from_polygons(width, height, &contours)
    };
    AutoCatchResult {
        mask,
        contours,
        visited_pixels,
        iterations,
        truncated,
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

    #[test]
    fn auto_catch_traces_exact_two_colour_region() {
        let red = Rgba8::new(255, 0, 0, 255);
        let blue = Rgba8::new(0, 0, 255, 255);
        let sample = |x: u32, y: u32| {
            if (3..8).contains(&x) && (4..7).contains(&y) {
                red
            } else {
                blue
            }
        };
        let result = auto_catch_region(
            12,
            10,
            5,
            5,
            0,
            AUTO_CATCH_MAX_VISITED_PIXELS,
            AUTO_CATCH_MAX_ITERATIONS,
            sample,
        );
        assert!(!result.truncated);
        assert_eq!(result.mask.count(), 15);
        for y in 0..10 {
            for x in 0..12 {
                let inside = (3..8).contains(&x) && (4..7).contains(&y);
                assert_eq!(result.mask.contains(x, y), inside, "pixel ({x},{y})");
            }
        }
        // Deterministic across repeated runs.
        let again = auto_catch_region(
            12,
            10,
            5,
            5,
            0,
            AUTO_CATCH_MAX_VISITED_PIXELS,
            AUTO_CATCH_MAX_ITERATIONS,
            sample,
        );
        assert_eq!(result, again);
    }

    #[test]
    fn auto_catch_respects_tolerance_and_caps() {
        let sample = |_x: u32, _y: u32| Rgba8::new(100, 100, 100, 255);
        let result = auto_catch_region(64, 64, 0, 0, 0, 100, 1000, sample);
        assert!(result.truncated);
        assert!(result.visited_pixels <= 100);
        assert_eq!(result.mask.count(), 100);

        let near = |x: u32, _y: u32| {
            if x == 0 {
                Rgba8::new(110, 100, 100, 255)
            } else {
                Rgba8::new(100, 100, 100, 255)
            }
        };
        let within = auto_catch_region(8, 8, 0, 0, 10, 1000, 1000, near);
        assert_eq!(within.mask.count(), 64);
        let outside = auto_catch_region(8, 8, 0, 0, 9, 1000, 1000, near);
        assert_eq!(outside.mask.count(), 8);
        assert!(!outside.mask.contains(1, 0));
    }
}
