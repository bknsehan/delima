//! Dirty-tile compositing cache shared by the GTK canvas renderer.
//!
//! Tiles are composited only when marked dirty (or not yet cached), never for
//! the whole document. The pure cache part is display-free and tested without
//! GTK; the UI layer turns cached straight RGBA8 tiles into Cairo surfaces.

use std::collections::{HashMap, HashSet};

use crate::document::{Document, LayerKind};
use crate::effects::{ImageEffects, apply_blur, apply_color_adjustments};
use crate::model::PaintError;
use crate::pixel::Rgba8;
use crate::render::composite_region;
use crate::tile::{TileCoord, TILE_BYTES, TILE_SIZE};

/// Composites one 128×128 tile of the visible layer tree into straight RGBA8.
///
/// Edge tiles are padded with transparent pixels to the full tile size; tiles
/// outside the document are fully transparent.
pub fn composite_tile_rgba(document: &Document, coord: TileCoord) -> Result<Vec<u8>, PaintError> {
    let x0 = u32::from(coord.tx) * TILE_SIZE;
    let y0 = u32::from(coord.ty) * TILE_SIZE;
    if x0 >= document.width() || y0 >= document.height() {
        return Ok(vec![0u8; TILE_BYTES]);
    }
    let mut any_paint_tile = false;
    for id in document.layers_top_down() {
        if let Some(layer) = document.layer(id) {
            if let LayerKind::Paint(paint) = &layer.kind {
                if paint.tiles.tile(coord).is_some() {
                    any_paint_tile = true;
                    break;
                }
            }
        }
    }
    if !any_paint_tile {
        return Ok(vec![0u8; TILE_BYTES]);
    }
    let region_w = (document.width() - x0).min(TILE_SIZE);
    let region_h = (document.height() - y0).min(TILE_SIZE);
    let pixels = composite_region(document, x0, y0, region_w, region_h)
        .map_err(PaintError::Document)?;
    let mut tile = vec![0u8; TILE_BYTES];
    let tile_stride = TILE_SIZE as usize * 4;
    for ry in 0..region_h as usize {
        let src_row = ry * region_w as usize;
        let dst_row = ry * tile_stride;
        for rx in 0..region_w as usize {
            let pixel = pixels[src_row + rx];
            let dst = dst_row + rx * 4;
            tile[dst] = pixel.r;
            tile[dst + 1] = pixel.g;
            tile[dst + 2] = pixel.b;
            tile[dst + 3] = pixel.a;
        }
    }
    Ok(tile)
}

/// Full-canvas composite with editable effects applied.
pub fn composite_with_effects(
    document: &Document,
    effects: ImageEffects,
) -> Result<Vec<Rgba8>, PaintError> {
    let width = document.width();
    let height = document.height();
    let mut pixels = composite_region(document, 0, 0, width, height)
        .map_err(PaintError::Document)?;
    crate::effects::apply_effects(&mut pixels, width, height, effects);
    Ok(pixels)
}

/// Composites one tile with color adjustments and blur preview. Non-default
/// blur pads the composited region so tile edges match the full canvas.
pub fn composite_tile_rgba_with_effects(
    document: &Document,
    coord: TileCoord,
    effects: ImageEffects,
) -> Result<Vec<u8>, PaintError> {
    if effects.is_default() {
        return composite_tile_rgba(document, coord);
    }
    let x0 = u32::from(coord.tx) * TILE_SIZE;
    let y0 = u32::from(coord.ty) * TILE_SIZE;
    if x0 >= document.width() || y0 >= document.height() {
        return Ok(vec![0u8; TILE_BYTES]);
    }
    let region_w = (document.width() - x0).min(TILE_SIZE);
    let region_h = (document.height() - y0).min(TILE_SIZE);
    let support = if effects.has_blur() { effects.blur_support() } else { 0 };
    let ext_x0 = x0.saturating_sub(support);
    let ext_y0 = y0.saturating_sub(support);
    let ext_x1 = (x0 + region_w + support).min(document.width());
    let ext_y1 = (y0 + region_h + support).min(document.height());
    let ext_w = ext_x1 - ext_x0;
    let ext_h = ext_y1 - ext_y0;
    let mut pixels = composite_region(document, ext_x0, ext_y0, ext_w, ext_h)
        .map_err(PaintError::Document)?;
    apply_color_adjustments(&mut pixels, effects);
    if effects.has_blur() {
        apply_blur(&mut pixels, ext_w, ext_h, effects.blur);
    }
    let mut tile = vec![0u8; TILE_BYTES];
    let tile_stride = TILE_SIZE as usize * 4;
    let offset_x = (x0 - ext_x0) as usize;
    let offset_y = (y0 - ext_y0) as usize;
    for ry in 0..region_h as usize {
        let src_row = (ry + offset_y) * ext_w as usize + offset_x;
        let dst_row = ry * tile_stride;
        for rx in 0..region_w as usize {
            let pixel = pixels[src_row + rx];
            let dst = dst_row + rx * 4;
            tile[dst] = pixel.r;
            tile[dst + 1] = pixel.g;
            tile[dst + 2] = pixel.b;
            tile[dst + 3] = pixel.a;
        }
    }
    Ok(tile)
}

/// Straight RGBA8 cache for composited tiles.
#[derive(Default)]
pub struct TileCache {
    tiles: HashMap<TileCoord, Vec<u8>>,
}

impl TileCache {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Recomposites `coord` and returns whether its bytes changed.
    pub fn refresh(&mut self, document: &Document, coord: TileCoord) -> Result<bool, PaintError> {
        let pixels = composite_tile_rgba(document, coord)?;
        Ok(self.store(coord, pixels))
    }

    /// Refreshes a tile using preview/committed image effects.
    pub fn refresh_with_effects(
        &mut self,
        document: &Document,
        coord: TileCoord,
        effects: ImageEffects,
    ) -> Result<bool, PaintError> {
        let pixels = composite_tile_rgba_with_effects(document, coord, effects)?;
        Ok(self.store(coord, pixels))
    }

    fn store(&mut self, coord: TileCoord, pixels: Vec<u8>) -> bool {
        let changed = match self.tiles.get(&coord) {
            Some(existing) => existing != &pixels,
            None => true,
        };
        if changed {
            self.tiles.insert(coord, pixels);
        }
        changed
    }

    #[must_use]
    pub fn get(&self, coord: TileCoord) -> Option<&[u8]> {
        self.tiles.get(&coord).map(Vec::as_slice)
    }

    pub fn clear(&mut self) {
        self.tiles.clear();
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.tiles.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.tiles.is_empty()
    }
}

/// Tracks which cached tiles need recompositing for the next frame.
#[derive(Default)]
pub struct DirtyTileTracker {
    dirty: HashSet<TileCoord>,
}

impl DirtyTileTracker {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn mark(&mut self, coords: &[TileCoord]) {
        for coord in coords {
            self.dirty.insert(*coord);
        }
    }

    /// Returns true exactly once for a dirty tile until it is refreshed.
    pub fn take(&mut self, coord: TileCoord) -> bool {
        self.dirty.remove(&coord)
    }

    #[must_use]
    pub fn is_dirty(&self, coord: TileCoord) -> bool {
        self.dirty.contains(&coord)
    }

    pub fn clear(&mut self) {
        self.dirty.clear();
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.dirty.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::Document;
    use crate::pixel::Rgba8;
    use crate::stroke::{apply_stroke, Brush, StrokeMode, StrokeSample};

    fn doc_with_stroke() -> (Document, crate::document::LayerId) {
        let mut doc = Document::new(300, 200).unwrap();
        let layer = doc.edit(|d| d.create_paint_layer("Ink", None)).unwrap();
        doc.edit(|d| {
            apply_stroke(
                d,
                layer,
                StrokeMode::Paint,
                &Brush {
                    color: Rgba8::new(255, 0, 0, 255),
                    radius: 4.0,
                    spacing: 1.0,
                },
                &[
                    StrokeSample { x: 10.5, y: 10.5, pressure: 1.0 },
                    StrokeSample { x: 150.5, y: 10.5, pressure: 1.0 },
                ],
            )
        })
        .unwrap();
        (doc, layer)
    }

    #[test]
    fn tile_composite_pads_edges_and_respects_origin() {
        let (doc, _layer) = doc_with_stroke();
        let tile0 = composite_tile_rgba(&doc, TileCoord::new(0, 0)).unwrap();
        assert_eq!(tile0.len(), TILE_BYTES);
        let offset = ((10 * 128 + 10) * 4) as usize;
        assert_eq!(&tile0[offset..offset + 4], &[255, 0, 0, 255]);
        let tile1 = composite_tile_rgba(&doc, TileCoord::new(1, 0)).unwrap();
        let offset = ((10 * 128 + 22) * 4) as usize;
        assert_eq!(&tile1[offset..offset + 4], &[255, 0, 0, 255]);
        // Outside the 300x200 document the padded pixels stay transparent.
        let far = ((20 * 128 + 100) * 4) as usize;
        assert_eq!(&tile1[far..far + 4], &[0, 0, 0, 0]);
        // A tile wholly outside the document is transparent.
        let outside = composite_tile_rgba(&doc, TileCoord::new(9, 9)).unwrap();
        assert!(outside.iter().all(|&byte| byte == 0));
    }

    #[test]
    fn cache_refreshes_only_dirty_tiles_and_detects_changes() {
        let (mut doc, layer) = doc_with_stroke();
        let mut cache = TileCache::new();
        let coord0 = TileCoord::new(0, 0);
        let coord1 = TileCoord::new(1, 0);
        assert!(cache.refresh(&doc, coord0).unwrap());
        assert!(cache.refresh(&doc, coord1).unwrap());
        // Refreshing unchanged tiles reports no change.
        assert!(!cache.refresh(&doc, coord0).unwrap());
        assert!(!cache.refresh(&doc, coord1).unwrap());
        assert_eq!(cache.len(), 2);

        // A stroke inside tile 0 must not change tile 1's cached bytes.
        let before1 = cache.get(coord1).unwrap().to_vec();
        doc.edit(|d| {
            apply_stroke(
                d,
                layer,
                StrokeMode::Paint,
                &Brush {
                    color: Rgba8::new(0, 0, 255, 255),
                    radius: 2.0,
                    spacing: 1.0,
                },
                &[StrokeSample { x: 20.5, y: 20.5, pressure: 1.0 }],
            )
        })
        .unwrap();
        assert!(cache.refresh(&doc, coord0).unwrap());
        assert!(!cache.refresh(&doc, coord1).unwrap());
        assert_eq!(cache.get(coord1).unwrap(), before1.as_slice());
    }

    #[test]
    fn dirty_tracker_reports_each_tile_once() {
        let mut tracker = DirtyTileTracker::new();
        let coord = TileCoord::new(2, 3);
        tracker.mark(&[coord, TileCoord::new(1, 1)]);
        assert!(tracker.take(coord));
        assert!(!tracker.take(coord));
        assert!(tracker.is_dirty(TileCoord::new(1, 1)));
        tracker.clear();
        assert_eq!(tracker.len(), 0);
    }
}
