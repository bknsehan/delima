//! Deterministic raster stroke engine.
//!
//! Input (pointer/synthetic samples) is represented only as
//! [`StrokeSample`] values in document pixel coordinates. The frontend owns
//! tool state, coordinate transforms and gesture handling; this module turns
//! samples into dabs and dirty tiles.
//!
//! Pixel coordinates: pixel `(px, py)` covers `[px, px+1) x [py, py+1)` and
//! its center is `(px + 0.5, py + 0.5)`. Sample `x`/`y` are continuous
//! document-space pixels. Pressure is clamped to `0.0..=1.0`.
//!
//! Resampling: samples form a polyline measured by arclength. Dabs are
//! stamped at arclength `0`, at every positive multiple of `brush.spacing`
//! strictly below the total length, and at the final point. If the length is
//! zero (or <= 1e-9) one dab is stamped at the first sample. Position and
//! pressure are linearly interpolated along each segment.
//!
//! A dab has radius `brush.radius` (not pressure-scaled). Coverage of a pixel
//! whose center is `dist` from the dab center is
//! `clamp(radius + 0.5 - dist, 0, 1)`. Its source alpha is
//! `round(brush.color.a * pressure * coverage)`. Paint composites that alpha
//! source-over using [`Rgba8::over`]; erase applies destination-out using
//! [`Rgba8::erased_by`] with that coverage. Missing tiles are transparent and
//! are never allocated by erasing.

use std::collections::BTreeSet;

use crate::document::{Document, DocumentError, LayerId};
use crate::pixel::Rgba8;
use crate::selection::SelectionMask;
use crate::tile::{TileCoord, TileGrid, TILE_BYTES, TILE_SIZE};

/// Upper bound on brush radius in pixels.
pub const MAX_BRUSH_RADIUS: f32 = 4096.0;
/// Upper bound on samples in one stroke call.
pub const MAX_STROKE_SAMPLES: usize = 1_000_000;
/// Upper bound on generated dabs in one stroke call.
pub const MAX_DABS_PER_STROKE: usize = 1_000_000;

/// One pointer/stylus sample in continuous document pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StrokeSample {
    pub x: f32,
    pub y: f32,
    /// `0.0..=1.0`; values outside are clamped after finiteness validation.
    pub pressure: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StrokeMode {
    Paint,
    Erase,
}

/// Brush parameters. `color.a` is paint alpha or eraser strength.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Brush {
    pub color: Rgba8,
    pub radius: f32,
    pub spacing: f32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StrokeResult {
    /// Tiles whose pixels actually changed, sorted by `(ty, tx)`.
    pub dirty_tiles: Vec<TileCoord>,
    /// Number of dab positions generated.
    pub dabs: usize,
}

impl StrokeResult {
    #[must_use]
    pub fn dirty_bytes(&self) -> usize {
        self.dirty_tiles.len() * TILE_BYTES
    }
}

/// Apply a stroke to a paint layer inside an active transaction.
pub fn apply_stroke(
    document: &mut Document,
    layer: LayerId,
    mode: StrokeMode,
    brush: &Brush,
    samples: &[StrokeSample],
) -> Result<StrokeResult, DocumentError> {
    apply_stroke_with_mask(document, layer, mode, brush, samples, None)
}

/// Apply a stroke constrained to an optional selection mask. Respects the
/// layer's alpha lock (paint preserves destination alpha; erase is a no-op).
pub fn apply_stroke_with_mask(
    document: &mut Document,
    layer: LayerId,
    mode: StrokeMode,
    brush: &Brush,
    samples: &[StrokeSample],
    selection: Option<&SelectionMask>,
) -> Result<StrokeResult, DocumentError> {
    document.ensure_active()?;
    let layer_ref = document
        .layer(layer)
        .ok_or(DocumentError::LayerNotFound(layer))?;
    if !layer_ref.is_paint() {
        return Err(DocumentError::LayerNotPaint(layer));
    }
    let alpha_lock = layer_ref.alpha_lock();
    validate_brush(brush)?;
    validate_samples(samples)?;

    if brush.color.a == 0 {
        return Ok(StrokeResult {
            dirty_tiles: Vec::new(),
            dabs: 0,
        });
    }

    let total = path_length(samples);
    let single = samples.len() == 1 || total <= 1e-9;
    let estimated_dabs = if single {
        1.0
    } else {
        (total / f64::from(brush.spacing)).floor() + 2.0
    };
    if !estimated_dabs.is_finite() || estimated_dabs > MAX_DABS_PER_STROKE as f64 {
        return Err(DocumentError::StrokeError("stroke would generate too many dabs"));
    }

    let width = document.width();
    let height = document.height();
    let grid = document.paint_tiles_mut(layer)?;
    let radius = f64::from(brush.radius);
    let spacing = f64::from(brush.spacing);
    let max_alpha = f64::from(brush.color.a);

    let mut dirty = BTreeSet::new();
    let mut candidates = BTreeSet::new();
    let mut dabs = 0usize;

    let mut stamp_point = |x: f64, y: f64, pressure: f64| {
        stamp_dab(
            grid,
            width,
            height,
            x,
            y,
            radius,
            pressure,
            max_alpha,
            brush.color,
            mode,
            selection,
            alpha_lock,
            &mut dirty,
            &mut candidates,
        );
        dabs += 1;
    };

    if single {
        let sample = samples[0];
        stamp_point(
            f64::from(sample.x),
            f64::from(sample.y),
            f64::from(clamp_pressure(sample.pressure)),
        );
    } else {
        stamp_point(
            f64::from(samples[0].x),
            f64::from(samples[0].y),
            f64::from(clamp_pressure(samples[0].pressure)),
        );
        let mut walker = PathWalker::new(samples, total);
        let mut k = 1usize;
        loop {
            let arc = k as f64 * spacing;
            if arc >= total - 1e-9 {
                break;
            }
            let (x, y, pressure) = walker.at(arc);
            stamp_point(x, y, pressure);
            k += 1;
            if k > MAX_DABS_PER_STROKE {
                // Unreachable after the estimate check; guards a bad estimate.
                return Err(DocumentError::StrokeError("stroke would generate too many dabs"));
            }
        }
        let last = samples[samples.len() - 1];
        stamp_point(
            f64::from(last.x),
            f64::from(last.y),
            f64::from(clamp_pressure(last.pressure)),
        );
    }

    // Keep the tile grid sparse: drop tiles that became fully transparent
    // (erased away) or were allocated for a bbox that produced no pixels.
    let mut cleanup = candidates;
    cleanup.extend(dirty.iter().copied());
    for coord in cleanup {
        if grid.tile(coord).is_some_and(|tile| tile.is_empty()) {
            grid.remove_tile(coord);
        }
    }

    Ok(StrokeResult {
        dirty_tiles: dirty.into_iter().collect(),
        dabs,
    })
}

fn validate_brush(brush: &Brush) -> Result<(), DocumentError> {
    if !brush.radius.is_finite() || brush.radius <= 0.0 || brush.radius > MAX_BRUSH_RADIUS {
        return Err(DocumentError::StrokeError("radius must be finite and in (0, 4096]"));
    }
    if !brush.spacing.is_finite() || brush.spacing <= 0.0 {
        return Err(DocumentError::StrokeError("spacing must be finite and positive"));
    }
    Ok(())
}

fn validate_samples(samples: &[StrokeSample]) -> Result<(), DocumentError> {
    if samples.is_empty() {
        return Err(DocumentError::StrokeError("stroke requires at least one sample"));
    }
    if samples.len() > MAX_STROKE_SAMPLES {
        return Err(DocumentError::StrokeError("too many samples"));
    }
    for sample in samples {
        if !sample.x.is_finite() || !sample.y.is_finite() || !sample.pressure.is_finite() {
            return Err(DocumentError::StrokeError(
                "sample coordinates and pressure must be finite",
            ));
        }
    }
    Ok(())
}

fn clamp_pressure(pressure: f32) -> f32 {
    pressure.clamp(0.0, 1.0)
}

fn path_length(samples: &[StrokeSample]) -> f64 {
    let mut total = 0.0;
    for pair in samples.windows(2) {
        let dx = f64::from(pair[1].x) - f64::from(pair[0].x);
        let dy = f64::from(pair[1].y) - f64::from(pair[0].y);
        total += dx.hypot(dy);
    }
    total
}

struct PathWalker<'a> {
    samples: &'a [StrokeSample],
    total: f64,
    segment: usize,
    segment_start: f64,
    segment_len: f64,
}

impl<'a> PathWalker<'a> {
    fn new(samples: &'a [StrokeSample], total: f64) -> Self {
        let segment_len = if samples.len() >= 2 {
            segment_length(&samples[0], &samples[1])
        } else {
            0.0
        };
        Self {
            samples,
            total,
            segment: 0,
            segment_start: 0.0,
            segment_len,
        }
    }

    /// Position and pressure at arclength `arc`, where `arc` is in
    /// `(0, total)` and calls are non-decreasing.
    fn at(&mut self, arc: f64) -> (f64, f64, f64) {
        let last_index = self.samples.len() - 1;
        while self.segment + 1 < last_index && arc >= self.segment_start + self.segment_len {
            self.segment_start += self.segment_len;
            self.segment += 1;
            self.segment_len = segment_length(&self.samples[self.segment], &self.samples[self.segment + 1]);
        }
        if arc >= self.total {
            let last = self.samples[last_index];
            return (
                f64::from(last.x),
                f64::from(last.y),
                f64::from(clamp_pressure(last.pressure)),
            );
        }
        let a = self.samples[self.segment];
        let b = self.samples[self.segment + 1];
        let t = if self.segment_len > 0.0 {
            ((arc - self.segment_start) / self.segment_len).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let x = f64::from(a.x) + (f64::from(b.x) - f64::from(a.x)) * t;
        let y = f64::from(a.y) + (f64::from(b.y) - f64::from(a.y)) * t;
        let pa = f64::from(clamp_pressure(a.pressure));
        let pb = f64::from(clamp_pressure(b.pressure));
        (x, y, pa + (pb - pa) * t)
    }
}

fn segment_length(a: &StrokeSample, b: &StrokeSample) -> f64 {
    let dx = f64::from(b.x) - f64::from(a.x);
    let dy = f64::from(b.y) - f64::from(a.y);
    dx.hypot(dy)
}

#[allow(clippy::too_many_arguments)]
fn stamp_dab(
    grid: &mut TileGrid,
    width: u32,
    height: u32,
    cx: f64,
    cy: f64,
    radius: f64,
    pressure: f64,
    max_alpha: f64,
    color: Rgba8,
    mode: StrokeMode,
    selection: Option<&SelectionMask>,
    alpha_lock: bool,
    dirty: &mut BTreeSet<TileCoord>,
    candidates: &mut BTreeSet<TileCoord>,
) {
    if pressure <= 0.0 {
        return;
    }
    let reach = radius + 0.5;
    let reach_sq = reach * reach;
    let min_x_f = (cx - radius - 1.0).floor().clamp(0.0, f64::from(width));
    let max_x_f = (cx + radius + 1.0).ceil().clamp(0.0, f64::from(width));
    let min_y_f = (cy - radius - 1.0).floor().clamp(0.0, f64::from(height));
    let max_y_f = (cy + radius + 1.0).ceil().clamp(0.0, f64::from(height));
    if min_x_f >= max_x_f || min_y_f >= max_y_f {
        return;
    }
    let min_x = min_x_f as u32;
    let max_x = max_x_f as u32;
    let min_y = min_y_f as u32;
    let max_y = max_y_f as u32;
    let tile_min_x = min_x / TILE_SIZE;
    let tile_max_x = (max_x - 1) / TILE_SIZE;
    let tile_min_y = min_y / TILE_SIZE;
    let tile_max_y = (max_y - 1) / TILE_SIZE;

    for ty in tile_min_y..=tile_max_y {
        for tx in tile_min_x..=tile_max_x {
            let coord = TileCoord::new(tx as u16, ty as u16);
            let tile_x0 = tx * TILE_SIZE;
            let tile_y0 = ty * TILE_SIZE;
            let x_start = min_x.max(tile_x0);
            let x_end = max_x.min(tile_x0 + TILE_SIZE);
            let y_start = min_y.max(tile_y0);
            let y_end = max_y.min(tile_y0 + TILE_SIZE);

            if matches!(mode, StrokeMode::Erase) && grid.tile(coord).is_none() {
                continue;
            }
            let mut wrote = false;
            {
                let tile = match mode {
                    StrokeMode::Paint => grid.tile_mut_or_insert(coord),
                    StrokeMode::Erase => match grid.tile_mut_existing(coord) {
                        Some(tile) => tile,
                        None => continue,
                    },
                };
                for y in y_start..y_end {
                    let dy = f64::from(y) + 0.5 - cy;
                    for x in x_start..x_end {
                        let dx = f64::from(x) + 0.5 - cx;
                        let dist_sq = dx * dx + dy * dy;
                        if dist_sq >= reach_sq {
                            continue;
                        }
                        if let Some(mask) = selection {
                            if !mask.contains(x, y) {
                                continue;
                            }
                        }
                        let coverage = (reach - dist_sq.sqrt()).clamp(0.0, 1.0);
                        if coverage <= 0.0 {
                            continue;
                        }
                        let sa = (max_alpha * pressure * coverage).round();
                        if sa <= 0.0 {
                            continue;
                        }
                        let sa = sa.min(255.0) as u8;
                        let lx = x - tile_x0;
                        let ly = y - tile_y0;
                        let dst = tile.get(lx, ly);
                        let out = match mode {
                            StrokeMode::Paint => {
                                if alpha_lock {
                                    if dst.a == 0 {
                                        continue;
                                    }
                                    let blended =
                                        Rgba8::new(color.r, color.g, color.b, sa).over(dst);
                                    Rgba8::new(blended.r, blended.g, blended.b, dst.a)
                                } else {
                                    Rgba8::new(color.r, color.g, color.b, sa).over(dst)
                                }
                            }
                            StrokeMode::Erase => {
                                if alpha_lock {
                                    continue;
                                }
                                dst.erased_by(sa)
                            }
                        };
                        if out != dst {
                            tile.set(lx, ly, out);
                            wrote = true;
                        }
                    }
                }
            }
            if matches!(mode, StrokeMode::Paint) {
                candidates.insert(coord);
            }
            if wrote {
                dirty.insert(coord);
            }
        }
    }
}
