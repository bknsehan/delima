//! Compositor-level FPS / performance HUD.
//!
//! The overlay is a small Tupai-styled pill rasterized into a
//! [`MemoryRenderBuffer`] with `fontdue` (or a built-in 5x7 bitmap fallback
//! when no system font exists), and emitted by the scene as a non-interactive
//! render element above every other element. It never creates a Wayland
//! surface, so it cannot take input or focus.
//!
//! Configuration lives in `~/.config/delima/overlay.conf`:
//!
//! ```text
//! mode = off | compact | detailed
//! corner = top-left | top-right | bottom-left | bottom-right
//! ```
//!
//! Missing or unreadable files cleanly select `off` + `top-left`. The file is
//! stat'ed at most once per [`POLL_INTERVAL`] and only re-read when its mtime
//! or length changed, mirroring [`crate::appearance`]. When the mode is `off`
//! the overlay keeps no buffer and the scene emits no element at all.

use std::collections::VecDeque;
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use fontdue::Font;
use smithay::backend::allocator::Fourcc;
use smithay::backend::renderer::element::Kind;
use smithay::backend::renderer::element::memory::{
    MemoryRenderBuffer, MemoryRenderBufferRenderElement,
};
use smithay::backend::renderer::gles::GlesRenderer;
use smithay::utils::{Buffer, Logical, Point, Rectangle, Size, Transform};

use crate::appearance::Appearance;

/// How often `overlay.conf` may be stat'ed.
pub const POLL_INTERVAL: Duration = Duration::from_millis(120);
/// Minimum delay between HUD rasterizations while enabled.
pub const RASTER_INTERVAL: Duration = Duration::from_millis(250);
/// Rolling window used for FPS / frametime statistics.
pub const SAMPLE_WINDOW: Duration = Duration::from_secs(1);
/// Logical inset from the output edges to the overhead HUD pill.
pub const SCREEN_INSET: i32 = 12;

/// Hard bound on retained frame instants; a 1s window at even 1000Hz fits.
const MAX_FRAMES: usize = 4096;
/// Pill height in logical pixels.
const PILL_HEIGHT: i32 = 28;
/// Horizontal pill padding.
const PAD_X: i32 = 10;
/// Radius of the status accent dot.
const DOT_RADIUS: f32 = 3.0;
/// Gap between the status dot and the label.
const DOT_GAP: i32 = 7;
/// Label text size in logical pixels.
const TEXT_PX: f32 = 13.0;
/// Bitmap fallback glyph scale (each 5x7 glyph pixel becomes 2x2 pixels).
const BITMAP_SCALE: i32 = 2;
/// Advance of one 5x7 glyph including the inter-glyph gap.
const BITMAP_ADVANCE: i32 = 6;

/// Visibility mode parsed from `overlay.conf`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum OverlayMode {
    /// No overlay buffer, no scene element, no work.
    #[default]
    Off,
    /// `144 FPS` plus a status accent dot.
    Compact,
    /// `144 FPS · 6.9ms · 1% 118 · VRR`.
    Detailed,
}

impl OverlayMode {
    /// Parses the `overlay.conf` spelling.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "off" => Some(Self::Off),
            "compact" => Some(Self::Compact),
            "detailed" => Some(Self::Detailed),
            _ => None,
        }
    }

    /// Whether the overlay emits anything at all.
    #[must_use]
    pub const fn is_enabled(self) -> bool {
        !matches!(self, Self::Off)
    }
}

/// Screen corner the HUD is anchored to.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum OverlayCorner {
    /// Top-left output corner.
    #[default]
    TopLeft,
    /// Top-right output corner.
    TopRight,
    /// Bottom-left output corner, above a visible desktop panel.
    BottomLeft,
    /// Bottom-right output corner, above a visible desktop panel.
    BottomRight,
}

impl OverlayCorner {
    /// Parses the `overlay.conf` spelling (`top-left`, etc.).
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "top-left" => Some(Self::TopLeft),
            "top-right" => Some(Self::TopRight),
            "bottom-left" => Some(Self::BottomLeft),
            "bottom-right" => Some(Self::BottomRight),
            _ => None,
        }
    }

    /// Whether the corner is anchored to the bottom edge.
    #[must_use]
    pub const fn is_bottom(self) -> bool {
        matches!(self, Self::BottomLeft | Self::BottomRight)
    }

    /// Whether the corner is anchored to the right edge.
    #[must_use]
    pub const fn is_right(self) -> bool {
        matches!(self, Self::TopRight | Self::BottomRight)
    }
}

/// Effective `overlay.conf` configuration.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct OverlayConfig {
    /// Visibility / detail level.
    pub mode: OverlayMode,
    /// Output corner.
    pub corner: OverlayCorner,
}

impl OverlayConfig {
    /// Parses the `key = value` file, ignoring comments, blank lines, unknown
    /// keys and unknown values.
    #[must_use]
    pub fn parse(text: &str) -> Self {
        let mut config = Self::default();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            match key.trim().to_ascii_lowercase().as_str() {
                "mode" => {
                    if let Some(mode) = OverlayMode::parse(value) {
                        config.mode = mode;
                    }
                }
                "corner" => {
                    if let Some(corner) = OverlayCorner::parse(value) {
                        config.corner = corner;
                    }
                }
                _ => {}
            }
        }
        config
    }

    /// Serializes back to the file's `key = value` form, for round-trip tests.
    #[cfg(test)]
    #[must_use]
    pub fn to_conf(self) -> String {
        let mode = match self.mode {
            OverlayMode::Off => "off",
            OverlayMode::Compact => "compact",
            OverlayMode::Detailed => "detailed",
        };
        let corner = match self.corner {
            OverlayCorner::TopLeft => "top-left",
            OverlayCorner::TopRight => "top-right",
            OverlayCorner::BottomLeft => "bottom-left",
            OverlayCorner::BottomRight => "bottom-right",
        };
        format!("mode = {mode}\ncorner = {corner}\n")
    }
}

impl fmt::Display for OverlayConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mode = match self.mode {
            OverlayMode::Off => "off",
            OverlayMode::Compact => "compact",
            OverlayMode::Detailed => "detailed",
        };
        let corner = match self.corner {
            OverlayCorner::TopLeft => "top-left",
            OverlayCorner::TopRight => "top-right",
            OverlayCorner::BottomLeft => "bottom-left",
            OverlayCorner::BottomRight => "bottom-right",
        };
        write!(f, "mode = {mode}\ncorner = {corner}")
    }
}

/// Path of `overlay.conf`, mirroring `appearance_path`.
#[must_use]
pub fn overlay_path() -> PathBuf {
    if let Some(path) = std::env::var_os("DELIMA_OVERLAY_FILE") {
        return PathBuf::from(path);
    }
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .unwrap_or_default();
    base.join("delima").join("overlay.conf")
}

/// File metadata used to notice a rewrite without reading the file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Stamp {
    modified: Option<SystemTime>,
    len: u64,
}

fn stamp_of(path: &Path) -> Option<Stamp> {
    std::fs::metadata(path).ok().map(|metadata| Stamp {
        modified: metadata.modified().ok(),
        len: metadata.len(),
    })
}

fn read_config(path: &Path) -> OverlayConfig {
    std::fs::read_to_string(path)
        .map(|text| OverlayConfig::parse(&text))
        .unwrap_or_default()
}

/// Caches `overlay.conf` and re-reads it when its metadata changes.
///
/// [`Self::poll`] is rate limited so an idle frame costs one `stat` every
/// [`POLL_INTERVAL`] and a missing or unreadable file cleanly means
/// `off` + `top-left`.
pub struct OverlayWatcher {
    path: PathBuf,
    current: OverlayConfig,
    stamp: Option<Stamp>,
    checked: Instant,
}

impl OverlayWatcher {
    /// Watches the standard overlay path.
    #[must_use]
    pub fn new() -> Self {
        Self::at(overlay_path())
    }

    /// Watches `path`, reading it once up front.
    #[must_use]
    pub fn at(path: PathBuf) -> Self {
        let current = read_config(&path);
        Self {
            stamp: stamp_of(&path),
            current,
            path,
            checked: Instant::now(),
        }
    }

    /// The configuration currently in force.
    #[must_use]
    pub fn current(&self) -> &OverlayConfig {
        &self.current
    }

    /// Re-reads the file if the rate limit elapsed and its metadata changed.
    ///
    /// Returns true only when the effective configuration changed.
    pub fn poll(&mut self) -> bool {
        if self.checked.elapsed() < POLL_INTERVAL {
            return false;
        }
        self.checked = Instant::now();
        self.reload()
    }

    /// Forces a configuration without touching the file, for tests.
    #[cfg(test)]
    pub fn force(&mut self, config: OverlayConfig) {
        self.current = config;
    }

    /// Metadata check plus re-read, bypassing the rate limit.
    fn reload(&mut self) -> bool {
        let stamp = stamp_of(&self.path);
        if stamp == self.stamp {
            return false;
        }
        self.stamp = stamp;
        let next = read_config(&self.path);
        if next == self.current {
            return false;
        }
        self.current = next;
        true
    }
}

impl Default for OverlayWatcher {
    fn default() -> Self {
        Self::new()
    }
}

/// How the last presented frame reached the display.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PresentationMode {
    /// Raw async tearing page flip.
    Async,
    /// Variable refresh rate output.
    Vrr,
    /// Direct fullscreen primary-plane scanout.
    DirectScanout,
    /// Composited swapchain frame.
    #[default]
    Composited,
}

impl PresentationMode {
    /// Short tag shown in the detailed HUD.
    #[must_use]
    pub const fn tag(self) -> &'static str {
        match self {
            Self::Async => "ASYNC",
            Self::Vrr => "VRR",
            Self::DirectScanout => "DS",
            Self::Composited => "COMP",
        }
    }
}

/// Statistics derived from the rolling presented-frame window.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FpsStats {
    /// Presented frames per second.
    pub fps: f64,
    /// Mean interval between consecutive presented frames, in milliseconds.
    pub avg_frametime_ms: f64,
    /// One-percent-low FPS from the worst frame intervals in the window.
    pub low_1pct_fps: f64,
    /// Presentation path of the most recent frame.
    pub mode: PresentationMode,
}

/// Bounded rolling one-second tracker of presented frame instants.
pub struct FpsTracker {
    frames: VecDeque<Instant>,
    mode: PresentationMode,
}

impl FpsTracker {
    /// Creates an empty tracker in the `COMP` presentation mode.
    #[must_use]
    pub fn new() -> Self {
        Self {
            frames: VecDeque::new(),
            mode: PresentationMode::default(),
        }
    }

    /// Records one presented frame at `now`.
    pub fn record_frame(&mut self, now: Instant) {
        while self
            .frames
            .front()
            .is_some_and(|oldest| now.saturating_duration_since(*oldest) > SAMPLE_WINDOW)
        {
            self.frames.pop_front();
        }
        if self.frames.len() >= MAX_FRAMES {
            self.frames.pop_front();
        }
        self.frames.push_back(now);
    }

    /// Sets the presentation tag attached to subsequent samples.
    pub fn set_presentation_mode(&mut self, mode: PresentationMode) {
        self.mode = mode;
    }

    /// Presentation tag currently in force.
    #[must_use]
    pub fn presentation_mode(&self) -> PresentationMode {
        self.mode
    }

    /// Computes the rolling statistics at `now`.
    ///
    /// Frames older than [`SAMPLE_WINDOW`] are excluded without mutating the
    /// ring, so an idle overlay decays to zero instead of freezing at its last
    /// frame rate.
    #[must_use]
    pub fn stats(&self, now: Instant) -> FpsStats {
        let mut intervals: Vec<f64> = Vec::new();
        let mut previous: Option<Instant> = None;
        for &frame in &self.frames {
            if now.saturating_duration_since(frame) > SAMPLE_WINDOW {
                continue;
            }
            if let Some(previous) = previous {
                let millis = frame.saturating_duration_since(previous).as_secs_f64() * 1000.0;
                if millis > 0.0 {
                    intervals.push(millis);
                }
            }
            previous = Some(frame);
        }
        if intervals.is_empty() {
            return FpsStats {
                fps: 0.0,
                avg_frametime_ms: 0.0,
                low_1pct_fps: 0.0,
                mode: self.mode,
            };
        }
        let total_ms: f64 = intervals.iter().sum();
        let avg_ms = total_ms / intervals.len() as f64;
        let fps = 1000.0 / avg_ms;
        intervals.sort_by(|a, b| b.total_cmp(a));
        let worst_count = ((intervals.len() as f64) * 0.01)
            .ceil()
            .clamp(1.0, intervals.len() as f64) as usize;
        let worst_avg = intervals[..worst_count].iter().sum::<f64>() / worst_count as f64;
        let low_1pct_fps = 1000.0 / worst_avg;
        FpsStats {
            fps,
            avg_frametime_ms: avg_ms,
            low_1pct_fps,
            mode: self.presentation_mode(),
        }
    }
}

impl Default for FpsTracker {
    fn default() -> Self {
        Self::new()
    }
}

/// Placement of the overhead HUD for one output.
///
/// `panel_top` is the top edge of a visible bottom desktop panel; when it is
/// `Some` and the corner is on the bottom, the HUD sits above it instead of
/// overlapping the panel. Coordinates are output-local logical pixels.
#[must_use]
pub fn overlay_location(
    corner: OverlayCorner,
    output: Size<i32, Logical>,
    overlay: Size<i32, Logical>,
    panel_top: Option<i32>,
) -> Point<i32, Logical> {
    let output_w = output.w.max(1);
    let output_h = output.h.max(1);
    let overlay_w = overlay.w.max(1);
    let overlay_h = overlay.h.max(1);
    let x = if corner.is_right() {
        (output_w - SCREEN_INSET - overlay_w).max(SCREEN_INSET)
    } else {
        SCREEN_INSET
    };
    let y = if corner.is_bottom() {
        let bottom = panel_top.map_or(output_h, |top| top.min(output_h)) - SCREEN_INSET;
        (bottom - overlay_h).max(SCREEN_INSET)
    } else {
        SCREEN_INSET
    };
    Point::from((x, y))
}

/// Palette tokens sampled from the active [`Appearance`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct OverlayStyle {
    chrome: [u8; 4],
    border: [u8; 4],
    text: [u8; 4],
    accent: [u8; 4],
}

impl OverlayStyle {
    fn from_appearance(appearance: Appearance) -> Self {
        let tokens = appearance.tokens();
        let accent = appearance.accent;
        Self {
            chrome: tokens.chrome,
            border: tokens.border,
            text: tokens.text,
            accent: [accent.r, accent.g, accent.b, 235],
        }
    }
}

/// Rasterized HUD buffer; refreshes only when the label or palette changes,
/// and at most once per [`RASTER_INTERVAL`].
pub struct FpsOverlay {
    buffer: Option<MemoryRenderBuffer>,
    size: Size<i32, Logical>,
    label: String,
    style: Option<OverlayStyle>,
    last_check: Option<Instant>,
    font: Option<Font>,
    font_loaded: bool,
    mode: OverlayMode,
}

impl FpsOverlay {
    /// Creates an inactive overlay; no font or buffer is loaded until enabled.
    #[must_use]
    pub fn new() -> Self {
        Self {
            buffer: None,
            size: Size::from((0, 0)),
            label: String::new(),
            style: None,
            last_check: None,
            font: None,
            font_loaded: false,
            mode: OverlayMode::Off,
        }
    }

    /// Updates the overlay for `config`, `tracker` and `appearance` at `now`.
    ///
    /// Returns true only when the emitted pixels changed (or the buffer was
    /// dropped), so the caller can mark the output dirty. When `mode == Off`
    /// the buffer, font and label are dropped and no allocation happens.
    pub fn refresh(
        &mut self,
        config: OverlayConfig,
        tracker: &FpsTracker,
        appearance: Appearance,
        now: Instant,
    ) -> bool {
        if !config.mode.is_enabled() {
            let active = self.buffer.is_some()
                || !self.label.is_empty()
                || self.style.is_some()
                || self.font.is_some()
                || self.mode != OverlayMode::Off;
            self.buffer = None;
            self.size = Size::from((0, 0));
            self.label.clear();
            self.style = None;
            self.last_check = None;
            self.font = None;
            self.font_loaded = false;
            self.mode = OverlayMode::Off;
            return active;
        }
        self.mode = config.mode;
        if let Some(last) = self.last_check
            && now.saturating_duration_since(last) < RASTER_INTERVAL
        {
            return false;
        }
        let stats = tracker.stats(now);
        let label = format_label(config.mode, &stats);
        let style = OverlayStyle::from_appearance(appearance);
        if self.buffer.is_some() && self.label == label && self.style == Some(style) {
            self.last_check = Some(now);
            return false;
        }
        if !self.font_loaded {
            self.font = load_font();
            self.font_loaded = true;
        }
        let (pixels, width, height) = rasterize_pill(&label, &style, self.font.as_ref());
        let mut buffer = MemoryRenderBuffer::new(
            Fourcc::Abgr8888,
            (width, height),
            1,
            Transform::Normal,
            None,
        );
        {
            let mut context = buffer.render();
            context.resize((width, height));
            let _ = context.draw(|memory| {
                memory.copy_from_slice(&pixels);
                Ok::<Vec<Rectangle<i32, Buffer>>, ()>(vec![Rectangle::from_size(
                    (width, height).into(),
                )])
            });
        }
        self.buffer = Some(buffer);
        self.size = Size::from((width, height));
        self.label = label;
        self.style = Some(style);
        self.last_check = Some(now);
        true
    }

    /// Logical size of the current pill, if a buffer exists.
    #[must_use]
    pub fn logical_size(&self) -> Option<Size<i32, Logical>> {
        self.buffer.as_ref().map(|_| self.size)
    }

    /// Builds the scene render element at `location`, or `None` when inactive.
    pub fn element(
        &self,
        renderer: &mut GlesRenderer,
        location: Point<i32, Logical>,
    ) -> Option<MemoryRenderBufferRenderElement<GlesRenderer>> {
        let buffer = self.buffer.as_ref()?;
        let physical = location.to_f64().to_physical(1.0);
        MemoryRenderBufferRenderElement::from_buffer(
            renderer,
            physical,
            buffer,
            Some(1.0),
            None,
            None,
            Kind::Unspecified,
        )
        .map_err(|error| tracing::warn!(%error, "FPS overlay element failed"))
        .ok()
    }

    /// Current formatted label, for tests.
    #[cfg(test)]
    #[must_use]
    pub fn label(&self) -> &str {
        &self.label
    }

    /// Whether a rasterized buffer is held, for tests.
    #[cfg(test)]
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.buffer.is_some()
    }
}

impl Default for FpsOverlay {
    fn default() -> Self {
        Self::new()
    }
}

fn format_label(mode: OverlayMode, stats: &FpsStats) -> String {
    let fps = stats.fps.round() as i64;
    match mode {
        OverlayMode::Off => String::new(),
        OverlayMode::Compact => format!("{fps} FPS"),
        OverlayMode::Detailed => format!(
            "{fps} FPS · {:.1}ms · 1% {} · {}",
            stats.avg_frametime_ms,
            stats.low_1pct_fps.round() as i64,
            stats.mode.tag()
        ),
    }
}

/// Loads a system monospace/sans font once, mirroring `ssd.rs`'s strategy.
///
/// Monospace candidates are preferred so digits in a live HUD do not jitter
/// horizontally; the sans fallbacks keep this working on systems that only
/// ship proportional fonts.
fn load_font() -> Option<Font> {
    const CANDIDATES: [&str; 10] = [
        "/usr/share/fonts/TTF/DejaVuSansMono.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
        "/usr/share/fonts/liberation/LiberationMono-Regular.ttf",
        "/usr/share/fonts/truetype/liberation/LiberationMono-Regular.ttf",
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
    None
}

/// Rasterizes one pill into top-down premultiplied RGBA8.
fn rasterize_pill(label: &str, style: &OverlayStyle, font: Option<&Font>) -> (Vec<u8>, i32, i32) {
    let text_w = measure_text(font, label);
    let dot_block = (DOT_RADIUS * 2.0).ceil() as i32;
    let text_x = PAD_X + dot_block + DOT_GAP;
    let width = (text_x + text_w + PAD_X).max(PILL_HEIGHT);
    let height = PILL_HEIGHT;
    let mut canvas = Canvas::new(width as usize, height as usize);
    let radius = height as f32 / 2.0;
    canvas.fill_rounded(0, 0, width, height, radius, style.chrome);
    canvas.stroke_rounded(0, 0, width, height, radius, style.border);
    canvas.fill_circle(
        PAD_X as f32 + DOT_RADIUS + 0.5,
        height as f32 / 2.0,
        DOT_RADIUS,
        style.accent,
    );
    draw_text(&mut canvas, font, label, text_x, height, style.text);
    (canvas.into_rgba(), width, height)
}

fn measure_text(font: Option<&Font>, text: &str) -> i32 {
    if let Some(font) = font {
        let width: f32 = text
            .chars()
            .map(|ch| font.rasterize(ch, TEXT_PX).0.advance_width)
            .sum();
        width.ceil().max(1.0) as i32
    } else {
        let chars = text.chars().count() as i32;
        if chars == 0 {
            1
        } else {
            (chars * BITMAP_ADVANCE * BITMAP_SCALE - BITMAP_SCALE).max(1)
        }
    }
}

fn draw_text(
    canvas: &mut Canvas,
    font: Option<&Font>,
    text: &str,
    x: i32,
    height: i32,
    color: [u8; 4],
) {
    if let Some(font) = font {
        let metrics = font
            .horizontal_line_metrics(TEXT_PX)
            .unwrap_or(fontdue::LineMetrics {
                ascent: TEXT_PX * 0.8,
                descent: -TEXT_PX * 0.2,
                line_gap: 0.0,
                new_line_size: TEXT_PX,
            });
        let baseline = ((height as f32 - (metrics.ascent - metrics.descent)) / 2.0 + metrics.ascent)
            .round() as i32;
        let mut pen = x as f32;
        for ch in text.chars() {
            let (glyph, bitmap) = font.rasterize(ch, TEXT_PX);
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
                    canvas.blend(gx + column as i32, gy + row as i32, pixel);
                }
            }
            pen += glyph.advance_width;
        }
        return;
    }
    let glyph_h = 7 * BITMAP_SCALE;
    let top = ((height - glyph_h) / 2).max(0);
    let mut pen = x;
    for ch in text.chars() {
        draw_bitmap_glyph(canvas, ch, pen, top, color);
        pen += BITMAP_ADVANCE * BITMAP_SCALE;
    }
}

fn draw_bitmap_glyph(canvas: &mut Canvas, ch: char, x: i32, y: i32, color: [u8; 4]) {
    let rows = bitmap_glyph(ch);
    for (row, bits) in rows.iter().enumerate() {
        for column in 0..5 {
            if bits & (1 << (4 - column)) == 0 {
                continue;
            }
            let px = x + (column as i32) * BITMAP_SCALE;
            let py = y + (row as i32) * BITMAP_SCALE;
            for sy in 0..BITMAP_SCALE {
                for sx in 0..BITMAP_SCALE {
                    canvas.blend(px + sx, py + sy, color);
                }
            }
        }
    }
}

/// Built-in 5x7 bitmap glyphs used when no system font is available.
fn bitmap_glyph(ch: char) -> [u8; 7] {
    match ch {
        'm' => {
            return [
                0b00000, 0b00000, 0b11010, 0b10101, 0b10101, 0b10101, 0b10101,
            ];
        }
        's' => {
            return [
                0b00000, 0b00000, 0b01111, 0b10000, 0b01110, 0b00001, 0b11110,
            ];
        }
        _ => {}
    }
    match ch.to_ascii_uppercase() {
        '0' => [
            0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110,
        ],
        '1' => [
            0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110,
        ],
        '2' => [
            0b01110, 0b10001, 0b00001, 0b00010, 0b00100, 0b01000, 0b11111,
        ],
        '3' => [
            0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110,
        ],
        '4' => [
            0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010,
        ],
        '5' => [
            0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110,
        ],
        '6' => [
            0b00110, 0b01000, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110,
        ],
        '7' => [
            0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000,
        ],
        '8' => [
            0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110,
        ],
        '9' => [
            0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00010, 0b01100,
        ],
        'F' => [
            0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b10000,
        ],
        'P' => [
            0b11110, 0b10001, 0b10001, 0b11110, 0b10000, 0b10000, 0b10000,
        ],
        'S' => [
            0b01111, 0b10000, 0b10000, 0b01110, 0b00001, 0b00001, 0b11110,
        ],
        'M' => [
            0b10001, 0b11011, 0b10101, 0b10101, 0b10001, 0b10001, 0b10001,
        ],
        'V' => [
            0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01010, 0b00100,
        ],
        'R' => [
            0b11110, 0b10001, 0b10001, 0b11110, 0b10100, 0b10010, 0b10001,
        ],
        'C' => [
            0b01110, 0b10001, 0b10000, 0b10000, 0b10000, 0b10001, 0b01110,
        ],
        'O' => [
            0b01110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110,
        ],
        'A' => [
            0b01110, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001,
        ],
        'Y' => [
            0b10001, 0b10001, 0b01010, 0b00100, 0b00100, 0b00100, 0b00100,
        ],
        'N' => [
            0b10001, 0b11001, 0b10101, 0b10011, 0b10001, 0b10001, 0b10001,
        ],
        'D' => [
            0b11110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b11110,
        ],
        'L' => [
            0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b11111,
        ],
        'T' => [
            0b11111, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100,
        ],
        'U' => [
            0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110,
        ],
        'E' => [
            0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b11111,
        ],
        'I' => [
            0b01110, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110,
        ],
        'G' => [
            0b01110, 0b10001, 0b10000, 0b10111, 0b10001, 0b10001, 0b01110,
        ],
        'H' => [
            0b10001, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001,
        ],
        'K' => [
            0b10001, 0b10010, 0b10100, 0b11000, 0b10100, 0b10010, 0b10001,
        ],
        'W' => [
            0b10001, 0b10001, 0b10001, 0b10101, 0b10101, 0b11011, 0b10001,
        ],
        'X' => [
            0b10001, 0b10001, 0b01010, 0b00100, 0b01010, 0b10001, 0b10001,
        ],
        'Z' => [
            0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b10000, 0b11111,
        ],
        'B' => [
            0b11110, 0b10001, 0b10001, 0b11110, 0b10001, 0b10001, 0b11110,
        ],
        'J' => [
            0b00111, 0b00010, 0b00010, 0b00010, 0b00010, 0b10010, 0b01100,
        ],
        'Q' => [
            0b01110, 0b10001, 0b10001, 0b10001, 0b10101, 0b10010, 0b01101,
        ],
        '%' => [
            0b11001, 0b11010, 0b00100, 0b00100, 0b01000, 0b01011, 0b10011,
        ],
        '.' => [
            0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b01100, 0b01100,
        ],
        '·' => [
            0b00000, 0b00000, 0b00000, 0b00100, 0b00000, 0b00000, 0b00000,
        ],
        _ => [0; 7],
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

    /// Composites one straight-alpha color pixel, premultiplying in place.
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
            let source = u32::from(color[channel]) * alpha / 255;
            self.pixels[index + channel] =
                (source + u32::from(self.pixels[index + channel]) * inverse / 255) as u8;
        }
        self.pixels[index + 3] =
            (alpha + u32::from(self.pixels[index + 3]) * inverse / 255).min(255) as u8;
    }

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

    fn fill_rounded(
        &mut self,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        radius: f32,
        color: [u8; 4],
    ) {
        if width <= 0 || height <= 0 {
            return;
        }
        let shape = RoundedRect::new(x, y, width, height, radius);
        for row in y..y + height {
            for column in x..x + width {
                let distance = shape.distance(column as f32 + 0.5, row as f32 + 0.5);
                let coverage = (0.5 - distance).clamp(0.0, 1.0);
                self.blend_coverage(column, row, color, coverage);
            }
        }
    }

    fn stroke_rounded(
        &mut self,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        radius: f32,
        color: [u8; 4],
    ) {
        if width <= 0 || height <= 0 {
            return;
        }
        let shape = RoundedRect::new(x, y, width, height, radius);
        for row in y..y + height {
            for column in x..x + width {
                let distance = shape.distance(column as f32 + 0.5, row as f32 + 0.5);
                let outer = (0.5 - distance).clamp(0.0, 1.0);
                let inner = (0.5 - (distance + 1.0)).clamp(0.0, 1.0);
                self.blend_coverage(column, row, color, outer - inner);
            }
        }
    }

    fn fill_circle(&mut self, cx: f32, cy: f32, radius: f32, color: [u8; 4]) {
        let min_x = (cx - radius - 1.0).floor() as i32;
        let max_x = (cx + radius + 1.0).ceil() as i32;
        let min_y = (cy - radius - 1.0).floor() as i32;
        let max_y = (cy + radius + 1.0).ceil() as i32;
        for y in min_y..=max_y {
            for x in min_x..=max_x {
                let distance = (x as f32 + 0.5 - cx).hypot(y as f32 + 0.5 - cy);
                let coverage = (radius - distance + 0.5).clamp(0.0, 1.0);
                self.blend_coverage(x, y, color, coverage);
            }
        }
    }
}

struct RoundedRect {
    center_x: f32,
    center_y: f32,
    half_w: f32,
    half_h: f32,
    radius: f32,
}

impl RoundedRect {
    fn new(x: i32, y: i32, width: i32, height: i32, radius: f32) -> Self {
        let limit = width.min(height) as f32 / 2.0;
        Self {
            center_x: x as f32 + width as f32 / 2.0,
            center_y: y as f32 + height as f32 / 2.0,
            half_w: width as f32 / 2.0,
            half_h: height as f32 / 2.0,
            radius: radius.clamp(0.0, limit),
        }
    }

    fn distance(&self, x: f32, y: f32) -> f32 {
        let qx = (x - self.center_x).abs() - (self.half_w - self.radius);
        let qy = (y - self.center_y).abs() - (self.half_h - self.radius);
        let outside = qx.max(0.0).hypot(qy.max(0.0));
        outside + qx.max(qy).min(0.0) - self.radius
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "delima-overlay-{tag}-{}-{}.conf",
            std::process::id(),
            SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_nanos())
                .unwrap_or_default()
        ))
    }

    fn approx(a: f64, b: f64, eps: f64) {
        assert!((a - b).abs() <= eps, "{a} is not within {eps} of {b}");
    }

    #[test]
    fn config_defaults_and_parses_with_whitespace_comments_and_unknown_keys() {
        assert_eq!(
            OverlayConfig::default(),
            OverlayConfig {
                mode: OverlayMode::Off,
                corner: OverlayCorner::TopLeft,
            }
        );
        let parsed = OverlayConfig::parse(
            "\n# overlay settings\n\n mode = Compact \n unknown = value \n corner = bottom-right\nbroken line\n",
        );
        assert_eq!(parsed.mode, OverlayMode::Compact);
        assert_eq!(parsed.corner, OverlayCorner::BottomRight);
        // Unknown values keep the default/previous setting instead of failing.
        let parsed = OverlayConfig::parse("mode=turbo\ncorner=center\n");
        assert_eq!(parsed, OverlayConfig::default());
        // Later valid lines override earlier ones; unknown keys are ignored.
        let parsed =
            OverlayConfig::parse("mode=compact\nmode=detailed\ncorner=top-right\nsomething=else\n");
        assert_eq!(parsed.mode, OverlayMode::Detailed);
        assert_eq!(parsed.corner, OverlayCorner::TopRight);
        for (text, mode) in [
            ("off", OverlayMode::Off),
            ("compact", OverlayMode::Compact),
            ("DETAILED", OverlayMode::Detailed),
        ] {
            assert_eq!(OverlayMode::parse(text), Some(mode));
        }
        for (text, corner) in [
            ("top-left", OverlayCorner::TopLeft),
            ("top-right", OverlayCorner::TopRight),
            ("bottom-left", OverlayCorner::BottomLeft),
            ("bottom-right", OverlayCorner::BottomRight),
        ] {
            assert_eq!(OverlayCorner::parse(text), Some(corner));
        }
        assert_eq!(OverlayMode::parse("nope"), None);
        assert_eq!(OverlayCorner::parse("nope"), None);
        assert!(!OverlayMode::Off.is_enabled());
        assert!(OverlayMode::Compact.is_enabled());
    }

    #[test]
    fn config_round_trips_through_text() {
        for config in [
            OverlayConfig {
                mode: OverlayMode::Off,
                corner: OverlayCorner::TopLeft,
            },
            OverlayConfig {
                mode: OverlayMode::Compact,
                corner: OverlayCorner::BottomRight,
            },
            OverlayConfig {
                mode: OverlayMode::Detailed,
                corner: OverlayCorner::BottomLeft,
            },
        ] {
            let text = config.to_conf();
            assert_eq!(OverlayConfig::parse(&text), config, "{text:?}");
            assert_eq!(config.to_string(), text.trim_end());
        }
    }

    #[test]
    fn watcher_defaults_missing_file_reloads_on_change_and_handles_deletion() {
        let path = temp_path("watch");
        let mut watcher = OverlayWatcher::at(path.clone());
        assert_eq!(*watcher.current(), OverlayConfig::default());
        assert!(!watcher.reload(), "missing file is a stable default");

        std::fs::write(&path, "mode = detailed\ncorner = bottom-left\n").expect("write overlay");
        assert!(watcher.reload(), "a new file must be noticed");
        assert_eq!(watcher.current().mode, OverlayMode::Detailed);
        assert_eq!(watcher.current().corner, OverlayCorner::BottomLeft);
        assert!(!watcher.reload(), "unchanged metadata is a no-op");

        std::fs::write(&path, "mode = compact\n").expect("rewrite overlay");
        assert!(watcher.reload(), "a changed file must be noticed");
        assert_eq!(watcher.current().mode, OverlayMode::Compact);
        assert_eq!(watcher.current().corner, OverlayCorner::TopLeft);

        std::fs::remove_file(&path).expect("remove overlay");
        assert!(watcher.reload(), "deleting the file restores defaults");
        assert_eq!(*watcher.current(), OverlayConfig::default());
        assert!(!watcher.reload());
    }

    #[test]
    fn watcher_poll_is_rate_limited() {
        let path = temp_path("poll");
        std::fs::write(&path, "mode=compact\n").expect("write overlay");
        let mut watcher = OverlayWatcher::at(path.clone());
        std::fs::write(&path, "mode=detailed\n").expect("rewrite overlay");
        assert!(!watcher.poll(), "the first poll is inside the interval");
        watcher.checked = Instant::now() - POLL_INTERVAL - Duration::from_millis(1);
        assert!(watcher.poll(), "a poll past the interval reloads");
        assert_eq!(watcher.current().mode, OverlayMode::Detailed);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn tracker_computes_fps_frametime_and_low_1_percent() {
        let base = Instant::now();
        let mut tracker = FpsTracker::new();
        let dt = 1.0 / 144.0;
        for index in 0..=144 {
            let at = base + Duration::from_secs_f64(index as f64 * dt);
            tracker.record_frame(at);
        }
        let now = base + Duration::from_secs(1);
        let stats = tracker.stats(now);
        approx(stats.fps, 144.0, 0.5);
        approx(stats.avg_frametime_ms, 1000.0 / 144.0, 0.05);
        approx(stats.low_1pct_fps, 144.0, 0.5);
        assert_eq!(stats.mode, PresentationMode::Composited);

        // 100 intervals at 8ms with one 32ms hitch: the worst 1% is that hitch.
        let mut tracker = FpsTracker::new();
        let mut time = 0.0;
        tracker.record_frame(base);
        for index in 0..100 {
            time += if index == 42 { 0.032 } else { 0.008 };
            tracker.record_frame(base + Duration::from_secs_f64(time));
        }
        let now = base + Duration::from_secs_f64(time);
        let stats = tracker.stats(now);
        approx(stats.low_1pct_fps, 31.25, 1e-6);
        approx(stats.avg_frametime_ms, 824.0 / 100.0, 1e-6);
        approx(stats.fps, 1000.0 / 8.24, 1e-6);
    }

    #[test]
    fn tracker_rolls_the_window_and_reports_presentation_tags() {
        let base = Instant::now();
        let mut tracker = FpsTracker::new();
        for index in 0..60 {
            tracker.record_frame(base + Duration::from_secs_f64(f64::from(index) / 60.0));
        }
        let fresh = base + Duration::from_secs(1);
        approx(tracker.stats(fresh).fps, 60.0, 0.5);
        // More than one second later with no new frames the window is empty.
        let idle = fresh + Duration::from_secs(2);
        let stale = tracker.stats(idle);
        assert_eq!(stale.fps, 0.0);
        assert_eq!(stale.avg_frametime_ms, 0.0);
        assert_eq!(stale.low_1pct_fps, 0.0);

        for (mode, tag) in [
            (PresentationMode::Async, "ASYNC"),
            (PresentationMode::Vrr, "VRR"),
            (PresentationMode::DirectScanout, "DS"),
            (PresentationMode::Composited, "COMP"),
        ] {
            tracker.set_presentation_mode(mode);
            assert_eq!(tracker.presentation_mode(), mode);
            assert_eq!(tracker.stats(Instant::now()).mode, mode);
            assert_eq!(mode.tag(), tag);
        }
    }

    #[test]
    fn overlay_location_covers_all_four_corners_and_panel_inset() {
        let output = Size::from((1920, 1080));
        let overlay = Size::from((120, 28));
        let inset = SCREEN_INSET;
        let cases = [
            (OverlayCorner::TopLeft, Point::from((inset, inset))),
            (
                OverlayCorner::TopRight,
                Point::from((1920 - inset - 120, inset)),
            ),
            (
                OverlayCorner::BottomLeft,
                Point::from((inset, 1080 - inset - 28)),
            ),
            (
                OverlayCorner::BottomRight,
                Point::from((1920 - inset - 120, 1080 - inset - 28)),
            ),
        ];
        for (corner, expected) in cases {
            assert_eq!(
                overlay_location(corner, output, overlay, None),
                expected,
                "{corner:?}"
            );
        }
        // A visible bottom panel (work area bottom = 1000) moves only the
        // bottom corners above the panel, keeping the regular 12px inset.
        let panel_top = Some(1000);
        assert_eq!(
            overlay_location(OverlayCorner::BottomLeft, output, overlay, panel_top),
            Point::from((inset, 1000 - inset - 28))
        );
        assert_eq!(
            overlay_location(OverlayCorner::BottomRight, output, overlay, panel_top),
            Point::from((1920 - inset - 120, 1000 - inset - 28))
        );
        assert_eq!(
            overlay_location(OverlayCorner::TopRight, output, overlay, panel_top),
            Point::from((1920 - inset - 120, inset))
        );
    }

    #[test]
    fn overlay_rasterizes_compact_and_detailed_and_uses_bitmap_fallback() {
        let base = Instant::now();
        let mut tracker = FpsTracker::new();
        for index in 0..=144 {
            tracker.record_frame(base + Duration::from_secs_f64(f64::from(index) / 144.0));
        }
        let now = base + Duration::from_secs(1);
        let appearance = Appearance::default();
        let style = OverlayStyle::from_appearance(appearance);

        let compact = format_label(OverlayMode::Compact, &tracker.stats(now));
        assert_eq!(compact, "144 FPS");
        let detailed = format_label(OverlayMode::Detailed, &tracker.stats(now));
        assert!(detailed.starts_with("144 FPS · "));
        assert!(detailed.contains("ms · 1% "));
        assert!(detailed.ends_with("COMP"));

        // Both the fontdue path (when a system font exists) and the bitmap
        // fallback must produce a non-empty, non-transparent pill.
        let font = load_font();
        for label in [&compact, &detailed] {
            for selected in [font.as_ref(), None] {
                let (pixels, width, height) = rasterize_pill(label, &style, selected);
                assert_eq!(pixels.len(), (width * height * 4) as usize);
                assert!(width > 20 && height == PILL_HEIGHT);
                assert!(
                    pixels.chunks_exact(4).any(|pixel| pixel[3] > 0),
                    "pill pixels must not be fully transparent"
                );
                assert!(
                    pixels.chunks_exact(4).any(|pixel| pixel[3] > 200),
                    "pill must contain a solid fill/status pixel"
                );
            }
        }
    }

    #[test]
    fn overlay_refresh_throttles_rasterization_and_drops_buffer_when_off() {
        let base = Instant::now();
        let mut tracker = FpsTracker::new();
        for index in 0..=60 {
            tracker.record_frame(base + Duration::from_secs_f64(f64::from(index) / 60.0));
        }
        let mut overlay = FpsOverlay::new();
        let appearance = Appearance::default();
        let compact = OverlayConfig {
            mode: OverlayMode::Compact,
            corner: OverlayCorner::TopLeft,
        };
        let first = base + Duration::from_secs(1);
        assert!(
            overlay.refresh(compact, &tracker, appearance, first),
            "enabling the overlay rasterizes the first buffer"
        );
        assert!(overlay.is_active());
        assert_eq!(overlay.label(), "60 FPS");
        assert!(overlay.logical_size().is_some());

        // New frames inside the throttle window must not re-rasterize.
        let mut tracker = FpsTracker::new();
        for index in 0..=144 {
            tracker.record_frame(base + Duration::from_secs_f64(f64::from(index) / 120.0));
        }
        let before = overlay.label().to_string();
        assert!(
            !overlay.refresh(
                compact,
                &tracker,
                appearance,
                first + Duration::from_millis(100)
            ),
            "rasterization is throttled to 250ms"
        );
        assert_eq!(overlay.label(), before);
        let refreshed = overlay.refresh(
            compact,
            &tracker,
            appearance,
            first + Duration::from_millis(270),
        );
        assert!(refreshed, "after the interval the new label rasterizes");
        assert_eq!(overlay.label(), "120 FPS");

        // Unchanged label and appearance do no work even past the interval.
        assert!(!overlay.refresh(
            compact,
            &tracker,
            appearance,
            first + Duration::from_millis(600)
        ));

        // Switching off drops the buffer; a second off refresh is a no-op.
        let off = OverlayConfig::default();
        assert!(overlay.refresh(
            off,
            &tracker,
            appearance,
            first + Duration::from_millis(700)
        ));
        assert!(!overlay.is_active());
        assert!(overlay.logical_size().is_none());
        assert_eq!(overlay.label(), "");
        assert!(!overlay.refresh(
            off,
            &tracker,
            appearance,
            first + Duration::from_millis(800)
        ));

        // Changing the appearance tokens triggers a fresh rasterization.
        let detailed = OverlayConfig {
            mode: OverlayMode::Detailed,
            corner: OverlayCorner::BottomRight,
        };
        assert!(overlay.refresh(
            detailed,
            &tracker,
            appearance,
            first + Duration::from_millis(900)
        ));
        let changed = Appearance {
            dark: false,
            ..Appearance::default()
        };
        assert!(overlay.refresh(
            detailed,
            &tracker,
            changed,
            first + Duration::from_millis(1200)
        ));
    }
}
