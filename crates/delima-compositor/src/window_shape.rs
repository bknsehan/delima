//! Pure window frame policy and geometry helpers.
//!
//! The compositor clips managed windows to DELIMA's silhouette in the blit
//! shader. Everything that decides *whether* and *how much* to clip lives here
//! as pure functions so the policy can be unit-tested without a GPU and cannot
//! drift between the offscreen window element and snapshots.

use smithay::backend::renderer::gles::{
    GlesRenderer, GlesTexProgram, Uniform, UniformName, UniformType,
};
use smithay::utils::{Buffer, Logical, Physical, Point, Rectangle, Size, Transform};

use crate::appearance::WindowShape;
use crate::snapping::Rect;

/// Logical corner radius of a floating unified window.
pub const FLOATING_RADIUS: f32 = 8.0;

/// Logical width of the unified hairline border.
pub const BORDER_WIDTH: f32 = 1.0;

/// Logical-to-physical scale of a frame radius/border width.
fn scaled(points: f32, scale: f64) -> f32 {
    (f64::from(points) * scale) as f32
}

/// Inputs that decide one window's frame treatment.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FrameRequest {
    /// Active silhouette policy.
    pub shape: WindowShape,
    /// Whether the unified hairline is enabled.
    pub border: bool,
    /// Output scale (`1.0` at 1x, `1.5` at fractional 1.5x).
    pub scale: f64,
    /// Fullscreen windows keep the direct-scanout fast path untouched.
    pub fullscreen: bool,
    /// X11 override-redirect windows (menus, tooltips, Wine dialogs).
    pub override_redirect: bool,
    /// An `xdg_popup` surface; popups are never clipped by their parent frame.
    pub popup: bool,
    /// A `wlr-layer-shell` surface; the shell owns its panel/overlay chrome.
    pub layer: bool,
    /// Maximized, tiled or snapped windows sit flush to their slot.
    pub snapped: bool,
}

impl FrameRequest {
    /// A managed toplevel with the appearance keys and output scale applied.
    #[must_use]
    pub fn managed(
        shape: WindowShape,
        border: bool,
        scale: f64,
        fullscreen: bool,
        snapped: bool,
        override_redirect: bool,
    ) -> Self {
        Self {
            shape,
            border,
            scale,
            fullscreen,
            override_redirect,
            popup: false,
            layer: false,
            snapped,
        }
    }

    /// An `xdg_popup` or layer surface, which the compositor never frames.
    #[must_use]
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn auxiliary(shape: WindowShape, border: bool, scale: f64, popup: bool) -> Self {
        Self {
            shape,
            border,
            scale,
            fullscreen: false,
            override_redirect: false,
            popup,
            layer: !popup,
            snapped: false,
        }
    }
}

/// Frame parameters for one window, in physical pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FrameParams {
    /// Whether the compositor must clip the window to its visual frame.
    pub clip: bool,
    /// Corner radius in physical pixels (`0.0` = square).
    pub radius_px: f32,
    /// Inward hairline width in physical pixels (`0.0` = no border).
    pub border_width_px: f32,
}

impl FrameParams {
    /// No frame treatment: direct draw, zero offscreen work.
    pub const NONE: Self = Self {
        clip: false,
        radius_px: 0.0,
        border_width_px: 0.0,
    };

    /// Whether the compositor has to render the window through the offscreen
    /// frame pass. Square, borderless windows (`radius == 0 && border == 0`,
    /// e.g. maximized/snapped) are drawn directly in a single pass; `clip`
    /// then only asks the scene to crop edge overflow against the slot.
    #[must_use]
    pub fn needs_frame(self) -> bool {
        self.radius_px > 0.0 || self.border_width_px > 0.0
    }
}

/// Pure policy: decides clipping, radius and hairline width for one window.
///
/// Native windows, fullscreen windows, X11 override-redirect windows, popups
/// and layer-shell surfaces are all skipped completely. Managed floating
/// windows under `Unified` get DELIMA's `8px * scale` corners.
/// Maximized/tiled/snapped windows clip square and drop the hairline so they
/// sit 100% flush in their slot.
#[must_use]
pub fn frame_params(request: FrameRequest) -> FrameParams {
    if request.popup
        || request.layer
        || request.override_redirect
        || request.fullscreen
        || (request.shape == WindowShape::Native && !request.snapped)
    {
        return FrameParams::NONE;
    }
    let radius_px = if request.snapped {
        0.0
    } else {
        scaled(FLOATING_RADIUS, request.scale)
    };
    let border_width_px = if request.border
        && !request.snapped
        && request.shape == WindowShape::Unified
    {
        scaled(BORDER_WIDTH, request.scale)
    } else {
        0.0
    };
    // A maximized/tiled window must be clipped to its work-area outline even
    // under `Native` shape: an oversized client buffer must never bleed past
    // the bottom panel. `clip` requests a direct crop against that outline;
    // with radius 0 and no border `needs_frame()` stays false so no offscreen
    // `FramedWindowElement` texture is allocated on every client commit.
    FrameParams {
        clip: true,
        radius_px,
        border_width_px,
    }
}

/// The window's true visual frame in logical output coordinates.
///
/// `location` is the mapped client geometry origin, `geometry_size` is the
/// mapped client geometry's size (never the buffer bounding box: CSD shadow
/// padding is deliberately trimmed). Server-decorated windows extend upward by
/// the titlebar; CSD and X11 windows use the geometry rect exactly.
#[must_use]
pub fn visual_frame_rect(
    server_decorated: bool,
    location: Point<i32, Logical>,
    geometry_size: Size<i32, Logical>,
    titlebar: i32,
) -> Rect {
    if server_decorated {
        Rect::new(
            location.x,
            location.y - titlebar,
            geometry_size.w,
            geometry_size.h + titlebar,
        )
    } else {
        Rect::new(location.x, location.y, geometry_size.w, geometry_size.h)
    }
}

/// Converts a straight-alpha `[u8; 4]` token into shader floats.
#[must_use]
pub fn rgba_f32(rgba: [u8; 4]) -> [f32; 4] {
    [
        f32::from(rgba[0]) / 255.0,
        f32::from(rgba[1]) / 255.0,
        f32::from(rgba[2]) / 255.0,
        f32::from(rgba[3]) / 255.0,
    ]
}

/// Window-local uniforms for the unified frame shader.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FrameUniforms {
    /// Size of the destination rect in physical pixels. The shader scales the
    /// vertex shader's normalized `v_coords` by this to get window-local SDF
    /// coordinates, independent of position, crop and Y orientation.
    pub clip_size: (f32, f32),
    /// Corner radius in physical pixels.
    pub radius: f32,
    /// Hairline width in physical pixels (`0.0` disables the border).
    pub border_width: f32,
    /// Straight-alpha RGBA hairline color.
    pub border_color: [f32; 4],
}

impl FrameUniforms {
    /// Builds the uniforms for one destination rectangle.
    #[must_use]
    pub fn new(
        clip: Rectangle<i32, Physical>,
        radius: f32,
        border_width: f32,
        border_color: [u8; 4],
    ) -> Self {
        Self {
            clip_size: (clip.size.w as f32, clip.size.h as f32),
            radius,
            border_width,
            border_color: rgba_f32(border_color),
        }
    }

    /// Uniform list passed to `render_texture_from_to`.
    #[must_use]
    pub fn uniforms(&self) -> [Uniform<'static>; 4] {
        [
            Uniform::new("clip_size", self.clip_size),
            Uniform::new("radius", self.radius),
            Uniform::new("border_width", self.border_width),
            Uniform::new("border_color", self.border_color),
        ]
    }
}

/// Unified window frame shader: clips a window texture to DELIMA's rounded
/// silhouette and optionally paints a crisp inward hairline.
///
/// Straight sides are pixel-crisp (coverage follows the true pixel boundary);
/// only rounded corners carry a tight subpixel anti-aliased band. The border is
/// composited source-over inside the `[-border_width .. 0]` band *before* the
/// outer alpha mask so the hairline keeps its full contrast.
pub const FRAME_SHADER: &str = r#"
//_DEFINES
precision mediump float;
varying vec2 v_coords;
uniform sampler2D tex;

uniform vec2 clip_size;
uniform float radius;
uniform float border_width;
uniform vec4 border_color;
void main() {
    vec4 color = texture2D(tex, v_coords);
    // The vertex shader maps the full source texture to `0..1` regardless of
    // the destination position, damage crop, framebuffer origin or Y flip.
    // Scaling those normalized coordinates by `clip_size` therefore gives the
    // window-local SDF position in exactly the same space on every backend.
    vec2 local = v_coords * clip_size;
    vec2 half_size = clip_size * 0.5;
    vec2 d = abs(local - half_size) - half_size + vec2(radius);
    float dist = length(max(d, 0.0)) + min(max(d.x, d.y), 0.0) - radius;
    // Inside the rounded corner arcs only (`d.x >= 0 && d.y >= 0`); straight
    // perimeter uses the pixel-boundary test instead of a 1px feather.
    float corner = step(0.0, d.x) * step(0.0, d.y);
    float edge = clamp(0.5 - dist, 0.0, 1.0);
    float corner_aa = clamp(0.5 - dist / 0.75, 0.0, 1.0);
    float outer = mix(edge, corner_aa, corner);
    if (border_width > 0.0) {
        // Inner edge of the hairline is crisp; the outer edge is the same
        // pixel-boundary/corner AA mask so the border meets the silhouette.
        float border_mask = clamp(dist + border_width + 0.5, 0.0, 1.0) * border_color.a;
        color = vec4(border_color.rgb * border_mask, border_mask)
            + color * (1.0 - border_mask);
    }
    color *= outer;
    gl_FragColor = color;
}
"#;

/// Compiles the unified window-frame shader once per renderer.
pub fn compile_frame_program(renderer: &mut GlesRenderer) -> Result<GlesTexProgram, String> {
    renderer
        .compile_custom_texture_shader(
            FRAME_SHADER,
            &[
                UniformName::new("clip_size", UniformType::_2f),
                UniformName::new("radius", UniformType::_1f),
                UniformName::new("border_width", UniformType::_1f),
                UniformName::new("border_color", UniformType::_4f),
            ],
        )
        .map_err(|error| format!("frame shader: {error:?}"))
}

/// Affine mapping from Smithay's normalized `v_coords` to window-outline
/// physical pixels, plus the rounded-rectangle mask parameters.
///
/// `v_coords` is not window-outline space: for a direct surface element it is
/// normalized *texture* space. This struct carries the inverse of Smithay
/// 0.7's `build_texture_mat` so the fragment shader can recover the exact
/// outline-local position for any source crop, buffer transform or texture Y
/// flip.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ClipSurfaceUniforms {
    /// Window-outline size in physical pixels.
    pub clip_size: (f32, f32),
    /// Corner radius in physical pixels.
    pub radius: f32,
    /// Column applied to `v_coords.x`.
    pub input_x: (f32, f32),
    /// Column applied to `v_coords.y`.
    pub input_y: (f32, f32),
    /// Translation in outline-local pixels.
    pub input_offset: (f32, f32),
}

impl ClipSurfaceUniforms {
    /// Builds the inverse mapping for one draw call.
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        transform: Transform,
        texture_size: Size<i32, Buffer>,
        y_inverted: bool,
        outline: Rectangle<i32, Physical>,
        radius: f32,
    ) -> Self {
        let dst_src = transform.transform_size(src.size);
        let tex_w = f64::from(texture_size.w.max(1));
        let tex_h = f64::from(texture_size.h.max(1));
        let scale_x = if dst_src.w > 0.0 {
            f64::from(dst.size.w) / dst_src.w
        } else {
            0.0
        };
        let scale_y = if dst_src.h > 0.0 {
            f64::from(dst.size.h) / dst_src.h
        } else {
            0.0
        };
        let linear = transform_linear(transform);
        let det = linear[0][0] * linear[1][1] - linear[0][1] * linear[1][0];
        let inverse = if det.abs() > 1e-12 {
            [
                [linear[1][1] / det, -linear[0][1] / det],
                [-linear[1][0] / det, linear[0][0] / det],
            ]
        } else {
            [[1.0, 0.0], [0.0, 1.0]]
        };
        // C = diag(dst / transformed_src) * inverse(transform).
        let c00 = scale_x * inverse[0][0];
        let c01 = scale_x * inverse[0][1];
        let c10 = scale_y * inverse[1][0];
        let c11 = scale_y * inverse[1][1];
        // A = C * diag(texture_size).
        let mut a = [
            [c00 * tex_w, c01 * tex_h],
            [c10 * tex_w, c11 * tex_h],
        ];
        let translation = transform_translation(transform, dst_src);
        let qx = -(src.loc.x + translation.0);
        let qy = -(src.loc.y + translation.1);
        let mut offset = (
            c00 * qx
                + c01 * qy
                + (i64::from(dst.loc.x) - i64::from(outline.loc.x)) as f64,
            c10 * qx
                + c11 * qy
                + (i64::from(dst.loc.y) - i64::from(outline.loc.y)) as f64,
        );
        if y_inverted {
            // Smithay applies `flip_y` after `build_texture_mat`:
            // `v_coords = (u, 1 - v)`. Fold it into the affine map.
            let old_y = [a[0][1], a[1][1]];
            a[0][1] = -a[0][1];
            a[1][1] = -a[1][1];
            offset.0 += old_y[0];
            offset.1 += old_y[1];
        }
        Self {
            clip_size: (outline.size.w as f32, outline.size.h as f32),
            radius,
            input_x: (a[0][0] as f32, a[1][0] as f32),
            input_y: (a[0][1] as f32, a[1][1] as f32),
            input_offset: (offset.0 as f32, offset.1 as f32),
        }
    }

    /// Maps one normalized texture coordinate to outline-local pixels.
    ///
    /// Mirrors the shader's `input_x * v.x + input_y * v.y + input_offset`
    /// exactly, so unit tests can verify the inverse against Smithay's
    /// `build_texture_mat`.
    #[must_use]
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn local_at(&self, uv: (f32, f32)) -> (f32, f32) {
        (
            self.input_x.0 * uv.0 + self.input_y.0 * uv.1 + self.input_offset.0,
            self.input_x.1 * uv.0 + self.input_y.1 * uv.1 + self.input_offset.1,
        )
    }

    /// Uniform list passed to [`GlesFrame::override_default_tex_program`].
    #[must_use]
    pub fn uniforms(&self) -> [Uniform<'static>; 5] {
        [
            Uniform::new("clip_size", self.clip_size),
            Uniform::new("radius", self.radius),
            Uniform::new("input_x", self.input_x),
            Uniform::new("input_y", self.input_y),
            Uniform::new("input_offset", self.input_offset),
        ]
    }
}

/// Linear part of Smithay 0.7's `Transform::matrix()`, row-major.
fn transform_linear(transform: Transform) -> [[f64; 2]; 2] {
    match transform {
        Transform::Normal => [[1.0, 0.0], [0.0, 1.0]],
        Transform::_90 => [[0.0, 1.0], [-1.0, 0.0]],
        Transform::_180 => [[-1.0, 0.0], [0.0, -1.0]],
        Transform::_270 => [[0.0, -1.0], [1.0, 0.0]],
        Transform::Flipped => [[-1.0, 0.0], [0.0, 1.0]],
        Transform::Flipped90 => [[0.0, 1.0], [1.0, 0.0]],
        Transform::Flipped180 => [[1.0, 0.0], [0.0, -1.0]],
        Transform::Flipped270 => [[0.0, -1.0], [-1.0, 0.0]],
    }
}

/// Translation Smithay applies after the transform matrix.
fn transform_translation(
    transform: Transform,
    dst_src: Size<f64, Buffer>,
) -> (f64, f64) {
    match transform {
        Transform::Normal => (0.0, 0.0),
        Transform::_90 => (0.0, dst_src.w),
        Transform::_180 => (dst_src.w, dst_src.h),
        Transform::_270 => (dst_src.h, 0.0),
        Transform::Flipped => (dst_src.w, 0.0),
        Transform::Flipped90 => (0.0, 0.0),
        Transform::Flipped180 => (0.0, dst_src.h),
        Transform::Flipped270 => (dst_src.h, dst_src.w),
    }
}

/// Clip-surface shader: masks a direct surface element to the window outline's
/// rounded silhouette without an offscreen FBO bake.
///
/// `input_x`/`input_y`/`input_offset` are the inverse texture mapping described
/// by [`ClipSurfaceUniforms`]. The outer-mask math is byte-for-byte the same as
/// [`FRAME_SHADER`], so direct and fallback frames are visually identical.
pub const CLIP_SURFACE_SHADER: &str = r#"
//_DEFINES_
#if defined(EXTERNAL)
#extension GL_OES_EGL_image_external : require
#endif
precision mediump float;
varying vec2 v_coords;
#if defined(EXTERNAL)
uniform samplerExternalOES tex;
#else
uniform sampler2D tex;
#endif

uniform float alpha;
uniform vec2 clip_size;
uniform float radius;
uniform vec2 input_x;
uniform vec2 input_y;
uniform vec2 input_offset;
void main() {
    vec4 color = texture2D(tex, v_coords);
#if defined(NO_ALPHA)
    color = vec4(color.rgb, 1.0) * alpha;
#else
    color = color * alpha;
#endif
    vec2 local = input_x * v_coords.x + input_y * v_coords.y + input_offset;
    vec2 half_size = clip_size * 0.5;
    vec2 d = abs(local - half_size) - half_size + vec2(radius);
    float dist = length(max(d, 0.0)) + min(max(d.x, d.y), 0.0) - radius;
    float corner = step(0.0, d.x) * step(0.0, d.y);
    float edge = clamp(0.5 - dist, 0.0, 1.0);
    float corner_aa = clamp(0.5 - dist / 0.75, 0.0, 1.0);
    color *= mix(edge, corner_aa, corner);
    gl_FragColor = color;
}
"#;

/// Compiles the direct-surface clipping shader once per renderer.
pub fn compile_clip_surface_program(
    renderer: &mut GlesRenderer,
) -> Result<GlesTexProgram, String> {
    renderer
        .compile_custom_texture_shader(
            CLIP_SURFACE_SHADER,
            &[
                UniformName::new("clip_size", UniformType::_2f),
                UniformName::new("radius", UniformType::_1f),
                UniformName::new("input_x", UniformType::_2f),
                UniformName::new("input_y", UniformType::_2f),
                UniformName::new("input_offset", UniformType::_2f),
            ],
        )
        .map_err(|error| format!("clip surface shader: {error:?}"))
}

/// Border-only shader for a direct window: draws the inward hairline as one
/// quad above the already-clipped base.
///
/// Premultiplied alpha is preserved: both RGB and alpha are multiplied by the
/// outer coverage, so a fragment outside the rounded silhouette contributes
/// nothing to the backdrop. The border mask itself is the exact same SDF band
/// used by [`FRAME_SHADER`].
pub const BORDER_SHADER: &str = r#"
//_DEFINES_
precision mediump float;
varying vec2 v_coords;
uniform vec2 clip_size;
uniform float radius;
uniform float border_width;
uniform vec4 border_color;
void main() {
    vec2 local = v_coords * clip_size;
    vec2 half_size = clip_size * 0.5;
    vec2 d = abs(local - half_size) - half_size + vec2(radius);
    float dist = length(max(d, 0.0)) + min(max(d.x, d.y), 0.0) - radius;
    float corner = step(0.0, d.x) * step(0.0, d.y);
    float edge = clamp(0.5 - dist, 0.0, 1.0);
    float corner_aa = clamp(0.5 - dist / 0.75, 0.0, 1.0);
    float outer = mix(edge, corner_aa, corner);
    float border_mask = clamp(dist + border_width + 0.5, 0.0, 1.0) * border_color.a;
    gl_FragColor = vec4(border_color.rgb * border_mask * outer, border_mask * outer);
}
"#;

/// Compiles the border-only shader once per renderer.
pub fn compile_border_program(renderer: &mut GlesRenderer) -> Result<GlesTexProgram, String> {
    renderer
        .compile_custom_texture_shader(
            BORDER_SHADER,
            &[
                UniformName::new("clip_size", UniformType::_2f),
                UniformName::new("radius", UniformType::_1f),
                UniformName::new("border_width", UniformType::_1f),
                UniformName::new("border_color", UniformType::_4f),
            ],
        )
        .map_err(|error| format!("border shader: {error:?}"))
}

/// The four `radius_px * radius_px` corner squares of a window outline.
///
/// The radius is clamped to half the outline's shortest side so the squares
/// never overlap on a tiny window.
#[must_use]
pub fn corner_squares(
    outline: Rectangle<i32, Physical>,
    radius_px: f32,
) -> [Rectangle<i32, Physical>; 4] {
    let max_radius = outline.size.w.min(outline.size.h).max(0) / 2;
    let radius = if radius_px.is_finite() {
        radius_px.max(0.0).ceil() as i32
    } else {
        0
    }
    .clamp(0, max_radius);
    let left = outline.loc.x;
    let top = outline.loc.y;
    let right = outline.loc.x + outline.size.w - radius;
    let bottom = outline.loc.y + outline.size.h - radius;
    [
        Rectangle::new((left, top).into(), (radius, radius).into()),
        Rectangle::new((right, top).into(), (radius, radius).into()),
        Rectangle::new((left, bottom).into(), (radius, radius).into()),
        Rectangle::new((right, bottom).into(), (radius, radius).into()),
    ]
}

/// Whether a direct surface element needs the clip shader.
///
/// Interior elements that stay clear of all four rounded-corner squares and do
/// not overflow the outline are emitted raw: zero shader work and full
/// `underlying_storage`/plane eligibility.
#[must_use]
pub fn will_clip(
    geometry: Rectangle<i32, Physical>,
    outline: Rectangle<i32, Physical>,
    radius_px: f32,
) -> bool {
    let contained = geometry.loc.x >= outline.loc.x
        && geometry.loc.y >= outline.loc.y
        && geometry.loc.x + geometry.size.w <= outline.loc.x + outline.size.w
        && geometry.loc.y + geometry.size.h <= outline.loc.y + outline.size.h;
    if !contained {
        return true;
    }
    if radius_px <= 0.0 {
        return false;
    }
    corner_squares(outline, radius_px)
        .into_iter()
        .any(|corner| !corner.is_empty() && geometry.overlaps(corner))
}

/// Reusable scratch buffers for [`corner_trimmed_opaque_regions_into`].
///
/// The renderer keeps one of these across frames so trimming a window's
/// opaque regions never allocates a fresh vector for every corner subtraction.
#[derive(Default)]
pub struct CornerRegionScratch {
    out: Vec<Rectangle<i32, Physical>>,
    remaining: Vec<Rectangle<i32, Physical>>,
}

impl CornerRegionScratch {
    /// The trimmed regions produced by the last call.
    #[must_use]
    pub fn regions(&self) -> &[Rectangle<i32, Physical>] {
        &self.out
    }

    /// Capacities of the reusable `(out, remaining)` buffers.
    #[cfg(test)]
    #[must_use]
    pub fn capacities(&self) -> (usize, usize) {
        (self.out.capacity(), self.remaining.capacity())
    }
}

/// Trims element-local opaque regions to the window outline and excludes the
/// four corner squares.
///
/// Without this, `OutputDamageTracker` would cull whatever sits behind the
/// rounded corners because the game surface claims those pixels as opaque.
/// Results are written to `scratch`, which is reused across frames.
pub fn corner_trimmed_opaque_regions_into(
    scratch: &mut CornerRegionScratch,
    regions: impl IntoIterator<Item = Rectangle<i32, Physical>>,
    element_geometry: Rectangle<i32, Physical>,
    outline: Rectangle<i32, Physical>,
    radius_px: f32,
) {
    scratch.out.clear();
    let squares = corner_squares(outline, radius_px);
    for mut region in regions {
        region.loc += element_geometry.loc;
        let Some(clipped) = region.intersection(outline) else {
            continue;
        };
        let mut remaining = std::mem::take(&mut scratch.remaining);
        remaining.clear();
        remaining.push(clipped);
        scratch.remaining = Rectangle::subtract_rects_many_in_place(
            remaining,
            squares.iter().copied().filter(|corner| !corner.is_empty()),
        );
        for mut piece in scratch.remaining.iter().copied() {
            piece.loc -= element_geometry.loc;
            if !piece.is_empty() {
                scratch.out.push(piece);
            }
        }
    }
}

/// Signed distance to a rounded rectangle: `0` on the outline, negative
/// inside, positive outside.
#[must_use]
#[cfg_attr(not(test), allow(dead_code))]
pub fn rounded_rect_distance(point: (f32, f32), size: (f32, f32), radius: f32) -> f32 {
    let half = (size.0 * 0.5, size.1 * 0.5);
    let dx = (point.0 - half.0).abs() - half.0 + radius;
    let dy = (point.1 - half.1).abs() - half.1 + radius;
    (dx.max(0.0).powi(2) + dy.max(0.0).powi(2)).sqrt() + dx.max(dy).min(0.0) - radius
}

/// Outer-frame coverage at a point, in `0..=1`, mirrored for unit tests.
///
/// Straight edges use a hard pixel-boundary test (`0.5 - dist`); only points
/// inside a rounded corner arc (`d.x >= 0 && d.y >= 0`) get the tight subpixel
/// anti-aliasing band.
#[must_use]
#[cfg_attr(not(test), allow(dead_code))]
pub fn frame_coverage(point: (f32, f32), size: (f32, f32), radius: f32) -> f32 {
    let half = (size.0 * 0.5, size.1 * 0.5);
    let dx = (point.0 - half.0).abs() - half.0 + radius;
    let dy = (point.1 - half.1).abs() - half.1 + radius;
    let dist = (dx.max(0.0).powi(2) + dy.max(0.0).powi(2)).sqrt() + dx.max(dy).min(0.0) - radius;
    let edge = (0.5 - dist).clamp(0.0, 1.0);
    if dx >= 0.0 && dy >= 0.0 {
        // Mirrors the shader's fixed ~0.75px band centred on the arc.
        (0.5 - dist / 0.75).clamp(0.0, 1.0)
    } else {
        edge
    }
}

/// Coverage of the inward hairline at a signed distance, in `0..=1`.
#[must_use]
#[cfg_attr(not(test), allow(dead_code))]
pub fn border_coverage(dist: f32, border_width: f32) -> f32 {
    if border_width <= 0.0 {
        0.0
    } else {
        (dist + border_width + 0.5).clamp(0.0, 1.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::backend::renderer::gles::UniformValue;

    /// Mirrors Smithay 0.7's `build_texture_mat` forward mapping, so the
    /// inverse in [`ClipSurfaceUniforms`] can be checked independently.
    fn forward_uv(
        local: (f64, f64),
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        transform: Transform,
        texture_size: Size<i32, Buffer>,
    ) -> (f64, f64) {
        let dst_src = transform.transform_size(src.size);
        let scale = (
            if dst.size.w != 0 {
                dst_src.w / f64::from(dst.size.w)
            } else {
                0.0
            },
            if dst.size.h != 0 {
                dst_src.h / f64::from(dst.size.h)
            } else {
                0.0
            },
        );
        let p = (local.0 * scale.0, local.1 * scale.1);
        let m = transform_linear(transform);
        let q = (
            m[0][0] * p.0 + m[0][1] * p.1,
            m[1][0] * p.0 + m[1][1] * p.1,
        );
        let translation = transform_translation(transform, dst_src);
        (
            (q.0 + translation.0 + src.loc.x) / f64::from(texture_size.w.max(1)),
            (q.1 + translation.1 + src.loc.y) / f64::from(texture_size.h.max(1)),
        )
    }

    #[test]
    fn clip_surface_mapping_round_trips_all_transforms() {
        let src = Rectangle::<f64, Buffer>::from_size((250.0, 500.0).into());
        let dst = Rectangle::<i32, Physical>::new((442, 144).into(), (500, 250).into());
        let outline = Rectangle::<i32, Physical>::new((400, 100).into(), (600, 400).into());
        let texture = Size::<i32, Buffer>::from((250, 500));
        let local_corners = [
            (0.0, 0.0),
            (f64::from(dst.size.w), 0.0),
            (f64::from(dst.size.w), f64::from(dst.size.h)),
            (0.0, f64::from(dst.size.h)),
        ];
        for transform in [
            Transform::Normal,
            Transform::_90,
            Transform::_180,
            Transform::_270,
            Transform::Flipped,
            Transform::Flipped90,
            Transform::Flipped180,
            Transform::Flipped270,
        ] {
            for y_inverted in [false, true] {
                let uniforms = ClipSurfaceUniforms::new(
                    src,
                    dst,
                    transform,
                    texture,
                    y_inverted,
                    outline,
                    8.0,
                );
                for local in local_corners {
                    let mut uv = forward_uv(local, src, dst, transform, texture);
                    if y_inverted {
                        uv.1 = 1.0 - uv.1;
                    }
                    let expected = (
                        (i64::from(dst.loc.x) - i64::from(outline.loc.x)) as f32
                            + local.0 as f32,
                        (i64::from(dst.loc.y) - i64::from(outline.loc.y)) as f32
                            + local.1 as f32,
                    );
                    let actual = uniforms.local_at((uv.0 as f32, uv.1 as f32));
                    assert!(
                        (actual.0 - expected.0).abs() < 0.01
                            && (actual.1 - expected.1).abs() < 0.01,
                        "{transform:?} y_inverted={y_inverted}: {actual:?} != {expected:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn clip_surface_mapping_handles_crops_offsets_and_flips() {
        let full = Rectangle::<f64, Buffer>::from_size((100.0, 100.0).into());
        let texture = Size::<i32, Buffer>::from((100, 100));
        let outline = Rectangle::<i32, Physical>::from_size((100, 50).into());
        let dst = Rectangle::<i32, Physical>::new((10, 20).into(), (100, 50).into());
        let normal =
            ClipSurfaceUniforms::new(full, dst, Transform::Normal, texture, false, outline, 8.0);
        assert_eq!(normal.local_at((0.0, 0.0)), (10.0, 20.0));
        assert_eq!(normal.local_at((1.0, 1.0)), (110.0, 70.0));
        assert_eq!(normal.clip_size, (100.0, 50.0));

        // A cropped source only spans the middle of the texture.
        let cropped_src =
            Rectangle::<f64, Buffer>::new((50.0, 0.0).into(), (100.0, 100.0).into());
        let cropped = ClipSurfaceUniforms::new(
            cropped_src,
            Rectangle::<i32, Physical>::from_size((100, 100).into()),
            Transform::Normal,
            Size::<i32, Buffer>::from((200, 100)),
            false,
            Rectangle::<i32, Physical>::from_size((100, 100).into()),
            8.0,
        );
        assert_eq!(cropped.local_at((0.25, 0.0)), (0.0, 0.0));
        assert_eq!(cropped.local_at((0.75, 1.0)), (100.0, 100.0));

        // A subsurface offset is measured relative to the window outline.
        let subsurface = ClipSurfaceUniforms::new(
            full,
            Rectangle::<i32, Physical>::new((30, 40).into(), (50, 40).into()),
            Transform::Normal,
            texture,
            false,
            Rectangle::<i32, Physical>::new((10, 10).into(), (100, 80).into()),
            8.0,
        );
        assert_eq!(subsurface.local_at((0.0, 0.0)), (20.0, 30.0));
        assert_eq!(subsurface.local_at((1.0, 1.0)), (70.0, 70.0));

        // Flipped maps the texture's right edge to the destination's left.
        let flipped = ClipSurfaceUniforms::new(
            full,
            Rectangle::<i32, Physical>::from_size((100, 100).into()),
            Transform::Flipped,
            texture,
            false,
            Rectangle::<i32, Physical>::from_size((100, 100).into()),
            8.0,
        );
        assert_eq!(flipped.local_at((1.0, 0.0)), (0.0, 0.0));
        assert_eq!(flipped.local_at((0.0, 0.0)), (100.0, 0.0));

        // _90 swaps the source axes; verify against Smithay's own corners.
        let rotated = ClipSurfaceUniforms::new(
            Rectangle::<f64, Buffer>::from_size((50.0, 100.0).into()),
            Rectangle::<i32, Physical>::new((0, 0).into(), (100, 50).into()),
            Transform::_90,
            Size::<i32, Buffer>::from((50, 100)),
            false,
            Rectangle::<i32, Physical>::from_size((100, 50).into()),
            8.0,
        );
        assert_eq!(rotated.local_at((0.0, 1.0)), (0.0, 0.0));
        assert_eq!(rotated.local_at((0.0, 0.0)), (100.0, 0.0));
        assert_eq!(rotated.local_at((1.0, 0.0)), (100.0, 50.0));
        assert_eq!(rotated.local_at((1.0, 1.0)), (0.0, 50.0));
    }

    #[test]
    fn clip_surface_mapping_matches_smithay_corner_cases() {
        let dst = Rectangle::<i32, Physical>::new((0, 0).into(), (500, 250).into());
        let outline = Rectangle::<i32, Physical>::from_size((500, 250).into());
        let corners = [(0.0, 0.0), (500.0, 0.0), (500.0, 250.0), (0.0, 250.0)];
        let cases = [
            (Transform::Normal, (500, 250), [(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)]),
            (Transform::Flipped, (500, 250), [(1.0, 0.0), (0.0, 0.0), (0.0, 1.0), (1.0, 1.0)]),
            (Transform::_180, (500, 250), [(1.0, 1.0), (0.0, 1.0), (0.0, 0.0), (1.0, 0.0)]),
            (Transform::Flipped180, (500, 250), [(0.0, 1.0), (1.0, 1.0), (1.0, 0.0), (0.0, 0.0)]),
            (Transform::_90, (250, 500), [(0.0, 1.0), (0.0, 0.0), (1.0, 0.0), (1.0, 1.0)]),
            (Transform::_270, (250, 500), [(1.0, 0.0), (1.0, 1.0), (0.0, 1.0), (0.0, 0.0)]),
            (Transform::Flipped90, (250, 500), [(0.0, 0.0), (0.0, 1.0), (1.0, 1.0), (1.0, 0.0)]),
            (Transform::Flipped270, (250, 500), [(1.0, 1.0), (1.0, 0.0), (0.0, 0.0), (0.0, 1.0)]),
        ];
        for (transform, texture, uvs) in cases {
            let texture_size = Size::<i32, Buffer>::from(texture);
            let uniforms = ClipSurfaceUniforms::new(
                Rectangle::<f64, Buffer>::from_size((
                    f64::from(texture.0),
                    f64::from(texture.1),
                ).into()),
                dst,
                transform,
                texture_size,
                false,
                outline,
                8.0,
            );
            for (local, uv) in corners.into_iter().zip(uvs) {
                let actual = uniforms.local_at(uv);
                assert!(
                    (actual.0 - local.0 as f32).abs() < 0.01
                        && (actual.1 - local.1 as f32).abs() < 0.01,
                    "{transform:?}: uv {uv:?} -> {actual:?}, expected {local:?}"
                );
            }
        }
    }

    #[test]
    fn will_clip_only_for_corner_or_outline_overlap() {
        let outline = Rectangle::<i32, Physical>::from_size((100, 100).into());
        assert!(!will_clip(
            Rectangle::new((20, 20).into(), (50, 50).into()),
            outline,
            10.0
        ));
        assert!(will_clip(
            Rectangle::new((0, 0).into(), (5, 5).into()),
            outline,
            10.0
        ));
        assert!(will_clip(
            Rectangle::new((95, 95).into(), (5, 5).into()),
            outline,
            10.0
        ));
        assert!(!will_clip(
            Rectangle::new((0, 50).into(), (10, 10).into()),
            outline,
            10.0
        ));
        assert!(will_clip(
            Rectangle::new((-1, 50).into(), (10, 10).into()),
            outline,
            10.0
        ));
        assert!(!will_clip(
            Rectangle::new((20, 20).into(), (50, 50).into()),
            outline,
            0.0
        ));
    }

    #[test]
    fn opaque_regions_keep_interior_and_drop_corner_squares() {
        let mut scratch = CornerRegionScratch::default();
        let outline = Rectangle::<i32, Physical>::from_size((100, 100).into());
        let whole = Rectangle::<i32, Physical>::from_size((100, 100).into());
        corner_trimmed_opaque_regions_into(&mut scratch, [whole], whole, outline, 10.0);
        let trimmed = scratch.regions();
        let corners = corner_squares(outline, 10.0);
        for region in trimmed {
            for corner in corners {
                assert!(
                    corner.is_empty() || !region.overlaps(corner),
                    "opaque region {region:?} still overlaps corner {corner:?}"
                );
            }
        }
        let area: i32 = trimmed.iter().map(|region| region.size.w * region.size.h).sum();
        assert_eq!(area, 100 * 100 - 4 * 10 * 10);

        let interior = Rectangle::new((20, 20).into(), (10, 10).into());
        corner_trimmed_opaque_regions_into(&mut scratch, [interior], whole, outline, 10.0);
        assert_eq!(scratch.regions(), &[interior]);

        // Regions are returned relative to the element geometry.
        let geometry = Rectangle::new((10, 10).into(), (100, 100).into());
        corner_trimmed_opaque_regions_into(
            &mut scratch,
            [Rectangle::new((30, 30).into(), (10, 10).into())],
            geometry,
            outline,
            10.0,
        );
        assert_eq!(
            scratch.regions(),
            &[Rectangle::new((30, 30).into(), (10, 10).into())]
        );
    }

    #[test]
    fn border_hairline_math_matches_the_frame_shader() {
        let size = (100.0, 50.0);
        let radius = 8.0;
        let arc = radius - radius / 2.0f32.sqrt();
        let on_arc = rounded_rect_distance((arc, arc), size, radius);
        assert!(on_arc.abs() < 1e-3);
        assert_eq!(border_coverage(on_arc, 1.0), 1.0);
        assert_eq!(border_coverage(-0.5, 1.0), 1.0);
        assert_eq!(border_coverage(-1.5, 1.0), 0.0);
        assert_eq!(border_coverage(-0.5, 0.0), 0.0);
    }
    fn request(shape: WindowShape) -> FrameRequest {
        FrameRequest::managed(shape, true, 1.0, false, false, false)
    }

    #[test]
    fn unified_settings_and_round_frames_are_consistent() {
        let floating = frame_params(request(WindowShape::Unified));
        assert!(floating.clip);
        assert_eq!(floating.radius_px, 8.0);
        assert_eq!(floating.border_width_px, 1.0);
        assert!(floating.needs_frame());

        let hidpi = frame_params(FrameRequest {
            scale: 2.0,
            ..request(WindowShape::Unified)
        });
        assert_eq!(hidpi.radius_px, 16.0);
        assert_eq!(hidpi.border_width_px, 2.0);

        let no_border = frame_params(FrameRequest {
            border: false,
            ..request(WindowShape::Unified)
        });
        assert_eq!(no_border.radius_px, 8.0);
        assert_eq!(no_border.border_width_px, 0.0);
        assert!(no_border.clip, "clipping still applies without a border");
    }

    #[test]
    fn snapped_windows_are_square_and_flush() {
        let snapped = frame_params(FrameRequest {
            snapped: true,
            ..request(WindowShape::Unified)
        });
        assert!(snapped.clip, "snapped windows still trim CSD shadows");
        assert_eq!(snapped.radius_px, 0.0);
        assert_eq!(
            snapped.border_width_px, 0.0,
            "a flush maximized window must not gain a border gap"
        );
        assert!(
            !snapped.needs_frame(),
            "square borderless windows draw directly without an offscreen frame"
        );

        // Native shape still clips snapped/tiled windows to the work area so
        // an oversized buffer cannot bleed behind the panel.
        let native_snapped = frame_params(FrameRequest {
            shape: WindowShape::Native,
            snapped: true,
            ..request(WindowShape::Native)
        });
        assert!(native_snapped.clip);
        assert_eq!(native_snapped.radius_px, 0.0);
        assert_eq!(native_snapped.border_width_px, 0.0);
        assert!(!native_snapped.needs_frame());
    }

    #[test]
    fn native_fullscreen_override_redirect_popup_and_layer_skip_the_frame() {
        assert_eq!(
            frame_params(request(WindowShape::Native)),
            FrameParams::NONE
        );
        let shape = WindowShape::Unified;
        for request in [
            FrameRequest {
                fullscreen: true,
                ..request(shape)
            },
            FrameRequest {
                override_redirect: true,
                ..request(shape)
            },
            FrameRequest {
                popup: true,
                ..request(shape)
            },
            FrameRequest {
                layer: true,
                ..request(shape)
            },
        ] {
            assert_eq!(frame_params(request), FrameParams::NONE, "{request:?}");
        }
        assert_eq!(
            frame_params(FrameRequest::auxiliary(shape, true, 1.0, true)),
            FrameParams::NONE
        );
        assert_eq!(
            frame_params(FrameRequest::auxiliary(shape, true, 1.0, false)),
            FrameParams::NONE
        );
    }

    #[test]
    fn csd_clips_to_geometry_while_ssd_includes_the_titlebar() {
        let location = Point::from((100, 120));
        let size = Size::from((640, 480));
        // CSD: the client's buffer bbox is larger (shadow margin) but the
        // clip uses the mapped geometry rect only.
        let shadow_bbox = Rect::new(88, 108, 664, 504);
        let csd = visual_frame_rect(false, location, size, 36);
        assert_eq!(csd, Rect::new(100, 120, 640, 480));
        assert_ne!(csd, shadow_bbox, "shadow padding must never be the frame");
        // SSD: the compositor-drawn titlebar is part of the visual frame.
        let ssd = visual_frame_rect(true, location, size, 36);
        assert_eq!(ssd, Rect::new(100, 84, 640, 516));
        assert_eq!(ssd.y, location.y - 36);
        assert_eq!(ssd.bottom(), location.y + size.h);
    }

    #[test]
    fn frame_shader_clips_corners_crisply_with_tight_corner_aa() {
        const SIZE: (f32, f32) = (100.0, 50.0);
        const RADIUS: f32 = 8.0;
        assert_eq!(frame_coverage((50.5, 25.5), SIZE, 0.0), 1.0);
        assert_eq!(frame_coverage((0.6, 25.0), SIZE, RADIUS), 1.0);
        assert_eq!(frame_coverage((50.0, 0.6), SIZE, RADIUS), 1.0);
        assert_eq!(frame_coverage((0.0, 25.0), SIZE, RADIUS), 0.5);
        assert_eq!(frame_coverage((-1.0, 25.0), SIZE, RADIUS), 0.0);
        assert_eq!(frame_coverage((0.5, 0.5), SIZE, RADIUS), 0.0);
        assert_eq!(frame_coverage((0.0, 0.0), SIZE, 0.0), 0.5);
        let arc = 8.0 - 8.0 / 2.0f32.sqrt();
        let on_arc = frame_coverage((arc, arc), SIZE, RADIUS);
        assert!((on_arc - 0.5).abs() < 1e-3, "corner arc AA: {on_arc}");
        assert_eq!(frame_coverage((50.0, 25.0), SIZE, RADIUS), 1.0);
        assert!(rounded_rect_distance((0.1, 0.1), SIZE, RADIUS) > 0.0);
    }

    #[test]
    fn frame_shader_border_stays_inside_the_outer_edge() {
        assert_eq!(border_coverage(-0.5, 0.0), 0.0);
        assert_eq!(border_coverage(-0.5, 1.0), 1.0);
        assert_eq!(border_coverage(-1.5, 1.0), 0.0);
        assert_eq!(border_coverage(-0.5, 2.0), 1.0);
        assert_eq!(border_coverage(-1.5, 2.0), 1.0);
        assert_eq!(border_coverage(-2.5, 2.0), 0.0);
    }

    #[test]
    fn uniforms_carry_the_tokens_and_frame_parameters() {
        let clip = Rectangle::new(Point::from((10, 20)), Size::from((300, 200)));
        let uniforms = FrameUniforms::new(clip, 12.0, 1.5, [0x33, 0x66, 0x99, 0xff]);
        assert_eq!(uniforms.clip_size, (300.0, 200.0));
        assert_eq!(uniforms.radius, 12.0);
        assert_eq!(uniforms.border_width, 1.5);
        assert_eq!(
            uniforms.border_color,
            [
                0x33 as f32 / 255.0,
                0x66 as f32 / 255.0,
                0x99 as f32 / 255.0,
                1.0
            ]
        );
        let named = uniforms.uniforms();
        let names: Vec<&str> = named.iter().map(|uniform| uniform.name.as_ref()).collect();
        assert_eq!(
            names,
            ["clip_size", "radius", "border_width", "border_color"]
        );
        assert_eq!(named[2].value, UniformValue::_1f(1.5));
        assert_eq!(
            named[3].value,
            UniformValue::_4f(
                0x33 as f32 / 255.0,
                0x66 as f32 / 255.0,
                0x99 as f32 / 255.0,
                1.0
            )
        );
    }
}
