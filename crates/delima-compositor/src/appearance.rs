//! The compositor's own read of `appearance.conf`.
//!
//! `tupai` owns the file format, but the compositor cannot depend on that
//! crate: it re-implements the same keys and the same palette derivation here,
//! so a server-side titlebar and the client-side chrome of a `tupai` window
//! are painted from one set of tokens. Values that only `tupai` consumes
//! (`wallpaper`, `panel_size`) are ignored.
//!
//! The file is re-read at most once per [`POLL_INTERVAL`] and only when its
//! metadata changed, so an idle desktop performs a handful of `stat` calls per
//! second and no allocation.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

/// How often the appearance file is stat'ed at most.
pub const POLL_INTERVAL: Duration = Duration::from_millis(120);

/// Default chrome translucency, in percent (mirrors `tupai`).
pub const DEFAULT_GLASS_OPACITY: u8 = 68;
/// Lowest accepted glass opacity.
pub const GLASS_OPACITY_MIN: u8 = 20;
/// Highest accepted glass opacity.
pub const GLASS_OPACITY_MAX: u8 = 95;

/// Chrome treatment, spelled like `tupai`'s `surface_mode`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SurfaceMode {
    /// Translucent chrome; the desktop reads through.
    #[default]
    Transparent,
    /// Fully opaque chrome.
    Solid,
}

impl SurfaceMode {
    /// Parses the spelling used by the appearance file.
    ///
    /// The retired `blur` spelling from older configs maps to Transparent so an
    /// upgrade never fails on an existing file.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "blur" | "transparent" => Some(Self::Transparent),
            "solid" => Some(Self::Solid),
            _ => None,
        }
    }
}

/// Window open/close animation style, from `window_animation`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum WindowAnimation {
    /// Short ease-out open, ease-in-out close, no overshoot.
    #[default]
    Smooth,
    /// Same endpoints with a subtle spring overshoot.
    Bouncy,
    /// Instant map/unmap, no animation timer at all.
    Off,
}

impl WindowAnimation {
    /// Parses the spelling used by the appearance file.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "smooth" => Some(Self::Smooth),
            "bouncy" => Some(Self::Bouncy),
            "off" => Some(Self::Off),
            _ => None,
        }
    }

    /// Whether this style animates at all.
    #[must_use]
    pub fn animates(self) -> bool {
        !matches!(self, Self::Off)
    }
}

/// Window silhouette policy, spelled like `tupai`'s `window_shape`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum WindowShape {
    /// Clip managed floating windows to DELIMA's 8px rounded frame.
    #[default]
    Unified,
    /// Leave window corners and edges to the application/CSD.
    Native,
}

impl WindowShape {
    /// Parses the spelling used by the appearance file.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "unified" | "sharp" => Some(Self::Unified),
            "native" => Some(Self::Native),
            _ => None,
        }
    }
}

fn parse_bool(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Some(true),
        "false" | "0" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// A 24-bit color.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Rgb {
    /// Red channel.
    pub r: u8,
    /// Green channel.
    pub g: u8,
    /// Blue channel.
    pub b: u8,
}

impl Rgb {
    /// The default accent, matching `tupai`'s Ocean blue.
    pub const OCEAN: Self = Self::from_rgb(0x2f, 0x6b, 0xed);

    /// Builds a color from its channels.
    #[must_use]
    pub const fn from_rgb(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }

    /// Parses `#RRGGBB` or `#RGB`, case-insensitively.
    #[must_use]
    pub fn from_hex(value: &str) -> Option<Self> {
        let hex = value.trim().strip_prefix('#').unwrap_or(value.trim());
        let digit = |index: usize| u8::from_str_radix(&hex[index..index + 2], 16).ok();
        match hex.len() {
            6 => Some(Self::from_rgb(digit(0)?, digit(2)?, digit(4)?)),
            3 => {
                let expand = |index: usize| {
                    let value = u8::from_str_radix(&hex[index..index + 1], 16).ok()?;
                    Some(value * 17)
                };
                Some(Self::from_rgb(expand(0)?, expand(1)?, expand(2)?))
            }
            _ => None,
        }
    }

    /// Channels as an array.
    #[must_use]
    pub const fn to_array(self) -> [u8; 3] {
        [self.r, self.g, self.b]
    }

    /// Hue in degrees plus saturation and lightness in `0.0..=1.0`.
    #[must_use]
    pub fn to_hsl(self) -> (f64, f64, f64) {
        let r = f64::from(self.r) / 255.0;
        let g = f64::from(self.g) / 255.0;
        let b = f64::from(self.b) / 255.0;
        let max = r.max(g).max(b);
        let min = r.min(g).min(b);
        let lightness = (max + min) / 2.0;
        let delta = max - min;
        if delta.abs() < f64::EPSILON {
            return (0.0, 0.0, lightness);
        }
        let saturation = if lightness > 0.5 {
            delta / (2.0 - max - min)
        } else {
            delta / (max + min)
        };
        let hue = if max == r {
            (g - b) / delta + if g < b { 6.0 } else { 0.0 }
        } else if max == g {
            (b - r) / delta + 2.0
        } else {
            (r - g) / delta + 4.0
        };
        (hue * 60.0, saturation, lightness)
    }

    /// Builds a color from hue in degrees, saturation and lightness.
    #[must_use]
    pub fn from_hsl(hue: f64, saturation: f64, lightness: f64) -> Self {
        let hue = hue.rem_euclid(360.0) / 360.0;
        let saturation = saturation.clamp(0.0, 1.0);
        let lightness = lightness.clamp(0.0, 1.0);
        if saturation <= f64::EPSILON {
            let value = (lightness * 255.0).round() as u8;
            return Self::from_rgb(value, value, value);
        }
        let q = if lightness < 0.5 {
            lightness * (1.0 + saturation)
        } else {
            lightness + saturation - lightness * saturation
        };
        let p = 2.0 * lightness - q;
        let channel = |offset: f64| {
            let t = (hue + offset).rem_euclid(1.0);
            let value = if t < 1.0 / 6.0 {
                p + (q - p) * 6.0 * t
            } else if t < 0.5 {
                q
            } else if t < 2.0 / 3.0 {
                p + (q - p) * (2.0 / 3.0 - t) * 6.0
            } else {
                p
            };
            (value * 255.0).round().clamp(0.0, 255.0) as u8
        };
        Self::from_rgb(channel(1.0 / 3.0), channel(0.0), channel(-1.0 / 3.0))
    }

    /// Hue used for Material-style surface tinting.
    ///
    /// Achromatic accents fall back to a cool neutral hue, exactly like
    /// `tupai`, so gray accents do not tint the chrome red.
    #[must_use]
    pub fn tint_hue(self) -> f64 {
        let (hue, saturation, _) = self.to_hsl();
        if saturation < 0.02 { 220.0 } else { hue }
    }

    /// A calibrated low-chroma surface tone derived from the accent.
    #[must_use]
    pub fn tinted_tone(self, saturation: f64, lightness: f64) -> [u8; 3] {
        Self::from_hsl(self.tint_hue(), saturation, lightness).to_array()
    }
}

/// The desktop-wide appearance as far as the compositor cares.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Appearance {
    /// Light or dark chrome.
    pub dark: bool,
    /// Primary accent color.
    pub accent: Rgb,
    /// Chrome treatment.
    pub surface_mode: SurfaceMode,
    /// Material-style neutrals derived from [`Self::accent`].
    pub tinted_surfaces: bool,
    /// Glass translucency in percent, clamped to `20..=95`.
    pub glass_opacity: u8,
    /// Window open/close animation style.
    pub window_animation: WindowAnimation,
    /// When true, geometry transitions land instantly without anticipation.
    pub reduced_motion: bool,
    /// When true, show animated launch placeholder cards while apps start.
    pub launch_placeholder: bool,
    /// Unified compositor window frame policy.
    pub window_shape: WindowShape,
    /// Whether managed non-fullscreen windows draw a unified 1px hairline.
    pub window_border: bool,
}

impl Default for Appearance {
    fn default() -> Self {
        Self {
            dark: true,
            accent: Rgb::OCEAN,
            surface_mode: SurfaceMode::Transparent,
            tinted_surfaces: false,
            glass_opacity: DEFAULT_GLASS_OPACITY,
            window_animation: WindowAnimation::Smooth,
            reduced_motion: false,
            launch_placeholder: true,
            window_shape: WindowShape::Unified,
            window_border: true,
        }
    }
}

impl Appearance {
    /// Parses the `key=value` appearance file, keeping defaults for unknown or
    /// missing keys.
    #[must_use]
    pub fn parse(text: &str) -> Self {
        let mut appearance = Self::default();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            match key.trim() {
                "color_scheme" | "color-scheme" => {
                    appearance.dark = !value.trim().eq_ignore_ascii_case("light");
                }
                "accent" => {
                    if let Some(accent) = Rgb::from_hex(value) {
                        appearance.accent = accent;
                    }
                }
                "surface_mode" | "surface-mode" => {
                    if let Some(mode) = SurfaceMode::parse(value) {
                        appearance.surface_mode = mode;
                    }
                }
                "tinted_surfaces" | "tinted-surfaces" => {
                    if let Some(enabled) = parse_bool(value) {
                        appearance.tinted_surfaces = enabled;
                    }
                }
                "window_shape" | "window-shape" => {
                    if let Some(shape) = WindowShape::parse(value) {
                        appearance.window_shape = shape;
                    }
                }
                "window_border" | "window-border" => {
                    if let Some(enabled) = parse_bool(value) {
                        appearance.window_border = enabled;
                    }
                }
                "glass_opacity" | "glass-opacity" => {
                    if let Ok(percent) = value.trim().parse::<u8>() {
                        appearance.glass_opacity =
                            percent.clamp(GLASS_OPACITY_MIN, GLASS_OPACITY_MAX);
                    }
                }
                "window_animation" | "window-animation" => {
                    // Unknown values keep the default (`smooth`), so a typo in
                    // the settings file never disables animation silently.
                    if let Some(style) = WindowAnimation::parse(value) {
                        appearance.window_animation = style;
                    }
                }
                "reduced_motion" | "reduced-motion" | "reduce_motion" | "reduce-motion" => {
                    if let Some(enabled) = parse_bool(value) {
                        appearance.reduced_motion = enabled;
                    }
                }
                "launch_placeholder" | "launch-placeholder" => {
                    if let Some(enabled) = parse_bool(value) {
                        appearance.launch_placeholder = enabled;
                    }
                }
                _ => {}
            }
        }
        appearance
    }

    /// Alpha of the chrome fill, `0.0..=1.0`.
    ///
    /// Mirrors `tupai`'s `mode_alpha`: `Transparent` sits `0.12` airier than
    /// the slider nominal so the desktop reads through.
    #[must_use]
    pub fn chrome_alpha(self) -> f64 {
        if self.surface_mode == SurfaceMode::Solid {
            return 1.0;
        }
        let base = f64::from(
            self.glass_opacity
                .clamp(GLASS_OPACITY_MIN, GLASS_OPACITY_MAX),
        ) / 100.0;
        match self.surface_mode {
            SurfaceMode::Transparent => (base - 0.12).max(0.20),
            SurfaceMode::Solid => 1.0,
        }
    }

    /// Glass RGB for the translucent modes, from the tint or the neutrals.
    #[must_use]
    pub fn glass_rgb(self) -> [u8; 3] {
        if self.tinted_surfaces {
            if self.dark {
                self.accent.tinted_tone(0.18, 0.145)
            } else {
                self.accent.tinted_tone(0.34, 0.905)
            }
        } else if self.dark {
            [31, 31, 36]
        } else {
            [249, 249, 251]
        }
    }

    /// Palette tokens shared with the SSD titlebar rasterizer.
    #[must_use]
    pub fn tokens(self) -> Tokens {
        let tone = |saturation: f64, lightness: f64| self.accent.tinted_tone(saturation, lightness);
        let neutral = |dark: [u8; 3], light: [u8; 3]| if self.dark { dark } else { light };
        let (border, border_strong, hover, active) = if self.tinted_surfaces {
            if self.dark {
                (
                    tone(0.16, 0.215),
                    tone(0.15, 0.27),
                    tone(0.17, 0.18),
                    tone(0.17, 0.22),
                )
            } else {
                (
                    tone(0.26, 0.81),
                    tone(0.22, 0.73),
                    tone(0.30, 0.885),
                    tone(0.28, 0.845),
                )
            }
        } else {
            (
                neutral([0x33, 0x33, 0x3a], [0xd8, 0xd8, 0xde]),
                neutral([0x41, 0x41, 0x49], [0xc6, 0xc6, 0xcd]),
                neutral([0x2c, 0x2c, 0x32], [0xec, 0xec, 0xef]),
                neutral([0x34, 0x34, 0x3b], [0xe2, 0xe2, 0xe6]),
            )
        };
        let solid_chrome = if self.tinted_surfaces {
            self.glass_rgb()
        } else {
            neutral([0x1d, 0x1d, 0x21], [0xff, 0xff, 0xff])
        };
        let (chrome_rgb, alpha) = if self.surface_mode == SurfaceMode::Solid {
            (solid_chrome, 1.0)
        } else {
            (self.glass_rgb(), self.chrome_alpha())
        };
        Tokens {
            accent: with_alpha(self.accent.to_array(), 1.0),
            chrome: with_alpha(chrome_rgb, alpha),
            border: with_alpha(border, 1.0),
            border_strong: with_alpha(border_strong, 1.0),
            hover: with_alpha(hover, 1.0),
            active: with_alpha(active, 1.0),
            text: with_alpha(neutral([0xf0, 0xf0, 0xf3], [0x1c, 0x1c, 0x1e]), 1.0),
            text_muted: with_alpha(neutral([0xa2, 0xa2, 0xac], [0x6e, 0x6e, 0x76]), 1.0),
            destructive: with_alpha(neutral([0xff, 0x5f, 0x5f], [0xd9, 0x3f, 0x3f]), 1.0),
        }
    }
}

/// Straight-alpha RGBA tokens used by the SSD rasterizer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Tokens {
    /// Primary accent color, opaque.
    pub accent: [u8; 4],
    /// Titlebar fill (`@cr_chrome`, translucent outside `Solid`).
    pub chrome: [u8; 4],
    /// Hairline frame and bottom separator (`@cr_border`).
    pub border: [u8; 4],
    /// Stronger outline used for the segmented window-control group
    /// (`@cr_border_strong`).
    pub border_strong: [u8; 4],
    /// Control hover fill (`@cr_hover`).
    pub hover: [u8; 4],
    /// Control pressed fill (`@cr_active`).
    pub active: [u8; 4],
    /// Title text (`@cr_text`).
    pub text: [u8; 4],
    /// Unfocused title and idle glyphs (`@cr_text_muted`).
    pub text_muted: [u8; 4],
    /// Close-button hover (`@cr_destructive`).
    pub destructive: [u8; 4],
}

fn with_alpha(rgb: [u8; 3], alpha: f64) -> [u8; 4] {
    [
        rgb[0],
        rgb[1],
        rgb[2],
        (alpha.clamp(0.0, 1.0) * 255.0).round() as u8,
    ]
}

/// Path of the shared appearance file, mirroring `tupai::appearance_path`.
#[must_use]
pub fn appearance_path() -> PathBuf {
    if let Some(path) = std::env::var_os("DELIMA_APPEARANCE_FILE") {
        return PathBuf::from(path);
    }
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .unwrap_or_default();
    base.join("delima").join("appearance.conf")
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

fn read(path: &Path) -> Appearance {
    std::fs::read_to_string(path)
        .map(|text| Appearance::parse(&text))
        .unwrap_or_default()
}

/// Caches the appearance file and re-reads it when its metadata changes.
///
/// [`Self::poll`] is rate limited, so a redraw loop costs one `stat` every
/// [`POLL_INTERVAL`] and a fully idle desktop costs nothing.
pub struct AppearanceWatcher {
    path: PathBuf,
    current: Appearance,
    stamp: Option<Stamp>,
    checked: Instant,
}

impl AppearanceWatcher {
    /// Watches the standard appearance path.
    #[must_use]
    pub fn new() -> Self {
        Self::at(appearance_path())
    }

    /// Watches `path`, reading it once up front.
    #[must_use]
    pub fn at(path: PathBuf) -> Self {
        let current = read(&path);
        Self {
            stamp: stamp_of(&path),
            current,
            path,
            checked: Instant::now(),
        }
    }

    /// The appearance currently in force.
    #[must_use]
    pub fn current(&self) -> &Appearance {
        &self.current
    }

    /// Re-reads the file if the rate limit elapsed and its metadata changed.
    ///
    /// Returns true when the effective appearance actually changed, so the
    /// caller knows it must re-rasterize chrome even if no window state moved.
    pub fn poll(&mut self) -> bool {
        if self.checked.elapsed() < POLL_INTERVAL {
            return false;
        }
        self.checked = Instant::now();
        self.reload()
    }

    /// Forces an appearance without touching the file, for tests.
    #[cfg(test)]
    pub fn force(&mut self, appearance: Appearance) {
        self.current = appearance;
    }

    /// Metadata check plus re-read, bypassing the rate limit.
    fn reload(&mut self) -> bool {
        let stamp = stamp_of(&self.path);
        if stamp == self.stamp {
            return false;
        }
        self.stamp = stamp;
        let next = read(&self.path);
        if next == self.current {
            return false;
        }
        self.current = next;
        true
    }
}

impl Default for AppearanceWatcher {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_animation_parses_with_a_smooth_default() {
        assert_eq!(
            Appearance::parse("").window_animation,
            WindowAnimation::Smooth
        );
        assert_eq!(
            Appearance::parse("window_animation=bouncy").window_animation,
            WindowAnimation::Bouncy
        );
        assert_eq!(
            Appearance::parse("window_animation = OFF\n").window_animation,
            WindowAnimation::Off
        );
        assert_eq!(
            Appearance::parse("window-animation=smooth").window_animation,
            WindowAnimation::Smooth
        );
        // Unknown spellings keep the default rather than disabling animation.
        assert_eq!(
            Appearance::parse("window_animation=wobble").window_animation,
            WindowAnimation::Smooth
        );
        assert!(WindowAnimation::Smooth.animates());
        assert!(!WindowAnimation::Off.animates());
        assert!(!Appearance::default().reduced_motion);
        assert!(Appearance::parse("reduced_motion=true\n").reduced_motion);
        assert!(Appearance::parse("reduced-motion = yes\n").reduced_motion);
        assert!(!Appearance::parse("reduced_motion=off\n").reduced_motion);
    }

    #[test]
    fn window_shape_and_border_parse_with_unified_defaults() {
        let defaults = Appearance::parse("");
        assert_eq!(defaults.window_shape, WindowShape::Unified);
        assert!(defaults.window_border);
        for (text, shape, border) in [
            (
                "window_shape=unified\nwindow_border=true\n",
                WindowShape::Unified,
                true,
            ),
            (
                "window-shape=native\nwindow-border=false\n",
                WindowShape::Native,
                false,
            ),
            (
                "window_shape=sharp\nwindow_border=0\n",
                WindowShape::Unified,
                false,
            ),
            (
                "window_shape = SHARP\nwindow_border=1\n",
                WindowShape::Unified,
                true,
            ),
            (
                "window_shape=round\nwindow_border=maybe\n",
                WindowShape::Unified,
                true,
            ),
        ] {
            let appearance = Appearance::parse(text);
            assert_eq!(appearance.window_shape, shape, "{text:?}");
            assert_eq!(appearance.window_border, border, "{text:?}");
        }
        assert_eq!(WindowShape::parse("native"), Some(WindowShape::Native));
        assert_eq!(WindowShape::parse("sharp"), Some(WindowShape::Unified));
        assert_eq!(WindowShape::parse("nope"), None);
    }

    #[test]
    fn surface_keys_and_opacity_clamp_are_read() {
        let appearance = Appearance::parse(
            "surface_mode=transparent\ntinted_surfaces=true\nglass_opacity=99\naccent=#e11d48\n",
        );
        assert_eq!(appearance.surface_mode, SurfaceMode::Transparent);
        assert!(appearance.tinted_surfaces);
        assert_eq!(appearance.glass_opacity, GLASS_OPACITY_MAX);
        assert_eq!(appearance.accent, Rgb::from_rgb(0xe1, 0x1d, 0x48));
        assert_eq!(
            Appearance::parse("glass_opacity=1").glass_opacity,
            GLASS_OPACITY_MIN
        );
        assert_eq!(SurfaceMode::parse("solid"), Some(SurfaceMode::Solid));
        assert_eq!(
            SurfaceMode::parse("blur"),
            Some(SurfaceMode::Transparent),
            "the retired spelling still opens the desktop"
        );
        assert_eq!(SurfaceMode::parse("nope"), None);
    }

    #[test]
    fn legacy_blur_key_is_ignored_and_parses_as_transparent() {
        let appearance = Appearance::parse("surface_mode=blur\nblur_power=3\nglass_opacity=60\n");
        assert_eq!(appearance.surface_mode, SurfaceMode::Transparent);
        assert_eq!(appearance.glass_opacity, 60);
    }

    #[test]
    fn tinted_tokens_borrow_the_accent_hue() {
        let untinted = Appearance::default().tokens();
        let tinted = Appearance {
            accent: Rgb::from_rgb(0xe1, 0x1d, 0x48),
            tinted_surfaces: true,
            ..Appearance::default()
        }
        .tokens();
        assert_ne!(
            tinted.border, untinted.border,
            "tinting must change the border token"
        );
        assert_ne!(tinted.hover, untinted.hover);
        // A red accent tints the dark neutrals warm: red leads the channels.
        assert!(
            tinted.border[0] > tinted.border[2],
            "tinted border keeps the accent hue: {tinted:?}"
        );
        // Text stays neutral so contrast survives any accent.
        assert_eq!(tinted.text, untinted.text);
        assert_eq!(tinted.text_muted, untinted.text_muted);
        // The chrome tint follows the accent too.
        let glass = Appearance {
            accent: Rgb::from_rgb(0xe1, 0x1d, 0x48),
            tinted_surfaces: true,
            ..Appearance::default()
        };
        assert_eq!(&glass.glass_rgb()[..], &glass.tokens().chrome[..3]);
    }

    #[test]
    fn surface_mode_decides_the_chrome_alpha() {
        let transparent = Appearance::default().tokens();
        assert_eq!(
            transparent.chrome[3], 143,
            "transparent is 12% airier than the slider"
        );
        assert_eq!(Appearance::default().surface_mode, SurfaceMode::Transparent);
        let solid = Appearance {
            surface_mode: SurfaceMode::Solid,
            ..Appearance::default()
        }
        .tokens();
        assert_eq!(solid.chrome[3], 255, "solid chrome is opaque");
        // Every mode paints an opaque hairline frame.
        for tokens in [transparent, solid] {
            assert_eq!(tokens.border[3], 255);
        }
        // The slider moves the chrome but never past the glass limits.
        let low = Appearance {
            glass_opacity: 1,
            ..Appearance::default()
        };
        assert!((low.chrome_alpha() - 0.20).abs() < f64::EPSILON);
        let high = Appearance {
            glass_opacity: 255,
            ..Appearance::default()
        };
        assert!((high.chrome_alpha() - 0.83).abs() < 0.005);
        assert!((Appearance::default().chrome_alpha() - 0.56).abs() < 0.005);
    }

    #[test]
    fn watcher_reloads_only_when_the_file_changed() {
        let path = std::env::temp_dir().join(format!(
            "delima-appearance-watch-{}-{}.conf",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::write(&path, "color_scheme=light\n").expect("write appearance");
        let mut watcher = AppearanceWatcher::at(path.clone());
        assert!(!watcher.current().dark);
        // Unchanged metadata: no read, no change.
        assert!(!watcher.reload());
        // A rewrite with a newer mtime is noticed without re-reading.
        std::fs::write(&path, "color_scheme=light\naccent=#e11d48\n").expect("rewrite appearance");
        assert!(watcher.reload(), "a rewritten file must invalidate");
        assert_eq!(watcher.current().accent, Rgb::from_rgb(0xe1, 0x1d, 0x48));
        assert!(!watcher.reload(), "a second poll is a no-op");
        // Deleting the file falls back to the defaults once.
        std::fs::remove_file(&path).expect("remove appearance");
        assert!(watcher.reload());
        assert_eq!(*watcher.current(), Appearance::default());
        assert!(!watcher.reload());
    }

    #[test]
    fn poll_is_rate_limited() {
        let path = std::env::temp_dir().join(format!(
            "delima-appearance-rate-{}.conf",
            std::process::id()
        ));
        std::fs::write(&path, "color_scheme=light\n").expect("write appearance");
        let mut watcher = AppearanceWatcher::at(path.clone());
        std::fs::write(&path, "color_scheme=dark\n").expect("rewrite appearance");
        assert!(!watcher.poll(), "the first poll is inside the interval");
        let _ = std::fs::remove_file(path);
    }
}
