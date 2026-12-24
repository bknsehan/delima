use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use delima_paint::draft::DraftStore;
use delima_paint::model::{LassoMode, PASTE_OFFSET, PaintState, Tool};
use delima_paint::selection::SelectionShape;
use delima_paint::Rgba8;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "delima-paint-selection-tools-{}-{label}-{seq}",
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
    state.set_spacing(1.0);
    state.set_stabilizer(0.0);
    state.pointer_down(x, y, 1.0).unwrap();
    state.pointer_up(x, y, 1.0).unwrap();
}

fn layer_pixels(state: &PaintState) -> Vec<Rgba8> {
    let layer = state.active_layer().unwrap();
    let mut pixels = Vec::new();
    for y in 0..state.document().height() {
        for x in 0..state.document().width() {
            pixels.push(state.document().pixel(layer, x, y).unwrap());
        }
    }
    pixels
}

fn drag_move(state: &mut PaintState, from: (f32, f32), to: (f32, f32)) {
    state.set_tool(Tool::Move);
    state.pointer_down(from.0, from.1, 1.0).unwrap();
    state.pointer_move(to.0, to.1, 1.0).unwrap();
    state.pointer_up(to.0, to.1, 1.0).unwrap();
}

#[test]
fn copy_paste_commit_changes_pixels_and_is_one_undo_step() {
    let tmp = TempDir::new("copy-paste");
    let mut state = PaintState::blank(100, 100, tmp.store()).unwrap();
    let layer = state.active_layer().unwrap();
    paint_dot(&mut state, 20.5, 20.5, 2.0, Rgba8::new(255, 0, 0, 255));
    assert!(state.set_selection_rect(16.0, 16.0, 25.0, 25.0));

    let clipboard = state.copy_selection().expect("selection copy");
    assert_eq!((clipboard.width, clipboard.height), (9, 9));
    assert_eq!((clipboard.origin_x, clipboard.origin_y), (16, 16));
    assert_eq!(state.selection_clipboard(), Some(&clipboard));

    let depth = state.document().undo_depth();
    assert!(state.paste_selection().unwrap());
    assert!(state.has_floating_selection());
    assert!(state.commit_floating_selection().unwrap());
    assert!(!state.has_floating_selection());
    assert_eq!(state.document().undo_depth(), depth + 1);

    let pasted_x = 16 + PASTE_OFFSET as u32 + 4;
    let pasted_y = 16 + PASTE_OFFSET as u32 + 4;
    assert!(state.document().pixel(layer, pasted_x, pasted_y).unwrap().a > 0);
    state.undo().unwrap();
    assert_eq!(
        state.document().pixel(layer, pasted_x, pasted_y),
        Some(Rgba8::TRANSPARENT)
    );
    assert!(state.document().pixel(layer, 20, 20).unwrap().a > 0);
}

#[test]
fn cut_leaves_source_empty_and_paste_restores_it() {
    let tmp = TempDir::new("cut");
    let mut state = PaintState::blank(100, 100, tmp.store()).unwrap();
    let layer = state.active_layer().unwrap();
    paint_dot(&mut state, 20.5, 20.5, 2.0, Rgba8::new(20, 200, 40, 255));
    assert!(state.set_selection_rect(16.0, 16.0, 25.0, 25.0));

    assert!(state.cut_selection().unwrap());
    assert!(state.selection_clipboard().is_some());
    for y in 16..25 {
        for x in 16..25 {
            assert_eq!(state.document().pixel(layer, x, y), Some(Rgba8::TRANSPARENT));
        }
    }
    let depth = state.document().undo_depth();
    assert!(state.paste_selection().unwrap());
    assert!(state.commit_floating_selection().unwrap());
    assert_eq!(state.document().undo_depth(), depth + 1);
    let pasted_x = 16 + PASTE_OFFSET as u32 + 4;
    let pasted_y = 16 + PASTE_OFFSET as u32 + 4;
    assert!(state.document().pixel(layer, pasted_x, pasted_y).unwrap().a > 0);
    state.undo().unwrap();
    assert_eq!(
        state.document().pixel(layer, pasted_x, pasted_y),
        Some(Rgba8::TRANSPARENT)
    );
    state.undo().unwrap();
    assert!(state.document().pixel(layer, 20, 20).unwrap().a > 0);
}

#[test]
fn cancel_floating_selection_restores_byte_identical_pixels() {
    let tmp = TempDir::new("cancel");
    let mut state = PaintState::blank(80, 80, tmp.store()).unwrap();
    paint_dot(&mut state, 30.5, 30.5, 3.0, Rgba8::new(180, 40, 200, 255));
    assert!(state.set_selection_rect(24.0, 24.0, 40.0, 40.0));
    let before = layer_pixels(&state);
    let depth = state.document().undo_depth();

    assert!(state.duplicate_selection().unwrap());
    assert!(state.has_floating_selection());
    state.update_transform(11.0, -7.0, 1.25, 20.0).unwrap();
    assert_ne!(layer_pixels(&state), before);
    assert!(state.cancel_floating_selection().unwrap());
    assert!(!state.has_floating_selection());
    assert_eq!(layer_pixels(&state), before);
    assert_eq!(state.document().undo_depth(), depth);

    // Paste + transform + cancel is also byte-identical.
    state.copy_selection().unwrap();
    assert!(state.paste_selection().unwrap());
    state.update_transform(-9.0, 6.0, 0.8, -15.0).unwrap();
    assert_ne!(layer_pixels(&state), before);
    assert!(state.cancel_floating_selection().unwrap());
    assert_eq!(layer_pixels(&state), before);
    assert_eq!(state.document().undo_depth(), depth);
}

#[test]
fn paste_without_copy_and_copy_without_selection_are_noops() {
    let tmp = TempDir::new("noop");
    let mut state = PaintState::blank(40, 40, tmp.store()).unwrap();
    let before = layer_pixels(&state);
    let depth = state.document().undo_depth();

    assert!(state.copy_selection().is_none());
    assert!(!state.paste_selection().unwrap());
    assert!(!state.has_floating_selection());
    assert_eq!(state.document().undo_depth(), depth);
    assert_eq!(layer_pixels(&state), before);

    // Empty selection mask is also a no-op for copy and cut.
    assert!(!state.set_selection_rect(10.0, 10.0, 10.0, 10.0));
    assert!(state.copy_selection().is_none());
    assert!(!state.cut_selection().unwrap());
    assert!(!state.paste_selection().unwrap());
    assert_eq!(state.document().undo_depth(), depth);
}

#[test]
fn duplicate_identity_commits_nothing_and_transform_commits_one_step() {
    let tmp = TempDir::new("duplicate");
    let mut state = PaintState::blank(80, 80, tmp.store()).unwrap();
    let layer = state.active_layer().unwrap();
    paint_dot(&mut state, 20.5, 20.5, 2.0, Rgba8::new(250, 120, 10, 255));
    assert!(state.set_selection_rect(16.0, 16.0, 25.0, 25.0));
    let before = layer_pixels(&state);
    let depth = state.document().undo_depth();

    assert!(state.duplicate_selection().unwrap());
    assert!(state.has_floating_selection());
    assert_eq!(layer_pixels(&state), before);
    assert!(!state.commit_floating_selection().unwrap());
    assert!(!state.has_floating_selection());
    assert_eq!(state.document().undo_depth(), depth);
    assert_eq!(layer_pixels(&state), before);

    assert!(state.duplicate_selection().unwrap());
    state.update_transform(10.0, 0.0, 1.0, 0.0).unwrap();
    assert!(state.document().pixel(layer, 30, 20).unwrap().a > 0);
    assert_eq!(state.document().pixel(layer, 20, 20), Some(Rgba8::TRANSPARENT));
    assert!(state.commit_floating_selection().unwrap());
    assert_eq!(state.document().undo_depth(), depth + 1);
    state.undo().unwrap();
    assert_eq!(layer_pixels(&state), before);
}

#[test]
fn move_tool_moves_floating_selection_and_layer_otherwise() {
    let tmp = TempDir::new("move");
    let mut state = PaintState::blank(100, 80, tmp.store()).unwrap();
    let layer = state.active_layer().unwrap();
    paint_dot(&mut state, 20.5, 20.5, 2.0, Rgba8::new(10, 80, 240, 255));

    // No floating selection: the layer pixels move, one undo step.
    let depth = state.document().undo_depth();
    drag_move(&mut state, (20.5, 20.5), (35.5, 20.5));
    assert!(state.document().pixel(layer, 35, 20).unwrap().a > 0);
    assert_eq!(state.document().pixel(layer, 20, 20), Some(Rgba8::TRANSPARENT));
    assert_eq!(state.document().undo_depth(), depth + 1);
    state.undo().unwrap();
    assert!(state.document().pixel(layer, 20, 20).unwrap().a > 0);

    // Floating selection present: dragging moves the floating buffer and the
    // commit is the single undo step.
    assert!(state.set_selection_rect(16.0, 16.0, 25.0, 25.0));
    assert!(state.duplicate_selection().unwrap());
    let depth = state.document().undo_depth();
    drag_move(&mut state, (20.5, 20.5), (40.5, 20.5));
    assert!(state.has_floating_selection());
    assert_eq!(state.transform_params().map(|p| (p.0, p.1)), Some((20.0, 0.0)));
    assert_eq!(state.document().undo_depth(), depth);
    assert!(state.commit_floating_selection().unwrap());
    assert_eq!(state.document().undo_depth(), depth + 1);
    assert!(state.document().pixel(layer, 40, 20).unwrap().a > 0);
    assert_eq!(state.document().pixel(layer, 20, 20), Some(Rgba8::TRANSPARENT));
    state.undo().unwrap();
    assert!(state.document().pixel(layer, 20, 20).unwrap().a > 0);
}

#[test]
fn move_respects_selection_clipping_and_alpha_lock() {
    let tmp = TempDir::new("move-clip");
    let mut state = PaintState::blank(100, 60, tmp.store()).unwrap();
    let layer = state.active_layer().unwrap();
    paint_dot(&mut state, 20.5, 20.5, 2.0, Rgba8::new(220, 20, 20, 255));
    paint_dot(&mut state, 60.5, 20.5, 2.0, Rgba8::new(20, 220, 20, 255));
    assert!(state.set_selection_rect(16.0, 16.0, 25.0, 25.0));

    drag_move(&mut state, (20.5, 20.5), (30.5, 20.5));
    assert!(state.document().pixel(layer, 30, 20).unwrap().a > 0);
    assert_eq!(state.document().pixel(layer, 20, 20), Some(Rgba8::TRANSPARENT));
    assert!(state.document().pixel(layer, 60, 20).unwrap().a > 0);

    // Alpha lock blocks layer movement without creating history.
    state.clear_selection();
    let locked = state.active_layer().unwrap();
    let before = layer_pixels(&state);
    assert!(state.set_layer_alpha_lock(locked, true).unwrap());
    let depth = state.document().undo_depth();
    drag_move(&mut state, (30.5, 20.5), (45.5, 20.5));
    assert_eq!(layer_pixels(&state), before);
    assert_eq!(state.document().undo_depth(), depth);
}

#[test]
fn polygon_lasso_closes_on_first_vertex_and_cancels_on_escape() {
    let tmp = TempDir::new("polygon-lasso");
    let mut state = PaintState::blank(80, 80, tmp.store()).unwrap();
    assert_eq!(state.lasso_mode(), LassoMode::Freehand);
    state.set_lasso_mode(LassoMode::Polygon);
    assert_eq!(state.lasso_mode(), LassoMode::Polygon);
    assert!(!state.is_drawing_polygon_lasso());

    assert!(!state.polygon_lasso_click(10.0, 10.0, false));
    assert!(!state.polygon_lasso_click(40.0, 10.0, false));
    assert!(!state.polygon_lasso_click(40.0, 40.0, false));
    assert!(!state.polygon_lasso_click(10.0, 40.0, false));
    assert_eq!(state.polygon_lasso_vertices().len(), 4);
    assert!(state.polygon_lasso_click(11.0, 11.0, false));
    assert!(!state.is_drawing_polygon_lasso());
    assert!(matches!(state.selection_shape(), Some(SelectionShape::Polygon(_))));
    let mask = state.selection_mask().unwrap();
    assert!(mask.contains(25, 25));
    assert!(!mask.contains(5, 5));
    assert_eq!(mask.count(), 900);

    // Esc cancels an in-progress polygon without creating a selection.
    state.clear_selection();
    assert!(!state.polygon_lasso_click(50.0, 50.0, false));
    assert!(!state.polygon_lasso_click(70.0, 50.0, false));
    assert!(!state.polygon_lasso_click(70.0, 70.0, false));
    assert!(state.polygon_lasso_escape());
    assert!(!state.is_drawing_polygon_lasso());
    assert!(!state.has_selection());

    // Enter closes; double-click also closes.
    assert!(!state.polygon_lasso_click(5.0, 5.0, false));
    assert!(!state.polygon_lasso_click(15.0, 5.0, false));
    assert!(!state.polygon_lasso_click(15.0, 15.0, false));
    assert!(state.polygon_lasso_enter());
    assert!(state.has_selection());
    state.clear_selection();
    assert!(!state.polygon_lasso_click(20.0, 20.0, false));
    assert!(!state.polygon_lasso_click(35.0, 20.0, false));
    assert!(!state.polygon_lasso_click(35.0, 35.0, false));
    assert!(state.polygon_lasso_double_click(35.0, 35.0));
    assert!(state.has_selection());
}

fn paint_two_colour_fixture(state: &mut PaintState) {
    let blue = Rgba8::new(20, 40, 220, 255);
    let red = Rgba8::new(230, 30, 30, 255);
    state.set_tool(Tool::Fill);
    state.set_fill_tolerance(0);
    state.set_color(blue);
    state.fill_at(0.5, 0.5).unwrap();
    assert!(state.set_selection_rect(10.0, 8.0, 20.0, 14.0));
    state.set_color(red);
    state.fill_at(15.5, 11.5).unwrap();
    state.clear_selection();
}

#[test]
fn auto_catch_selects_exact_seed_region_and_is_stable() {
    let tmp = TempDir::new("auto-catch");
    let mut state = PaintState::blank(40, 30, tmp.store()).unwrap();
    paint_two_colour_fixture(&mut state);
    state.set_fill_tolerance(0);

    let result = state
        .auto_catch_selection_detailed(15.5, 11.5)
        .unwrap()
        .expect("seed region");
    assert!(!result.truncated);
    assert_eq!(result.mask.count(), 60);
    for y in 0..30 {
        for x in 0..40 {
            let expected = (10..20).contains(&x) && (8..14).contains(&y);
            assert_eq!(result.mask.contains(x, y), expected, "pixel ({x},{y})");
        }
    }
    let mask = state.selection_mask().unwrap().clone();
    let shape = state.selection_shape().cloned();
    assert!(matches!(shape, Some(SelectionShape::Polygon(_))));

    // Repeated runs are identical.
    let again = state
        .auto_catch_selection_detailed(15.5, 11.5)
        .unwrap()
        .expect("seed region");
    assert_eq!(again.mask, mask);
    assert_eq!(state.selection_shape().cloned(), shape);
    assert_eq!(state.selection_mask().cloned(), Some(mask));
}

#[test]
fn auto_catch_samples_visible_composite_with_hole_contour() {
    let tmp = TempDir::new("auto-catch-visible");
    let mut state = PaintState::blank(30, 30, tmp.store()).unwrap();
    let lower = state.active_layer().unwrap();
    let blue = Rgba8::new(20, 40, 220, 255);
    let red = Rgba8::new(230, 30, 30, 255);
    state.set_tool(Tool::Fill);
    state.set_fill_tolerance(0);
    state.set_color(blue);
    state.fill_at(0.5, 0.5).unwrap();
    assert_eq!(state.document().pixel(lower, 15, 15), Some(blue));

    let upper = state.add_layer().unwrap();
    assert!(state.set_selection_rect(10.0, 10.0, 20.0, 20.0));
    state.set_color(red);
    state.fill_at(15.5, 15.5).unwrap();
    state.clear_selection();
    assert_eq!(state.document().pixel(upper, 15, 15), Some(red));

    // Seed inside the upper red region.
    let red_result = state
        .auto_catch_selection_detailed(15.5, 15.5)
        .unwrap()
        .expect("red region");
    assert_eq!(red_result.mask.count(), 100);
    assert!(red_result.mask.contains(10, 10));
    assert!(!red_result.mask.contains(9, 9));

    // Seed on the lower blue region: the visible red rectangle is a hole.
    let blue_result = state
        .auto_catch_selection_detailed(5.5, 5.5)
        .unwrap()
        .expect("blue region");
    assert_eq!(blue_result.mask.count(), 900 - 100);
    assert!(!blue_result.mask.contains(15, 15));
    assert!(blue_result.mask.contains(5, 5));
}

#[test]
fn auto_catch_large_document_returns_within_bound() {
    let tmp = TempDir::new("auto-catch-large");
    let mut state = PaintState::blank(4096, 4096, tmp.store()).unwrap();
    paint_dot(&mut state, 2048.5, 2048.5, 4.0, Rgba8::new(240, 30, 30, 255));
    state.set_fill_tolerance(0);

    let started = Instant::now();
    let result = state
        .auto_catch_selection_detailed(2048.5, 2048.5)
        .unwrap()
        .expect("dot region");
    let elapsed = started.elapsed();
    eprintln!(
        "auto_catch 4096x4096: elapsed={:?} visited={} iterations={} pixels={}",
        elapsed,
        result.visited_pixels,
        result.iterations,
        result.mask.count()
    );
    assert!(!result.truncated);
    assert!(result.visited_pixels <= 4096);
    assert!(result.iterations <= 8192);
    assert!(result.mask.count() > 0);
    assert!(elapsed < Duration::from_secs(10));
}
