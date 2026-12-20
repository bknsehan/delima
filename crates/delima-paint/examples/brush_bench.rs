//! Deterministic synthetic sample-processing benchmark for the Paint stroke
//! engine. Runs the same short and long input sequences against the live
//! incremental session and reports median/tail per-event processing time and
//! affected tile counts.
//!
//! This binary is only a measurement harness; it is not linked into the app.

use std::time::Instant;

use delima_paint::Rgba8;
use delima_paint::document::Document;
use delima_paint::draft::DraftStore;
use delima_paint::model::{MOUSE_PRESSURE, PaintState};
use delima_paint::stroke::{Brush, StabilizationMode, StrokeMode, StrokeSample, apply_stroke};

fn percentile(sorted: &[u64], fraction: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let index = ((sorted.len() as f64 - 1.0) * fraction).round() as usize;
    sorted[index.min(sorted.len() - 1)]
}

fn summarize(label: &str, mut values: Vec<u64>, mut tiles: Vec<usize>) {
    values.sort_unstable();
    tiles.sort_unstable();
    let median = values[values.len() / 2];
    let p95 = percentile(&values, 0.95);
    let p99 = percentile(&values, 0.99);
    let max = *values.last().unwrap_or(&0);
    let median_tiles = tiles[tiles.len() / 2];
    let max_tiles = *tiles.last().unwrap_or(&0);
    println!(
        "{label}: events={} process_us median={} p95={} p99={} max={} tiles median={} max={}",
        values.len(),
        median,
        p95,
        p99,
        max,
        median_tiles,
        max_tiles
    );
}

fn sequence(kind: &str) -> Vec<StrokeSample> {
    match kind {
        "tap" => vec![StrokeSample::new(64.5, 64.5, 1.0)],
        "short" => (0..48)
            .map(|i| {
                let t = i as f32 / 47.0;
                StrokeSample::new(
                    20.0 + t * 180.0,
                    100.0 + (t * 4.0).sin() * 18.0,
                    0.25 + 0.75 * t,
                )
                .with_tilt((t - 0.5) * 0.8, 0.25)
            })
            .collect(),
        "long" => (0..1200)
            .map(|i| {
                let t = i as f32 / 1199.0;
                StrokeSample::new(
                    20.0 + t * 1800.0,
                    300.0 + (t * 30.0).sin() * 120.0 + (t * 90.0).cos() * 20.0,
                    0.15 + 0.85 * (t * 3.0).sin().abs(),
                )
                .with_tilt((t * 4.0).sin(), (t * 2.0).cos() * 0.6)
            })
            .collect(),
        "long_inbounds" => (0..1200)
            .map(|i| {
                let t = i as f32 / 1199.0;
                StrokeSample::new(
                    20.0 + t * 880.0,
                    320.0 + (t * 30.0).sin() * 110.0 + (t * 90.0).cos() * 18.0,
                    0.2 + 0.8 * (t * 3.0).sin().abs(),
                )
            })
            .collect(),
        "fast_curve" => (0..160)
            .map(|i| {
                let t = i as f32 / 159.0;
                let angle = t * std::f32::consts::TAU * 1.5;
                StrokeSample::new(
                    320.0 + angle.cos() * 220.0,
                    240.0 + angle.sin() * 150.0,
                    1.0,
                )
                .with_tilt(angle.cos(), angle.sin())
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn brush(stabilization: StabilizationMode, stabilizer: f32) -> Brush {
    let mut brush = Brush::new(Rgba8::new(31, 37, 51, 255), 8.0, 1.0);
    brush.hardness = 0.85;
    brush.flow = 1.0;
    brush.pressure_curve = 1.0;
    brush.tilt_enabled = true;
    brush.tilt_strength = 0.65;
    brush.stabilization = stabilization;
    brush.stabilizer = stabilizer;
    brush
}

fn run_session(label: &str, samples: &[StrokeSample], brush: &Brush, erase: bool) {
    let mut doc = Document::new(2048, 1024).unwrap();
    let layer = doc.edit(|d| d.create_paint_layer("Ink", None)).unwrap();
    if erase {
        // Fill the whole layer so erasing changes pixels along the path.
        let mut fill = Brush::new(Rgba8::new(200, 200, 200, 255), 1200.0, 1.0);
        fill.hardness = 1.0;
        doc.edit(|d| {
            apply_stroke(
                d,
                layer,
                StrokeMode::Paint,
                &fill,
                &[
                    StrokeSample::new(1024.0, 512.0, 1.0),
                    StrokeSample::new(1025.0, 512.0, 1.0),
                ],
            )
        })
        .unwrap();
    }
    let mode = if erase {
        StrokeMode::Erase
    } else {
        StrokeMode::Paint
    };
    doc.begin_transaction().unwrap();
    let mut session = delima_paint::stroke::StrokeSession::new(mode, brush).unwrap();
    let mut times = Vec::with_capacity(samples.len() + 1);
    let mut tiles = Vec::with_capacity(samples.len() + 1);
    for (index, &sample) in samples.iter().enumerate() {
        let start = Instant::now();
        let result = if index == 0 {
            session.begin(&mut doc, layer, None, sample).unwrap()
        } else {
            session.push(&mut doc, layer, None, sample).unwrap()
        };
        times.push(start.elapsed().as_micros() as u64);
        tiles.push(result.dirty_tiles.len());
    }
    let start = Instant::now();
    let result = session.finish(&mut doc, layer, None).unwrap();
    times.push(start.elapsed().as_micros() as u64);
    tiles.push(result.dirty_tiles.len());
    doc.commit_transaction().unwrap();
    summarize(label, times, tiles);
}

fn run_paint_state(label: &str, samples: &[StrokeSample], seed: Rgba8) {
    let tmp = std::env::temp_dir().join(format!("delima-paint-bench-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let store = DraftStore::new(tmp.join("drafts"));
    let mut state = PaintState::blank(1024, 640, store).unwrap();
    state.set_stabilization(StabilizationMode::Weighted);
    state.set_stabilizer(3.0);
    state.set_color(seed);
    state.set_radius(8.0);
    let mut times = Vec::with_capacity(samples.len() + 1);
    let mut tiles = Vec::with_capacity(samples.len() + 1);
    for (index, &sample) in samples.iter().enumerate() {
        let start = Instant::now();
        let update = if index == 0 {
            state
                .pointer_down_with_tilt(
                    sample.x,
                    sample.y,
                    sample.pressure,
                    sample.tilt_x,
                    sample.tilt_y,
                )
                .unwrap()
        } else {
            state
                .pointer_move_with_tilt(
                    sample.x,
                    sample.y,
                    sample.pressure,
                    sample.tilt_x,
                    sample.tilt_y,
                )
                .unwrap()
        };
        times.push(start.elapsed().as_micros() as u64);
        tiles.push(update.dirty_tiles.len());
    }
    let last = *samples.last().unwrap();
    let start = Instant::now();
    let update = state
        .pointer_up_with_tilt(last.x, last.y, last.pressure, last.tilt_x, last.tilt_y)
        .unwrap();
    times.push(start.elapsed().as_micros() as u64);
    tiles.push(update.dirty_tiles.len());
    summarize(label, times, tiles);
    let _ = std::fs::remove_dir_all(&tmp);
}

fn flat_sequence(kind: &str) -> Vec<StrokeSample> {
    sequence(kind)
        .into_iter()
        .map(|sample| StrokeSample::new(sample.x, sample.y, sample.pressure))
        .collect()
}

fn main() {
    let _ = MOUSE_PRESSURE;
    for kind in ["tap", "short", "long", "fast_curve"] {
        let samples = sequence(kind);
        let b = brush(StabilizationMode::Weighted, 3.0);
        run_session(&format!("session_paint_{kind}"), &samples, &b, false);
        if kind == "long" {
            run_session(&format!("session_erase_{kind}"), &samples, &b, true);
        }
        let b_none = brush(StabilizationMode::None, 0.0);
        run_session(
            &format!("session_paint_none_{kind}"),
            &samples,
            &b_none,
            false,
        );
    }
    // Flat (zero-tilt) sequences match the baseline benchmark input exactly.
    let short = flat_sequence("short");
    let long = flat_sequence("long_inbounds");
    let long_wide = flat_sequence("long");
    let tap = flat_sequence("tap");
    let curve = flat_sequence("fast_curve");
    run_paint_state("state_tap", &tap, Rgba8::new(31, 37, 51, 255));
    run_paint_state("state_short", &short, Rgba8::new(31, 37, 51, 255));
    run_paint_state("state_long_inbounds", &long, Rgba8::new(31, 37, 51, 255));
    run_paint_state("state_long_wide", &long_wide, Rgba8::new(31, 37, 51, 255));
    run_paint_state("state_fast_curve", &curve, Rgba8::new(31, 37, 51, 255));
}
