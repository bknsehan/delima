//! Deterministic incremental raster stroke engine.
//!
//! Input (pointer/synthetic samples) is represented only as [`StrokeSample`]
//! values in document pixel coordinates. The frontend owns tool state,
//! coordinate transforms and gesture handling; this module turns samples into
//! dabs and dirty tiles.
//!
//! Pixel coordinates: pixel `(px, py)` covers `[px, px+1) x [py, py+1)` and
//! its center is `(px + 0.5, py + 0.5)`. Sample `x`/`y` are continuous
//! document-space pixels. Pressure is clamped to `0.0..=1.0`; tilt axes are
//! clamped to `-1.0..=1.0`.
//!
//! The live stroke path is a [`StrokeSession`]: every input event appends only
//! the new path segment, keeps the spacing accumulator across events, and
//! reports only the tiles changed by that event. [`apply_stroke`] runs the
//! same session over a complete sample list so live and batch strokes share
//! one implementation.
//!
//! Dab math (independent Rust implementation of the behaviour described in
//! the Artana investigation report):
//!
//! - Pressure shapes radius and flow: `shaped = pressure.powf(curve)`,
//!   `radius = max(0.35, brush.radius * (0.15 + 0.85 * shaped))`, and
//!   `flow = brush.flow * (0.35 + 0.65 * shaped)`.
//! - Tilt turns the dab into an oriented ellipse: `major = radius *
//!   (1 + 0.8 * tilt_amount)`, `minor = radius * max(0.25, 1 - 0.55 *
//!   tilt_amount)`, rotated by `atan2(tilt_y, tilt_x)`.
//! - Hardness gives a flat core and linear edge falloff; `hardness == 1`
//!   leaves a small antialiased edge.
//! - Source alpha is `round(color.a * flow * coverage)`. Paint composites
//!   source-over using [`Rgba8::over`]; erase applies destination-out using
//!   [`Rgba8::erased_by`]. Missing tiles stay unallocated when erasing.
//! - Selection masks clip dabs; alpha lock preserves destination alpha on
//!   paint and turns erase into a no-op.
//!
//! Stabilization modes:
//!
//! - [`StabilizationMode::None`] follows samples directly with linear
//!   interpolation.
//! - [`StabilizationMode::Basic`] keeps the pointer position and damps
//!   pressure.
//! - [`StabilizationMode::Weighted`] applies an exponential moving average to
//!   position and pressure; strength `0..=10` maps to smoothing `0..=0.95`.
//! - [`StabilizationMode::Stabilizer`] is a leash: the smoothed point only
//!   moves when the pointer leaves a radius `4 + strength * 3` pixels.
//!
//! Basic/Weighted/Stabilizer interpolate with a uniform Catmull-Rom spline
//! with one-sample lookahead. All modes flush the final segment and finish at
//! the release position (with a short release taper when the smoothed point
//! lags the pointer) so stroke endings are predictable.

use std::collections::BTreeSet;

use crate::document::{Document, DocumentError, LayerId};
use crate::pixel::Rgba8;
use crate::selection::SelectionMask;
use crate::tile::{TILE_BYTES, TILE_SIZE, TileCoord, TileGrid};

/// Upper bound on brush radius in pixels.
pub const MAX_BRUSH_RADIUS: f32 = 4096.0;
/// Upper bound on samples in one stroke call.
pub const MAX_STROKE_SAMPLES: usize = 1_000_000;
/// Upper bound on generated dabs in one stroke call.
pub const MAX_DABS_PER_STROKE: usize = 1_000_000;

/// Selectable stroke stabilization.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StabilizationMode {
    /// Follow input samples directly.
    #[default]
    None,
    /// Keep pointer position, damp pressure.
    Basic,
    /// Exponential moving average on position and pressure.
    Weighted,
    /// Leash radius; the smoothed point follows only beyond the leash.
    Stabilizer,
}

impl StabilizationMode {
    pub const ALL: [Self; 4] = [Self::None, Self::Basic, Self::Weighted, Self::Stabilizer];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::None => "None",
            Self::Basic => "Basic",
            Self::Weighted => "Weighted",
            Self::Stabilizer => "Stabilizer",
        }
    }

    #[must_use]
    pub const fn to_u8(self) -> u8 {
        match self {
            Self::None => 0,
            Self::Basic => 1,
            Self::Weighted => 2,
            Self::Stabilizer => 3,
        }
    }

    #[must_use]
    pub const fn from_u8(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::None),
            1 => Some(Self::Basic),
            2 => Some(Self::Weighted),
            3 => Some(Self::Stabilizer),
            _ => None,
        }
    }
}

/// One pointer/stylus sample in continuous document pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct StrokeSample {
    pub x: f32,
    pub y: f32,
    /// `0.0..=1.0`; values outside are clamped after finiteness validation.
    pub pressure: f32,
    /// Pen X tilt in `-1.0..=1.0` (zero for mouse input).
    pub tilt_x: f32,
    /// Pen Y tilt in `-1.0..=1.0` (zero for mouse input).
    pub tilt_y: f32,
}

impl StrokeSample {
    #[must_use]
    pub const fn new(x: f32, y: f32, pressure: f32) -> Self {
        Self {
            x,
            y,
            pressure,
            tilt_x: 0.0,
            tilt_y: 0.0,
        }
    }

    #[must_use]
    pub const fn with_tilt(mut self, tilt_x: f32, tilt_y: f32) -> Self {
        self.tilt_x = tilt_x;
        self.tilt_y = tilt_y;
        self
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StrokeMode {
    Paint,
    Erase,
}

/// Brush parameters. `color.a` is paint alpha or eraser strength (before the
/// base `flow` and pressure flow response).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Brush {
    pub color: Rgba8,
    pub radius: f32,
    /// Distance between dabs in document pixels.
    pub spacing: f32,
    /// `0.0..=1.0`; `1.0` is a crisp antialiased edge.
    pub hardness: f32,
    /// `0.0..=1.0` base flow multiplied by the pressure flow response.
    pub flow: f32,
    /// Pressure gamma in `0.1..=8.0` applied to size and flow.
    pub pressure_curve: f32,
    pub tilt_enabled: bool,
    /// `0.0..=1.0` tilt ellipse strength.
    pub tilt_strength: f32,
    pub stabilization: StabilizationMode,
    /// Stabilization strength in `0.0..=10.0` (weighted smoothing / leash).
    pub stabilizer: f32,
}

impl Brush {
    /// Brush with Artana-like defaults: full hardness, unit flow and pressure
    /// gamma, tilt enabled at 0.65 strength, no stabilization.
    #[must_use]
    pub const fn new(color: Rgba8, radius: f32, spacing: f32) -> Self {
        Self {
            color,
            radius,
            spacing,
            hardness: 0.85,
            flow: 1.0,
            pressure_curve: 1.0,
            tilt_enabled: true,
            tilt_strength: 0.65,
            stabilization: StabilizationMode::None,
            stabilizer: 0.0,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StrokeResult {
    /// Tiles whose pixels actually changed, sorted by `(ty, tx)`.
    pub dirty_tiles: Vec<TileCoord>,
    /// Number of dab positions generated by this step.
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
    validate_brush(brush)?;
    validate_samples(samples)?;

    if brush.color.a == 0 || brush.flow <= 0.0 {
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
        return Err(DocumentError::StrokeError(
            "stroke would generate too many dabs",
        ));
    }

    let mut session = StrokeSession::new(mode, brush)?;
    let mut dirty = BTreeSet::new();
    let push_result = |result: StrokeResult, dirty: &mut BTreeSet<TileCoord>| {
        dirty.extend(result.dirty_tiles);
    };

    let first = samples[0];
    push_result(
        session.begin(document, layer, selection, first)?,
        &mut dirty,
    );
    if !single {
        for &sample in &samples[1..] {
            push_result(
                session.push(document, layer, selection, sample)?,
                &mut dirty,
            );
        }
    }
    push_result(session.finish(document, layer, selection)?, &mut dirty);

    Ok(StrokeResult {
        dirty_tiles: dirty.into_iter().collect(),
        dabs: session.total_dabs(),
    })
}

fn validate_brush(brush: &Brush) -> Result<(), DocumentError> {
    if !brush.radius.is_finite() || brush.radius <= 0.0 || brush.radius > MAX_BRUSH_RADIUS {
        return Err(DocumentError::StrokeError(
            "radius must be finite and in (0, 4096]",
        ));
    }
    if !brush.spacing.is_finite() || brush.spacing <= 0.0 {
        return Err(DocumentError::StrokeError(
            "spacing must be finite and positive",
        ));
    }
    if !brush.hardness.is_finite()
        || !brush.flow.is_finite()
        || !brush.pressure_curve.is_finite()
        || !brush.tilt_strength.is_finite()
        || !brush.stabilizer.is_finite()
    {
        return Err(DocumentError::StrokeError(
            "brush parameters must be finite",
        ));
    }
    Ok(())
}

fn validate_samples(samples: &[StrokeSample]) -> Result<(), DocumentError> {
    if samples.is_empty() {
        return Err(DocumentError::StrokeError(
            "stroke requires at least one sample",
        ));
    }
    if samples.len() > MAX_STROKE_SAMPLES {
        return Err(DocumentError::StrokeError("too many samples"));
    }
    for sample in samples {
        validate_sample(sample)?;
    }
    Ok(())
}

fn validate_sample(sample: &StrokeSample) -> Result<(), DocumentError> {
    if !sample.x.is_finite()
        || !sample.y.is_finite()
        || !sample.pressure.is_finite()
        || !sample.tilt_x.is_finite()
        || !sample.tilt_y.is_finite()
    {
        return Err(DocumentError::StrokeError(
            "sample coordinates, pressure and tilt must be finite",
        ));
    }
    Ok(())
}

fn clamp_pressure(pressure: f32) -> f32 {
    pressure.clamp(0.0, 1.0)
}

fn clamp_tilt(tilt: f32) -> f32 {
    tilt.clamp(-1.0, 1.0)
}

fn clamp_sample(sample: StrokeSample) -> StrokeSample {
    StrokeSample {
        x: sample.x,
        y: sample.y,
        pressure: clamp_pressure(sample.pressure),
        tilt_x: clamp_tilt(sample.tilt_x),
        tilt_y: clamp_tilt(sample.tilt_y),
    }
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

fn reflect(center: StrokeSample, other: StrokeSample) -> StrokeSample {
    StrokeSample {
        x: 2.0 * center.x - other.x,
        y: 2.0 * center.y - other.y,
        pressure: center.pressure,
        tilt_x: center.tilt_x,
        tilt_y: center.tilt_y,
    }
}

fn lerp_sample(a: StrokeSample, b: StrokeSample, t: f64) -> StrokeSample {
    let t = t.clamp(0.0, 1.0) as f32;
    let x = a.x + (b.x - a.x) * t;
    let y = a.y + (b.y - a.y) * t;
    let pressure = a.pressure + (b.pressure - a.pressure) * t;
    let tilt_x = a.tilt_x + (b.tilt_x - a.tilt_x) * t;
    let tilt_y = a.tilt_y + (b.tilt_y - a.tilt_y) * t;
    StrokeSample {
        x,
        y,
        pressure,
        tilt_x,
        tilt_y,
    }
}

fn catmull(
    p0: StrokeSample,
    p1: StrokeSample,
    p2: StrokeSample,
    p3: StrokeSample,
    t: f64,
) -> StrokeSample {
    let t2 = t * t;
    let t3 = t2 * t;
    let eval = |v0: f32, v1: f32, v2: f32, v3: f32| -> f32 {
        let v0 = f64::from(v0);
        let v1 = f64::from(v1);
        let v2 = f64::from(v2);
        let v3 = f64::from(v3);
        let value = 0.5
            * ((2.0 * v1)
                + (-v0 + v2) * t
                + (2.0 * v0 - 5.0 * v1 + 4.0 * v2 - v3) * t2
                + (-v0 + 3.0 * v1 - 3.0 * v2 + v3) * t3);
        value as f32
    };
    StrokeSample {
        x: eval(p0.x, p1.x, p2.x, p3.x),
        y: eval(p0.y, p1.y, p2.y, p3.y),
        pressure: eval(p0.pressure, p1.pressure, p2.pressure, p3.pressure),
        tilt_x: eval(p0.tilt_x, p1.tilt_x, p2.tilt_x, p3.tilt_x),
        tilt_y: eval(p0.tilt_y, p1.tilt_y, p2.tilt_y, p3.tilt_y),
    }
}

struct StampEnv<'a> {
    grid: &'a mut TileGrid,
    width: u32,
    height: u32,
    mode: StrokeMode,
    brush: Brush,
    selection: Option<&'a SelectionMask>,
    alpha_lock: bool,
}

#[derive(Default)]
struct StampBatch {
    dirty: BTreeSet<TileCoord>,
    dabs: usize,
}

/// Incremental stroke session. One session spans one pointer-down..pointer-up
/// gesture and stamps only the path added by each call.
pub struct StrokeSession {
    mode: StrokeMode,
    brush: Brush,
    active: bool,
    total_dabs: usize,
    raw_last: StrokeSample,
    smoothed: StrokeSample,
    samples: Vec<StrokeSample>,
    prev_target: StrokeSample,
    distance_accum: f64,
    last_stamped: (f64, f64),
    has_stamped: bool,
}

impl StrokeSession {
    pub fn new(mode: StrokeMode, brush: &Brush) -> Result<Self, DocumentError> {
        validate_brush(brush)?;
        Ok(Self {
            mode,
            brush: *brush,
            active: false,
            total_dabs: 0,
            raw_last: StrokeSample::default(),
            smoothed: StrokeSample::default(),
            samples: Vec::with_capacity(5),
            prev_target: StrokeSample::default(),
            distance_accum: 0.0,
            last_stamped: (0.0, 0.0),
            has_stamped: false,
        })
    }

    #[must_use]
    pub fn is_active(&self) -> bool {
        self.active
    }

    #[must_use]
    pub fn total_dabs(&self) -> usize {
        self.total_dabs
    }

    #[must_use]
    pub fn brush(&self) -> &Brush {
        &self.brush
    }

    /// Starts the stroke and stamps the first dab at `sample`.
    pub fn begin(
        &mut self,
        document: &mut Document,
        layer: LayerId,
        selection: Option<&SelectionMask>,
        sample: StrokeSample,
    ) -> Result<StrokeResult, DocumentError> {
        let mut env = stamp_env(document, layer, selection, self.mode, self.brush)?;
        let mut batch = StampBatch::default();
        self.begin_in(&mut env, sample, &mut batch)?;
        Ok(finish_batch(&mut env, batch))
    }

    /// Adds one sample, stamping only the newly crossed spacing intervals.
    pub fn push(
        &mut self,
        document: &mut Document,
        layer: LayerId,
        selection: Option<&SelectionMask>,
        sample: StrokeSample,
    ) -> Result<StrokeResult, DocumentError> {
        let mut env = stamp_env(document, layer, selection, self.mode, self.brush)?;
        let mut batch = StampBatch::default();
        self.push_in(&mut env, sample, &mut batch)?;
        Ok(finish_batch(&mut env, batch))
    }

    /// Flushes the final spline segment, release taper and exact endpoint.
    pub fn finish(
        &mut self,
        document: &mut Document,
        layer: LayerId,
        selection: Option<&SelectionMask>,
    ) -> Result<StrokeResult, DocumentError> {
        let mut env = stamp_env(document, layer, selection, self.mode, self.brush)?;
        let mut batch = StampBatch::default();
        self.finish_in(&mut env, &mut batch)?;
        Ok(finish_batch(&mut env, batch))
    }

    fn begin_in(
        &mut self,
        env: &mut StampEnv<'_>,
        sample: StrokeSample,
        batch: &mut StampBatch,
    ) -> Result<(), DocumentError> {
        validate_sample(&sample)?;
        let s = clamp_sample(sample);
        self.active = true;
        self.samples.clear();
        self.distance_accum = 0.0;
        self.raw_last = s;
        self.smoothed = s;
        self.prev_target = s;
        self.samples.push(s);
        self.last_stamped = (f64::from(s.x), f64::from(s.y));
        self.has_stamped = false;
        self.stamp_point(env, s.x, s.y, s.pressure, s.tilt_x, s.tilt_y, batch)
    }

    fn push_in(
        &mut self,
        env: &mut StampEnv<'_>,
        sample: StrokeSample,
        batch: &mut StampBatch,
    ) -> Result<(), DocumentError> {
        if !self.active {
            return Ok(());
        }
        validate_sample(&sample)?;
        let raw = clamp_sample(sample);
        if samples_equal(self.raw_last, raw) {
            return Ok(());
        }
        self.raw_last = raw;
        let use_spline = self.brush.stabilization != StabilizationMode::None;
        if !use_spline {
            self.smoothed = raw;
            let prev = self.prev_target;
            self.emit_segment(env, prev, raw, batch)?;
            self.prev_target = raw;
            return Ok(());
        }
        match self.brush.stabilization {
            StabilizationMode::None => unreachable!(),
            StabilizationMode::Basic
            | StabilizationMode::Weighted
            | StabilizationMode::Stabilizer => {
                let target = self.smooth(raw);
                self.smoothed = target;
                self.samples.push(target);
                let len = self.samples.len();
                if len == 3 {
                    let p1 = self.samples[0];
                    let p2 = self.samples[1];
                    let p3 = self.samples[2];
                    let p0 = reflect(p1, p2);
                    self.emit_spline(env, p0, p1, p2, p3, false, batch)?;
                } else if len >= 4 {
                    let p0 = self.samples[len - 4];
                    let p1 = self.samples[len - 3];
                    let p2 = self.samples[len - 2];
                    let p3 = self.samples[len - 1];
                    self.emit_spline(env, p0, p1, p2, p3, false, batch)?;
                    if len > 4 {
                        let drop = len - 4;
                        self.samples.drain(0..drop);
                    }
                }
            }
        }
        Ok(())
    }

    fn finish_in(
        &mut self,
        env: &mut StampEnv<'_>,
        batch: &mut StampBatch,
    ) -> Result<(), DocumentError> {
        if !self.active {
            return Ok(());
        }
        let mut lagging = false;
        let use_spline = self.brush.stabilization != StabilizationMode::None;
        if use_spline {
            let len = self.samples.len();
            if len == 2 {
                let p1 = self.samples[0];
                let p2 = self.samples[1];
                let p0 = reflect(p1, p2);
                let p3 = reflect(p2, p1);
                self.emit_spline(env, p0, p1, p2, p3, false, batch)?;
            } else if len >= 3 {
                let p0 = self.samples[len - 3];
                let p1 = self.samples[len - 2];
                let p2 = self.samples[len - 1];
                let p3 = reflect(p2, p1);
                self.emit_spline(env, p0, p1, p2, p3, false, batch)?;
            }
            if let Some(&last) = self.samples.last() {
                let dx = f64::from(self.raw_last.x) - f64::from(last.x);
                let dy = f64::from(self.raw_last.y) - f64::from(last.y);
                if dx.hypot(dy) > 0.5 {
                    lagging = true;
                    let p1 = last;
                    let p2 = StrokeSample {
                        x: self.raw_last.x,
                        y: self.raw_last.y,
                        pressure: last.pressure * 0.25,
                        tilt_x: self.raw_last.tilt_x,
                        tilt_y: self.raw_last.tilt_y,
                    };
                    let p0 = if len >= 2 { self.samples[len - 2] } else { p1 };
                    let p3 = reflect(p2, p1);
                    self.emit_spline(env, p0, p1, p2, p3, true, batch)?;
                }
            }
        }

        let dx = f64::from(self.raw_last.x) - self.last_stamped.0;
        let dy = f64::from(self.raw_last.y) - self.last_stamped.1;
        let endpoint_gap = dx.hypot(dy);
        let endpoint_pressure = if self.raw_last.pressure > 0.0 {
            self.raw_last.pressure
        } else {
            self.smoothed.pressure
        };
        let final_pressure = if lagging {
            self.smoothed.pressure * 0.25
        } else {
            endpoint_pressure
        };
        if (endpoint_gap > 1.0e-4 || !self.has_stamped) && final_pressure > 0.0 {
            self.stamp_point(
                env,
                self.raw_last.x,
                self.raw_last.y,
                final_pressure,
                self.raw_last.tilt_x,
                self.raw_last.tilt_y,
                batch,
            )?;
        }

        self.active = false;
        self.samples.clear();
        self.distance_accum = 0.0;
        Ok(())
    }

    fn smooth(&mut self, raw: StrokeSample) -> StrokeSample {
        let strength = (self.brush.stabilizer / 10.0).clamp(0.0, 1.0);
        match self.brush.stabilization {
            StabilizationMode::None => raw,
            StabilizationMode::Basic => {
                self.smoothed.pressure += 0.5 * (raw.pressure - self.smoothed.pressure);
                StrokeSample {
                    x: raw.x,
                    y: raw.y,
                    pressure: self.smoothed.pressure,
                    tilt_x: raw.tilt_x,
                    tilt_y: raw.tilt_y,
                }
            }
            StabilizationMode::Weighted => {
                let alpha = 1.0 - 0.72 * strength.min(0.95);
                self.smoothed.x += (raw.x - self.smoothed.x) * alpha;
                self.smoothed.y += (raw.y - self.smoothed.y) * alpha;
                self.smoothed.pressure += 0.45 * (raw.pressure - self.smoothed.pressure);
                StrokeSample {
                    x: self.smoothed.x,
                    y: self.smoothed.y,
                    pressure: self.smoothed.pressure,
                    tilt_x: raw.tilt_x,
                    tilt_y: raw.tilt_y,
                }
            }
            StabilizationMode::Stabilizer => {
                let leash = 4.0 + self.brush.stabilizer.clamp(0.0, 10.0) * 3.0;
                let dx = raw.x - self.smoothed.x;
                let dy = raw.y - self.smoothed.y;
                let distance = dx.hypot(dy);
                if distance > leash && distance > 0.0 {
                    let excess = distance - leash;
                    self.smoothed.x += (dx / distance) * excess;
                    self.smoothed.y += (dy / distance) * excess;
                }
                self.smoothed.pressure += 0.35 * (raw.pressure - self.smoothed.pressure);
                StrokeSample {
                    x: self.smoothed.x,
                    y: self.smoothed.y,
                    pressure: self.smoothed.pressure,
                    tilt_x: raw.tilt_x,
                    tilt_y: raw.tilt_y,
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_spline(
        &mut self,
        env: &mut StampEnv<'_>,
        p0: StrokeSample,
        p1: StrokeSample,
        p2: StrokeSample,
        p3: StrokeSample,
        is_tapering: bool,
        batch: &mut StampBatch,
    ) -> Result<(), DocumentError> {
        let chord = (f64::from(p2.x) - f64::from(p1.x)).hypot(f64::from(p2.y) - f64::from(p1.y));
        if chord < 0.25 {
            return Ok(());
        }
        let steps = ((chord * 2.5).ceil() as usize).max(8);
        let mut prev = p1;
        for step in 1..=steps {
            let t = step as f64 / steps as f64;
            let mut current = catmull(p0, p1, p2, p3, t);
            if is_tapering {
                let taper = (1.0 - t * 0.85).max(0.0) as f32;
                current.pressure *= taper;
            }
            self.emit_segment(env, prev, current, batch)?;
            prev = current;
        }
        Ok(())
    }

    fn emit_segment(
        &mut self,
        env: &mut StampEnv<'_>,
        a: StrokeSample,
        b: StrokeSample,
        batch: &mut StampBatch,
    ) -> Result<(), DocumentError> {
        let dx = f64::from(b.x) - f64::from(a.x);
        let dy = f64::from(b.y) - f64::from(a.y);
        let total = dx.hypot(dy);
        if total <= 1.0e-12 {
            return Ok(());
        }
        let spacing = f64::from(self.brush.spacing);
        let mut dist_from_a = 0.0;
        let mut remaining = self.distance_accum;
        loop {
            if remaining + (total - dist_from_a) < spacing - 1.0e-12 {
                break;
            }
            let need = (spacing - remaining).max(0.0);
            let t = ((dist_from_a + need) / total).clamp(0.0, 1.0);
            let sample = lerp_sample(a, b, t);
            self.stamp_point(
                env,
                sample.x,
                sample.y,
                sample.pressure,
                sample.tilt_x,
                sample.tilt_y,
                batch,
            )?;
            dist_from_a += need;
            remaining = 0.0;
            if dist_from_a >= total - 1.0e-12 {
                break;
            }
        }
        self.distance_accum = (remaining + (total - dist_from_a)).max(0.0);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn stamp_point(
        &mut self,
        env: &mut StampEnv<'_>,
        x: f32,
        y: f32,
        pressure: f32,
        tilt_x: f32,
        tilt_y: f32,
        batch: &mut StampBatch,
    ) -> Result<(), DocumentError> {
        let pressure = clamp_pressure(pressure);
        if pressure <= 0.0 {
            return Ok(());
        }
        if self.total_dabs >= MAX_DABS_PER_STROKE {
            return Err(DocumentError::StrokeError(
                "stroke would generate too many dabs",
            ));
        }
        self.total_dabs += 1;
        batch.dabs += 1;
        self.last_stamped = (f64::from(x), f64::from(y));
        self.has_stamped = true;
        stamp_dab(
            env,
            f64::from(x),
            f64::from(y),
            pressure,
            clamp_tilt(tilt_x),
            clamp_tilt(tilt_y),
            batch,
        );
        Ok(())
    }
}

fn samples_equal(a: StrokeSample, b: StrokeSample) -> bool {
    (a.x - b.x).abs() < 1.0e-6
        && (a.y - b.y).abs() < 1.0e-6
        && (a.pressure - b.pressure).abs() < 1.0e-6
        && (a.tilt_x - b.tilt_x).abs() < 1.0e-6
        && (a.tilt_y - b.tilt_y).abs() < 1.0e-6
}

fn stamp_env<'a>(
    document: &'a mut Document,
    layer: LayerId,
    selection: Option<&'a SelectionMask>,
    mode: StrokeMode,
    brush: Brush,
) -> Result<StampEnv<'a>, DocumentError> {
    document.ensure_active()?;
    let (width, height, alpha_lock) = {
        let layer_ref = document
            .layer(layer)
            .ok_or(DocumentError::LayerNotFound(layer))?;
        if !layer_ref.is_paint() {
            return Err(DocumentError::LayerNotPaint(layer));
        }
        (document.width(), document.height(), layer_ref.alpha_lock())
    };
    let grid = document.paint_tiles_mut(layer)?;
    Ok(StampEnv {
        grid,
        width,
        height,
        mode,
        brush,
        selection,
        alpha_lock,
    })
}

fn finish_batch(env: &mut StampEnv<'_>, batch: StampBatch) -> StrokeResult {
    // Paint only adds pixels, so its dirty tiles never become empty. Erasing
    // can empty a tile; only its dirty tiles need the emptiness check, which
    // keeps the per-event cost proportional to the touched tiles.
    if matches!(env.mode, StrokeMode::Erase) {
        for &coord in &batch.dirty {
            if env.grid.tile(coord).is_some_and(|tile| tile.is_empty()) {
                env.grid.remove_tile(coord);
            }
        }
    }
    StrokeResult {
        dirty_tiles: batch.dirty.into_iter().collect(),
        dabs: batch.dabs,
    }
}

fn stamp_dab(
    env: &mut StampEnv<'_>,
    cx: f64,
    cy: f64,
    pressure: f32,
    tilt_x: f32,
    tilt_y: f32,
    batch: &mut StampBatch,
) {
    let brush = &env.brush;
    let pressure = f64::from(pressure);
    if pressure <= 0.0 {
        return;
    }
    let gamma = f64::from(brush.pressure_curve.clamp(0.1, 8.0));
    let shaped = pressure.powf(gamma);
    let base_radius = f64::from(brush.radius);
    let radius = (base_radius * (0.15 + 0.85 * shaped)).max(0.35);
    let hardness = f64::from(brush.hardness.clamp(0.0, 1.0));
    let inner = (radius * hardness - 0.75).max(0.0);
    let inv_fade = 1.0 / (radius - inner).max(1.0e-4);

    let tilt_magnitude = (f64::from(tilt_x) * f64::from(tilt_x)
        + f64::from(tilt_y) * f64::from(tilt_y))
    .sqrt()
    .min(1.0);
    let tilt_amount = if brush.tilt_enabled {
        f64::from(brush.tilt_strength.clamp(0.0, 1.0)) * tilt_magnitude
    } else {
        0.0
    };
    let major_radius = radius * (1.0 + 0.8 * tilt_amount);
    let minor_radius = radius * (1.0 - 0.55 * tilt_amount).max(0.25);
    let bound = major_radius.max(minor_radius);
    let tilt_angle = f64::from(tilt_y).atan2(f64::from(tilt_x));
    let (sin_tilt, cos_tilt) = tilt_angle.sin_cos();
    let inv_major_sq = 1.0 / (major_radius * major_radius);
    let inv_minor_sq = 1.0 / (minor_radius * minor_radius);

    let flow_response = 0.35 + 0.65 * shaped;
    let flow = f64::from(brush.flow.clamp(0.0, 1.0)) * flow_response;
    let max_alpha = f64::from(brush.color.a);
    if flow <= 0.0 || max_alpha <= 0.0 {
        return;
    }

    let width = f64::from(env.width);
    let height = f64::from(env.height);
    let min_x_f = (cx - bound - 1.0).floor().clamp(0.0, width);
    let max_x_f = (cx + bound + 1.0).ceil().clamp(0.0, width);
    let min_y_f = (cy - bound - 1.0).floor().clamp(0.0, height);
    let max_y_f = (cy + bound + 1.0).ceil().clamp(0.0, height);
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
    let bound_sq = bound * bound;

    for ty in tile_min_y..=tile_max_y {
        for tx in tile_min_x..=tile_max_x {
            let coord = TileCoord::new(tx as u16, ty as u16);
            let tile_x0 = tx * TILE_SIZE;
            let tile_y0 = ty * TILE_SIZE;
            let x_start = min_x.max(tile_x0);
            let x_end = max_x.min(tile_x0 + TILE_SIZE);
            let y_start = min_y.max(tile_y0);
            let y_end = max_y.min(tile_y0 + TILE_SIZE);

            let existing = env.grid.tile(coord).is_some();
            if matches!(env.mode, StrokeMode::Erase) && !existing {
                continue;
            }
            let mut wrote = false;
            {
                let tile = match env.mode {
                    StrokeMode::Paint => env.grid.tile_mut_or_insert(coord),
                    StrokeMode::Erase => match env.grid.tile_mut_existing(coord) {
                        Some(tile) => tile,
                        None => continue,
                    },
                };
                for y in y_start..y_end {
                    let dy = f64::from(y) + 0.5 - cy;
                    let dy_sq = dy * dy;
                    for x in x_start..x_end {
                        let dx = f64::from(x) + 0.5 - cx;
                        if dx * dx + dy_sq > bound_sq {
                            continue;
                        }
                        let along = dx * cos_tilt + dy * sin_tilt;
                        let across = -dx * sin_tilt + dy * cos_tilt;
                        let norm_sq = along * along * inv_major_sq + across * across * inv_minor_sq;
                        if norm_sq > 1.0 {
                            continue;
                        }
                        if let Some(mask) = env.selection
                            && !mask.contains(x, y)
                        {
                            continue;
                        }
                        let distance = norm_sq.sqrt() * radius;
                        let coverage = if distance <= inner {
                            1.0
                        } else {
                            1.0 - (distance - inner) * inv_fade
                        };
                        if coverage <= 0.0 {
                            continue;
                        }
                        let sa = (max_alpha * flow * coverage).round();
                        if sa <= 0.0 {
                            continue;
                        }
                        let sa = sa.min(255.0) as u8;
                        let lx = x - tile_x0;
                        let ly = y - tile_y0;
                        let dst = tile.get(lx, ly);
                        let color = env.brush.color;
                        let out = match env.mode {
                            StrokeMode::Paint => {
                                if env.alpha_lock {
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
                                if env.alpha_lock {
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
            if wrote {
                batch.dirty.insert(coord);
            } else if matches!(env.mode, StrokeMode::Paint) && !existing {
                // A clip mask or zero coverage allocated a tile without
                // writing: drop it so painting keeps the grid sparse.
                env.grid.remove_tile(coord);
            }
        }
    }
}
