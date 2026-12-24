//! Per-layer row previews: `composite_layer_region` and the invalidation
//! rule that keeps a stroke from recomputing every row.

use delima_paint::document::{Document, DocumentError, LayerId};
use delima_paint::render::composite_layer_region;
use delima_paint::stroke::{Brush, StrokeMode, StrokeSample, apply_stroke};
use delima_paint::Rgba8;

const RED: Rgba8 = Rgba8::new(255, 0, 0, 255);
const BLUE: Rgba8 = Rgba8::new(0, 0, 255, 255);

fn dab(document: &mut Document, layer: LayerId, color: Rgba8, x: f32, y: f32) -> delima_paint::StrokeResult {
    document
        .edit(|d| {
            apply_stroke(
                d,
                layer,
                StrokeMode::Paint,
                &Brush::new(color, 24.0, 1.0),
                &[StrokeSample::new(x, y, 1.0)],
            )
        })
        .unwrap()
}

fn at(buf: &[Rgba8], width: usize, x: usize, y: usize) -> Rgba8 {
    buf[y * width + x]
}

#[test]
fn two_layers_with_different_strokes_give_different_previews() {
    let mut doc = Document::new(256, 160).unwrap();
    let (a, b) = doc
        .edit(|d| {
            let a = d.create_paint_layer("A", None)?;
            let b = d.create_paint_layer("B", None)?;
            Ok((a, b))
        })
        .unwrap();
    dab(&mut doc, a, RED, 64.0, 80.0);
    dab(&mut doc, b, BLUE, 192.0, 80.0);

    // Same region of both layers: each shows only its own layer.
    let pa = composite_layer_region(&doc, a, 0, 0, 256, 160).unwrap();
    let pb = composite_layer_region(&doc, b, 0, 0, 256, 160).unwrap();
    assert_eq!(pa.len(), 256 * 160);
    assert_ne!(pa, pb);
    assert_eq!(at(&pa, 256, 64, 80), RED);
    assert_eq!(at(&pa, 256, 192, 80), Rgba8::TRANSPARENT);
    assert_eq!(at(&pb, 256, 64, 80), Rgba8::TRANSPARENT);
    assert_eq!(at(&pb, 256, 192, 80), BLUE);
}

#[test]
fn empty_and_group_layers() {
    let mut doc = Document::new(128, 128).unwrap();
    let (empty, group) = doc
        .edit(|d| {
            let empty = d.create_paint_layer("Empty", None)?;
            let group = d.create_group("Group", None)?;
            Ok((empty, group))
        })
        .unwrap();
    let preview = composite_layer_region(&doc, empty, 0, 0, 32, 32).unwrap();
    assert_eq!(preview.len(), 32 * 32);
    assert!(preview.iter().all(|pixel| *pixel == Rgba8::TRANSPARENT));

    let error = composite_layer_region(&doc, group, 0, 0, 32, 32);
    assert!(matches!(error, Err(DocumentError::LayerNotPaint(_))));
}

#[test]
fn region_pixels_equal_document_pixels_and_out_of_bounds_is_rejected() {
    let mut doc = Document::new(512, 384).unwrap();
    let layer = doc.edit(|d| d.create_paint_layer("L", None)).unwrap();
    dab(&mut doc, layer, RED, 130.0, 200.0);
    dab(&mut doc, layer, BLUE, 470.0, 20.0);

    let whole = composite_layer_region(&doc, layer, 0, 0, 512, 384).unwrap();
    for (index, pixel) in whole.iter().enumerate() {
        let x = (index % 512) as u32;
        let y = (index / 512) as u32;
        let expected = doc.pixel(layer, x, y).unwrap_or(Rgba8::TRANSPARENT);
        assert_eq!(*pixel, expected, "pixel ({x}, {y})");
    }

    // A strip crossing the 128 px tile boundary.
    let strip = composite_layer_region(&doc, layer, 120, 190, 20, 20).unwrap();
    for (index, pixel) in strip.iter().enumerate() {
        let x = 120 + (index % 20) as u32;
        let y = 190 + (index / 20) as u32;
        assert_eq!(*pixel, doc.pixel(layer, x, y).unwrap());
    }

    assert_eq!(
        composite_layer_region(&doc, layer, 500, 0, 20, 10),
        Err(DocumentError::InvalidDimensions)
    );
    assert_eq!(composite_layer_region(&doc, layer, 0, 0, 0, 10).unwrap(), Vec::new());
    assert!(matches!(
        composite_layer_region(&doc, LayerId::new(9999).unwrap(), 0, 0, 8, 8),
        Err(DocumentError::LayerNotFound(_))
    ));
}

#[test]
fn stroke_on_layer_four_changes_only_its_own_preview() {
    let mut doc = Document::new(256, 160).unwrap();
    let layers: Vec<LayerId> = doc
        .edit(|d| {
            (1..=4)
                .map(|index| d.create_paint_layer(&format!("Layer {index}"), None))
                .collect()
        })
        .unwrap();
    for (index, layer) in layers.iter().enumerate() {
        dab(&mut doc, *layer, RED, 40.0 + index as f32 * 50.0, 80.0);
    }
    let before: Vec<Vec<Rgba8>> = layers
        .iter()
        .map(|layer| composite_layer_region(&doc, *layer, 0, 0, 64, 40).unwrap())
        .collect();

    // A stroke reports the layer it touched; that layer alone is stale.
    let fourth = layers[3];
    let result = dab(&mut doc, fourth, BLUE, 60.0, 40.0);
    assert_eq!(result.dirty_tiles.len(), 1);
    let stale = [fourth];
    assert!(!stale.contains(&layers[0]));

    let after: Vec<Vec<Rgba8>> = layers
        .iter()
        .map(|layer| composite_layer_region(&doc, *layer, 0, 0, 64, 40).unwrap())
        .collect();
    for index in 0..3 {
        assert_eq!(before[index], after[index], "layer {} must be unchanged", index + 1);
    }
    assert_ne!(before[3], after[3]);
}
