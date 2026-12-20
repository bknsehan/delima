//! `delima-paint`: tiled raster drawing canvas with Tupai GTK4 chrome.
//!
//! The verified document/stroke/persistence core lives in the root modules
//! (`document`, `stroke`, `format`, `storage`, `draft`, …). The GTK-free
//! application state is in [`model`], the coordinate transform in [`view`],
//! dirty-tile compositing in [`renderer`], and PNG import/export in [`png`].

#![forbid(unsafe_code)]

pub mod document;
pub mod draft;
pub mod effects;
pub mod format;
pub mod model;
pub mod pixel;
pub mod png;
pub mod render;
pub mod renderer;
pub mod selection;
pub mod storage;
pub mod stroke;
pub mod tile;
pub mod view;

pub use document::{
    BlendMode, Document, DocumentError, ExtensionBlock, GroupLayer, Layer, LayerId, LayerKind,
    PaintLayer, EXTENSION_CRITICAL, EXT_LAYER_COMPOSITE, MAX_DIMENSION, MAX_EXTENSION_BYTES,
    MAX_EXTENSIONS, MAX_GROUP_DEPTH, MAX_LAYERS, MAX_NAME_BYTES, MAX_PIXELS,
    RESERVED_EXT_CLIPPING, RESERVED_EXT_EDITABLE_EFFECTS, RESERVED_EXT_MASK,
    RESERVED_EXT_BLEND_MODE,
};
pub use effects::{ImageEffects, MAX_BLUR_RADIUS};
pub use model::{
    APP_ID, APP_NAME, BRUSH_PRESETS, BrushPreset, DEFAULT_BRUSH_RADIUS, DEFAULT_COLOR,
    DEFAULT_HEIGHT, DEFAULT_LAYER_NAME, DEFAULT_OPACITY, DEFAULT_STABILIZER, DEFAULT_WIDTH,
    DirtyChoice, FillReference, GradientMode, ICON_NAME, MOUSE_PRESSURE, PNG_EXTENSION,
    PROJECT_EXTENSION, PaintError, PaintState, PendingAction, STYLUS_FALLBACK_PRESSURE,
    StrokeUpdate, TOOL_BRUSH, TOOL_ERASER, TOOL_EYEDROPPER, TOOL_FILL, TOOL_GRADIENT,
    TOOL_PAN, TOOL_SELECT_FREEHAND, TOOL_SELECT_RECT, TOOL_TRANSFORM, Tool, UNTITLED_DRAFT_KEY,
};
pub use pixel::Rgba8;
pub use png::ExportOptions;
pub use renderer::{
    DirtyTileTracker, TileCache, composite_tile_rgba, composite_tile_rgba_with_effects,
    composite_with_effects,
};
pub use selection::{SelectionMask, SelectionShape};
pub use stroke::{
    apply_stroke, apply_stroke_with_mask, Brush, StrokeMode, StrokeResult, StrokeSample,
};
pub use tile::{TileCoord, TILE_BYTES, TILE_SIZE};
pub use view::{ViewTransform, ZOOM_STEP, clamp_scale};
