use delima_paint::document::Document;
use delima_paint::stroke::{Brush, StrokeMode, StrokeSample, apply_stroke};
use delima_paint::tile::{TILE_BYTES, TILE_SIZE};
use delima_paint::Rgba8;

fn stroke_on(width: u32, height: u32) -> (Document, delima_paint::StrokeResult) {
    let mut doc = Document::new(width, height).unwrap();
    let layer = doc.edit(|d| d.create_paint_layer("Ink", None)).unwrap();
    let brush = Brush {
        color: Rgba8::new(255, 0, 0, 255),
        radius: 3.0,
        spacing: 1.0,
    };
    let samples = [
        StrokeSample {
            x: 50.5,
            y: 50.5,
            pressure: 1.0,
        },
        StrokeSample {
            x: 80.5,
            y: 60.5,
            pressure: 1.0,
        },
    ];
    let result = doc
        .edit(|d| apply_stroke(d, layer, StrokeMode::Paint, &brush, &samples))
        .unwrap();
    (doc, result)
}

#[test]
fn sparse_4k_matches_small_canvas_dirty_work_and_allocates_only_touched_tiles() {
    let (small, small_result) = stroke_on(128, 128);
    let (large, large_result) = stroke_on(3840, 2160);

    // Same localized stroke crosses at most one tile on both canvases.
    assert_eq!(small_result.dirty_tiles.len(), 1);
    assert_eq!(large_result.dirty_tiles.len(), 1);
    assert_eq!(small_result.dirty_tiles, large_result.dirty_tiles);
    assert_eq!(small_result.dabs, large_result.dabs);
    assert_eq!(small.tile_count(), 1);
    assert_eq!(large.tile_count(), 1);
    assert_eq!(small.tile_bytes(), TILE_BYTES);
    assert_eq!(large.tile_bytes(), TILE_BYTES);

    // A blank sparse 4K canvas has zero tile payloads; a dense RGBA8 canvas
    // would need 3840 * 2160 * 4 = 33,177,600 bytes.
    let mut blank = Document::new(3840, 2160).unwrap();
    blank.edit(|d| d.create_paint_layer("Ink", None)).unwrap();
    assert_eq!(blank.tile_count(), 0);
    assert_eq!(blank.tile_bytes(), 0);
    assert_eq!(
        blank.tile_count() * TILE_BYTES,
        0,
        "sparse blank canvas must not allocate {} tiles",
        3840u64.div_ceil(u64::from(TILE_SIZE)) * 2160u64.div_ceil(u64::from(TILE_SIZE))
    );

    // Undo snapshots share tile payloads; the current document owns one tile.
    let (mut undoable, _) = stroke_on(3840, 2160);
    undoable.undo().unwrap();
    assert_eq!(undoable.tile_count(), 0);
    assert_eq!(undoable.tile_bytes(), 0);
    undoable.redo().unwrap();
    assert_eq!(undoable.tile_count(), 1);
    assert_eq!(undoable.tile_bytes(), TILE_BYTES);
}

#[test]
fn cross_canvas_4k_stroke_only_dirties_path_tiles() {
    let mut doc = Document::new(3840, 2160).unwrap();
    let layer = doc.edit(|d| d.create_paint_layer("Ink", None)).unwrap();
    let brush = Brush {
        color: Rgba8::new(0, 0, 0, 255),
        radius: 1.0,
        spacing: 4.0,
    };
    let samples = [
        StrokeSample {
            x: 64.5,
            y: 64.5,
            pressure: 1.0,
        },
        StrokeSample {
            x: 3776.5,
            y: 2112.5,
            pressure: 1.0,
        },
    ];
    let result = doc
        .edit(|d| apply_stroke(d, layer, StrokeMode::Paint, &brush, &samples))
        .unwrap();
    // Total tile grid of 4K is 30 x 17 = 510 tiles; the diagonal path only
    // touches a thin band of tiles and allocates only those.
    let total_tiles = 3840u64.div_ceil(u64::from(TILE_SIZE)) * 2160u64.div_ceil(u64::from(TILE_SIZE));
    assert_eq!(total_tiles, 510);
    assert!(result.dirty_tiles.len() < 80, "dirty={}", result.dirty_tiles.len());
    assert_eq!(doc.tile_count(), result.dirty_tiles.len());
    assert!(doc.tile_bytes() < 80 * TILE_BYTES);
    assert!(doc.tile_bytes() < (3840 * 2160 * 4) as usize / 10);
}
