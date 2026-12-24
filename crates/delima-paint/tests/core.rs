use delima_paint::document::Document;
use delima_paint::render::composite_region;
use delima_paint::stroke::{apply_stroke, Brush, StrokeMode, StrokeSample};
use delima_paint::tile::TileCoord;
use delima_paint::{DocumentError, LayerId, Rgba8};

fn add_paint(doc: &mut Document, name: &str, parent: Option<LayerId>) -> LayerId {
    doc.edit(|d| d.create_paint_layer(name, parent)).expect("create layer")
}

fn sample(x: f32, y: f32, pressure: f32) -> StrokeSample {
    StrokeSample::new(x, y, pressure)
}

fn brush(color: Rgba8, radius: f32, spacing: f32) -> Brush {
    let mut brush = Brush::new(color, radius, spacing);
    brush.hardness = 1.0;
    brush
}

const RED: Rgba8 = Rgba8::new(255, 0, 0, 255);
const BLUE: Rgba8 = Rgba8::new(0, 0, 255, 255);
const GREEN: Rgba8 = Rgba8::new(0, 255, 0, 255);

#[test]
fn paint_stroke_is_deterministic_and_reports_dirty_tiles() {
    let run = || {
        let mut doc = Document::new(300, 300).unwrap();
        let layer = add_paint(&mut doc, "Ink", None);
        let result = doc
            .edit(|d| {
                apply_stroke(
                    d,
                    layer,
                    StrokeMode::Paint,
                    &brush(RED, 2.0, 1.0),
                    &[sample(10.5, 10.5, 1.0), sample(140.5, 10.5, 1.0)],
                )
            })
            .unwrap();
        (doc, layer, result)
    };

    let (doc, layer, result) = run();
    assert_eq!(
        result.dirty_tiles,
        vec![TileCoord::new(0, 0), TileCoord::new(1, 0)]
    );
    assert!(result.dabs > 100);
    assert_eq!(result.dirty_bytes(), 2 * 65536);
    assert_eq!(doc.pixel(layer, 10, 10), Some(RED));
    assert_eq!(doc.pixel(layer, 100, 10), Some(RED));
    assert_eq!(doc.pixel(layer, 140, 10), Some(RED));
    assert_eq!(doc.pixel(layer, 20, 50), Some(Rgba8::TRANSPARENT));
    assert_eq!(doc.pixel(layer, 140, 50), Some(Rgba8::TRANSPARENT));
    assert_eq!(doc.tile_coords(layer).unwrap().len(), 2);

    let (doc2, layer2, result2) = run();
    assert_eq!(result.dirty_tiles, result2.dirty_tiles);
    assert_eq!(result.dabs, result2.dabs);
    let all = composite_region(&doc, 0, 0, 300, 300).unwrap();
    let all2 = composite_region(&doc2, 0, 0, 300, 300).unwrap();
    assert_eq!(all, all2);
    assert_eq!(doc.pixel(layer, 10, 10), doc2.pixel(layer2, 10, 10));
}

#[test]
fn pressure_scales_alpha_and_zero_pressure_is_noop() {
    let mut doc = Document::new(64, 64).unwrap();
    let layer = add_paint(&mut doc, "Ink", None);
    let color = Rgba8::new(10, 20, 30, 255);
    doc.edit(|d| {
        apply_stroke(
            d,
            layer,
            StrokeMode::Paint,
            &brush(color, 1.0, 1.0),
            &[sample(10.5, 10.5, 0.5)],
        )
    })
    .unwrap();
    // Pressure shapes flow (0.35 + 0.65 * 0.5 = 0.675) and radius; the
    // center is fully covered: round(255 * 0.675) = 172.
    assert_eq!(doc.pixel(layer, 10, 10), Some(Rgba8::new(10, 20, 30, 172)));
    // Pressure shrinks the radius: 1.0 * (0.15 + 0.85 * 0.5) = 0.575 px, so
    // the adjacent pixel center at 1 px is outside the dab.
    assert_eq!(doc.pixel(layer, 11, 10), Some(Rgba8::TRANSPARENT));

    let mut blank = Document::new(64, 64).unwrap();
    let blank_layer = add_paint(&mut blank, "Ink", None);
    let result = blank
        .edit(|d| {
            apply_stroke(
                d,
                blank_layer,
                StrokeMode::Paint,
                &brush(color, 1.0, 1.0),
                &[sample(10.5, 10.5, -0.5), sample(20.5, 10.5, 0.0)],
            )
        })
        .unwrap();
    assert!(result.dirty_tiles.is_empty());
    assert_eq!(blank.tile_count(), 0);
    assert_eq!(blank.pixel(blank_layer, 10, 10), Some(Rgba8::TRANSPARENT));
}

#[test]
fn source_over_and_erasing_preserve_straight_alpha_rules() {
    let mut doc = Document::new(64, 64).unwrap();
    let layer = add_paint(&mut doc, "Ink", None);
    doc.edit(|d| {
        apply_stroke(
            d,
            layer,
            StrokeMode::Paint,
            &brush(BLUE, 1.0, 1.0),
            &[sample(10.5, 10.5, 1.0)],
        )
    })
    .unwrap();
    assert_eq!(doc.pixel(layer, 10, 10), Some(BLUE));

    let half_red = Rgba8::new(255, 0, 0, 255);
    doc.edit(|d| {
        apply_stroke(
            d,
            layer,
            StrokeMode::Paint,
            &brush(half_red, 1.0, 1.0),
            &[sample(10.5, 10.5, 0.5)],
        )
    })
    .unwrap();
    // Pressure 0.5 yields flow 0.675 -> source red alpha 172 over opaque blue.
    assert_eq!(doc.pixel(layer, 10, 10), Some(Rgba8::new(172, 0, 83, 255)));
    assert_eq!(
        doc.pixel(layer, 10, 10),
        Some(Rgba8::new(255, 0, 0, 172).over(BLUE))
    );

    // Partial erase preserves RGB, reduces alpha.
    doc.edit(|d| {
        apply_stroke(
            d,
            layer,
            StrokeMode::Erase,
            &brush(Rgba8::new(0, 0, 0, 255), 1.0, 1.0),
            &[sample(10.5, 10.5, 0.5)],
        )
    })
    .unwrap();
    let after = doc.pixel(layer, 10, 10).unwrap();
    assert_eq!(after.a, 83);
    assert_eq!((after.r, after.g, after.b), (172, 0, 83));

    // Full erase canonicalizes to transparent.
    doc.edit(|d| {
        apply_stroke(
            d,
            layer,
            StrokeMode::Erase,
            &brush(Rgba8::new(0, 0, 0, 255), 1.0, 1.0),
            &[sample(10.5, 10.5, 1.0)],
        )
    })
    .unwrap();
    assert_eq!(doc.pixel(layer, 10, 10), Some(Rgba8::TRANSPARENT));
}

#[test]
fn erasing_sparse_canvas_does_not_allocate_and_removes_empty_tiles() {
    let mut doc = Document::new(200, 200).unwrap();
    let layer = add_paint(&mut doc, "Ink", None);
    let line = [sample(20.5, 20.5, 1.0), sample(180.5, 20.5, 1.0)];

    let empty_erase = doc
        .edit(|d| {
            apply_stroke(
                d,
                layer,
                StrokeMode::Erase,
                &brush(Rgba8::new(0, 0, 0, 255), 4.0, 1.0),
                &[sample(10.5, 10.5, 1.0)],
            )
        })
        .unwrap();
    assert!(empty_erase.dirty_tiles.is_empty());
    assert_eq!(doc.tile_count(), 0);

    let painted = doc
        .edit(|d| {
            apply_stroke(
                d,
                layer,
                StrokeMode::Paint,
                &brush(RED, 3.0, 1.0),
                &line,
            )
        })
        .unwrap();
    assert_eq!(
        painted.dirty_tiles,
        vec![TileCoord::new(0, 0), TileCoord::new(1, 0)]
    );
    assert_eq!(doc.pixel(layer, 20, 20), Some(RED));
    assert_eq!(doc.tile_count(), 2);

    let erased = doc
        .edit(|d| {
            apply_stroke(
                d,
                layer,
                StrokeMode::Erase,
                &brush(Rgba8::new(0, 0, 0, 255), 4.0, 1.0),
                &line,
            )
        })
        .unwrap();
    assert_eq!(
        erased.dirty_tiles,
        vec![TileCoord::new(0, 0), TileCoord::new(1, 0)]
    );
    assert_eq!(doc.pixel(layer, 20, 20), Some(Rgba8::TRANSPARENT));
    assert_eq!(doc.tile_coords(layer).unwrap(), Vec::new());
    assert_eq!(doc.tile_count(), 0);
}

#[test]
fn undo_redo_transactions_restore_pixels_and_layer_ids() {
    let mut doc = Document::new(128, 128).unwrap();
    let layer = doc
        .edit(|d| d.create_paint_layer("Ink", None))
        .unwrap();
    let original_id = layer.get();
    doc.undo().unwrap();
    assert!(doc.layer(layer).is_none());
    assert!(doc.root_layers().is_empty());
    doc.redo().unwrap();
    assert_eq!(doc.root_layers(), &[layer]);
    assert_eq!(doc.root_layers()[0].get(), original_id);

    doc.edit(|d| {
        apply_stroke(
            d,
            layer,
            StrokeMode::Paint,
            &brush(RED, 1.0, 1.0),
            &[sample(10.5, 10.5, 1.0)],
        )
    })
    .unwrap();
    assert_eq!(doc.pixel(layer, 10, 10), Some(RED));

    doc.undo().unwrap();
    assert_eq!(doc.pixel(layer, 10, 10), Some(Rgba8::TRANSPARENT));
    doc.redo().unwrap();
    assert_eq!(doc.pixel(layer, 10, 10), Some(RED));

    // Two transactions then branch after undo clears redo.
    doc.edit(|d| {
        apply_stroke(
            d,
            layer,
            StrokeMode::Paint,
            &brush(GREEN, 1.0, 1.0),
            &[sample(30.5, 30.5, 1.0)],
        )
    })
    .unwrap();
    doc.undo().unwrap();
    assert_eq!(doc.pixel(layer, 10, 10), Some(RED));
    assert_eq!(doc.pixel(layer, 30, 30), Some(Rgba8::TRANSPARENT));
    doc.undo().unwrap();
    assert_eq!(doc.pixel(layer, 10, 10), Some(Rgba8::TRANSPARENT));
    doc.redo().unwrap();
    doc.redo().unwrap();
    assert_eq!(doc.pixel(layer, 10, 10), Some(RED));
    assert_eq!(doc.pixel(layer, 30, 30), Some(GREEN));

    doc.undo().unwrap();
    assert!(doc.can_redo());
    doc.edit(|d| d.create_paint_layer("Other", None)).unwrap();
    assert!(!doc.can_redo());
    assert_eq!(doc.redo(), Err(DocumentError::NothingToRedo));
}

#[test]
fn transaction_rollback_and_guards() {
    let mut doc = Document::new(64, 64).unwrap();
    assert_eq!(
        doc.create_paint_layer("Ink", None),
        Err(DocumentError::NoActiveTransaction)
    );
    let layer = add_paint(&mut doc, "Ink", None);
    let depth_before = doc.undo_depth();

    let result: Result<(), DocumentError> = doc.edit(|d| {
        apply_stroke(
            d,
            layer,
            StrokeMode::Paint,
            &brush(RED, 1.0, 1.0),
            &[sample(5.5, 5.5, 1.0)],
        )?;
        Err(DocumentError::StrokeError("intentional"))
    });
    assert!(result.is_err());
    assert_eq!(doc.pixel(layer, 5, 5), Some(Rgba8::TRANSPARENT));
    assert_eq!(doc.undo_depth(), depth_before);
    assert!(!doc.is_in_transaction());

    doc.begin_transaction().unwrap();
    assert!(doc.begin_transaction().is_err());
    doc.rename_layer(layer, "Changed").unwrap();
    doc.rollback_transaction().unwrap();
    assert_eq!(doc.layer(layer).unwrap().name(), "Ink");

    assert_eq!(
        doc.set_layer_opacity(layer, 5),
        Err(DocumentError::NoActiveTransaction)
    );
    assert_eq!(
        apply_stroke(
            &mut doc,
            layer,
            StrokeMode::Paint,
            &brush(RED, 1.0, 1.0),
            &[sample(1.5, 1.5, 1.0)]
        ),
        Err(DocumentError::NoActiveTransaction)
    );
}

#[test]
fn invalid_strokes_fail_before_mutation() {
    let mut doc = Document::new(64, 64).unwrap();
    let layer = add_paint(&mut doc, "Ink", None);
    let bad = brush(RED, f32::NAN, 1.0);
    assert!(doc
        .edit(|d| apply_stroke(d, layer, StrokeMode::Paint, &bad, &[sample(1.0, 1.0, 1.0)]))
        .is_err());
    let bad = brush(RED, 1.0, 1.0);
    assert!(doc
        .edit(|d| apply_stroke(d, layer, StrokeMode::Paint, &bad, &[]))
        .is_err());
    assert!(doc
        .edit(|d| apply_stroke(
            d,
            layer,
            StrokeMode::Paint,
            &bad,
            &[sample(f32::INFINITY, 1.0, 1.0)]
        ))
        .is_err());
    let tiny_spacing = brush(RED, 1.0, 1e-6);
    assert!(doc
        .edit(|d| apply_stroke(
            d,
            layer,
            StrokeMode::Paint,
            &tiny_spacing,
            &[sample(0.0, 0.0, 1.0), sample(50.0, 0.0, 1.0)]
        ))
        .is_err());
    assert_eq!(doc.tile_count(), 0);
    assert_eq!(doc.pixel(layer, 1, 1), Some(Rgba8::TRANSPARENT));
}

#[test]
fn multi_layer_nested_groups_render_order_visibility_and_opacity() {
    let mut doc = Document::new(64, 64).unwrap();
    let bg = add_paint(&mut doc, "Background", None);
    let group = doc.edit(|d| d.create_group("Group", None)).unwrap();
    let mid = add_paint(&mut doc, "Mid", Some(group));
    let nested = doc
        .edit(|d| d.create_group("Nested", Some(group)))
        .unwrap();
    let top = add_paint(&mut doc, "Top", Some(nested));

    assert_eq!(doc.root_layers(), &[group, bg]);
    assert_eq!(doc.layer(group).unwrap().children(), Some(&[nested, mid][..]));
    assert_eq!(doc.layer(nested).unwrap().children(), Some(&[top][..]));
    assert_eq!(
        doc.layers_top_down(),
        vec![group, nested, top, mid, bg]
    );

    for (layer, color) in [(bg, BLUE), (mid, RED), (top, GREEN)] {
        doc.edit(|d| {
            apply_stroke(
                d,
                layer,
                StrokeMode::Paint,
                &brush(color, 1.5, 1.0),
                &[sample(10.5, 10.5, 1.0)],
            )
        })
        .unwrap();
    }
    let center = |doc: &Document| {
        composite_region(doc, 10, 10, 1, 1).unwrap()[0]
    };
    assert_eq!(center(&doc), GREEN);

    doc.edit(|d| d.set_layer_visible(top, false)).unwrap();
    assert_eq!(center(&doc), RED);
    doc.edit(|d| d.set_layer_visible(nested, false)).unwrap();
    assert_eq!(center(&doc), RED);
    doc.edit(|d| d.set_layer_visible(group, false)).unwrap();
    assert_eq!(center(&doc), BLUE);
    doc.edit(|d| d.set_layer_visible(group, true)).unwrap();
    doc.edit(|d| d.set_layer_visible(nested, true)).unwrap();
    doc.edit(|d| d.set_layer_visible(top, true)).unwrap();

    // Hide top, make mid and group both half opacity:
    // group_multiplier = round(255*128/255)=128;
    // layer_factor = round(128*128/255)=64; source alpha = round(255*64/255)=64.
    doc.edit(|d| {
        d.set_layer_visible(top, false)?;
        d.set_layer_opacity(mid, 128)?;
        d.set_layer_opacity(group, 128)
    })
    .unwrap();
    let expected = Rgba8::new(255, 0, 0, 64).over(BLUE);
    assert_eq!(center(&doc), expected);

    // Transparency outside painted area.
    let empty = composite_region(&doc, 40, 40, 1, 1).unwrap()[0];
    assert_eq!(empty, Rgba8::TRANSPARENT);

    // Move layer and reject cycles / out-of-range indexes.
    doc.edit(|d| d.move_layer(top, None, 0)).unwrap();
    assert_eq!(doc.root_layers(), &[top, group, bg]);
    assert_eq!(
        doc.edit(|d| d.move_layer(group, Some(top), 0)),
        Err(DocumentError::LayerNotGroup(top))
    );
    assert_eq!(
        doc.edit(|d| d.move_layer(group, Some(nested), 0)),
        Err(DocumentError::InvalidLayerMove)
    );
    assert_eq!(
        doc.edit(|d| d.move_layer(top, None, 99)),
        Err(DocumentError::InvalidLayerMove)
    );

    // Removing a group cascades to descendants.
    let removed = doc.edit(|d| d.remove_layer(group)).unwrap();
    assert_eq!(removed.len(), 3);
    assert!(doc.layer(group).is_none());
    assert!(doc.layer(mid).is_none());
    assert!(doc.layer(nested).is_none());
    assert!(doc.layer(top).is_some());
    assert_eq!(doc.root_layers(), &[top, bg]);
}

#[test]
fn history_limit_bounds_undo_stack() {
    let mut doc = Document::new(32, 32).unwrap();
    let layer = add_paint(&mut doc, "Ink", None);
    doc.set_history_limit(2);
    for step in 0..3 {
        doc.edit(|d| {
            apply_stroke(
                d,
                layer,
                StrokeMode::Paint,
                &brush(RED, 1.0, 1.0),
                &[sample(5.5 + step as f32 * 5.0, 5.5, 1.0)],
            )
        })
        .unwrap();
    }
    assert_eq!(doc.undo_depth(), 2);
    doc.undo().unwrap();
    doc.undo().unwrap();
    assert_eq!(doc.undo(), Err(DocumentError::NothingToUndo));
    // Only the first stroke was dropped from history.
    assert_eq!(doc.pixel(layer, 5, 5), Some(RED));
}

#[test]
fn layer_tool_operations_duplicate_merge_group_and_reorder() {
    let mut doc = Document::new(64, 64).unwrap();
    let base = add_paint(&mut doc, "Base", None);
    // Paint a red dot on the base layer.
    doc.edit(|d| {
        apply_stroke(
            d,
            base,
            StrokeMode::Paint,
            &brush(Rgba8::new(255, 0, 0, 255), 4.0, 1.0),
            &[sample(20.0, 20.0, 1.0)],
        )
    })
    .unwrap();
    let top = add_paint(&mut doc, "Top", None);
    doc.edit(|d| {
        apply_stroke(
            d,
            top,
            StrokeMode::Paint,
            &brush(Rgba8::new(0, 0, 255, 255), 4.0, 1.0),
            &[sample(44.0, 44.0, 1.0)],
        )
    })
    .unwrap();

    // Duplicate shares the tiles and lands above the original.
    let copy = doc.edit(|d| d.duplicate_layer(top)).unwrap();
    let order: Vec<LayerId> = doc.layers_top_down();
    assert_eq!(order[0], copy);
    assert_eq!(order[1], top);
    assert_eq!(doc.layer(copy).unwrap().name(), "Top copy");
    assert_eq!(doc.pixel(copy, 44, 44), doc.pixel(top, 44, 44));

    // Group wraps a layer and its children stay reachable.
    let group = doc.edit(|d| d.group_layer(top)).unwrap();
    assert!(doc.layer(group).unwrap().is_group());
    assert_eq!(doc.layer(group).unwrap().children(), Some(&[top][..]));

    // Moving the copy into the group places it at the top of the children.
    assert!(doc.edit(|d| d.move_layer_into_group(copy, group)).unwrap());
    assert_eq!(doc.layer(group).unwrap().children(), Some(&[copy, top][..]));

    // Relative move puts copy directly above base at the root.
    assert!(doc.edit(|d| d.move_layer_relative(copy, base, false)).unwrap());
    let order = doc.layers_top_down();
    let base_pos = order.iter().position(|&id| id == base).unwrap();
    let copy_pos = order.iter().position(|&id| id == copy).unwrap();
    assert_eq!(base_pos, copy_pos + 1);

    // Merge copy (blue) down into base (red): both pixels survive.
    doc.edit(|d| d.merge_layer_down(copy)).unwrap();
    assert!(doc.layer(copy).is_none());
    assert_eq!(doc.pixel(base, 20, 20).unwrap().r, 255);
    assert_eq!(doc.pixel(base, 44, 44).unwrap().b, 255);

    // Removing a group removes its subtree.
    let removed = doc.edit(|d| d.remove_layer(group)).unwrap();
    assert!(removed.contains(&top));
    assert!(doc.layer(top).is_none());

    // All of the above is one undo history: undo restores the removed layer.
    doc.undo().unwrap();
    assert!(doc.layer(top).is_some());
}
