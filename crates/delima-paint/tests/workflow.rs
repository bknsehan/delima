use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use delima_paint::draft::DraftStore;
use delima_paint::model::{
    BrushMode, DEFAULT_COLOR, MOUSE_PRESSURE, PaintState, Tool, UNTITLED_DRAFT_KEY,
};
use delima_paint::png::{decode_png, encode_rgba_png, ExportOptions};
use delima_paint::render::composite_region;
use delima_paint::Rgba8;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "delima-paint-workflow-{}-{label}-{seq}",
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

fn stroke_line(state: &mut PaintState, from: (f32, f32), to: (f32, f32), pressure: f32) {
    let down = state.pointer_down(from.0, from.1, pressure).expect("pointer down");
    assert!(down.dabs > 0);
    let mid = (
        from.0 + (to.0 - from.0) * 0.5,
        from.1 + (to.1 - from.1) * 0.5,
    );
    state.pointer_move(mid.0, mid.1, pressure).expect("pointer move");
    state.pointer_move(to.0, to.1, pressure).expect("pointer move");
    state.pointer_up(to.0, to.1, pressure).expect("pointer up");
}

#[test]
fn launch_state_is_drawable_and_first_stroke_does_no_draft_io() {
    let tmp = TempDir::new("launch");
    let store = tmp.store();
    let mut state = PaintState::blank(256, 256, store.clone()).unwrap();
    assert_eq!(state.tool(), Tool::Brush);
    assert_eq!(state.color(), DEFAULT_COLOR);
    assert_eq!(state.brush_size(), 16.0);
    assert!(state.active_layer().is_some());
    assert_eq!(state.document().layer_count(), 1);
    assert!(!state.is_dirty());
    assert!(!state.can_undo());
    assert!(state.project_path().is_none());

    let update = state.pointer_down(20.5, 20.5, MOUSE_PRESSURE).unwrap();
    assert!(!update.dirty_tiles.is_empty());
    // Mid-stroke: no draft or disk artifact is produced on the first-stroke path.
    assert!(!store.root().exists());
    state.pointer_move(120.5, 20.5, MOUSE_PRESSURE).unwrap();
    assert!(!store.root().exists());
    let up = state.pointer_up(120.5, 20.5, MOUSE_PRESSURE).unwrap();
    assert!(!up.dirty_tiles.is_empty());
    assert!(!store.root().exists());
    assert!(state.is_dirty());
    assert!(state.can_undo());
    let layer = state.active_layer().unwrap();
    let pixel = state.document().pixel(layer, 20, 20).unwrap();
    assert!(pixel.a > 0);
    assert_eq!(state.document().undo_depth(), 1);

    // Draft persistence is an explicit/deferred step, not part of the stroke.
    state.write_draft().unwrap();
    assert_eq!(store.list().unwrap().len(), 1);
    assert_eq!(store.list().unwrap()[0].key, UNTITLED_DRAFT_KEY);
}

#[test]
fn pressure_scaling_eraser_and_undo_redo_cover_one_gesture() {
    let tmp = TempDir::new("pressure");
    let store = tmp.store();
    let mut state = PaintState::blank(64, 64, store).unwrap();
    // Low stylus pressure reduces size and flow (alpha 131 at p=0.25).
    state.set_color(Rgba8::new(255, 0, 0, 255));
    state.set_radius(4.0);
    state.pointer_down(10.5, 10.5, 0.25).unwrap();
    state.pointer_up(10.5, 10.5, 0.25).unwrap();
    let layer = state.active_layer().unwrap();
    let low = state.document().pixel(layer, 10, 10).unwrap();
    assert!(low.a > 0 && low.a < 200, "pressure-scaled alpha was {}", low.a);
    assert_eq!(state.document().undo_depth(), 1);
    state.undo().unwrap();
    assert_eq!(state.document().pixel(layer, 10, 10), Some(Rgba8::TRANSPARENT));
    assert!(state.can_redo());
    state.redo().unwrap();
    assert_eq!(state.document().pixel(layer, 10, 10), Some(low));

    // Full-pressure opaque stroke, then erase the same spot.
    state.set_tool(Tool::Brush);
    stroke_line(&mut state, (30.5, 30.5), (45.5, 30.5), 1.0);
    assert_eq!(state.document().pixel(layer, 35, 30), Some(Rgba8::new(255, 0, 0, 255)));
    let depth_before_erase = state.document().undo_depth();
    state.set_tool(Tool::Brush);
    state.set_brush_mode(BrushMode::Erase);
    state.pointer_down(35.5, 30.5, 1.0).unwrap();
    state.pointer_up(35.5, 30.5, 1.0).unwrap();
    assert_eq!(state.document().pixel(layer, 35, 30), Some(Rgba8::TRANSPARENT));
    assert_eq!(state.document().undo_depth(), depth_before_erase + 1);
    state.undo().unwrap();
    assert_eq!(state.document().pixel(layer, 35, 30), Some(Rgba8::new(255, 0, 0, 255)));
}

#[test]
fn layers_add_select_visibility_and_undo_redo() {
    let tmp = TempDir::new("layers");
    let mut state = PaintState::blank(128, 128, tmp.store()).unwrap();
    let first = state.active_layer().unwrap();
    let second = state.add_layer().unwrap();
    assert_ne!(first, second);
    assert_eq!(state.active_layer(), Some(second));
    assert_eq!(state.document().layer_count(), 2);
    assert_eq!(
        state.document().layer(second).map(|layer| layer.name()),
        Some("Layer 2")
    );
    assert!(state.is_dirty());

    assert!(state.set_layer_visible(second, false).unwrap());
    assert!(!state.document().layer(second).unwrap().visible());
    assert!(!state.set_layer_visible(second, false).unwrap());
    assert!(state.select_layer(first));
    assert_eq!(state.active_layer(), Some(first));

    state.undo().unwrap(); // visibility
    assert!(state.document().layer(second).unwrap().visible());
    state.undo().unwrap(); // add layer
    assert_eq!(state.document().layer_count(), 1);
    assert_eq!(state.active_layer(), Some(first));
    state.redo().unwrap();
    assert_eq!(state.document().layer_count(), 2);
}

#[test]
fn cancelled_stroke_rolls_back_without_history_or_dirt() {
    let tmp = TempDir::new("cancel-stroke");
    let mut state = PaintState::blank(128, 128, tmp.store()).unwrap();
    let layer = state.active_layer().unwrap();
    state.pointer_down(20.5, 20.5, 1.0).unwrap();
    let update = state.pointer_move(90.5, 20.5, 1.0).unwrap();
    assert!(!update.dirty_tiles.is_empty());
    assert!(!state.document().pixel(layer, 20, 20).unwrap().is_transparent());
    assert!(state.is_stroking());
    let cancelled = state.pointer_cancel().unwrap();
    assert!(!cancelled.dirty_tiles.is_empty());
    assert!(!state.is_stroking());
    assert_eq!(state.document().pixel(layer, 20, 20), Some(Rgba8::TRANSPARENT));
    assert_eq!(state.document().undo_depth(), 0);
    assert!(!state.is_dirty());
    assert!(!state.can_undo());
}

#[test]
fn failed_save_keeps_dirty_state_and_recovery_draft() {
    let tmp = TempDir::new("failed-save");
    let store = tmp.store();
    let mut state = PaintState::blank(128, 128, store.clone()).unwrap();
    stroke_line(&mut state, (10.5, 10.5), (80.5, 10.5), 1.0);
    state.write_draft().unwrap();
    assert_eq!(store.list().unwrap().len(), 1);
    let draft_path = store.path_for(UNTITLED_DRAFT_KEY).unwrap();
    assert!(draft_path.exists());

    // A directory at the destination makes the atomic rename fail.
    let blocked = tmp.path().join("blocked.delimapaint");
    fs::create_dir_all(&blocked).unwrap();
    let result = state.save_project_to(&blocked);
    assert!(result.is_err());
    assert!(state.is_dirty());
    assert!(state.project_path().is_none());
    assert!(draft_path.exists());
    assert_eq!(store.list().unwrap().len(), 1);
}

#[test]
fn untitled_and_project_drafts_recover_without_deleting_the_draft() {
    let tmp = TempDir::new("recover");
    let store = tmp.store();
    let mut state = PaintState::blank(128, 128, store.clone()).unwrap();
    state.set_color(Rgba8::new(40, 180, 90, 255));
    state.set_radius(4.0);
    stroke_line(&mut state, (20.5, 20.5), (70.5, 20.5), 1.0);
    state.write_draft().unwrap();
    let draft_path = store.path_for(UNTITLED_DRAFT_KEY).unwrap();
    assert!(draft_path.exists());

    let record = store.read(UNTITLED_DRAFT_KEY).unwrap();
    let recovered = PaintState::from_draft_record(record, store.clone()).unwrap();
    assert!(recovered.is_dirty());
    assert!(recovered.project_path().is_none());
    let layer = recovered.active_layer().unwrap();
    assert_eq!(
        recovered.document().pixel(layer, 40, 20),
        Some(Rgba8::new(40, 180, 90, 255))
    );
    // The draft file stays available until a successful project save.
    assert!(draft_path.exists());

    let mut recovered = recovered;
    let project = tmp.path().join("recovered.delimapaint");
    recovered.save_project_to(&project).unwrap();
    assert!(!recovered.is_dirty());
    assert_eq!(recovered.project_path(), Some(project.as_path()));
    assert!(!draft_path.exists());

    // A draft tied to an existing project restores that project path.
    recovered.set_color(Rgba8::new(10, 20, 220, 255));
    stroke_line(&mut recovered, (20.5, 60.5), (60.5, 60.5), 1.0);
    recovered.write_draft().unwrap();
    let record = store.read(&delima_paint::draft::draft_key_for_path(&project)).unwrap();
    assert_eq!(record.info.source_path.as_deref(), Some(project.as_path()));
    let recovered_again = PaintState::from_draft_record(record, store.clone()).unwrap();
    assert_eq!(recovered_again.project_path(), Some(project.as_path()));
    assert!(recovered_again.is_dirty());
}

#[test]
fn corrupt_draft_read_failure_keeps_the_file() {
    let tmp = TempDir::new("corrupt-draft");
    let store = tmp.store();
    let mut state = PaintState::blank(64, 64, store.clone()).unwrap();
    stroke_line(&mut state, (5.5, 5.5), (30.5, 5.5), 1.0);
    state.write_draft().unwrap();
    let draft_path = store.path_for(UNTITLED_DRAFT_KEY).unwrap();
    fs::write(&draft_path, b"not a draft envelope").unwrap();
    let before = fs::read(&draft_path).unwrap();
    assert!(store.read(UNTITLED_DRAFT_KEY).is_err());
    assert!(draft_path.exists());
    assert_eq!(fs::read(&draft_path).unwrap(), before);
}

#[gtk::test]
fn save_reopen_retouch_and_transparent_png_export() {
    let tmp = TempDir::new("roundtrip");
    let store = tmp.store();
    let mut state = PaintState::blank(200, 120, store.clone()).unwrap();
    state.set_color(Rgba8::new(200, 30, 60, 255));
    state.set_opacity(1.0);
    state.set_radius(5.0);
    stroke_line(&mut state, (20.5, 20.5), (180.5, 20.5), 1.0);
    let second_layer = state.add_layer().unwrap();
    state.set_color(Rgba8::new(20, 120, 220, 255));
    stroke_line(&mut state, (30.5, 90.5), (100.5, 90.5), 1.0);
    assert_eq!(state.document().layer_count(), 2);
    state.write_draft().unwrap();

    let raw_project = tmp.path().join("drawing");
    let project = state.save_project_to(&raw_project).unwrap();
    assert_eq!(project, tmp.path().join("drawing.delimapaint"));
    assert!(!state.is_dirty());
    assert!(project.exists());
    assert!(store.list().unwrap().is_empty(), "successful save clears its draft");
    let project_bytes = fs::read(&project).unwrap();

    let mut reopened = PaintState::open_project(&project, store.clone()).unwrap();
    assert!(!reopened.is_dirty());
    assert_eq!(reopened.project_path(), Some(project.as_path()));
    assert_eq!(reopened.document().layer_count(), 2);
    let composite_original = composite_region(state.document(), 0, 0, 200, 120).unwrap();
    let composite_reopened = composite_region(reopened.document(), 0, 0, 200, 120).unwrap();
    assert_eq!(composite_original, composite_reopened);
    assert_eq!(
        reopened.document().pixel(second_layer, 50, 90),
        Some(Rgba8::new(20, 120, 220, 255))
    );

    // Retouch after reopening, then export a transparent PNG.
    reopened.set_color(Rgba8::new(30, 200, 90, 255));
    reopened.set_radius(4.0);
    stroke_line(&mut reopened, (140.5, 70.5), (160.5, 70.5), 1.0);
    assert!(reopened.is_dirty());
    let exported = reopened.export_png_to(&tmp.path().join("export")).unwrap();
    assert_eq!(exported, tmp.path().join("export.png"));
    assert!(exported.exists());
    // Export is distinct from the project and does not clear dirty state.
    assert!(reopened.is_dirty());
    assert_eq!(reopened.project_path(), Some(project.as_path()));
    assert_eq!(fs::read(&project).unwrap(), project_bytes);

    let decoded = decode_png(&exported).unwrap();
    assert_eq!((decoded.width, decoded.height), (200, 120));
    let pixel = |x: usize, y: usize| {
        let offset = (y * decoded.width as usize + x) * 4;
        &decoded.rgba[offset..offset + 4]
    };
    assert_eq!(pixel(2, 2), &[0, 0, 0, 0], "blank canvas exports transparent");
    assert_eq!(pixel(100, 20), &[200, 30, 60, 255]);
    assert_eq!(pixel(50, 90), &[20, 120, 220, 255]);
    assert_eq!(pixel(150, 70), &[30, 200, 90, 255]);
    // Native project and PNG export stay distinct.
    assert!(reopened.export_png_to(&tmp.path().join("bad.delimapaint")).is_err());
    assert!(reopened.save_project_to(&tmp.path().join("bad.png")).is_err());
}

#[gtk::test]
fn png_import_preserves_source_and_requires_project_destination() {
    let tmp = TempDir::new("png-import");
    let store = tmp.store();
    let mut rgba = vec![0u8; 64 * 48 * 4];
    let set = |rgba: &mut [u8], x: usize, y: usize, pixel: [u8; 4]| {
        let offset = (y * 64 + x) * 4;
        rgba[offset..offset + 4].copy_from_slice(&pixel);
    };
    set(&mut rgba, 10, 10, [255, 0, 0, 255]);
    set(&mut rgba, 30, 20, [10, 20, 30, 200]);
    let png_bytes = encode_rgba_png(64, 48, &rgba).unwrap();
    let source = tmp.path().join("source.png");
    fs::write(&source, &png_bytes).unwrap();

    let mut state = PaintState::load_path(&source, store.clone()).unwrap();
    assert!(state.project_path().is_none(), "first save must ask for a project destination");
    assert_eq!(state.source_image_path(), Some(source.as_path()));
    assert!(!state.is_dirty());
    assert_eq!(state.document().width(), 64);
    assert_eq!(state.document().height(), 48);
    let layer = state.active_layer().unwrap();
    assert_eq!(state.document().pixel(layer, 10, 10), Some(Rgba8::new(255, 0, 0, 255)));
    let semi = state.document().pixel(layer, 30, 20).unwrap();
    assert_eq!(semi.a, 200);
    assert!((i32::from(semi.r) - 10).abs() <= 1);
    assert_eq!(fs::read(&source).unwrap(), png_bytes, "opening never rewrites source");

    // Retouch, protect the source on export, then save a project.
    state.set_color(Rgba8::new(0, 0, 255, 255));
    state.set_radius(3.0);
    stroke_line(&mut state, (5.5, 40.5), (55.5, 40.5), 1.0);
    assert!(state.is_dirty());
    assert!(state.export_png_to(&source).is_err());
    assert_eq!(fs::read(&source).unwrap(), png_bytes);
    let exported = state.export_png_to(&tmp.path().join("copy")).unwrap();
    assert!(exported.exists());
    let project = state
        .save_project_to(&tmp.path().join("source-project"))
        .unwrap();
    assert_eq!(state.project_path(), Some(project.as_path()));
    assert!(source.exists());
    assert_eq!(fs::read(&source).unwrap(), png_bytes, "saving project preserves source PNG");
    assert!(!state.is_dirty());
    assert!(PaintState::load_path(&tmp.path().join("note.txt"), store).is_err());
}

#[test]
fn png_upscale_clamps_edges_and_preserves_premultiplied_alpha() {
    let tmp = TempDir::new("png-upscale-edges");
    let store = tmp.store();

    // Solid opaque red 4×4 canvas exported as 8×8 transparent PNG stays
    // fully opaque at every output pixel, including the clamped edges.
    let mut solid = PaintState::blank(4, 4, store.clone()).unwrap();
    solid.set_tool(Tool::Fill);
    solid.set_color(Rgba8::new(255, 0, 0, 255));
    solid.set_fill_tolerance(0);
    solid.fill_at(0.5, 0.5).unwrap();
    let solid_path = tmp.path().join("solid-upscaled");
    solid
        .export_png_to_with_options(
            &solid_path,
            ExportOptions {
                width: 8,
                height: 8,
                transparent: true,
            },
        )
        .unwrap();
    let decoded = decode_png(&tmp.path().join("solid-upscaled.png")).unwrap();
    assert_eq!((decoded.width, decoded.height), (8, 8));
    for (index, pixel) in decoded.rgba.chunks_exact(4).enumerate() {
        assert_eq!(
            pixel,
            &[255, 0, 0, 255],
            "upscaled opaque pixel {index} must remain opaque red"
        );
    }

    // A source with transparent interior pixels keeps transparency and blends
    // in premultiplied space: red fades only in alpha, not toward black.
    let mut rgba = vec![0u8; 4 * 4 * 4];
    let set = |rgba: &mut [u8], x: usize, y: usize, pixel: [u8; 4]| {
        let offset = (y * 4 + x) * 4;
        rgba[offset..offset + 4].copy_from_slice(&pixel);
    };
    set(&mut rgba, 0, 0, [255, 0, 0, 255]);
    set(&mut rgba, 3, 3, [0, 0, 255, 255]);
    let source_path = tmp.path().join("sparse-source.png");
    fs::write(&source_path, encode_rgba_png(4, 4, &rgba).unwrap()).unwrap();
    let sparse = PaintState::load_path(&source_path, store).unwrap();
    let sparse_path = tmp.path().join("sparse-upscaled");
    sparse
        .export_png_to_with_options(
            &sparse_path,
            ExportOptions {
                width: 8,
                height: 8,
                transparent: true,
            },
        )
        .unwrap();
    let decoded = decode_png(&tmp.path().join("sparse-upscaled.png")).unwrap();
    assert_eq!((decoded.width, decoded.height), (8, 8));
    let pixel = |x: usize, y: usize| {
        let offset = (y * 8 + x) * 4;
        &decoded.rgba[offset..offset + 4]
    };
    // Clamped corners reproduce their source pixels exactly.
    assert_eq!(pixel(0, 0), &[255, 0, 0, 255]);
    assert_eq!(pixel(7, 7), &[0, 0, 255, 255]);
    // Transparent interior stays transparent.
    assert_eq!(pixel(4, 0), &[0, 0, 0, 0]);
    assert_eq!(pixel(0, 4), &[0, 0, 0, 0]);
    // Between opaque red and transparent: alpha blends, RGB stays pure red.
    let edge = pixel(1, 0);
    assert_eq!(edge[0], 255);
    assert_eq!((edge[1], edge[2]), (0, 0));
    assert!(edge[3] > 150 && edge[3] < 255, "partial alpha: {edge:?}");
}
