//! Headless CPU compositing of the visible layer tree.
//!
//! Rendering is separate from document mutation and persistence. Layer order
//! is top-to-bottom; compositing walks children in reverse (bottom first).
//! Hidden layers and hidden groups skip their whole subtree. Effective paint
//! alpha multiplies layer opacity by enclosing group opacities, then by the
//! current selection/fill factor. Blend modes, layer clipping and alpha lock
//! metadata persist with the document.

use crate::document::{BlendMode, Document, DocumentError, LayerId, LayerKind};
use crate::pixel::{scale_u8, Rgba8};
use crate::tile::TILE_SIZE;

#[derive(Clone, Copy)]
struct ClipBase {
    id: LayerId,
    factor: u8,
}

struct PaintNode {
    id: LayerId,
    factor: u8,
    blend: BlendMode,
    clip_base: Option<ClipBase>,
}

/// Composite `width` x `height` document pixels starting at `(x, y)` into a
/// row-major straight RGBA8 buffer. Dimensions are immutable per document.
pub fn composite_region(
    document: &Document,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
) -> Result<Vec<Rgba8>, DocumentError> {
    if width == 0 || height == 0 {
        return Ok(Vec::new());
    }
    let x_end = x.checked_add(width).ok_or(DocumentError::InvalidDimensions)?;
    let y_end = y.checked_add(height).ok_or(DocumentError::InvalidDimensions)?;
    if x_end > document.width() || y_end > document.height() {
        return Err(DocumentError::InvalidDimensions);
    }
    let mut nodes = Vec::new();
    let mut last_base = None;
    for &root in document.root_layers().iter().rev() {
        collect_node(document, root, 255, &mut last_base, &mut nodes);
    }
    let mut buffer = vec![Rgba8::TRANSPARENT; (width as usize) * (height as usize)];
    for node in nodes {
        composite_node(document, &node, x, y, width, height, &mut buffer);
    }
    Ok(buffer)
}

/// Composite the pixels of ONE paint layer — no blending, no opacity, no
/// clipping, no visibility check — for `width` x `height` document pixels
/// starting at `(x, y)` into a row-major straight RGBA8 buffer. Pixels the
/// layer does not cover are transparent. Only tiles that intersect the
/// region are visited, so no full-document buffer is ever allocated.
pub fn composite_layer_region(
    document: &Document,
    layer: LayerId,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
) -> Result<Vec<Rgba8>, DocumentError> {
    if width == 0 || height == 0 {
        return Ok(Vec::new());
    }
    let x_end = x.checked_add(width).ok_or(DocumentError::InvalidDimensions)?;
    let y_end = y.checked_add(height).ok_or(DocumentError::InvalidDimensions)?;
    if x_end > document.width() || y_end > document.height() {
        return Err(DocumentError::InvalidDimensions);
    }
    let layer_ref = document
        .layer(layer)
        .ok_or(DocumentError::LayerNotFound(layer))?;
    let LayerKind::Paint(paint) = &layer_ref.kind else {
        return Err(DocumentError::LayerNotPaint(layer));
    };
    let mut buffer = vec![Rgba8::TRANSPARENT; (width as usize) * (height as usize)];
    for coord in paint.tiles.sorted_coords() {
        let tile_x = u32::from(coord.tx) * TILE_SIZE;
        let tile_y = u32::from(coord.ty) * TILE_SIZE;
        // Tiles outside the requested region contribute nothing.
        if tile_x >= x_end || tile_y >= y_end || tile_x + TILE_SIZE <= x || tile_y + TILE_SIZE <= y
        {
            continue;
        }
        let from_x = tile_x.max(x);
        let to_x = (tile_x + TILE_SIZE).min(x_end);
        let from_y = tile_y.max(y);
        let to_y = (tile_y + TILE_SIZE).min(y_end);
        for doc_y in from_y..to_y {
            let row = ((doc_y - y) as usize) * (width as usize);
            for doc_x in from_x..to_x {
                buffer[row + (doc_x - x) as usize] = paint.tiles.pixel(doc_x, doc_y);
            }
        }
    }
    Ok(buffer)
}

fn collect_node(
    document: &Document,
    id: LayerId,
    group_multiplier: u8,
    last_base: &mut Option<ClipBase>,
    out: &mut Vec<PaintNode>,
) {
    let Some(layer) = document.layer(id) else {
        return;
    };
    match &layer.kind {
        LayerKind::Group(group) => {
            if !layer.visible() {
                return;
            }
            let multiplier = scale_u8(group_multiplier, layer.opacity());
            let mut child_base = None;
            for &child in group.children.iter().rev() {
                collect_node(document, child, multiplier, &mut child_base, out);
            }
        }
        LayerKind::Paint(_) => {
            let factor = scale_u8(layer.opacity(), group_multiplier);
            if layer.clipping() {
                if !layer.visible() || factor == 0 {
                    return;
                }
                let Some(base) = *last_base else {
                    return;
                };
                if base.factor == 0 {
                    return;
                }
                out.push(PaintNode {
                    id,
                    factor,
                    blend: layer.blend_mode(),
                    clip_base: Some(base),
                });
            } else {
                let base_factor = if layer.visible() { factor } else { 0 };
                *last_base = Some(ClipBase {
                    id,
                    factor: base_factor,
                });
                if !layer.visible() || factor == 0 {
                    return;
                }
                out.push(PaintNode {
                    id,
                    factor,
                    blend: layer.blend_mode(),
                    clip_base: None,
                });
            }
        }
    }
}

fn composite_node(
    document: &Document,
    node: &PaintNode,
    region_x: u32,
    region_y: u32,
    width: u32,
    height: u32,
    buffer: &mut [Rgba8],
) {
    let Some(layer) = document.layer(node.id) else {
        return;
    };
    let LayerKind::Paint(paint) = &layer.kind else {
        return;
    };
    let base_grid = node.clip_base.and_then(|base| {
        document.layer(base.id).and_then(|base_layer| match &base_layer.kind {
            LayerKind::Paint(p) => Some((&p.tiles, base.factor)),
            LayerKind::Group(_) => None,
        })
    });
    for ry in 0..height {
        let doc_y = region_y + ry;
        let row = (ry as usize) * (width as usize);
        for rx in 0..width {
            let doc_x = region_x + rx;
            let pixel = paint.tiles.pixel(doc_x, doc_y);
            if pixel.a == 0 {
                continue;
            }
            let mut scaled_alpha = scale_u8(pixel.a, node.factor);
            if let Some((base_tiles, base_factor)) = base_grid {
                let base_alpha = scale_u8(base_tiles.pixel(doc_x, doc_y).a, base_factor);
                scaled_alpha = scale_u8(scaled_alpha, base_alpha);
            }
            if scaled_alpha == 0 {
                continue;
            }
            let index = row + rx as usize;
            let dst = buffer[index];
            buffer[index] = if node.blend == BlendMode::Normal {
                Rgba8::new(pixel.r, pixel.g, pixel.b, scaled_alpha).over(dst)
            } else {
                blend_pixel(dst, pixel, scaled_alpha, node.blend)
            };
        }
    }
}

fn blend_channel(mode: BlendMode, backdrop: f64, source: f64) -> f64 {
    match mode {
        BlendMode::Normal => source,
        BlendMode::Multiply => backdrop * source,
        BlendMode::Screen => backdrop + source - backdrop * source,
        BlendMode::Overlay => {
            if backdrop <= 0.5 {
                2.0 * backdrop * source
            } else {
                1.0 - 2.0 * (1.0 - backdrop) * (1.0 - source)
            }
        }
        BlendMode::SoftLight => {
            if source <= 0.5 {
                backdrop - (1.0 - 2.0 * source) * backdrop * (1.0 - backdrop)
            } else {
                let d = if backdrop <= 0.25 {
                    ((16.0 * backdrop - 12.0) * backdrop + 4.0) * backdrop
                } else {
                    backdrop.sqrt()
                };
                backdrop + (2.0 * source - 1.0) * (d - backdrop)
            }
        }
        BlendMode::Add => (backdrop + source).min(1.0),
        BlendMode::Darken => backdrop.min(source),
        BlendMode::Lighten => backdrop.max(source),
    }
}

pub(crate) fn blend_pixel(dst: Rgba8, src: Rgba8, src_alpha: u8, mode: BlendMode) -> Rgba8 {
    let sa = f64::from(src_alpha) / 255.0;
    let da = f64::from(dst.a) / 255.0;
    let out_a = sa + da * (1.0 - sa);
    if out_a <= 1.0e-12 {
        return Rgba8::TRANSPARENT;
    }
    let channel = |cb: u8, cs: u8| -> u8 {
        let cb_f = f64::from(cb) / 255.0;
        let cs_f = f64::from(cs) / 255.0;
        let blended = blend_channel(mode, cb_f, cs_f);
        let out = ((1.0 - sa) * da * cb_f
            + (1.0 - da) * sa * cs_f
            + sa * da * blended)
            / out_a;
        (out * 255.0).round().clamp(0.0, 255.0) as u8
    };
    Rgba8::new(
        channel(dst.r, src.r),
        channel(dst.g, src.g),
        channel(dst.b, src.b),
        (out_a * 255.0).round().clamp(0.0, 255.0) as u8,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stroke::{apply_stroke, Brush, StrokeMode, StrokeSample};

    fn fill_layer(doc: &mut Document, id: LayerId, color: Rgba8) {
        doc.edit(|d| {
            apply_stroke(
                d,
                id,
                StrokeMode::Paint,
                &Brush::new(color, 20.0, 1.0),
                &[StrokeSample::new(20.5, 20.5, 1.0)],
            )
        })
        .unwrap();
    }

    #[test]
    fn multiply_blend_and_clipping_mask_work() {
        let mut doc = Document::new(64, 64).unwrap();
        let (base, top) = doc
            .edit(|d| {
                let base = d.create_paint_layer("Base", None)?;
                let top = d.create_paint_layer("Top", None)?;
                Ok((base, top))
            })
            .unwrap();
        fill_layer(&mut doc, base, Rgba8::new(200, 100, 50, 255));
        fill_layer(&mut doc, top, Rgba8::new(128, 255, 255, 255));
        // Clip top to base and multiply it.
        doc.edit(|d| {
            d.set_layer_clipping(top, true)?;
            d.set_layer_blend_mode(top, BlendMode::Multiply)
        })
        .unwrap();
        let pixels = composite_region(&doc, 0, 0, 64, 64).unwrap();
        let inside = pixels[20 * 64 + 20];
        assert!(inside.a == 255 && inside.b < inside.r && inside.r <= 130);
        assert_eq!(pixels[0], Rgba8::TRANSPARENT);
    }
}
