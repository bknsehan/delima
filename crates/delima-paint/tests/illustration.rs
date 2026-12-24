use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use delima_paint::document::BlendMode;
use delima_paint::draft::DraftStore;
use delima_paint::effects::ImageEffects;
use delima_paint::model::{BrushMode, FillReference, GradientMode, LassoMode, PaintState, Tool};
use delima_paint::png::{decode_png, ExportOptions};
use delima_paint::renderer::composite_with_effects;
use delima_paint::Rgba8;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "delima-paint-illustration-{}-{label}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn store(&self) -> DraftStore {
        DraftStore::new(self.path().join("drafts"))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn paint_dot(state: &mut PaintState, x: f32, y: f32, radius: f32, color: Rgba8) {
    state.set_tool(Tool::Brush);
    state.set_color(color);
    state.set_opacity(1.0);
    state.set_radius(radius);
    state.pointer_down(x, y, 1.0).unwrap();
    state.pointer_up(x, y, 1.0).unwrap();
}

fn stroke_polyline(state: &mut PaintState, points: &[(f32, f32)], radius: f32, color: Rgba8) {
    state.set_tool(Tool::Brush);
    state.set_color(color);
    state.set_opacity(1.0);
    state.set_radius(radius);
    state.set_stabilizer(0.0);
    state.set_spacing(1.0);
    let first = points[0];
    state.pointer_down(first.0, first.1, 1.0).unwrap();
    for &(x, y) in &points[1..] {
        state.pointer_move(x, y, 1.0).unwrap();
    }
    let last = points[points.len() - 1];
    state.pointer_up(last.0, last.1, 1.0).unwrap();
}

fn near(a: u8, b: u8, slack: u8) -> bool {
    a.abs_diff(b) <= slack
}

#[test]
fn presets_and_stabilizer_smooth_noisy_path_and_reach_endpoint() {
    let tmp = TempDir::new("presets");
    let mut state = PaintState::blank(160, 120, tmp.store()).unwrap();
    assert!(state.apply_brush_preset(1));
    assert_eq!(state.brush_size(), 5.0);
    assert_eq!(state.opacity(), 0.8);
    assert_eq!(state.spacing(), 0.8);
    assert_eq!(state.stabilizer(), 5.0);
    assert!(!state.apply_brush_preset(99));
    assert_eq!(state.spacing(), 0.8);

    // High stabilization must damp a sharp zig-zag path and still catch up to
    // the final pointer position on release.
    let layer = state.active_layer().unwrap();
    state.set_tool(Tool::Brush);
    state.set_color(Rgba8::new(255, 0, 0, 255));
    state.set_opacity(1.0);
    state.set_radius(1.5);
    state.set_spacing(1.0);
    state.set_stabilizer(10.0);
    state.pointer_down(20.5, 60.5, 1.0).unwrap();
    for &(x, y) in &[(40.5, 80.5), (60.5, 40.5), (80.5, 80.5)] {
        state.pointer_move(x, y, 1.0).unwrap();
    }
    state.pointer_up(100.5, 60.5, 1.0).unwrap();

    let mut min_y = u32::MAX;
    let mut max_y = 0u32;
    let mut max_x = 0u32;
    for y in 0..120 {
        for x in 0..160 {
            let pixel = state.document().pixel(layer, x, y).unwrap();
            if pixel.a > 0 {
                min_y = min_y.min(y);
                max_y = max_y.max(y);
                max_x = max_x.max(x);
            }
        }
    }
    assert!(min_y >= 50 && max_y <= 70, "stabilized stroke y-range {min_y}..{max_y}");
    assert!(max_x >= 99, "stabilizer did not catch up to endpoint, max_x={max_x}");
}

#[test]
fn selection_clips_strokes_and_alpha_lock_protects_transparency() {
    let tmp = TempDir::new("selection-alpha");
    let mut state = PaintState::blank(120, 120, tmp.store()).unwrap();
    let layer = state.active_layer().unwrap();
    state.set_tool(Tool::Brush);
    state.set_color(Rgba8::new(255, 0, 0, 255));
    state.set_opacity(1.0);
    state.set_radius(2.0);
    state.set_stabilizer(0.0);
    assert!(state.set_selection_rect(20.0, 20.0, 60.0, 60.0));
    assert!(state.has_selection());
    state.pointer_down(10.5, 40.5, 1.0).unwrap();
    state.pointer_move(100.5, 40.5, 1.0).unwrap();
    state.pointer_up(100.5, 40.5, 1.0).unwrap();
    assert!(state.document().pixel(layer, 30, 40).unwrap().a > 0);
    assert!(state.document().pixel(layer, 50, 40).unwrap().a > 0);
    assert_eq!(state.document().pixel(layer, 10, 40), Some(Rgba8::TRANSPARENT));
    assert_eq!(state.document().pixel(layer, 80, 40), Some(Rgba8::TRANSPARENT));
    state.clear_selection();
    state.undo().unwrap();

    // Freehand polygon selection clips identically.
    let polygon = [(20.0, 20.0), (60.0, 20.0), (60.0, 60.0), (20.0, 60.0)];
    assert!(state.set_selection_polygon(&polygon));
    state.pointer_down(10.5, 40.5, 1.0).unwrap();
    state.pointer_move(100.5, 40.5, 1.0).unwrap();
    state.pointer_up(100.5, 40.5, 1.0).unwrap();
    assert!(state.document().pixel(layer, 30, 40).unwrap().a > 0);
    assert_eq!(state.document().pixel(layer, 80, 40), Some(Rgba8::TRANSPARENT));
    state.clear_selection();

    // Alpha lock preserves transparency while recoloring existing pixels.
    let tmp2 = TempDir::new("alpha-lock");
    let mut locked = PaintState::blank(80, 80, tmp2.store()).unwrap();
    let base = locked.active_layer().unwrap();
    paint_dot(&mut locked, 40.5, 40.5, 5.0, Rgba8::new(255, 0, 0, 255));
    let original = locked.document().pixel(base, 40, 40).unwrap();
    assert_eq!(original.a, 255);
    assert!(locked.set_layer_alpha_lock(base, true).unwrap());
    paint_dot(&mut locked, 40.5, 40.5, 8.0, Rgba8::new(0, 0, 255, 255));
    let recolored = locked.document().pixel(base, 40, 40).unwrap();
    assert_eq!(recolored.a, original.a);
    assert!(recolored.b > recolored.r);
    // Painting where the layer is transparent must do nothing.
    paint_dot(&mut locked, 10.5, 10.5, 4.0, Rgba8::new(0, 255, 0, 255));
    assert_eq!(locked.document().pixel(base, 10, 10), Some(Rgba8::TRANSPARENT));
    // Erasing under alpha lock is a no-op.
    let before_erase = locked.document().pixel(base, 40, 40).unwrap();
    locked.set_tool(Tool::Brush);
    locked.set_brush_mode(BrushMode::Erase);
    locked.pointer_down(40.5, 40.5, 1.0).unwrap();
    locked.pointer_up(40.5, 40.5, 1.0).unwrap();
    assert_eq!(locked.document().pixel(base, 40, 40), Some(before_erase));
    locked.set_layer_alpha_lock(base, false).unwrap();
    locked.set_tool(Tool::Brush);
    locked.set_brush_mode(BrushMode::Erase);
    locked.pointer_down(40.5, 40.5, 1.0).unwrap();
    locked.pointer_up(40.5, 40.5, 1.0).unwrap();
    assert_eq!(locked.document().pixel(base, 40, 40), Some(Rgba8::TRANSPARENT));
}

#[test]
fn eyedropper_samples_visible_layers_and_sets_color() {
    let tmp = TempDir::new("eyedropper");
    let mut state = PaintState::blank(80, 80, tmp.store()).unwrap();
    let lower = state.active_layer().unwrap();
    paint_dot(&mut state, 20.5, 20.5, 8.0, Rgba8::new(220, 30, 30, 255));
    let upper = state.add_layer().unwrap();
    paint_dot(&mut state, 20.5, 20.5, 3.0, Rgba8::new(20, 80, 230, 255));

    state.set_tool(Tool::Eyedropper);
    let picked = state.pick_color_at(20.5, 20.5).unwrap().unwrap();
    assert_eq!((picked.r, picked.g, picked.b), (20, 80, 230));
    assert_eq!(state.color(), picked);
    let picked_under = state.pick_color_at(26.5, 20.5).unwrap().unwrap();
    assert_eq!((picked_under.r, picked_under.g, picked_under.b), (220, 30, 30));
    assert_eq!(state.sample_color(60.5, 60.5).unwrap(), Some(Rgba8::TRANSPARENT));
    assert!(state.pick_color_at(60.5, 60.5).unwrap().is_none());
    assert!(state.select_layer(lower));
    assert_eq!(state.pick_color_at(20.5, 20.5).unwrap().unwrap().b, 230);
    assert_ne!(upper, lower);
}

#[test]
fn fill_tolerance_and_visible_reference_color_under_antialiased_line_art() {
    let tmp = TempDir::new("fill");
    let mut state = PaintState::blank(100, 100, tmp.store()).unwrap();
    let fill_layer = state.active_layer().unwrap();
    let line_layer = state.add_layer().unwrap();
    let black = Rgba8::new(0, 0, 0, 255);
    stroke_polyline(
        &mut state,
        &[
            (20.5, 20.5),
            (80.5, 20.5),
            (80.5, 80.5),
            (20.5, 80.5),
            (20.5, 20.5),
        ],
        2.0,
        black,
    );
    assert!(
        state.document().pixel(line_layer, 50, 20).unwrap().a > 150,
        "stroke core alpha {:?}",
        state.document().pixel(line_layer, 50, 20)
    );
    assert!(state.select_layer(fill_layer));

    state.set_tool(Tool::Fill);
    state.set_color(Rgba8::new(40, 90, 200, 255));
    state.set_fill_tolerance(40);
    state.set_fill_reference(FillReference::VisibleLayers);
    let update = state.fill_at(50.5, 50.5).unwrap();
    assert!(!update.dirty_tiles.is_empty());
    let blue = Rgba8::new(40, 90, 200, 255);
    assert_eq!(state.document().pixel(fill_layer, 50, 50), Some(blue));
    // Soft edge row (partial alpha) is colored underneath.
    assert_eq!(state.document().pixel(fill_layer, 50, 22), Some(blue));
    // Outside the closed line art and the line core remain untouched/hidden.
    assert_eq!(state.document().pixel(fill_layer, 5, 5), Some(Rgba8::TRANSPARENT));
    assert_eq!(state.document().pixel(fill_layer, 50, 20), Some(Rgba8::TRANSPARENT));
    assert!(
        state.document().pixel(line_layer, 50, 20).unwrap().a > 150,
        "stroke core alpha {:?}",
        state.document().pixel(line_layer, 50, 20)
    );

    // Active-layer reference cannot see the line art and floods the empty
    // active layer across the whole canvas (proving reference selection works).
    state.undo().unwrap();
    state.set_fill_reference(FillReference::ActiveLayer);
    state.fill_at(50.5, 50.5).unwrap();
    assert_eq!(state.document().pixel(fill_layer, 5, 5), Some(blue));
    state.undo().unwrap();
    assert_eq!(state.document().pixel(fill_layer, 5, 5), Some(Rgba8::TRANSPARENT));

    // Tolerance respects a selection clip.
    assert!(state.set_selection_rect(30.0, 30.0, 60.0, 60.0));
    state.set_fill_reference(FillReference::VisibleLayers);
    state.fill_at(45.5, 45.5).unwrap();
    assert_eq!(state.document().pixel(fill_layer, 45, 45), Some(blue));
    assert_eq!(state.document().pixel(fill_layer, 25, 25), Some(Rgba8::TRANSPARENT));
}

#[test]
fn blend_modes_clipping_opacity_and_layer_property_persistence() {
    let tmp = TempDir::new("blend");
    let mut state = PaintState::blank(64, 64, tmp.store()).unwrap();
    let base = state.active_layer().unwrap();
    paint_dot(&mut state, 30.5, 30.5, 16.0, Rgba8::new(200, 100, 50, 255));
    let top = state.add_layer().unwrap();
    paint_dot(&mut state, 30.5, 30.5, 16.0, Rgba8::new(128, 255, 255, 255));
    // Extend top beyond base to exercise clipping.
    paint_dot(&mut state, 5.5, 5.5, 4.0, Rgba8::new(128, 255, 255, 255));

    assert!(state.set_layer_blend_mode(top, BlendMode::Multiply).unwrap());
    let comp = delima_paint::render::composite_region(state.document(), 0, 0, 64, 64).unwrap();
    let center = comp[30 * 64 + 30];
    assert_eq!(center.a, 255);
    assert!(center.b < center.r && center.r <= 130, "multiply center {center:?}");

    assert!(state.set_layer_clipping(top, true).unwrap());
    let comp = delima_paint::render::composite_region(state.document(), 0, 0, 64, 64).unwrap();
    assert_eq!(comp[5 * 64 + 5], Rgba8::TRANSPARENT);
    assert!(comp[30 * 64 + 30].a == 255);

    assert!(state.set_layer_opacity(top, 128).unwrap());
    assert!(state.set_layer_alpha_lock(base, true).unwrap());
    let comp = delima_paint::render::composite_region(state.document(), 0, 0, 64, 64).unwrap();
    assert!(comp[30 * 64 + 30].a == 255);

    // Undo the opacity change only.
    assert!(state.set_layer_opacity(top, 255).unwrap());
    state.undo().unwrap();
    assert_eq!(state.document().layer(top).unwrap().opacity(), 128);

    let project = tmp.path().join("blend.delimapaint");
    state.save_project_to(&project).unwrap();
    let reopened = PaintState::open_project(&project, tmp.store()).unwrap();
    let top_layer = reopened.document().layer(top).unwrap();
    assert_eq!(top_layer.blend_mode(), BlendMode::Multiply);
    assert!(top_layer.clipping());
    assert_eq!(top_layer.opacity(), 128);
    assert!(reopened.document().layer(base).unwrap().alpha_lock());
    assert_eq!(reopened.image_effects(), ImageEffects::default());
}

#[test]
fn gradient_linear_radial_selection_and_undo() {
    let tmp = TempDir::new("gradient");
    let mut state = PaintState::blank(100, 50, tmp.store()).unwrap();
    let layer = state.active_layer().unwrap();
    state.set_tool(Tool::Gradient);
    state.set_color(Rgba8::new(255, 0, 0, 255));
    state.set_gradient_mode(GradientMode::Linear);
    let update = state.apply_gradient(0.5, 25.0, 99.5, 25.0).unwrap();
    assert!(!update.dirty_tiles.is_empty());
    let start = state.document().pixel(layer, 0, 25).unwrap();
    let middle = state.document().pixel(layer, 50, 25).unwrap();
    let end = state.document().pixel(layer, 99, 25).unwrap();
    assert!(start.a > 220);
    assert!(middle.a > 80 && middle.a < 190, "middle alpha {}", middle.a);
    assert!(end.a < 30, "end alpha {}", end.a);
    state.undo().unwrap();
    assert_eq!(state.document().pixel(layer, 0, 25), Some(Rgba8::TRANSPARENT));

    assert!(state.set_selection_rect(10.0, 10.0, 40.0, 40.0));
    state.set_gradient_mode(GradientMode::Radial);
    state.apply_gradient(25.0, 25.0, 25.0, 45.0).unwrap();
    let center = state.document().pixel(layer, 24, 24).unwrap();
    let inner = state.document().pixel(layer, 30, 30).unwrap();
    let outside_selection = state.document().pixel(layer, 5, 5).unwrap();
    assert!(center.a > inner.a);
    assert_eq!(outside_selection, Rgba8::TRANSPARENT);
    state.undo().unwrap();
    assert_eq!(state.document().pixel(layer, 24, 24), Some(Rgba8::TRANSPARENT));
}

#[test]
fn effects_preview_blur_commit_undo_and_native_roundtrip() {
    let tmp = TempDir::new("effects");
    let mut state = PaintState::blank(64, 64, tmp.store()).unwrap();
    let layer = state.active_layer().unwrap();
    paint_dot(&mut state, 32.5, 32.5, 3.0, Rgba8::new(220, 60, 40, 255));
    let raw_adjacent = state.document().pixel(layer, 38, 32).unwrap();
    assert_eq!(raw_adjacent.a, 0);

    let effects = ImageEffects {
        brightness: 20,
        contrast: 10,
        saturation: -100,
        hue: 15,
        blur: 2,
    };
    assert!(state.set_image_effects(effects).unwrap());
    assert_eq!(state.image_effects(), effects);
    let rendered = composite_with_effects(state.document(), effects).unwrap();
    let center = rendered[32 * 64 + 32];
    let adjacent = rendered[32 * 64 + 38];
    assert!(adjacent.a > 0, "blur should spread pixels into adjacent area");
    assert!(center.r == center.g && center.g == center.b, "grayscale saturation: {center:?}");

    let project = tmp.path().join("effects.delimapaint");
    state.save_project_to(&project).unwrap();
    let reopened = PaintState::open_project(&project, tmp.store()).unwrap();
    assert_eq!(reopened.image_effects(), effects);
    let reopened_rendered = composite_with_effects(reopened.document(), reopened.image_effects()).unwrap();
    assert_eq!(reopened_rendered[32 * 64 + 32], center);
    assert_eq!(reopened_rendered[32 * 64 + 38], adjacent);

    state.undo().unwrap();
    assert_eq!(state.image_effects(), ImageEffects::default());
    state.redo().unwrap();
    assert_eq!(state.image_effects(), effects);
}

#[test]
fn transform_crop_resize_export_dimensions_and_undo() {
    let tmp = TempDir::new("finishing");
    let mut state = PaintState::blank(100, 80, tmp.store()).unwrap();
    let layer = state.active_layer().unwrap();
    paint_dot(&mut state, 50.5, 40.5, 4.0, Rgba8::new(240, 20, 20, 255));
    assert!(state.document().pixel(layer, 50, 40).unwrap().a > 200);

    // Preview, cancel, then preview and apply with translation.
    state.begin_transform().unwrap();
    assert!(state.transform_params().is_some());
    state.update_transform(10.0, -5.0, 1.0, 0.0).unwrap();
    assert!(state.document().pixel(layer, 60, 35).unwrap().a > 200);
    assert_eq!(state.document().pixel(layer, 50, 40), Some(Rgba8::TRANSPARENT));
    assert!(state.cancel_transform().unwrap());
    assert!(state.document().pixel(layer, 50, 40).unwrap().a > 200);

    state.begin_transform().unwrap();
    state.update_transform(10.0, -5.0, 1.0, 0.0).unwrap();
    assert!(state.apply_transform().unwrap());
    assert!(state.document().pixel(layer, 60, 35).unwrap().a > 200);
    let depth = state.document().undo_depth();
    state.undo().unwrap();
    assert!(state.document().pixel(layer, 50, 40).unwrap().a > 200);
    assert_eq!(state.document().pixel(layer, 60, 35), Some(Rgba8::TRANSPARENT));
    state.redo().unwrap();
    assert_eq!(state.document().undo_depth(), depth);
    assert!(state.document().pixel(layer, 60, 35).unwrap().a > 200);
    state.undo().unwrap();

    // Crop shifts pixels and undo restores dimensions + pixels.
    state.crop_document(20, 10, 60, 50).unwrap();
    assert_eq!((state.document().width(), state.document().height()), (60, 50));
    assert!(state.document().pixel(layer, 30, 30).unwrap().a > 200);
    state.undo().unwrap();
    assert_eq!((state.document().width(), state.document().height()), (100, 80));
    assert!(state.document().pixel(layer, 50, 40).unwrap().a > 200);

    // Resize scales pixels and undo restores dimensions.
    state.resize_document(50, 40).unwrap();
    assert_eq!((state.document().width(), state.document().height()), (50, 40));
    assert!(state.document().pixel(layer, 25, 20).unwrap().a > 150);
    state.undo().unwrap();
    assert_eq!((state.document().width(), state.document().height()), (100, 80));
    assert!(state.document().pixel(layer, 50, 40).unwrap().a > 200);

    // Export with explicit dimensions and transparency toggles.
    let transparent_path = tmp.path().join("small-transparent.png");
    state
        .export_png_to_with_options(
            &transparent_path,
            ExportOptions {
                width: 64,
                height: 48,
                transparent: true,
            },
        )
        .unwrap();
    let decoded = decode_png(&transparent_path).unwrap();
    assert_eq!((decoded.width, decoded.height), (64, 48));
    let corner = &decoded.rgba[0..4];
    assert_eq!(corner, &[0, 0, 0, 0]);

    let opaque_path = tmp.path().join("small-opaque.png");
    state
        .export_png_to_with_options(
            &opaque_path,
            ExportOptions {
                width: 64,
                height: 48,
                transparent: false,
            },
        )
        .unwrap();
    let decoded = decode_png(&opaque_path).unwrap();
    assert_eq!(&decoded.rgba[0..4], &[255, 255, 255, 255]);
    // Dot scaled to roughly (32, 24) remains colored.
    let center_index = (24 * 64 + 32) * 4;
    assert!(decoded.rgba[center_index] > 150);
    assert_eq!(decoded.rgba[center_index + 3], 255);
}

#[test]
fn transform_preview_scale_and_rotation_and_cancel() {
    let tmp = TempDir::new("transform-transform");
    let mut state = PaintState::blank(100, 100, tmp.store()).unwrap();
    let layer = state.active_layer().unwrap();
    paint_dot(&mut state, 50.5, 50.5, 4.0, Rgba8::new(220, 40, 40, 255));
    assert_eq!(state.document().pixel(layer, 58, 50), Some(Rgba8::TRANSPARENT));
    state.begin_transform().unwrap();
    state.update_transform(0.0, 0.0, 2.0, 0.0).unwrap();
    assert!(state.document().pixel(layer, 58, 50).unwrap().a > 0);
    assert!(state.cancel_transform().unwrap());
    assert_eq!(state.document().pixel(layer, 58, 50), Some(Rgba8::TRANSPARENT));

    let mut rotated = PaintState::blank(100, 100, tmp.store()).unwrap();
    let rlayer = rotated.active_layer().unwrap();
    stroke_polyline(
        &mut rotated,
        &[(30.5, 50.5), (70.5, 50.5)],
        3.0,
        Rgba8::new(220, 40, 40, 255),
    );
    assert!(rotated.document().pixel(rlayer, 65, 50).unwrap().a > 0);
    assert_eq!(rotated.document().pixel(rlayer, 50, 65), Some(Rgba8::TRANSPARENT));
    rotated.begin_transform().unwrap();
    rotated.update_transform(0.0, 0.0, 1.0, 90.0).unwrap();
    assert!(rotated.document().pixel(rlayer, 50, 65).unwrap().a > 0);
    assert_eq!(rotated.document().pixel(rlayer, 65, 50), Some(Rgba8::TRANSPARENT));
    assert!(rotated.apply_transform().unwrap());
    rotated.undo().unwrap();
    assert!(rotated.document().pixel(rlayer, 65, 50).unwrap().a > 0);
    assert_eq!(rotated.document().pixel(rlayer, 50, 65), Some(Rgba8::TRANSPARENT));
}

#[test]
fn blend_modes_produce_distinct_expected_results() {
    let mut state = PaintState::blank(8, 8, TempDir::new("modes").store()).unwrap();
    let base = state.active_layer().unwrap();
    paint_dot(&mut state, 4.5, 4.5, 6.0, Rgba8::new(100, 100, 100, 255));
    let top = state.add_layer().unwrap();
    paint_dot(&mut state, 4.5, 4.5, 6.0, Rgba8::new(150, 150, 150, 255));
    for (mode, check) in [
        (BlendMode::Normal, (150u8, 150u8, 150u8)),
        (BlendMode::Multiply, (59, 59, 59)),
        (BlendMode::Screen, (191, 191, 191)),
        (BlendMode::Add, (250, 250, 250)),
        (BlendMode::Darken, (100, 100, 100)),
        (BlendMode::Lighten, (150, 150, 150)),
    ] {
        state.set_layer_blend_mode(top, mode).unwrap();
        let pixel = delima_paint::render::composite_region(state.document(), 4, 4, 1, 1)
            .unwrap()[0];
        assert!(
            near(pixel.r, check.0, 2) && near(pixel.g, check.1, 2) && near(pixel.b, check.2, 2),
            "mode {mode:?} got {pixel:?}, expected {check:?}"
        );
        assert_eq!(pixel.a, 255);
    }
    // Overlay and Soft Light remain alpha-correct and blended inside range.
    for mode in [BlendMode::Overlay, BlendMode::SoftLight] {
        state.set_layer_blend_mode(top, mode).unwrap();
        let pixel = delima_paint::render::composite_region(state.document(), 4, 4, 1, 1)
            .unwrap()[0];
        assert_eq!(pixel.a, 255);
        assert!(pixel.r > 100 && pixel.r < 200, "{mode:?} -> {pixel:?}");
    }
    let _ = base;
}

#[test]
fn floating_selection_transform_and_polygon_lasso_workflow() {
    let tmp = TempDir::new("floating-transform");
    let mut state = PaintState::blank(100, 80, tmp.store()).unwrap();
    let layer = state.active_layer().unwrap();
    paint_dot(&mut state, 30.5, 40.5, 3.0, Rgba8::new(230, 40, 40, 255));
    assert!(state.set_selection_rect(24.0, 34.0, 38.0, 48.0));
    assert!(state.copy_selection().is_some());
    let depth = state.document().undo_depth();
    assert!(state.paste_selection().unwrap());
    state.begin_transform().unwrap();
    state.update_transform(20.0, 0.0, 1.0, 0.0).unwrap();
    assert!(state.apply_transform().unwrap());
    assert_eq!(state.document().undo_depth(), depth + 1);
    // Paste origin (40, 50) + relative dot (6, 6) + transform dx 20.
    assert!(state.document().pixel(layer, 66, 56).unwrap().a > 0);
    state.undo().unwrap();
    assert_eq!(state.document().pixel(layer, 66, 56), Some(Rgba8::TRANSPARENT));

    state.clear_selection();
    state.set_lasso_mode(LassoMode::Polygon);
    assert!(!state.polygon_lasso_click(10.0, 10.0, false));
    assert!(!state.polygon_lasso_click(30.0, 10.0, false));
    assert!(!state.polygon_lasso_click(30.0, 30.0, false));
    assert!(state.polygon_lasso_click(10.0, 10.0, false));
    let mask = state.selection_mask().unwrap();
    assert!(mask.contains(20, 20));
    assert!(!mask.contains(5, 5));
}
