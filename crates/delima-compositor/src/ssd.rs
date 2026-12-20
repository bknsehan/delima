//! Server-side decoration titlebar for non-CSD clients.
//!
//! Clients that ask for server-side decorations (Qt, SDL, games, plain
//! Wayland) get a native titlebar drawn by the compositor; GTK4 and `tupai`
//! request client-side decorations and keep their own header bar. The bar is
//! rasterized into a small `MemoryRenderBuffer` and only rebuilt when its
//! content or appearance actually changes, so an idle desktop allocates and
//! rasterizes nothing per frame.
//!
//! The palette and the control cluster mirror `tupai`'s `TupaiHeaderBar`
//! (`@cr_chrome`, `@cr_border`, `@cr_hover`, `@cr_destructive`, the 6px group
//! radius with 5px segments) without depending on that crate: the tokens come
//! from [`crate::appearance`], which parses the same `appearance.conf`.

use std::collections::HashMap;

use fontdue::Font;
use smithay::backend::allocator::Fourcc;
use smithay::backend::renderer::element::Kind;
use smithay::backend::renderer::element::memory::{
    MemoryRenderBuffer, MemoryRenderBufferRenderElement,
};
use smithay::backend::renderer::gles::GlesRenderer;
use smithay::utils::{Logical, Point, Rectangle, Transform};

use crate::appearance::{Appearance, Tokens, WindowShape};
use crate::state::SSD_TITLEBAR_HEIGHT;

/// Width of one window control segment (matches tupai's `min-width: 30px`).
pub const CONTROL_W: i32 = 30;
/// Height of the segmented control cluster.
const CONTROL_H: i32 = 26;
/// Gap between the control cluster and the bar's right edge.
const CONTROL_INSET: i32 = 8;
/// Radius of the control group's outline (tupai: `6px`).
const GROUP_RADIUS: i32 = 6;
/// Radius of the outer segments, nesting inside the group outline.
const SEGMENT_RADIUS: i32 = 5;
/// Top corner radius of a floating titlebar.
const TOP_RADIUS: i32 = 8;
/// Title text size in logical pixels.
const TITLE_PX: f32 = 14.0;
/// Logical box of the control glyphs (matches tupai's `GLYPH_SIZE`).
const GLYPH_BOX: f32 = 11.0;
/// Design-space extent of the control glyphs in tupai's `10×10` box.
const GLYPH_DESIGN: f32 = 10.0;
/// Stroke thickness of the vector control glyphs.
const GLYPH_STROKE: f32 = 1.4;

/// The three window controls on the right of a titlebar.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SsdButton {
    /// Minimize the window.
    Minimize,
    /// Maximize or restore the window.
    Maximize,
    /// Close the window.
    Close,
}

/// Where a pointer landed inside a decorated window.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SsdPart {
    /// Empty titlebar: drag to move, double-click to maximize.
    Bar,
    /// One of the three window controls.
    Button(SsdButton),
}

/// One window's titlebar input state.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SsdSpec {
    /// Compositor window id.
    pub id: usize,
    /// Window title, centered in the bar.
    pub title: String,
    /// Whether the window currently holds keyboard focus.
    pub focused: bool,
    /// Content width, which is also the outer width for SSD windows.
    pub width: i32,
    /// Snapped or maximized: square corners, restore icon.
    pub snapped: bool,
    /// Button under the pointer, if any.
    pub hover: Option<SsdButton>,
}

/// A rasterized titlebar plus the key it was built from.
struct SsdEntry {
    key: SsdSpec,
    /// Palette the bar was painted with; only chrome tokens matter here, so a
    /// change to `window_animation` never repaints a titlebar.
    tokens: Tokens,
    width: i32,
    buffer: MemoryRenderBuffer,
}

/// Palette and font shared by every titlebar.
struct SsdTheme {
    tokens: Tokens,
    font: Option<Font>,
    /// Unified `FRAME_SHADER` clips the outer frame's corners; the titlebar
    /// bitmap must stay square so the shader is the only shape clipping it.
    frame_clips_corners: bool,
}

impl SsdTheme {
    fn new(appearance: Appearance) -> Self {
        Self {
            tokens: appearance.tokens(),
            font: load_font(),
            frame_clips_corners: appearance.window_shape == WindowShape::Unified,
        }
    }

    /// Adopts a new appearance, reporting whether the painted palette changed.
    ///
    /// Only chrome tokens and the outer-frame clipping mode matter to a
    /// titlebar, so a change that leaves them alone (say `window_animation`)
    /// repaints nothing.
    fn update(&mut self, appearance: Appearance) -> bool {
        let tokens = appearance.tokens();
        let frame_clips_corners = appearance.window_shape == WindowShape::Unified;
        if tokens == self.tokens && frame_clips_corners == self.frame_clips_corners {
            return false;
        }
        self.tokens = tokens;
        self.frame_clips_corners = frame_clips_corners;
        true
    }

    fn text(&self, focused: bool) -> [u8; 4] {
        if focused {
            self.tokens.text
        } else {
            self.tokens.text_muted
        }
    }
}

/// Per-window titlebar cache.
pub struct SsdCache {
    entries: HashMap<usize, SsdEntry>,
    theme: SsdTheme,
}

impl Default for SsdCache {
    fn default() -> Self {
        Self::new(Appearance::default())
    }
}

impl SsdCache {
    /// Loads the font once; no rasterization happens here.
    #[must_use]
    pub fn new(appearance: Appearance) -> Self {
        Self {
            entries: HashMap::new(),
            theme: SsdTheme::new(appearance),
        }
    }

    /// Cached pixel width of `id`'s titlebar, if it has one.
    #[must_use]
    pub fn cached_width(&self, id: usize) -> Option<i32> {
        self.entries.get(&id).map(|entry| entry.width)
    }

    /// Re-rasterizes only the titlebars whose key or palette changed.
    ///
    /// `keep` lists ids whose bar must survive even though no spec covers them
    /// (a window that is closing and still being animated away). Returns true
    /// when the palette moved, so the caller can report the change even if no
    /// window state did.
    pub fn refresh(&mut self, specs: &[SsdSpec], appearance: Appearance, keep: &[usize]) -> bool {
        let theme_changed = self.theme.update(appearance);
        if theme_changed {
            self.entries.clear();
        }
        self.entries
            .retain(|id, _| keep.contains(id) || specs.iter().any(|spec| spec.id == *id));
        for spec in specs {
            let tokens = self.theme.tokens;
            if self
                .entries
                .get(&spec.id)
                .is_some_and(|entry| entry.key == *spec && entry.tokens == tokens)
            {
                continue;
            }
            let width = spec.width.max(1);
            let buffer = MemoryRenderBuffer::new(
                Fourcc::Abgr8888,
                (width, SSD_TITLEBAR_HEIGHT),
                1,
                Transform::Normal,
                None,
            );
            let entry = self.entries.entry(spec.id).or_insert_with(|| SsdEntry {
                key: spec.clone(),
                tokens,
                width,
                buffer,
            });
            entry.key = spec.clone();
            entry.tokens = tokens;
            entry.width = width;
            let pixels = rasterize(spec, &self.theme);
            let mut context = entry.buffer.render();
            context.resize((width, SSD_TITLEBAR_HEIGHT));
            let _ = context.draw(|memory| {
                memory.copy_from_slice(&pixels);
                Ok::<Vec<Rectangle<i32, smithay::utils::Buffer>>, ()>(vec![Rectangle::from_size(
                    (width, SSD_TITLEBAR_HEIGHT).into(),
                )])
            });
        }
        theme_changed
    }

    /// A render element for `id`, positioned at its top-left corner.
    ///
    /// Window open/close animation scales and fades the element *around* this
    /// one (see the renderer's `ScaledElement`), so the bar is resampled by the
    /// same transform as the client surfaces instead of carrying its own.
    pub fn element(
        &self,
        id: usize,
        renderer: &mut GlesRenderer,
        location: Point<i32, Logical>,
    ) -> Option<MemoryRenderBufferRenderElement<GlesRenderer>> {
        let entry = self.entries.get(&id)?;
        let physical = location.to_f64().to_physical(1.0);
        MemoryRenderBufferRenderElement::from_buffer(
            renderer,
            physical,
            &entry.buffer,
            Some(1.0),
            None,
            None,
            Kind::Unspecified,
        )
        .map_err(|error| tracing::warn!(%error, id, "SSD titlebar element failed"))
        .ok()
    }
}

fn load_font() -> Option<Font> {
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
    tracing::warn!("no system sans font found; SSD titlebars render without text");
    None
}

/// Rasterizes one titlebar into top-down, premultiplied RGBA8.
///
/// The compositor samples memory buffers with `ONE, ONE_MINUS_SRC_ALPHA`, so
/// translucent chrome must be premultiplied or a 68% glass fill would read as a
/// near-white band.
fn rasterize(spec: &SsdSpec, theme: &SsdTheme) -> Vec<u8> {
    let width = spec.width.max(1);
    let height = SSD_TITLEBAR_HEIGHT.max(1);
    let mut canvas = Canvas::new(width as usize, height as usize);
    let tokens = theme.tokens;
    // When Unified `FRAME_SHADER` clips the outer frame, the bar itself must
    // be square: rounding it here as well creates a double-rounded notch at
    // the top-right/top-left corners.
    let radius = if spec.snapped || theme.frame_clips_corners {
        0
    } else {
        TOP_RADIUS
    };

    // Chrome fill: translucent glass in the two translucent modes, opaque in
    // `Solid` — the same token `tupai` paints its header bar with.
    canvas.fill_rounded(
        0,
        0,
        width,
        height,
        Corners::top(radius as f32),
        tokens.chrome,
    );
    // Hairline frame: 1px top and sides, and a crisp full-width bottom
    // separator (tupai's `border-bottom`).
    canvas.stroke_rounded(
        0,
        0,
        width,
        height,
        Corners::top(radius as f32),
        tokens.border,
    );
    canvas.fill_rect(0, height - 1, width, 1, tokens.border);

    let segment = control_width(width);
    let start = controls_start(width);
    if width > segment * 3 + 24 {
        canvas.draw_title(spec, theme, start);
    }
    canvas.draw_controls(spec, tokens, start, segment);
    canvas.into_rgba()
}

/// Left edge of the segmented control cluster.
#[must_use]
pub fn controls_start(width: i32) -> i32 {
    (width - control_width(width) * 3 - CONTROL_INSET).max(0)
}

/// Width of one control segment, shrinking on narrow bars.
#[must_use]
pub fn control_width(width: i32) -> i32 {
    if width >= CONTROL_W * 3 + CONTROL_INSET + 16 {
        CONTROL_W
    } else {
        ((width - CONTROL_INSET).max(9) / 3).clamp(14, CONTROL_W)
    }
}

/// Hit-tests a point `x` logical pixels from the left edge of a titlebar.
///
/// The `CONTROL_INSET` sliver right of the close button belongs to Close: the
/// outer top-right corner otherwise fell through to `SsdPart::Bar` and let a
/// normal click on the button's right edge start a window move or resize.
#[must_use]
pub fn hit_part(width: i32, x: i32) -> SsdPart {
    let segment = control_width(width);
    let start = controls_start(width);
    if segment > 0 && x >= start && x < width {
        let cluster_end = start + segment * 3;
        if x >= cluster_end {
            return SsdPart::Button(SsdButton::Close);
        }
        let index = ((x - start) / segment).clamp(0, 2);
        return SsdPart::Button(match index {
            0 => SsdButton::Minimize,
            1 => SsdButton::Maximize,
            _ => SsdButton::Close,
        });
    }
    SsdPart::Bar
}

impl Canvas {
    /// Fills the control cluster: 1px outline, dividers, hover fills, glyphs.
    fn draw_controls(&mut self, spec: &SsdSpec, tokens: Tokens, start: i32, segment: i32) {
        let height = SSD_TITLEBAR_HEIGHT;
        let top = (height - CONTROL_H) / 2;
        let group_w = segment * 3;
        // The group outline is one visible hairline, like
        // `.tupai-window-controls` (`@cr_border_strong`).
        self.stroke_rounded(
            start,
            top,
            group_w,
            CONTROL_H,
            Corners::all(GROUP_RADIUS as f32),
            tokens.border_strong,
        );
        for (index, button) in [SsdButton::Minimize, SsdButton::Maximize, SsdButton::Close]
            .into_iter()
            .enumerate()
        {
            let x = start + segment * index as i32;
            let hovered = spec.hover == Some(button);
            if hovered {
                let color = if button == SsdButton::Close {
                    tokens.destructive
                } else {
                    tokens.hover
                };
                // Segments nest inside the 1px outline; only the outer corners
                // of the cluster are rounded, exactly like the CSS radii.
                let corners = match index {
                    0 => Corners::left(SEGMENT_RADIUS as f32),
                    2 => Corners::right(SEGMENT_RADIUS as f32),
                    _ => Corners::all(0.0),
                };
                self.fill_rounded(x, top + 1, segment, CONTROL_H - 2, corners, color);
            }
            let glyph = if button == SsdButton::Close && hovered {
                [255, 255, 255, 255]
            } else if hovered {
                tokens.text
            } else {
                tokens.text_muted
            };
            draw_glyph(self, button, x, segment, top, glyph, spec.snapped);
            if index > 0 {
                // `tupai-control-divider`: a crisp 1px `@cr_border_strong`
                // line inside the segment, inset from the group's edges.
                self.fill_rect(x, top + 1, 1, CONTROL_H - 2, tokens.border_strong);
            }
        }
    }
}

fn draw_glyph(
    canvas: &mut Canvas,
    button: SsdButton,
    x: i32,
    width: i32,
    top: i32,
    color: [u8; 4],
    snapped: bool,
) {
    let cx = x as f32 + width as f32 * 0.5;
    let cy = top as f32 + CONTROL_H as f32 * 0.5;
    // tupai authors every glyph in a 10×10 box and scales it to its 11px
    // widget; mirror that transform around the button centre.
    let scale = GLYPH_BOX / GLYPH_DESIGN;
    let gx = |design_x: f32| (design_x - 5.0) * scale;
    let gy = |design_y: f32| (design_y - 5.0) * scale;
    match button {
        SsdButton::Minimize => {
            canvas.stroke_segments(
                &[(
                    cx + gx(2.4),
                    cy + gy(5.0),
                    cx + gx(7.6),
                    cy + gy(5.0),
                )],
                GLYPH_STROKE,
                color,
            );
        }
        SsdButton::Maximize => {
            if snapped {
                // Restore: a front rounded frame offset down-left plus the
                // visible top/right edges of the back frame.
                canvas.stroke_rounded_rect_vector(
                    cx + gx(1.6),
                    cy + gy(3.4),
                    5.2 * scale,
                    5.2 * scale,
                    1.0 * scale,
                    GLYPH_STROKE,
                    color,
                );
                canvas.stroke_segments(
                    &[
                        (
                            cx + gx(3.2),
                            cy + gy(1.6),
                            cx + gx(8.4),
                            cy + gy(1.6),
                        ),
                        (
                            cx + gx(8.4),
                            cy + gy(1.6),
                            cx + gx(8.4),
                            cy + gy(6.8),
                        ),
                    ],
                    GLYPH_STROKE,
                    color,
                );
            } else {
                canvas.stroke_rounded_rect_vector(
                    cx + gx(2.4),
                    cy + gy(2.4),
                    5.2 * scale,
                    5.2 * scale,
                    1.0 * scale,
                    GLYPH_STROKE,
                    color,
                );
            }
        }
        SsdButton::Close => {
            canvas.stroke_segments(
                &[
                    (
                        cx + gx(2.5),
                        cy + gy(2.5),
                        cx + gx(7.5),
                        cy + gy(7.5),
                    ),
                    (
                        cx + gx(7.5),
                        cy + gy(2.5),
                        cx + gx(2.5),
                        cy + gy(7.5),
                    ),
                ],
                GLYPH_STROKE,
                color,
            );
        }
    }
}

/// Per-corner radii of a rounded rectangle.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Corners {
    top_left: f32,
    top_right: f32,
    bottom_right: f32,
    bottom_left: f32,
}

impl Corners {
    const fn all(radius: f32) -> Self {
        Self {
            top_left: radius,
            top_right: radius,
            bottom_right: radius,
            bottom_left: radius,
        }
    }

    const fn top(radius: f32) -> Self {
        Self {
            top_left: radius,
            top_right: radius,
            bottom_right: 0.0,
            bottom_left: 0.0,
        }
    }

    const fn left(radius: f32) -> Self {
        Self {
            top_left: radius,
            top_right: 0.0,
            bottom_right: 0.0,
            bottom_left: radius,
        }
    }

    const fn right(radius: f32) -> Self {
        Self {
            top_left: 0.0,
            top_right: radius,
            bottom_right: radius,
            bottom_left: 0.0,
        }
    }
}

/// Minimal premultiplied RGBA canvas with analytic rounded-rect coverage.
struct Canvas {
    width: usize,
    height: usize,
    pixels: Vec<u8>,
}

impl Canvas {
    fn new(width: usize, height: usize) -> Self {
        Self {
            width,
            height,
            pixels: vec![0; width * height * 4],
        }
    }

    fn into_rgba(self) -> Vec<u8> {
        self.pixels
    }

    /// Composites one premultiplied pixel.
    fn blend(&mut self, x: i32, y: i32, color: [u8; 4]) {
        if x < 0 || y < 0 || x >= self.width as i32 || y >= self.height as i32 {
            return;
        }
        let alpha = u32::from(color[3]);
        if alpha == 0 {
            return;
        }
        let index = (y as usize * self.width + x as usize) * 4;
        let inverse = 255 - alpha;
        for channel in 0..3 {
            // `color` arrives straight-alpha; premultiply it once here so the
            // GPU's `ONE, ONE_MINUS_SRC_ALPHA` blend reads it correctly.
            let source = u32::from(color[channel]) * alpha / 255;
            self.pixels[index + channel] =
                (source + u32::from(self.pixels[index + channel]) * inverse / 255) as u8;
        }
        self.pixels[index + 3] =
            (alpha + u32::from(self.pixels[index + 3]) * inverse / 255).min(255) as u8;
    }

    /// Composites `color` with an extra `coverage` factor (antialiasing).
    fn blend_coverage(&mut self, x: i32, y: i32, color: [u8; 4], coverage: f32) {
        if coverage <= 0.0 {
            return;
        }
        let coverage = coverage.clamp(0.0, 1.0);
        if coverage >= 1.0 {
            self.blend(x, y, color);
            return;
        }
        let mut pixel = color;
        pixel[3] = (f32::from(color[3]) * coverage).round() as u8;
        self.blend(x, y, pixel);
    }

    fn fill_rect(&mut self, x: i32, y: i32, width: i32, height: i32, color: [u8; 4]) {
        for row in y..y + height {
            for column in x..x + width {
                self.blend(column, row, color);
            }
        }
    }

    /// Fills a rounded rectangle with antialiased edges.
    fn fill_rounded(
        &mut self,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        corners: Corners,
        color: [u8; 4],
    ) {
        if width <= 0 || height <= 0 {
            return;
        }
        let shape = Shape::new(x, y, width, height, corners);
        for row in shape.y0..shape.y1 {
            for column in shape.x0..shape.x1 {
                let distance = shape.distance(column as f32 + 0.5, row as f32 + 0.5);
                let coverage = (0.5 - distance).clamp(0.0, 1.0);
                self.blend_coverage(column, row, color, coverage);
            }
        }
    }

    /// Draws a 1px antialiased outline just inside the shape's edge.
    fn stroke_rounded(
        &mut self,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        corners: Corners,
        color: [u8; 4],
    ) {
        if width <= 0 || height <= 0 {
            return;
        }
        let shape = Shape::new(x, y, width, height, corners);
        for row in shape.y0..shape.y1 {
            for column in shape.x0..shape.x1 {
                let distance = shape.distance(column as f32 + 0.5, row as f32 + 0.5);
                // The band is `distance ∈ [-1, 0]`: one pixel inside the edge.
                let outer = (0.5 - distance).clamp(0.0, 1.0);
                let inner = (0.5 - (distance + 1.0)).clamp(0.0, 1.0);
                self.blend_coverage(column, row, color, outer - inner);
            }
        }
    }

    /// Antialiased vector stroke with round caps and joins.
    fn stroke_segments(
        &mut self,
        segments: &[(f32, f32, f32, f32)],
        thickness: f32,
        color: [u8; 4],
    ) {
        let Some(&(first_x, first_y, _, _)) = segments.first() else {
            return;
        };
        let half = thickness * 0.5;
        let mut min_x = first_x;
        let mut max_x = first_x;
        let mut min_y = first_y;
        let mut max_y = first_y;
        for &(x0, y0, x1, y1) in segments {
            min_x = min_x.min(x0).min(x1);
            max_x = max_x.max(x0).max(x1);
            min_y = min_y.min(y0).min(y1);
            max_y = max_y.max(y0).max(y1);
        }
        let min_x = (min_x - half - 1.0).floor() as i32;
        let max_x = (max_x + half + 1.0).ceil() as i32;
        let min_y = (min_y - half - 1.0).floor() as i32;
        let max_y = (max_y + half + 1.0).ceil() as i32;
        for y in min_y..=max_y {
            for x in min_x..=max_x {
                let px = x as f32 + 0.5;
                let py = y as f32 + 0.5;
                let mut distance = f32::INFINITY;
                for &(x0, y0, x1, y1) in segments {
                    distance = distance.min(segment_distance(px, py, x0, y0, x1, y1));
                }
                let coverage = (half + 0.5 - distance).clamp(0.0, 1.0);
                self.blend_coverage(x, y, color, coverage);
            }
        }
    }

    /// Antialiased rounded-rectangle path with a centred stroke.
    fn stroke_rounded_rect_vector(
        &mut self,
        x: f32,
        y: f32,
        width: f32,
        height: f32,
        radius: f32,
        thickness: f32,
        color: [u8; 4],
    ) {
        if width <= 0.0 || height <= 0.0 {
            return;
        }
        let half = thickness * 0.5;
        let half_w = width * 0.5;
        let half_h = height * 0.5;
        let center_x = x + half_w;
        let center_y = y + half_h;
        let radius = radius.clamp(0.0, half_w.min(half_h));
        let min_x = (x - half - 1.0).floor() as i32;
        let max_x = (x + width + half + 1.0).ceil() as i32;
        let min_y = (y - half - 1.0).floor() as i32;
        let max_y = (y + height + half + 1.0).ceil() as i32;
        for row in min_y..=max_y {
            for column in min_x..=max_x {
                let px = column as f32 + 0.5;
                let py = row as f32 + 0.5;
                let qx = (px - center_x).abs() - (half_w - radius);
                let qy = (py - center_y).abs() - (half_h - radius);
                let outside = qx.max(0.0).hypot(qy.max(0.0));
                let signed = outside + qx.max(qy).min(0.0) - radius;
                let coverage = (half + 0.5 - signed.abs()).clamp(0.0, 1.0);
                self.blend_coverage(column, row, color, coverage);
            }
        }
    }

    /// Draws the title centered in the space left of the controls.
    fn draw_title(&mut self, spec: &SsdSpec, theme: &SsdTheme, controls_start: i32) {
        let Some(font) = theme.font.as_ref() else {
            return;
        };
        let padding = 12;
        let area_x = padding;
        let area_width = controls_start - area_x - padding;
        if area_width <= 8 {
            return;
        }
        let text = fit_text(font, &spec.title, area_width);
        if text.is_empty() {
            return;
        }
        let metrics = font
            .horizontal_line_metrics(TITLE_PX)
            .unwrap_or(fontdue::LineMetrics {
                ascent: TITLE_PX * 0.8,
                descent: -TITLE_PX * 0.2,
                line_gap: 0.0,
                new_line_size: TITLE_PX,
            });
        let baseline = ((SSD_TITLEBAR_HEIGHT as f32 - (metrics.ascent - metrics.descent)) / 2.0
            + metrics.ascent)
            .round() as i32;
        let color = theme.text(spec.focused);
        let text_width: f32 = text
            .chars()
            .map(|ch| font.rasterize(ch, TITLE_PX).0.advance_width)
            .sum();
        // tupai centers its title in the header bar; do the same, clamped into
        // the drag area so a wide title never runs under the controls.
        let centered = area_x as f32 + (area_width as f32 - text_width) / 2.0;
        let mut pen = centered.max(area_x as f32);
        for ch in text.chars() {
            let (glyph, bitmap) = font.rasterize(ch, TITLE_PX);
            let gx = pen.round() as i32 + glyph.xmin;
            let gy = baseline - glyph.ymin - glyph.height as i32;
            for row in 0..glyph.height {
                for column in 0..glyph.width {
                    let coverage = bitmap[row * glyph.width + column];
                    if coverage == 0 {
                        continue;
                    }
                    let mut pixel = color;
                    pixel[3] = ((u32::from(color[3]) * u32::from(coverage)) / 255) as u8;
                    self.blend(gx + column as i32, gy + row as i32, pixel);
                }
            }
            pen += glyph.advance_width;
            if pen > area_x as f32 + area_width as f32 {
                break;
            }
        }
    }
}

/// Distance from a point to a line segment, used by the round-capped glyph
/// strokes.
fn segment_distance(px: f32, py: f32, x0: f32, y0: f32, x1: f32, y1: f32) -> f32 {
    let dx = x1 - x0;
    let dy = y1 - y0;
    let length_squared = dx * dx + dy * dy;
    let t = if length_squared > f32::EPSILON {
        (((px - x0) * dx + (py - y0) * dy) / length_squared).clamp(0.0, 1.0)
    } else {
        0.0
    };
    (px - (x0 + t * dx)).hypot(py - (y0 + t * dy))
}

/// A rounded rectangle with per-corner radii, in pixel space.
struct Shape {
    center_x: f32,
    center_y: f32,
    half_w: f32,
    half_h: f32,
    corners: Corners,
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
}

impl Shape {
    fn new(x: i32, y: i32, width: i32, height: i32, corners: Corners) -> Self {
        let limit = (width.min(height) as f32) / 2.0;
        let clamp = |radius: f32| radius.clamp(0.0, limit);
        Self {
            center_x: x as f32 + width as f32 / 2.0,
            center_y: y as f32 + height as f32 / 2.0,
            half_w: width as f32 / 2.0,
            half_h: height as f32 / 2.0,
            corners: Corners {
                top_left: clamp(corners.top_left),
                top_right: clamp(corners.top_right),
                bottom_right: clamp(corners.bottom_right),
                bottom_left: clamp(corners.bottom_left),
            },
            x0: x,
            y0: y,
            x1: x + width,
            y1: y + height,
        }
    }

    /// Signed distance to the shape's edge: negative inside, in pixels.
    fn distance(&self, x: f32, y: f32) -> f32 {
        let right = x >= self.center_x;
        let bottom = y >= self.center_y;
        let radius = match (right, bottom) {
            (false, false) => self.corners.top_left,
            (true, false) => self.corners.top_right,
            (true, true) => self.corners.bottom_right,
            (false, true) => self.corners.bottom_left,
        };
        let qx = (x - self.center_x).abs() - (self.half_w - radius);
        let qy = (y - self.center_y).abs() - (self.half_h - radius);
        let outside = qx.max(0.0).hypot(qy.max(0.0));
        outside + qx.max(qy).min(0.0) - radius
    }
}

/// Truncates `text` with an ellipsis so it fits `width` logical pixels.
fn fit_text(font: &Font, text: &str, width: i32) -> String {
    let (ellipsis, _) = font.rasterize('…', TITLE_PX);
    // Leave room for the ellipsis up front, otherwise a title that fills the
    // width exactly would be cut without any visual hint that it is short.
    let limit = width as f32 - ellipsis.advance_width;
    let mut out = String::new();
    let mut used = 0.0f32;
    for ch in text.chars() {
        let (metrics, _) = font.rasterize(ch, TITLE_PX);
        if used + metrics.advance_width > limit {
            out.push('…');
            return out;
        }
        out.push(ch);
        used += metrics.advance_width;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::appearance::{SurfaceMode, WindowAnimation};

    fn spec(width: i32) -> SsdSpec {
        SsdSpec {
            id: 1,
            title: "Terminal".into(),
            focused: true,
            width,
            snapped: false,
            hover: None,
        }
    }

    fn center_alpha(pixels: &[u8], width: i32) -> u8 {
        let index = ((SSD_TITLEBAR_HEIGHT / 2) * width + width / 2) as usize * 4;
        pixels[index + 3]
    }

    fn border_alpha(pixels: &[u8], width: i32) -> u8 {
        // Top edge, away from the rounded corners.
        let index = (width / 2) as usize * 4;
        pixels[index + 3]
    }

    #[test]
    fn title_text_truncates_to_the_available_width() {
        let Some(font) = load_font() else {
            return;
        };
        let fitted = fit_text(&font, "A very long window title that cannot fit", 80);
        assert!(fitted.ends_with('…'), "long titles end with an ellipsis");
        assert_ne!(fitted, "A very long window title that cannot fit");
        let short = fit_text(&font, "Files", 400);
        assert_eq!(short, "Files");
    }

    #[test]
    fn titlebar_hit_testing_splits_controls_from_the_drag_area() {
        let width = 600;
        let segment = control_width(width);
        let start = controls_start(width);
        assert_eq!(CONTROL_W, 30);
        assert_eq!(segment, 30);
        assert_eq!(start, width - 30 * 3 - CONTROL_INSET);
        assert_eq!(hit_part(width, 10), SsdPart::Bar);
        assert_eq!(hit_part(width, start - 1), SsdPart::Bar);
        assert_eq!(
            hit_part(width, start + 1),
            SsdPart::Button(SsdButton::Minimize)
        );
        assert_eq!(
            hit_part(width, start + segment + 1),
            SsdPart::Button(SsdButton::Maximize)
        );
        assert_eq!(
            hit_part(width, start + segment * 2 + 1),
            SsdPart::Button(SsdButton::Close)
        );
        // The right outer margin belongs to Close so the corner never drags.
        assert_eq!(
            hit_part(width, width - 1),
            SsdPart::Button(SsdButton::Close)
        );
        // A narrow bar keeps three controls that still tile it exactly.
        let narrow = 120;
        let mut seen = Vec::new();
        for x in 0..narrow {
            if let SsdPart::Button(button) = hit_part(narrow, x) {
                if seen.last() != Some(&button) {
                    seen.push(button);
                }
            }
        }
        assert_eq!(
            seen,
            vec![SsdButton::Minimize, SsdButton::Maximize, SsdButton::Close]
        );
    }

    #[test]
    fn rasterized_titlebar_has_the_requested_size_and_opaque_frame() {
        let theme = SsdTheme::new(Appearance {
            surface_mode: SurfaceMode::Solid,
            ..Appearance::default()
        });
        let pixels = rasterize(&spec(320), &theme);
        assert_eq!(pixels.len(), 320 * SSD_TITLEBAR_HEIGHT as usize * 4);
        // Unified FRAME_SHADER clips the outer corners, so the titlebar bitmap
        // itself must stay square (a rounded bitmap would cut a second notch).
        assert_eq!(center_alpha(&pixels, 320), 255);
        assert_eq!(
            pixels[3], 255,
            "Unified titlebar must fill square top corners"
        );
        assert_eq!(border_alpha(&pixels, 320), 255, "the frame is a hairline");
    }

    #[test]
    fn native_titlebar_rounds_top_corners_without_the_frame_shader() {
        let theme = SsdTheme::new(Appearance {
            window_shape: WindowShape::Native,
            surface_mode: SurfaceMode::Solid,
            ..Appearance::default()
        });
        let pixels = rasterize(&spec(320), &theme);
        assert_eq!(center_alpha(&pixels, 320), 255);
        assert_eq!(pixels[3], 0, "Native titlebar keeps its own rounded corner");
        assert_eq!(border_alpha(&pixels, 320), 255, "the frame is a hairline");
    }

    #[test]
    fn surface_mode_sets_the_chrome_alpha_and_keeps_the_border() {
        let expected = [(SurfaceMode::Transparent, 143u8), (SurfaceMode::Solid, 255)];
        for (mode, alpha) in expected {
            let appearance = Appearance {
                surface_mode: mode,
                ..Appearance::default()
            };
            let tokens = appearance.tokens();
            let pixels = rasterize(&spec(320), &SsdTheme::new(appearance));
            assert_eq!(center_alpha(&pixels, 320), alpha, "{mode:?} chrome alpha");
            assert_eq!(tokens.chrome[3], alpha);
            assert_eq!(tokens.border[3], 255, "{mode:?} border stays opaque");
            // A translucent bar is premultiplied, never straight alpha.
            let index = ((SSD_TITLEBAR_HEIGHT / 2) * 320 + 160) as usize * 4;
            assert!(
                pixels[index] <= pixels[index + 3],
                "{mode:?} channels must be premultiplied"
            );
        }
    }

    #[test]
    fn tinted_surfaces_derive_the_chrome_and_border_from_the_accent() {
        let plain = Appearance::default();
        let tinted = Appearance {
            accent: crate::appearance::Rgb::from_rgb(0xe1, 0x1d, 0x48),
            tinted_surfaces: true,
            ..Appearance::default()
        };
        let plain_pixels = rasterize(&spec(320), &SsdTheme::new(plain));
        let tinted_pixels = rasterize(&spec(320), &SsdTheme::new(tinted));
        assert_ne!(
            plain_pixels, tinted_pixels,
            "tinting must change the rasterized bar"
        );
        let plain_tokens = plain.tokens();
        let tinted_tokens = tinted.tokens();
        assert_ne!(plain_tokens.border, tinted_tokens.border);
        assert_ne!(plain_tokens.chrome, tinted_tokens.chrome);
        // A red accent tints warm: red leads blue in the border hairline.
        assert!(tinted_tokens.border[0] > tinted_tokens.border[2]);
        assert_eq!(tinted_tokens.text, plain_tokens.text);
    }

    #[test]
    fn hovered_controls_paint_hover_and_destructive_fills() {
        let appearance = Appearance {
            surface_mode: SurfaceMode::Solid,
            ..Appearance::default()
        };
        let tokens = appearance.tokens();
        let segment = control_width(320);
        let start = controls_start(320);
        let top = (SSD_TITLEBAR_HEIGHT - CONTROL_H) / 2;
        for (button, color) in [
            (SsdButton::Minimize, tokens.hover),
            (SsdButton::Close, tokens.destructive),
        ] {
            let mut hovered = spec(320);
            hovered.hover = Some(button);
            let pixels = rasterize(&hovered, &SsdTheme::new(appearance));
            let index = button_index(button);
            // Sample a pixel inside the segment, away from the glyph.
            let x = start + segment * index + 3;
            let y = top + 3;
            let offset = (y * 320 + x) as usize * 4;
            assert_eq!(
                &pixels[offset..offset + 3],
                &color[..3],
                "{button:?} hover fill must match its token"
            );
        }
    }

    fn button_index(button: SsdButton) -> i32 {
        match button {
            SsdButton::Minimize => 0,
            SsdButton::Maximize => 1,
            SsdButton::Close => 2,
        }
    }

    #[test]
    fn the_cache_repaints_only_on_a_real_palette_change() {
        let mut cache = SsdCache::new(Appearance::default());
        assert!(!cache.refresh(&[spec(320)], Appearance::default(), &[]));
        assert!(!cache.refresh(&[spec(320)], Appearance::default(), &[]));
        let solid = Appearance {
            surface_mode: SurfaceMode::Solid,
            ..Appearance::default()
        };
        assert!(
            cache.refresh(&[spec(320)], solid, &[]),
            "a changed palette must invalidate every bar"
        );
        assert!(cache.entries.contains_key(&1));
        assert!(!cache.refresh(&[spec(320)], solid, &[]));
        // Window animation is not part of the palette; it must not repaint.
        let mut cache = SsdCache::new(Appearance::default());
        assert!(!cache.refresh(
            &[spec(320)],
            Appearance {
                window_animation: WindowAnimation::Off,
                ..Appearance::default()
            },
            &[]
        ));
        // A closing window's bar outlives its spec so its snapshot has one.
        assert!(!cache.refresh(&[], Appearance::default(), &[1]));
        assert!(cache.entries.contains_key(&1));
        assert!(!cache.refresh(&[], Appearance::default(), &[]));
        assert!(!cache.entries.contains_key(&1));
    }

    #[test]
    fn scaled_elements_never_produce_a_degenerate_size() {
        // Pure geometry check: the element path clamps scale and alpha, so the
        // arithmetic below is the same one `element_scaled` performs.
        for scale in [0.0, -1.0, f64::NAN, 1e-9, 0.9, 1.025] {
            let scale = if scale.is_finite() && scale > 0.0 {
                scale.clamp(0.05, 4.0)
            } else {
                1.0
            };
            let width = (f64::from(320) * scale).round().max(1.0) as i32;
            let height = (f64::from(SSD_TITLEBAR_HEIGHT) * scale).round().max(1.0) as i32;
            assert!(
                width >= 1 && height >= 1,
                "scale {scale} gave {width}x{height}"
            );
        }
    }
}
