//! Shared scene composition for every backend.
//!
//! The nested (`winit`) and bare-metal (`kms`) backends must draw exactly the
//! same desktop: the same element order, the same SSD titlebars, the same
//! closing snapshots. Anything that decides *what* a frame contains lives
//! here, so the two backends can only differ in how they present it.
//!
//! [`Scene::scene_elements`] builds the plain element list. A backend hands it
//! straight to its damage tracker, which lets the DRM backend scan opaque
//! fullscreen windows out on the primary plane and move the cursor without
//! re-rendering the scene.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::{Duration, Instant};

use smithay::backend::allocator::Fourcc;
use smithay::backend::renderer::Color32F;
use smithay::backend::renderer::damage::OutputDamageTracker;
use fontdue::Font;
use smithay::backend::renderer::element::memory::{
    MemoryRenderBuffer, MemoryRenderBufferRenderElement,
};
use smithay::backend::renderer::element::solid::{SolidColorBuffer, SolidColorRenderElement};
use smithay::backend::renderer::element::surface::{
    WaylandSurfaceTexture, render_elements_from_surface_tree,
};
use smithay::backend::renderer::element::texture::TextureRenderElement;
use smithay::backend::renderer::element::utils::CropRenderElement;
use smithay::backend::renderer::element::{Element, Id, Kind, RenderElement, UnderlyingStorage};
use smithay::backend::renderer::gles::{
    GlesMapping, GlesRenderer, GlesTarget, GlesTexProgram, GlesTexture,
};
use smithay::backend::renderer::utils::{CommitCounter, DamageSet, OpaqueRegions};
use smithay::backend::renderer::{Frame, ImportMem, Renderer, Texture};
use smithay::utils::{
    Buffer, Logical, Physical, Point, Rectangle, Scale as RenderScale, Size, Transform,
};
use smithay::wayland::seat::WaylandFocus;
use tracing::{info, warn};

use crate::appearance::Appearance;
use crate::snapping::Rect;
use crate::state::{State, VisibleWindow, send_frames};
use crate::window_shape::{ClipSurfaceUniforms, CornerRegionScratch, FrameParams, FrameUniforms};

/// Desktop backdrop color (dark, neutral, low-cost).
pub const BACKDROP: Color32F = Color32F::new(0.078, 0.084, 0.098, 1.0);

/// Opaque fallback frame painted on every locked output until an authorized
/// lock surface replaces it. Never transparent: desktop content cannot show
/// through.
pub const LOCK_BACKDROP: Color32F = Color32F::new(0.02, 0.02, 0.03, 1.0);

/// Transform for a scene rendered into an offscreen GLES texture.
///
/// GLES framebuffers have a bottom-left origin, but smithay's projection
/// already compensates for it: rendering a scene with `Transform::Normal`
/// stores row 0 where a top-down consumer (`TextureBuffer`, and
/// `DrmCompositor`'s primary plane under a `Transform::Normal` output) expects
/// the first pixel row. Every offscreen target that is sampled or read back
/// again uses this pair, so thumbnails and close snapshots can never disagree
/// about which way is up.
/// `Transform::Flipped180` is for *presented* targets only (the nested host
/// window), never for these textures.
pub const SCENE_TEXTURE_TRANSFORM: Transform = Transform::Normal;

/// One wayland surface draw element.
pub type SurfaceElement =
    smithay::backend::renderer::element::surface::WaylandSurfaceRenderElement<GlesRenderer>;

/// Answers pending frame callbacks for layer surfaces (and their popups) only.
///
/// Called mid-frame on KMS so shell chrome never stalls waiting for unrelated
/// damage while keeping application and game window callbacks paced strictly
/// to VBlank.
pub fn deliver_layer_frame_callbacks(state: &mut State, elapsed: Duration) {
    let now = elapsed.as_millis() as u32;
    for surface in state.all_layer_surfaces() {
        let root = surface.wl_surface();
        send_frames(root, now);
        for (popup, _) in smithay::desktop::PopupManager::popups_for_surface(root) {
            send_frames(popup.wl_surface(), now);
        }
    }
}

/// Answers every pending frame callback for the windows and layer surfaces.
///
/// Runs once per loop iteration regardless of whether a frame is drawn, so a
/// client can never be left waiting on a callback this iteration did not send.
pub fn deliver_frame_callbacks(state: &mut State, elapsed: Duration) {
    let now = elapsed.as_millis() as u32;
    // An IME that closes its candidate window destroys the surface but the
    // compositor keeps the handle until it notices; do that here, once per
    // loop, before anything walks the list.
    state.prune_ime_popups();
    for window in state.space().elements() {
        if let Some(surface) = window.wl_surface() {
            send_frames(&surface, now);
            for (popup, _) in smithay::desktop::PopupManager::popups_for_surface(&surface) {
                send_frames(popup.wl_surface(), now);
            }
        }
    }
    // Layer surfaces (and their xdg_popup menus) need frame callbacks too,
    // otherwise shell clients stop redrawing on zero-damage commits. Walk all
    // registered layer surfaces so even freshly-mapped/transitioning surfaces
    // never miss a frame reply.
    for surface in state.all_layer_surfaces() {
        let root = surface.wl_surface();
        send_frames(root, now);
        for (popup, _) in smithay::desktop::PopupManager::popups_for_surface(root) {
            send_frames(popup.wl_surface(), now);
        }
    }
    // An IME popup is a standalone surface tree, so nothing above reaches it.
    // Without a callback the candidate window draws once and then stalls.
    for popup in state.ime_popups() {
        if popup.alive() {
            send_frames(popup.wl_surface(), now);
        }
    }
    // Lock surfaces are not part of the desktop space or shell layers, so
    // answer their frame callbacks explicitly or a locker stalls on its next
    // repaint.
    if state.session_lock_active() {
        for surface in state.session_lock.lock_surfaces() {
            send_frames(&surface, now);
        }
    }
}

/// A compositor-drawn element: a client surface or an SSD titlebar.
///
/// The damage tracker and the capture path share this list, so
/// a decorated window can never lose its titlebar in one of them.
pub enum UiElement {
    /// A client surface.
    Surface(SurfaceElement),
    /// A compositor-rasterized SSD titlebar.
    Ssd(MemoryRenderBufferRenderElement<GlesRenderer>),
    /// Compositor-rasterized FPS / performance HUD, always above the scene.
    Overlay(MemoryRenderBufferRenderElement<GlesRenderer>),
    /// A client surface or titlebar drawn scaled, faded or shifted.
    Scaled(Box<TransformedElement>),
    /// Frozen pixels of a window that just closed.
    Snapshot(TextureRenderElement<GlesTexture>),
    /// A window's base pixels clipped (and optionally bordered) by the
    /// unified single-pass frame shader.
    Framed(Box<FramedWindowElement>),
    /// A direct element clipped in the frame shader instead of an FBO bake.
    Clipped(Box<ClippedSurfaceElement>),
    /// The window outline's inward hairline, above the clipped base.
    Border(Box<WindowBorderElement>),
    /// A direct element cropped to its window/work-area slot.
    Cropped(Box<CropRenderElement<UiElement>>),
    /// A compositor-painted solid rectangle: the opaque lock fallback or the
    /// translucent top-edge maximize preview.
    Solid(SolidColorRenderElement),
}

impl From<SurfaceElement> for UiElement {
    fn from(element: SurfaceElement) -> Self {
        Self::Surface(element)
    }
}

impl Element for UiElement {
    fn id(&self) -> &Id {
        match self {
            Self::Surface(element) => element.id(),
            Self::Ssd(element) => element.id(),
            Self::Overlay(element) => element.id(),
            Self::Scaled(element) => element.id(),
            Self::Snapshot(element) => element.id(),
            Self::Framed(element) => element.id(),
            Self::Clipped(element) => element.id(),
            Self::Border(element) => element.id(),
            Self::Cropped(element) => element.id(),
            Self::Solid(element) => element.id(),
        }
    }

    fn current_commit(&self) -> CommitCounter {
        match self {
            Self::Surface(element) => element.current_commit(),
            Self::Ssd(element) => element.current_commit(),
            Self::Overlay(element) => element.current_commit(),
            Self::Scaled(element) => element.current_commit(),
            Self::Snapshot(element) => element.current_commit(),
            Self::Framed(element) => element.current_commit(),
            Self::Clipped(element) => element.current_commit(),
            Self::Border(element) => element.current_commit(),
            Self::Cropped(element) => element.current_commit(),
            Self::Solid(element) => element.current_commit(),
        }
    }

    fn location(&self, scale: RenderScale<f64>) -> Point<i32, Physical> {
        match self {
            Self::Surface(element) => element.location(scale),
            Self::Ssd(element) => element.location(scale),
            Self::Overlay(element) => element.location(scale),
            Self::Scaled(element) => element.location(scale),
            Self::Snapshot(element) => element.location(scale),
            Self::Framed(element) => element.location(scale),
            Self::Clipped(element) => element.location(scale),
            Self::Border(element) => element.location(scale),
            Self::Cropped(element) => element.location(scale),
            Self::Solid(element) => element.location(scale),
        }
    }

    fn src(&self) -> Rectangle<f64, Buffer> {
        match self {
            Self::Surface(element) => element.src(),
            Self::Ssd(element) => element.src(),
            Self::Overlay(element) => element.src(),
            Self::Scaled(element) => element.src(),
            Self::Snapshot(element) => element.src(),
            Self::Framed(element) => element.src(),
            Self::Clipped(element) => element.src(),
            Self::Border(element) => element.src(),
            Self::Cropped(element) => element.src(),
            Self::Solid(element) => element.src(),
        }
    }

    fn transform(&self) -> Transform {
        match self {
            Self::Surface(element) => element.transform(),
            Self::Ssd(element) => element.transform(),
            Self::Overlay(element) => element.transform(),
            Self::Scaled(element) => element.transform(),
            Self::Snapshot(element) => element.transform(),
            Self::Framed(element) => element.transform(),
            Self::Clipped(element) => element.transform(),
            Self::Border(element) => element.transform(),
            Self::Cropped(element) => element.transform(),
            Self::Solid(element) => element.transform(),
        }
    }

    fn geometry(&self, scale: RenderScale<f64>) -> Rectangle<i32, Physical> {
        match self {
            Self::Surface(element) => element.geometry(scale),
            Self::Ssd(element) => element.geometry(scale),
            Self::Overlay(element) => element.geometry(scale),
            Self::Scaled(element) => element.geometry(scale),
            Self::Snapshot(element) => element.geometry(scale),
            Self::Framed(element) => element.geometry(scale),
            Self::Clipped(element) => element.geometry(scale),
            Self::Border(element) => element.geometry(scale),
            Self::Cropped(element) => element.geometry(scale),
            Self::Solid(element) => element.geometry(scale),
        }
    }

    fn damage_since(
        &self,
        scale: RenderScale<f64>,
        commit: Option<CommitCounter>,
    ) -> DamageSet<i32, Physical> {
        match self {
            Self::Surface(element) => element.damage_since(scale, commit),
            Self::Ssd(element) => element.damage_since(scale, commit),
            Self::Overlay(element) => element.damage_since(scale, commit),
            Self::Scaled(element) => element.damage_since(scale, commit),
            Self::Snapshot(element) => element.damage_since(scale, commit),
            Self::Framed(element) => element.damage_since(scale, commit),
            Self::Clipped(element) => element.damage_since(scale, commit),
            Self::Border(element) => element.damage_since(scale, commit),
            Self::Cropped(element) => element.damage_since(scale, commit),
            Self::Solid(element) => element.damage_since(scale, commit),
        }
    }

    fn opaque_regions(&self, scale: RenderScale<f64>) -> OpaqueRegions<i32, Physical> {
        match self {
            Self::Surface(element) => element.opaque_regions(scale),
            Self::Ssd(element) => element.opaque_regions(scale),
            Self::Overlay(element) => element.opaque_regions(scale),
            Self::Scaled(element) => element.opaque_regions(scale),
            Self::Snapshot(element) => element.opaque_regions(scale),
            Self::Framed(element) => element.opaque_regions(scale),
            Self::Clipped(element) => element.opaque_regions(scale),
            Self::Border(element) => element.opaque_regions(scale),
            Self::Cropped(element) => element.opaque_regions(scale),
            Self::Solid(element) => element.opaque_regions(scale),
        }
    }

    fn alpha(&self) -> f32 {
        match self {
            Self::Surface(element) => element.alpha(),
            Self::Ssd(element) => element.alpha(),
            Self::Overlay(element) => element.alpha(),
            Self::Scaled(element) => element.alpha(),
            Self::Snapshot(element) => element.alpha(),
            Self::Framed(element) => element.alpha(),
            Self::Clipped(element) => element.alpha(),
            Self::Border(element) => element.alpha(),
            Self::Cropped(element) => element.alpha(),
            Self::Solid(element) => element.alpha(),
        }
    }

    fn kind(&self) -> Kind {
        match self {
            Self::Surface(element) => element.kind(),
            Self::Ssd(element) => element.kind(),
            Self::Overlay(element) => element.kind(),
            Self::Scaled(element) => element.kind(),
            Self::Snapshot(element) => element.kind(),
            Self::Framed(element) => element.kind(),
            Self::Clipped(element) => element.kind(),
            Self::Border(element) => element.kind(),
            Self::Cropped(element) => element.kind(),
            Self::Solid(element) => element.kind(),
        }
    }
}

impl RenderElement<GlesRenderer> for UiElement {
    fn draw(
        &self,
        frame: &mut <GlesRenderer as smithay::backend::renderer::RendererSuper>::Frame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
    ) -> Result<(), <GlesRenderer as smithay::backend::renderer::RendererSuper>::Error> {
        match self {
            Self::Surface(element) => element.draw(frame, src, dst, damage, opaque_regions),
            Self::Ssd(element) => element.draw(frame, src, dst, damage, opaque_regions),
            Self::Overlay(element) => element.draw(frame, src, dst, damage, opaque_regions),
            Self::Scaled(element) => element.draw(frame, src, dst, damage, opaque_regions),
            Self::Snapshot(element) => RenderElement::<GlesRenderer>::draw(
                element,
                frame,
                src,
                dst,
                damage,
                opaque_regions,
            ),
            Self::Framed(element) => RenderElement::<GlesRenderer>::draw(
                element.as_ref(),
                frame,
                src,
                dst,
                damage,
                opaque_regions,
            ),
            Self::Clipped(element) => RenderElement::<GlesRenderer>::draw(
                element.as_ref(),
                frame,
                src,
                dst,
                damage,
                opaque_regions,
            ),
            Self::Border(element) => RenderElement::<GlesRenderer>::draw(
                element.as_ref(),
                frame,
                src,
                dst,
                damage,
                opaque_regions,
            ),
            Self::Cropped(element) => RenderElement::<GlesRenderer>::draw(
                element.as_ref(),
                frame,
                src,
                dst,
                damage,
                opaque_regions,
            ),
            Self::Solid(element) => RenderElement::<GlesRenderer>::draw(
                element,
                frame,
                src,
                dst,
                damage,
                opaque_regions,
            ),
        }
    }

    fn underlying_storage(&self, renderer: &mut GlesRenderer) -> Option<UnderlyingStorage<'_>> {
        match self {
            Self::Surface(element) => element.underlying_storage(renderer),
            Self::Ssd(element) => element.underlying_storage(renderer),
            Self::Overlay(element) => element.underlying_storage(renderer),
            Self::Scaled(element) => element.underlying_storage(renderer),
            Self::Snapshot(element) => element.underlying_storage(renderer),
            Self::Framed(element) => element.underlying_storage(renderer),
            Self::Clipped(element) => element.underlying_storage(renderer),
            Self::Border(element) => element.underlying_storage(renderer),
            Self::Cropped(element) => element.underlying_storage(renderer),
            Self::Solid(element) => element.underlying_storage(renderer),
        }
    }
}

/// Window pixels rendered into an offscreen texture and blitted through the
/// unified frame shader: rounded clip, inward AA feather and optional hairline.
#[derive(Clone)]
pub struct FramedWindowElement {
    id: Id,
    texture: GlesTexture,
    program: GlesTexProgram,
    /// Destination rectangle in output coordinates at 1x scene scale.
    pub(crate) dst: Rectangle<i32, Physical>,
    /// Corner radius in physical pixels at nominal size.
    radius_px: f32,
    /// Hairline width in physical pixels at nominal size.
    border_width_px: f32,
    /// Straight-alpha RGBA hairline color.
    border_color: [u8; 4],
    /// Element-local opaque area: the inner rectangle left after insetting by
    /// the rounded corners, intersected with what the base content paints
    /// opaquely. Lets the damage tracker skip wallpaper/windows underneath.
    opaque: Vec<Rectangle<i32, Physical>>,
}

/// Computes element-local opaque regions for a framed window from the base
/// elements baked into its offscreen texture.
///
/// Coordinates are relative to the window outline origin: base elements were
/// positioned there before rendering, and `FramedWindowElement::geometry()`
/// returns the destination rectangle, so the tracker adds the destination
/// offset itself.
fn framed_opaque_regions(
    base: &[UiElement],
    dst: Rectangle<i32, Physical>,
    radius_px: f32,
) -> Vec<Rectangle<i32, Physical>> {
    let inset = radius_px.max(0.0).ceil() as i32;
    let inner = Rectangle::new(
        Point::from((inset, inset)),
        Size::from((
            (dst.size.w - inset * 2).max(0),
            (dst.size.h - inset * 2).max(0),
        )),
    );
    if inner.is_empty() {
        return Vec::new();
    }
    let mut out: Vec<Rectangle<i32, Physical>> = Vec::new();
    for element in base {
        if element.alpha() < 1.0 {
            continue;
        }
        let location = element.geometry(1.0.into()).loc;
        for mut region in element.opaque_regions(1.0.into()) {
            region.loc += location;
            if let Some(clipped) = region.intersection(inner) {
                out.push(clipped);
            }
        }
    }
    out
}

/// Crops a direct window element to the slot rectangle only when it actually
/// overflows, preserving its opaque regions through `CropRenderElement`.
fn crop_direct_element(
    element: UiElement,
    crop_rect: Rectangle<i32, Physical>,
) -> Option<UiElement> {
    let geometry = element.geometry(1.0.into());
    let contained = geometry.loc.x >= crop_rect.loc.x
        && geometry.loc.y >= crop_rect.loc.y
        && geometry.loc.x + geometry.size.w <= crop_rect.loc.x + crop_rect.size.w
        && geometry.loc.y + geometry.size.h <= crop_rect.loc.y + crop_rect.size.h;
    if contained {
        return Some(element);
    }
    CropRenderElement::from_element(element, 1.0, crop_rect)
        .map(|cropped| UiElement::Cropped(Box::new(cropped)))
}

/// Everything that changes the pixels baked into a window's offscreen frame
/// texture. Position and destination size are deliberately not part of the
/// key: moving a window reuses its texture and only changes the blit target.
#[derive(Debug, PartialEq)]
struct FrameKey {
    decorated: bool,
    /// Client-side shadow margin: the offscreen base bakes `geometry().loc`
    /// into its placement, so a geometry change must invalidate the texture
    /// even when no buffer commit changes.
    geometry_loc: Point<i32, Logical>,
    commits: Vec<CommitCounter>,
    texture_size: Size<i32, Physical>,
    params: FrameParams,
    border_color: [u8; 4],
}

pub(crate) struct CachedFramed {
    key: FrameKey,
    element: FramedWindowElement,
}

/// Clip parameters whose change forces full damage for a direct element.
///
/// A moved/resized window or an appearance change alters the rounded mask;
/// without this the tracker could keep a tight client damage rect that does not
/// cover the newly clipped corner pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
struct ClipKey {
    outline: Rectangle<i32, Physical>,
    radius_px: f32,
    border_width_px: f32,
    border_color: [u8; 4],
}

/// One sampled SSD titlebar texture, cached until its source buffer changes.
struct CachedSsdTexture {
    element_id: Id,
    commit: CommitCounter,
    format: Fourcc,
    size: Size<i32, Buffer>,
    texture: GlesTexture,
}

/// Cached framed-window textures plus a counter of offscreen bakes.
///
/// The counter lives with the cache because the bake happens inside the free
/// element-building functions, which only receive this cache; the backend
/// drains it into the optional perf log.
pub(crate) struct WindowFrameCache {
    entries: HashMap<Option<usize>, CachedFramed>,
    offscreen_bakes: u64,
    /// Compiled direct-surface clipping shader, shared by every output.
    clip_program: Option<GlesTexProgram>,
    /// Compiled border-only shader.
    border_program: Option<GlesTexProgram>,
    /// 1x1 transparent texture the border element samples.
    border_texture: Option<GlesTexture>,
    /// Last outline/radius seen per `(window, output origin)`.
    clip_keys: HashMap<(Option<usize>, i32, i32), ClipKey>,
    /// Stable border element ids per `(window, output origin)`.
    border_ids: HashMap<(Option<usize>, i32, i32), Id>,
    /// Base surface commits seen per `(window, output origin)`, so the border
    /// is repainted when content under the hairline changes.
    border_commits: HashMap<(Option<usize>, i32, i32), Vec<CommitCounter>>,
    /// Scratch buffers for trimming opaque regions each frame.
    corner_scratch: Rc<RefCell<CornerRegionScratch>>,
    /// Sampled SSD titlebar textures for direct clipped draws, per window.
    ssd_textures: HashMap<usize, CachedSsdTexture>,
}

impl std::ops::Deref for WindowFrameCache {
    type Target = HashMap<Option<usize>, CachedFramed>;

    fn deref(&self) -> &Self::Target {
        &self.entries
    }
}

impl std::ops::DerefMut for WindowFrameCache {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.entries
    }
}

impl WindowFrameCache {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            offscreen_bakes: 0,
            clip_program: None,
            border_program: None,
            border_texture: None,
            clip_keys: HashMap::new(),
            border_ids: HashMap::new(),
            border_commits: HashMap::new(),
            corner_scratch: Rc::new(RefCell::new(CornerRegionScratch::default())),
            ssd_textures: HashMap::new(),
        }
    }

    /// Reports whether the clip mask changed since this output last saw the
    /// window, and records the new key.
    fn clip_changed(
        &mut self,
        window_id: Option<usize>,
        origin: Point<i32, Logical>,
        outline: Rectangle<i32, Physical>,
        radius_px: f32,
        border_width_px: f32,
        border_color: [u8; 4],
    ) -> bool {
        let key = (window_id, origin.x, origin.y);
        let value = ClipKey {
            outline,
            radius_px,
            border_width_px,
            border_color,
        };
        match self.clip_keys.get(&key) {
            Some(previous) if *previous == value => false,
            _ => {
                self.clip_keys.insert(key, value);
                true
            }
        }
    }

    /// Returns the stable border element id for this window on this output.
    fn border_id(&mut self, window_id: Option<usize>, origin: Point<i32, Logical>) -> Id {
        self.border_ids
            .entry((window_id, origin.x, origin.y))
            .or_insert_with(Id::new)
            .clone()
    }

    /// Whether the base surface commits changed since this output last drew
    /// the border, so the hairline must be repainted over the new content.
    fn border_needs_damage(
        &mut self,
        window_id: Option<usize>,
        origin: Point<i32, Logical>,
        commits: Vec<CommitCounter>,
    ) -> bool {
        let key = (window_id, origin.x, origin.y);
        match self.border_commits.get(&key) {
            Some(previous) if *previous == commits => false,
            _ => {
                self.border_commits.insert(key, commits);
                true
            }
        }
    }

    /// Records one `FramedWindowElement` cache miss.
    fn record_offscreen_bake(&mut self) {
        self.offscreen_bakes = self.offscreen_bakes.saturating_add(1);
    }

    /// Drops every cache entry whose window id is not live.
    fn prune(&mut self, is_live: &mut impl FnMut(usize) -> bool) {
        self.entries
            .retain(|key, _| key.is_none_or(|id| is_live(id)));
        self.clip_keys
            .retain(|key, _| key.0.is_none_or(|id| is_live(id)));
        self.border_ids
            .retain(|key, _| key.0.is_none_or(|id| is_live(id)));
        self.border_commits
            .retain(|key, _| key.0.is_none_or(|id| is_live(id)));
        self.ssd_textures.retain(|id, _| is_live(*id));
    }
}

/// Returns the sampled texture and its dimensions/Y-inversion for a
/// surface-backed element. Solid single-pixel buffers return `None`: they
/// cannot use the texture shader and must stay on the FBO fallback if they
/// need corner clipping.
fn element_clip_texture(
    element: &UiElement,
    renderer: &mut GlesRenderer,
    window_id: usize,
    frame_cache: Option<&mut WindowFrameCache>,
) -> Option<(Size<i32, Buffer>, bool, GlesTexture)> {
    match element {
        UiElement::Surface(surface) => match surface.texture() {
            WaylandSurfaceTexture::Texture(texture) => {
                Some((texture.size(), texture.is_y_inverted(), texture.clone()))
            }
            WaylandSurfaceTexture::SolidColor(_) => None,
        },
        UiElement::Ssd(memory) => {
            let texture = memory_element_texture(renderer, window_id, memory, frame_cache)?;
            Some((texture.size(), false, texture))
        }
        _ => None,
    }
}

/// Reuses a sampled copy of an SSD titlebar texture across frames.
///
/// Smithay does not expose the texture inside
/// [`MemoryRenderBufferRenderElement`], so the direct clip path imports the
/// same memory buffer itself and caches it by window until the titlebar's
/// element identity, commit or footprint changes.
fn memory_element_texture(
    renderer: &mut GlesRenderer,
    window_id: usize,
    element: &MemoryRenderBufferRenderElement<GlesRenderer>,
    frame_cache: Option<&mut WindowFrameCache>,
) -> Option<GlesTexture> {
    let Some(UnderlyingStorage::Memory(buffer)) = element.underlying_storage(renderer) else {
        return None;
    };
    let format = buffer.format();
    let size = buffer.size();
    let commit = element.current_commit();
    let element_id = element.id().clone();
    let Some(cache) = frame_cache else {
        return renderer.import_memory(buffer, format, size, false).ok();
    };
    if let Some(cached) = cache.ssd_textures.get(&window_id)
        && cached.element_id == element_id
        && cached.commit == commit
        && cached.format == format
        && cached.size == size
    {
        return Some(cached.texture.clone());
    }
    match renderer.import_memory(buffer, format, size, false) {
        Ok(texture) => {
            cache.ssd_textures.insert(
                window_id,
                CachedSsdTexture {
                    element_id,
                    commit,
                    format,
                    size,
                    texture: texture.clone(),
                },
            );
            Some(texture)
        }
        Err(error) => {
            warn!(%error, window_id, "ssd clip texture import failed");
            None
        }
    }
}

/// Builds a window base rendered directly with the clip-surface shader plus a
/// stable border quad.
///
/// Returns `None` when the direct path cannot reproduce the offscreen result
/// exactly (missing shader/texture, solid-color surface that needs a clipped
/// corner); the caller then falls back to [`render_scene_to_texture`].
#[allow(clippy::too_many_arguments)]
fn clipped_window_elements(
    state: &State,
    window: &VisibleWindow,
    renderer: &mut GlesRenderer,
    id: usize,
    origin: Point<i32, Logical>,
    outline: Rectangle<i32, Physical>,
    params: FrameParams,
    location: Point<i32, Logical>,
    clip_program: &GlesTexProgram,
    border_program: Option<&GlesTexProgram>,
    border_texture: Option<&GlesTexture>,
    corner_scratch: Rc<RefCell<CornerRegionScratch>>,
    mut frame_cache: Option<&mut WindowFrameCache>,
    track_clip_damage: bool,
) -> Option<Vec<UiElement>> {
    if params.border_width_px > 0.0 && (border_program.is_none() || border_texture.is_none()) {
        return None;
    }

    let mut base: Vec<UiElement> = window_base_elements(&window.window, location, renderer)
        .into_iter()
        .map(UiElement::from)
        .collect();
    if window.server_decorated
        && let Some(element) = state.ssd_element(
            id,
            renderer,
            Point::from((location.x, location.y - crate::state::SSD_TITLEBAR_HEIGHT)),
        )
    {
        base.push(UiElement::Ssd(element));
    }

    // Validate every element before mutating the clip cache, so a fallback
    // cannot consume the next frame's "clip changed" damage.
    let mut prepared: Vec<Option<(Size<i32, Buffer>, bool, GlesTexture)>> =
        Vec::with_capacity(base.len());
    for element in &base {
        let geometry = element.geometry(1.0.into());
        if geometry.size.w <= 0
            || geometry.size.h <= 0
            || !crate::window_shape::will_clip(geometry, outline, params.radius_px)
        {
            prepared.push(None);
            continue;
        }
        prepared.push(Some(element_clip_texture(
            element,
            renderer,
            id,
            frame_cache.as_deref_mut(),
        )?));
    }

    let border_color = state.appearance().tokens().border;
    let clip_changed = if track_clip_damage {
        match frame_cache.as_deref_mut() {
            Some(cache) => cache.clip_changed(
                Some(id),
                origin,
                outline,
                params.radius_px,
                params.border_width_px,
                border_color,
            ),
            None => true,
        }
    } else {
        false
    };
    let base_changed = if track_clip_damage {
        let base_commits: Vec<CommitCounter> =
            base.iter().map(UiElement::current_commit).collect();
        match frame_cache.as_deref_mut() {
            Some(cache) => cache.border_needs_damage(Some(id), origin, base_commits),
            None => true,
        }
    } else {
        false
    };
    let mut out = Vec::with_capacity(base.len() + usize::from(params.border_width_px > 0.0));
    if params.border_width_px > 0.0 {
        let program = border_program?;
        let texture = border_texture?;
        let border_id = match frame_cache.as_deref_mut() {
            Some(cache) => cache.border_id(Some(id), origin),
            None => Id::new(),
        };
        out.push(UiElement::Border(Box::new(WindowBorderElement::new(
            border_id,
            texture.clone(),
            program.clone(),
            outline,
            FrameUniforms::new(
                outline,
                params.radius_px,
                params.border_width_px,
                border_color,
            ),
            clip_changed,
            base_changed,
        ))));
    }
    for (element, prepared) in base.into_iter().zip(prepared) {
        match prepared {
            Some((texture_size, y_inverted, texture)) => {
                out.push(UiElement::Clipped(Box::new(ClippedSurfaceElement::new(
                    element,
                    clip_program.clone(),
                    texture,
                    outline,
                    params.radius_px,
                    texture_size,
                    y_inverted,
                    clip_changed,
                    Rc::clone(&corner_scratch),
                ))));
            }
            None => out.push(element),
        }
    }
    Some(out)
}

/// Render elements for one window, relative to an output's top-left corner.
///
/// The `Space` is global across every monitor, so an output at `x = 1920` must
/// subtract its own origin from every element or it would draw the desktop of
/// its left neighbour.
pub fn window_ui_elements_at_origin(
    state: &State,
    window: &VisibleWindow,
    renderer: &mut GlesRenderer,
    origin: Point<i32, Logical>,
    frame_size: Size<i32, Physical>,
    frame_program: Option<&GlesTexProgram>,
    frame_cache: Option<&mut WindowFrameCache>,
) -> Vec<UiElement> {
    let output_scale = output_scale_at(state, origin);
    window_ui_elements_at_origin_internal(
        state,
        window,
        renderer,
        origin,
        output_scale,
        frame_size,
        frame_program,
        frame_cache,
        true,
    )
}

#[allow(clippy::too_many_arguments)]
fn window_ui_elements_at_origin_internal(
    state: &State,
    window: &VisibleWindow,
    renderer: &mut GlesRenderer,
    origin: Point<i32, Logical>,
    output_scale: f64,
    _frame_size: Size<i32, Physical>,
    frame_program: Option<&GlesTexProgram>,
    frame_cache: Option<&mut WindowFrameCache>,
    track_clip_damage: bool,
) -> Vec<UiElement> {
    let animation = window
        .id
        .and_then(|id| state.window_render_animation_at(id, Instant::now()));
    let Some(animation) = animation else {
        return window_ui_elements_inner_impl(
            state,
            window,
            renderer,
            1.0,
            1.0,
            None,
            origin,
            output_scale,
            frame_program,
            frame_cache,
            track_clip_damage,
        );
    };
    let mapping = animation.outer.map(|target| {
        let from = window.outline;
        (
            Rect::new(
                from.x - origin.x,
                from.y - origin.y,
                from.width,
                from.height,
            ),
            Rect::new(
                target.x - origin.x,
                target.y - origin.y,
                target.width,
                target.height,
            ),
        )
    });
    window_ui_elements_inner_impl(
        state,
        window,
        renderer,
        animation.scale,
        animation.alpha,
        mapping,
        origin,
        output_scale,
        frame_program,
        frame_cache,
        track_clip_damage,
    )
}

/// Render elements for one window, scaled about its outer center and faded.
///
/// The client surfaces and the SSD titlebar take the same transform, so a
/// window that is animating in or out stays one coherent object: the bar
/// shrinks with the body instead of hovering over it at full size.
///
/// The scale cannot ride on `AsRenderElements::render_elements`: that argument
/// only offsets surface-tree positions, while an element's *size* is scaled by
/// the scale handed to the draw call, which is the output scale shared by the
/// whole frame. A per-window scale therefore has to be expressed as an element
/// whose geometry is already scaled, which is what [`TransformedElement`] does.
/// The implementation behind both entry points: scale, fade and origin shift.
pub fn window_ui_elements_inner(
    state: &State,
    window: &VisibleWindow,
    renderer: &mut GlesRenderer,
    scale: f64,
    alpha: f32,
    origin: Point<i32, Logical>,
    frame_program: Option<&GlesTexProgram>,
    frame_cache: Option<&mut WindowFrameCache>,
) -> Vec<UiElement> {
    let output_scale = output_scale_at(state, origin);
    window_ui_elements_inner_impl(
        state,
        window,
        renderer,
        scale,
        alpha,
        None,
        origin,
        output_scale,
        frame_program,
        frame_cache,
        true,
    )
}

#[allow(clippy::too_many_arguments)]
fn window_ui_elements_inner_impl(
    state: &State,
    window: &VisibleWindow,
    renderer: &mut GlesRenderer,
    scale: f64,
    alpha: f32,
    mapping: Option<(Rect, Rect)>,
    origin: Point<i32, Logical>,
    output_scale: f64,
    frame_program: Option<&GlesTexProgram>,
    mut frame_cache: Option<&mut WindowFrameCache>,
    track_clip_damage: bool,
) -> Vec<UiElement> {
    let alpha = if alpha.is_finite() {
        alpha.clamp(0.0, 1.0)
    } else {
        1.0
    };
    if alpha <= 0.0 {
        return Vec::new();
    }
    let animated =
        mapping.is_some() || (scale - 1.0).abs() >= 1e-9 || (alpha - 1.0).abs() >= 1e-6;
    let location = window.location - origin;
    let appearance = state.appearance();
    let mut params = crate::window_shape::frame_params(crate::window_shape::FrameRequest::managed(
        appearance.window_shape,
        appearance.window_border,
        output_scale,
        window.fullscreen,
        window.snapped,
        window.override_redirect,
    ));
    if !window.fullscreen
        && !window.snapped
        && !window.override_redirect
        && let Some(id) = window.id
        && let Some(shape_radius) = state.x11_shape_corner_radius(id)
    {
        params.clip = true;
        params.radius_px = params.radius_px.max((f64::from(shape_radius) * output_scale) as f32);
    }
    let clip_program = frame_cache
        .as_ref()
        .and_then(|cache| cache.clip_program.clone());
    let border_program = frame_cache
        .as_ref()
        .and_then(|cache| cache.border_program.clone());
    let border_texture = frame_cache
        .as_ref()
        .and_then(|cache| cache.border_texture.clone());
    let corner_scratch = frame_cache
        .as_ref()
        .map(|cache| Rc::clone(&cache.corner_scratch))
        .unwrap_or_else(|| Rc::new(RefCell::new(CornerRegionScratch::default())));
    let mut elements: Option<Vec<UiElement>> = None;
    if params.needs_frame()
        && let Some(id) = window.id
    {
        let outline = window.outline;
        let outline_local = Rect::new(
            outline.x - origin.x,
            outline.y - origin.y,
            outline.width,
            outline.height,
        );
        let dst = physical_rect(outline_local);
        if dst.size.w > 0 && dst.size.h > 0 {
            // Direct path: clip the real surface elements in the fragment
            // shader instead of baking the window base into an offscreen FBO.
            // Animations keep the FBO path because their transformed outline
            // cannot be represented by the stored output-space mask.
            if !animated
                && params.radius_px > 0.0
                && let Some(clip_program) = clip_program.as_ref()
                && let Some(clipped) = clipped_window_elements(
                    state,
                    window,
                    renderer,
                    id,
                    origin,
                    dst,
                    params,
                    location,
                    clip_program,
                    border_program.as_ref(),
                    border_texture.as_ref(),
                    corner_scratch,
                    frame_cache.as_deref_mut(),
                    track_clip_damage,
                )
            {
                let popups: Vec<UiElement> =
                    window_popup_elements(&window.window, location, renderer)
                        .into_iter()
                        .map(UiElement::from)
                        .collect();
                let mut combined = popups;
                combined.extend(clipped);
                elements = Some(combined);
            }
            if elements.is_none()
                && let Some(program) = frame_program
            {
            let tex_size = Size::<i32, Physical>::from((dst.size.w, dst.size.h));
            // Render only the window base (client surface + SSD), never its
            // xdg_popups: those float above the parent and stay unclipped.
            let base_location = location - Point::from((outline_local.x, outline_local.y));
            let mut base: Vec<UiElement> =
                window_base_elements(&window.window, base_location, renderer)
                    .into_iter()
                    .map(UiElement::from)
                    .collect();
            if window.server_decorated
                && let Some(element) = state.ssd_element(id, renderer, Point::from((0, 0)))
            {
                base.push(UiElement::Ssd(element));
            }
            let cache_key = FrameKey {
                decorated: window.server_decorated,
                geometry_loc: window.window.geometry().loc,
                commits: base.iter().map(UiElement::current_commit).collect(),
                texture_size: tex_size,
                params,
                border_color: appearance.tokens().border,
            };
            let key = Some(id);
            let hit = frame_cache.as_mut().and_then(|cache| {
                if !cache.contains_key(&key) {
                    return None;
                }
                if cache
                    .get(&key)
                    .is_some_and(|cached| cached.key == cache_key)
                {
                    let cached = cache.get(&key)?;
                    Some(if cached.element.dst == dst {
                        cached.element.clone()
                    } else {
                        cached.element.moved_to(dst)
                    })
                } else {
                    // The frame policy moved (for example a floating window
                    // was maximized): drop the stale rounded texture now so
                    // the next render cannot reuse or inspect it.
                    cache.remove(&key);
                    None
                }
            });
            let framed = if let Some(framed) = hit {
                if let Some(cache) = frame_cache.as_mut()
                    && let Some(entry) = cache.get_mut(&key)
                    && entry.element.dst != dst
                {
                    entry.element = framed.clone();
                }
                Some(framed)
            } else {
                match render_scene_to_texture(
                    renderer,
                    &base,
                    tex_size,
                    Color32F::new(0.0, 0.0, 0.0, 0.0),
                ) {
                    Ok(texture) => {
                        if let Some(cache) = frame_cache.as_mut() {
                            cache.record_offscreen_bake();
                        }
                        let opaque = framed_opaque_regions(&base, dst, params.radius_px);
                        let framed = FramedWindowElement::new(
                            texture,
                            program.clone(),
                            dst,
                            params,
                            appearance.tokens().border,
                            opaque,
                        );
                        if let Some(cache) = frame_cache.as_mut() {
                            cache.insert(
                                key,
                                CachedFramed {
                                    key: cache_key,
                                    element: framed.clone(),
                                },
                            );
                        }
                        Some(framed)
                    }
                    Err(error) => {
                        warn!(%error, id, "window frame offscreen render failed");
                        None
                    }
                }
            };
            if let Some(framed) = framed {
                let popups: Vec<UiElement> =
                    window_popup_elements(&window.window, location, renderer)
                        .into_iter()
                        .map(UiElement::from)
                        .collect();
                let mut combined = popups;
                combined.push(UiElement::Framed(Box::new(framed)));
                elements = Some(combined);
            }
            }
        }
    }
    let elements = elements.unwrap_or_else(|| {
        if params.clip {
            let outline = window.outline;
            let outline_local = Rect::new(
                outline.x - origin.x,
                outline.y - origin.y,
                outline.width,
                outline.height,
            );
            let crop_rect = physical_rect(outline_local);
            let mut plain: Vec<UiElement> = window_popup_elements(&window.window, location, renderer)
                .into_iter()
                .map(UiElement::from)
                .collect();
            let mut base: Vec<UiElement> = window_base_elements(&window.window, location, renderer)
                .into_iter()
                .map(UiElement::from)
                .collect();
            if window.server_decorated
                && let Some(id) = window.id
                && let Some(element) = state.ssd_element(
                    id,
                    renderer,
                    Point::from((location.x, location.y - crate::state::SSD_TITLEBAR_HEIGHT)),
                )
            {
                base.push(UiElement::Ssd(element));
            }
            plain.extend(
                base.into_iter()
                    .filter_map(|element| crop_direct_element(element, crop_rect)),
            );
            plain
        } else {
            let mut plain: Vec<UiElement> = window_elements(&window.window, location, renderer)
                .into_iter()
                .map(UiElement::from)
                .collect();
            if window.server_decorated
                && let Some(id) = window.id
                && let Some(element) = state.ssd_element(
                    id,
                    renderer,
                    Point::from((location.x, location.y - crate::state::SSD_TITLEBAR_HEIGHT)),
                )
            {
                plain.push(UiElement::Ssd(element));
            }
            plain
        }
    });
    if !animated {
        return elements;
    }
    let outline = window.outline;
    let center = crate::animate::center_of(Rect::new(
        outline.x - origin.x,
        outline.y - origin.y,
        outline.width,
        outline.height,
    ));
    let scale_f32 = scale.clamp(0.05, 4.0) as f32;
    elements
        .into_iter()
        .map(|element| {
            UiElement::Scaled(Box::new(TransformedElement {
                inner: element,
                center,
                scale: if mapping.is_some() { 1.0 } else { scale_f32 },
                alpha,
                offset: (0, 0),
                mapping,
            }))
        })
        .collect()
}

/// An element drawn scaled about a fixed point, faded, and/or shifted.
///
/// Only the geometry is overridden; `draw` forwards the caller's `dst`, which
/// the renderer's tracker derives from that geometry, so the texture is sampled
/// from its full `src` into a smaller rectangle. The same wrapper serves the
/// window animation (scale about the window center) and the close snapshot
/// (translate a cached on-screen element into a texture's local space).
pub struct TransformedElement {
    inner: UiElement,
    /// Fixed point the scale is applied about, in logical output coordinates.
    center: (f64, f64),
    /// Scale factor, clamped to something the tracker can rasterize.
    scale: f32,
    /// Opacity multiplier, already clamped.
    alpha: f32,
    /// Translation applied after scaling, in physical pixels.
    offset: (i32, i32),
    /// Optional axis-aligned mapping from a source outer rect to a target rect,
    /// used by maximize/unmaximize/minimize/restore geometry transitions.
    mapping: Option<(Rect, Rect)>,
}

impl TransformedElement {
    /// The inner element's rectangle mapped through the transform.
    fn mapped(&self, scale: RenderScale<f64>) -> Rectangle<i32, Physical> {
        let inner = self.inner.geometry(scale);
        let logical = Rect::new(inner.loc.x, inner.loc.y, inner.size.w, inner.size.h);
        let mapped = match self.mapping {
            Some((from, to)) => crate::animate::map_rect(logical, from, to),
            None => crate::animate::scaled_about_point(logical, self.center, f64::from(self.scale)),
        };
        let mut physical = physical_rect(mapped);
        physical.loc.x += self.offset.0;
        physical.loc.y += self.offset.1;
        physical
    }
}

impl Element for TransformedElement {
    fn id(&self) -> &Id {
        self.inner.id()
    }

    fn current_commit(&self) -> CommitCounter {
        self.inner.current_commit()
    }

    fn location(&self, scale: RenderScale<f64>) -> Point<i32, Physical> {
        self.mapped(scale).loc
    }

    fn src(&self) -> Rectangle<f64, Buffer> {
        self.inner.src()
    }

    fn transform(&self) -> Transform {
        self.inner.transform()
    }

    fn geometry(&self, scale: RenderScale<f64>) -> Rectangle<i32, Physical> {
        self.mapped(scale)
    }

    fn damage_since(
        &self,
        scale: RenderScale<f64>,
        commit: Option<CommitCounter>,
    ) -> DamageSet<i32, Physical> {
        // The inner damage is reported in its own (unscaled) pixel space; the
        // wrapper moves and shrinks it, so report the whole mapped rectangle
        // instead. This only runs while a window animates.
        if self.inner.damage_since(scale, commit).is_empty() {
            return DamageSet::default();
        }
        DamageSet::from_slice(&[Rectangle::from_size(self.mapped(scale).size)])
    }

    fn opaque_regions(&self, _scale: RenderScale<f64>) -> OpaqueRegions<i32, Physical> {
        // A scaled, fading window is not an opaque surface: claiming its
        // regions would let the tracker skip whatever sits behind it.
        OpaqueRegions::default()
    }

    fn alpha(&self) -> f32 {
        (self.inner.alpha() * self.alpha).clamp(0.0, 1.0)
    }

    fn kind(&self) -> Kind {
        self.inner.kind()
    }
}

impl FramedWindowElement {
    /// Builds a framed element from an offscreen window texture.
    pub(crate) fn new(
        texture: GlesTexture,
        program: GlesTexProgram,
        dst: Rectangle<i32, Physical>,
        params: FrameParams,
        border_color: [u8; 4],
        opaque: Vec<Rectangle<i32, Physical>>,
    ) -> Self {
        Self {
            id: Id::new(),
            texture,
            program,
            dst,
            radius_px: params.radius_px,
            border_width_px: params.border_width_px,
            border_color,
            opaque,
        }
    }

    /// Reuses the baked texture at a new destination rectangle.
    ///
    /// The element keeps its identity: `OutputDamageTracker` matches elements
    /// across frames by `Id`, and regenerating it on every pointer move would
    /// make the tracker tear down the old element and treat the moved window
    /// as newly appeared (flicker/blinking instead of old-rect + new-rect
    /// damage).
    pub(crate) fn moved_to(&self, dst: Rectangle<i32, Physical>) -> Self {
        let mut copy = self.clone();
        copy.dst = dst;
        copy
    }

    /// Destination rectangle in output coordinates.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn dst(&self) -> Rectangle<i32, Physical> {
        self.dst
    }

    /// Scale factor introduced by the animation wrapper, if any.
    fn anim_scale(&self, dst: Rectangle<i32, Physical>) -> f32 {
        if self.dst.size.w <= 0 || self.dst.size.h <= 0 {
            return 1.0;
        }
        let sx = dst.size.w as f32 / self.dst.size.w as f32;
        let sy = dst.size.h as f32 / self.dst.size.h as f32;
        0.5 * (sx + sy)
    }
}

impl Element for FramedWindowElement {
    fn id(&self) -> &Id {
        &self.id
    }

    fn current_commit(&self) -> CommitCounter {
        CommitCounter::from(1)
    }

    fn location(&self, _scale: RenderScale<f64>) -> Point<i32, Physical> {
        self.dst.loc
    }

    fn src(&self) -> Rectangle<f64, Buffer> {
        Rectangle::from_size(Size::from((
            self.texture.width() as f64,
            self.texture.height() as f64,
        )))
    }

    fn transform(&self) -> Transform {
        // The offscreen window texture follows the same convention as the
        // offscreen scene textures: `SCENE_TEXTURE_TRANSFORM` == Normal.
        Transform::Normal
    }

    fn geometry(&self, _scale: RenderScale<f64>) -> Rectangle<i32, Physical> {
        self.dst
    }

    fn damage_since(
        &self,
        _scale: RenderScale<f64>,
        commit: Option<CommitCounter>,
    ) -> DamageSet<i32, Physical> {
        if commit == Some(self.current_commit()) {
            DamageSet::default()
        } else {
            DamageSet::from_slice(&[Rectangle::from_size(self.dst.size)])
        }
    }

    fn opaque_regions(&self, _scale: RenderScale<f64>) -> OpaqueRegions<i32, Physical> {
        if self.alpha() < 1.0 || self.opaque.is_empty() {
            return OpaqueRegions::default();
        }
        OpaqueRegions::from_slice(&self.opaque)
    }

    fn alpha(&self) -> f32 {
        1.0
    }

    fn kind(&self) -> Kind {
        Kind::Unspecified
    }
}

impl RenderElement<GlesRenderer> for FramedWindowElement {
    fn draw(
        &self,
        frame: &mut <GlesRenderer as smithay::backend::renderer::RendererSuper>::Frame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        _opaque_regions: &[Rectangle<i32, Physical>],
    ) -> Result<(), <GlesRenderer as smithay::backend::renderer::RendererSuper>::Error> {
        let anim = self.anim_scale(dst);
        let uniforms = FrameUniforms::new(
            dst,
            self.radius_px * anim,
            self.border_width_px * anim,
            self.border_color,
        )
        .uniforms();
        frame
            .render_texture_from_to(
                &self.texture,
                src,
                dst,
                damage,
                &[],
                Transform::Normal,
                1.0,
                Some(&self.program),
                &uniforms,
            )
            .map(|_| ())
            .map_err(Into::into)
    }

    fn underlying_storage(&self, _renderer: &mut GlesRenderer) -> Option<UnderlyingStorage<'_>> {
        None
    }
}

/// Shifts a stored outline with a draw-time element rectangle.
///
/// Direct compositing passes `dst == inner_geometry`, so the outline is
/// unchanged. A cropped capture wraps the element in `TransformedElement`,
/// which shifts `dst`; the SDF must follow that shift.
fn outline_for_draw(
    inner_geometry: Rectangle<i32, Physical>,
    dst: Rectangle<i32, Physical>,
    outline: Rectangle<i32, Physical>,
) -> Rectangle<i32, Physical> {
    Rectangle::new(
        Point::from((
            dst.loc.x + outline.loc.x - inner_geometry.loc.x,
            dst.loc.y + outline.loc.y - inner_geometry.loc.y,
        )),
        outline.size,
    )
}

/// One direct surface or SSD element clipped to its window outline by
/// [`crate::window_shape::CLIP_SURFACE_SHADER`].
///
/// It forwards the real surface `Id`, commit counter and damage, so replacing
/// the offscreen `FramedWindowElement` does not turn every commit into a
/// remove/add pair for `OutputDamageTracker`.
pub struct ClippedSurfaceElement {
    inner: UiElement,
    program: GlesTexProgram,
    /// Sampled texture drawn through the clip shader without an override Vec.
    texture: GlesTexture,
    outline: Rectangle<i32, Physical>,
    radius_px: f32,
    texture_size: Size<i32, Buffer>,
    y_inverted: bool,
    /// Outline or radius changed since the previous frame: force full damage.
    clip_changed: bool,
    /// Shared corner-trimming scratch buffers, owned by the frame cache.
    corner_scratch: Rc<RefCell<CornerRegionScratch>>,
}

impl ClippedSurfaceElement {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        inner: UiElement,
        program: GlesTexProgram,
        texture: GlesTexture,
        outline: Rectangle<i32, Physical>,
        radius_px: f32,
        texture_size: Size<i32, Buffer>,
        y_inverted: bool,
        clip_changed: bool,
        corner_scratch: Rc<RefCell<CornerRegionScratch>>,
    ) -> Self {
        Self {
            inner,
            program,
            texture,
            outline,
            radius_px,
            texture_size,
            y_inverted,
            clip_changed,
            corner_scratch,
        }
    }
}

impl Element for ClippedSurfaceElement {
    fn id(&self) -> &Id {
        self.inner.id()
    }

    fn current_commit(&self) -> CommitCounter {
        self.inner.current_commit()
    }

    fn location(&self, scale: RenderScale<f64>) -> Point<i32, Physical> {
        self.inner.location(scale)
    }

    fn src(&self) -> Rectangle<f64, Buffer> {
        self.inner.src()
    }

    fn transform(&self) -> Transform {
        self.inner.transform()
    }

    fn geometry(&self, scale: RenderScale<f64>) -> Rectangle<i32, Physical> {
        self.inner.geometry(scale)
    }

    fn damage_since(
        &self,
        scale: RenderScale<f64>,
        commit: Option<CommitCounter>,
    ) -> DamageSet<i32, Physical> {
        if self.clip_changed {
            return DamageSet::from_slice(&[Rectangle::from_size(
                self.inner.geometry(scale).size,
            )]);
        }
        self.inner.damage_since(scale, commit)
    }

    fn opaque_regions(&self, scale: RenderScale<f64>) -> OpaqueRegions<i32, Physical> {
        let mut scratch = self.corner_scratch.borrow_mut();
        crate::window_shape::corner_trimmed_opaque_regions_into(
            &mut scratch,
            self.inner.opaque_regions(scale),
            self.inner.geometry(scale),
            self.outline,
            self.radius_px,
        );
        OpaqueRegions::from_slice(scratch.regions())
    }

    fn alpha(&self) -> f32 {
        self.inner.alpha()
    }

    fn kind(&self) -> Kind {
        self.inner.kind()
    }
}

impl RenderElement<GlesRenderer> for ClippedSurfaceElement {
    fn draw(
        &self,
        frame: &mut <GlesRenderer as smithay::backend::renderer::RendererSuper>::Frame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
    ) -> Result<(), <GlesRenderer as smithay::backend::renderer::RendererSuper>::Error> {
        // `TransformedElement` shifts `dst` when a capture renders a cropped
        // region. Reconstruct the outline relative to the element geometry so
        // the SDF keeps following the window instead of staying at the
        // unshifted output position.
        let inner_geometry = self.inner.geometry(1.0.into());
        let outline = outline_for_draw(inner_geometry, dst, self.outline);
        let uniforms = ClipSurfaceUniforms::new(
            src,
            dst,
            self.inner.transform(),
            self.texture_size,
            self.y_inverted,
            outline,
            self.radius_px,
        );
        frame
            .render_texture_from_to(
                &self.texture,
                src,
                dst,
                damage,
                opaque_regions,
                self.inner.transform(),
                self.inner.alpha(),
                Some(&self.program),
                &uniforms.uniforms(),
            )
            .map_err(Into::into)
    }

    fn underlying_storage(&self, _renderer: &mut GlesRenderer) -> Option<UnderlyingStorage<'_>> {
        // A clipped element must be composited, never scanned out directly.
        None
    }
}

/// The inward hairline of a window outline, drawn as one quad above the
/// clipped base and below `xdg_popup`s.
///
/// It reuses [`crate::window_shape::FRAME_SHADER`] with a 1x1 transparent
/// texture, so the border mask is the exact same SDF the offscreen path used.
pub struct WindowBorderElement {
    id: Id,
    texture: GlesTexture,
    program: GlesTexProgram,
    outline: Rectangle<i32, Physical>,
    uniforms: FrameUniforms,
    clip_changed: bool,
    base_changed: bool,
}

impl WindowBorderElement {
    pub(crate) fn new(
        id: Id,
        texture: GlesTexture,
        program: GlesTexProgram,
        outline: Rectangle<i32, Physical>,
        uniforms: FrameUniforms,
        clip_changed: bool,
        base_changed: bool,
    ) -> Self {
        Self {
            id,
            texture,
            program,
            outline,
            uniforms,
            clip_changed,
            base_changed,
        }
    }

    /// The outermost hairline band, in element-local pixels.
    fn hairline_damage(&self) -> DamageSet<i32, Physical> {
        let band = (self.uniforms.border_width.max(0.0).ceil() as i32)
            .saturating_add(1)
            .min(self.outline.size.w.min(self.outline.size.h));
        if band <= 0 {
            return DamageSet::default();
        }
        let w = self.outline.size.w;
        let h = self.outline.size.h;
        let middle_h = (h - band * 2).max(0);
        let rects = [
            Rectangle::new((0, 0).into(), (w, band).into()),
            Rectangle::new((0, h - band).into(), (w, band).into()),
            Rectangle::new((0, band).into(), (band, middle_h).into()),
            Rectangle::new((w - band, band).into(), (band, middle_h).into()),
        ];
        let rects: Vec<_> = rects
            .into_iter()
            .filter(|rect| !rect.is_empty())
            .collect();
        DamageSet::from_slice(&rects)
    }
}

impl Element for WindowBorderElement {
    fn id(&self) -> &Id {
        &self.id
    }

    fn current_commit(&self) -> CommitCounter {
        CommitCounter::from(1)
    }

    fn location(&self, _scale: RenderScale<f64>) -> Point<i32, Physical> {
        self.outline.loc
    }

    fn src(&self) -> Rectangle<f64, Buffer> {
        Rectangle::from_size(Size::<f64, Buffer>::from((1.0, 1.0)))
    }

    fn transform(&self) -> Transform {
        Transform::Normal
    }

    fn geometry(&self, _scale: RenderScale<f64>) -> Rectangle<i32, Physical> {
        self.outline
    }

    fn damage_since(
        &self,
        _scale: RenderScale<f64>,
        commit: Option<CommitCounter>,
    ) -> DamageSet<i32, Physical> {
        if commit != Some(CommitCounter::from(1)) {
            return DamageSet::from_slice(&[Rectangle::from_size(self.outline.size)]);
        }
        if self.clip_changed || self.base_changed {
            return self.hairline_damage();
        }
        DamageSet::default()
    }

    fn opaque_regions(&self, _scale: RenderScale<f64>) -> OpaqueRegions<i32, Physical> {
        OpaqueRegions::default()
    }

    fn alpha(&self) -> f32 {
        1.0
    }

    fn kind(&self) -> Kind {
        Kind::Unspecified
    }
}

impl RenderElement<GlesRenderer> for WindowBorderElement {
    fn draw(
        &self,
        frame: &mut <GlesRenderer as smithay::backend::renderer::RendererSuper>::Frame<'_, '_>,
        _src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        _opaque_regions: &[Rectangle<i32, Physical>],
    ) -> Result<(), <GlesRenderer as smithay::backend::renderer::RendererSuper>::Error> {
        // Use the draw-time destination so a capture translation shifts the
        // hairline with the rest of the window. Direct compositing always
        // passes exactly `self.outline`.
        let mut uniforms = self.uniforms;
        uniforms.clip_size = (dst.size.w as f32, dst.size.h as f32);
        frame
            .render_texture_from_to(
                &self.texture,
                Rectangle::from_size(Size::<f64, Buffer>::from((1.0, 1.0))),
                dst,
                damage,
                &[],
                Transform::Normal,
                1.0,
                Some(&self.program),
                &uniforms.uniforms(),
            )
            .map(|_| ())
            .map_err(Into::into)
    }

    fn underlying_storage(&self, _renderer: &mut GlesRenderer) -> Option<UnderlyingStorage<'_>> {
        None
    }
}

impl RenderElement<GlesRenderer> for TransformedElement {
    fn draw(
        &self,
        frame: &mut <GlesRenderer as smithay::backend::renderer::RendererSuper>::Frame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
    ) -> Result<(), <GlesRenderer as smithay::backend::renderer::RendererSuper>::Error> {
        self.inner.draw(frame, src, dst, damage, opaque_regions)
    }

    fn underlying_storage(&self, renderer: &mut GlesRenderer) -> Option<UnderlyingStorage<'_>> {
        self.inner.underlying_storage(renderer)
    }
}

/// Fractional scale of the output mapped at `origin`, falling back to the
/// primary output when no mapped output owns that origin.
fn output_scale_at(state: &State, origin: Point<i32, Logical>) -> f64 {
    let space = state.space();
    space
        .outputs()
        .find(|output| {
            space
                .output_geometry(output)
                .is_some_and(|geometry| geometry.loc == origin)
        })
        .unwrap_or_else(|| state.output())
        .current_scale()
        .fractional_scale()
}

/// Converts a logical rectangle to physical output coordinates.
pub fn physical_rect(rect: Rect) -> Rectangle<i32, Physical> {
    let logical = smithay::utils::Rectangle::<i32, Logical>::new(
        (rect.x, rect.y).into(),
        (rect.width, rect.height).into(),
    );
    logical.to_physical_precise_round(1.0)
}

/// Render elements for one window, positioned at its surface origin.
pub fn window_elements(
    window: &smithay::desktop::Window,
    location: Point<i32, Logical>,
    renderer: &mut GlesRenderer,
) -> Vec<SurfaceElement> {
    let mut popups = window_popup_elements(window, location, renderer);
    popups.extend(window_base_elements(window, location, renderer));
    popups
}

/// Client surface-tree elements for a window's base, excluding xdg_popups.
fn window_base_elements(
    window: &smithay::desktop::Window,
    location: Point<i32, Logical>,
    renderer: &mut GlesRenderer,
) -> Vec<SurfaceElement> {
    let Some(surface) = window.wl_surface() else {
        return Vec::new();
    };
    // The space draws an element at its location *minus* the client geometry
    // offset, which is where client-side decoration margins start.
    let origin = (location - window.geometry().loc).to_physical_precise_round(1.0);
    render_elements_from_surface_tree::<GlesRenderer, SurfaceElement>(
        renderer,
        &surface,
        origin,
        1.0,
        1.0,
        Kind::Unspecified,
    )
}

/// Floating `xdg_popup` elements for a window, positioned in output space.
fn window_popup_elements(
    window: &smithay::desktop::Window,
    location: Point<i32, Logical>,
    renderer: &mut GlesRenderer,
) -> Vec<SurfaceElement> {
    let Some(surface) = window.wl_surface() else {
        return Vec::new();
    };
    let geometry_loc = window.geometry().loc;
    let origin = (location - geometry_loc).to_physical_precise_round(1.0);
    let mut out = Vec::new();
    for (popup, popup_offset) in smithay::desktop::PopupManager::popups_for_surface(&surface) {
        let offset =
            (geometry_loc + popup_offset - popup.geometry().loc).to_physical_precise_round(1.0);
        out.extend(render_elements_from_surface_tree::<
            GlesRenderer,
            SurfaceElement,
        >(
            renderer,
            popup.wl_surface(),
            origin + offset,
            1.0,
            1.0,
            Kind::Unspecified,
        ));
    }
    out
}

/// Root surface-tree elements for a window at an explicit physical origin.
fn window_tree_elements_scaled(
    window: &smithay::desktop::Window,
    origin: Point<i32, Physical>,
    scale: RenderScale<f64>,
    renderer: &mut GlesRenderer,
) -> Vec<SurfaceElement> {
    let Some(surface) = window.wl_surface() else {
        return Vec::new();
    };
    render_elements_from_surface_tree::<GlesRenderer, SurfaceElement>(
        renderer,
        &surface,
        origin,
        scale,
        1.0,
        Kind::Unspecified,
    )
}

/// Floating `xdg_popup` elements at an explicit scaled origin.
fn window_popup_elements_scaled(
    window: &smithay::desktop::Window,
    location: Point<i32, Physical>,
    scale: RenderScale<f64>,
    renderer: &mut GlesRenderer,
) -> Vec<SurfaceElement> {
    let Some(surface) = window.wl_surface() else {
        return Vec::new();
    };
    let geometry_loc = window.geometry().loc;
    let mut out = Vec::new();
    for (popup, popup_offset) in smithay::desktop::PopupManager::popups_for_surface(&surface) {
        let offset =
            (geometry_loc + popup_offset - popup.geometry().loc).to_physical_precise_round(scale);
        out.extend(render_elements_from_surface_tree::<
            GlesRenderer,
            SurfaceElement,
        >(
            renderer,
            popup.wl_surface(),
            location + offset,
            scale,
            1.0,
            Kind::Unspecified,
        ));
    }
    out
}

/// Renders window base elements into a transparent offscreen texture at
/// `scale`, using the same orientation convention as offscreen scene textures.
fn render_scaled_base(
    renderer: &mut GlesRenderer,
    elements: &[UiElement],
    size: Size<i32, Physical>,
    scale: RenderScale<f64>,
) -> Result<GlesTexture, String> {
    use smithay::backend::renderer::utils::draw_render_elements;
    use smithay::backend::renderer::{Bind, Offscreen};

    let buffer_size = Size::<i32, Buffer>::from((size.w, size.h));
    let mut target = renderer
        .create_buffer(Fourcc::Argb8888, buffer_size)
        .map_err(|error| format!("create base texture: {error:?}"))?;
    {
        let mut framebuffer = renderer
            .bind(&mut target)
            .map_err(|error| format!("bind base texture: {error:?}"))?;
        let mut frame = Renderer::render(renderer, &mut framebuffer, size, SCENE_TEXTURE_TRANSFORM)
            .map_err(|error| format!("render base: {error:?}"))?;
        let full = Rectangle::from_size(size);
        frame
            .clear(Color32F::new(0.0, 0.0, 0.0, 0.0), &[full])
            .map_err(|error| format!("clear base: {error:?}"))?;
        draw_render_elements(&mut frame, scale, elements, &[full])
            .map_err(|error| format!("draw base: {error:?}"))?;
        // Flush GL commands lazily without blocking the CPU pipeline.
        drop(frame);
    }
    Ok(target)
}

/// Whether two logical rectangles share any area.
pub fn rectangles_overlap(a: Rect, b: Rect) -> bool {
    a.x < b.x + b.width && b.x < a.x + a.width && a.y < b.y + b.height && b.y < a.y + a.height
}

/// Render elements for the active IME candidate popups, front-to-back.
///
/// A `zwp_input_popup_surface_v2` has no `xdg_popup` role and is not part of any
/// window's surface tree, so nothing else in the scene would draw it: its
/// location is relative to the surface that owns the caret, which
/// [`State::surface_origin`] resolves into the global layout.
pub fn ime_popup_elements(
    state: &State,
    renderer: &mut GlesRenderer,
    origin: Point<i32, Logical>,
) -> Vec<UiElement> {
    use smithay::backend::renderer::element::surface::render_elements_from_surface_tree;
    let mut out = Vec::new();
    for popup in state.ime_popups() {
        if !popup.alive() {
            continue;
        }
        let Some(parent) = popup.get_parent() else {
            continue;
        };
        let Some(parent_origin) = state.surface_origin(&parent.surface) else {
            continue;
        };
        let location = parent_origin + popup.location() - origin;
        out.extend(
            render_elements_from_surface_tree::<GlesRenderer, SurfaceElement>(
                renderer,
                popup.wl_surface(),
                location.to_physical_precise_round(1.0),
                1.0,
                1.0,
                smithay::backend::renderer::element::Kind::Unspecified,
            )
            .into_iter()
            .map(UiElement::from),
        );
    }
    out
}

/// The drag-and-drop icon surface tree, anchored at the pointer.
pub fn dnd_icon_elements(
    state: &State,
    renderer: &mut GlesRenderer,
    origin: Point<i32, Logical>,
) -> Vec<UiElement> {
    use smithay::backend::renderer::element::surface::render_elements_from_surface_tree;
    let Some(icon) = state
        .dnd_icon()
        .filter(|icon| smithay::utils::IsAlive::alive(*icon))
    else {
        return Vec::new();
    };
    let location = (state.pointer_location() - origin.to_f64()).to_i32_round::<i32>();
    render_elements_from_surface_tree::<GlesRenderer, SurfaceElement>(
        renderer,
        icon,
        Point::<i32, Logical>::from((location.x, location.y)).to_physical_precise_round(1.0),
        1.0,
        1.0,
        smithay::backend::renderer::element::Kind::Unspecified,
    )
    .into_iter()
    .map(UiElement::from)
    .collect()
}

/// Moves a closing snapshot by `-origin`, keeping its geometry intact.
///
/// `TextureRenderElement` bakes its location into the element and exposes no
/// setter, so the shift goes through the same wrapper the window animation
/// uses: an identity scale about the origin with a pixel offset. A snapshot
/// captured in global space would otherwise be drawn off the right edge of the
/// first monitor when it belongs to the second.
fn shift_snapshot(
    element: TextureRenderElement<GlesTexture>,
    origin: Point<i32, Logical>,
) -> UiElement {
    if origin.x == 0 && origin.y == 0 {
        return UiElement::Snapshot(element);
    }
    UiElement::Scaled(Box::new(TransformedElement {
        inner: UiElement::Snapshot(element),
        center: (0.0, 0.0),
        scale: 1.0,
        alpha: 1.0,
        offset: (-origin.x, -origin.y),
        mapping: None,
    }))
}

/// Render elements for the layer surfaces in `layers`, front-to-back.
///
/// `layers` is listed front-to-back (the first entry is drawn on top), and
/// surfaces inside one layer are reversed because the layer map returns them
/// in stacking order, last-added on top.
/// Layer-surface elements for one output, relative to its top-left corner.
pub fn layer_elements_at(
    state: &State,
    renderer: &mut GlesRenderer,
    layers: &[smithay::wayland::shell::wlr_layer::Layer],
    origin: Point<i32, Logical>,
) -> Vec<SurfaceElement> {
    use smithay::backend::renderer::element::AsRenderElements;
    let surfaces = state.layer_surfaces_in_order();
    let mut out = Vec::new();
    for wanted in layers {
        if *wanted == smithay::wayland::shell::wlr_layer::Layer::Background {
            for (output, surface) in &state.extra_backgrounds {
                if output != state.output()
                    && state
                        .space
                        .output_geometry(output)
                        .is_some_and(|geo| geo.loc == origin)
                {
                    out.extend(surface.render_elements::<SurfaceElement>(
                        renderer,
                        (0, 0).into(),
                        output.current_scale().fractional_scale().into(),
                        1.0,
                    ));
                }
            }
        }
        for (surface, location) in surfaces.iter().rev() {
            // A collapsed shell surface is a 1x1 stub parked at the corner; it
            // has nothing to show and must not be drawn as a dot.
            if surface.layer() != *wanted || state.is_layer_collapsed(surface) {
                continue;
            }
            let local = *location - origin;
            out.extend(surface.render_elements::<SurfaceElement>(
                renderer,
                local.to_physical_precise_round(1.0),
                1.0.into(),
                1.0,
            ));
        }
    }
    out
}

/// Writes the current framebuffer to `path` as a binary PPM.
pub fn write_capture(
    renderer: &mut GlesRenderer,
    framebuffer: &GlesTarget<'_>,
    size: Size<i32, Physical>,
    path: &std::path::Path,
) {
    match read_framebuffer(renderer, framebuffer, size) {
        Ok(ppm) => match std::fs::write(path, ppm) {
            Ok(()) => info!(path = %path.display(), "captured frame"),
            Err(error) => warn!(%error, "failed to write capture"),
        },
        Err(error) => warn!(%error, "failed to read framebuffer"),
    }
}

/// Maximum thumbnail extent: sized for the enlarged Workspace Overview cells.
///
/// The overview's enlarged cells need more than the old 270x150 budget to
/// stay crisp; 420x260 preserves the 16:10 cell aspect while still keeping the
/// readback well below a window-sized texture.
pub const THUMB_MAX_W: u32 = 420;
/// Height counterpart of [`THUMB_MAX_W`].
pub const THUMB_MAX_H: u32 = 260;

/// Aspect-fits a window into the thumbnail budget.
#[must_use]
pub fn thumbnail_fit(width: i32, height: i32) -> (u32, u32) {
    if width <= 0 || height <= 0 {
        return (1, 1);
    }
    let scale =
        (f64::from(THUMB_MAX_W) / f64::from(width)).min(f64::from(THUMB_MAX_H) / f64::from(height));
    let fitted_w = (f64::from(width) * scale).round().max(1.0) as u32;
    let fitted_h = (f64::from(height) * scale).round().max(1.0) as u32;
    (
        fitted_w.clamp(1, THUMB_MAX_W),
        fitted_h.clamp(1, THUMB_MAX_H),
    )
}

/// Maps a window's full logical extent onto its fitted thumbnail target.
///
/// The scales are computed per axis so the right edge and the bottom edge both
/// land on (or within) the target; `thumbnail_fit` already preserved the
/// aspect ratio, so the two axes differ only by rounding.
#[must_use]
pub fn thumbnail_scale(logical: Size<i32, Logical>, width: u32, height: u32) -> RenderScale<f64> {
    RenderScale::from((
        f64::from(width) / f64::from(logical.w.max(1)),
        f64::from(height) / f64::from(logical.h.max(1)),
    ))
}

/// Captures top-down RGBA8 thumbnails for every mapped, non-minimized window.
///
/// Runs only when the shell asked (Workspace Overview opened). Each window is
/// rendered into its own small `GlesTexture` with the painted `geometry().loc`
/// shifted to `(0, 0)`, scaled to fit the thumbnail budget, and read back with
/// `copy_framebuffer` + `map_texture`. GL rows are bottom-up, so the copy is
/// reversed before it is written, never leaving a thumbnail upside-down.
///
/// Candidates come from [`State::thumbnail_candidates`], not the active
/// `Space`: the overview shows every workspace, and windows on other
/// workspaces are unmapped from the viewport but still have committed buffers.
pub fn capture_thumbnails(
    state: &mut State,
    renderer: &mut GlesRenderer,
    frame_program: Option<&GlesTexProgram>,
) {
    use smithay::backend::renderer::utils::draw_render_elements;
    use smithay::backend::renderer::{Bind, ExportMem, Frame, Offscreen};

    if !state.thumbnail_pending() {
        return;
    }
    if state.session_lock_active() {
        let _ = state.take_thumbnail_request();
        return;
    }
    // A clean fullscreen window owns the output: never pay for offscreen
    // thumbnail readbacks while the overview is closed.
    if state.fullscreen_direct_scanout_ready() && !state.drawer_open() {
        return;
    }
    let Some(generation) = state.take_thumbnail_request() else {
        return;
    };

    let dir = state.thumbnail_dir().to_path_buf();
    for (id, window) in state.thumbnail_candidates() {
        let geometry = window.geometry();
        // A surface that committed no buffer yet (or a degenerate configure)
        // has nothing to photograph; skip it instead of writing a blank file.
        if geometry.size.w <= 0 || geometry.size.h <= 0 {
            continue;
        }
        let server_decorated = state.is_server_decorated(id);
        let titlebar = if server_decorated {
            crate::state::SSD_TITLEBAR_HEIGHT
        } else {
            0
        };
        let outer = Size::<i32, Logical>::from((geometry.size.w, geometry.size.h + titlebar));
        let (width, height) = thumbnail_fit(outer.w, outer.h);
        // `render_elements` only uses the scale for surface-tree offsets: the
        // element geometry is scaled by the argument passed to
        // `draw_render_elements`. Both must get the same mapping or the frame
        // shows an unscaled 1020x620 corner of a 247x150 target.
        let thumb_scale = thumbnail_scale(outer, width, height);
        // The decorated thumbnail starts at the titlebar, so the client surface
        // is shifted down by the scaled titlebar height.
        let offset = (Point::<f64, Logical>::from((0.0, f64::from(titlebar)))
            - geometry.loc.to_f64())
        .to_physical_precise_round(thumb_scale);
        let popups: Vec<UiElement> =
            window_popup_elements_scaled(&window, offset, thumb_scale, renderer)
                .into_iter()
                .map(UiElement::from)
                .collect();
        let mut base: Vec<UiElement> =
            window_tree_elements_scaled(&window, offset, thumb_scale, renderer)
                .into_iter()
                .map(UiElement::from)
                .collect();
        if server_decorated
            && let Some(element) = state.ssd_element(id, renderer, Point::from((0, 0)))
        {
            base.push(UiElement::Ssd(element));
        }
        if base.is_empty() && popups.is_empty() {
            continue;
        }
        let params =
            crate::window_shape::frame_params(state.window_frame_request(Some(id), thumb_scale.x));
        let framed = params.needs_frame() && frame_program.is_some();
        let border_color = state.appearance().tokens().border;

        let buffer_size = Size::<i32, Buffer>::from((width as i32, height as i32));
        let physical_size = Size::<i32, Physical>::from((width as i32, height as i32));
        let full = Rectangle::from_size(physical_size);
        let mut target: GlesTexture = match renderer.create_buffer(Fourcc::Argb8888, buffer_size) {
            Ok(target) => target,
            Err(error) => {
                warn!(%error, "thumbnail offscreen allocation failed");
                continue;
            }
        };
        let pixels = (|| -> Result<Vec<u8>, String> {
            // Render the clipped base offscreen first so the frame shader can
            // round it; popups stay unclipped above it.
            let framed_base = if framed {
                Some(render_scaled_base(
                    renderer,
                    &base,
                    physical_size,
                    thumb_scale,
                )?)
            } else {
                None
            };
            let mut framebuffer = renderer
                .bind(&mut target)
                .map_err(|error| format!("bind: {error:?}"))?;
            // `Flipped180` matches the host path: GLES framebuffers are
            // Y-inverted relative to Wayland coordinates, and the row reversal
            // below then yields an upright top-down RGBA image.
            let mut frame = Renderer::render(
                renderer,
                &mut framebuffer,
                physical_size,
                Transform::Flipped180,
            )
            .map_err(|error| format!("render: {error:?}"))?;
            frame
                .clear(Color32F::new(0.09, 0.10, 0.12, 1.0), &[full])
                .map_err(|error| format!("clear: {error:?}"))?;
            if let Some(base_texture) = framed_base {
                let program = frame_program.ok_or_else(|| "frame shader missing".to_string())?;
                let framed_element = UiElement::Framed(Box::new(FramedWindowElement::new(
                    base_texture,
                    program.clone(),
                    full,
                    params,
                    border_color,
                    Vec::new(),
                )));
                draw_render_elements(&mut frame, 1.0, &[framed_element], &[full])
                    .map_err(|error| format!("draw base: {error:?}"))?;
                if !popups.is_empty() {
                    draw_render_elements(&mut frame, thumb_scale, &popups, &[full])
                        .map_err(|error| format!("draw popups: {error:?}"))?;
                }
            } else {
                let mut elements = popups;
                elements.extend(base);
                draw_render_elements(&mut frame, thumb_scale, &elements, &[full])
                    .map_err(|error| format!("draw: {error:?}"))?;
            }
            let _sync = frame
                .finish()
                .map_err(|error| format!("finish: {error:?}"))?;
            let region = Rectangle::<i32, Buffer>::from_size(buffer_size);
            let mapping = renderer
                .copy_framebuffer(&framebuffer, region, Fourcc::Abgr8888)
                .map_err(|error| format!("copy framebuffer: {error:?}"))?;
            let raw = renderer
                .map_texture(&mapping)
                .map_err(|error| format!("map texture: {error:?}"))?
                .to_vec();
            let stride = width as usize * 4;
            let mut top_down = Vec::with_capacity(stride * height as usize);
            for row in (0..height as usize).rev() {
                top_down.extend_from_slice(&raw[row * stride..(row + 1) * stride]);
            }
            Ok(top_down)
        })();
        let pixels = match pixels {
            Ok(pixels) => pixels,
            Err(error) => {
                warn!(%error, id, "thumbnail capture failed");
                continue;
            }
        };

        let path = dir.join(format!("win-{id}.rgba"));
        let temporary = dir.join(format!(".win-{id}.rgba.tmp"));
        if let Err(error) =
            std::fs::write(&temporary, &pixels).and_then(|()| std::fs::rename(&temporary, &path))
        {
            warn!(%error, "thumbnail write failed");
            let _ = std::fs::remove_file(&temporary);
            continue;
        }
        state.record_thumbnail(crate::state::ThumbnailRecord {
            id: id as u32,
            generation,
            width,
            height,
            path,
        });
    }
}

/// Converts GL bottom-up RGBA rows into a top-down image.
#[cfg(test)]
fn flip_rows_top_down(raw: &[u8], width: usize, height: usize) -> Vec<u8> {
    let stride = width * 4;
    let mut top_down = Vec::with_capacity(stride * height);
    for row in (0..height).rev() {
        top_down.extend_from_slice(&raw[row * stride..(row + 1) * stride]);
    }
    top_down
}

/// Crops `region` out of a bottom-up GL readback and returns top-down RGBA8.
///
/// `region` is in output-local physical pixels and must already be clamped to
/// the output. Cropping while flipping avoids allocating a full-output image
/// for a small capture region.
fn crop_rows_top_down(
    raw: &[u8],
    full_width: usize,
    full_height: usize,
    region: Rectangle<i32, Physical>,
) -> Result<Vec<u8>, String> {
    let full_stride = full_width
        .checked_mul(4)
        .ok_or_else(|| "output width overflows capture stride".to_owned())?;
    let expected = full_stride
        .checked_mul(full_height)
        .ok_or_else(|| "output height overflows capture size".to_owned())?;
    if raw.len() < expected {
        return Err(format!(
            "readback returned {} bytes, expected {expected}",
            raw.len()
        ));
    }
    let row_bytes = region.size.w as usize * 4;
    let mut out = Vec::with_capacity(row_bytes * region.size.h.max(0) as usize);
    for y in region.loc.y..region.loc.y + region.size.h {
        let source_row = full_height - 1 - y as usize;
        let start = source_row * full_stride + region.loc.x as usize * 4;
        out.extend_from_slice(&raw[start..start + row_bytes]);
    }
    Ok(out)
}

/// Intersects an output-local physical rectangle with `0..output_w x 0..output_h`.
///
/// Returns `None` when the result is empty or the requested size is not
/// positive, so callers can report an invalid capture instead of emitting a
/// zero-sized frame.
pub(crate) fn clamp_output_region(
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    output_w: i32,
    output_h: i32,
) -> Option<Rectangle<i32, Physical>> {
    if width <= 0 || height <= 0 || output_w <= 0 || output_h <= 0 {
        return None;
    }
    let x0 = i64::from(x).max(0);
    let y0 = i64::from(y).max(0);
    let x1 = (i64::from(x) + i64::from(width)).min(i64::from(output_w));
    let y1 = (i64::from(y) + i64::from(height)).min(i64::from(output_h));
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    Some(Rectangle::new(
        Point::<i32, Physical>::from((x0 as i32, y0 as i32)),
        Size::<i32, Physical>::from(((x1 - x0) as i32, (y1 - y0) as i32)),
    ))
}

/// Writes `bytes` to `path` through a temporary sibling and a rename, so a
/// reader never observes a half-written file.
fn write_atomic(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(".tmp");
    let temporary = std::path::PathBuf::from(temporary);
    let result = std::fs::write(&temporary, bytes).and_then(|()| std::fs::rename(&temporary, path));
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

/// Fourcc whose in-memory byte order spells `R, G, B, A`.
///
/// `glReadPixels(GL_RGBA, GL_UNSIGNED_BYTE)` always emits the channels in
/// RGBA order. On a little-endian host those four bytes read back as the u32
/// `0xAABBGGRR`, which is exactly `Fourcc::Abgr8888`; a big-endian host needs
/// the swapped fourcc to describe the same bytes. Spelling the choice out
/// keeps the file format pinned to `MemoryFormat::R8g8b8a8` instead of relying
/// on whichever view happens to work on the developer's machine.
pub(crate) fn screenshot_fourcc() -> Fourcc {
    if cfg!(target_endian = "little") {
        Fourcc::Abgr8888
    } else {
        Fourcc::Argb8888
    }
}

/// A capture region resolved to a crop-sized offscreen target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CaptureRegionLayout {
    /// Clamped output-local physical region.
    pub crop: Rectangle<i32, Physical>,
    /// Crop-sized rectangle at the offscreen target's origin.
    pub local: Rectangle<i32, Physical>,
}

/// Resolves a requested output region to its clamped crop and the local
/// rectangle rendered into the offscreen target.
///
/// Rendering only `crop.size` (instead of the whole output and cropping after
/// `glReadPixels`) turns a 1x1 AutoClickIf sample into a 1x1 render/readback
/// instead of a full-mode one. Scene elements are translated by `-crop.loc`
/// before they are drawn, so the pixels are identical to the same area of a
/// full-output capture.
pub(crate) fn capture_region_layout(
    region: Option<Rectangle<i32, Physical>>,
    output: Size<i32, Physical>,
) -> Option<CaptureRegionLayout> {
    let crop = match region {
        Some(region) => clamp_output_region(
            region.loc.x,
            region.loc.y,
            region.size.w,
            region.size.h,
            output.w,
            output.h,
        )?,
        None => {
            if output.w <= 0 || output.h <= 0 {
                return None;
            }
            Rectangle::from_size(output)
        }
    };
    Some(CaptureRegionLayout {
        crop,
        local: Rectangle::from_size(crop.size),
    })
}

/// Maps a normalized Waydroid point to the single output pixel it samples.
fn sample_point_region(
    global: Point<f64, Logical>,
    origin: Point<i32, Logical>,
    size: Size<i32, Physical>,
    scale: f64,
) -> Option<Rectangle<i32, Physical>> {
    let px = ((global.x - f64::from(origin.x)) * scale).floor() as i32;
    let py = ((global.y - f64::from(origin.y)) * scale).floor() as i32;
    if px < 0 || py < 0 || px >= size.w || py >= size.h {
        return None;
    }
    Some(Rectangle::new(Point::from((px, py)), Size::from((1, 1))))
}

/// Shifts every scene element so `crop.loc` becomes the target origin.
fn localize_capture_elements(
    elements: Vec<UiElement>,
    crop: Rectangle<i32, Physical>,
) -> Vec<UiElement> {
    if crop.loc.x == 0 && crop.loc.y == 0 {
        return elements;
    }
    let offset = (-crop.loc.x, -crop.loc.y);
    elements
        .into_iter()
        .map(|inner| {
            UiElement::Scaled(Box::new(TransformedElement {
                inner,
                center: (0.0, 0.0),
                scale: 1.0,
                alpha: 1.0,
                offset,
                mapping: None,
            }))
        })
        .collect()
}

/// Builds the scene elements for one capture, optionally with the cursor, and
/// translates them into the crop target's local coordinate space.
fn capture_scene_elements(
    state: &State,
    renderer: &mut GlesRenderer,
    scene: &mut Scene,
    origin: Point<i32, Logical>,
    size: Size<i32, Physical>,
    scale: f64,
    include_cursor: bool,
    crop: Rectangle<i32, Physical>,
) -> Vec<UiElement> {
    let mut elements = scene.scene_elements_at_for_capture(state, renderer, origin, size, scale);
    if include_cursor {
        let pointer = state.pointer_location() - origin.to_f64();
        if crate::kms::cursor_pointer_inside(pointer, size, scale) {
            let cursors = crate::kms::cursor_elements(
                renderer,
                state.cursor_status(),
                pointer,
                scale,
                &mut scene.capture_cursor_cache,
                state.keymapper_touch_reticle(),
            );
            if !cursors.is_empty() {
                elements.splice(0..0, cursors);
            }
        }
    }
    localize_capture_elements(elements, crop)
}

/// A readback submitted on one tick and mapped on the next.
pub(crate) struct PendingReadback {
    mapping: GlesMapping,
    width: i32,
    height: i32,
}

/// Submits a full-target GPU-to-CPU readback of an existing offscreen
/// texture without mapping it. Used by the shared capture pipeline.
pub(crate) fn submit_texture_readback(
    renderer: &mut GlesRenderer,
    texture: &mut GlesTexture,
    size: Size<i32, Physical>,
) -> Result<PendingReadback, String> {
    use smithay::backend::renderer::{Bind, ExportMem};

    if size.w <= 0 || size.h <= 0 {
        return Err(format!("capture readback has no area ({}x{})", size.w, size.h));
    }
    let framebuffer = renderer
        .bind(texture)
        .map_err(|error| format!("bind shared readback: {error:?}"))?;
    let region = Rectangle::<i32, Buffer>::from_size(Size::from((size.w, size.h)));
    let mapping = renderer
        .copy_framebuffer(&framebuffer, region, screenshot_fourcc())
        .map_err(|error| format!("copy shared readback: {error:?}"))?;
    drop(framebuffer);
    Ok(PendingReadback {
        mapping,
        width: size.w,
        height: size.h,
    })
}

/// Maps a `submit_texture_readback` mapping and copies the tightly packed
/// top-down RGBA8 pixels into a shared buffer.
pub(crate) fn collect_readback_pixels(
    renderer: &mut GlesRenderer,
    pending: PendingReadback,
) -> Result<Vec<u8>, String> {
    use smithay::backend::renderer::ExportMem;

    let raw = renderer
        .map_texture(&pending.mapping)
        .map_err(|error| format!("map shared readback: {error:?}"))?;
    let expected = (pending.width.max(0) as usize)
        .checked_mul(pending.height.max(0) as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| "shared readback dimensions overflow".to_owned())?;
    if raw.len() < expected {
        return Err(format!(
            "shared readback is {} bytes, expected {expected}",
            raw.len()
        ));
    }
    Ok(raw[..expected].to_vec())
}

/// One captured output region as top-down RGBA8 pixels.
pub(crate) struct CapturedPixels {
    /// Width in pixels after region clamping.
    pub width: i32,
    /// Height in pixels after region clamping.
    pub height: i32,
    /// Top-down RGBA8 pixels, tightly packed (`width * height * 4` bytes).
    pub pixels: Vec<u8>,
}

/// Builds one output's full frame for `ext-image-copy-capture`.
///
/// The returned elements are already translated into output-local physical
/// coordinates and include the compositor cursor only when the client asked
/// for `paint_cursors`. `OutputDamageTracker` consumes them directly.
pub(crate) fn capture_output_elements(
    state: &State,
    renderer: &mut GlesRenderer,
    scene: &mut Scene,
    origin: Point<i32, Logical>,
    size: Size<i32, Physical>,
    scale: f64,
    include_cursor: bool,
) -> Vec<UiElement> {
    capture_scene_elements(
        state,
        renderer,
        scene,
        origin,
        size,
        scale,
        include_cursor,
        Rectangle::from_size(size),
    )
}

/// Renders one output (or a clamped output-local region) offscreen.
///
/// `scale` is the output's fractional scale, used to place the cursor with its
/// hotspot in physical pixels relative to the output origin. The offscreen
/// framebuffer is always unbound before returning, whether the capture
/// succeeds or fails, so the scanout renderer never inherits it.
pub(crate) fn render_output_region(
    state: &State,
    renderer: &mut GlesRenderer,
    scene: &mut Scene,
    origin: Point<i32, Logical>,
    size: Size<i32, Physical>,
    scale: f64,
    include_cursor: bool,
    region: Option<Rectangle<i32, Physical>>,
) -> Result<CapturedPixels, String> {
    use smithay::backend::renderer::utils::draw_render_elements;
    use smithay::backend::renderer::{Bind, ExportMem, Frame, Offscreen};

    if state.session_lock_active() {
        return Err("session is locked".to_owned());
    }
    if size.w <= 0 || size.h <= 0 {
        return Err(format!(
            "output has no drawable area ({}x{})",
            size.w, size.h
        ));
    }
    let plan = capture_region_layout(region, size)
        .ok_or_else(|| "capture region is empty after clipping".to_owned())?;
    let elements = capture_scene_elements(
        state,
        renderer,
        scene,
        origin,
        size,
        scale,
        include_cursor,
        plan.crop,
    );
    let buffer_size =
        Size::<i32, Buffer>::from((plan.crop.size.w, plan.crop.size.h));
    let fourcc = screenshot_fourcc();
    let mut target: GlesTexture = renderer
        .create_buffer(fourcc, buffer_size)
        .map_err(|error| format!("offscreen allocation: {error:?}"))?;
    let mut framebuffer = renderer
        .bind(&mut target)
        .map_err(|error| format!("bind: {error:?}"))?;
    let pixels = (|| {
        let mut frame = Renderer::render(
            renderer,
            &mut framebuffer,
            plan.crop.size,
            Transform::Flipped180,
        )
        .map_err(|error| format!("render: {error:?}"))?;
        frame
            .clear(BACKDROP, &[plan.local])
            .map_err(|error| format!("clear: {error:?}"))?;
        draw_render_elements(&mut frame, 1.0, &elements, &[plan.local])
            .map_err(|error| format!("draw: {error:?}"))?;
        let _sync = frame
            .finish()
            .map_err(|error| format!("finish: {error:?}"))?;
        let region = Rectangle::<i32, Buffer>::from_size(buffer_size);
        let mapping = renderer
            .copy_framebuffer(&framebuffer, region, fourcc)
            .map_err(|error| format!("copy framebuffer: {error:?}"))?;
        let raw = renderer
            .map_texture(&mapping)
            .map_err(|error| format!("map texture: {error:?}"))?;
        crop_rows_top_down(
            raw,
            plan.crop.size.w as usize,
            plan.crop.size.h as usize,
            plan.local,
        )
    })();
    // Release the offscreen target before returning. Every renderer call that
    // follows binds its own target first (`DrmCompositor::render_frame` binds
    // the swapchain), so the capture can never leave the scanout render
    // pointing at this texture, whether it succeeded or failed half-way.
    drop(framebuffer);
    let pixels = pixels?;
    Ok(CapturedPixels {
        width: plan.crop.size.w,
        height: plan.crop.size.h,
        pixels,
    })
}

/// Renders the clean desktop of one output and returns top-down RGBA8 pixels.
///
/// The target is a detached texture, never the scanout buffer: a capture can
/// run at any point in the tick without disturbing the frame `DrmCompositor`
/// is about to submit. The offscreen framebuffer is unbound again before
/// returning so a failed or successful capture can never leave the GL context
/// pointing at it.
fn render_output_pixels(
    state: &State,
    renderer: &mut GlesRenderer,
    scene: &mut Scene,
    origin: Point<i32, Logical>,
    size: Size<i32, Physical>,
    scale: f64,
    include_cursor: bool,
    region: Option<Rectangle<i32, Physical>>,
) -> Result<CapturedPixels, String> {
    render_output_region(
        state,
        renderer,
        scene,
        origin,
        size,
        scale,
        include_cursor,
        region,
    )
}

/// Captures the active output if a screenshot was requested.
///
/// The offscreen render uses [`Scene::scene_elements_at`] only, so the saved
/// image is the clean desktop without any cursor element, and it never
/// depends on whether the frame on screen was direct-scanned out. The file is
/// written atomically to `delima-shots-<pid>/shot-<gen>.rgba` and announced
/// to the shell with [`Command::ScreenshotCaptured`].
/// Returns the GPU-to-CPU bytes read back, for the optional perf log.
pub fn capture_pending_screenshot(
    state: &mut State,
    renderer: &mut GlesRenderer,
    scene: &mut Scene,
    origin: Point<i32, Logical>,
    size: Size<i32, Physical>,
) -> u64 {
    if state.session_lock_active() {
        if let Some(region) = state.take_screenshot_request() {
            report_empty_capture(state, region);
        }
        return 0;
    }
    let Some(region) = state.take_screenshot_request() else {
        return 0;
    };
    let scale = output_scale_at(state, origin);
    let captured =
        match render_output_pixels(state, renderer, scene, origin, size, scale, false, None) {
            Ok(captured) => captured,
            Err(error) => {
                warn!(
                    %error,
                    width = size.w,
                    height = size.h,
                    "screenshot capture failed"
                );
                report_empty_capture(state, region);
                return 0;
            }
        };
    let readback_bytes =
        captured.width.max(0) as u64 * captured.height.max(0) as u64 * 4;
    let pixels = captured.pixels;
    let generation = state.next_screenshot_generation();
    let dir = state.screenshot_dir().to_path_buf();
    let path = dir.join(format!("shot-{generation}.rgba"));
    if let Err(error) = write_atomic(&path, &pixels) {
        warn!(%error, "screenshot write failed");
        report_empty_capture(state, region);
        return readback_bytes;
    }
    // Keep a short history; older captures were consumed long ago.
    if let Some(stale) = generation.checked_sub(8) {
        let _ = std::fs::remove_file(dir.join(format!("shot-{stale}.rgba")));
    }
    state.broadcast(&crate::ipc::Command::ScreenshotCaptured {
        width: size.w as u32,
        height: size.h as u32,
        path,
        region,
    });
    readback_bytes
}

/// Samples one normalized point inside the focused Waydroid window from the
/// current rendered output.
///
/// Samples are cached per pixel coordinate for the duration of one service
/// call, so several AutoClickIf rules that observe the same point share one
/// 1x1 offscreen render and one 4-byte readback.
fn sample_waydroid_pixel(
    state: &State,
    renderer: &mut GlesRenderer,
    scene: &mut Scene,
    origin: Point<i32, Logical>,
    size: Size<i32, Physical>,
    scale: f64,
    point: (f64, f64),
    cache: &mut std::collections::BTreeMap<(i32, i32), Option<[u8; 3]>>,
    readback_bytes: &mut u64,
) -> Option<[u8; 3]> {
    let target = state.keymapper_touch_target()?;
    let global = target.global_point(point);
    let region = sample_point_region(global, origin, size, scale)?;
    let key = (region.loc.x, region.loc.y);
    if let Some(cached) = cache.get(&key) {
        return *cached;
    }
    let sample = render_output_region(
        state,
        renderer,
        scene,
        origin,
        size,
        scale,
        false,
        Some(region),
    )
    .ok()
    .and_then(|captured| {
        let pixels = captured.pixels;
        (pixels.len() >= 4).then(|| [pixels[0], pixels[1], pixels[2]])
    });
    if sample.is_some() {
        *readback_bytes += 4;
    }
    cache.insert(key, sample);
    sample
}

/// Services shell `SampleWaydroidPixel` requests and AutoClickIf rule samples
/// for one rendered output and returns the GPU-to-CPU bytes read back.
pub(crate) fn service_keymapper_pixel_samples(
    state: &mut State,
    renderer: &mut GlesRenderer,
    scene: &mut Scene,
    origin: Point<i32, Logical>,
    size: Size<i32, Physical>,
    scale: f64,
) -> u64 {
    let pixel_requests = state.take_keymapper_pixel_requests();
    let auto_requests = state.take_keymapper_auto_sample_requests();
    if pixel_requests.is_empty() && auto_requests.is_empty() {
        return 0;
    }
    if state.session_lock_active() {
        for (_, _, request_id) in pixel_requests {
            state.reply_waydroid_pixel_sample(request_id, [0, 0, 0]);
        }
        return 0;
    }
    let mut readback_bytes = 0;
    let mut cache = std::collections::BTreeMap::new();
    for (x, y, request_id) in pixel_requests {
        let rgb = sample_waydroid_pixel(
            state,
            renderer,
            scene,
            origin,
            size,
            scale,
            (x, y),
            &mut cache,
            &mut readback_bytes,
        )
        .unwrap_or([0, 0, 0]);
        state.reply_waydroid_pixel_sample(request_id, rgb);
    }
    if !auto_requests.is_empty() {
        let mut samples = std::collections::BTreeMap::new();
        for (id, x, y) in auto_requests {
            if let Some(rgb) = sample_waydroid_pixel(
                state,
                renderer,
                scene,
                origin,
                size,
                scale,
                (x, y),
                &mut cache,
                &mut readback_bytes,
            ) {
                samples.insert(id, rgb);
            }
        }
        if !samples.is_empty() {
            state.tick_keymapper_auto_clicks_with(&samples, Instant::now());
        }
    }
    readback_bytes
}

/// Announces a capture that produced no pixels.
///
/// The request was already consumed, so staying silent would leave the shell
/// waiting for a reply that never comes. A zero-sized capture is the protocol's
/// explicit "nothing to show": the shell logs it and dismisses the picker
/// instead of hanging on a screenshot that will never arrive.
fn report_empty_capture(state: &mut State, region: bool) {
    state.broadcast(&empty_capture(region));
}

/// The zero-sized result a failed capture reports.
fn empty_capture(region: bool) -> crate::ipc::Command {
    crate::ipc::Command::ScreenshotCaptured {
        width: 0,
        height: 0,
        path: std::path::PathBuf::new(),
        region,
    }
}

/// Renders one window into an offscreen texture sized `width`x`height`.
///
/// Elements are built at the texture's origin: the client surface starts below
/// the titlebar, and its shadow margin shifts the buffer box left and up.
/// Returns `Ok(None)` when the window has nothing to draw (a client that
/// destroyed its buffers leaves an empty element list).
pub fn render_window_snapshot(
    state: &State,
    renderer: &mut GlesRenderer,
    id: usize,
    window: &smithay::desktop::Window,
    titlebar: i32,
    width: i32,
    height: i32,
    frame_program: Option<&GlesTexProgram>,
) -> Result<Option<GlesTexture>, String> {
    use smithay::backend::renderer::utils::draw_render_elements;
    use smithay::backend::renderer::{Bind, Offscreen};

    let geometry = window.geometry();
    if geometry.size.w <= 0 || geometry.size.h <= 0 {
        return Ok(None);
    }
    let snapshot_location = Point::<i32, Logical>::from((0, titlebar));
    let mut base: Vec<UiElement> = window_base_elements(window, snapshot_location, renderer)
        .into_iter()
        .map(UiElement::from)
        .collect();
    let popups: Vec<UiElement> = window_popup_elements(window, snapshot_location, renderer)
        .into_iter()
        .map(UiElement::from)
        .collect();
    if titlebar > 0
        && let Some(element) = state.ssd_element(id, renderer, Point::from((0, 0)))
    {
        base.push(UiElement::Ssd(element));
    }
    if base.is_empty() && popups.is_empty() {
        return Ok(None);
    }
    let size = Size::<i32, Physical>::from((width, height));
    let params = crate::window_shape::frame_params(state.window_frame_request(Some(id), 1.0));
    let border_color = state.appearance().tokens().border;
    let buffer_size = Size::<i32, Buffer>::from((width, height));
    let mut target = renderer
        .create_buffer(Fourcc::Argb8888, buffer_size)
        .map_err(|error| format!("create: {error:?}"))?;
    let full = Rectangle::from_size(size);
    let framed_base = if params.needs_frame() && frame_program.is_some() {
        Some(render_scaled_base(
            renderer,
            &base,
            size,
            RenderScale::from(1.0),
        )?)
    } else {
        None
    };
    {
        let mut framebuffer = renderer
            .bind(&mut target)
            .map_err(|error| format!("bind: {error:?}"))?;
        let mut frame = Renderer::render(renderer, &mut framebuffer, size, SCENE_TEXTURE_TRANSFORM)
            .map_err(|error| format!("render: {error:?}"))?;
        frame
            .clear(Color32F::new(0.0, 0.0, 0.0, 0.0), &[full])
            .map_err(|error| format!("clear: {error:?}"))?;
        if let Some(base_texture) = framed_base {
            let program = frame_program.ok_or_else(|| "frame shader missing".to_string())?;
            let framed = UiElement::Framed(Box::new(FramedWindowElement::new(
                base_texture,
                program.clone(),
                full,
                params,
                border_color,
                Vec::new(),
            )));
            draw_render_elements(&mut frame, 1.0, &[framed], &[full])
                .map_err(|error| format!("draw base: {error:?}"))?;
            if !popups.is_empty() {
                draw_render_elements(&mut frame, 1.0, &popups, &[full])
                    .map_err(|error| format!("draw popups: {error:?}"))?;
            }
        } else {
            let mut elements = popups;
            elements.extend(base);
            draw_render_elements(&mut frame, 1.0, &elements, &[full])
                .map_err(|error| format!("draw: {error:?}"))?;
        }
    }
    Ok(Some(target))
}

/// Keeps one recent frame of every live window for its close animation.
///
/// A GTK/CSD client closed with `[X]` commonly detaches its `wl_buffer` and
/// destroys its `wl_surface` in the *same* dispatch batch as
/// `toplevel_destroyed`, so by the time the close animation starts there is no
/// surface tree left to photograph and the window would vanish instantly. The
/// frame captured here is promoted to the closing snapshot in that case.
///
/// Only windows marked dirty since their last capture are rendered, at most
/// once per `CLOSE_CACHE_INTERVAL`: an idle desktop does zero GPU work here,
/// and a 144Hz client cannot force a second full render every frame.
pub fn capture_close_cache(
    state: &mut State,
    renderer: &mut GlesRenderer,
    frame_program: Option<&GlesTexProgram>,
) {
    use smithay::backend::renderer::element::texture::TextureBuffer;

    if state.session_lock_active() {
        return;
    }
    // A clean fullscreen client must own the GPU exclusively: re-rendering it
    // into an offscreen close-cache texture every 120ms stalls scanout and
    // breaks buffer exclusivity.
    if state.fullscreen_direct_scanout_ready() {
        return;
    }
    let now = Instant::now();
    let ids = state.take_close_cache_captures(now);
    if ids.is_empty() {
        return;
    }
    let output = state.output_size();
    for id in ids {
        let Some((window, outer, titlebar)) = state.close_cache_target(id) else {
            continue;
        };
        // A frame larger than the output is clamped: this is a transition, not
        // a screenshot, and a 4K texture per window is not worth the memory.
        let width = outer.width.clamp(1, output.0.max(1));
        let height = outer.height.clamp(1, output.1.max(1));
        match render_window_snapshot(
            state,
            renderer,
            id,
            &window,
            titlebar,
            width,
            height,
            frame_program,
        ) {
            Ok(Some(texture)) => {
                let buffer = TextureBuffer::from_texture(
                    renderer,
                    texture,
                    1,
                    SCENE_TEXTURE_TRANSFORM,
                    None,
                );
                state.finish_close_cache_capture(
                    id,
                    buffer,
                    Rect::new(outer.x, outer.y, width, height),
                );
            }
            // Nothing painted yet: keep the old frame, if any.
            Ok(None) => {}
            Err(error) => warn!(%error, id, "close cache capture failed"),
        }
    }
}

/// Renders each pending closing window into a texture, once.
///
/// A destroyed toplevel has no surface tree left to sample, so the frame is
/// frozen as soon as the render loop sees the request. The client's buffers are
/// still alive while the entry holds the `Window`; a client that destroyed them
/// in the same dispatch batch produces nothing here, and the entry then falls
/// back to the frame [`capture_close_cache`] kept for it.
pub fn capture_closing_snapshots(
    state: &mut State,
    renderer: &mut GlesRenderer,
    frame_program: Option<&GlesTexProgram>,
) {
    use smithay::backend::renderer::element::texture::TextureBuffer;

    if state.session_lock_active() {
        return;
    }
    let captures = state.take_close_captures();
    if captures.is_empty() {
        return;
    }
    let output = state.output_size();
    for (id, window, outer, titlebar) in captures {
        // A snapshot larger than the output is clamped: the animation is a
        // brief transition, and a 4K texture per closing window is not worth
        // the transient memory.
        let width = outer.width.clamp(1, output.0.max(1));
        let height = outer.height.clamp(1, output.1.max(1));
        match render_window_snapshot(
            state,
            renderer,
            id,
            &window,
            titlebar,
            width,
            height,
            frame_program,
        ) {
            Ok(Some(texture)) => {
                let buffer = TextureBuffer::from_texture(
                    renderer,
                    texture,
                    1,
                    SCENE_TEXTURE_TRANSFORM,
                    None,
                );
                state.finish_close_capture(id, buffer, Rect::new(outer.x, outer.y, width, height));
            }
            Ok(None) => state.drop_close_capture(id),
            Err(error) => {
                warn!(%error, id, "closing snapshot capture failed");
                state.drop_close_capture(id);
            }
        }
    }
}

/// Reads the scanout back and encodes it as a binary PPM.
///
/// Used by `--capture` to prove what the compositor actually drew, which a log
/// line cannot show.
pub fn read_framebuffer(
    renderer: &mut GlesRenderer,
    framebuffer: &GlesTarget<'_>,
    size: Size<i32, Physical>,
) -> Result<Vec<u8>, String> {
    use smithay::backend::renderer::ExportMem;

    let region = Rectangle::<i32, Buffer>::from_size((size.w, size.h).into());
    let mapping = renderer
        .copy_framebuffer(framebuffer, region, Fourcc::Abgr8888)
        .map_err(|error| format!("copy framebuffer: {error:?}"))?;
    let pixels = renderer
        .map_texture(&mapping)
        .map_err(|error| format!("map texture: {error:?}"))?
        .to_vec();

    let mut out = format!("P6\n{} {}\n255\n", size.w, size.h).into_bytes();
    out.reserve(pixels.len() / 4 * 3);
    // GL reads bottom-up; PPM wants top-down.
    for row in (0..size.h).rev() {
        let start = (row * size.w * 4) as usize;
        let row = &pixels[start..start + (size.w * 4) as usize];
        for pixel in row.as_chunks::<4>().0 {
            // ABGR8888 little-endian byte order is R, G, B, A.
            out.extend_from_slice(&pixel[..3]);
        }
    }
    Ok(out)
}

/// Renders the scene into an offscreen texture for framed windows.
pub fn render_scene_to_texture<E>(
    renderer: &mut GlesRenderer,
    elements: &[E],
    size: Size<i32, Physical>,
    clear: Color32F,
) -> Result<GlesTexture, String>
where
    E: RenderElement<GlesRenderer>,
{
    use smithay::backend::renderer::utils::draw_render_elements;
    use smithay::backend::renderer::{Bind, Offscreen};

    let buffer_size = Size::<i32, Buffer>::from((size.w, size.h));
    let mut target: GlesTexture = renderer
        .create_buffer(Fourcc::Argb8888, buffer_size)
        .map_err(|error| format!("create scene texture: {error:?}"))?;
    // Fill with the backdrop first so transparent regions are not garbage.
    let mut framebuffer = renderer
        .bind(&mut target)
        .map_err(|error| format!("bind scene texture: {error:?}"))?;
    let mut frame = Renderer::render(renderer, &mut framebuffer, size, SCENE_TEXTURE_TRANSFORM)
        .map_err(|error| format!("render scene: {error:?}"))?;
    let full = Rectangle::from_size(size);
    frame
        .clear(clear, &[full])
        .map_err(|error| format!("clear scene: {error:?}"))?;
    draw_render_elements(&mut frame, 1.0, elements, &[full])
        .map_err(|error| format!("draw scene: {error:?}"))?;
    drop(frame);
    drop(framebuffer);
    Ok(target)
}

/// Rasterized launch placeholder card textures.
struct LaunchCardBuffers {
    key: LaunchCardKey,
    background: MemoryRenderBuffer,
    content: MemoryRenderBuffer,
    pill: MemoryRenderBuffer,
}

#[derive(Clone, Debug, PartialEq)]
struct LaunchCardKey {
    appearance: Appearance,
    pixel_scale: i32,
    name: String,
    icon: String,
}

/// Owns the per-backend frame shader and caches.
pub struct Scene {
    frame_program: Option<GlesTexProgram>,
    /// Offscreen framed-window textures cached across frames, keyed by the
    /// window id and invalidated by commits, size, frame parameters or border
    /// color. Moving a window or moving only the cursor reuses them.
    frame_cache: WindowFrameCache,
    /// Live (present, non-fullscreen) window ids at the last cache prune.
    frame_cache_live: Option<HashSet<usize>>,
    /// Theme/client cursor bitmaps used by offscreen captures that include the
    /// cursor, kept across captures so the XCursor theme is loaded once.
    pub(crate) capture_cursor_cache: crate::kms::CursorCache,
    /// Opaque fallback painted beneath lock surfaces, one per output origin so
    /// differently sized outputs cannot churn each other's commit counters.
    lock_backdrops: HashMap<(i32, i32), SolidColorBuffer>,
    /// Solid fill of the top-edge maximize preview, allocated on first use.
    drag_preview: Option<SolidColorBuffer>,
    /// Rasterized placeholder cards keyed by launch token.
    launch_cards: HashMap<u64, LaunchCardBuffers>,
    /// System sans font shared by placeholder cards, loaded on first use.
    launch_font: Option<Font>,
    launch_font_loaded: bool,
}

impl Scene {
    /// Empty scene for protocol tests that exercise capture without a GPU.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn new_for_tests() -> Self {
        Self {
            frame_program: None,
            frame_cache: WindowFrameCache::new(),
            frame_cache_live: None,
            capture_cursor_cache: crate::kms::CursorCache::default(),
            lock_backdrops: HashMap::new(),
            drag_preview: None,
            launch_cards: HashMap::new(),
            launch_font: None,
            launch_font_loaded: false,
        }
    }

    /// Compiles the window frame shader once.
    #[must_use]
    pub fn new(renderer: &mut GlesRenderer) -> Self {
        let frame_program = match crate::window_shape::compile_frame_program(renderer) {
            Ok(program) => Some(program),
            Err(error) => {
                warn!(%error, "window frame shader unavailable; windows stay unclipped");
                None
            }
        };
        let mut frame_cache = WindowFrameCache::new();
        frame_cache.clip_program = match crate::window_shape::compile_clip_surface_program(renderer) {
            Ok(program) => Some(program),
            Err(error) => {
                warn!(
                    %error,
                    "window clip-surface shader unavailable; windows use the offscreen frame"
                );
                None
            }
        };
        frame_cache.border_program = match crate::window_shape::compile_border_program(renderer) {
            Ok(program) => Some(program),
            Err(error) => {
                warn!(
                    %error,
                    "window border shader unavailable; direct frames fall back"
                );
                None
            }
        };
        frame_cache.border_texture = match renderer.import_memory(
            &[0, 0, 0, 0],
            Fourcc::Abgr8888,
            Size::<i32, Buffer>::from((1, 1)),
            false,
        ) {
            Ok(texture) => Some(texture),
            Err(error) => {
                warn!(%error, "window border texture unavailable; direct frames fall back");
                None
            }
        };
        Self {
            frame_program,
            frame_cache,
            frame_cache_live: None,
            capture_cursor_cache: crate::kms::CursorCache::default(),
            lock_backdrops: HashMap::new(),
            drag_preview: None,
            launch_cards: HashMap::new(),
            launch_font: None,
            launch_font_loaded: false,
        }
    }

    /// Rasterizes any missing/outdated launch placeholder cards and builds
    /// their scene elements at `now`.
    fn launch_placeholder_elements(
        &mut self,
        state: &State,
        renderer: &mut GlesRenderer,
        scale: f64,
    ) -> Vec<UiElement> {
        let now = Instant::now();
        let views = state.launch_placeholder_views(now);
        let active: Vec<u64> = state.launch_placeholder_tokens(now);
        self.launch_cards
            .retain(|token, _| active.contains(token));
        if views.is_empty() {
            return Vec::new();
        }
        if !self.launch_font_loaded {
            self.launch_font = load_launch_font();
            self.launch_font_loaded = true;
        }
        let appearance = state.appearance();
        let pixel_scale = scale.round().clamp(1.0, 3.0) as i32;
        let mut out = Vec::new();
        for view in views {
            let key = LaunchCardKey {
                appearance,
                pixel_scale,
                name: view.name.clone(),
                icon: view.icon.clone(),
            };
            let needs_build = self
                .launch_cards
                .get(&view.token)
                .is_none_or(|card| card.key != key);
            if needs_build {
                let card = build_launch_card(&key, self.launch_font.as_ref());
                self.launch_cards.insert(view.token, card);
            }
            let Some(card) = self.launch_cards.get(&view.token) else {
                continue;
            };
            let mut elements = Vec::new();
            if view.pill_alpha > 0.0 {
                let sx = f64::from(view.card_rect.width) / f64::from(crate::animate::LAUNCH_CARD_WIDTH);
                let sy = f64::from(view.card_rect.height) / f64::from(crate::animate::LAUNCH_CARD_HEIGHT);
                let px = f64::from(view.card_rect.x) + (48.0 + view.pill_offset) * sx;
                let py = f64::from(view.card_rect.y) + 80.0 * sy;
                let pw = (f64::from(crate::animate::LAUNCH_PILL_INDICATOR_WIDTH) * sx)
                    .round()
                    .max(1.0) as i32;
                let ph = (f64::from(crate::animate::LAUNCH_PILL_HEIGHT) * sy)
                    .round()
                    .max(1.0) as i32;
                let rect = Rect::new(px.round() as i32, py.round() as i32, pw, ph);
                if let Some(element) = launch_card_element(
                    renderer,
                    &card.pill,
                    rect,
                    crate::animate::LAUNCH_PILL_INDICATOR_WIDTH,
                    crate::animate::LAUNCH_PILL_HEIGHT,
                    view.pill_alpha,
                ) {
                    elements.push(element);
                }
            }
            if view.content_alpha > 0.0
                && let Some(element) = launch_card_element(
                    renderer,
                    &card.content,
                    view.card_rect,
                    crate::animate::LAUNCH_CARD_WIDTH,
                    crate::animate::LAUNCH_CARD_HEIGHT,
                    view.content_alpha,
                )
            {
                elements.push(element);
            }
            if view.background_alpha > 0.0
                && let Some(element) = launch_card_element(
                    renderer,
                    &card.background,
                    view.background_rect,
                    crate::animate::LAUNCH_CARD_WIDTH,
                    crate::animate::LAUNCH_CARD_HEIGHT,
                    view.background_alpha,
                )
            {
                elements.push(element);
            }
            out.extend(elements);
        }
        out
    }

    /// Drops cached frames for windows that no longer exist or entered
    /// fullscreen without a frame shader, freeing their textures immediately.
    ///
    /// Runs only when the live-window set changed since the previous prune: a
    /// window appeared, disappeared, or toggled fullscreen.
    fn prune_frame_cache(&mut self, state: &State) {
        self.prune_frame_cache_windows(
            state
                .windows
                .iter()
                .map(|(&id, entry)| (id, entry.fullscreen)),
            |id| state.window(id).is_some() && !state.window_is_fullscreen(id),
        );
    }

    /// Gated form of [`Self::prune_frame_cache`] used by unit tests.
    fn prune_frame_cache_windows(
        &mut self,
        windows: impl Iterator<Item = (usize, bool)> + Clone,
        mut is_live: impl FnMut(usize) -> bool,
    ) {
        if !live_window_set_changed(self.frame_cache_live.as_ref(), windows.clone()) {
            return;
        }
        self.frame_cache.prune(&mut is_live);
        self.frame_cache_live = Some(live_window_ids(windows));
    }

    /// The only scene a locked output may draw: the authorized lock surface
    /// for this output (if any) over an opaque compositor fallback.
    fn lock_scene_elements(
        &mut self,
        state: &State,
        renderer: &mut GlesRenderer,
        origin: Point<i32, Logical>,
        size: Size<i32, Physical>,
    ) -> Vec<UiElement> {
        let backdrop = self
            .lock_backdrops
            .entry((origin.x, origin.y))
            .or_insert_with(|| SolidColorBuffer::new((1, 1), LOCK_BACKDROP));
        backdrop.update(
            Size::<i32, Logical>::from((size.w.max(1), size.h.max(1))),
            LOCK_BACKDROP,
        );
        let mut out = Vec::new();
        if let Some(surface) = state.session_lock_surface_for_output_at(origin) {
            out.extend(
                render_elements_from_surface_tree::<GlesRenderer, SurfaceElement>(
                    renderer,
                    &surface,
                    Point::<i32, Physical>::from((0, 0)),
                    1.0,
                    1.0,
                    Kind::Unspecified,
                )
                .into_iter()
                .map(UiElement::from),
            );
        }
        // Front-to-back: the lock surface draws above the opaque fallback.
        out.push(UiElement::Solid(SolidColorRenderElement::from_buffer(
            backdrop,
            Point::<i32, Physical>::from((0, 0)),
            1.0,
            1.0,
            Kind::Unspecified,
        )));
        out
    }

    /// Every renderable element of the desktop, in the front-to-back order
    /// `damage_tracker` and `draw_render_elements` expect.
    ///
    /// Layer surfaces are positioned from [`State::layer_geometry_of`] rather
    /// than their own `bbox()`: the bbox origin is `(0, 0)`, which is why the
    /// bottom panel used to render at the top of the output while input still
    /// went to the bottom edge.
    pub fn scene_elements(
        &mut self,
        state: &State,
        renderer: &mut GlesRenderer,
        size: Size<i32, Physical>,
    ) -> Vec<UiElement> {
        self.scene_elements_at(state, renderer, (0, 0).into(), size)
    }

    /// Every renderable element, translated so `origin` becomes `(0, 0)`.
    ///
    /// One `Space` spans every monitor, so each output draws the same scene
    /// shifted by its own global position. Closing snapshots carry absolute
    /// locations and are shifted the same way.
    pub fn scene_elements_at(
        &mut self,
        state: &State,
        renderer: &mut GlesRenderer,
        origin: Point<i32, Logical>,
        size: Size<i32, Physical>,
    ) -> Vec<UiElement> {
        let output_scale = output_scale_at(state, origin);
        self.scene_elements_at_internal(state, renderer, origin, size, output_scale, true)
    }

    /// Builds one output's scene for an offscreen capture.
    ///
    /// Unlike [`Self::scene_elements_at`] this does not consume the direct-clip
    /// damage cache: a capture may run before the host frame in the winit
    /// backend, and stealing the "clip changed"/"base committed" flags would
    /// make the host frame skip repainting the border or rounded corners.
    pub(crate) fn scene_elements_at_for_capture(
        &mut self,
        state: &State,
        renderer: &mut GlesRenderer,
        origin: Point<i32, Logical>,
        size: Size<i32, Physical>,
        output_scale: f64,
    ) -> Vec<UiElement> {
        self.scene_elements_at_internal(state, renderer, origin, size, output_scale, false)
    }

    fn scene_elements_at_internal(
        &mut self,
        state: &State,
        renderer: &mut GlesRenderer,
        origin: Point<i32, Logical>,
        size: Size<i32, Physical>,
        output_scale: f64,
        track_clip_damage: bool,
    ) -> Vec<UiElement> {
        use smithay::wayland::shell::wlr_layer::Layer;

        if state.session_lock_active() {
            return self.lock_scene_elements(state, renderer, origin, size);
        }
        self.prune_frame_cache(state);
        let frame_program = self.frame_program.clone();
        let mut out: Vec<UiElement> = Vec::new();
        // The FPS HUD is a non-interactive compositor element and sits above
        // everything, including fullscreen windows, popups and shell layers.
        if let Some(element) = state.fps_overlay_element(renderer) {
            out.push(UiElement::Overlay(element));
        }
        // Direct scan-out fast path: a clean fullscreen window is the only
        // element that may reach the primary plane. Emit ONLY that window
        // (plus the hardware cursor added by the backend) and skip covered
        // wallpaper/background layers, overlays, snapshots and the drag icon.
        // `fullscreen_direct_scanout_ready` already guarantees those are absent
        // or hidden, so nothing visible is dropped.
        let direct_scanout = state.fullscreen_direct_scanout_ready();
        if direct_scanout {
            for window in state.visible_windows() {
                if !window.fullscreen {
                    continue;
                }
                out.extend(window_ui_elements_at_origin_internal(
                    state,
                    &window,
                    renderer,
                    origin,
                    output_scale,
                    Size::from((0, 0)),
                    frame_program.as_ref(),
                    Some(&mut self.frame_cache),
                    track_clip_damage,
                ));
                return out;
            }
        }
        // The drag icon floats above everything, like a cursor.
        out.extend(dnd_icon_elements(state, renderer, origin));
        // Overlay sits above app override-redirect popups; Top (the panel and
        // other shell chrome) sits below them; Bottom and Background sit below
        // app windows.
        out.extend(
            layer_elements_at(state, renderer, &[Layer::Overlay], origin)
                .into_iter()
                .map(UiElement::from),
        );
        for window in state.visible_windows() {
            if !window.override_redirect || !window.raises_above_top {
                continue;
            }
            out.extend(window_ui_elements_at_origin_internal(
                state,
                &window,
                renderer,
                origin,
                output_scale,
                Size::from((0, 0)),
                frame_program.as_ref(),
                Some(&mut self.frame_cache),
                track_clip_damage,
            ));
        }
        out.extend(
            layer_elements_at(state, renderer, &[Layer::Top], origin)
                .into_iter()
                .map(UiElement::from),
        );
        // Launch placeholder cards are purely visual (no Wayland surface): they
        // sit above app windows and below shell chrome, and morph into the
        // matching window without ever taking input.
        out.extend(self.launch_placeholder_elements(state, renderer, output_scale));
        // Closing snapshots sit above the remaining windows and below shell
        // chrome: the window they froze was the topmost app window at the time.
        // This list is front-to-back, so they precede the window block.
        out.extend(
            state
                .closing_elements(Instant::now())
                .into_iter()
                .map(|element| shift_snapshot(element, origin)),
        );
        // Minimized windows still shrinking toward the panel/taskbar stay
        // above the remaining windows like closing snapshots, then disappear
        // when their transition settles.
        for window in state.minimizing_window_stack() {
            out.extend(window_ui_elements_at_origin_internal(
                state,
                &window,
                renderer,
                origin,
                output_scale,
                Size::from((0, 0)),
                frame_program.as_ref(),
                Some(&mut self.frame_cache),
                track_clip_damage,
            ));
        }
        // An IME candidate window floats over the application it belongs to and
        // below shell chrome, exactly where a client-side popup would sit.
        out.extend(ime_popup_elements(state, renderer, origin));
        // The top-edge maximize preview covers the work area the window would
        // fill: above every app window, below shell Overlay/Top chrome.
        if let Some(rect) = state.drag_maximize_preview_rect() {
            out.push(self.drag_preview_element(state, origin, rect, output_scale));
        }
        // Managed windows (and unraised override-redirect windows) sit between
        // Top and Bottom. `visible_window_stack` is already front-to-back and
        // carries the SSD flag, so the damage-tracked path draws the same
        // animated elements as the scene element list.
        if direct_scanout {
            return out;
        }
        for window in state.visible_windows() {
            if window.raises_above_top {
                continue;
            }
            out.extend(window_ui_elements_at_origin_internal(
                state,
                &window,
                renderer,
                origin,
                output_scale,
                Size::from((0, 0)),
                frame_program.as_ref(),
                Some(&mut self.frame_cache),
                track_clip_damage,
            ));
        }
        out.extend(
            layer_elements_at(state, renderer, &[Layer::Bottom, Layer::Background], origin)
                .into_iter()
                .map(UiElement::from),
        );
        out
    }

    /// One translucent solid covering the maximize preview at `rect`.
    fn drag_preview_element(
        &mut self,
        state: &State,
        origin: Point<i32, Logical>,
        rect: Rect,
        scale: f64,
    ) -> UiElement {
        let size = Size::<i32, Logical>::from((rect.width.max(1), rect.height.max(1)));
        let color = drag_preview_color(state);
        let buffer = self
            .drag_preview
            .get_or_insert_with(|| SolidColorBuffer::new(size, color));
        // `update` is a no-op when neither size nor color changed, so a drag
        // held still allocates nothing and bumps no commit counter.
        buffer.update(size, color);
        let local = Point::<i32, Logical>::from((rect.x - origin.x, rect.y - origin.y));
        UiElement::Solid(SolidColorRenderElement::from_buffer(
            buffer,
            local.to_physical_precise_round(scale),
            scale,
            1.0,
            Kind::Unspecified,
        ))
    }

    /// The unified window frame shader, when compiled.
    #[must_use]
    pub fn frame_program(&self) -> Option<&GlesTexProgram> {
        self.frame_program.as_ref()
    }

    /// Drains the number of `FramedWindowElement` offscreen bakes since the
    /// last perf flush.
    pub(crate) fn take_offscreen_window_bakes(&mut self) -> u64 {
        std::mem::take(&mut self.frame_cache.offscreen_bakes)
    }

    /// Drops every cached texture. Called when the renderer's context is
    /// recreated or an output is re-moded, so a stale size can never be drawn.
    pub fn invalidate(&mut self) {
        self.frame_cache.clear();
        self.frame_cache.clip_keys.clear();
        self.frame_cache.border_ids.clear();
        self.frame_cache.border_commits.clear();
        self.frame_cache.ssd_textures.clear();
        self.frame_cache_live = None;
        self.launch_cards.clear();
    }
}

/// Whether the live (present, non-fullscreen) window set changed since `seen`.
fn live_window_set_changed(
    seen: Option<&HashSet<usize>>,
    windows: impl Iterator<Item = (usize, bool)>,
) -> bool {
    let Some(seen) = seen else {
        return true;
    };
    let mut live = 0usize;
    for (id, fullscreen) in windows {
        if fullscreen {
            continue;
        }
        live += 1;
        if !seen.contains(&id) {
            return true;
        }
    }
    live != seen.len()
}

/// Collects the live window ids for the next prune gate.
fn live_window_ids(windows: impl Iterator<Item = (usize, bool)>) -> HashSet<usize> {
    windows
        .filter_map(|(id, fullscreen)| (!fullscreen).then_some(id))
        .collect()
}

/// Opacity of the maximize preview fill.
///
/// Low enough that the window under it stays readable, high enough to read as
/// a destination rather than a tint.
const DRAG_PREVIEW_ALPHA: f32 = 0.32;

/// Fill of the top-edge maximize preview, derived from the theme accent.
///
/// `draw_solid` blends with `ONE, ONE_MINUS_SRC_ALPHA`, so the color is
/// premultiplied: a translucent accent must carry its alpha in RGB as well.
fn drag_preview_color(state: &State) -> Color32F {
    let accent = state.appearance().tokens().accent;
    let alpha = DRAG_PREVIEW_ALPHA;
    Color32F::new(
        f32::from(accent[0]) / 255.0 * alpha,
        f32::from(accent[1]) / 255.0 * alpha,
        f32::from(accent[2]) / 255.0 * alpha,
        alpha,
    )
}

/// Builds one pre-multiplied launch card texture as a render element at `rect`.
fn launch_card_element(
    renderer: &mut GlesRenderer,
    buffer: &MemoryRenderBuffer,
    rect: Rect,
    src_width: i32,
    src_height: i32,
    alpha: f32,
) -> Option<UiElement> {
    let alpha = if alpha.is_finite() {
        alpha.clamp(0.0, 1.0)
    } else {
        0.0
    };
    if alpha <= 0.0 || rect.width <= 0 || rect.height <= 0 {
        return None;
    }
    let location = Point::<i32, Logical>::from((rect.x, rect.y))
        .to_f64()
        .to_physical(1.0);
    let src = Rectangle::from_size(Size::<f64, Logical>::from((
        f64::from(src_width),
        f64::from(src_height),
    )));
    let size = Size::<i32, Logical>::from((rect.width, rect.height));
    MemoryRenderBufferRenderElement::from_buffer(
        renderer,
        location,
        buffer,
        Some(alpha),
        Some(src),
        Some(size),
        Kind::Unspecified,
    )
    .map_err(|error| warn!(%error, "launch placeholder element failed"))
    .ok()
    .map(UiElement::Overlay)
}

/// Loads a system sans font once, mirroring `ssd.rs`'s candidate list.
fn load_launch_font() -> Option<Font> {
    const CANDIDATES: [&str; 6] = [
        "/usr/share/fonts/TTF/DejaVuSans.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        "/usr/share/fonts/liberation/LiberationSans-Regular.ttf",
        "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf",
        "/usr/share/fonts/noto/NotoSans-Regular.ttf",
        "/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf",
    ];
    for path in CANDIDATES {
        let Ok(bytes) = std::fs::read(path) else {
            continue;
        };
        if let Ok(font) = Font::from_bytes(bytes, fontdue::FontSettings::default()) {
            return Some(font);
        }
    }
    warn!("no system sans font found; launch placeholder cards render without text");
    None
}

/// Minimal pre-multiplied RGBA canvas for placeholder rasterization.
struct LaunchCanvas {
    width: i32,
    height: i32,
    pixels: Vec<u8>,
}

impl LaunchCanvas {
    fn new(width: i32, height: i32) -> Self {
        Self {
            width: width.max(1),
            height: height.max(1),
            pixels: vec![0; (width.max(1) * height.max(1) * 4) as usize],
        }
    }

    /// Composites a pre-multiplied color over the canvas.
    fn blend(&mut self, x: i32, y: i32, src: [u8; 4]) {
        if x < 0 || y < 0 || x >= self.width || y >= self.height {
            return;
        }
        let index = ((y * self.width + x) * 4) as usize;
        let sa = f32::from(src[3]) / 255.0;
        let inv = 1.0 - sa;
        for channel in 0..4 {
            let dst = f32::from(self.pixels[index + channel]);
            let value = f32::from(src[channel]) + dst * inv;
            self.pixels[index + channel] = value.round().clamp(0.0, 255.0) as u8;
        }
    }

    /// Anti-aliased rounded rectangle fill (logical pixels scaled by `ps`).
    fn fill_rounded(
        &mut self,
        x: f32,
        y: f32,
        width: f32,
        height: f32,
        radius: f32,
        color: [u8; 4],
    ) {
        if width <= 0.0 || height <= 0.0 || color[3] == 0 {
            return;
        }
        let radius = radius.clamp(0.0, width.min(height) * 0.5);
        let center_x = x + width * 0.5;
        let center_y = y + height * 0.5;
        let half_w = width * 0.5;
        let half_h = height * 0.5;
        let x0 = (x - 1.0).floor() as i32;
        let y0 = (y - 1.0).floor() as i32;
        let x1 = (x + width + 1.0).ceil() as i32;
        let y1 = (y + height + 1.0).ceil() as i32;
        for py in y0..y1 {
            let fy = py as f32 + 0.5;
            for px in x0..x1 {
                let fx = px as f32 + 0.5;
                let qx = (fx - center_x).abs() - (half_w - radius);
                let qy = (fy - center_y).abs() - (half_h - radius);
                let outside = qx.max(0.0).hypot(qy.max(0.0));
                let inside = qx.max(qy).min(0.0);
                let distance = outside + inside - radius;
                let coverage = (0.5 - distance).clamp(0.0, 1.0);
                if coverage > 0.0 {
                    self.blend(px, py, premultiply(color, coverage));
                }
            }
        }
    }

    fn into_pixels(self) -> Vec<u8> {
        self.pixels
    }
}

fn premultiply(color: [u8; 4], coverage: f32) -> [u8; 4] {
    let alpha = (f32::from(color[3]) / 255.0) * coverage.clamp(0.0, 1.0);
    [
        (f32::from(color[0]) * alpha).round() as u8,
        (f32::from(color[1]) * alpha).round() as u8,
        (f32::from(color[2]) * alpha).round() as u8,
        (alpha * 255.0).round() as u8,
    ]
}

fn launch_memory_buffer(
    pixels: &[u8],
    logical_width: i32,
    logical_height: i32,
    pixel_scale: i32,
) -> MemoryRenderBuffer {
    let width = logical_width * pixel_scale;
    let height = logical_height * pixel_scale;
    let mut buffer = MemoryRenderBuffer::new(
        Fourcc::Abgr8888,
        (width, height),
        pixel_scale,
        Transform::Normal,
        None,
    );
    {
        let mut context = buffer.render();
        context.resize((width, height));
        let _ = context.draw(|memory| {
            let len = pixels.len().min(memory.len());
            memory[..len].copy_from_slice(&pixels[..len]);
            Ok::<Vec<Rectangle<i32, Buffer>>, ()>(vec![Rectangle::from_size(
                (width, height).into(),
            )])
        });
    }
    buffer
}

/// Rasterizes a card's background, icon+label+pill-track content, and the
/// gliding pill indicator.
fn build_launch_card(key: &LaunchCardKey, font: Option<&Font>) -> LaunchCardBuffers {
    let ps = key.pixel_scale.max(1);
    let width = crate::animate::LAUNCH_CARD_WIDTH;
    let height = crate::animate::LAUNCH_CARD_HEIGHT;
    let appearance = key.appearance;
    let tokens = appearance.tokens();

    // Background: hairline border plus the appearance-matching chrome fill.
    let mut background = LaunchCanvas::new(width * ps, height * ps);
    background.fill_rounded(
        0.0,
        0.0,
        (width * ps) as f32,
        (height * ps) as f32,
        (8 * ps) as f32,
        tokens.border,
    );
    background.fill_rounded(
        ps as f32,
        ps as f32,
        ((width - 2) * ps) as f32,
        ((height - 2) * ps) as f32,
        (7 * ps) as f32,
        tokens.chrome,
    );

    // Content: 36px icon, single-line name, 40x4 static pill track.
    let mut content = LaunchCanvas::new(width * ps, height * ps);
    let icon_x = 50 * ps;
    let icon_y = 14 * ps;
    let icon_size = 36 * ps;
    let icon_pixels = icon_path_pixels(&key.icon);
    match &icon_pixels {
        Some(source) => {
            for dy in 0..icon_size {
                let sy = (dy * 72 / icon_size).min(71) as usize;
                for dx in 0..icon_size {
                    let sx = (dx * 72 / icon_size).min(71) as usize;
                    let offset = (sy * 72 + sx) * 4;
                    let pixel = [
                        source[offset],
                        source[offset + 1],
                        source[offset + 2],
                        source[offset + 3],
                    ];
                    content.blend(
                        icon_x + dx,
                        icon_y + dy,
                        premultiply(pixel, 1.0),
                    );
                }
            }
        }
        None => {
            let accent = appearance.accent.to_array();
            content.fill_rounded(
                icon_x as f32,
                icon_y as f32,
                icon_size as f32,
                icon_size as f32,
                (9 * ps) as f32,
                [accent[0], accent[1], accent[2], 64],
            );
            let initial = key
                .name
                .chars()
                .find(|ch| ch.is_alphanumeric())
                .map(|ch| ch.to_ascii_uppercase())
                .unwrap_or('?');
            let glyph = initial.to_string();
            let font_px = 18.0 * ps as f32;
            if let Some(font) = font {
                let advance = font.rasterize(initial, font_px).0.advance_width;
                let baseline = icon_y as f32
                    + icon_size as f32 * 0.5
                    + font_px * 0.35;
                draw_launch_text(
                    &mut content,
                    font,
                    &glyph,
                    font_px,
                    icon_x as f32 + (icon_size as f32 - advance) * 0.5,
                    baseline,
                    icon_size as f32,
                    tokens.text,
                );
            }
        }
    }
    if let Some(font) = font {
        let font_px = 11.0 * ps as f32;
        let max_width = (width - 16) * ps;
        let label = fit_launch_text(font, &key.name, font_px, max_width as f32);
        let advance: f32 = label
            .chars()
            .map(|ch| font.rasterize(ch, font_px).0.advance_width)
            .sum();
        let start = ((width * ps) as f32 - advance) * 0.5;
        let baseline = 67.0 * ps as f32;
        draw_launch_text(
            &mut content,
            font,
            &label,
            font_px,
            start,
            baseline,
            max_width as f32,
            tokens.text,
        );
    }
    let track = tokens.text_muted;
    content.fill_rounded(
        48.0 * ps as f32,
        80.0 * ps as f32,
        40.0 * ps as f32,
        4.0 * ps as f32,
        2.0 * ps as f32,
        [track[0], track[1], track[2], 110],
    );

    // The indeterminate indicator: a small rounded accent pill.
    let mut pill = LaunchCanvas::new(
        crate::animate::LAUNCH_PILL_INDICATOR_WIDTH * ps,
        crate::animate::LAUNCH_PILL_HEIGHT * ps,
    );
    let accent = appearance.accent.to_array();
    pill.fill_rounded(
        0.0,
        0.0,
        (crate::animate::LAUNCH_PILL_INDICATOR_WIDTH * ps) as f32,
        (crate::animate::LAUNCH_PILL_HEIGHT * ps) as f32,
        (2 * ps) as f32,
        [accent[0], accent[1], accent[2], 230],
    );

    LaunchCardBuffers {
        key: key.clone(),
        background: launch_memory_buffer(&background.into_pixels(), width, height, ps),
        content: launch_memory_buffer(&content.into_pixels(), width, height, ps),
        pill: launch_memory_buffer(
            &pill.into_pixels(),
            crate::animate::LAUNCH_PILL_INDICATOR_WIDTH,
            crate::animate::LAUNCH_PILL_HEIGHT,
            ps,
        ),
    }
}

/// Reads a shell-rendered 72x72 straight-alpha RGBA icon when `hint` is a path.
fn icon_path_pixels(hint: &str) -> Option<Vec<u8>> {
    if !hint.starts_with('/') {
        return None;
    }
    let bytes = std::fs::read(hint).ok()?;
    (bytes.len() == 72 * 72 * 4).then_some(bytes)
}

fn fit_launch_text(font: &Font, text: &str, px: f32, max_width: f32) -> String {
    let (ellipsis, _) = font.rasterize('…', px);
    let limit = max_width - ellipsis.advance_width;
    let mut out = String::new();
    let mut used = 0.0f32;
    for ch in text.chars() {
        let (metrics, _) = font.rasterize(ch, px);
        if used + metrics.advance_width > limit {
            out.push('…');
            return out;
        }
        out.push(ch);
        used += metrics.advance_width;
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn draw_launch_text(
    canvas: &mut LaunchCanvas,
    font: &Font,
    text: &str,
    px: f32,
    pen_start: f32,
    baseline: f32,
    max_width: f32,
    color: [u8; 4],
) {
    let mut pen = pen_start;
    for ch in text.chars() {
        let (glyph, bitmap) = font.rasterize(ch, px);
        let gx = pen.round() as i32 + glyph.xmin;
        let gy = baseline.round() as i32 - glyph.ymin - glyph.height as i32;
        for row in 0..glyph.height {
            for column in 0..glyph.width {
                let coverage = bitmap[row * glyph.width + column];
                if coverage == 0 {
                    continue;
                }
                let scaled = f32::from(coverage) / 255.0;
                canvas.blend(gx + column as i32, gy + row as i32, premultiply(color, scaled));
            }
        }
        pen += glyph.advance_width;
        if pen > pen_start + max_width {
            break;
        }
    }
}

/// Draws a finished frame's elements with a damage tracker.
///
/// The tracker is supplied by the caller: the nested backend keeps one per
/// window, while the DRM backend's `DrmCompositor` owns its own.
/// Renders through the damage tracker and returns both the damage and the
/// per-element presentation states (used for `wp_presentation` zero-copy
/// flags).
pub fn render_damaged_with_states(
    tracker: &mut OutputDamageTracker,
    renderer: &mut GlesRenderer,
    framebuffer: &mut GlesTarget<'_>,
    elements: &[UiElement],
) -> Option<(
    Vec<Rectangle<i32, Physical>>,
    smithay::backend::renderer::element::RenderElementStates,
)> {
    match tracker.render_output(renderer, framebuffer, 0, elements, BACKDROP) {
        Ok(result) => Some((result.damage.cloned().unwrap_or_default(), result.states)),
        Err(error) => {
            warn!(?error, "render failed");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame_key(geometry_loc: Point<i32, Logical>) -> FrameKey {
        FrameKey {
            decorated: false,
            geometry_loc,
            commits: vec![CommitCounter::from(1)],
            texture_size: Size::from((120, 80)),
            params: FrameParams::NONE,
            border_color: [255, 255, 255, 255],
        }
    }

    #[test]
    fn outline_for_draw_follows_capture_translation() {
        let inner = Rectangle::<i32, Physical>::from_size((64, 64).into());
        let outline = Rectangle::<i32, Physical>::new((10, 20).into(), (64, 64).into());
        assert_eq!(
            outline_for_draw(inner, inner, outline),
            outline,
            "direct compositing keeps the stored outline"
        );
        let shifted_dst = Rectangle::<i32, Physical>::new((2, 4).into(), (64, 64).into());
        assert_eq!(
            outline_for_draw(inner, shifted_dst, outline),
            Rectangle::new((12, 24).into(), (64, 64).into()),
            "a crop translation shifts the mask with the element"
        );
    }

    #[test]
    fn capture_region_layout_clamps_and_renders_only_the_crop() {
        let output = Size::<i32, Physical>::from((1920, 1080));
        let plan = capture_region_layout(
            Some(Rectangle::new(
                Point::from((100, 200)),
                Size::from((50, 60)),
            )),
            output,
        )
        .expect("inside output");
        assert_eq!(plan.crop.loc, Point::from((100, 200)));
        assert_eq!(plan.crop.size, Size::from((50, 60)));
        assert_eq!(
            plan.local,
            Rectangle::new(Point::from((0, 0)), Size::from((50, 60))),
            "the crop is rendered at the target origin, not output coordinates"
        );

        let edge = capture_region_layout(
            Some(Rectangle::new(
                Point::from((1919, 1079)),
                Size::from((100, 100)),
            )),
            output,
        )
        .expect("clamped edge");
        assert_eq!(edge.crop.loc, Point::from((1919, 1079)));
        assert_eq!(edge.crop.size, Size::from((1, 1)));
        assert_eq!(edge.local.size, Size::from((1, 1)));

        let full = capture_region_layout(None, output).expect("full output");
        assert_eq!(full.crop, Rectangle::from_size(output));
        assert_eq!(full.local, Rectangle::from_size(output));

        assert!(
            capture_region_layout(
                Some(Rectangle::new(
                    Point::from((2000, 0)),
                    Size::from((10, 10)),
                )),
                output,
            )
            .is_none()
        );
    }

    #[test]
    fn sample_point_region_translates_origin_and_clamps_bounds() {
        let origin = Point::<i32, Logical>::from((100, 50));
        let size = Size::<i32, Physical>::from((1920, 1080));
        let region = sample_point_region(
            Point::<f64, Logical>::from((102.0, 53.0)),
            origin,
            size,
            1.5,
        )
        .expect("inside output");
        assert_eq!(region.loc, Point::from((3, 4)));
        assert_eq!(region.size, Size::from((1, 1)));

        // The bottom-right corner of the output is the last valid pixel.
        let last = sample_point_region(
            Point::<f64, Logical>::from((
                100.0 + (1919.5 / 1.5),
                50.0 + (1079.5 / 1.5),
            )),
            origin,
            size,
            1.5,
        )
        .expect("last pixel");
        assert_eq!(last.loc, Point::from((1919, 1079)));

        assert!(
            sample_point_region(
                Point::<f64, Logical>::from((99.0, 50.0)),
                origin,
                size,
                1.5,
            )
            .is_none()
        );
        assert!(
            sample_point_region(
                Point::<f64, Logical>::from((100.0 + 1920.0 / 1.5, 50.0)),
                origin,
                size,
                1.5,
            )
            .is_none()
        );
    }

    #[test]
    fn frame_key_invalidates_when_csd_geometry_loc_changes() {
        let origin = frame_key(Point::from((0, 0)));
        let shadowed = frame_key(Point::from((26, 23)));
        assert_ne!(
            origin, shadowed,
            "a CSD shadow margin change must rerender the offscreen base"
        );
        assert_eq!(shadowed, frame_key(Point::from((26, 23))));
    }

    #[test]
    fn frame_key_invalidates_when_snap_state_changes() {
        let floating =
            crate::window_shape::frame_params(crate::window_shape::FrameRequest::managed(
                crate::appearance::WindowShape::Unified,
                true,
                1.0,
                false,
                false,
                false,
            ));
        let maximized =
            crate::window_shape::frame_params(crate::window_shape::FrameRequest::managed(
                crate::appearance::WindowShape::Unified,
                true,
                1.0,
                false,
                true,
                false,
            ));
        assert_eq!(maximized.radius_px, 0.0);
        assert_eq!(maximized.border_width_px, 0.0);
        assert_ne!(floating, maximized);
        let base = frame_key(Point::from((0, 0)));
        let squared = FrameKey {
            params: maximized,
            ..frame_key(Point::from((0, 0)))
        };
        assert_ne!(base, squared);
    }

    /// The file is read back by the shell as `MemoryFormat::R8g8b8a8`, so the
    /// fourcc requested from GLES must describe `R, G, B, A` bytes in memory
    /// order on this host. A wrong pick silently swaps red and blue channels.
    #[test]
    fn screenshot_fourcc_describes_rgba_bytes_on_this_host() {
        // `glReadPixels(GL_RGBA, GL_UNSIGNED_BYTE)` writes R, G, B, A in memory
        // order. That is DRM's ABGR8888 ("AB24": bits A:B:G:R): the fourcc
        // names channels most-significant first, so a little-endian word reads
        // back R, G, B, A. A big-endian host needs the swapped "AR24"
        // (ARGB8888) for the same bytes.
        let name = (screenshot_fourcc() as u32).to_le_bytes();
        let expected = if cfg!(target_endian = "little") {
            *b"AB24"
        } else {
            *b"AR24"
        };
        assert_eq!(
            name, expected,
            "the capture format must spell R,G,B,A in memory order"
        );
    }

    /// A failed capture still answers the request: the shell otherwise waits
    /// forever for a screenshot that never arrives.
    #[test]
    fn failed_captures_announce_a_zero_sized_result() {
        match empty_capture(true) {
            crate::ipc::Command::ScreenshotCaptured {
                width,
                height,
                path,
                region,
            } => {
                assert_eq!((width, height), (0, 0));
                assert!(path.as_os_str().is_empty(), "no file was written");
                assert!(region, "the region flag survives a failure");
            }
            other => panic!("expected a screenshot command, got {other:?}"),
        }
    }

    #[test]
    fn screenshot_rows_flip_to_top_down() {
        // Two rows of two pixels: GL gives the bottom row first.
        let raw: Vec<u8> = (0..16).collect();
        let flipped = flip_rows_top_down(&raw, 2, 2);
        assert_eq!(&flipped[..8], &raw[8..]);
        assert_eq!(&flipped[8..], &raw[..8]);
    }

    #[test]
    fn screenshot_write_is_atomic_and_leaves_no_temporary() {
        let dir = std::env::temp_dir().join(format!("delima-shot-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("shot-1.rgba");
        write_atomic(&path, &[1, 2, 3, 4]).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), vec![1, 2, 3, 4]);
        assert!(!dir.join("shot-1.rgba.tmp").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn thumbnail_fit_uses_the_enlarged_overview_budget() {
        assert_eq!(thumbnail_fit(1600, 900), (420, 236));
        assert_eq!(thumbnail_fit(900, 1600), (146, 260));
        let (w, h) = thumbnail_fit(1920, 1080);
        assert!(w <= THUMB_MAX_W && h <= THUMB_MAX_H);
        assert!(w >= 400 && h >= 220);
    }

    #[test]
    fn clipped_surface_forwards_identity_and_clips_direct_corners() {
        use smithay::backend::allocator::Fourcc;
        use smithay::backend::egl::{EGLContext, EGLDisplay, native::EGLSurfacelessDisplay};
        use smithay::backend::renderer::element::Kind;
        use smithay::backend::renderer::element::memory::{
            MemoryRenderBuffer, MemoryRenderBufferRenderElement,
        };
        use smithay::backend::renderer::utils::draw_render_elements;
        use smithay::backend::renderer::{Bind, ExportMem, Frame, Offscreen, Renderer};

        let Some(display) = unsafe { EGLDisplay::new(EGLSurfacelessDisplay) }.ok() else {
            eprintln!("no EGL; skipping direct clipped surface check");
            return;
        };
        let context = EGLContext::new(&display).expect("egl context");
        let mut renderer =
            unsafe { smithay::backend::renderer::gles::GlesRenderer::new(context) }.expect("gles");
        let Ok(program) = crate::window_shape::compile_clip_surface_program(&mut renderer) else {
            eprintln!("clip shader compile unavailable; skipping");
            return;
        };
        let side: i32 = 64;
        let side_usize = side as usize;
        let pixels = vec![255u8; side_usize * side_usize * 4];
        let buffer = MemoryRenderBuffer::from_slice(
            &pixels,
            Fourcc::Abgr8888,
            (side, side),
            1,
            Transform::Normal,
            None,
        );
        let make_inner = |renderer: &mut GlesRenderer| {
            MemoryRenderBufferRenderElement::from_buffer(
                renderer,
                Point::<f64, Physical>::from((0.0, 0.0)),
                &buffer,
                Some(1.0),
                None,
                Some(Size::<i32, Logical>::from((side, side))),
                Kind::Unspecified,
            )
            .expect("memory element")
        };
        let inner = make_inner(&mut renderer);
        let inner_id = inner.id().clone();
        let inner_commit = inner.current_commit();
        let expected: Vec<_> = inner
            .damage_since(1.0.into(), Some(inner_commit))
            .into_iter()
            .collect();
        let outline = Rectangle::<i32, Physical>::from_size((side, side).into());
        let texture_size = Size::<i32, Buffer>::from((side, side));
        let texture = renderer
            .import_memory(
                &pixels,
                Fourcc::Abgr8888,
                Size::<i32, Buffer>::from((side, side)),
                false,
            )
            .expect("clipped texture");
        let scratch = Rc::new(RefCell::new(CornerRegionScratch::default()));
        let element = ClippedSurfaceElement::new(
            UiElement::Ssd(inner),
            program.clone(),
            texture.clone(),
            outline,
            8.0,
            texture_size,
            false,
            false,
            Rc::clone(&scratch),
        );
        assert_eq!(element.id(), &inner_id, "Id must stay the surface Id");
        assert_eq!(
            element.current_commit(),
            inner_commit,
            "drawn commit must be the real surface commit"
        );
        let forwarded: Vec<_> = element
            .damage_since(1.0.into(), Some(inner_commit))
            .into_iter()
            .collect();
        assert_eq!(forwarded, expected, "unchanged clipping forwards damage");

        let forced = ClippedSurfaceElement::new(
            UiElement::Ssd(make_inner(&mut renderer)),
            program,
            texture,
            outline,
            8.0,
            texture_size,
            false,
            true,
            scratch,
        );
        let forced: Vec<_> = forced
            .damage_since(1.0.into(), Some(inner_commit))
            .into_iter()
            .collect();
        assert_eq!(forced.len(), 1);
        assert_eq!(forced[0].size, outline.size, "clip change forces full damage");

        let element = UiElement::Clipped(Box::new(element));
        let full = Rectangle::from_size(Size::<i32, Physical>::from((side, side)));
        let mut target: GlesTexture = renderer
            .create_buffer(
                Fourcc::Argb8888,
                Size::<i32, Buffer>::from((side, side)),
            )
            .expect("target texture");
        let raw = {
            let mut framebuffer = renderer.bind(&mut target).expect("bind target");
            {
                let mut frame = Renderer::render(
                    &mut renderer,
                    &mut framebuffer,
                    full.size,
                    SCENE_TEXTURE_TRANSFORM,
                )
                .expect("render target");
                frame
                    .clear(Color32F::new(0.0, 0.0, 0.0, 0.0), &[full])
                    .expect("clear target");
                draw_render_elements(&mut frame, 1.0, &[element], &[full])
                    .expect("draw clipped surface");
                let _ = frame.finish();
            }
            let region = Rectangle::<i32, Buffer>::from_size(Size::from((side, side)));
            let mapping = renderer
                .copy_framebuffer(&framebuffer, region, Fourcc::Abgr8888)
                .expect("copy target");
            renderer.map_texture(&mapping).expect("map target").to_vec()
        };
        let pixel = |x: usize, y: usize| {
            let index = (y * side_usize + x) * 4;
            [raw[index], raw[index + 1], raw[index + 2], raw[index + 3]]
        };
        assert_eq!(pixel(0, 0)[3], 0, "corner must be clipped");
        assert_eq!(pixel(side_usize - 1, side_usize - 1)[3], 0);
        assert_eq!(pixel(side_usize / 2, side_usize / 2)[3], 255);
    }

    #[test]
    fn border_element_draws_only_the_inward_hairline() {
        use smithay::backend::allocator::Fourcc;
        use smithay::backend::egl::{EGLContext, EGLDisplay, native::EGLSurfacelessDisplay};
        use smithay::backend::renderer::utils::draw_render_elements;
        use smithay::backend::renderer::{Bind, ExportMem, Frame, Offscreen, Renderer};

        let Some(display) = unsafe { EGLDisplay::new(EGLSurfacelessDisplay) }.ok() else {
            eprintln!("no EGL; skipping border element check");
            return;
        };
        let context = EGLContext::new(&display).expect("egl context");
        let mut renderer =
            unsafe { smithay::backend::renderer::gles::GlesRenderer::new(context) }.expect("gles");
        let Ok(program) = crate::window_shape::compile_border_program(&mut renderer) else {
            eprintln!("border shader compile unavailable; skipping");
            return;
        };
        let texture = renderer
            .import_memory(
                &[0, 0, 0, 0],
                Fourcc::Abgr8888,
                Size::<i32, Buffer>::from((1, 1)),
                false,
            )
            .expect("transparent texture");
        let side: i32 = 64;
        let side_usize = side as usize;
        let outline = Rectangle::<i32, Physical>::from_size((side, side).into());
        let params = crate::window_shape::frame_params(
            crate::window_shape::FrameRequest::managed(
                crate::appearance::WindowShape::Unified,
                true,
                1.0,
                false,
                false,
                false,
            ),
        );
        let element = UiElement::Border(Box::new(WindowBorderElement::new(
            Id::new(),
            texture,
            program,
            outline,
            FrameUniforms::new(
                outline,
                params.radius_px,
                params.border_width_px,
                [255, 0, 0, 255],
            ),
            false,
            false,
        )));
        let full = Rectangle::from_size(Size::<i32, Physical>::from((side, side)));
        let mut target: GlesTexture = renderer
            .create_buffer(Fourcc::Argb8888, Size::<i32, Buffer>::from((side, side)))
            .expect("target texture");
        let raw = {
            let mut framebuffer = renderer.bind(&mut target).expect("bind target");
            {
                let mut frame = Renderer::render(
                    &mut renderer,
                    &mut framebuffer,
                    full.size,
                    SCENE_TEXTURE_TRANSFORM,
                )
                .expect("render target");
                frame
                    .clear(Color32F::new(0.0, 0.0, 0.0, 0.0), &[full])
                    .expect("clear target");
                draw_render_elements(&mut frame, 1.0, &[element], &[full])
                    .expect("draw border");
                let _ = frame.finish();
            }
            let region = Rectangle::<i32, Buffer>::from_size(Size::from((side, side)));
            let mapping = renderer
                .copy_framebuffer(&framebuffer, region, Fourcc::Abgr8888)
                .expect("copy target");
            renderer.map_texture(&mapping).expect("map target").to_vec()
        };
        let pixel = |x: usize, y: usize| {
            let index = (y * side_usize + x) * 4;
            [raw[index], raw[index + 1], raw[index + 2], raw[index + 3]]
        };
        assert_eq!(pixel(side_usize / 2, side_usize / 2)[3], 0, "no fill");
        assert!(pixel(0, side_usize / 2)[3] > 0, "left hairline visible");
        assert!(pixel(side_usize / 2, 0)[3] > 0, "top hairline visible");
        assert_eq!(pixel(0, 0)[3], 0, "corner stays outside the arc");
    }

    /// Direct cropping preserves the underlying element's opaque regions and
    /// the framed element advertises only the inner rounded-corner-free opaque
    /// area so occluded wallpaper can be culled.
    #[test]
    fn direct_crop_and_framed_opaque_regions_preserve_opaque_content() {
        use smithay::backend::allocator::Fourcc;
        use smithay::backend::egl::{EGLContext, EGLDisplay, native::EGLSurfacelessDisplay};
        use smithay::backend::renderer::element::Kind;
        use smithay::backend::renderer::element::memory::{
            MemoryRenderBuffer, MemoryRenderBufferRenderElement,
        };

        let Some(display) = unsafe { EGLDisplay::new(EGLSurfacelessDisplay) }.ok() else {
            eprintln!("no EGL; skipping direct crop opaque region check");
            return;
        };
        let context = EGLContext::new(&display).expect("egl context");
        let mut renderer =
            unsafe { smithay::backend::renderer::gles::GlesRenderer::new(context) }.expect("gles");
        let pixels = vec![255u8; 100 * 80 * 4];
        let buffer = MemoryRenderBuffer::from_slice(
            &pixels,
            Fourcc::Abgr8888,
            (100, 80),
            1,
            Transform::Normal,
            Some(vec![Rectangle::from_size(Size::<i32, Buffer>::from((
                100, 80,
            )))]),
        );
        let make_element = |renderer: &mut GlesRenderer| {
            MemoryRenderBufferRenderElement::from_buffer(
                renderer,
                Point::<f64, Physical>::from((0.0, 0.0)),
                &buffer,
                Some(1.0),
                None,
                Some(Size::<i32, Logical>::from((100, 80))),
                Kind::Unspecified,
            )
            .expect("memory element")
        };

        let base_element = UiElement::Ssd(make_element(&mut renderer));
        assert_eq!(base_element.opaque_regions(1.0.into()).len(), 1);
        let crop_rect = Rectangle::new(Point::from((10, 5)), Size::from((50, 40)));
        let cropped = crop_direct_element(
            UiElement::Ssd(make_element(&mut renderer)),
            crop_rect,
        )
        .expect("overlapping crop");
        assert!(matches!(cropped, UiElement::Cropped(_)));
        let regions = cropped.opaque_regions(1.0.into());
        assert_eq!(regions.len(), 1, "crop keeps opaque coverage");
        assert_eq!(
            regions[0],
            Rectangle::new(Point::from((0, 0)), Size::from((50, 40)))
        );

        let base = vec![base_element];
        let dst = Rectangle::new(Point::from((20, 10)), Size::from((100, 80)));
        let opaque = framed_opaque_regions(&base, dst, 8.0);
        assert_eq!(opaque.len(), 1);
        assert_eq!(
            opaque[0],
            Rectangle::new(Point::from((8, 8)), Size::from((84, 64))),
            "rounded corners inset the opaque region by ceil(radius)"
        );
    }

    #[test]
    fn live_window_gate_detects_appear_disappear_and_fullscreen() {
        let mut seen = HashSet::new();
        assert!(live_window_set_changed(None, std::iter::empty()));
        assert!(live_window_set_changed(
            Some(&seen),
            [(1, false)].into_iter()
        ));
        seen.insert(1);
        assert!(!live_window_set_changed(
            Some(&seen),
            [(1, false)].into_iter()
        ));
        assert!(live_window_set_changed(
            Some(&seen),
            [(1, true)].into_iter()
        ));
        assert!(live_window_set_changed(
            Some(&seen),
            [(1, false), (2, false)].into_iter()
        ));
        seen.insert(2);
        assert!(live_window_set_changed(
            Some(&seen),
            [(1, false)].into_iter()
        ));
        assert!(!live_window_set_changed(
            Some(&seen),
            [(1, false), (2, false)].into_iter()
        ));
        assert!(live_window_set_changed(
            Some(&seen),
            [(1, false), (2, true)].into_iter()
        ));
    }

    #[test]
    fn window_appearing_or_disappearing_triggers_cache_prune() {
        let mut scene = Scene::new_for_tests();
        let clip_key = ClipKey {
            outline: Rectangle::<i32, Physical>::from_size((10, 10).into()),
            radius_px: 8.0,
            border_width_px: 1.0,
            border_color: [255; 4],
        };
        scene.prune_frame_cache_windows([(1, false)].into_iter(), |id| id == 1);
        // An unrelated stale entry survives while the live set is unchanged.
        scene
            .frame_cache
            .clip_keys
            .insert((Some(99), 0, 0), clip_key);
        scene.prune_frame_cache_windows([(1, false)].into_iter(), |id| id == 1);
        assert!(
            scene.frame_cache.clip_keys.contains_key(&(Some(99), 0, 0)),
            "gated prune must not run while the live window set is unchanged"
        );

        // A window appearing runs the prune.
        scene.prune_frame_cache_windows([(1, false), (2, false)].into_iter(), |id| {
            id == 1 || id == 2
        });
        assert!(!scene.frame_cache.clip_keys.contains_key(&(Some(99), 0, 0)));
        assert_eq!(scene.frame_cache_live, Some(HashSet::from([1, 2])));

        // A window disappearing runs the prune again.
        scene
            .frame_cache
            .clip_keys
            .insert((Some(99), 0, 0), clip_key);
        scene.prune_frame_cache_windows([(1, false)].into_iter(), |id| id == 1);
        assert!(!scene.frame_cache.clip_keys.contains_key(&(Some(99), 0, 0)));
        assert_eq!(scene.frame_cache_live, Some(HashSet::from([1])));
    }

    #[test]
    fn entering_fullscreen_frees_cached_texture_immediately() {
        use smithay::backend::allocator::Fourcc;
        use smithay::backend::egl::{EGLContext, EGLDisplay, native::EGLSurfacelessDisplay};

        let Some(display) = unsafe { EGLDisplay::new(EGLSurfacelessDisplay) }.ok() else {
            eprintln!("no EGL; skipping fullscreen frame-cache prune check");
            return;
        };
        let context = EGLContext::new(&display).expect("egl context");
        let mut renderer =
            unsafe { smithay::backend::renderer::gles::GlesRenderer::new(context) }.expect("gles");
        let Ok(program) = crate::window_shape::compile_frame_program(&mut renderer) else {
            eprintln!(
                "frame shader compile unavailable; skipping fullscreen frame-cache prune check"
            );
            return;
        };
        let texture = renderer
            .import_memory(
                &[0, 0, 0, 0],
                Fourcc::Abgr8888,
                Size::<i32, Buffer>::from((1, 1)),
                false,
            )
            .expect("cached frame texture");
        let mut scene = Scene::new_for_tests();
        let floating =
            crate::window_shape::frame_params(crate::window_shape::FrameRequest::managed(
                crate::appearance::WindowShape::Unified,
                true,
                1.0,
                false,
                false,
                false,
            ));
        let dst = Rectangle::<i32, Physical>::from_size((16, 16).into());
        let framed = FramedWindowElement::new(
            texture.clone(),
            program,
            dst,
            floating,
            [255, 255, 255, 255],
            Vec::new(),
        );
        scene.frame_cache.entries.insert(
            Some(7),
            CachedFramed {
                key: FrameKey {
                    decorated: true,
                    geometry_loc: Point::from((0, 0)),
                    commits: vec![CommitCounter::from(1)],
                    texture_size: Size::from((16, 16)),
                    params: floating,
                    border_color: [255, 255, 255, 255],
                },
                element: framed,
            },
        );
        scene.frame_cache.clip_keys.insert(
            (Some(7), 0, 0),
            ClipKey {
                outline: dst,
                radius_px: floating.radius_px,
                border_width_px: floating.border_width_px,
                border_color: [255, 255, 255, 255],
            },
        );
        scene
            .frame_cache
            .border_ids
            .insert((Some(7), 0, 0), Id::new());
        scene
            .frame_cache
            .border_commits
            .insert((Some(7), 0, 0), vec![CommitCounter::from(1)]);
        scene.frame_cache.ssd_textures.insert(
            7,
            CachedSsdTexture {
                element_id: Id::new(),
                commit: CommitCounter::from(1),
                format: Fourcc::Abgr8888,
                size: Size::from((1, 1)),
                texture,
            },
        );

        // Record window 7 as live on the floating frame.
        scene.prune_frame_cache_windows([(7, false)].into_iter(), |id| id == 7);
        assert!(scene.frame_cache.entries.contains_key(&Some(7)));
        // Fullscreen has no frame shader; the window leaves the live set and
        // its cached texture must be freed by this prune, not later.
        scene.prune_frame_cache_windows([(7, true)].into_iter(), |_| false);
        assert!(
            scene.frame_cache.entries.is_empty(),
            "cached frame texture freed immediately"
        );
        assert!(!scene.frame_cache.clip_keys.contains_key(&(Some(7), 0, 0)));
        assert!(!scene.frame_cache.border_ids.contains_key(&(Some(7), 0, 0)));
        assert!(
            !scene
                .frame_cache
                .border_commits
                .contains_key(&(Some(7), 0, 0))
        );
        assert!(!scene.frame_cache.ssd_textures.contains_key(&7));
        assert_eq!(scene.frame_cache_live, Some(HashSet::new()));
    }

    #[test]
    fn output_scale_lookup_uses_the_rendered_output() {
        use smithay::output::{Mode, Output, PhysicalProperties, Scale, Subpixel};

        fn output(name: &str, scale: f64) -> Output {
            let output = Output::new(
                name.to_string(),
                PhysicalProperties {
                    size: (0, 0).into(),
                    subpixel: Subpixel::Unknown,
                    make: "DELIMA".into(),
                    model: "Test".into(),
                },
            );
            output.change_current_state(
                Some(Mode {
                    size: (1920, 1080).into(),
                    refresh: 60_000,
                }),
                None,
                Some(Scale::Fractional(scale)),
                None,
            );
            output
        }

        let display: smithay::reexports::wayland_server::Display<State> =
            smithay::reexports::wayland_server::Display::new().expect("wayland display");
        let primary = output("primary", 1.0);
        let secondary = output("secondary", 2.0);
        let mut state = State::new_for_tests(&display.handle(), primary.clone());
        state.space_mut().map_output(&primary, (0, 0));
        state.space_mut().map_output(&secondary, (1920, 0));

        assert_eq!(output_scale_at(&state, (0, 0).into()), 1.0);
        assert_eq!(output_scale_at(&state, (1920, 0).into()), 2.0);
        assert_eq!(
            output_scale_at(&state, (5000, 0).into()),
            1.0,
            "unmapped origin falls back to the primary output"
        );

        let border = |scale: f64| {
            crate::window_shape::frame_params(crate::window_shape::FrameRequest::managed(
                crate::appearance::WindowShape::Unified,
                true,
                scale,
                false,
                false,
                false,
            ))
        };
        let primary_border = border(output_scale_at(&state, (0, 0).into()));
        let secondary_border = border(output_scale_at(&state, (1920, 0).into()));
        assert_eq!(primary_border.radius_px, 8.0);
        assert_eq!(primary_border.border_width_px, 1.0);
        assert_eq!(secondary_border.radius_px, 16.0);
        assert_eq!(secondary_border.border_width_px, 2.0);
        assert_ne!(
            primary_border, secondary_border,
            "second output border geometry must differ with its scale"
        );
    }

    #[test]
    fn clip_path_reuses_scratch_buffers_across_frames() {
        use smithay::backend::allocator::Fourcc;
        use smithay::backend::egl::{EGLContext, EGLDisplay, native::EGLSurfacelessDisplay};
        use smithay::backend::renderer::element::Kind;
        use smithay::backend::renderer::element::memory::{
            MemoryRenderBuffer, MemoryRenderBufferRenderElement,
        };
        use smithay::backend::renderer::utils::draw_render_elements;
        use smithay::backend::renderer::{Bind, Frame, Offscreen, Renderer};

        let iters: usize = std::env::var("DELIMA_R4_CLIP_FRAMES")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(2);
        let Some(display) = unsafe { EGLDisplay::new(EGLSurfacelessDisplay) }.ok() else {
            eprintln!("no EGL; skipping clip scratch reuse check");
            return;
        };
        let context = EGLContext::new(&display).expect("egl context");
        let mut renderer =
            unsafe { smithay::backend::renderer::gles::GlesRenderer::new(context) }.expect("gles");
        let Ok(program) = crate::window_shape::compile_clip_surface_program(&mut renderer) else {
            eprintln!("clip shader compile unavailable; skipping clip scratch reuse check");
            return;
        };
        let side: i32 = 64;
        let pixels = vec![255u8; (side * side * 4) as usize];
        let buffer = MemoryRenderBuffer::from_slice(
            &pixels,
            Fourcc::Abgr8888,
            (side, side),
            1,
            Transform::Normal,
            None,
        );
        let inner = MemoryRenderBufferRenderElement::from_buffer(
            &mut renderer,
            Point::<f64, Physical>::from((0.0, 0.0)),
            &buffer,
            Some(1.0),
            None,
            Some(Size::<i32, Logical>::from((side, side))),
            Kind::Unspecified,
        )
        .expect("memory element");
        let outline = Rectangle::<i32, Physical>::from_size((side, side).into());
        let texture_size = Size::<i32, Buffer>::from((side, side));
        let texture = renderer
            .import_memory(
                &pixels,
                Fourcc::Abgr8888,
                Size::<i32, Buffer>::from((side, side)),
                false,
            )
            .expect("clipped texture");
        let scratch = Rc::new(RefCell::new(CornerRegionScratch::default()));
        let element = UiElement::Clipped(Box::new(ClippedSurfaceElement::new(
            UiElement::Ssd(inner),
            program,
            texture,
            outline,
            8.0,
            texture_size,
            false,
            false,
            Rc::clone(&scratch),
        )));
        let full = Rectangle::from_size(Size::<i32, Physical>::from((side, side)));
        let mut target: GlesTexture = renderer
            .create_buffer(Fourcc::Argb8888, Size::<i32, Buffer>::from((side, side)))
            .expect("target texture");
        let mut framebuffer = renderer.bind(&mut target).expect("bind target");
        let mut frame = Renderer::render(
            &mut renderer,
            &mut framebuffer,
            full.size,
            SCENE_TEXTURE_TRANSFORM,
        )
        .expect("render target");
        frame
            .clear(Color32F::new(0.0, 0.0, 0.0, 0.0), &[full])
            .expect("clear target");
        let mut baseline = None;
        for _ in 0..iters {
            let _ = element.opaque_regions(1.0.into());
            draw_render_elements(&mut frame, 1.0, std::slice::from_ref(&element), &[full])
                .expect("draw clipped surface");
            let capacities = scratch.borrow().capacities();
            if let Some(expected) = baseline {
                assert_eq!(
                    capacities, expected,
                    "clip scratch buffers must not grow after the first frame"
                );
            } else {
                baseline = Some(capacities);
            }
        }
        let _ = frame.finish();
    }
}
