//! Application state for DELIMA Paint: drawing tools, stroke gestures,
//! layer operations, project/image lifecycle, dirty tracking and drafts.
//!
//! This module is GTK-free and deterministic so document and file rules can be
//! tested without a display. The GTK layer translates pointer/stylus input
//! into continuous document-space samples and renders the dirty tiles returned
//! by the core stroke engine.

use std::collections::{BTreeSet, HashMap};
use std::fmt;
use std::path::{Path, PathBuf};

use crate::document::{BlendMode, Document, DocumentError, LayerId, transform_grid};
use crate::draft::{DraftRecord, DraftStore, draft_key_for_path};
use crate::effects::ImageEffects;
use crate::format::{self, FormatError};
use crate::pixel::Rgba8;
use crate::png::{self, ExportOptions};
use crate::render::composite_region;
use crate::selection::{
    AUTO_CATCH_MAX_ITERATIONS, AUTO_CATCH_MAX_VISITED_PIXELS, AutoCatchResult, SelectionMask,
    SelectionShape, auto_catch_region,
};
use crate::storage::{self, StorageError};
use crate::stroke::{Brush, StabilizationMode, StrokeMode, StrokeSample, StrokeSession};
use crate::tile::{TILE_BYTES, TILE_SIZE, Tile, TileCoord, TileGrid};

/// Application id shared by the binary, windows and desktop integration.
pub const APP_ID: &str = "io.delima.DelimaPaint";
/// Product name shown in the title bar and launcher.
pub const APP_NAME: &str = "Paint";
/// Custom application icon name in `delima-icons`.
pub const ICON_NAME: &str = "delima-paint";
/// Native project extension.
pub const PROJECT_EXTENSION: &str = storage::PROJECT_EXTENSION;
/// PNG image extension.
pub const PNG_EXTENSION: &str = "png";
/// Default document width for a new canvas.
pub const DEFAULT_WIDTH: u32 = 1024;
/// Default document height for a new canvas.
pub const DEFAULT_HEIGHT: u32 = 640;
/// Name of the first paint layer in a new document.
pub const DEFAULT_LAYER_NAME: &str = "Layer 1";
/// Built-in brush color (opaque deep slate ink).
pub const DEFAULT_COLOR: Rgba8 = Rgba8::new(31, 37, 51, 255);
/// Built-in brush radius (16 px diameter).
pub const DEFAULT_BRUSH_RADIUS: f32 = 8.0;
/// Built-in brush opacity (`0.0..=1.0`).
pub const DEFAULT_OPACITY: f32 = 1.0;
/// Pressure reported for mouse input (no pressure axis). Mouse strokes use
/// full pressure so a mouse remains a usable drawing tool.
pub const MOUSE_PRESSURE: f32 = 1.0;
/// Fallback pressure when a stylus reports no pressure axis.
pub const STYLUS_FALLBACK_PRESSURE: f32 = 1.0;
/// Draft key used before a project destination exists.
pub const UNTITLED_DRAFT_KEY: &str = "untitled";
/// Brush spacing in document pixels (dense continuous stamping).
pub const BRUSH_SPACING: f32 = 1.0;
/// Default stabilizer strength (`0` follows the pointer directly).
pub const DEFAULT_STABILIZER: f32 = 0.0;
/// Default brush hardness (`0..=1`).
pub const DEFAULT_HARDNESS: f32 = 0.85;
/// Default base flow (`0..=1`).
pub const DEFAULT_FLOW: f32 = 1.0;
/// Default pressure gamma applied to size and flow.
pub const DEFAULT_PRESSURE_CURVE: f32 = 1.0;
/// Default tilt ellipse strength (`0..=1`).
pub const DEFAULT_TILT_STRENGTH: f32 = 0.65;
/// Default stabilization mode: follow pointer samples directly. Presets that
/// want smoothing select a spline mode.
pub const DEFAULT_STABILIZATION: StabilizationMode = StabilizationMode::None;
/// Default fill tolerance (`0..=255`, max channel/alpha difference).
pub const DEFAULT_FILL_TOLERANCE: u8 = 32;
/// Built-in brush preset (no preset scanning or disk I/O).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BrushPreset {
    pub name: &'static str,
    pub size: f32,
    pub opacity: f32,
    pub spacing: f32,
    pub stabilizer: f32,
    pub hardness: f32,
    pub flow: f32,
    pub pressure_curve: f32,
    pub tilt_enabled: bool,
    pub tilt_strength: f32,
    pub stabilization: StabilizationMode,
}
/// Static in-memory inking presets.
pub const BRUSH_PRESETS: [BrushPreset; 4] = [
    BrushPreset {
        name: "Ink",
        size: 16.0,
        opacity: 1.0,
        spacing: 1.0,
        stabilizer: 3.0,
        hardness: 0.95,
        flow: 1.0,
        pressure_curve: 1.0,
        tilt_enabled: true,
        tilt_strength: 0.65,
        stabilization: StabilizationMode::Weighted,
    },
    BrushPreset {
        name: "Pencil",
        size: 5.0,
        opacity: 0.8,
        spacing: 0.8,
        stabilizer: 5.0,
        hardness: 0.8,
        flow: 0.9,
        pressure_curve: 1.2,
        tilt_enabled: true,
        tilt_strength: 0.65,
        stabilization: StabilizationMode::Weighted,
    },
    BrushPreset {
        name: "Marker",
        size: 28.0,
        opacity: 0.55,
        spacing: 1.5,
        stabilizer: 2.0,
        hardness: 0.75,
        flow: 0.85,
        pressure_curve: 0.8,
        tilt_enabled: true,
        tilt_strength: 0.65,
        stabilization: StabilizationMode::Weighted,
    },
    BrushPreset {
        name: "Wash",
        size: 40.0,
        opacity: 0.3,
        spacing: 1.2,
        stabilizer: 4.0,
        hardness: 0.2,
        flow: 0.6,
        pressure_curve: 1.5,
        tilt_enabled: true,
        tilt_strength: 0.65,
        stabilization: StabilizationMode::Weighted,
    },
];
/// Fill reference source.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FillReference {
    ActiveLayer,
    VisibleLayers,
}
/// Gradient shape.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GradientMode {
    Linear,
    Radial,
}

/// Paint or erase mode for the unified brush tool.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BrushMode {
    Paint,
    Erase,
}

impl BrushMode {
    /// Human-readable mode name.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Paint => "Paint",
            Self::Erase => "Erase",
        }
    }

    /// The opposite mode.
    #[must_use]
    pub const fn toggled(self) -> Self {
        match self {
            Self::Paint => Self::Erase,
            Self::Erase => Self::Paint,
        }
    }
}

/// Active drawing tool.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tool {
    Brush,
    Fill,
    Eyedropper,
    SelectRect,
    SelectFreehand,
    Gradient,
    Transform,
    Move,
    Pan,
}

/// Tool rail id for [`Tool::Brush`].
pub const TOOL_BRUSH: &str = "brush";
/// Tool rail id for [`Tool::Pan`].
pub const TOOL_PAN: &str = "pan";
/// Tool rail id for [`Tool::Fill`].
pub const TOOL_FILL: &str = "fill";
/// Tool rail id for [`Tool::Eyedropper`].
pub const TOOL_EYEDROPPER: &str = "eyedropper";
/// Tool rail id for [`Tool::SelectRect`].
pub const TOOL_SELECT_RECT: &str = "select-rect";
/// Tool rail id for [`Tool::SelectFreehand`].
pub const TOOL_SELECT_FREEHAND: &str = "select-freehand";
/// Tool rail id for [`Tool::Gradient`].
pub const TOOL_GRADIENT: &str = "gradient";
/// Tool rail id for [`Tool::Transform`].
pub const TOOL_TRANSFORM: &str = "transform";
/// Tool rail id for [`Tool::Move`].
pub const TOOL_MOVE: &str = "move";
/// Deterministic paste offset in document pixels.
pub const PASTE_OFFSET: i32 = 16;
/// Click radius (document pixels) that closes a polygon lasso when clicking
/// the first vertex.
pub const POLYGON_LASSO_CLOSE_RADIUS: f32 = 8.0;

impl Tool {
    /// Stable tool id.
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::Brush => TOOL_BRUSH,
            Self::Fill => TOOL_FILL,
            Self::Eyedropper => TOOL_EYEDROPPER,
            Self::SelectRect => TOOL_SELECT_RECT,
            Self::SelectFreehand => TOOL_SELECT_FREEHAND,
            Self::Gradient => TOOL_GRADIENT,
            Self::Transform => TOOL_TRANSFORM,
            Self::Move => TOOL_MOVE,
            Self::Pan => TOOL_PAN,
        }
    }

    /// Parses a tool id.
    #[must_use]
    pub fn from_id(id: &str) -> Option<Self> {
        match id {
            TOOL_BRUSH => Some(Self::Brush),
            TOOL_FILL => Some(Self::Fill),
            TOOL_EYEDROPPER => Some(Self::Eyedropper),
            TOOL_SELECT_RECT => Some(Self::SelectRect),
            TOOL_SELECT_FREEHAND => Some(Self::SelectFreehand),
            TOOL_GRADIENT => Some(Self::Gradient),
            TOOL_TRANSFORM => Some(Self::Transform),
            TOOL_MOVE => Some(Self::Move),
            TOOL_PAN => Some(Self::Pan),
            _ => None,
        }
    }

    /// Human-readable tool name.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Brush => "Brush",
            Self::Fill => "Fill",
            Self::Eyedropper => "Eyedropper",
            Self::SelectRect => "Rect Select",
            Self::SelectFreehand => "Freehand Select",
            Self::Gradient => "Gradient",
            Self::Transform => "Transform",
            Self::Move => "Move",
            Self::Pan => "Pan",
        }
    }
}

/// Answer to the unsaved-changes dialog.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DirtyChoice {
    Cancel,
    Discard,
    Save,
}

/// Action postponed while guarding a dirty document.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PendingAction {
    New,
    Open(PathBuf),
    Close,
}

/// Result of one stroke update (down, move, up or cancel).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StrokeUpdate {
    /// Tiles whose content changed relative to the gesture baseline.
    pub dirty_tiles: Vec<TileCoord>,
    /// Number of dabs in the full accumulated gesture.
    pub dabs: usize,
}

impl StrokeUpdate {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.dirty_tiles.is_empty()
    }
}

#[derive(Debug)]
pub enum PaintError {
    Document(DocumentError),
    Storage(StorageError),
    Format(FormatError),
    Png(String),
    InvalidExtension(String),
    Busy,
    NoPaintLayer,
}

impl fmt::Display for PaintError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Document(error) => write!(f, "{error}"),
            Self::Storage(error) => write!(f, "{error}"),
            Self::Format(error) => write!(f, "{error}"),
            Self::Png(message) => write!(f, "{message}"),
            Self::InvalidExtension(message) => write!(f, "{message}"),
            Self::Busy => write!(f, "a stroke is in progress"),
            Self::NoPaintLayer => write!(f, "the document has no paint layer"),
        }
    }
}

impl std::error::Error for PaintError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Document(error) => Some(error),
            Self::Storage(error) => Some(error),
            Self::Format(error) => Some(error),
            _ => None,
        }
    }
}

impl From<DocumentError> for PaintError {
    fn from(error: DocumentError) -> Self {
        Self::Document(error)
    }
}

impl From<StorageError> for PaintError {
    fn from(error: StorageError) -> Self {
        Self::Storage(error)
    }
}

impl From<FormatError> for PaintError {
    fn from(error: FormatError) -> Self {
        Self::Format(error)
    }
}

/// Default recovery-draft directory (`$XDG_DATA_HOME/delima-paint/drafts`).
///
/// `DELIMA_PAINT_DATA_HOME` overrides the parent directory so a parallel test
/// build can keep its drafts away from the installed app.
#[must_use]
pub fn default_draft_root() -> PathBuf {
    if let Some(data_home) =
        std::env::var_os("DELIMA_PAINT_DATA_HOME").filter(|value| !value.is_empty())
    {
        return PathBuf::from(data_home).join("drafts");
    }
    if let Some(data_home) = std::env::var_os("XDG_DATA_HOME").filter(|value| !value.is_empty()) {
        return PathBuf::from(data_home).join("delima-paint").join("drafts");
    }
    if let Some(home) = std::env::var_os("HOME").filter(|value| !value.is_empty()) {
        return PathBuf::from(home)
            .join(".local")
            .join("share")
            .join("delima-paint")
            .join("drafts");
    }
    std::env::temp_dir().join("delima-paint-drafts")
}

/// Lowercase extension of `path`, when present.
#[must_use]
pub fn extension_lower(path: &Path) -> Option<String> {
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase)
        .filter(|ext| !ext.is_empty())
}

/// Whether `path` names a native `.delimapaint` project.
#[must_use]
pub fn is_project_path(path: &Path) -> bool {
    extension_lower(path).as_deref() == Some(PROJECT_EXTENSION)
}

/// Whether `path` names a PNG image.
#[must_use]
pub fn is_png_path(path: &Path) -> bool {
    extension_lower(path).as_deref() == Some(PNG_EXTENSION)
}

/// Ensures a native project destination has the `.delimapaint` extension.
///
/// A different explicit extension is rejected so native project saves can
/// never be confused with PNG/image export.
pub fn resolve_project_path(raw: &Path) -> Result<PathBuf, PaintError> {
    match extension_lower(raw) {
        None => {
            let mut path = raw.to_path_buf();
            path.set_extension(PROJECT_EXTENSION);
            Ok(path)
        }
        Some(ext) if ext == PROJECT_EXTENSION => Ok(raw.to_path_buf()),
        Some(ext) => Err(PaintError::InvalidExtension(format!(
            "Project files use .{PROJECT_EXTENSION} (not .{ext}). Use Export PNG for images."
        ))),
    }
}

/// Ensures a PNG export destination has the `.png` extension.
pub fn resolve_png_path(raw: &Path) -> Result<PathBuf, PaintError> {
    match extension_lower(raw) {
        None => {
            let mut path = raw.to_path_buf();
            path.set_extension(PNG_EXTENSION);
            Ok(path)
        }
        Some(ext) if ext == PNG_EXTENSION => Ok(raw.to_path_buf()),
        Some(ext) => Err(PaintError::InvalidExtension(format!(
            "PNG export uses .{PNG_EXTENSION} (not .{ext}). Save a project for .{PROJECT_EXTENSION}."
        ))),
    }
}

fn draft_key_for_source(project_path: Option<&Path>, source_image_path: Option<&Path>) -> String {
    if let Some(path) = project_path {
        return draft_key_for_path(path);
    }
    if let Some(path) = source_image_path {
        return format!("png-{}", draft_key_for_path(path));
    }
    UNTITLED_DRAFT_KEY.to_owned()
}

fn first_paint_layer(document: &Document) -> Option<LayerId> {
    document
        .layers_top_down()
        .into_iter()
        .find(|&id| document.layer(id).is_some_and(|layer| layer.is_paint()))
}

fn next_layer_name(document: &Document, width: u32, height: u32) -> String {
    let mut n = 1usize;
    loop {
        let candidate = format!("Layer {n}");
        let taken = document.layers_top_down().into_iter().any(|id| {
            document
                .layer(id)
                .is_some_and(|layer| layer.name() == candidate)
        });
        if !taken {
            return candidate;
        }
        n += 1;
        let _ = (width, height);
    }
}

fn channel_diff(a: Rgba8, b: Rgba8) -> u8 {
    let dr = a.r.abs_diff(b.r);
    let dg = a.g.abs_diff(b.g);
    let db = a.b.abs_diff(b.b);
    let da = a.a.abs_diff(b.a);
    dr.max(dg).max(db).max(da)
}

fn sanitize_layer_name(name: &str) -> String {
    let trimmed = name.trim();
    let base = if trimmed.is_empty() { "Image" } else { trimmed };
    let mut out = String::new();
    for ch in base.chars() {
        if out.len() + ch.len_utf8() > crate::document::MAX_NAME_BYTES {
            break;
        }
        out.push(ch);
    }
    if out.is_empty() {
        "Image".to_owned()
    } else {
        out
    }
}

fn ensure_paint_layer(document: &mut Document) -> Result<LayerId, PaintError> {
    if let Some(id) = first_paint_layer(document) {
        return Ok(id);
    }
    let name = next_layer_name(document, document.width(), document.height());
    let _ = document.edit(|d| d.create_paint_layer(name, None))?;
    // Reload through the canonical codec so the implicit baseline layer can
    // never be undone away.
    *document = format::decode(&format::encode(document))?;
    first_paint_layer(document).ok_or(PaintError::NoPaintLayer)
}

/// Writes a straight RGBA8 image into a paint layer using the caller's open
/// transaction. Fully transparent source pixels stay canonical zeros.
fn write_rgba_pixels(
    document: &mut Document,
    layer: LayerId,
    width: u32,
    height: u32,
    rgba: &[u8],
) -> Result<Vec<TileCoord>, DocumentError> {
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|count| count.checked_mul(4))
        .ok_or(DocumentError::InvalidDimensions)?;
    if rgba.len() != expected {
        return Err(DocumentError::StrokeError(
            "image buffer length does not match dimensions",
        ));
    }
    let tiles_x = width.div_ceil(TILE_SIZE);
    let tiles_y = height.div_ceil(TILE_SIZE);
    let grid = document.paint_tiles_mut(layer)?;
    let mut dirty = Vec::new();
    for ty in 0..tiles_y {
        for tx in 0..tiles_x {
            let x0 = tx * TILE_SIZE;
            let y0 = ty * TILE_SIZE;
            let tile_w = TILE_SIZE.min(width - x0);
            let tile_h = TILE_SIZE.min(height - y0);
            let mut buffer = vec![0u8; TILE_BYTES];
            let mut any = false;
            for ly in 0..tile_h {
                for lx in 0..tile_w {
                    let source = (((y0 + ly) as usize) * (width as usize) + (x0 + lx) as usize) * 4;
                    let alpha = rgba[source + 3];
                    if alpha == 0 {
                        continue;
                    }
                    any = true;
                    let dest = (((ly * TILE_SIZE + lx) * 4) as usize) as usize;
                    buffer[dest] = rgba[source];
                    buffer[dest + 1] = rgba[source + 1];
                    buffer[dest + 2] = rgba[source + 2];
                    buffer[dest + 3] = alpha;
                }
            }
            if any {
                let coord = TileCoord::new(tx as u16, ty as u16);
                let tile = Tile::from_pixels(buffer)
                    .ok_or(DocumentError::StrokeError("invalid tile buffer"))?;
                grid.insert_tile(coord, tile);
                dirty.push(coord);
            }
        }
    }
    Ok(dirty)
}

struct ActiveGesture {
    layer: LayerId,
    session: StrokeSession,
    dirty_tiles: BTreeSet<TileCoord>,
    dabs: usize,
}

struct TransformGesture {
    layer: LayerId,
    baseline: TileGrid,
    dx: f32,
    dy: f32,
    scale: f32,
    angle: f32,
}

/// Lasso selection input mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LassoMode {
    Freehand,
    Polygon,
}

/// In-memory clipboard for a copied selection (document pixel space).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelectionClipboard {
    /// Clipboard crop width in pixels.
    pub width: u32,
    /// Clipboard crop height in pixels.
    pub height: u32,
    /// Top-left document position the crop was copied from.
    pub origin_x: u32,
    /// Top-left document position the crop was copied from.
    pub origin_y: u32,
    /// Row-major straight RGBA8 pixels; pixels outside the selection mask are
    /// transparent.
    pub pixels: Vec<Rgba8>,
}

struct FloatingSelection {
    layer: LayerId,
    /// Layer pixels before the floating selection was lifted/previewed.
    baseline: TileGrid,
    /// Layer pixels under the floating buffer (selection hole cleared for a
    /// lifted duplicate, otherwise identical to `baseline`).
    underlay: TileGrid,
    pixels: Vec<Rgba8>,
    width: u32,
    height: u32,
    origin_x: i32,
    origin_y: i32,
    dx: f32,
    dy: f32,
    scale: f32,
    angle: f32,
}

struct MoveGesture {
    layer: LayerId,
    floating: bool,
    start_x: f32,
    start_y: f32,
    base_dx: f32,
    base_dy: f32,
    baseline: Option<TileGrid>,
    selection: Option<SelectionMask>,
    dirty_tiles: BTreeSet<TileCoord>,
}

/// Complete editing state for one Paint window.
pub struct PaintState {
    document: Document,
    active_layer: Option<LayerId>,
    tool: Tool,
    brush_mode: BrushMode,
    pen_button_hold: bool,
    color: Rgba8,
    opacity: f32,
    radius: f32,
    spacing: f32,
    stabilizer: f32,
    hardness: f32,
    flow: f32,
    pressure_curve: f32,
    tilt_enabled: bool,
    tilt_strength: f32,
    stabilization: StabilizationMode,
    fill_tolerance: u8,
    fill_reference: FillReference,
    gradient_mode: GradientMode,
    selection: Option<SelectionMask>,
    selection_shape: Option<SelectionShape>,
    clipboard: Option<SelectionClipboard>,
    floating: Option<FloatingSelection>,
    move_gesture: Option<MoveGesture>,
    lasso_mode: LassoMode,
    polygon_lasso: Vec<(f32, f32)>,
    transform: Option<TransformGesture>,
    project_path: Option<PathBuf>,
    source_image_path: Option<PathBuf>,
    dirty: bool,
    draft_key: String,
    draft_store: DraftStore,
    gesture: Option<ActiveGesture>,
}

impl PaintState {
    /// Creates a blank 1024×640 document with the default draft directory.
    pub fn new() -> Result<Self, PaintError> {
        Self::with_draft_store(DraftStore::new(default_draft_root()))
    }

    /// Creates a blank document backed by an explicit draft store.
    pub fn with_draft_store(store: DraftStore) -> Result<Self, PaintError> {
        Self::blank(DEFAULT_WIDTH, DEFAULT_HEIGHT, store)
    }

    /// Creates a blank document of explicit dimensions and draft store.
    pub fn blank(width: u32, height: u32, store: DraftStore) -> Result<Self, PaintError> {
        let mut document = Document::new(width, height)?;
        let layer = ensure_paint_layer(&mut document)?;
        Ok(Self {
            document,
            active_layer: Some(layer),
            tool: Tool::Brush,
            brush_mode: BrushMode::Paint,
            pen_button_hold: true,
            color: DEFAULT_COLOR,
            opacity: DEFAULT_OPACITY,
            radius: DEFAULT_BRUSH_RADIUS,
            spacing: BRUSH_SPACING,
            stabilizer: DEFAULT_STABILIZER,
            hardness: DEFAULT_HARDNESS,
            flow: DEFAULT_FLOW,
            pressure_curve: DEFAULT_PRESSURE_CURVE,
            tilt_enabled: true,
            tilt_strength: DEFAULT_TILT_STRENGTH,
            stabilization: DEFAULT_STABILIZATION,
            fill_tolerance: DEFAULT_FILL_TOLERANCE,
            fill_reference: FillReference::ActiveLayer,
            gradient_mode: GradientMode::Linear,
            selection: None,
            selection_shape: None,
            clipboard: None,
            floating: None,
            move_gesture: None,
            lasso_mode: LassoMode::Freehand,
            polygon_lasso: Vec::new(),
            transform: None,
            project_path: None,
            source_image_path: None,
            dirty: false,
            draft_key: UNTITLED_DRAFT_KEY.to_owned(),
            draft_store: store,
            gesture: None,
        })
    }

    /// Loads a native project from `path`.
    pub fn open_project(path: &Path, store: DraftStore) -> Result<Self, PaintError> {
        let mut document = storage::load_project(path)?;
        let layer = ensure_paint_layer(&mut document)?;
        let draft_key = draft_key_for_path(path);
        Ok(Self {
            document,
            active_layer: Some(layer),
            tool: Tool::Brush,
            brush_mode: BrushMode::Paint,
            pen_button_hold: true,
            color: DEFAULT_COLOR,
            opacity: DEFAULT_OPACITY,
            radius: DEFAULT_BRUSH_RADIUS,
            spacing: BRUSH_SPACING,
            stabilizer: DEFAULT_STABILIZER,
            hardness: DEFAULT_HARDNESS,
            flow: DEFAULT_FLOW,
            pressure_curve: DEFAULT_PRESSURE_CURVE,
            tilt_enabled: true,
            tilt_strength: DEFAULT_TILT_STRENGTH,
            stabilization: DEFAULT_STABILIZATION,
            fill_tolerance: DEFAULT_FILL_TOLERANCE,
            fill_reference: FillReference::ActiveLayer,
            gradient_mode: GradientMode::Linear,
            selection: None,
            selection_shape: None,
            clipboard: None,
            floating: None,
            move_gesture: None,
            lasso_mode: LassoMode::Freehand,
            polygon_lasso: Vec::new(),
            transform: None,
            project_path: Some(path.to_path_buf()),
            source_image_path: None,
            dirty: false,
            draft_key,
            draft_store: store,
            gesture: None,
        })
    }

    /// Builds a new document from decoded straight RGBA8 pixels.
    ///
    /// The source image (when given) is only recorded; no source file is
    /// written. The project destination stays unset until the first project
    /// save.
    pub fn from_rgba_image(
        name: &str,
        width: u32,
        height: u32,
        rgba: &[u8],
        source_image_path: Option<PathBuf>,
        store: DraftStore,
    ) -> Result<Self, PaintError> {
        let expected = (width as usize)
            .checked_mul(height as usize)
            .and_then(|count| count.checked_mul(4))
            .ok_or(DocumentError::InvalidDimensions)?;
        if rgba.len() != expected {
            return Err(PaintError::Png(format!(
                "image buffer is {} bytes, expected {expected}",
                rgba.len()
            )));
        }
        let mut document = Document::new(width, height)?;
        let layer_name = sanitize_layer_name(name);
        let _ = document.edit(|d| {
            let layer = d.create_paint_layer(layer_name, None)?;
            write_rgba_pixels(d, layer, width, height, rgba)?;
            Ok(())
        })?;
        // Baseline import is not undoable; clear the creation history.
        let document = format::decode(&format::encode(&document))?;
        let layer = first_paint_layer(&document).ok_or(PaintError::NoPaintLayer)?;
        let draft_key = draft_key_for_source(None, source_image_path.as_deref());
        Ok(Self {
            document,
            active_layer: Some(layer),
            tool: Tool::Brush,
            brush_mode: BrushMode::Paint,
            pen_button_hold: true,
            color: DEFAULT_COLOR,
            opacity: DEFAULT_OPACITY,
            radius: DEFAULT_BRUSH_RADIUS,
            spacing: BRUSH_SPACING,
            stabilizer: DEFAULT_STABILIZER,
            hardness: DEFAULT_HARDNESS,
            flow: DEFAULT_FLOW,
            pressure_curve: DEFAULT_PRESSURE_CURVE,
            tilt_enabled: true,
            tilt_strength: DEFAULT_TILT_STRENGTH,
            stabilization: DEFAULT_STABILIZATION,
            fill_tolerance: DEFAULT_FILL_TOLERANCE,
            fill_reference: FillReference::ActiveLayer,
            gradient_mode: GradientMode::Linear,
            selection: None,
            selection_shape: None,
            clipboard: None,
            floating: None,
            move_gesture: None,
            lasso_mode: LassoMode::Freehand,
            polygon_lasso: Vec::new(),
            transform: None,
            project_path: None,
            source_image_path,
            dirty: false,
            draft_key,
            draft_store: store,
            gesture: None,
        })
    }

    /// Decodes a PNG file into a new document, preserving the source file.
    pub fn import_png(path: &Path, store: DraftStore) -> Result<Self, PaintError> {
        let decoded = png::decode_png(path)?;
        let name = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or("Image");
        Self::from_rgba_image(
            name,
            decoded.width,
            decoded.height,
            &decoded.rgba,
            Some(path.to_path_buf()),
            store,
        )
    }

    /// Loads a `.delimapaint` project or imports a `.png` image.
    pub fn load_path(path: &Path, store: DraftStore) -> Result<Self, PaintError> {
        match extension_lower(path).as_deref() {
            Some(PROJECT_EXTENSION) => Self::open_project(path, store),
            Some(PNG_EXTENSION) => Self::import_png(path, store),
            _ => Err(PaintError::InvalidExtension(
                "Paint opens .delimapaint projects and .png images.".to_owned(),
            )),
        }
    }

    /// Rebuilds state from a decoded recovery draft record.
    ///
    /// The draft file itself is not removed here; the UI removes it only after
    /// a successful project save or an explicit discard.
    pub fn from_draft_record(record: DraftRecord, store: DraftStore) -> Result<Self, PaintError> {
        let DraftRecord { info, mut document } = record;
        let layer = ensure_paint_layer(&mut document)?;
        let project_path = info.source_path.filter(|path| is_project_path(path));
        Ok(Self {
            document,
            active_layer: Some(layer),
            tool: Tool::Brush,
            brush_mode: BrushMode::Paint,
            pen_button_hold: true,
            color: DEFAULT_COLOR,
            opacity: DEFAULT_OPACITY,
            radius: DEFAULT_BRUSH_RADIUS,
            spacing: BRUSH_SPACING,
            stabilizer: DEFAULT_STABILIZER,
            hardness: DEFAULT_HARDNESS,
            flow: DEFAULT_FLOW,
            pressure_curve: DEFAULT_PRESSURE_CURVE,
            tilt_enabled: true,
            tilt_strength: DEFAULT_TILT_STRENGTH,
            stabilization: DEFAULT_STABILIZATION,
            fill_tolerance: DEFAULT_FILL_TOLERANCE,
            fill_reference: FillReference::ActiveLayer,
            gradient_mode: GradientMode::Linear,
            selection: None,
            selection_shape: None,
            clipboard: None,
            floating: None,
            move_gesture: None,
            lasso_mode: LassoMode::Freehand,
            polygon_lasso: Vec::new(),
            transform: None,
            project_path,
            source_image_path: None,
            dirty: true,
            draft_key: info.key,
            draft_store: store,
            gesture: None,
        })
    }

    #[must_use]
    pub fn document(&self) -> &Document {
        &self.document
    }

    #[must_use]
    pub fn active_layer(&self) -> Option<LayerId> {
        self.active_layer
    }

    #[must_use]
    pub fn tool(&self) -> Tool {
        self.tool
    }

    /// Active brush mode (paint or erase).
    #[must_use]
    pub fn brush_mode(&self) -> BrushMode {
        self.brush_mode
    }

    /// Whether holding the pen's eraser button temporarily erases (true) or
    /// toggles the mode (false).
    #[must_use]
    pub fn pen_button_hold(&self) -> bool {
        self.pen_button_hold
    }

    #[must_use]
    pub fn color(&self) -> Rgba8 {
        self.color
    }

    #[must_use]
    pub fn opacity(&self) -> f32 {
        self.opacity
    }

    #[must_use]
    pub fn radius(&self) -> f32 {
        self.radius
    }

    /// Brush diameter in document pixels.
    #[must_use]
    pub fn brush_size(&self) -> f32 {
        self.radius * 2.0
    }

    #[must_use]
    pub fn project_path(&self) -> Option<&Path> {
        self.project_path.as_deref()
    }

    #[must_use]
    pub fn source_image_path(&self) -> Option<&Path> {
        self.source_image_path.as_deref()
    }

    #[must_use]
    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    #[must_use]
    pub fn draft_key(&self) -> &str {
        &self.draft_key
    }

    #[must_use]
    pub fn draft_store(&self) -> &DraftStore {
        &self.draft_store
    }

    /// Name shown in the title/status area.
    #[must_use]
    pub fn display_name(&self) -> String {
        if let Some(name) = self
            .project_path
            .as_deref()
            .and_then(Path::file_name)
            .and_then(|name| name.to_str())
        {
            return name.to_owned();
        }
        if let Some(name) = self
            .source_image_path
            .as_deref()
            .and_then(Path::file_name)
            .and_then(|name| name.to_str())
        {
            return name.to_owned();
        }
        "Untitled".to_owned()
    }

    /// Whether a native project destination has been chosen yet.
    #[must_use]
    pub fn has_project_path(&self) -> bool {
        self.project_path.is_some()
    }

    /// Whether a drawing gesture is currently in its transaction.
    #[must_use]
    pub fn is_stroking(&self) -> bool {
        self.gesture.is_some() || self.move_gesture.is_some()
    }

    #[must_use]
    pub fn spacing(&self) -> f32 {
        self.spacing
    }

    #[must_use]
    pub fn stabilizer(&self) -> f32 {
        self.stabilizer
    }

    #[must_use]
    pub fn hardness(&self) -> f32 {
        self.hardness
    }

    #[must_use]
    pub fn flow(&self) -> f32 {
        self.flow
    }

    #[must_use]
    pub fn pressure_curve(&self) -> f32 {
        self.pressure_curve
    }

    #[must_use]
    pub fn tilt_enabled(&self) -> bool {
        self.tilt_enabled
    }

    #[must_use]
    pub fn tilt_strength(&self) -> f32 {
        self.tilt_strength
    }

    #[must_use]
    pub fn stabilization(&self) -> StabilizationMode {
        self.stabilization
    }

    #[must_use]
    pub fn fill_tolerance(&self) -> u8 {
        self.fill_tolerance
    }

    #[must_use]
    pub fn fill_reference(&self) -> FillReference {
        self.fill_reference
    }

    #[must_use]
    pub fn gradient_mode(&self) -> GradientMode {
        self.gradient_mode
    }

    #[must_use]
    pub fn selection_shape(&self) -> Option<&SelectionShape> {
        self.selection_shape.as_ref()
    }

    #[must_use]
    pub fn selection_mask(&self) -> Option<&SelectionMask> {
        self.selection.as_ref()
    }

    #[must_use]
    pub fn has_selection(&self) -> bool {
        self.selection.is_some()
    }

    /// Whether a floating selection is currently lifted above the active layer.
    #[must_use]
    pub fn has_floating_selection(&self) -> bool {
        self.floating.is_some()
    }

    /// Current in-memory clipboard, if any.
    #[must_use]
    pub fn selection_clipboard(&self) -> Option<&SelectionClipboard> {
        self.clipboard.as_ref()
    }

    /// Current lasso input mode.
    #[must_use]
    pub fn lasso_mode(&self) -> LassoMode {
        self.lasso_mode
    }

    /// Selects freehand or polygon lasso input.
    pub fn set_lasso_mode(&mut self, mode: LassoMode) {
        if self.lasso_mode != mode {
            self.polygon_lasso.clear();
        }
        self.lasso_mode = mode;
    }

    /// Vertices accumulated for an in-progress polygon lasso.
    #[must_use]
    pub fn polygon_lasso_vertices(&self) -> &[(f32, f32)] {
        &self.polygon_lasso
    }

    /// Whether a polygon lasso is currently being drawn.
    #[must_use]
    pub fn is_drawing_polygon_lasso(&self) -> bool {
        !self.polygon_lasso.is_empty()
    }

    #[must_use]
    pub fn image_effects(&self) -> ImageEffects {
        self.document.image_effects()
    }

    #[must_use]
    pub fn is_transforming(&self) -> bool {
        self.transform.is_some() || self.floating.is_some()
    }

    pub fn set_tool(&mut self, tool: Tool) {
        if self.tool == Tool::Transform && tool != Tool::Transform && self.transform.is_some() {
            let _ = self.cancel_transform();
        }
        self.tool = tool;
    }

    pub fn set_color(&mut self, color: Rgba8) {
        self.color = color;
    }

    pub fn set_brush_mode(&mut self, mode: BrushMode) {
        self.brush_mode = mode;
    }

    /// Flips between paint and erase mode.
    pub fn toggle_brush_mode(&mut self) -> BrushMode {
        self.brush_mode = self.brush_mode.toggled();
        self.brush_mode
    }

    pub fn set_pen_button_hold(&mut self, hold: bool) {
        self.pen_button_hold = hold;
    }

    pub fn set_opacity(&mut self, opacity: f32) {
        if opacity.is_finite() {
            self.opacity = opacity.clamp(0.0, 1.0);
        }
    }

    pub fn set_radius(&mut self, radius: f32) {
        if radius.is_finite() {
            self.radius = radius.clamp(0.5, 512.0);
        }
    }

    pub fn set_spacing(&mut self, spacing: f32) {
        if spacing.is_finite() {
            self.spacing = spacing.clamp(0.25, 8.0);
        }
    }

    pub fn set_stabilizer(&mut self, stabilizer: f32) {
        if stabilizer.is_finite() {
            self.stabilizer = stabilizer.clamp(0.0, 10.0);
        }
    }

    pub fn set_hardness(&mut self, hardness: f32) {
        if hardness.is_finite() {
            self.hardness = hardness.clamp(0.0, 1.0);
        }
    }

    pub fn set_flow(&mut self, flow: f32) {
        if flow.is_finite() {
            self.flow = flow.clamp(0.0, 1.0);
        }
    }

    pub fn set_pressure_curve(&mut self, curve: f32) {
        if curve.is_finite() {
            self.pressure_curve = curve.clamp(0.1, 8.0);
        }
    }

    pub fn set_tilt_enabled(&mut self, enabled: bool) {
        self.tilt_enabled = enabled;
    }

    pub fn set_tilt_strength(&mut self, strength: f32) {
        if strength.is_finite() {
            self.tilt_strength = strength.clamp(0.0, 1.0);
        }
    }

    pub fn set_stabilization(&mut self, mode: StabilizationMode) {
        self.stabilization = mode;
    }

    /// Applies one of the built-in [`BRUSH_PRESETS`] to the current brush.
    pub fn apply_brush_preset(&mut self, index: usize) -> bool {
        let Some(preset) = BRUSH_PRESETS.get(index).copied() else {
            return false;
        };
        self.radius = preset.size / 2.0;
        self.opacity = preset.opacity;
        self.spacing = preset.spacing;
        self.stabilizer = preset.stabilizer;
        self.hardness = preset.hardness;
        self.flow = preset.flow;
        self.pressure_curve = preset.pressure_curve;
        self.tilt_enabled = preset.tilt_enabled;
        self.tilt_strength = preset.tilt_strength;
        self.stabilization = preset.stabilization;
        true
    }

    pub fn set_fill_tolerance(&mut self, tolerance: u8) {
        self.fill_tolerance = tolerance;
    }

    pub fn set_fill_reference(&mut self, reference: FillReference) {
        self.fill_reference = reference;
    }

    pub fn set_gradient_mode(&mut self, mode: GradientMode) {
        self.gradient_mode = mode;
    }

    /// Selects a paint layer as the stroke target. Groups are ignored.
    pub fn select_layer(&mut self, id: LayerId) -> bool {
        let paintable = self
            .document
            .layer(id)
            .is_some_and(|layer| layer.is_paint());
        if paintable {
            self.active_layer = Some(id);
        }
        paintable
    }

    fn effective_stroke_brush(&self, mode: StrokeMode) -> Brush {
        let alpha = match mode {
            StrokeMode::Paint => {
                let value = f32::from(self.color.a) * self.opacity.clamp(0.0, 1.0);
                value.round().clamp(0.0, 255.0) as u8
            }
            StrokeMode::Erase => (self.opacity.clamp(0.0, 1.0) * 255.0)
                .round()
                .clamp(0.0, 255.0) as u8,
        };
        let color = match mode {
            StrokeMode::Paint => Rgba8::new(self.color.r, self.color.g, self.color.b, alpha),
            StrokeMode::Erase => Rgba8::new(0, 0, 0, alpha),
        };
        Brush {
            color,
            radius: self.radius,
            spacing: self.spacing,
            hardness: self.hardness,
            flow: self.flow,
            pressure_curve: self.pressure_curve,
            tilt_enabled: self.tilt_enabled,
            tilt_strength: self.tilt_strength,
            stabilization: self.stabilization,
            stabilizer: self.stabilizer,
        }
    }

    fn require_idle(&self) -> Result<(), PaintError> {
        if self.gesture.is_some()
            || self.move_gesture.is_some()
            || self.transform.is_some()
            || self.floating.is_some()
        {
            Err(PaintError::Busy)
        } else {
            Ok(())
        }
    }

    fn ensure_active_layer(&mut self) -> Result<LayerId, PaintError> {
        if let Some(id) = self.active_layer
            && self
                .document
                .layer(id)
                .is_some_and(|layer| layer.is_paint())
        {
            return Ok(id);
        }
        let id = ensure_paint_layer(&mut self.document)?;
        self.active_layer = Some(id);
        Ok(id)
    }

    /// Starts one stroke gesture in document pixel space.
    ///
    /// One pointer-down..pointer-up gesture is one transaction/undo step.
    pub fn pointer_down(
        &mut self,
        x: f32,
        y: f32,
        pressure: f32,
    ) -> Result<StrokeUpdate, PaintError> {
        self.pointer_down_with_tilt(x, y, pressure, 0.0, 0.0)
    }

    /// Starts a stroke with pen tilt axes (`-1.0..=1.0`).
    pub fn pointer_down_with_tilt(
        &mut self,
        x: f32,
        y: f32,
        pressure: f32,
        tilt_x: f32,
        tilt_y: f32,
    ) -> Result<StrokeUpdate, PaintError> {
        self.pointer_down_with_tilt_mode(x, y, pressure, tilt_x, tilt_y, None)
    }

    /// Starts a stroke with an optional mode override (used for the pen's
    /// temporary eraser tip/button without changing the visible brush mode).
    pub fn pointer_down_with_tilt_mode(
        &mut self,
        x: f32,
        y: f32,
        pressure: f32,
        tilt_x: f32,
        tilt_y: f32,
        mode_override: Option<BrushMode>,
    ) -> Result<StrokeUpdate, PaintError> {
        if self.tool == Tool::Move {
            return self.begin_move_gesture(x, y);
        }
        let mode = match self.tool {
            Tool::Brush => match mode_override.unwrap_or(self.brush_mode) {
                BrushMode::Paint => StrokeMode::Paint,
                BrushMode::Erase => StrokeMode::Erase,
            },
            _ => return Ok(StrokeUpdate::default()),
        };
        if self.gesture.is_some()
            || self.move_gesture.is_some()
            || self.transform.is_some()
            || self.floating.is_some()
        {
            return Err(PaintError::Busy);
        }
        let layer = self.ensure_active_layer()?;
        let brush = self.effective_stroke_brush(mode);
        self.document.begin_transaction()?;
        let mut session = match StrokeSession::new(mode, &brush) {
            Ok(session) => session,
            Err(error) => {
                let _ = self.document.rollback_transaction();
                return Err(error.into());
            }
        };
        let sample = StrokeSample {
            x,
            y,
            pressure,
            tilt_x,
            tilt_y,
        };
        let result = session.begin(&mut self.document, layer, self.selection.as_ref(), sample);
        match result {
            Ok(result) => {
                let mut dirty_tiles = BTreeSet::new();
                dirty_tiles.extend(result.dirty_tiles);
                let dabs = result.dabs;
                self.gesture = Some(ActiveGesture {
                    layer,
                    session,
                    dirty_tiles,
                    dabs,
                });
                Ok(StrokeUpdate {
                    dirty_tiles: self
                        .gesture
                        .as_ref()
                        .map(|gesture| gesture.dirty_tiles.iter().copied().collect())
                        .unwrap_or_default(),
                    dabs,
                })
            }
            Err(error) => {
                let _ = self.document.rollback_transaction();
                Err(error.into())
            }
        }
    }

    /// Adds one sample to the active gesture and stamps only the new segment.
    pub fn pointer_move(
        &mut self,
        x: f32,
        y: f32,
        pressure: f32,
    ) -> Result<StrokeUpdate, PaintError> {
        self.pointer_move_with_tilt(x, y, pressure, 0.0, 0.0)
    }

    /// Adds one sample with pen tilt to the active gesture.
    pub fn pointer_move_with_tilt(
        &mut self,
        x: f32,
        y: f32,
        pressure: f32,
        tilt_x: f32,
        tilt_y: f32,
    ) -> Result<StrokeUpdate, PaintError> {
        if self.move_gesture.is_some() {
            return self.update_move_gesture(x, y);
        }
        if self.gesture.is_none() {
            return Ok(StrokeUpdate::default());
        }
        let sample = StrokeSample {
            x,
            y,
            pressure,
            tilt_x,
            tilt_y,
        };
        let selection = self.selection.as_ref();
        let mut gesture = self.gesture.take().expect("checked");
        let result = gesture
            .session
            .push(&mut self.document, gesture.layer, selection, sample);
        match result {
            Ok(result) => {
                gesture
                    .dirty_tiles
                    .extend(result.dirty_tiles.iter().copied());
                gesture.dabs = gesture.session.total_dabs();
                let update = StrokeUpdate {
                    dirty_tiles: result.dirty_tiles,
                    dabs: gesture.dabs,
                };
                self.gesture = Some(gesture);
                Ok(update)
            }
            Err(error) => {
                let _ = self.document.rollback_transaction();
                self.gesture = None;
                Err(error.into())
            }
        }
    }

    /// Ends the gesture, committing one undo transaction when pixels changed.
    pub fn pointer_up(
        &mut self,
        x: f32,
        y: f32,
        pressure: f32,
    ) -> Result<StrokeUpdate, PaintError> {
        self.pointer_up_with_tilt(x, y, pressure, 0.0, 0.0)
    }

    /// Ends the gesture with a final tilt-aware sample.
    pub fn pointer_up_with_tilt(
        &mut self,
        x: f32,
        y: f32,
        pressure: f32,
        tilt_x: f32,
        tilt_y: f32,
    ) -> Result<StrokeUpdate, PaintError> {
        if self.move_gesture.is_some() {
            return self.finish_move_gesture(x, y);
        }
        if self.gesture.is_none() {
            return Ok(StrokeUpdate::default());
        }
        let sample = StrokeSample {
            x,
            y,
            pressure,
            tilt_x,
            tilt_y,
        };
        let selection = self.selection.as_ref();
        let mut gesture = self.gesture.take().expect("checked");
        let mut failed = None;
        if let Err(error) =
            gesture
                .session
                .push(&mut self.document, gesture.layer, selection, sample)
        {
            failed = Some(error);
        }
        if failed.is_none() {
            match gesture
                .session
                .finish(&mut self.document, gesture.layer, selection)
            {
                Ok(result) => {
                    gesture.dirty_tiles.extend(result.dirty_tiles);
                }
                Err(error) => failed = Some(error),
            }
        }
        if let Some(error) = failed {
            let _ = self.document.rollback_transaction();
            return Err(error.into());
        }
        gesture.dabs = gesture.session.total_dabs();
        if gesture.dirty_tiles.is_empty() {
            if self.document.is_in_transaction() {
                let _ = self.document.rollback_transaction();
            }
            return Ok(StrokeUpdate::default());
        }
        if let Err(error) = self.document.commit_transaction() {
            let _ = self.document.rollback_transaction();
            return Err(error.into());
        }
        self.dirty = true;
        Ok(StrokeUpdate {
            dirty_tiles: gesture.dirty_tiles.into_iter().collect(),
            dabs: gesture.dabs,
        })
    }

    /// Cancels the active gesture and rolls its transaction back.
    ///
    /// The returned dirty tiles are every tile previewed during the gesture
    /// and must be refreshed to remove the cancelled stroke from the canvas.
    pub fn pointer_cancel(&mut self) -> Result<StrokeUpdate, PaintError> {
        if let Some(mut move_gesture) = self.move_gesture.take() {
            if move_gesture.floating {
                if let Some(floating) = self.floating.as_mut() {
                    floating.dx = move_gesture.base_dx;
                    floating.dy = move_gesture.base_dy;
                }
                let dirty = self.render_floating_preview()?;
                move_gesture.dirty_tiles.extend(dirty);
            } else if self.document.is_in_transaction() {
                self.document.rollback_transaction()?;
            }
            return Ok(StrokeUpdate {
                dirty_tiles: move_gesture.dirty_tiles.into_iter().collect(),
                dabs: 0,
            });
        }
        let dirty_tiles = self
            .gesture
            .as_ref()
            .map(|gesture| gesture.dirty_tiles.iter().copied().collect())
            .unwrap_or_default();
        if self.document.is_in_transaction() {
            self.document.rollback_transaction()?;
        }
        self.gesture = None;
        Ok(StrokeUpdate {
            dirty_tiles,
            dabs: 0,
        })
    }

    #[must_use]
    pub fn can_undo(&self) -> bool {
        self.gesture.is_none() && self.document.can_undo()
    }

    #[must_use]
    pub fn can_redo(&self) -> bool {
        self.gesture.is_none() && self.document.can_redo()
    }

    pub fn undo(&mut self) -> Result<(), PaintError> {
        self.require_idle()?;
        self.document.undo()?;
        self.reconcile_active_layer();
        self.dirty = true;
        Ok(())
    }

    pub fn redo(&mut self) -> Result<(), PaintError> {
        self.require_idle()?;
        self.document.redo()?;
        self.reconcile_active_layer();
        self.dirty = true;
        Ok(())
    }

    fn reconcile_active_layer(&mut self) {
        let still_valid = self
            .active_layer
            .and_then(|id| self.document.layer(id))
            .is_some_and(|layer| layer.is_paint());
        if !still_valid {
            self.active_layer = first_paint_layer(&self.document);
        }
    }

    /// Adds a new paint layer at the top of the root and selects it.
    pub fn add_layer(&mut self) -> Result<LayerId, PaintError> {
        self.require_idle()?;
        let name = next_layer_name(
            &self.document,
            self.document.width(),
            self.document.height(),
        );
        let id = self.document.edit(|d| d.create_paint_layer(name, None))?;
        self.active_layer = Some(id);
        self.dirty = true;
        Ok(id)
    }

    /// Duplicates layer `id` above itself and selects the copy.
    pub fn duplicate_layer(&mut self, id: LayerId) -> Result<LayerId, PaintError> {
        self.require_idle()?;
        let new_id = self.document.edit(|d| d.duplicate_layer(id))?;
        self.active_layer = Some(new_id);
        self.dirty = true;
        Ok(new_id)
    }

    /// Merges paint layer `id` into the paint layer below it and selects the
    /// surviving layer.
    pub fn merge_layer_down(&mut self, id: LayerId) -> Result<LayerId, PaintError> {
        self.require_idle()?;
        let below = self.document.edit(|d| d.merge_layer_down(id))?;
        if self.active_layer == Some(id) {
            self.active_layer = Some(below);
        }
        self.reconcile_active_layer();
        self.dirty = true;
        Ok(below)
    }

    /// Wraps layer `id` in a new group and returns the group's ID.
    pub fn group_layer(&mut self, id: LayerId) -> Result<LayerId, PaintError> {
        self.require_idle()?;
        let group = self.document.edit(|d| d.group_layer(id))?;
        self.dirty = true;
        Ok(group)
    }

    /// Removes layer `id` (and its subtree). Refuses to remove the last layer.
    pub fn remove_layer(&mut self, id: LayerId) -> Result<bool, PaintError> {
        self.require_idle()?;
        if self.document.layer_count() <= 1 {
            return Ok(false);
        }
        self.document.edit(|d| d.remove_layer(id))?;
        if self.active_layer == Some(id) {
            self.active_layer = None;
        }
        self.reconcile_active_layer();
        self.dirty = true;
        Ok(true)
    }

    /// Moves `source` directly above or below `target` in `target`'s parent.
    pub fn move_layer_relative(
        &mut self,
        source: LayerId,
        target: LayerId,
        after: bool,
    ) -> Result<bool, PaintError> {
        self.require_idle()?;
        let moved = self
            .document
            .edit(|d| d.move_layer_relative(source, target, after))?;
        if moved {
            self.dirty = true;
        }
        Ok(moved)
    }

    /// Moves `source` into the top of `group`.
    pub fn move_layer_into_group(
        &mut self,
        source: LayerId,
        group: LayerId,
    ) -> Result<bool, PaintError> {
        self.require_idle()?;
        let moved = self
            .document
            .edit(|d| d.move_layer_into_group(source, group))?;
        if moved {
            self.dirty = true;
        }
        Ok(moved)
    }

    /// Toggles or sets layer visibility as one undoable document transaction.
    pub fn set_layer_visible(&mut self, id: LayerId, visible: bool) -> Result<bool, PaintError> {
        self.require_idle()?;
        let Some(layer) = self.document.layer(id) else {
            return Err(DocumentError::LayerNotFound(id).into());
        };
        if layer.visible() == visible {
            return Ok(false);
        }
        self.document.edit(|d| d.set_layer_visible(id, visible))?;
        self.dirty = true;
        Ok(true)
    }

    pub fn set_layer_opacity(&mut self, id: LayerId, opacity: u8) -> Result<bool, PaintError> {
        self.require_idle()?;
        let Some(layer) = self.document.layer(id) else {
            return Err(DocumentError::LayerNotFound(id).into());
        };
        if layer.opacity() == opacity {
            return Ok(false);
        }
        self.document.edit(|d| d.set_layer_opacity(id, opacity))?;
        self.dirty = true;
        Ok(true)
    }

    pub fn set_layer_blend_mode(
        &mut self,
        id: LayerId,
        mode: BlendMode,
    ) -> Result<bool, PaintError> {
        self.require_idle()?;
        let Some(layer) = self.document.layer(id) else {
            return Err(DocumentError::LayerNotFound(id).into());
        };
        if layer.blend_mode() == mode {
            return Ok(false);
        }
        self.document.edit(|d| d.set_layer_blend_mode(id, mode))?;
        self.dirty = true;
        Ok(true)
    }

    pub fn set_layer_alpha_lock(&mut self, id: LayerId, locked: bool) -> Result<bool, PaintError> {
        self.require_idle()?;
        let Some(layer) = self.document.layer(id) else {
            return Err(DocumentError::LayerNotFound(id).into());
        };
        if layer.alpha_lock() == locked {
            return Ok(false);
        }
        self.document.edit(|d| d.set_layer_alpha_lock(id, locked))?;
        self.dirty = true;
        Ok(true)
    }

    pub fn set_layer_clipping(&mut self, id: LayerId, clipping: bool) -> Result<bool, PaintError> {
        self.require_idle()?;
        let Some(layer) = self.document.layer(id) else {
            return Err(DocumentError::LayerNotFound(id).into());
        };
        if layer.clipping() == clipping {
            return Ok(false);
        }
        self.document.edit(|d| d.set_layer_clipping(id, clipping))?;
        self.dirty = true;
        Ok(true)
    }

    /// Commits editable image effects inside one undo transaction.
    pub fn set_image_effects(&mut self, effects: ImageEffects) -> Result<bool, PaintError> {
        self.require_idle()?;
        let clamped = effects.clamped();
        if self.document.image_effects() == clamped {
            return Ok(false);
        }
        self.document.edit(|d| d.set_image_effects(clamped))?;
        self.dirty = true;
        Ok(true)
    }

    /// Sets a rectangular selection from two document-space corners.
    pub fn set_selection_rect(&mut self, x0: f32, y0: f32, x1: f32, y1: f32) -> bool {
        let width = self.document.width();
        let height = self.document.height();
        let mask = SelectionMask::from_rect(width, height, x0, y0, x1, y1);
        if mask.is_empty() {
            self.clear_selection();
            return false;
        }
        let (nx0, nx1) = if x0 <= x1 { (x0, x1) } else { (x1, x0) };
        let (ny0, ny1) = if y0 <= y1 { (y0, y1) } else { (y1, y0) };
        self.selection_shape = Some(SelectionShape::Rect {
            x0: nx0,
            y0: ny0,
            x1: nx1,
            y1: ny1,
        });
        self.selection = Some(mask);
        true
    }

    /// Sets a freehand polygon selection in document-space points.
    pub fn set_selection_polygon(&mut self, points: &[(f32, f32)]) -> bool {
        if points.len() < 3 || points.iter().any(|(x, y)| !x.is_finite() || !y.is_finite()) {
            self.clear_selection();
            return false;
        }
        let width = self.document.width();
        let height = self.document.height();
        let mask = SelectionMask::from_polygon(width, height, points);
        if mask.is_empty() {
            self.clear_selection();
            return false;
        }
        self.selection_shape = Some(SelectionShape::Polygon(points.to_vec()));
        self.selection = Some(mask);
        true
    }

    pub fn clear_selection(&mut self) -> bool {
        let had = self.selection.is_some() || self.selection_shape.is_some();
        self.selection = None;
        self.selection_shape = None;
        had
    }

    fn crop_selection(&self) -> Option<SelectionClipboard> {
        let mask = self.selection.as_ref()?;
        if mask.is_empty() {
            return None;
        }
        let (x0, y0, x1, y1) = mask.bounds()?;
        let layer = self.active_layer?;
        let paint = self.document.layer(layer).is_some_and(|layer| layer.is_paint());
        if !paint {
            return None;
        }
        let width = x1 - x0;
        let height = y1 - y0;
        let mut pixels = Vec::with_capacity((width as usize).saturating_mul(height as usize));
        for y in y0..y1 {
            for x in x0..x1 {
                if mask.contains(x, y) {
                    pixels.push(self.document.pixel(layer, x, y).unwrap_or(Rgba8::TRANSPARENT));
                } else {
                    pixels.push(Rgba8::TRANSPARENT);
                }
            }
        }
        Some(SelectionClipboard {
            width,
            height,
            origin_x: x0,
            origin_y: y0,
            pixels,
        })
    }

    /// Copies the active selection from the active layer into the in-memory
    /// clipboard. Returns `None` (a no-op) when the selection is empty.
    pub fn copy_selection(&mut self) -> Option<SelectionClipboard> {
        let clipboard = self.crop_selection()?;
        self.clipboard = Some(clipboard.clone());
        Some(clipboard)
    }

    /// Copies the active selection and clears its pixels from the active layer
    /// in one undoable transaction. Leaves the source empty.
    pub fn cut_selection(&mut self) -> Result<bool, PaintError> {
        self.require_idle()?;
        let Some(clipboard) = self.crop_selection() else {
            return Ok(false);
        };
        self.clipboard = Some(clipboard);
        let layer = self.ensure_active_layer()?;
        if self.document.layer(layer).is_some_and(|layer| layer.alpha_lock()) {
            return Ok(true);
        }
        let mask = self.selection.clone();
        let dirty: Vec<TileCoord> = self.document.edit(|d| {
            let grid = d.paint_tiles_mut(layer)?;
            let mut dirty = BTreeSet::new();
            if let Some(mask) = &mask
                && let Some((x0, y0, x1, y1)) = mask.bounds()
            {
                for y in y0..y1 {
                    for x in x0..x1 {
                        if !mask.contains(x, y) || grid.pixel(x, y) == Rgba8::TRANSPARENT {
                            continue;
                        }
                        let coord = TileCoord::from_pixel(x, y);
                        grid.tile_mut_or_insert(coord)
                            .set(x % TILE_SIZE, y % TILE_SIZE, Rgba8::TRANSPARENT);
                        dirty.insert(coord);
                    }
                }
                for &coord in &dirty {
                    if grid.tile(coord).is_some_and(|tile| tile.is_empty()) {
                        grid.remove_tile(coord);
                    }
                }
            }
            Ok(dirty.into_iter().collect())
        })?;
        if !dirty.is_empty() {
            self.dirty = true;
        }
        Ok(true)
    }

    /// Pastes the in-memory clipboard as a floating selection above the active
    /// layer, offset deterministically by [`PASTE_OFFSET`]. No-op without a
    /// prior copy.
    pub fn paste_selection(&mut self) -> Result<bool, PaintError> {
        self.require_idle()?;
        let Some(clipboard) = self.clipboard.clone() else {
            return Ok(false);
        };
        if clipboard.width == 0 || clipboard.height == 0 {
            return Ok(false);
        }
        let layer = self.ensure_active_layer()?;
        let doc_width = self.document.width() as i32;
        let doc_height = self.document.height() as i32;
        let max_x = (doc_width - clipboard.width as i32).max(0);
        let max_y = (doc_height - clipboard.height as i32).max(0);
        let origin_x = (clipboard.origin_x as i32 + PASTE_OFFSET).clamp(0, max_x);
        let origin_y = (clipboard.origin_y as i32 + PASTE_OFFSET).clamp(0, max_y);
        self.begin_floating(layer, &clipboard, origin_x, origin_y, false)?;
        Ok(true)
    }

    /// Lifts a duplicate of the active selection into a floating selection
    /// above the active layer, clearing the lifted pixels from the layer
    /// underneath until the floating selection is committed or cancelled.
    pub fn duplicate_selection(&mut self) -> Result<bool, PaintError> {
        self.require_idle()?;
        let Some(clipboard) = self.crop_selection() else {
            return Ok(false);
        };
        let layer = self.ensure_active_layer()?;
        let origin_x = clipboard.origin_x as i32;
        let origin_y = clipboard.origin_y as i32;
        self.begin_floating(layer, &clipboard, origin_x, origin_y, true)?;
        Ok(true)
    }

    fn begin_floating(
        &mut self,
        layer: LayerId,
        clipboard: &SelectionClipboard,
        origin_x: i32,
        origin_y: i32,
        lift: bool,
    ) -> Result<(), PaintError> {
        self.require_idle()?;
        self.document.begin_transaction()?;
        let baseline = match self.document.paint_tiles(layer) {
            Ok(grid) => grid.clone(),
            Err(error) => {
                let _ = self.document.rollback_transaction();
                return Err(error.into());
            }
        };
        let mut underlay = baseline.clone();
        if lift && !self.document.layer(layer).is_some_and(|layer| layer.alpha_lock()) {
            let mut touched = BTreeSet::new();
            for cy in 0..clipboard.height {
                for cx in 0..clipboard.width {
                    let pixel =
                        clipboard.pixels[(cy as usize) * (clipboard.width as usize) + cx as usize];
                    if pixel.a == 0 {
                        continue;
                    }
                    let dx = origin_x + cx as i32;
                    let dy = origin_y + cy as i32;
                    if dx < 0 || dy < 0 {
                        continue;
                    }
                    let x = dx as u32;
                    let y = dy as u32;
                    if x >= self.document.width() || y >= self.document.height() {
                        continue;
                    }
                    if underlay.pixel(x, y) == Rgba8::TRANSPARENT {
                        continue;
                    }
                    let coord = TileCoord::from_pixel(x, y);
                    underlay
                        .tile_mut_or_insert(coord)
                        .set(x % TILE_SIZE, y % TILE_SIZE, Rgba8::TRANSPARENT);
                    touched.insert(coord);
                }
            }
            for coord in touched {
                if underlay.tile(coord).is_some_and(|tile| tile.is_empty()) {
                    underlay.remove_tile(coord);
                }
            }
        }
        self.floating = Some(FloatingSelection {
            layer,
            baseline,
            underlay,
            pixels: clipboard.pixels.clone(),
            width: clipboard.width,
            height: clipboard.height,
            origin_x,
            origin_y,
            dx: 0.0,
            dy: 0.0,
            scale: 1.0,
            angle: 0.0,
        });
        if let Err(error) = self.render_floating_preview() {
            self.floating = None;
            let _ = self.document.rollback_transaction();
            return Err(error);
        }
        Ok(())
    }

    fn render_floating_preview(&mut self) -> Result<Vec<TileCoord>, PaintError> {
        let Some(layer) = self.floating.as_ref().map(|floating| floating.layer) else {
            return Ok(Vec::new());
        };
        let old = self.document.paint_tiles(layer)?.clone();
        let doc_width = self.document.width();
        let doc_height = self.document.height();
        let alpha_lock = self.document.layer(layer).is_some_and(|layer| layer.alpha_lock());
        let preview = {
            let floating = self.floating.as_ref().expect("checked");
            let mut preview = floating.underlay.clone();
            let scale = floating.scale.clamp(0.01, 64.0);
            let radians = floating.angle.to_radians();
            let (sin_a, cos_a) = radians.sin_cos();
            let center_x = floating.origin_x as f32 + floating.width as f32 / 2.0;
            let center_y = floating.origin_y as f32 + floating.height as f32 / 2.0;
            let inv_scale = 1.0 / scale;
            let mut min_x = f32::INFINITY;
            let mut min_y = f32::INFINITY;
            let mut max_x = f32::NEG_INFINITY;
            let mut max_y = f32::NEG_INFINITY;
            let right = floating.origin_x as f32 + floating.width as f32;
            let bottom = floating.origin_y as f32 + floating.height as f32;
            for (px, py) in [
                (floating.origin_x as f32, floating.origin_y as f32),
                (right, floating.origin_y as f32),
                (right, bottom),
                (floating.origin_x as f32, bottom),
            ] {
                let u = (px - center_x) * scale;
                let v = (py - center_y) * scale;
                let tx = u * cos_a - v * sin_a + center_x + floating.dx;
                let ty = u * sin_a + v * cos_a + center_y + floating.dy;
                min_x = min_x.min(tx);
                min_y = min_y.min(ty);
                max_x = max_x.max(tx);
                max_y = max_y.max(ty);
            }
            let start_x = (min_x.floor() as i32 - 1).max(0) as u32;
            let start_y = (min_y.floor() as i32 - 1).max(0) as u32;
            let end_x = ((max_x.ceil() as i32 + 1).max(0) as u32).min(doc_width);
            let end_y = ((max_y.ceil() as i32 + 1).max(0) as u32).min(doc_height);
            for y in start_y..end_y {
                for x in start_x..end_x {
                    let mx = x as f32 + 0.5 - center_x - floating.dx;
                    let my = y as f32 + 0.5 - center_y - floating.dy;
                    let rx = (mx * cos_a + my * sin_a) * inv_scale + center_x;
                    let ry = (-mx * sin_a + my * cos_a) * inv_scale + center_y;
                    let fx = rx - floating.origin_x as f32;
                    let fy = ry - floating.origin_y as f32;
                    if fx < 0.0
                        || fy < 0.0
                        || fx > floating.width as f32
                        || fy > floating.height as f32
                    {
                        continue;
                    }
                    let src = sample_buffer_bilinear(
                        &floating.pixels,
                        floating.width,
                        floating.height,
                        fx,
                        fy,
                    );
                    if src.a == 0 {
                        continue;
                    }
                    let dst = preview.pixel(x, y);
                    let out = if alpha_lock {
                        if dst.a == 0 {
                            continue;
                        }
                        let blended = src.over(dst);
                        Rgba8::new(blended.r, blended.g, blended.b, dst.a)
                    } else {
                        src.over(dst)
                    };
                    if out != dst {
                        preview
                            .tile_mut_or_insert(TileCoord::from_pixel(x, y))
                            .set(x % TILE_SIZE, y % TILE_SIZE, out);
                    }
                }
            }
            preview
        };
        self.document.replace_paint_tiles(layer, preview)?;
        Ok(diff_tile_coords(&old, self.document.paint_tiles(layer)?))
    }

    /// Commits the floating selection into the active layer as one undo step.
    /// Returns `false` without creating history when the preview is identical
    /// to the pre-lift pixels (an identity transform).
    pub fn commit_floating_selection(&mut self) -> Result<bool, PaintError> {
        if self.gesture.is_some() || self.move_gesture.is_some() || self.transform.is_some() {
            return Err(PaintError::Busy);
        }
        let Some(floating) = self.floating.take() else {
            return Ok(false);
        };
        let current = self.document.paint_tiles(floating.layer)?.clone();
        if grids_equal(&current, &floating.baseline) {
            if self.document.is_in_transaction() {
                self.document.rollback_transaction()?;
            }
            return Ok(false);
        }
        self.document.commit_transaction()?;
        self.dirty = true;
        Ok(true)
    }

    /// Cancels the floating selection and restores the pre-lift pixels.
    pub fn cancel_floating_selection(&mut self) -> Result<bool, PaintError> {
        if self.gesture.is_some() || self.move_gesture.is_some() {
            return Err(PaintError::Busy);
        }
        let Some(_floating) = self.floating.take() else {
            return Ok(false);
        };
        if self.document.is_in_transaction() {
            self.document.rollback_transaction()?;
        }
        Ok(true)
    }

    /// Adds a polygon-lasso vertex. Returns `true` when the polygon closes into
    /// a selection (click on the first vertex, or double-click).
    pub fn polygon_lasso_click(&mut self, x: f32, y: f32, double_click: bool) -> bool {
        if !x.is_finite() || !y.is_finite() {
            return false;
        }
        if self.polygon_lasso.is_empty() {
            self.polygon_lasso.push((x, y));
            return false;
        }
        if double_click {
            if self.polygon_lasso.len() == 2 {
                let last = *self.polygon_lasso.last().expect("checked");
                if (last.0 - x).abs() > f32::EPSILON || (last.1 - y).abs() > f32::EPSILON {
                    self.polygon_lasso.push((x, y));
                }
            }
            if self.polygon_lasso.len() >= 3 {
                return self.close_polygon_lasso();
            }
            return false;
        }
        if self.polygon_lasso.len() >= 3 {
            let (first_x, first_y) = self.polygon_lasso[0];
            let dx = x - first_x;
            let dy = y - first_y;
            if dx * dx + dy * dy <= POLYGON_LASSO_CLOSE_RADIUS * POLYGON_LASSO_CLOSE_RADIUS {
                return self.close_polygon_lasso();
            }
        }
        self.polygon_lasso.push((x, y));
        false
    }

    /// Double-click completion for the polygon lasso.
    pub fn polygon_lasso_double_click(&mut self, x: f32, y: f32) -> bool {
        self.polygon_lasso_click(x, y, true)
    }

    /// Enter completion for the polygon lasso.
    pub fn polygon_lasso_enter(&mut self) -> bool {
        if self.polygon_lasso.len() >= 3 {
            self.close_polygon_lasso()
        } else {
            self.polygon_lasso.clear();
            false
        }
    }

    /// Esc cancellation for the polygon lasso.
    pub fn polygon_lasso_escape(&mut self) -> bool {
        if self.polygon_lasso.is_empty() {
            false
        } else {
            self.polygon_lasso.clear();
            true
        }
    }

    fn close_polygon_lasso(&mut self) -> bool {
        let points = std::mem::take(&mut self.polygon_lasso);
        if points.len() < 3 {
            return false;
        }
        self.set_selection_polygon(&points)
    }

    /// Auto-catches the contiguous visible region at `(x, y)` within the
    /// current fill tolerance and builds a selection mask from its traced
    /// contour. Samples the visible composite of all layers.
    pub fn auto_catch_selection(&mut self, x: f32, y: f32) -> Result<bool, PaintError> {
        Ok(self.auto_catch_selection_detailed(x, y)?.is_some())
    }

    /// Same as [`Self::auto_catch_selection`], returning the bounded trace
    /// statistics (visited pixels, iterations and truncation flag).
    pub fn auto_catch_selection_detailed(
        &mut self,
        x: f32,
        y: f32,
    ) -> Result<Option<AutoCatchResult>, PaintError> {
        self.require_idle()?;
        if !x.is_finite() || !y.is_finite() || x < 0.0 || y < 0.0 {
            return Ok(None);
        }
        let width = self.document.width();
        let height = self.document.height();
        let seed_x = x.floor() as u32;
        let seed_y = y.floor() as u32;
        if seed_x >= width || seed_y >= height {
            return Ok(None);
        }
        let tolerance = self.fill_tolerance;
        let document = &self.document;
        let mut cache: HashMap<TileCoord, Vec<Rgba8>> = HashMap::new();
        let result = auto_catch_region(
            width,
            height,
            seed_x,
            seed_y,
            tolerance,
            AUTO_CATCH_MAX_VISITED_PIXELS,
            AUTO_CATCH_MAX_ITERATIONS,
            |px, py| {
                let coord = TileCoord::from_pixel(px, py);
                let x0 = u32::from(coord.tx) * TILE_SIZE;
                let y0 = u32::from(coord.ty) * TILE_SIZE;
                let tile_width = TILE_SIZE.min(width - x0);
                let tile_height = TILE_SIZE.min(height - y0);
                let tile = cache.entry(coord).or_insert_with(|| {
                    composite_region(document, x0, y0, tile_width, tile_height)
                        .unwrap_or_default()
                });
                tile[((py - y0) as usize) * (tile_width as usize) + (px - x0) as usize]
            },
        );
        if result.mask.is_empty() {
            self.clear_selection();
            return Ok(None);
        }
        let contour = result
            .contours
            .iter()
            .max_by_key(|loop_points| loop_points.len())
            .cloned();
        self.selection_shape = contour
            .filter(|loop_points| loop_points.len() >= 3)
            .map(SelectionShape::Polygon);
        self.selection = Some(result.mask.clone());
        Ok(Some(result))
    }

    fn begin_move_gesture(&mut self, x: f32, y: f32) -> Result<StrokeUpdate, PaintError> {
        if self.gesture.is_some() || self.move_gesture.is_some() || self.transform.is_some() {
            return Err(PaintError::Busy);
        }
        if !x.is_finite() || !y.is_finite() {
            return Ok(StrokeUpdate::default());
        }
        if let Some(floating) = self.floating.as_ref() {
            let base_dx = floating.dx;
            let base_dy = floating.dy;
            let layer = floating.layer;
            self.move_gesture = Some(MoveGesture {
                layer,
                floating: true,
                start_x: x,
                start_y: y,
                base_dx,
                base_dy,
                baseline: None,
                selection: None,
                dirty_tiles: BTreeSet::new(),
            });
            return Ok(StrokeUpdate::default());
        }
        let layer = self.ensure_active_layer()?;
        if self.document.layer(layer).is_some_and(|layer| layer.alpha_lock()) {
            return Ok(StrokeUpdate::default());
        }
        let baseline = match self.document.paint_tiles(layer) {
            Ok(grid) => grid.clone(),
            Err(error) => return Err(error.into()),
        };
        self.document.begin_transaction()?;
        self.move_gesture = Some(MoveGesture {
            layer,
            floating: false,
            start_x: x,
            start_y: y,
            base_dx: 0.0,
            base_dy: 0.0,
            baseline: Some(baseline),
            selection: self.selection.clone(),
            dirty_tiles: BTreeSet::new(),
        });
        Ok(StrokeUpdate::default())
    }

    fn update_move_gesture(&mut self, x: f32, y: f32) -> Result<StrokeUpdate, PaintError> {
        if !x.is_finite() || !y.is_finite() {
            return Ok(StrokeUpdate::default());
        }
        let (floating, dx, dy) = {
            let Some(gesture) = self.move_gesture.as_ref() else {
                return Ok(StrokeUpdate::default());
            };
            let dx = if gesture.floating {
                gesture.base_dx + (x - gesture.start_x)
            } else {
                x - gesture.start_x
            };
            let dy = if gesture.floating {
                gesture.base_dy + (y - gesture.start_y)
            } else {
                y - gesture.start_y
            };
            (gesture.floating, dx, dy)
        };
        let dirty = if floating {
            if let Some(selection) = self.floating.as_mut() {
                selection.dx = dx;
                selection.dy = dy;
            }
            self.render_floating_preview()?
        } else {
            self.render_layer_move(dx, dy)?
        };
        if let Some(gesture) = self.move_gesture.as_mut() {
            gesture.dirty_tiles.extend(dirty.iter().copied());
        }
        Ok(StrokeUpdate {
            dirty_tiles: dirty,
            dabs: 0,
        })
    }

    fn render_layer_move(&mut self, dx: f32, dy: f32) -> Result<Vec<TileCoord>, PaintError> {
        let (layer, baseline, selection) = {
            let Some(gesture) = self.move_gesture.as_ref() else {
                return Ok(Vec::new());
            };
            let Some(baseline) = gesture.baseline.as_ref() else {
                return Ok(Vec::new());
            };
            (gesture.layer, baseline.clone(), gesture.selection.clone())
        };
        let width = self.document.width();
        let height = self.document.height();
        let old = self.document.paint_tiles(layer)?.clone();
        let mut lifted = TileGrid::new();
        let mut underlay = baseline.clone();
        if let Some(mask) = &selection {
            if let Some((x0, y0, x1, y1)) = mask.bounds() {
                let mut touched = BTreeSet::new();
                for y in y0..y1 {
                    for x in x0..x1 {
                        if !mask.contains(x, y) {
                            continue;
                        }
                        let pixel = baseline.pixel(x, y);
                        if pixel.a == 0 {
                            continue;
                        }
                        lifted
                            .tile_mut_or_insert(TileCoord::from_pixel(x, y))
                            .set(x % TILE_SIZE, y % TILE_SIZE, pixel);
                        if underlay.pixel(x, y) != Rgba8::TRANSPARENT {
                            let coord = TileCoord::from_pixel(x, y);
                            underlay
                                .tile_mut_or_insert(coord)
                                .set(x % TILE_SIZE, y % TILE_SIZE, Rgba8::TRANSPARENT);
                            touched.insert(coord);
                        }
                    }
                }
                for coord in touched {
                    if underlay.tile(coord).is_some_and(|tile| tile.is_empty()) {
                        underlay.remove_tile(coord);
                    }
                }
            }
        } else {
            lifted = baseline;
            underlay = TileGrid::new();
        }
        let moved = transform_grid(&lifted, width, height, dx, dy, 1.0, 0.0);
        let mut preview = underlay;
        for coord in moved.sorted_coords() {
            let Some(tile) = moved.tile(coord) else {
                continue;
            };
            let tx = u32::from(coord.tx) * TILE_SIZE;
            let ty = u32::from(coord.ty) * TILE_SIZE;
            let tile_w = TILE_SIZE.min(width.saturating_sub(tx));
            let tile_h = TILE_SIZE.min(height.saturating_sub(ty));
            for ly in 0..tile_h {
                for lx in 0..tile_w {
                    let src = tile.get(lx, ly);
                    if src.a == 0 {
                        continue;
                    }
                    let x = tx + lx;
                    let y = ty + ly;
                    let dst = preview.pixel(x, y);
                    let out = src.over(dst);
                    if out != dst {
                        preview
                            .tile_mut_or_insert(TileCoord::from_pixel(x, y))
                            .set(x % TILE_SIZE, y % TILE_SIZE, out);
                    }
                }
            }
        }
        self.document.replace_paint_tiles(layer, preview)?;
        Ok(diff_tile_coords(&old, self.document.paint_tiles(layer)?))
    }

    fn finish_move_gesture(&mut self, x: f32, y: f32) -> Result<StrokeUpdate, PaintError> {
        let update = self.update_move_gesture(x, y)?;
        let Some(gesture) = self.move_gesture.take() else {
            return Ok(StrokeUpdate::default());
        };
        if gesture.floating {
            return Ok(StrokeUpdate {
                dirty_tiles: gesture.dirty_tiles.into_iter().collect(),
                dabs: 0,
            });
        }
        if gesture.dirty_tiles.is_empty() {
            if self.document.is_in_transaction() {
                let _ = self.document.rollback_transaction();
            }
            return Ok(StrokeUpdate::default());
        }
        if let Err(error) = self.document.commit_transaction() {
            let _ = self.document.rollback_transaction();
            return Err(error.into());
        }
        self.dirty = true;
        let mut dirty: BTreeSet<TileCoord> = gesture.dirty_tiles;
        dirty.extend(update.dirty_tiles);
        Ok(StrokeUpdate {
            dirty_tiles: dirty.into_iter().collect(),
            dabs: 0,
        })
    }

    /// Samples the visible composite at a document pixel (for the eyedropper).
    pub fn sample_color(&self, x: f32, y: f32) -> Result<Option<Rgba8>, PaintError> {
        if x < 0.0 || y < 0.0 {
            return Ok(None);
        }
        let px = x.floor() as u32;
        let py = y.floor() as u32;
        if px >= self.document.width() || py >= self.document.height() {
            return Ok(None);
        }
        let pixels = composite_region(&self.document, px, py, 1, 1)?;
        Ok(pixels.first().copied())
    }

    /// Picks a visible color and makes it the active paint color.
    pub fn pick_color_at(&mut self, x: f32, y: f32) -> Result<Option<Rgba8>, PaintError> {
        let Some(pixel) = self.sample_color(x, y)? else {
            return Ok(None);
        };
        if pixel.a == 0 {
            return Ok(None);
        }
        self.color = pixel;
        Ok(Some(pixel))
    }

    /// Flood-fills the contiguous similar region at `(x, y)`.
    pub fn fill_at(&mut self, x: f32, y: f32) -> Result<StrokeUpdate, PaintError> {
        self.require_idle()?;
        if x < 0.0 || y < 0.0 {
            return Ok(StrokeUpdate::default());
        }
        let width = self.document.width();
        let height = self.document.height();
        let sx = x.floor() as u32;
        let sy = y.floor() as u32;
        if sx >= width || sy >= height {
            return Ok(StrokeUpdate::default());
        }
        if let Some(mask) = &self.selection {
            if !mask.contains(sx, sy) {
                return Ok(StrokeUpdate::default());
            }
        }
        let layer = self.ensure_active_layer()?;
        let tolerance = self.fill_tolerance;
        let reference = self.fill_reference;
        let composite = match reference {
            FillReference::VisibleLayers => {
                Some(composite_region(&self.document, 0, 0, width, height)?)
            }
            FillReference::ActiveLayer => None,
        };
        let sample = |px: u32, py: u32| -> Rgba8 {
            match &composite {
                Some(buffer) => buffer[(py as usize) * (width as usize) + px as usize],
                None => self
                    .document
                    .pixel(layer, px, py)
                    .unwrap_or(Rgba8::TRANSPARENT),
            }
        };
        let target = sample(sx, sy);
        let total = (width as usize) * (height as usize);
        let mut visited = vec![false; total];
        let mut accepted = vec![false; total];
        let mut stack = vec![(sx, sy)];
        let mut region: Vec<(u32, u32)> = Vec::new();
        let selection = self.selection.as_ref();
        while let Some((px, py)) = stack.pop() {
            let index = (py as usize) * (width as usize) + px as usize;
            if visited[index] {
                continue;
            }
            visited[index] = true;
            if let Some(mask) = selection {
                if !mask.contains(px, py) {
                    continue;
                }
            }
            if channel_diff(sample(px, py), target) > tolerance {
                continue;
            }
            accepted[index] = true;
            region.push((px, py));
            if px > 0 {
                stack.push((px - 1, py));
            }
            if px + 1 < width {
                stack.push((px + 1, py));
            }
            if py > 0 {
                stack.push((px, py - 1));
            }
            if py + 1 < height {
                stack.push((px, py + 1));
            }
        }
        if region.is_empty() {
            return Ok(StrokeUpdate::default());
        }
        // Expand one pixel under partially transparent antialiased boundary
        // pixels so the fill layer has no halo beneath antialiased line art.
        if tolerance < 255 {
            let mut edge_fill = Vec::new();
            for &(px, py) in &region {
                let neighbors = [
                    (px.wrapping_sub(1), py),
                    (px + 1, py),
                    (px, py.wrapping_sub(1)),
                    (px, py + 1),
                ];
                for (nx, ny) in neighbors {
                    if nx >= width || ny >= height {
                        continue;
                    }
                    let nindex = (ny as usize) * (width as usize) + nx as usize;
                    if accepted[nindex] {
                        continue;
                    }
                    if let Some(mask) = selection {
                        if !mask.contains(nx, ny) {
                            continue;
                        }
                    }
                    let reference = sample(nx, ny);
                    if reference.a > 0 && reference.a < 255 {
                        accepted[nindex] = true;
                        edge_fill.push((nx, ny));
                    }
                }
            }
            region.extend(edge_fill);
        }
        let source = self.color;
        let alpha_lock = self
            .document
            .layer(layer)
            .is_some_and(|layer| layer.alpha_lock());
        let dirty: Vec<TileCoord> = self.document.edit(|d| {
            let grid = d.paint_tiles_mut(layer)?;
            let mut dirty = std::collections::BTreeSet::new();
            for (px, py) in region {
                let dst = grid.pixel(px, py);
                let out = if alpha_lock {
                    if dst.a == 0 {
                        continue;
                    }
                    let blended = source.over(dst);
                    Rgba8::new(blended.r, blended.g, blended.b, dst.a)
                } else {
                    source.over(dst)
                };
                if out != dst {
                    let coord = TileCoord::from_pixel(px, py);
                    grid.tile_mut_or_insert(coord)
                        .set(px % TILE_SIZE, py % TILE_SIZE, out);
                    dirty.insert(coord);
                }
            }
            Ok(dirty.into_iter().collect())
        })?;
        if !dirty.is_empty() {
            self.dirty = true;
        }
        Ok(StrokeUpdate {
            dirty_tiles: dirty,
            dabs: 0,
        })
    }

    /// Paints a linear or radial foreground-to-transparent gradient.
    pub fn apply_gradient(
        &mut self,
        start_x: f32,
        start_y: f32,
        end_x: f32,
        end_y: f32,
    ) -> Result<StrokeUpdate, PaintError> {
        self.require_idle()?;
        let layer = self.ensure_active_layer()?;
        let width = self.document.width();
        let height = self.document.height();
        let dx = end_x - start_x;
        let dy = end_y - start_y;
        let len_sq = dx * dx + dy * dy;
        let len = len_sq.sqrt();
        let mode = self.gradient_mode;
        let color = self.color;
        let selection = self.selection.clone();
        let alpha_lock = self
            .document
            .layer(layer)
            .is_some_and(|layer| layer.alpha_lock());
        let dirty: Vec<TileCoord> = self.document.edit(|d| {
            let grid = d.paint_tiles_mut(layer)?;
            let mut dirty = std::collections::BTreeSet::new();
            for py in 0..height {
                for px in 0..width {
                    if let Some(mask) = &selection {
                        if !mask.contains(px, py) {
                            continue;
                        }
                    }
                    let cx = px as f32 + 0.5;
                    let cy = py as f32 + 0.5;
                    let t = if len < 1.0e-4 {
                        1.0
                    } else {
                        match mode {
                            GradientMode::Linear => (((cx - start_x) * dx + (cy - start_y) * dy)
                                / len_sq)
                                .clamp(0.0, 1.0),
                            GradientMode::Radial => {
                                (((cx - start_x).powi(2) + (cy - start_y).powi(2)).sqrt() / len)
                                    .clamp(0.0, 1.0)
                            }
                        }
                    };
                    let alpha = (f32::from(color.a) * (1.0 - t)).round().clamp(0.0, 255.0) as u8;
                    if alpha == 0 {
                        continue;
                    }
                    let dst = grid.pixel(px, py);
                    let source = Rgba8::new(color.r, color.g, color.b, alpha);
                    let out = if alpha_lock {
                        if dst.a == 0 {
                            continue;
                        }
                        let blended = source.over(dst);
                        Rgba8::new(blended.r, blended.g, blended.b, dst.a)
                    } else {
                        source.over(dst)
                    };
                    if out != dst {
                        let coord = TileCoord::from_pixel(px, py);
                        grid.tile_mut_or_insert(coord)
                            .set(px % TILE_SIZE, py % TILE_SIZE, out);
                        dirty.insert(coord);
                    }
                }
            }
            Ok(dirty.into_iter().collect())
        })?;
        if !dirty.is_empty() {
            self.dirty = true;
        }
        Ok(StrokeUpdate {
            dirty_tiles: dirty,
            dabs: 0,
        })
    }

    /// Starts an interactive transform preview on the active paint layer.
    ///
    /// When a floating selection exists it is already the transform target;
    /// this is then a no-op that keeps the floating transaction open.
    pub fn begin_transform(&mut self) -> Result<(), PaintError> {
        if self.floating.is_some() {
            if self.gesture.is_some() || self.move_gesture.is_some() {
                return Err(PaintError::Busy);
            }
            return Ok(());
        }
        self.require_idle()?;
        let layer = self.ensure_active_layer()?;
        self.document.begin_transaction()?;
        let baseline = match self.document.paint_tiles(layer) {
            Ok(grid) => grid.clone(),
            Err(error) => {
                let _ = self.document.rollback_transaction();
                return Err(error.into());
            }
        };
        self.transform = Some(TransformGesture {
            layer,
            baseline,
            dx: 0.0,
            dy: 0.0,
            scale: 1.0,
            angle: 0.0,
        });
        Ok(())
    }

    /// Updates the live transform preview from the baseline tiles.
    pub fn update_transform(
        &mut self,
        dx: f32,
        dy: f32,
        scale: f32,
        angle: f32,
    ) -> Result<(), PaintError> {
        if !dx.is_finite() || !dy.is_finite() || !scale.is_finite() || !angle.is_finite() {
            return Err(PaintError::Busy);
        }
        if self.floating.is_some() {
            if self.gesture.is_some() || self.move_gesture.is_some() {
                return Err(PaintError::Busy);
            }
            if let Some(floating) = self.floating.as_mut() {
                floating.dx = dx;
                floating.dy = dy;
                floating.scale = scale.clamp(0.05, 16.0);
                floating.angle = angle.clamp(-360.0, 360.0);
            }
            self.render_floating_preview()?;
            return Ok(());
        }
        let (layer, baseline) = {
            let Some(transform) = self.transform.as_mut() else {
                return Err(PaintError::Busy);
            };
            transform.dx = dx;
            transform.dy = dy;
            transform.scale = scale.clamp(0.05, 16.0);
            transform.angle = angle.clamp(-360.0, 360.0);
            (transform.layer, transform.baseline.clone())
        };
        let transform = self.transform.as_ref().expect("checked");
        self.document.replace_transformed_tiles(
            layer,
            &baseline,
            transform.dx,
            transform.dy,
            transform.scale,
            transform.angle,
        )?;
        Ok(())
    }

    /// Current transform preview parameters `(dx, dy, scale, angle)`.
    pub fn transform_params(&self) -> Option<(f32, f32, f32, f32)> {
        if let Some(floating) = self.floating.as_ref() {
            return Some((floating.dx, floating.dy, floating.scale, floating.angle));
        }
        self.transform
            .as_ref()
            .map(|t| (t.dx, t.dy, t.scale, t.angle))
    }

    pub fn set_transform_scale(&mut self, scale: f32) -> Result<(), PaintError> {
        let Some(t) = self.transform.as_ref() else {
            return Ok(());
        };
        self.update_transform(t.dx, t.dy, scale, t.angle)
    }

    pub fn set_transform_angle(&mut self, angle: f32) -> Result<(), PaintError> {
        let Some(t) = self.transform.as_ref() else {
            return Ok(());
        };
        self.update_transform(t.dx, t.dy, t.scale, angle)
    }

    /// Commits the transform as one undo step. Identity transforms rollback.
    ///
    /// With a floating selection this commits the floating selection using the
    /// same pixel-change check as [`Self::commit_floating_selection`].
    pub fn apply_transform(&mut self) -> Result<bool, PaintError> {
        if self.floating.is_some() {
            return self.commit_floating_selection();
        }
        let Some(transform) = self.transform.take() else {
            return Ok(false);
        };
        let identity = transform.dx.abs() < 0.001
            && transform.dy.abs() < 0.001
            && (transform.scale - 1.0).abs() < 0.001
            && transform.angle.abs() < 0.001;
        if identity {
            if self.document.is_in_transaction() {
                self.document.rollback_transaction()?;
            }
            return Ok(false);
        }
        self.document.commit_transaction()?;
        self.dirty = true;
        Ok(true)
    }

    /// Cancels the active transform preview and restores the baseline layer.
    /// With a floating selection this cancels the floating selection.
    pub fn cancel_transform(&mut self) -> Result<bool, PaintError> {
        if self.floating.is_some() {
            return self.cancel_floating_selection();
        }
        let Some(_transform) = self.transform.take() else {
            return Ok(false);
        };
        if self.document.is_in_transaction() {
            self.document.rollback_transaction()?;
        }
        Ok(true)
    }

    /// Crops the document canvas in one undoable transaction.
    pub fn crop_document(
        &mut self,
        x: u32,
        y: u32,
        width: u32,
        height: u32,
    ) -> Result<(), PaintError> {
        self.require_idle()?;
        self.document.edit(|d| d.crop(x, y, width, height))?;
        self.clear_selection();
        self.dirty = true;
        self.reconcile_active_layer();
        Ok(())
    }

    /// Resizes the document image in one undoable transaction.
    pub fn resize_document(&mut self, width: u32, height: u32) -> Result<(), PaintError> {
        self.require_idle()?;
        self.document.edit(|d| d.resize(width, height))?;
        self.clear_selection();
        self.dirty = true;
        self.reconcile_active_layer();
        Ok(())
    }

    /// Exports with explicit dimensions, transparency and committed effects.
    pub fn export_png_to_with_options(
        &self,
        raw_path: &Path,
        options: ExportOptions,
    ) -> Result<PathBuf, PaintError> {
        self.require_idle()?;
        let target = resolve_png_path(raw_path)?;
        if let Some(source) = &self.source_image_path {
            if source.as_path() == target.as_path() {
                return Err(PaintError::Png(
                    "Refusing to overwrite the opened source image; choose another PNG name."
                        .to_owned(),
                ));
            }
        }
        png::export_document_png_with_options(&self.document, &target, options)?;
        Ok(target)
    }

    /// Saves to a native project destination atomically.
    ///
    /// On success the project path becomes the save target, the document is
    /// clean and the old recovery draft is discarded. On failure nothing
    /// changes: the document stays dirty and the recovery draft stays intact.
    pub fn save_project_to(&mut self, raw_path: &Path) -> Result<PathBuf, PaintError> {
        self.require_idle()?;
        let target = resolve_project_path(raw_path)?;
        storage::save_project(&target, &self.document)?;
        let _ = self.draft_store.remove(&self.draft_key);
        self.project_path = Some(target.clone());
        self.draft_key = draft_key_for_path(&target);
        self.dirty = false;
        Ok(target)
    }

    /// Exports the composited visible layers as a transparent PNG.
    ///
    /// Export never changes the native project path or dirty flag and refuses
    /// to overwrite the PNG a document was opened from.
    pub fn export_png_to(&self, raw_path: &Path) -> Result<PathBuf, PaintError> {
        self.require_idle()?;
        let target = resolve_png_path(raw_path)?;
        if let Some(source) = &self.source_image_path {
            if source.as_path() == target.as_path() {
                return Err(PaintError::Png(
                    "Refusing to overwrite the opened source image; choose another PNG name."
                        .to_owned(),
                ));
            }
        }
        png::export_document_png(&self.document, &target)?;
        Ok(target)
    }

    /// Writes the current document to its recovery draft.
    pub fn write_draft(&self) -> Result<crate::draft::DraftInfo, PaintError> {
        self.require_idle()?;
        Ok(self.draft_store.write(
            &self.draft_key,
            self.project_path.as_deref(),
            &self.document,
        )?)
    }

    /// Removes the current recovery draft, if any.
    pub fn clear_draft(&self) -> Result<bool, PaintError> {
        Ok(self.draft_store.remove(&self.draft_key)?)
    }
}

fn sample_buffer_bilinear(
    pixels: &[Rgba8],
    width: u32,
    height: u32,
    fx: f32,
    fy: f32,
) -> Rgba8 {
    if width == 0
        || height == 0
        || pixels.len() < (width as usize).saturating_mul(height as usize)
        || fx < 0.0
        || fy < 0.0
        || fx > width as f32
        || fy > height as f32
    {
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
            let p = pixels[(sy as usize) * (width as usize) + sx as usize];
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

fn diff_tile_coords(old: &TileGrid, new: &TileGrid) -> Vec<TileCoord> {
    let mut coords = BTreeSet::new();
    coords.extend(old.sorted_coords());
    coords.extend(new.sorted_coords());
    let mut changed = Vec::new();
    for coord in coords {
        let same = match (old.tile(coord), new.tile(coord)) {
            (None, None) => true,
            (Some(a), Some(b)) => a.pixels() == b.pixels(),
            _ => false,
        };
        if !same {
            changed.push(coord);
        }
    }
    changed
}

fn grids_equal(a: &TileGrid, b: &TileGrid) -> bool {
    diff_tile_coords(a, b).is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_ids_round_trip() {
        for tool in [
            Tool::Brush,
            Tool::Fill,
            Tool::Eyedropper,
            Tool::SelectRect,
            Tool::SelectFreehand,
            Tool::Gradient,
            Tool::Transform,
            Tool::Move,
            Tool::Pan,
        ] {
            assert_eq!(Tool::from_id(tool.id()), Some(tool));
            assert!(!tool.label().is_empty());
        }
        assert_eq!(Tool::from_id("unknown-tool"), None);
        assert!(BRUSH_PRESETS.iter().all(|preset| preset.stabilizer >= 0.0));
    }

    #[test]
    fn project_and_png_paths_stay_distinct() {
        assert_eq!(
            resolve_project_path(Path::new("/tmp/drawing")).unwrap(),
            PathBuf::from("/tmp/drawing.delimapaint")
        );
        assert_eq!(
            resolve_project_path(Path::new("/tmp/drawing.delimapaint")).unwrap(),
            PathBuf::from("/tmp/drawing.delimapaint")
        );
        assert!(resolve_project_path(Path::new("/tmp/drawing.png")).is_err());
        assert_eq!(
            resolve_png_path(Path::new("/tmp/drawing")).unwrap(),
            PathBuf::from("/tmp/drawing.png")
        );
        assert!(resolve_png_path(Path::new("/tmp/drawing.delimapaint")).is_err());
        assert!(is_project_path(Path::new("/tmp/A.DELIMAPAINT")));
        assert!(is_png_path(Path::new("/tmp/A.PNG")));
    }
}
