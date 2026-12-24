//! Document model: sparse tiled layers, groups, stable IDs and transactions.
//!
//! Layer order is **top-to-bottom as shown in a layer panel**. The document
//! stores a root list in that order and each group stores its children in
//! that order. Rendering walks the tree in reverse (bottom layer first).
//!
//! Every mutation requires an active transaction. Call
//! [`Document::begin_transaction`] / [`Document::commit_transaction`], or use
//! [`Document::edit`] which commits on `Ok` and rolls back on `Err`.
//! Undo/redo stores copy-on-write document snapshots: tile payloads are only
//! copied when a tile is written while a snapshot still references it.

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::num::NonZeroU64;
use crate::effects::{EXT_IMAGE_EFFECTS, ImageEffects};
use crate::pixel::{scale_u8, Rgba8};
use crate::render::blend_pixel;
use crate::tile::{TileCoord, TileGrid, TILE_SIZE};

/// Maximum document width or height in pixels.
pub const MAX_DIMENSION: u32 = 16_384;
/// Maximum total pixels in a document.
pub const MAX_PIXELS: u64 = 64 * 1024 * 1024;
/// Maximum layers and groups in one document.
pub const MAX_LAYERS: usize = 4096;
/// Maximum tree depth (root layers are depth 0).
pub const MAX_GROUP_DEPTH: u32 = 32;
/// Maximum layer name length in UTF-8 bytes.
pub const MAX_NAME_BYTES: usize = 4096;
/// Maximum extension blocks on a document or layer.
pub const MAX_EXTENSIONS: usize = 256;
/// Maximum payload bytes per extension block.
pub const MAX_EXTENSION_BYTES: usize = 16 * 1024 * 1024;
/// Default maximum number of undo transactions kept.
pub const DEFAULT_HISTORY_LIMIT: usize = 64;

/// High bit of an extension tag: the reader must understand this extension
/// or reject the file instead of silently ignoring it.
pub const EXTENSION_CRITICAL: u32 = 0x8000_0000;
/// Reserved critical tag for clipping configuration (future extension).
pub const RESERVED_EXT_CLIPPING: u32 = EXTENSION_CRITICAL | 0x0001;
/// Reserved critical tag for layer masks (future extension).
pub const RESERVED_EXT_MASK: u32 = EXTENSION_CRITICAL | 0x0002;
/// Reserved critical tag for blend mode selection (future extension).
pub const RESERVED_EXT_BLEND_MODE: u32 = EXTENSION_CRITICAL | 0x0003;
/// Reserved critical tag for editable effects (future extension).
pub const RESERVED_EXT_EDITABLE_EFFECTS: u32 = EXTENSION_CRITICAL | 0x0004;

/// Stable, non-zero layer identifier. IDs are unique for the lifetime of a
/// document and are preserved by save/load and undo/redo.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct LayerId(NonZeroU64);

impl LayerId {
    #[must_use]
    pub fn new(raw: u64) -> Option<Self> {
        NonZeroU64::new(raw).map(Self)
    }

    #[must_use]
    pub const fn get(self) -> u64 {
        self.0.get()
    }
}

impl fmt::Display for LayerId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0.get())
    }
}

/// A forward-compatible opaque extension block (tag + payload bytes).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtensionBlock {
    pub tag: u32,
    pub data: Vec<u8>,
}

/// Non-critical layer extension storing blend mode, alpha lock and clipping.
pub const EXT_LAYER_COMPOSITE: u32 = 0x7f01;

/// Layer blending mode used when compositing over lower layers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BlendMode {
    #[default]
    Normal,
    Multiply,
    Screen,
    Overlay,
    SoftLight,
    Add,
    Darken,
    Lighten,
}

impl BlendMode {
    pub const ALL: [Self; 8] = [
        Self::Normal,
        Self::Multiply,
        Self::Screen,
        Self::Overlay,
        Self::SoftLight,
        Self::Add,
        Self::Darken,
        Self::Lighten,
    ];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Normal => "Normal",
            Self::Multiply => "Multiply",
            Self::Screen => "Screen",
            Self::Overlay => "Overlay",
            Self::SoftLight => "Soft Light",
            Self::Add => "Add",
            Self::Darken => "Darken",
            Self::Lighten => "Lighten",
        }
    }

    #[must_use]
    pub const fn to_u8(self) -> u8 {
        match self {
            Self::Normal => 0,
            Self::Multiply => 1,
            Self::Screen => 2,
            Self::Overlay => 3,
            Self::SoftLight => 4,
            Self::Add => 5,
            Self::Darken => 6,
            Self::Lighten => 7,
        }
    }

    #[must_use]
    pub const fn from_u8(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Normal),
            1 => Some(Self::Multiply),
            2 => Some(Self::Screen),
            3 => Some(Self::Overlay),
            4 => Some(Self::SoftLight),
            5 => Some(Self::Add),
            6 => Some(Self::Darken),
            7 => Some(Self::Lighten),
            _ => None,
        }
    }
}

/// Paintable raster layer holding sparse tiles.
#[derive(Clone)]
pub struct PaintLayer {
    pub(crate) tiles: TileGrid,
}

/// Group of ordered child layers (top-to-bottom).
#[derive(Clone)]
pub struct GroupLayer {
    pub(crate) children: Vec<LayerId>,
}

#[derive(Clone)]
pub enum LayerKind {
    Paint(PaintLayer),
    Group(GroupLayer),
}

#[derive(Clone)]
pub struct Layer {
    pub(crate) id: LayerId,
    pub(crate) name: String,
    pub(crate) visible: bool,
    /// Opacity in `0..=255`; `255` is fully opaque.
    pub(crate) opacity: u8,
    pub(crate) blend_mode: BlendMode,
    pub(crate) alpha_lock: bool,
    pub(crate) clipping: bool,
    pub(crate) extensions: Vec<ExtensionBlock>,
    pub(crate) kind: LayerKind,
}

impl Layer {
    #[must_use]
    pub const fn id(&self) -> LayerId {
        self.id
    }

    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    #[must_use]
    pub const fn visible(&self) -> bool {
        self.visible
    }

    /// Opacity in `0..=255`.
    #[must_use]
    pub const fn opacity(&self) -> u8 {
        self.opacity
    }

    #[must_use]
    pub const fn blend_mode(&self) -> BlendMode {
        self.blend_mode
    }

    #[must_use]
    pub const fn alpha_lock(&self) -> bool {
        self.alpha_lock
    }

    #[must_use]
    pub const fn clipping(&self) -> bool {
        self.clipping
    }

    #[must_use]
    pub fn extensions(&self) -> &[ExtensionBlock] {
        &self.extensions
    }

    #[must_use]
    pub const fn is_paint(&self) -> bool {
        matches!(self.kind, LayerKind::Paint(_))
    }

    #[must_use]
    pub const fn is_group(&self) -> bool {
        matches!(self.kind, LayerKind::Group(_))
    }

    /// Children in top-to-bottom order, or `None` for a paint layer.
    #[must_use]
    pub fn children(&self) -> Option<&[LayerId]> {
        match &self.kind {
            LayerKind::Paint(_) => None,
            LayerKind::Group(group) => Some(&group.children),
        }
    }

    #[must_use]
    pub fn tile_count(&self) -> usize {
        match &self.kind {
            LayerKind::Paint(paint) => paint.tiles.len(),
            LayerKind::Group(_) => 0,
        }
    }

    /// Allocated tile payload bytes for this layer (sparse).
    #[must_use]
    pub fn tile_bytes(&self) -> usize {
        match &self.kind {
            LayerKind::Paint(paint) => paint.tiles.tile_bytes(),
            LayerKind::Group(_) => 0,
        }
    }
}

/// Errors from document, layer, transaction and stroke operations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DocumentError {
    InvalidDimensions,
    InvalidName,
    InvalidExtensions,
    UnsupportedExtension(u32),
    LayerNotFound(LayerId),
    LayerNotPaint(LayerId),
    LayerNotGroup(LayerId),
    DuplicateLayerId(LayerId),
    LayerIdExhausted,
    TooManyLayers,
    GroupTooDeep,
    InvalidLayerMove,
    NoActiveTransaction,
    TransactionAlreadyActive,
    NoTransactionToCommit,
    NoTransactionToRollback,
    NothingToUndo,
    NothingToRedo,
    InvalidTileCoord(TileCoord),
    InvalidNextLayerId,
    StrokeError(&'static str),
}

impl fmt::Display for DocumentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidDimensions => write!(f, "invalid document dimensions"),
            Self::InvalidName => write!(f, "invalid layer name"),
            Self::InvalidExtensions => write!(f, "invalid extension block list"),
            Self::UnsupportedExtension(tag) => {
                write!(f, "unsupported critical extension 0x{tag:08x}")
            }
            Self::LayerNotFound(id) => write!(f, "layer {id} not found"),
            Self::LayerNotPaint(id) => write!(f, "layer {id} is not a paint layer"),
            Self::LayerNotGroup(id) => write!(f, "layer {id} is not a group"),
            Self::DuplicateLayerId(id) => write!(f, "duplicate layer id {id}"),
            Self::LayerIdExhausted => write!(f, "layer IDs exhausted"),
            Self::TooManyLayers => write!(f, "too many layers"),
            Self::GroupTooDeep => write!(f, "group nesting too deep"),
            Self::InvalidLayerMove => write!(f, "invalid layer move"),
            Self::NoActiveTransaction => write!(f, "no active edit transaction"),
            Self::TransactionAlreadyActive => write!(f, "edit transaction already active"),
            Self::NoTransactionToCommit => write!(f, "no transaction to commit"),
            Self::NoTransactionToRollback => write!(f, "no transaction to rollback"),
            Self::NothingToUndo => write!(f, "nothing to undo"),
            Self::NothingToRedo => write!(f, "nothing to redo"),
            Self::InvalidTileCoord(coord) => {
                write!(f, "tile ({}, {}) is outside the document", coord.tx, coord.ty)
            }
            Self::InvalidNextLayerId => write!(f, "next layer id must exceed all layer ids"),
            Self::StrokeError(reason) => write!(f, "invalid stroke: {reason}"),
        }
    }
}

impl std::error::Error for DocumentError {}

#[derive(Clone)]
struct Snapshot {
    width: u32,
    height: u32,
    next_layer_id: u64,
    roots: Vec<LayerId>,
    layers: BTreeMap<LayerId, Layer>,
    extensions: Vec<ExtensionBlock>,
}

/// A tiled paint document with a layer tree and undo/redo transactions.
pub struct Document {
    width: u32,
    height: u32,
    next_layer_id: u64,
    roots: Vec<LayerId>,
    layers: BTreeMap<LayerId, Layer>,
    extensions: Vec<ExtensionBlock>,
    undo_stack: Vec<Snapshot>,
    redo_stack: Vec<Snapshot>,
    active: Option<Snapshot>,
    history_limit: usize,
}

impl Document {
    /// Create an empty document of `width` x `height` pixels.
    pub fn new(width: u32, height: u32) -> Result<Self, DocumentError> {
        validate_dimensions(width, height)?;
        Ok(Self {
            width,
            height,
            next_layer_id: 1,
            roots: Vec::new(),
            layers: BTreeMap::new(),
            extensions: Vec::new(),
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            active: None,
            history_limit: DEFAULT_HISTORY_LIMIT,
        })
    }

    /// Assemble and fully validate a document from decoded parts. History is
    /// empty. Used by the persistence layer after bounded parsing.
    pub(crate) fn from_parts(
        width: u32,
        height: u32,
        next_layer_id: u64,
        roots: Vec<LayerId>,
        layers: BTreeMap<LayerId, Layer>,
        extensions: Vec<ExtensionBlock>,
    ) -> Result<Self, DocumentError> {
        validate_dimensions(width, height)?;
        validate_extensions(&extensions)?;
        if layers.len() > MAX_LAYERS {
            return Err(DocumentError::TooManyLayers);
        }
        if next_layer_id == 0 {
            return Err(DocumentError::InvalidNextLayerId);
        }
        let mut max_id = 0u64;
        for (&id, layer) in &layers {
            if id != layer.id {
                return Err(DocumentError::DuplicateLayerId(id));
            }
            let raw = id.get();
            if raw > max_id {
                max_id = raw;
            }
            validate_extensions(&layer.extensions)?;
            if layer.name.len() > MAX_NAME_BYTES {
                return Err(DocumentError::InvalidName);
            }
            if let LayerKind::Group(group) = &layer.kind {
                for &child in &group.children {
                    if !layers.contains_key(&child) {
                        return Err(DocumentError::LayerNotFound(child));
                    }
                }
            } else if let LayerKind::Paint(paint) = &layer.kind {
                validate_tile_grid(&paint.tiles, width, height)?;
            }
        }
        if next_layer_id <= max_id {
            return Err(DocumentError::InvalidNextLayerId);
        }
        let mut visited = HashSet::with_capacity(layers.len());
        for &root in &roots {
            visit_and_validate(&layers, root, 0, &mut visited)?;
        }
        if visited.len() != layers.len() {
            return Err(DocumentError::LayerNotFound(
                layers
                    .keys()
                    .find(|id| !visited.contains(id))
                    .copied()
                    .unwrap_or_else(|| LayerId::new(1).expect("one is non-zero")),
            ));
        }
        Ok(Self {
            width,
            height,
            next_layer_id,
            roots,
            layers,
            extensions,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            active: None,
            history_limit: DEFAULT_HISTORY_LIMIT,
        })
    }

    #[must_use]
    pub const fn width(&self) -> u32 {
        self.width
    }

    #[must_use]
    pub const fn height(&self) -> u32 {
        self.height
    }

    #[must_use]
    pub const fn next_layer_id(&self) -> u64 {
        self.next_layer_id
    }

    /// Root layer IDs in top-to-bottom order.
    #[must_use]
    pub fn root_layers(&self) -> &[LayerId] {
        &self.roots
    }

    #[must_use]
    pub fn layer_count(&self) -> usize {
        self.layers.len()
    }

    #[must_use]
    pub fn layer(&self, id: LayerId) -> Option<&Layer> {
        self.layers.get(&id)
    }

    /// Pre-order (top-to-bottom) list of all layer IDs.
    #[must_use]
    pub fn layers_top_down(&self) -> Vec<LayerId> {
        let mut out = Vec::with_capacity(self.layers.len());
        for &root in &self.roots {
            collect_preorder(&self.layers, root, &mut out);
        }
        out
    }

    #[must_use]
    pub fn extensions(&self) -> &[ExtensionBlock] {
        &self.extensions
    }

    /// Total allocated tile payloads across paint layers.
    #[must_use]
    pub fn tile_count(&self) -> usize {
        self.layers.values().map(Layer::tile_count).sum()
    }

    /// Allocated tile payload bytes (one 64 KiB tile per allocated tile).
    #[must_use]
    pub fn tile_bytes(&self) -> usize {
        self.layers.values().map(Layer::tile_bytes).sum()
    }

    /// Sorted tile coordinates of a paint layer.
    pub fn tile_coords(&self, id: LayerId) -> Result<Vec<TileCoord>, DocumentError> {
        let layer = self.layers.get(&id).ok_or(DocumentError::LayerNotFound(id))?;
        match &layer.kind {
            LayerKind::Paint(paint) => Ok(paint.tiles.sorted_coords()),
            LayerKind::Group(_) => Err(DocumentError::LayerNotPaint(id)),
        }
    }

    /// Read one document pixel from a paint layer.
    pub fn pixel(&self, id: LayerId, x: u32, y: u32) -> Option<Rgba8> {
        if x >= self.width || y >= self.height {
            return None;
        }
        let layer = self.layers.get(&id)?;
        match &layer.kind {
            LayerKind::Paint(paint) => Some(paint.tiles.pixel(x, y)),
            LayerKind::Group(_) => None,
        }
    }

    // ---- transactions ----

    #[must_use]
    pub fn is_in_transaction(&self) -> bool {
        self.active.is_some()
    }

    #[must_use]
    pub fn can_undo(&self) -> bool {
        !self.undo_stack.is_empty()
    }

    #[must_use]
    pub fn can_redo(&self) -> bool {
        !self.redo_stack.is_empty()
    }

    #[must_use]
    pub fn undo_depth(&self) -> usize {
        self.undo_stack.len()
    }

    /// Maximum retained undo transactions (minimum 1).
    pub fn set_history_limit(&mut self, limit: usize) {
        self.history_limit = limit.max(1);
        if self.undo_stack.len() > self.history_limit {
            let excess = self.undo_stack.len() - self.history_limit;
            self.undo_stack.drain(0..excess);
        }
    }

    pub fn begin_transaction(&mut self) -> Result<(), DocumentError> {
        if self.active.is_some() {
            return Err(DocumentError::TransactionAlreadyActive);
        }
        self.active = Some(self.snapshot());
        Ok(())
    }

    pub fn commit_transaction(&mut self) -> Result<(), DocumentError> {
        let before = self
            .active
            .take()
            .ok_or(DocumentError::NoTransactionToCommit)?;
        self.undo_stack.push(before);
        if self.undo_stack.len() > self.history_limit {
            let excess = self.undo_stack.len() - self.history_limit;
            self.undo_stack.drain(0..excess);
        }
        self.redo_stack.clear();
        Ok(())
    }

    pub fn rollback_transaction(&mut self) -> Result<(), DocumentError> {
        let before = self
            .active
            .take()
            .ok_or(DocumentError::NoTransactionToRollback)?;
        self.restore(before);
        Ok(())
    }

    /// Run `f` in one transaction. Commits on `Ok`, rolls back on `Err`.
    pub fn edit<R>(
        &mut self,
        f: impl FnOnce(&mut Self) -> Result<R, DocumentError>,
    ) -> Result<R, DocumentError> {
        self.begin_transaction()?;
        match f(self) {
            Ok(value) => {
                self.commit_transaction()?;
                Ok(value)
            }
            Err(error) => {
                let _ = self.rollback_transaction();
                Err(error)
            }
        }
    }

    pub fn undo(&mut self) -> Result<(), DocumentError> {
        if self.active.is_some() {
            return Err(DocumentError::TransactionAlreadyActive);
        }
        let previous = self.undo_stack.pop().ok_or(DocumentError::NothingToUndo)?;
        let current = self.snapshot();
        self.redo_stack.push(current);
        self.restore(previous);
        Ok(())
    }

    pub fn redo(&mut self) -> Result<(), DocumentError> {
        if self.active.is_some() {
            return Err(DocumentError::TransactionAlreadyActive);
        }
        let next = self.redo_stack.pop().ok_or(DocumentError::NothingToRedo)?;
        let current = self.snapshot();
        self.undo_stack.push(current);
        if self.undo_stack.len() > self.history_limit {
            let excess = self.undo_stack.len() - self.history_limit;
            self.undo_stack.drain(0..excess);
        }
        self.restore(next);
        Ok(())
    }

    // ---- layer mutations (require active transaction) ----

    /// Create a paint layer inserted as the topmost child of `parent`
    /// (`None` = document root). Returns its stable ID.
    pub fn create_paint_layer(
        &mut self,
        name: impl Into<String>,
        parent: Option<LayerId>,
    ) -> Result<LayerId, DocumentError> {
        self.create_layer(name.into(), parent, None)
    }

    /// Create a group inserted as the topmost child of `parent`.
    pub fn create_group(
        &mut self,
        name: impl Into<String>,
        parent: Option<LayerId>,
    ) -> Result<LayerId, DocumentError> {
        self.create_layer(name.into(), parent, Some(Vec::new()))
    }

    fn create_layer(
        &mut self,
        name: String,
        parent: Option<LayerId>,
        group_children: Option<Vec<LayerId>>,
    ) -> Result<LayerId, DocumentError> {
        self.ensure_active()?;
        if name.len() > MAX_NAME_BYTES {
            return Err(DocumentError::InvalidName);
        }
        if self.layers.len() >= MAX_LAYERS {
            return Err(DocumentError::TooManyLayers);
        }
        let new_depth = match parent {
            Some(parent_id) => {
                let parent_layer = self
                    .layers
                    .get(&parent_id)
                    .ok_or(DocumentError::LayerNotFound(parent_id))?;
                if !parent_layer.is_group() {
                    return Err(DocumentError::LayerNotGroup(parent_id));
                }
                self.layer_depth(parent_id)
                    .ok_or(DocumentError::LayerNotFound(parent_id))?
                    + 1
            }
            None => 0,
        };
        if new_depth > MAX_GROUP_DEPTH {
            return Err(DocumentError::GroupTooDeep);
        }
        let raw = self.next_layer_id;
        if raw == 0 {
            return Err(DocumentError::LayerIdExhausted);
        }
        let id = LayerId::new(raw).ok_or(DocumentError::LayerIdExhausted)?;
        self.next_layer_id = raw.checked_add(1).unwrap_or(0);
        let kind = match group_children {
            Some(children) => LayerKind::Group(GroupLayer { children }),
            None => LayerKind::Paint(PaintLayer {
                tiles: TileGrid::new(),
            }),
        };
        let layer = Layer {
            id,
            name,
            visible: true,
            opacity: 255,
            blend_mode: BlendMode::Normal,
            alpha_lock: false,
            clipping: false,
            extensions: Vec::new(),
            kind,
        };
        match parent {
            Some(parent_id) => match &mut self.layers.get_mut(&parent_id).expect("checked").kind {
                LayerKind::Group(group) => group.children.insert(0, id),
                LayerKind::Paint(_) => return Err(DocumentError::LayerNotGroup(parent_id)),
            },
            None => self.roots.insert(0, id),
        }
        self.layers.insert(id, layer);
        Ok(id)
    }

    pub fn rename_layer(&mut self, id: LayerId, name: impl Into<String>) -> Result<(), DocumentError> {
        self.ensure_active()?;
        let name = name.into();
        if name.len() > MAX_NAME_BYTES {
            return Err(DocumentError::InvalidName);
        }
        let layer = self.layers.get_mut(&id).ok_or(DocumentError::LayerNotFound(id))?;
        layer.name = name;
        Ok(())
    }

    pub fn set_layer_visible(&mut self, id: LayerId, visible: bool) -> Result<(), DocumentError> {
        self.ensure_active()?;
        let layer = self.layers.get_mut(&id).ok_or(DocumentError::LayerNotFound(id))?;
        layer.visible = visible;
        Ok(())
    }

    /// Set opacity in `0..=255` (`0` transparent, `255` opaque).
    pub fn set_layer_opacity(&mut self, id: LayerId, opacity: u8) -> Result<(), DocumentError> {
        self.ensure_active()?;
        let layer = self.layers.get_mut(&id).ok_or(DocumentError::LayerNotFound(id))?;
        layer.opacity = opacity;
        Ok(())
    }

    pub fn set_layer_blend_mode(
        &mut self,
        id: LayerId,
        mode: BlendMode,
    ) -> Result<(), DocumentError> {
        self.ensure_active()?;
        let layer = self.layers.get_mut(&id).ok_or(DocumentError::LayerNotFound(id))?;
        layer.blend_mode = mode;
        Ok(())
    }

    pub fn set_layer_alpha_lock(&mut self, id: LayerId, locked: bool) -> Result<(), DocumentError> {
        self.ensure_active()?;
        let layer = self.layers.get_mut(&id).ok_or(DocumentError::LayerNotFound(id))?;
        layer.alpha_lock = locked;
        Ok(())
    }

    pub fn set_layer_clipping(&mut self, id: LayerId, clipping: bool) -> Result<(), DocumentError> {
        self.ensure_active()?;
        let layer = self.layers.get_mut(&id).ok_or(DocumentError::LayerNotFound(id))?;
        layer.clipping = clipping;
        Ok(())
    }

    /// Current editable document effects parsed from the native extension.
    #[must_use]
    pub fn image_effects(&self) -> ImageEffects {
        for block in &self.extensions {
            if block.tag == EXT_IMAGE_EFFECTS {
                if let Some(effects) = ImageEffects::decode(&block.data) {
                    return effects;
                }
            }
        }
        ImageEffects::default()
    }

    /// Replaces the editable effects extension inside an active transaction.
    pub fn set_image_effects(&mut self, effects: ImageEffects) -> Result<(), DocumentError> {
        self.ensure_active()?;
        let effects = effects.clamped();
        let mut extensions: Vec<ExtensionBlock> = self
            .extensions
            .iter()
            .filter(|block| block.tag != EXT_IMAGE_EFFECTS)
            .cloned()
            .collect();
        if !effects.is_default() {
            extensions.push(ExtensionBlock {
                tag: EXT_IMAGE_EFFECTS,
                data: effects.encode(),
            });
        }
        validate_extensions(&extensions)?;
        self.extensions = extensions;
        Ok(())
    }

    /// Replace a layer's extension blocks. Critical tags are rejected because
    /// this version does not implement their semantics.
    pub fn set_layer_extensions(
        &mut self,
        id: LayerId,
        extensions: Vec<ExtensionBlock>,
    ) -> Result<(), DocumentError> {
        self.ensure_active()?;
        validate_extensions(&extensions)?;
        let layer = self.layers.get_mut(&id).ok_or(DocumentError::LayerNotFound(id))?;
        layer.extensions = extensions;
        Ok(())
    }

    /// Replace document-level extension blocks.
    pub fn set_document_extensions(
        &mut self,
        extensions: Vec<ExtensionBlock>,
    ) -> Result<(), DocumentError> {
        self.ensure_active()?;
        validate_extensions(&extensions)?;
        self.extensions = extensions;
        Ok(())
    }

    /// Move layer `id` to `new_parent` (`None` = root) at `index` in the
    /// target's top-to-bottom child list. Rejects cycles and depth overruns.
    pub fn move_layer(
        &mut self,
        id: LayerId,
        new_parent: Option<LayerId>,
        index: usize,
    ) -> Result<(), DocumentError> {
        self.ensure_active()?;
        if !self.layers.contains_key(&id) {
            return Err(DocumentError::LayerNotFound(id));
        }
        if let Some(parent_id) = new_parent {
            if parent_id == id {
                return Err(DocumentError::InvalidLayerMove);
            }
            let parent = self
                .layers
                .get(&parent_id)
                .ok_or(DocumentError::LayerNotFound(parent_id))?;
            if !parent.is_group() {
                return Err(DocumentError::LayerNotGroup(parent_id));
            }
            if self.is_descendant(parent_id, id) {
                return Err(DocumentError::InvalidLayerMove);
            }
        }
        let new_depth = match new_parent {
            Some(parent_id) => {
                self.layer_depth(parent_id)
                    .ok_or(DocumentError::LayerNotFound(parent_id))?
                    + 1
            }
            None => 0,
        };
        let height = self.subtree_height(id);
        if new_depth.saturating_add(height) > MAX_GROUP_DEPTH {
            return Err(DocumentError::GroupTooDeep);
        }
        let old_parent = self.find_parent(id);
        let same_parent = old_parent == new_parent;
        let target_len_after = match new_parent {
            Some(parent_id) => match &self.layers[&parent_id].kind {
                LayerKind::Group(group) => group.children.len() - usize::from(same_parent),
                LayerKind::Paint(_) => unreachable!("validated as group"),
            },
            None => self.roots.len() - usize::from(same_parent),
        };
        if index > target_len_after {
            return Err(DocumentError::InvalidLayerMove);
        }
        self.detach_child(id);
        match new_parent {
            Some(parent_id) => match &mut self.layers.get_mut(&parent_id).expect("checked").kind {
                LayerKind::Group(group) => group.children.insert(index, id),
                LayerKind::Paint(_) => unreachable!("validated as group"),
            },
            None => self.roots.insert(index, id),
        }
        Ok(())
    }

    /// Remove a layer and, for a group, all of its descendants. Returns every
    /// removed layer ID in top-to-bottom order.
    pub fn remove_layer(&mut self, id: LayerId) -> Result<Vec<LayerId>, DocumentError> {
        self.ensure_active()?;
        if !self.layers.contains_key(&id) {
            return Err(DocumentError::LayerNotFound(id));
        }
        self.detach_child(id);
        let mut removed = Vec::new();
        let mut stack = vec![id];
        while let Some(current) = stack.pop() {
            let Some(layer) = self.layers.remove(&current) else {
                continue;
            };
            removed.push(current);
            if let LayerKind::Group(group) = layer.kind {
                for child in group.children.into_iter().rev() {
                    stack.push(child);
                }
            }
        }
        Ok(removed)
    }

    /// Duplicates layer `id` (and, for a group, its whole subtree) directly
    /// above the original with fresh layer IDs. Tile payloads are shared
    /// copy-on-write.
    pub fn duplicate_layer(&mut self, id: LayerId) -> Result<LayerId, DocumentError> {
        self.ensure_active()?;
        let Some((parent, index)) = self.parent_and_index(id) else {
            return Err(DocumentError::LayerNotFound(id));
        };
        self.clone_subtree_at(id, parent, index)
    }

    /// Composites paint layer `id` onto the paint layer directly below it and
    /// removes `id`. Returns the surviving lower layer.
    pub fn merge_layer_down(&mut self, id: LayerId) -> Result<LayerId, DocumentError> {
        self.ensure_active()?;
        let Some(layer) = self.layers.get(&id) else {
            return Err(DocumentError::LayerNotFound(id));
        };
        if !layer.is_paint() {
            return Err(DocumentError::LayerNotPaint(id));
        }
        let opacity = layer.opacity();
        let blend = layer.blend_mode();
        let Some((parent, index)) = self.parent_and_index(id) else {
            return Err(DocumentError::LayerNotFound(id));
        };
        let siblings: Vec<LayerId> = match parent {
            Some(parent_id) => match &self.layers[&parent_id].kind {
                LayerKind::Group(group) => group.children.clone(),
                LayerKind::Paint(_) => return Err(DocumentError::LayerNotGroup(parent_id)),
            },
            None => self.roots.clone(),
        };
        let Some(&below_id) = siblings.get(index + 1) else {
            return Err(DocumentError::LayerNotFound(id));
        };
        if !self
            .layers
            .get(&below_id)
            .is_some_and(|below| below.is_paint())
        {
            return Err(DocumentError::LayerNotPaint(below_id));
        }
        let source_tiles = match &self.layers[&id].kind {
            LayerKind::Paint(paint) => paint.tiles.clone(),
            LayerKind::Group(_) => unreachable!("checked as paint"),
        };
        if opacity > 0 {
            let below_layer = self.layers.get_mut(&below_id).expect("checked");
            if let LayerKind::Paint(paint) = &mut below_layer.kind {
                for coord in source_tiles.sorted_coords() {
                    let Some(source) = source_tiles.tile(coord) else {
                        continue;
                    };
                    let base_x = u32::from(coord.tx) * TILE_SIZE;
                    let base_y = u32::from(coord.ty) * TILE_SIZE;
                    for ty in 0..TILE_SIZE {
                        for tx in 0..TILE_SIZE {
                            let src = source.get(tx, ty);
                            if src.a == 0 {
                                continue;
                            }
                            let scaled_alpha = scale_u8(src.a, opacity);
                            if scaled_alpha == 0 {
                                continue;
                            }
                            let dst = paint.tiles.pixel(base_x + tx, base_y + ty);
                            let out = if blend == BlendMode::Normal {
                                Rgba8::new(src.r, src.g, src.b, scaled_alpha).over(dst)
                            } else {
                                blend_pixel(dst, src, scaled_alpha, blend)
                            };
                            paint.tiles.tile_mut_or_insert(coord).set(tx, ty, out);
                        }
                    }
                }
            }
        }
        self.remove_layer(id)?;
        Ok(below_id)
    }

    /// Wraps layer `id` in a new group placed where `id` was. Returns the new
    /// group's ID.
    pub fn group_layer(&mut self, id: LayerId) -> Result<LayerId, DocumentError> {
        self.ensure_active()?;
        if !self.layers.contains_key(&id) {
            return Err(DocumentError::LayerNotFound(id));
        }
        let Some((parent, index)) = self.parent_and_index(id) else {
            return Err(DocumentError::LayerNotFound(id));
        };
        let parent_depth = match parent {
            Some(parent_id) => self
                .layer_depth(parent_id)
                .ok_or(DocumentError::LayerNotFound(parent_id))?
                + 1,
            None => 0,
        };
        let height = self.subtree_height(id);
        if parent_depth + 1 + height > MAX_GROUP_DEPTH {
            return Err(DocumentError::GroupTooDeep);
        }
        if self.layers.len() >= MAX_LAYERS {
            return Err(DocumentError::TooManyLayers);
        }
        let raw = self.next_layer_id;
        if raw == 0 {
            return Err(DocumentError::LayerIdExhausted);
        }
        let group_id = LayerId::new(raw).ok_or(DocumentError::LayerIdExhausted)?;
        self.next_layer_id = raw.checked_add(1).unwrap_or(0);
        let name = next_group_name(&self.layers);
        self.detach_child(id);
        let group = Layer {
            id: group_id,
            name,
            visible: true,
            opacity: 255,
            blend_mode: BlendMode::Normal,
            alpha_lock: false,
            clipping: false,
            extensions: Vec::new(),
            kind: LayerKind::Group(GroupLayer {
                children: vec![id],
            }),
        };
        self.layers.insert(group_id, group);
        self.insert_child(parent, index, group_id);
        Ok(group_id)
    }

    /// Moves `source` next to `target` inside `target`'s parent list: above
    /// the target when `after` is false, below it when true. Rejects cycles
    /// and depth overruns.
    pub fn move_layer_relative(
        &mut self,
        source: LayerId,
        target: LayerId,
        after: bool,
    ) -> Result<bool, DocumentError> {
        self.ensure_active()?;
        if source == target {
            return Ok(false);
        }
        if !self.layers.contains_key(&source) {
            return Err(DocumentError::LayerNotFound(source));
        }
        let Some((parent, _)) = self.parent_and_index(target) else {
            return Err(DocumentError::LayerNotFound(target));
        };
        let mut siblings: Vec<LayerId> = match parent {
            Some(parent_id) => match &self.layers[&parent_id].kind {
                LayerKind::Group(group) => group.children.clone(),
                LayerKind::Paint(_) => return Err(DocumentError::LayerNotGroup(parent_id)),
            },
            None => self.roots.clone(),
        };
        siblings.retain(|&id| id != source);
        let Some(position) = siblings.iter().position(|&id| id == target) else {
            return Err(DocumentError::LayerNotFound(target));
        };
        let index = position + usize::from(after);
        self.move_layer(source, parent, index)?;
        Ok(true)
    }

    /// Moves `source` to the top of `group`'s children. Rejects cycles and
    /// non-group targets.
    pub fn move_layer_into_group(
        &mut self,
        source: LayerId,
        group: LayerId,
    ) -> Result<bool, DocumentError> {
        self.ensure_active()?;
        if source == group {
            return Ok(false);
        }
        if !self.layers.get(&group).is_some_and(|layer| layer.is_group()) {
            return Err(DocumentError::LayerNotGroup(group));
        }
        if self.parent_and_index(source).map(|(parent, index)| (parent, index)) == Some((Some(group), 0))
        {
            return Ok(false);
        }
        self.move_layer(source, Some(group), 0)?;
        Ok(true)
    }

    fn parent_and_index(&self, id: LayerId) -> Option<(Option<LayerId>, usize)> {
        if let Some(index) = self.roots.iter().position(|&x| x == id) {
            return Some((None, index));
        }
        for (&candidate_id, layer) in &self.layers {
            if let LayerKind::Group(group) = &layer.kind {
                if let Some(index) = group.children.iter().position(|&x| x == id) {
                    return Some((Some(candidate_id), index));
                }
            }
        }
        None
    }

    fn insert_child(&mut self, parent: Option<LayerId>, index: usize, id: LayerId) {
        match parent {
            Some(parent_id) => {
                if let Some(layer) = self.layers.get_mut(&parent_id) {
                    if let LayerKind::Group(group) = &mut layer.kind {
                        let index = index.min(group.children.len());
                        group.children.insert(index, id);
                    }
                }
            }
            None => {
                let index = index.min(self.roots.len());
                self.roots.insert(index, id);
            }
        }
    }

    fn clone_subtree_at(
        &mut self,
        source: LayerId,
        parent: Option<LayerId>,
        index: usize,
    ) -> Result<LayerId, DocumentError> {
        let Some(original) = self.layers.get(&source).cloned() else {
            return Err(DocumentError::LayerNotFound(source));
        };
        if self.layers.len() >= MAX_LAYERS {
            return Err(DocumentError::TooManyLayers);
        }
        let raw = self.next_layer_id;
        if raw == 0 {
            return Err(DocumentError::LayerIdExhausted);
        }
        let id = LayerId::new(raw).ok_or(DocumentError::LayerIdExhausted)?;
        self.next_layer_id = raw.checked_add(1).unwrap_or(0);
        let name = copy_layer_name(&original.name);
        let children = original.children().map(|children| children.to_vec());
        let kind = match &original.kind {
            LayerKind::Paint(paint) => LayerKind::Paint(PaintLayer {
                tiles: paint.tiles.clone(),
            }),
            LayerKind::Group(_) => LayerKind::Group(GroupLayer {
                children: Vec::new(),
            }),
        };
        let layer = Layer {
            id,
            name,
            visible: original.visible,
            opacity: original.opacity,
            blend_mode: original.blend_mode,
            alpha_lock: original.alpha_lock,
            clipping: original.clipping,
            extensions: original.extensions.clone(),
            kind,
        };
        self.layers.insert(id, layer);
        self.insert_child(parent, index, id);
        if let Some(children) = children {
            for (child_index, child) in children.into_iter().enumerate() {
                self.clone_subtree_at(child, Some(id), child_index)?;
            }
        }
        Ok(id)
    }

    // ---- crate-internal helpers ----

    pub(crate) fn ensure_active(&self) -> Result<(), DocumentError> {
        if self.active.is_some() {
            Ok(())
        } else {
            Err(DocumentError::NoActiveTransaction)
        }
    }

    pub(crate) fn paint_tiles_mut(
        &mut self,
        id: LayerId,
    ) -> Result<&mut TileGrid, DocumentError> {
        self.ensure_active()?;
        let layer = self.layers.get_mut(&id).ok_or(DocumentError::LayerNotFound(id))?;
        match &mut layer.kind {
            LayerKind::Paint(paint) => Ok(&mut paint.tiles),
            LayerKind::Group(_) => Err(DocumentError::LayerNotPaint(id)),
        }
    }

    pub(crate) fn paint_tiles(&self, id: LayerId) -> Result<&TileGrid, DocumentError> {
        let layer = self.layers.get(&id).ok_or(DocumentError::LayerNotFound(id))?;
        match &layer.kind {
            LayerKind::Paint(paint) => Ok(&paint.tiles),
            LayerKind::Group(_) => Err(DocumentError::LayerNotPaint(id)),
        }
    }

    pub(crate) fn replace_paint_tiles(
        &mut self,
        id: LayerId,
        grid: TileGrid,
    ) -> Result<(), DocumentError> {
        self.ensure_active()?;
        validate_tile_grid(&grid, self.width, self.height)?;
        let layer = self.layers.get_mut(&id).ok_or(DocumentError::LayerNotFound(id))?;
        match &mut layer.kind {
            LayerKind::Paint(paint) => {
                paint.tiles = grid;
                Ok(())
            }
            LayerKind::Group(_) => Err(DocumentError::LayerNotPaint(id)),
        }
    }

    /// Crops every paint layer to `(x, y, width, height)` in one transaction.
    pub fn crop(&mut self, x: u32, y: u32, width: u32, height: u32) -> Result<(), DocumentError> {
        self.ensure_active()?;
        validate_dimensions(width, height)?;
        let right = x.checked_add(width).ok_or(DocumentError::InvalidDimensions)?;
        let bottom = y.checked_add(height).ok_or(DocumentError::InvalidDimensions)?;
        if right > self.width || bottom > self.height {
            return Err(DocumentError::InvalidDimensions);
        }
        let ids: Vec<LayerId> = self
            .layers
            .iter()
            .filter_map(|(&id, layer)| layer.is_paint().then_some(id))
            .collect();
        let mut replacement = Vec::with_capacity(ids.len());
        for id in ids {
            let old = self.paint_tiles(id)?.clone();
            let mut grid = TileGrid::new();
            for ny in 0..height {
                for nx in 0..width {
                    let pixel = old.pixel(nx + x, ny + y);
                    if pixel.a != 0 {
                        grid.tile_mut_or_insert(TileCoord::from_pixel(nx, ny))
                            .set(nx % TILE_SIZE, ny % TILE_SIZE, pixel);
                    }
                }
            }
            replacement.push((id, grid));
        }
        self.width = width;
        self.height = height;
        for (id, grid) in replacement {
            if let LayerKind::Paint(paint) = &mut self.layers.get_mut(&id).expect("checked").kind {
                paint.tiles = grid;
            }
        }
        Ok(())
    }

    /// Resizes every paint layer to `width` x `height` using bilinear scaling.
    pub fn resize(&mut self, width: u32, height: u32) -> Result<(), DocumentError> {
        self.ensure_active()?;
        validate_dimensions(width, height)?;
        let old_width = self.width;
        let old_height = self.height;
        let ids: Vec<LayerId> = self
            .layers
            .iter()
            .filter_map(|(&id, layer)| layer.is_paint().then_some(id))
            .collect();
        let mut replacement = Vec::with_capacity(ids.len());
        for id in ids {
            let old = self.paint_tiles(id)?.clone();
            let grid = resize_grid(&old, old_width, old_height, width, height);
            replacement.push((id, grid));
        }
        self.width = width;
        self.height = height;
        for (id, grid) in replacement {
            if let LayerKind::Paint(paint) = &mut self.layers.get_mut(&id).expect("checked").kind {
                paint.tiles = grid;
            }
        }
        Ok(())
    }

    /// Rebuilds a paint layer's pixels from `baseline` under a similarity
    /// transform around the document center (`dx, dy` translation in pixels).
    pub(crate) fn replace_transformed_tiles(
        &mut self,
        id: LayerId,
        baseline: &TileGrid,
        dx: f32,
        dy: f32,
        scale: f32,
        angle_degrees: f32,
    ) -> Result<(), DocumentError> {
        self.ensure_active()?;
        let grid = transform_grid(
            baseline,
            self.width,
            self.height,
            dx,
            dy,
            scale,
            angle_degrees,
        );
        self.replace_paint_tiles(id, grid)
    }

    fn snapshot(&self) -> Snapshot {
        Snapshot {
            width: self.width,
            height: self.height,
            next_layer_id: self.next_layer_id,
            roots: self.roots.clone(),
            layers: self.layers.clone(),
            extensions: self.extensions.clone(),
        }
    }

    fn restore(&mut self, snapshot: Snapshot) {
        self.width = snapshot.width;
        self.height = snapshot.height;
        self.next_layer_id = snapshot.next_layer_id;
        self.roots = snapshot.roots;
        self.layers = snapshot.layers;
        self.extensions = snapshot.extensions;
    }

    fn find_parent(&self, id: LayerId) -> Option<LayerId> {
        for &root in &self.roots {
            if root == id {
                return None;
            }
        }
        for (&candidate_id, layer) in &self.layers {
            if let LayerKind::Group(group) = &layer.kind {
                if group.children.contains(&id) {
                    return Some(candidate_id);
                }
            }
        }
        None
    }

    fn detach_child(&mut self, id: LayerId) {
        if let Some(position) = self.roots.iter().position(|&x| x == id) {
            self.roots.remove(position);
            return;
        }
        for layer in self.layers.values_mut() {
            if let LayerKind::Group(group) = &mut layer.kind {
                if let Some(position) = group.children.iter().position(|&x| x == id) {
                    group.children.remove(position);
                    return;
                }
            }
        }
    }

    fn layer_depth(&self, id: LayerId) -> Option<u32> {
        fn walk(
            layers: &BTreeMap<LayerId, Layer>,
            current: LayerId,
            depth: u32,
            target: LayerId,
        ) -> Option<u32> {
            if current == target {
                return Some(depth);
            }
            let layer = layers.get(&current)?;
            if let LayerKind::Group(group) = &layer.kind {
                for &child in &group.children {
                    if let Some(found) = walk(layers, child, depth + 1, target) {
                        return Some(found);
                    }
                }
            }
            None
        }
        for &root in &self.roots {
            if let Some(found) = walk(&self.layers, root, 0, id) {
                return Some(found);
            }
        }
        None
    }

    fn subtree_height(&self, id: LayerId) -> u32 {
        fn walk(layers: &BTreeMap<LayerId, Layer>, id: LayerId) -> u32 {
            let Some(layer) = layers.get(&id) else {
                return 0;
            };
            match &layer.kind {
                LayerKind::Paint(_) => 0,
                LayerKind::Group(group) => {
                    1 + group
                        .children
                        .iter()
                        .map(|&child| walk(layers, child))
                        .max()
                        .unwrap_or(0)
                }
            }
        }
        walk(&self.layers, id)
    }

    fn is_descendant(&self, candidate: LayerId, ancestor: LayerId) -> bool {
        fn walk(layers: &BTreeMap<LayerId, Layer>, current: LayerId, target: LayerId) -> bool {
            if current == target {
                return true;
            }
            let Some(layer) = layers.get(&current) else {
                return false;
            };
            match &layer.kind {
                LayerKind::Paint(_) => false,
                LayerKind::Group(group) => group
                    .children
                    .iter()
                    .any(|&child| walk(layers, child, target)),
            }
        }
        walk(&self.layers, ancestor, candidate)
    }
}

fn sample_grid_bilinear(grid: &TileGrid, width: u32, height: u32, fx: f32, fy: f32) -> Rgba8 {
    if fx < 0.0 || fy < 0.0 || fx > (width as f32) || fy > (height as f32) {
        return Rgba8::TRANSPARENT;
    }
    let cx = fx - 0.5;
    let cy = fy - 0.5;
    let x0 = cx.floor() as i32;
    let y0 = cy.floor() as i32;
    let tx = cx - cx.floor();
    let ty = cy - cy.floor();
    let mut out = [0.0f32; 4];
    for (oy, wy) in [(0, 1.0 - ty), (1, ty)] {
        let sy = y0 + oy;
        if sy < 0 || sy >= height as i32 {
            continue;
        }
        for (ox, wx) in [(0, 1.0 - tx), (1, tx)] {
            let sx = x0 + ox;
            if sx < 0 || sx >= width as i32 {
                continue;
            }
            let weight = wx * wy;
            if weight <= 0.0 {
                continue;
            }
            let p = grid.pixel(sx as u32, sy as u32);
            let a = f32::from(p.a) / 255.0;
            out[0] += f32::from(p.r) * a * weight;
            out[1] += f32::from(p.g) * a * weight;
            out[2] += f32::from(p.b) * a * weight;
            out[3] += a * weight;
        }
    }
    if out[3] <= 1.0e-6 {
        Rgba8::TRANSPARENT
    } else {
        let inv = 1.0 / out[3];
        Rgba8::new(
            (out[0] * inv).round().clamp(0.0, 255.0) as u8,
            (out[1] * inv).round().clamp(0.0, 255.0) as u8,
            (out[2] * inv).round().clamp(0.0, 255.0) as u8,
            (out[3] * 255.0).round().clamp(0.0, 255.0) as u8,
        )
    }
}

fn resize_grid(
    old: &TileGrid,
    old_width: u32,
    old_height: u32,
    width: u32,
    height: u32,
) -> TileGrid {
    let mut grid = TileGrid::new();
    let sx = old_width as f32 / width as f32;
    let sy = old_height as f32 / height as f32;
    for y in 0..height {
        for x in 0..width {
            let src_x = (x as f32 + 0.5) * sx;
            let src_y = (y as f32 + 0.5) * sy;
            let pixel = sample_grid_bilinear(old, old_width, old_height, src_x, src_y);
            if pixel.a != 0 {
                grid.tile_mut_or_insert(TileCoord::from_pixel(x, y))
                    .set(x % TILE_SIZE, y % TILE_SIZE, pixel);
            }
        }
    }
    grid
}

pub(crate) fn transform_grid(
    baseline: &TileGrid,
    width: u32,
    height: u32,
    dx: f32,
    dy: f32,
    scale: f32,
    angle_degrees: f32,
) -> TileGrid {
    let mut grid = TileGrid::new();
    let scale = scale.clamp(0.01, 64.0);
    let radians = f32::to_radians(angle_degrees);
    let (sin_a, cos_a) = radians.sin_cos();
    let center_x = width as f32 / 2.0;
    let center_y = height as f32 / 2.0;
    let inv_scale = 1.0 / scale;
    for y in 0..height {
        for x in 0..width {
            let mx = x as f32 + 0.5 - center_x - dx;
            let my = y as f32 + 0.5 - center_y - dy;
            let rx = (mx * cos_a + my * sin_a) * inv_scale + center_x;
            let ry = (-mx * sin_a + my * cos_a) * inv_scale + center_y;
            if rx < 0.0 || ry < 0.0 || rx > width as f32 || ry > height as f32 {
                continue;
            }
            let pixel = sample_grid_bilinear(baseline, width, height, rx, ry);
            if pixel.a != 0 {
                grid.tile_mut_or_insert(TileCoord::from_pixel(x, y))
                    .set(x % TILE_SIZE, y % TILE_SIZE, pixel);
            }
        }
    }
    grid
}

fn copy_layer_name(name: &str) -> String {
    let suffix = " copy";
    let budget = MAX_NAME_BYTES.saturating_sub(suffix.len());
    let mut base = name;
    if base.len() > budget {
        let mut cut = budget;
        while cut > 0 && !base.is_char_boundary(cut) {
            cut -= 1;
        }
        base = &base[..cut];
    }
    format!("{base}{suffix}")
}

fn next_group_name(layers: &BTreeMap<LayerId, Layer>) -> String {
    let mut n = 1usize;
    loop {
        let candidate = format!("Group {n}");
        let taken = layers.values().any(|layer| layer.name == candidate);
        if !taken {
            return candidate;
        }
        n += 1;
    }
}

fn validate_dimensions(width: u32, height: u32) -> Result<(), DocumentError> {
    if width == 0
        || height == 0
        || width > MAX_DIMENSION
        || height > MAX_DIMENSION
        || u64::from(width) * u64::from(height) > MAX_PIXELS
    {
        return Err(DocumentError::InvalidDimensions);
    }
    Ok(())
}

fn validate_extensions(extensions: &[ExtensionBlock]) -> Result<(), DocumentError> {
    if extensions.len() > MAX_EXTENSIONS {
        return Err(DocumentError::InvalidExtensions);
    }
    for block in extensions {
        if block.data.len() > MAX_EXTENSION_BYTES {
            return Err(DocumentError::InvalidExtensions);
        }
        if block.tag & EXTENSION_CRITICAL != 0 {
            return Err(DocumentError::UnsupportedExtension(block.tag));
        }
    }
    Ok(())
}

fn validate_tile_grid(
    grid: &TileGrid,
    width: u32,
    height: u32,
) -> Result<(), DocumentError> {
    let max_tx = width.div_ceil(TILE_SIZE);
    let max_ty = height.div_ceil(TILE_SIZE);
    let max_tiles = usize::try_from(u64::from(max_tx) * u64::from(max_ty)).unwrap_or(usize::MAX);
    if grid.len() > max_tiles {
        return Err(DocumentError::InvalidTileCoord(TileCoord::new(
            u16::MAX,
            u16::MAX,
        )));
    }
    for coord in grid.sorted_coords() {
        if u32::from(coord.tx) >= max_tx || u32::from(coord.ty) >= max_ty {
            return Err(DocumentError::InvalidTileCoord(coord));
        }
    }
    Ok(())
}

fn visit_and_validate(
    layers: &BTreeMap<LayerId, Layer>,
    id: LayerId,
    depth: u32,
    visited: &mut HashSet<LayerId>,
) -> Result<(), DocumentError> {
    if depth > MAX_GROUP_DEPTH {
        return Err(DocumentError::GroupTooDeep);
    }
    if !visited.insert(id) {
        return Err(DocumentError::DuplicateLayerId(id));
    }
    let layer = layers.get(&id).ok_or(DocumentError::LayerNotFound(id))?;
    if layer.id != id {
        return Err(DocumentError::DuplicateLayerId(id));
    }
    if let LayerKind::Group(group) = &layer.kind {
        for &child in &group.children {
            visit_and_validate(layers, child, depth + 1, visited)?;
        }
    }
    Ok(())
}

fn collect_preorder(
    layers: &BTreeMap<LayerId, Layer>,
    id: LayerId,
    out: &mut Vec<LayerId>,
) {
    out.push(id);
    if let Some(LayerKind::Group(group)) = layers.get(&id).map(|layer| &layer.kind) {
        for &child in &group.children {
            collect_preorder(layers, child, out);
        }
    }
}
