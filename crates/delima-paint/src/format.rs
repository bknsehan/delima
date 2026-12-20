//! Versioned single-file native project format (`.delimapaint`, v1.0).
//!
//! See `FORMAT.md` for the byte-level specification. Summary:
//!
//! - Little-endian binary, 8-byte magic `DLMPAINT`.
//! - `u16` major / `u16` minor version; this crate reads/writes `1.0` only.
//! - `u16` flags (all zero in v1) and `u16` reserved (zero), `u32` width,
//!   `u32` height, `u64` next layer ID.
//! - Root layer count and recursive top-to-bottom layer tree. Each layer has
//!   ID, kind, visible flag, opacity, name and TLV extension list; paint
//!   layers carry sorted sparse tiles encoded as raw straight RGBA8 128x128.
//! - Document extension list, then a trailing `u32` CRC-32 of all preceding
//!   bytes.
//!
//! Parsing is bounded by [`ParseLimits`] and every length is checked against
//! remaining input before allocation or slicing.

use std::collections::{BTreeMap, HashSet};
use std::fmt;

use crate::document::{
    Document, DocumentError, ExtensionBlock, GroupLayer, Layer, LayerId, LayerKind, PaintLayer,
    EXTENSION_CRITICAL, MAX_DIMENSION, MAX_EXTENSION_BYTES, MAX_EXTENSIONS, MAX_GROUP_DEPTH,
    MAX_LAYERS, MAX_NAME_BYTES, MAX_PIXELS,
};
use crate::tile::{Tile, TileCoord, TileGrid, TILE_BYTES, TILE_SIZE};

/// File magic, 8 bytes.
pub const MAGIC: &[u8; 8] = b"DLMPAINT";
/// Supported/emitted major format version.
pub const FORMAT_VERSION_MAJOR: u16 = 1;
/// Supported/emitted minor format version.
pub const FORMAT_VERSION_MINOR: u16 = 0;
/// Working project file extension.
pub const PROJECT_EXTENSION: &'static str = "delimapaint";
/// Hard upper bound on one project file in bytes (512 MiB).
pub const MAX_PROJECT_BYTES: usize = 512 * 1024 * 1024;
/// Hard upper bound on tiles stored for one paint layer.
pub const MAX_TILES_PER_LAYER: usize = 65_536;

const KIND_PAINT: u8 = 0;
const KIND_GROUP: u8 = 1;
const TILE_ENCODING_RAW_RGBA8: u8 = 0;

/// Bounds applied during parsing.
#[derive(Clone, Debug)]
pub struct ParseLimits {
    pub max_bytes: usize,
    pub max_dimension: u32,
    pub max_pixels: u64,
    pub max_layers: usize,
    pub max_depth: u32,
    pub max_name_bytes: usize,
    pub max_extensions: usize,
    pub max_extension_bytes: usize,
    pub max_tiles_per_layer: usize,
}

impl Default for ParseLimits {
    fn default() -> Self {
        Self {
            max_bytes: MAX_PROJECT_BYTES,
            max_dimension: MAX_DIMENSION,
            max_pixels: MAX_PIXELS,
            max_layers: MAX_LAYERS,
            max_depth: MAX_GROUP_DEPTH,
            max_name_bytes: MAX_NAME_BYTES,
            max_extensions: MAX_EXTENSIONS,
            max_extension_bytes: MAX_EXTENSION_BYTES,
            max_tiles_per_layer: MAX_TILES_PER_LAYER,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FormatError {
    TooLarge { limit: usize },
    Truncated,
    BadMagic,
    UnsupportedVersion { major: u16, minor: u16 },
    UnsupportedFlags,
    ChecksumMismatch,
    TrailingBytes,
    LimitExceeded(&'static str),
    Invalid(&'static str),
    InvalidUtf8,
    DuplicateLayerId(u64),
    DuplicateTile(TileCoord),
    UnsupportedTileEncoding(u8),
    UnsupportedCriticalExtension(u32),
    Document(DocumentError),
}

impl fmt::Display for FormatError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge { limit } => write!(f, "input exceeds {limit} byte limit"),
            Self::Truncated => write!(f, "truncated input"),
            Self::BadMagic => write!(f, "not a DELIMA Paint project (bad magic)"),
            Self::UnsupportedVersion { major, minor } => {
                write!(f, "unsupported format version {major}.{minor}")
            }
            Self::UnsupportedFlags => write!(f, "unsupported header/layer flags"),
            Self::ChecksumMismatch => write!(f, "project checksum mismatch"),
            Self::TrailingBytes => write!(f, "trailing bytes after project payload"),
            Self::LimitExceeded(what) => write!(f, "parse limit exceeded: {what}"),
            Self::Invalid(what) => write!(f, "invalid project: {what}"),
            Self::InvalidUtf8 => write!(f, "invalid UTF-8 string"),
            Self::DuplicateLayerId(id) => write!(f, "duplicate layer id {id}"),
            Self::DuplicateTile(coord) => {
                write!(f, "duplicate tile ({}, {})", coord.tx, coord.ty)
            }
            Self::UnsupportedTileEncoding(encoding) => {
                write!(f, "unsupported tile encoding {encoding}")
            }
            Self::UnsupportedCriticalExtension(tag) => {
                write!(f, "unsupported critical extension 0x{tag:08x}")
            }
            Self::Document(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for FormatError {}

impl From<DocumentError> for FormatError {
    fn from(error: DocumentError) -> Self {
        Self::Document(error)
    }
}

/// CRC-32 (IEEE 802.3, reflected polynomial `0xEDB88320`).
pub(crate) fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

/// Encode a document into canonical `.delimapaint` bytes.
///
/// Tiles are emitted in `(ty, tx)` order, empty tiles are omitted, and the
/// caller's layer/extension order is preserved.
#[must_use]
pub fn encode(document: &Document) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(MAGIC);
    put_u16(&mut out, FORMAT_VERSION_MAJOR);
    put_u16(&mut out, FORMAT_VERSION_MINOR);
    put_u16(&mut out, 0); // flags
    put_u16(&mut out, 0); // reserved
    put_u32(&mut out, document.width());
    put_u32(&mut out, document.height());
    put_u64(&mut out, document.next_layer_id());
    put_u32(&mut out, document.root_layers().len() as u32);
    for &root in document.root_layers() {
        encode_layer(document, root, &mut out);
    }
    put_extensions(&mut out, document.extensions());
    let checksum = crc32(&out);
    put_u32(&mut out, checksum);
    out
}

fn encode_layer(document: &Document, id: LayerId, out: &mut Vec<u8>) {
    let layer = document.layer(id).expect("layer tree invariant");
    put_u64(out, id.get());
    match &layer.kind {
        LayerKind::Paint(_) => put_u8(out, KIND_PAINT),
        LayerKind::Group(_) => put_u8(out, KIND_GROUP),
    }
    let flags = if layer.visible { 1u8 } else { 0u8 };
    put_u8(out, flags);
    put_u8(out, layer.opacity);
    put_u8(out, 0); // reserved
    put_bytes_u16_slice(out, layer.name.as_bytes());
    let internal = if layer.blend_mode() != crate::document::BlendMode::Normal
        || layer.alpha_lock()
        || layer.clipping()
    {
        Some(ExtensionBlock {
            tag: crate::document::EXT_LAYER_COMPOSITE,
            data: vec![
                layer.blend_mode().to_u8(),
                u8::from(layer.alpha_lock()) | (u8::from(layer.clipping()) << 1),
                0,
            ],
        })
    } else {
        None
    };
    put_u16(out, (layer.extensions.len() + usize::from(internal.is_some())) as u16);
    for block in &layer.extensions {
        put_extension_block(out, block);
    }
    if let Some(block) = internal {
        put_extension_block(out, &block);
    }
    match &layer.kind {
        LayerKind::Group(group) => {
            put_u32(out, group.children.len() as u32);
            for &child in &group.children {
                encode_layer(document, child, out);
            }
        }
        LayerKind::Paint(paint) => {
            let coords: Vec<TileCoord> = paint
                .tiles
                .sorted_coords()
                .into_iter()
                .filter(|&coord| paint.tiles.tile(coord).is_some_and(|tile| !tile.is_empty()))
                .collect();
            put_u32(out, coords.len() as u32);
            for coord in coords {
                let Some(tile) = paint.tiles.tile(coord) else {
                    continue;
                };
                put_u16(out, coord.tx);
                put_u16(out, coord.ty);
                put_u8(out, TILE_ENCODING_RAW_RGBA8);
                put_u32(out, TILE_BYTES as u32);
                out.extend_from_slice(tile.pixels());
            }
        }
    }
}

fn put_extensions(out: &mut Vec<u8>, extensions: &[ExtensionBlock]) {
    put_u16(out, extensions.len() as u16);
    for block in extensions {
        put_extension_block(out, block);
    }
}

fn put_extension_block(out: &mut Vec<u8>, block: &ExtensionBlock) {
    put_u32(out, block.tag);
    put_u32(out, block.data.len() as u32);
    out.extend_from_slice(&block.data);
}

fn put_bytes_u16_slice(out: &mut Vec<u8>, bytes: &[u8]) {
    put_u16(out, bytes.len() as u16);
    out.extend_from_slice(bytes);
}

fn put_u8(out: &mut Vec<u8>, value: u8) {
    out.push(value);
}
fn put_u16(out: &mut Vec<u8>, value: u16) {
    out.extend_from_slice(&value.to_le_bytes());
}
fn put_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}
fn put_u64(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_le_bytes());
}

/// Decode with default [`ParseLimits`].
pub fn decode(bytes: &[u8]) -> Result<Document, FormatError> {
    decode_with_limits(bytes, &ParseLimits::default())
}

/// Decode with explicit bounds. Never allocates based on an unchecked length:
/// all reads are checked against the remaining slice first.
pub fn decode_with_limits(bytes: &[u8], limits: &ParseLimits) -> Result<Document, FormatError> {
    if bytes.len() > limits.max_bytes {
        return Err(FormatError::TooLarge {
            limit: limits.max_bytes,
        });
    }
    if bytes.len() < 4 + 32 {
        return Err(FormatError::Truncated);
    }
    let payload_len = bytes.len() - 4;
    let (content, checksum_bytes) = bytes.split_at(payload_len);
    let stored = u32::from_le_bytes([
        checksum_bytes[0],
        checksum_bytes[1],
        checksum_bytes[2],
        checksum_bytes[3],
    ]);
    if crc32(content) != stored {
        return Err(FormatError::ChecksumMismatch);
    }
    let mut cursor = Cursor::new(content);
    let magic = cursor.take(8)?;
    if magic != MAGIC {
        return Err(FormatError::BadMagic);
    }
    let major = cursor.read_u16()?;
    let minor = cursor.read_u16()?;
    if major != FORMAT_VERSION_MAJOR || minor > FORMAT_VERSION_MINOR {
        return Err(FormatError::UnsupportedVersion { major, minor });
    }
    let flags = cursor.read_u16()?;
    let reserved = cursor.read_u16()?;
    if flags != 0 || reserved != 0 {
        return Err(FormatError::UnsupportedFlags);
    }
    let width = cursor.read_u32()?;
    let height = cursor.read_u32()?;
    if width == 0
        || height == 0
        || width > limits.max_dimension
        || height > limits.max_dimension
    {
        return Err(FormatError::LimitExceeded("dimensions"));
    }
    if u64::from(width) * u64::from(height) > limits.max_pixels {
        return Err(FormatError::LimitExceeded("canvas pixels"));
    }
    let next_layer_id = cursor.read_u64()?;
    if next_layer_id == 0 {
        return Err(FormatError::Invalid("next layer id is zero"));
    }
    let root_count = cursor.read_u32()? as usize;
    if root_count > limits.max_layers {
        return Err(FormatError::LimitExceeded("root layer count"));
    }
    let mut seen_ids = HashSet::new();
    let mut total_layers = 0usize;
    let mut roots = Vec::with_capacity(root_count.min(1024));
    let mut layers = BTreeMap::new();
    for _ in 0..root_count {
        let id = parse_layer(
            &mut cursor,
            limits,
            0,
            &mut seen_ids,
            &mut total_layers,
            &mut layers,
            width,
            height,
        )?;
        roots.push(id);
    }
    let extensions = parse_extensions(&mut cursor, limits)?;
    if cursor.remaining() != 0 {
        return Err(FormatError::TrailingBytes);
    }
    Document::from_parts(
        width,
        height,
        next_layer_id,
        roots,
        layers,
        extensions,
    )
    .map_err(FormatError::from)
}

#[allow(clippy::too_many_arguments)]
fn parse_layer(
    cursor: &mut Cursor<'_>,
    limits: &ParseLimits,
    depth: u32,
    seen_ids: &mut HashSet<u64>,
    total_layers: &mut usize,
    layers: &mut BTreeMap<LayerId, Layer>,
    width: u32,
    height: u32,
) -> Result<LayerId, FormatError> {
    if depth > limits.max_depth {
        return Err(FormatError::LimitExceeded("group depth"));
    }
    *total_layers += 1;
    if *total_layers > limits.max_layers {
        return Err(FormatError::LimitExceeded("layer count"));
    }
    let raw_id = cursor.read_u64()?;
    let id = LayerId::new(raw_id).ok_or(FormatError::Invalid("zero layer id"))?;
    if !seen_ids.insert(raw_id) {
        return Err(FormatError::DuplicateLayerId(raw_id));
    }
    let kind_byte = cursor.read_u8()?;
    let flags = cursor.read_u8()?;
    if flags & !1 != 0 {
        return Err(FormatError::UnsupportedFlags);
    }
    let visible = flags & 1 != 0;
    let opacity = cursor.read_u8()?;
    let reserved = cursor.read_u8()?;
    if reserved != 0 {
        return Err(FormatError::Invalid("layer reserved byte is non-zero"));
    }
    let name_len = usize::from(cursor.read_u16()?);
    if name_len > limits.max_name_bytes {
        return Err(FormatError::LimitExceeded("layer name"));
    }
    let name_bytes = cursor.take(name_len)?;
    let name = std::str::from_utf8(name_bytes)
        .map_err(|_| FormatError::InvalidUtf8)?
        .to_owned();
    let mut extensions = parse_extensions(cursor, limits)?;
    let mut blend_mode = crate::document::BlendMode::Normal;
    let mut alpha_lock = false;
    let mut clipping = false;
    if let Some(position) = extensions
        .iter()
        .position(|block| block.tag == crate::document::EXT_LAYER_COMPOSITE)
    {
        let block = extensions.remove(position);
        if block.data.len() != 3 || block.data[2] != 0 || block.data[1] & !0x03 != 0 {
            return Err(FormatError::Invalid("invalid layer composite extension"));
        }
        blend_mode = crate::document::BlendMode::from_u8(block.data[0])
            .ok_or(FormatError::Invalid("unknown layer blend mode"))?;
        alpha_lock = block.data[1] & 1 != 0;
        clipping = block.data[1] & 2 != 0;
    }

    let kind = match kind_byte {
        KIND_PAINT => {
            let tile_count = cursor.read_u32()? as usize;
            let max_tx = width.div_ceil(TILE_SIZE);
            let max_ty = height.div_ceil(TILE_SIZE);
            let derived_max = usize::try_from(u64::from(max_tx) * u64::from(max_ty))
                .unwrap_or(usize::MAX)
                .min(limits.max_tiles_per_layer);
            if tile_count > derived_max {
                return Err(FormatError::LimitExceeded("tile count"));
            }
            let mut grid = TileGrid::new();
            let mut seen_tiles = HashSet::with_capacity(tile_count.min(1024));
            for _ in 0..tile_count {
                let tx = cursor.read_u16()?;
                let ty = cursor.read_u16()?;
                let coord = TileCoord::new(tx, ty);
                if u32::from(tx) >= max_tx || u32::from(ty) >= max_ty {
                    return Err(FormatError::Invalid("tile coordinate outside document"));
                }
                if !seen_tiles.insert(coord) {
                    return Err(FormatError::DuplicateTile(coord));
                }
                let encoding = cursor.read_u8()?;
                if encoding != TILE_ENCODING_RAW_RGBA8 {
                    return Err(FormatError::UnsupportedTileEncoding(encoding));
                }
                let data_len = cursor.read_u32()? as usize;
                if data_len != TILE_BYTES {
                    return Err(FormatError::Invalid("tile data length must be 65536"));
                }
                let data = cursor.take(data_len)?;
                if data.iter().all(|&byte| byte == 0) {
                    continue; // canonical sparse form omits transparent tiles
                }
                let tile = Tile::from_pixels(data.to_vec())
                    .ok_or(FormatError::Invalid("tile length"))?;
                grid.insert_tile(coord, tile);
            }
            LayerKind::Paint(PaintLayer { tiles: grid })
        }
        KIND_GROUP => {
            let child_count = cursor.read_u32()? as usize;
            if child_count > limits.max_layers.saturating_sub(*total_layers) {
                return Err(FormatError::LimitExceeded("child layer count"));
            }
            let mut children = Vec::with_capacity(child_count.min(1024));
            for _ in 0..child_count {
                let child = parse_layer(
                    cursor,
                    limits,
                    depth + 1,
                    seen_ids,
                    total_layers,
                    layers,
                    width,
                    height,
                )?;
                children.push(child);
            }
            LayerKind::Group(GroupLayer { children })
        }
        _ => return Err(FormatError::Invalid("unknown layer kind")),
    };

    layers.insert(
        id,
        Layer {
            id,
            name,
            visible,
            opacity,
            blend_mode,
            alpha_lock,
            clipping,
            extensions,
            kind,
        },
    );
    Ok(id)
}

fn parse_extensions(
    cursor: &mut Cursor<'_>,
    limits: &ParseLimits,
) -> Result<Vec<ExtensionBlock>, FormatError> {
    let count = usize::from(cursor.read_u16()?);
    if count > limits.max_extensions {
        return Err(FormatError::LimitExceeded("extension count"));
    }
    let mut extensions = Vec::with_capacity(count.min(64));
    for _ in 0..count {
        let tag = cursor.read_u32()?;
        let len = cursor.read_u32()? as usize;
        if len > limits.max_extension_bytes {
            return Err(FormatError::LimitExceeded("extension payload"));
        }
        if tag & EXTENSION_CRITICAL != 0 {
            return Err(FormatError::UnsupportedCriticalExtension(tag));
        }
        let data = cursor.take(len)?.to_vec();
        extensions.push(ExtensionBlock { tag, data });
    }
    Ok(extensions)
}

struct Cursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.data.len() - self.pos
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8], FormatError> {
        if len > self.remaining() {
            return Err(FormatError::Truncated);
        }
        let slice = &self.data[self.pos..self.pos + len];
        self.pos += len;
        Ok(slice)
    }

    fn read_u8(&mut self) -> Result<u8, FormatError> {
        Ok(self.take(1)?[0])
    }

    fn read_u16(&mut self) -> Result<u16, FormatError> {
        let bytes = self.take(2)?;
        Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
    }

    fn read_u32(&mut self) -> Result<u32, FormatError> {
        let bytes = self.take(4)?;
        Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    fn read_u64(&mut self) -> Result<u64, FormatError> {
        let bytes = self.take(8)?;
        Ok(u64::from_le_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]))
    }
}
