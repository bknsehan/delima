//! Sparse 128 x 128 RGBA8 tiles.
//!
//! A tile always stores 128 rows of 128 pixels in row-major order with four
//! bytes per pixel (`R, G, B, A`), so `TILE_BYTES == 65536`. Tiles are held
//! behind `Arc`: cloning a document snapshot only clones the coordinate map,
//! and the first write to a shared tile detaches (copies) that tile once.

use std::collections::HashMap;
use std::sync::Arc;

use crate::pixel::Rgba8;

/// Tile edge length in pixels.
pub const TILE_SIZE: u32 = 128;
/// Serialized / in-memory size of one dense tile in bytes.
pub const TILE_BYTES: usize = (TILE_SIZE as usize) * (TILE_SIZE as usize) * 4;

/// Tile coordinate in tile units (not pixels).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TileCoord {
    pub tx: u16,
    pub ty: u16,
}

impl TileCoord {
    #[must_use]
    pub const fn new(tx: u16, ty: u16) -> Self {
        Self { tx, ty }
    }

    /// Tile containing document pixel `(x, y)`.
    #[must_use]
    pub const fn from_pixel(x: u32, y: u32) -> Self {
        Self {
            tx: (x / TILE_SIZE) as u16,
            ty: (y / TILE_SIZE) as u16,
        }
    }
}

/// One 128 x 128 straight RGBA8 tile.
#[derive(Clone)]
pub(crate) struct Tile {
    pixels: Box<[u8]>,
}

impl Tile {
    pub(crate) fn new() -> Self {
        Self {
            pixels: vec![0u8; TILE_BYTES].into_boxed_slice(),
        }
    }

    pub(crate) fn from_pixels(pixels: Vec<u8>) -> Option<Self> {
        if pixels.len() != TILE_BYTES {
            return None;
        }
        Some(Self {
            pixels: pixels.into_boxed_slice(),
        })
    }

    pub(crate) fn pixels(&self) -> &[u8] {
        &self.pixels
    }

    #[must_use]
    pub(crate) fn is_empty(&self) -> bool {
        self.pixels.iter().all(|&byte| byte == 0)
    }

    #[must_use]
    pub(crate) fn get(&self, x: u32, y: u32) -> Rgba8 {
        let offset = pixel_offset(x, y);
        Rgba8::new(
            self.pixels[offset],
            self.pixels[offset + 1],
            self.pixels[offset + 2],
            self.pixels[offset + 3],
        )
    }

    pub(crate) fn set(&mut self, x: u32, y: u32, pixel: Rgba8) {
        let offset = pixel_offset(x, y);
        self.pixels[offset] = pixel.r;
        self.pixels[offset + 1] = pixel.g;
        self.pixels[offset + 2] = pixel.b;
        self.pixels[offset + 3] = pixel.a;
    }
}

#[inline]
fn pixel_offset(x: u32, y: u32) -> usize {
    debug_assert!(x < TILE_SIZE && y < TILE_SIZE);
    ((y * TILE_SIZE + x) * 4) as usize
}

/// Sparse map of tile coordinates to copy-on-write tiles.
///
/// Missing coordinates are fully transparent tiles and allocate nothing.
#[derive(Clone, Default)]
pub(crate) struct TileGrid {
    tiles: HashMap<TileCoord, Arc<Tile>>,
}

impl TileGrid {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn len(&self) -> usize {
        self.tiles.len()
    }

    pub(crate) fn tile(&self, coord: TileCoord) -> Option<&Tile> {
        self.tiles.get(&coord).map(Arc::as_ref)
    }

    /// Mutable tile, detaching from snapshots if shared.
    pub(crate) fn tile_mut_existing(&mut self, coord: TileCoord) -> Option<&mut Tile> {
        self.tiles.get_mut(&coord).map(Arc::make_mut)
    }

    /// Mutable tile, allocating a transparent tile if absent.
    pub(crate) fn tile_mut_or_insert(&mut self, coord: TileCoord) -> &mut Tile {
        Arc::make_mut(
            self.tiles
                .entry(coord)
                .or_insert_with(|| Arc::new(Tile::new())),
        )
    }

    pub(crate) fn remove_tile(&mut self, coord: TileCoord) {
        self.tiles.remove(&coord);
    }

    pub(crate) fn insert_tile(&mut self, coord: TileCoord, tile: Tile) {
        self.tiles.insert(coord, Arc::new(tile));
    }

    /// Coordinates sorted by `(ty, tx)` for deterministic iteration.
    pub(crate) fn sorted_coords(&self) -> Vec<TileCoord> {
        let mut coords: Vec<TileCoord> = self.tiles.keys().copied().collect();
        coords.sort_unstable_by_key(|c| (c.ty, c.tx));
        coords
    }

    /// Read a document-space pixel, returning transparent when absent.
    pub(crate) fn pixel(&self, x: u32, y: u32) -> Rgba8 {
        let coord = TileCoord::from_pixel(x, y);
        match self.tiles.get(&coord) {
            Some(tile) => tile.get(x % TILE_SIZE, y % TILE_SIZE),
            None => Rgba8::TRANSPARENT,
        }
    }

    pub(crate) fn tile_bytes(&self) -> usize {
        self.tiles.len() * TILE_BYTES
    }
}
