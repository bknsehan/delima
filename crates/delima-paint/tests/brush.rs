use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use delima_paint::Rgba8;
use delima_paint::document::Document;
use delima_paint::draft::DraftStore;
use delima_paint::model::PaintState;
use delima_paint::render::composite_region;
use delima_paint::selection::SelectionMask;
use delima_paint::stroke::{
    Brush, StabilizationMode, StrokeMode, StrokeSample, StrokeSession, apply_stroke,
    apply_stroke_with_mask,
};
use delima_paint::tile::TileCoord;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "delima-paint-brush-{}-{label}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }
    fn store(&self) -> DraftStore {
        DraftStore::new(self.path.join("drafts"))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn add_layer(doc: &mut Document) -> delima_paint::LayerId {
    doc.edit(|d| d.create_paint_layer("Ink", None)).unwrap()
}

fn stroke(
    document: &mut Document,
    layer: delima_paint::LayerId,
    mode: StrokeMode,
    brush: &Brush,
    samples: &[StrokeSample],
) -> delima_paint::StrokeResult {
    document
        .edit(|d| apply_stroke(d, layer, mode, brush, samples))
        .unwrap()
}

fn doc(size: u32) -> (Document, delima_paint::LayerId) {
    let mut document = Document::new(size, size).unwrap();
    let layer = add_layer(&mut document);
    (document, layer)
}

fn brush(color: Rgba8, radius: f32, spacing: f32) -> Brush {
    let mut brush = Brush::new(color, radius, spacing);
    brush.hardness = 1.0;
    brush
}

fn run_live(
    document: &mut Document,
    layer: delima_paint::LayerId,
    brush: &Brush,
    samples: &[StrokeSample],
) -> Vec<TileCoord> {
    document.begin_transaction().unwrap();
    let mut session = StrokeSession::new(StrokeMode::Paint, brush).unwrap();
    let mut all = std::collections::BTreeSet::new();
    let first = samples[0];
    all.extend(
        session
            .begin(document, layer, None, first)
            .unwrap()
            .dirty_tiles,
    );
    for &sample in &samples[1..] {
        all.extend(
            session
                .push(document, layer, None, sample)
                .unwrap()
                .dirty_tiles,
        );
    }
    all.extend(session.finish(document, layer, None).unwrap().dirty_tiles);
    document.commit_transaction().unwrap();
    all.into_iter().collect()
}

#[test]
fn live_session_matches_batch_stroke_pixels_and_tiles() {
    let samples: Vec<StrokeSample> = (0..64)
        .map(|i| {
            let t = i as f32 / 63.0;
            StrokeSample::new(
                10.0 + t * 110.0,
                20.0 + (t * 12.0).sin() * 20.0,
                0.2 + t * 0.8,
            )
        })
        .collect();
    let b = brush(Rgba8::new(200, 30, 90, 255), 5.0, 1.0);

    let (mut live_doc, live_layer) = doc(256);
    let live_tiles = run_live(&mut live_doc, live_layer, &b, &samples);

    let (mut batch_doc, batch_layer) = doc(256);
    let result = batch_doc
        .edit(|d| apply_stroke(d, batch_layer, StrokeMode::Paint, &b, &samples))
        .unwrap();

    assert_eq!(live_tiles, result.dirty_tiles);
    assert_eq!(
        composite_region(&live_doc, 0, 0, 256, 256).unwrap(),
        composite_region(&batch_doc, 0, 0, 256, 256).unwrap()
    );
}

#[test]
fn tap_and_short_stroke_produce_marks_and_one_undo_step() {
    let tmp = TempDir::new("tap");
    let mut state = PaintState::blank(64, 64, tmp.store()).unwrap();
    let layer = state.active_layer().unwrap();
    state.set_stabilization(StabilizationMode::None);
    state.set_color(Rgba8::new(255, 0, 0, 255));
    state.set_radius(2.0);
    state.pointer_down(20.5, 20.5, 1.0).unwrap();
    state.pointer_up(20.5, 20.5, 1.0).unwrap();
    assert!(state.document().pixel(layer, 20, 20).unwrap().a > 200);
    assert_eq!(state.document().undo_depth(), 1);
    state.undo().unwrap();
    assert_eq!(
        state.document().pixel(layer, 20, 20),
        Some(Rgba8::TRANSPARENT)
    );

    state.pointer_down(20.5, 20.5, 1.0).unwrap();
    state.pointer_move(22.0, 20.5, 1.0).unwrap();
    state.pointer_up(23.0, 20.5, 1.0).unwrap();
    assert!(state.document().pixel(layer, 20, 20).unwrap().a > 0);
    assert!(state.document().pixel(layer, 22, 20).unwrap().a > 0);
    assert_eq!(state.document().undo_depth(), 1);
}

#[test]
fn spacing_accumulates_across_events() {
    let mut document = Document::new(128, 128).unwrap();
    let layer = add_layer(&mut document);
    let mut b = brush(Rgba8::new(255, 0, 0, 255), 1.0, 4.0);
    b.stabilization = StabilizationMode::None;
    document.begin_transaction().unwrap();
    let mut session = StrokeSession::new(StrokeMode::Paint, &b).unwrap();
    let mut dabs = 0;
    dabs += session
        .begin(
            &mut document,
            layer,
            None,
            StrokeSample::new(10.5, 10.5, 1.0),
        )
        .unwrap()
        .dabs;
    // Each 1.5 px step must not stamp until the 4 px accumulator is crossed.
    for i in 1..=8 {
        dabs += session
            .push(
                &mut document,
                layer,
                None,
                StrokeSample::new(10.5 + i as f32 * 1.5, 10.5, 1.0),
            )
            .unwrap()
            .dabs;
    }
    dabs += session.finish(&mut document, layer, None).unwrap().dabs;
    document.commit_transaction().unwrap();
    // 12 px / 4 px spacing = 3 intermediate + initial + final endpoint.
    assert!(dabs >= 4 && dabs <= 6, "dabs={dabs}");
    assert!(document.pixel(layer, 22, 10).unwrap().a > 0);
}

#[test]
fn pressure_scales_size_and_flow_and_curve_changes_output() {
    let mut light = Document::new(64, 64).unwrap();
    let light_layer = add_layer(&mut light);
    let mut heavy = Document::new(64, 64).unwrap();
    let heavy_layer = add_layer(&mut heavy);
    let mut b = brush(Rgba8::new(10, 20, 30, 255), 8.0, 1.0);
    b.stabilization = StabilizationMode::None;
    stroke(
        &mut light,
        light_layer,
        StrokeMode::Paint,
        &b,
        &[StrokeSample::new(32.5, 32.5, 0.25)],
    );
    stroke(
        &mut heavy,
        heavy_layer,
        StrokeMode::Paint,
        &b,
        &[StrokeSample::new(32.5, 32.5, 1.0)],
    );
    let light_px = light.pixel(light_layer, 32, 32).unwrap();
    let heavy_px = heavy.pixel(heavy_layer, 32, 32).unwrap();
    assert!(
        light_px.a < heavy_px.a,
        "light {:?} heavy {:?}",
        light_px,
        heavy_px
    );
    let light_count = (0..64)
        .flat_map(|y| (0..64).map(move |x| (x, y)))
        .filter(|&(x, y)| light.pixel(light_layer, x, y).unwrap().a > 0)
        .count();
    let heavy_count = (0..64)
        .flat_map(|y| (0..64).map(move |x| (x, y)))
        .filter(|&(x, y)| heavy.pixel(heavy_layer, x, y).unwrap().a > 0)
        .count();
    assert!(
        light_count < heavy_count,
        "light_count={light_count} heavy_count={heavy_count}"
    );

    let mut curved = Document::new(64, 64).unwrap();
    let curved_layer = add_layer(&mut curved);
    b.pressure_curve = 2.0;
    stroke(
        &mut curved,
        curved_layer,
        StrokeMode::Paint,
        &b,
        &[StrokeSample::new(32.5, 32.5, 0.5)],
    );
    let curved_px = curved.pixel(curved_layer, 32, 32).unwrap();
    let mut linear = Document::new(64, 64).unwrap();
    let linear_layer = add_layer(&mut linear);
    b.pressure_curve = 1.0;
    stroke(
        &mut linear,
        linear_layer,
        StrokeMode::Paint,
        &b,
        &[StrokeSample::new(32.5, 32.5, 0.5)],
    );
    assert!(curved_px.a < linear.pixel(linear_layer, 32, 32).unwrap().a);
}

#[test]
fn deterministic_tilt_orients_dab_ellipse() {
    let mut flat = Document::new(64, 64).unwrap();
    let flat_layer = add_layer(&mut flat);
    let mut tilted = Document::new(64, 64).unwrap();
    let tilted_layer = add_layer(&mut tilted);
    let mut b = brush(Rgba8::new(255, 0, 0, 255), 8.0, 1.0);
    b.stabilization = StabilizationMode::None;
    b.tilt_enabled = true;
    b.tilt_strength = 0.65;
    stroke(
        &mut flat,
        flat_layer,
        StrokeMode::Paint,
        &b,
        &[StrokeSample::new(32.5, 32.5, 1.0)],
    );
    stroke(
        &mut tilted,
        tilted_layer,
        StrokeMode::Paint,
        &b,
        &[StrokeSample::new(32.5, 32.5, 1.0).with_tilt(1.0, 0.0)],
    );
    let flat_x = (0..64)
        .filter(|&x| flat.pixel(flat_layer, x, 32).unwrap().a > 0)
        .count();
    let tilted_x = (0..64)
        .filter(|&x| tilted.pixel(tilted_layer, x, 32).unwrap().a > 0)
        .count();
    let flat_y = (0..64)
        .filter(|&y| flat.pixel(flat_layer, 32, y).unwrap().a > 0)
        .count();
    let tilted_y = (0..64)
        .filter(|&y| tilted.pixel(tilted_layer, 32, y).unwrap().a > 0)
        .count();
    assert!(tilted_x > flat_x, "tilt x {tilted_x} flat {flat_x}");
    assert!(tilted_y < flat_y, "tilt y {tilted_y} flat {flat_y}");
}

#[test]
fn fast_curve_stays_smooth_and_reaches_end() {
    let samples: Vec<StrokeSample> = (0..=40)
        .map(|i| {
            let t = i as f32 / 40.0;
            StrokeSample::new(
                10.0 + t * 100.0,
                60.0 + (t * std::f32::consts::TAU).sin() * 25.0,
                1.0,
            )
        })
        .collect();
    let (mut document, layer) = doc(128);
    let mut b = brush(Rgba8::new(0, 0, 255, 255), 2.0, 1.0);
    b.stabilization = StabilizationMode::Weighted;
    b.stabilizer = 5.0;
    let result = document
        .edit(|d| apply_stroke(d, layer, StrokeMode::Paint, &b, &samples))
        .unwrap();
    assert!(!result.dirty_tiles.is_empty());
    assert!(
        document.pixel(layer, 109, 60).unwrap().a > 0
            || document.pixel(layer, 108, 60).unwrap().a > 0
    );
    assert!(document.pixel(layer, 10, 60).unwrap().a > 0);
}

#[test]
fn erasing_respects_selection_and_alpha_lock() {
    let (mut document, layer) = doc(64);
    let red = brush(Rgba8::new(255, 0, 0, 255), 4.0, 1.0);
    stroke(
        &mut document,
        layer,
        StrokeMode::Paint,
        &red,
        &[StrokeSample::new(32.5, 32.5, 1.0)],
    );
    let mask = SelectionMask::from_rect(64, 64, 0.0, 0.0, 30.0, 64.0);
    let erase = brush(Rgba8::new(0, 0, 0, 255), 8.0, 1.0);
    document
        .edit(|d| {
            apply_stroke_with_mask(
                d,
                layer,
                StrokeMode::Erase,
                &erase,
                &[StrokeSample::new(32.5, 32.5, 1.0)],
                Some(&mask),
            )
        })
        .unwrap();
    // Selection clips at x < 30, so x=32 remains painted.
    assert!(document.pixel(layer, 32, 32).unwrap().a > 0);
    assert_eq!(document.pixel(layer, 28, 32).unwrap().a, 0);

    let mut locked = Document::new(64, 64).unwrap();
    let locked_layer = add_layer(&mut locked);
    stroke(
        &mut locked,
        locked_layer,
        StrokeMode::Paint,
        &red,
        &[StrokeSample::new(32.5, 32.5, 1.0)],
    );
    locked
        .edit(|d| d.set_layer_alpha_lock(locked_layer, true))
        .unwrap();
    stroke(
        &mut locked,
        locked_layer,
        StrokeMode::Erase,
        &erase,
        &[StrokeSample::new(32.5, 32.5, 1.0)],
    );
    assert!(locked.pixel(locked_layer, 32, 32).unwrap().a > 0);
}

#[test]
fn cancellation_restores_previous_pixels_and_no_history() {
    let tmp = TempDir::new("cancel");
    let mut state = PaintState::blank(64, 64, tmp.store()).unwrap();
    let layer = state.active_layer().unwrap();
    state.set_stabilization(StabilizationMode::None);
    state.pointer_down(10.5, 10.5, 1.0).unwrap();
    state.pointer_move(40.5, 10.5, 1.0).unwrap();
    let before = state.document().pixel(layer, 20, 10).unwrap();
    assert!(before.a > 0);
    let cancelled = state.pointer_cancel().unwrap();
    assert!(!cancelled.dirty_tiles.is_empty());
    assert_eq!(
        state.document().pixel(layer, 20, 10),
        Some(Rgba8::TRANSPARENT)
    );
    assert_eq!(state.document().undo_depth(), 0);
    assert!(!state.is_dirty());
}

#[test]
fn stabilizer_modes_are_selectable_and_end_at_release_point() {
    for mode in StabilizationMode::ALL {
        let tmp = TempDir::new("mode");
        let mut state = PaintState::blank(128, 96, tmp.store()).unwrap();
        let layer = state.active_layer().unwrap();
        state.set_stabilization(mode);
        state.set_stabilizer(if mode == StabilizationMode::None {
            0.0
        } else {
            6.0
        });
        state.set_color(Rgba8::new(255, 0, 0, 255));
        state.set_radius(1.5);
        state.set_opacity(1.0);
        state.set_hardness(1.0);
        state.pointer_down(20.5, 48.5, 1.0).unwrap();
        for &(x, y) in &[(35.5, 30.5), (55.5, 65.5), (80.5, 30.5), (95.5, 48.5)] {
            state.pointer_move(x, y, 1.0).unwrap();
        }
        state.pointer_up(100.5, 48.5, 1.0).unwrap();
        assert!(
            state.document().pixel(layer, 100, 48).unwrap().a > 0,
            "mode {mode:?} missed release endpoint"
        );
        assert_eq!(
            state.document().undo_depth(),
            1,
            "mode {mode:?} should be one undo step"
        );
        let mut any = false;
        for y in 0..96 {
            for x in 0..128 {
                if state.document().pixel(layer, x, y).unwrap().a > 0 {
                    any = true;
                }
            }
        }
        assert!(any, "mode {mode:?} produced no pixels");
    }
}

#[test]
fn pressure_and_tilt_are_deterministic() {
    let samples: Vec<StrokeSample> = (0..=32)
        .map(|i| {
            let t = i as f32 / 32.0;
            StrokeSample::new(
                10.0 + t * 90.0,
                40.0 + (t * 6.0).sin() * 10.0,
                0.1 + t * 0.9,
            )
            .with_tilt(t, -t * 0.5)
        })
        .collect();
    let mut b = brush(Rgba8::new(20, 40, 200, 255), 6.0, 1.0);
    b.stabilization = StabilizationMode::Weighted;
    b.stabilizer = 3.0;
    let (mut first, first_layer) = doc(128);
    let (mut second, second_layer) = doc(128);
    let first_result = first
        .edit(|d| apply_stroke(d, first_layer, StrokeMode::Paint, &b, &samples))
        .unwrap();
    let second_result = second
        .edit(|d| apply_stroke(d, second_layer, StrokeMode::Paint, &b, &samples))
        .unwrap();
    assert_eq!(first_result, second_result);
    assert_eq!(
        composite_region(&first, 0, 0, 128, 128).unwrap(),
        composite_region(&second, 0, 0, 128, 128).unwrap()
    );
}

#[test]
fn long_stroke_stays_one_undo_step_and_reaches_end() {
    let tmp = TempDir::new("long");
    let mut state = PaintState::blank(512, 256, tmp.store()).unwrap();
    let layer = state.active_layer().unwrap();
    state.set_stabilization(StabilizationMode::Weighted);
    state.set_stabilizer(4.0);
    state.set_color(Rgba8::new(20, 40, 200, 255));
    state.set_radius(2.0);
    state.set_opacity(1.0);
    state.set_hardness(0.85);
    let count = 600usize;
    let first = StrokeSample::new(20.5, 128.5, 0.4);
    state
        .pointer_down_with_tilt(first.x, first.y, first.pressure, 0.0, 0.0)
        .unwrap();
    for i in 1..count {
        let t = i as f32 / (count - 1) as f32;
        let x = 20.5 + t * 470.0;
        let y = 128.5 + (t * 12.0).sin() * 40.0;
        let pressure = 0.4 + 0.6 * t;
        state
            .pointer_move_with_tilt(x, y, pressure, (t - 0.5) * 0.6, 0.2)
            .unwrap();
    }
    let last = StrokeSample::new(490.5, 128.5, 1.0);
    state
        .pointer_up_with_tilt(last.x, last.y, last.pressure, 0.0, 0.2)
        .unwrap();
    assert_eq!(state.document().undo_depth(), 1);
    assert!(state.document().pixel(layer, 490, 128).unwrap().a > 0);
    assert!(state.document().pixel(layer, 20, 128).unwrap().a > 0);
    state.undo().unwrap();
    assert_eq!(
        state.document().pixel(layer, 490, 128),
        Some(Rgba8::TRANSPARENT)
    );
    assert_eq!(
        state.document().pixel(layer, 20, 128),
        Some(Rgba8::TRANSPARENT)
    );
    state.redo().unwrap();
    assert!(state.document().pixel(layer, 490, 128).unwrap().a > 0);
}

#[test]
fn pressure_tilt_stroke_survives_save_draft_and_png_export() {
    let tmp = TempDir::new("persist");
    let store = tmp.store();
    let mut state = PaintState::blank(96, 64, store.clone()).unwrap();
    state.set_stabilization(StabilizationMode::Weighted);
    state.set_stabilizer(2.0);
    state.set_color(Rgba8::new(180, 40, 60, 255));
    state.set_radius(4.0);
    state.set_opacity(1.0);
    state
        .pointer_down_with_tilt(12.5, 32.5, 0.3, 0.8, -0.2)
        .unwrap();
    for i in 1..=20 {
        let t = i as f32 / 20.0;
        state
            .pointer_move_with_tilt(
                12.5 + t * 70.0,
                32.5 + (t * 5.0).sin() * 8.0,
                0.3 + 0.7 * t,
                t * 0.8,
                -0.2,
            )
            .unwrap();
    }
    state
        .pointer_up_with_tilt(82.5, 32.5, 1.0, 0.8, -0.2)
        .unwrap();
    let expected = composite_region(state.document(), 0, 0, 96, 64).unwrap();

    state.write_draft().unwrap();
    let draft = store.read(delima_paint::UNTITLED_DRAFT_KEY).unwrap();
    let recovered = PaintState::from_draft_record(draft, store.clone()).unwrap();
    assert_eq!(
        composite_region(recovered.document(), 0, 0, 96, 64).unwrap(),
        expected
    );

    let project = tmp.path.join("brush.delimapaint");
    state.save_project_to(&project).unwrap();
    let reopened = PaintState::open_project(&project, store).unwrap();
    assert_eq!(
        composite_region(reopened.document(), 0, 0, 96, 64).unwrap(),
        expected
    );

    let exported = state.export_png_to(&tmp.path.join("brush")).unwrap();
    let decoded = delima_paint::png::decode_png(&exported).unwrap();
    assert_eq!((decoded.width, decoded.height), (96, 64));
    assert!(decoded.rgba.iter().any(|&byte| byte != 0));
}

#[test]
fn existing_project_fixtures_decode_and_reencode_byte_identically() {
    // .delimapaint compatibility: the shipped artwork files must still decode
    // and produce the same canonical bytes.
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("artwork");
    let mut checked = 0;
    for entry in fs::read_dir(&root).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("delimapaint") {
            continue;
        }
        let bytes = fs::read(&path).unwrap();
        let document = delima_paint::format::decode(&bytes)
            .unwrap_or_else(|error| panic!("{} failed to decode: {error}", path.display()));
        assert_eq!(
            delima_paint::format::encode(&document),
            bytes,
            "{} did not re-encode canonically",
            path.display()
        );
        checked += 1;
    }
    assert!(checked >= 2, "expected artwork fixtures, found {checked}");
}
