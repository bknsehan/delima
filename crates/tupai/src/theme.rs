//! Theme manager: owns the Tupai CSS provider, the palette decision and the
//! desktop-wide appearance file shared with `delima-shell`.
//!
//! Appearance is a small key/value file (`accent`, `surface_mode`,
//! `color_scheme`). Every Tupai process watches it with a GIO file monitor, so
//! changing the accent or chrome mode anywhere updates every app live without
//! polling.

use std::cell::{Cell, RefCell};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::time::SystemTime;

use gtk::prelude::*;
use gtk::{CssProvider, gdk, gdk_pixbuf, gio};

use crate::css;

/// Colour treatment for symbolic controls and Tupaicons application tiles.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum IconStyle {
    Monochrome,
    Accent,
    #[default]
    Adaptive,
    Gradient,
}

impl IconStyle {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Monochrome => "monochrome",
            Self::Accent => "accent",
            Self::Adaptive => "adaptive",
            Self::Gradient => "gradient",
        }
    }
}

/// Background treatment for Tupaicons application icons.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum IconBackground {
    #[default]
    FollowStyle,
    Monochrome,
    Accent,
    Gradient,
}

impl IconBackground {
    fn as_str(self) -> &'static str {
        match self {
            Self::FollowStyle => "follow-style",
            Self::Monochrome => "monochrome",
            Self::Accent => "accent",
            Self::Gradient => "gradient",
        }
    }

    fn parse(value: &str) -> Self {
        match value {
            "monochrome" => Self::Monochrome,
            "accent" => Self::Accent,
            "gradient" => Self::Gradient,
            _ => Self::FollowStyle,
        }
    }
}

/// Preferred color scheme.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ColorScheme {
    /// Light palette.
    Light,
    /// Dark palette.
    Dark,
    /// Follow the desktop's `org.gnome.desktop.interface color-scheme` key.
    #[default]
    System,
}

impl ColorScheme {
    /// Stable spelling used by the appearance file.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Light => "light",
            Self::Dark => "dark",
            Self::System => "system",
        }
    }

    /// Parses the spelling used by the appearance file.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "light" => Some(Self::Light),
            "dark" => Some(Self::Dark),
            "system" => Some(Self::System),
            _ => None,
        }
    }
}

/// Parses the `true`/`false`/`1`/`0`/`on`/`off` spellings used by the
/// appearance file.
fn parse_bool(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "on" | "yes" => Some(true),
        "false" | "0" | "off" | "no" => Some(false),
        _ => None,
    }
}

/// Default sound theme name: the bundled Sleepy Fox set.
pub const DEFAULT_SOUND_THEME: &str = "sleepy-fox";

/// Default desktop icon theme: the bundled Tupaicons set.
pub const DEFAULT_ICON_THEME: &str = "tupaicons";

/// Default UI font family.
pub const DEFAULT_UI_FONT_FAMILY: &str = "Inter";

/// Default UI font size in points.
pub const DEFAULT_UI_FONT_SIZE: u8 = 10;

/// Normalizes a `ui_font_family` value.
///
/// An empty or whitespace-only value falls back to [`DEFAULT_UI_FONT_FAMILY`].
/// The name goes straight into `gtk-font-name`, so a newline (or any other
/// control character) could corrupt the line-oriented appearance file and is
/// rejected as well. An unknown family is left alone: Pango and GTK fall back
/// gracefully when the font is not installed.
fn sanitize_ui_font_family(value: &str) -> String {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.chars().any(|character| character.is_control()) {
        return DEFAULT_UI_FONT_FAMILY.to_string();
    }
    trimmed.to_string()
}

/// Normalizes an `icon_theme` value.
///
/// The name becomes a directory segment under the icon search path, so an
/// empty value or a path fragment falls back to [`DEFAULT_ICON_THEME`].
fn sanitize_icon_theme(value: &str) -> String {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.contains(['/', '\\']) || trimmed == "." || trimmed == ".." {
        return DEFAULT_ICON_THEME.to_string();
    }
    trimmed.to_string()
}

/// Normalizes a `sound_theme` value.
///
/// An empty or whitespace-only value, or one that would escape the sound
/// directory (`/`, `\`, `.`, `..`), falls back to [`DEFAULT_SOUND_THEME`]: the
/// name becomes a path segment in `delima-system`, so it must never be able to
/// leave `sounds/`.
fn sanitize_sound_theme(value: &str) -> String {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.contains(['/', '\\']) || trimmed == "." || trimmed == ".." {
        return DEFAULT_SOUND_THEME.to_string();
    }
    trimmed.to_string()
}

/// Bottom panel height presets.
///
/// Lives here because the panel height is part of the desktop appearance and
/// has to travel through `appearance.conf` to every process that draws chrome.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PanelSize {
    /// 34 px.
    Compact,
    /// 38 px (default).
    #[default]
    Standard,
    /// 46 px.
    Large,
}

impl PanelSize {
    /// Selector order used by Quick Settings and `delima-settings`.
    pub const ALL: [Self; 3] = [Self::Compact, Self::Standard, Self::Large];

    /// Panel height in logical pixels.
    pub fn height(self) -> i32 {
        match self {
            Self::Compact => 34,
            Self::Standard => 38,
            Self::Large => 46,
        }
    }

    /// CSS class carrying the preset's chrome metrics.
    pub fn css_class(self) -> &'static str {
        match self {
            Self::Compact => "tupai-panel-compact",
            Self::Standard => "tupai-panel-standard",
            Self::Large => "tupai-panel-large",
        }
    }

    /// Human label.
    pub fn label(self) -> &'static str {
        match self {
            Self::Compact => "Compact",
            Self::Standard => "Standard",
            Self::Large => "Large",
        }
    }

    /// Pinned launcher icon size that fits the panel height.
    pub fn icon_size(self) -> i32 {
        match self {
            Self::Compact => 20,
            Self::Standard => 22,
            Self::Large => 26,
        }
    }

    /// Stable spelling used by the appearance file.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Compact => "compact",
            Self::Standard => "standard",
            Self::Large => "large",
        }
    }

    /// Parses the spelling used by the appearance file.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "compact" => Some(Self::Compact),
            "standard" => Some(Self::Standard),
            "large" => Some(Self::Large),
            _ => None,
        }
    }
}

/// Chrome treatment shared by Tupai windows and the Delima shell.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SurfaceMode {
    /// Translucent chrome; the desktop reads through.
    #[default]
    Transparent,
    /// Fully opaque chrome.
    Solid,
}

impl SurfaceMode {
    /// Selector order used by Quick Settings and the showcase.
    pub const ALL: [Self; 2] = [Self::Transparent, Self::Solid];

    /// Human label.
    pub fn label(self) -> &'static str {
        match self {
            Self::Transparent => "Transparent",
            Self::Solid => "Solid",
        }
    }

    /// CSS class carried by shell surfaces for this mode.
    pub fn css_class(self) -> &'static str {
        match self {
            Self::Transparent => "tupai-matte-glass",
            Self::Solid => "tupai-solid-surface",
        }
    }

    /// Whether chrome keeps a translucent tint.
    pub fn translucent(self) -> bool {
        !matches!(self, Self::Solid)
    }

    /// Stable spelling used by the appearance file.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Transparent => "transparent",
            Self::Solid => "solid",
        }
    }

    /// Parses the spelling used by the appearance file.
    ///
    /// The retired `blur` spelling from older configs still parses, mapping to
    /// [`Self::Transparent`] so an upgrade never fails on an existing file.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "blur" | "transparent" => Some(Self::Transparent),
            "solid" => Some(Self::Solid),
            _ => None,
        }
    }

    fn index(self) -> u8 {
        match self {
            Self::Transparent => 0,
            Self::Solid => 1,
        }
    }

    fn from_index(index: u8) -> Self {
        match index {
            1 => Self::Solid,
            _ => Self::Transparent,
        }
    }
}

/// Window open/close animation style, shared with `delima-compositor`.
///
/// The compositor owns the animation curves; this enum only carries the choice
/// through `appearance.conf` so the settings window and the compositor agree on
/// one spelling.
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
    /// Selector order used by `delima-settings`.
    pub const ALL: [Self; 3] = [Self::Smooth, Self::Bouncy, Self::Off];

    /// Human label.
    pub fn label(self) -> &'static str {
        match self {
            Self::Smooth => "Smooth",
            Self::Bouncy => "Bouncy",
            Self::Off => "Off",
        }
    }

    /// One-line description shown under the radio.
    pub fn description(self) -> &'static str {
        match self {
            Self::Smooth => "Short ease in and out, no overshoot.",
            Self::Bouncy => "Springs slightly past the target, then settles.",
            Self::Off => "Windows appear and disappear instantly.",
        }
    }

    /// Whether this style animates at all.
    pub fn animates(self) -> bool {
        !matches!(self, Self::Off)
    }

    /// Stable spelling used by the appearance file.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Smooth => "smooth",
            Self::Bouncy => "bouncy",
            Self::Off => "off",
        }
    }

    /// Parses the spelling used by the appearance file.
    ///
    /// Unknown values yield `None`, so a typo keeps the previous style instead
    /// of silently disabling animation.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "smooth" => Some(Self::Smooth),
            "bouncy" => Some(Self::Bouncy),
            "off" => Some(Self::Off),
            _ => None,
        }
    }
}

/// Window silhouette policy shared with `delima-compositor`.
///
/// The compositor owns the GPU clip and hairline border; this enum only
/// carries the choice through `appearance.conf` so every process agrees on one
/// spelling.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum WindowShape {
    /// Clip managed floating windows to DELIMA's 8px rounded frame.
    #[default]
    Unified,
    /// Leave window corners and edges to the application/CSD.
    Native,
    /// Clip managed windows to crisp 0px square corners.
    Sharp,
}

impl WindowShape {
    /// Selector order used by `delima-settings`.
    pub const ALL: [Self; 3] = [Self::Unified, Self::Native, Self::Sharp];

    /// Human label.
    pub fn label(self) -> &'static str {
        match self {
            Self::Unified => "Unified",
            Self::Native => "Native",
            Self::Sharp => "Sharp",
        }
    }

    /// One-line description shown under the choice.
    pub fn description(self) -> &'static str {
        match self {
            Self::Unified => "Consistent 8px frame and border across all apps",
            Self::Native => "Let applications draw their own window edges",
            Self::Sharp => "Crisp 0px square frame on managed windows",
        }
    }

    /// Whether the compositor should leave windows unclipped.
    pub fn is_native(self) -> bool {
        matches!(self, Self::Native)
    }

    /// Stable spelling used by the appearance file.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unified => "unified",
            Self::Native => "native",
            Self::Sharp => "sharp",
        }
    }

    /// Parses the spelling used by the appearance file.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "unified" => Some(Self::Unified),
            "native" => Some(Self::Native),
            "sharp" => Some(Self::Sharp),
            _ => None,
        }
    }
}

/// One opaque RGB accent color.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AccentColor {
    /// Red channel.
    pub r: u8,
    /// Green channel.
    pub g: u8,
    /// Blue channel.
    pub b: u8,
}

impl AccentColor {
    /// Ocean blue, the default accent.
    pub const OCEAN: Self = Self::from_rgb(0x2f, 0x6b, 0xed);
    /// Delima red.
    pub const DELIMA: Self = Self::from_rgb(0xe1, 0x1d, 0x48);
    /// Violet.
    pub const VIOLET: Self = Self::from_rgb(0x7c, 0x3a, 0xed);
    /// Emerald.
    pub const EMERALD: Self = Self::from_rgb(0x10, 0xb9, 0x81);
    /// Amber.
    pub const AMBER: Self = Self::from_rgb(0xf5, 0x9e, 0x0b);
    /// Rose.
    pub const ROSE: Self = Self::from_rgb(0xf4, 0x3f, 0x5e);

    /// Curated presets offered before the free-form hex field.
    pub const PRESETS: [(&'static str, Self); 6] = [
        ("Ocean", Self::OCEAN),
        ("Delima", Self::DELIMA),
        ("Violet", Self::VIOLET),
        ("Emerald", Self::EMERALD),
        ("Amber", Self::AMBER),
        ("Rose", Self::ROSE),
    ];

    /// Builds a color from its channels.
    pub const fn from_rgb(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }

    /// Parses `#RRGGBB` or `#RGB`, case-insensitively.
    ///
    /// No palette restriction: any 24-bit color is accepted.
    pub fn from_hex(value: &str) -> Option<Self> {
        let hex = value.trim().strip_prefix('#').unwrap_or(value.trim());
        match hex.len() {
            3 => {
                let mut digits = hex.chars();
                let r = digits.next()?.to_digit(16)?;
                let g = digits.next()?.to_digit(16)?;
                let b = digits.next()?.to_digit(16)?;
                Some(Self::from_rgb(
                    (r * 17) as u8,
                    (g * 17) as u8,
                    (b * 17) as u8,
                ))
            }
            6 => {
                let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
                let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
                let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
                Some(Self::from_rgb(r, g, b))
            }
            _ => None,
        }
    }

    /// `#rrggbb` spelling used in CSS and the appearance file.
    pub fn to_hex(self) -> String {
        format!("#{:02x}{:02x}{:02x}", self.r, self.g, self.b)
    }

    /// WCAG 2.1 relative luminance (`0.0..=1.0`).
    pub fn relative_luminance(self) -> f64 {
        let linear = |channel: u8| {
            let value = f64::from(channel) / 255.0;
            if value <= 0.040_45 {
                value / 12.92
            } else {
                ((value + 0.055) / 1.055).powf(2.4)
            }
        };
        0.212_6 * linear(self.r) + 0.715_2 * linear(self.g) + 0.072_2 * linear(self.b)
    }

    /// WCAG contrast ratio against another opaque color.
    pub fn contrast_with(self, other: Self) -> f64 {
        let a = self.relative_luminance();
        let b = other.relative_luminance();
        let (light, dark) = if a >= b { (a, b) } else { (b, a) };
        (light + 0.05) / (dark + 0.05)
    }

    /// Legible foreground for text/icons drawn on this accent.
    ///
    /// Picks whichever of white and near-black has the higher WCAG contrast
    /// ratio, so every custom hex keeps its labels readable.
    pub fn on_accent(self) -> &'static str {
        let white = self.contrast_with(Self::from_rgb(0xff, 0xff, 0xff));
        let ink = self.contrast_with(Self::from_rgb(0x11, 0x13, 0x17));
        if white >= ink { "#ffffff" } else { "#111317" }
    }

    /// Hover shade: lifted on dark chrome, deepened on light chrome.
    pub fn hover(self, dark: bool) -> Self {
        if dark {
            self.lighten(0.10)
        } else {
            self.darken(0.08)
        }
    }

    /// Pressed/active shade.
    pub fn active(self, dark: bool) -> Self {
        if dark {
            self.lighten(0.18)
        } else {
            self.darken(0.16)
        }
    }

    /// Translucent tint for selected rows and soft fills.
    pub fn soft(self) -> String {
        format!("alpha({}, 0.18)", self.to_hex())
    }

    /// Hue in degrees, saturation and lightness in `0.0..=1.0`.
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

    /// Hue in degrees, saturation and value in `0.0..=1.0`.
    ///
    /// The color wheel works in HSV rather than HSL: its ring is the hue and
    /// its inner square spans saturation horizontally and value vertically.
    pub fn to_hsv(self) -> (f64, f64, f64) {
        let r = f64::from(self.r) / 255.0;
        let g = f64::from(self.g) / 255.0;
        let b = f64::from(self.b) / 255.0;
        let max = r.max(g).max(b);
        let min = r.min(g).min(b);
        let delta = max - min;
        let value = max;
        if delta.abs() < f64::EPSILON {
            return (0.0, 0.0, value);
        }
        let saturation = delta / max;
        let hue = if max == r {
            (g - b) / delta + if g < b { 6.0 } else { 0.0 }
        } else if max == g {
            (b - r) / delta + 2.0
        } else {
            (r - g) / delta + 4.0
        };
        (hue * 60.0, saturation, value)
    }

    /// Builds a color from hue in degrees, saturation and value.
    ///
    /// The inverse of [`AccentColor::to_hsv`]; inputs are clamped, so a drag
    /// that leaves the wheel can never produce an out-of-range channel.
    pub fn from_hsv(hue: f64, saturation: f64, value: f64) -> Self {
        let hue = hue.rem_euclid(360.0);
        let saturation = saturation.clamp(0.0, 1.0);
        let value = value.clamp(0.0, 1.0);
        let chroma = value * saturation;
        let sector = hue / 60.0;
        let x = chroma * (1.0 - (sector % 2.0 - 1.0).abs());
        let (r, g, b) = match sector as u32 {
            0 => (chroma, x, 0.0),
            1 => (x, chroma, 0.0),
            2 => (0.0, chroma, x),
            3 => (0.0, x, chroma),
            4 => (x, 0.0, chroma),
            _ => (chroma, 0.0, x),
        };
        let m = value - chroma;
        let channel = |value: f64| ((value + m) * 255.0).round().clamp(0.0, 255.0) as u8;
        Self::from_rgb(channel(r), channel(g), channel(b))
    }

    /// Hue used for Material-style surface tinting.
    ///
    /// Achromatic accents (pure grays) fall back to a cool neutral hue so the
    /// surfaces stay quiet instead of jumping to red at hue zero.
    pub fn tint_hue(self) -> f64 {
        let (hue, saturation, _) = self.to_hsl();
        if saturation < 0.02 { 220.0 } else { hue }
    }

    /// A calibrated low-chroma surface tone derived from the accent.
    ///
    /// Saturation is passed explicitly per token; callers keep it restrained
    /// (well under 0.30) so text contrast survives any accent hue.
    pub fn tinted_tone(self, saturation: f64, lightness: f64) -> Self {
        Self::from_hsl(self.tint_hue(), saturation, lightness)
    }

    fn icon_gradient_hues(self) -> [Self; 2] {
        let (_, saturation, lightness) = self.to_hsl();
        [-120.0, 64.0].map(|offset| {
            Self::from_hsl(
                self.tint_hue() + offset,
                saturation.clamp(0.50, 0.74),
                lightness.clamp(0.43, 0.59),
            )
        })
    }

    /// A readable accent stroke against the neutral app tile.
    pub(crate) fn icon_stroke(self) -> Self {
        let background = Self::from_rgb(0x20, 0x20, 0x20);
        (0..=20)
            .map(|step| self.lighten(f64::from(step) / 20.0))
            .find(|color| color.contrast_with(background) >= 4.5)
            .unwrap_or(Self::from_rgb(255, 255, 255))
    }

    /// Stroke colors with enough contrast against the neutral app tile.
    pub(crate) fn icon_gradient(self) -> (Self, [Self; 2]) {
        let base = self.icon_stroke();
        let sides = self.icon_gradient_hues().map(|color| color.mix(base, 0.22).icon_stroke());
        (base, sides)
    }

    /// Supporting background colors that keep the same light or dark glyph readable.
    pub(crate) fn icon_background_gradient(self) -> [Self; 2] {
        let ink = Self::from_hex(self.on_accent()).expect("on_accent returns a hex color");
        self.icon_gradient_hues().map(|color| {
            [0.82, 0.64, 0.46, 0.28, 0.10]
                .into_iter()
                .map(|amount| self.mix(color, amount))
                .find(|color| ink.contrast_with(*color) >= 4.0)
                .unwrap_or(self)
        })
    }

    fn lighten(self, amount: f64) -> Self {
        self.mix(Self::from_rgb(0xff, 0xff, 0xff), amount)
    }

    fn darken(self, amount: f64) -> Self {
        self.mix(Self::from_rgb(0x00, 0x00, 0x00), amount)
    }

    fn mix(self, target: Self, amount: f64) -> Self {
        let blend = |from: u8, to: u8| {
            let from = f64::from(from);
            let to = f64::from(to);
            (from + (to - from) * amount.clamp(0.0, 1.0)).round() as u8
        };
        Self::from_rgb(
            blend(self.r, target.r),
            blend(self.g, target.g),
            blend(self.b, target.b),
        )
    }
}

/// Edge of the tiny downscaled grid used for wallpaper tone sampling.
const TONE_GRID: i32 = 32;
/// Highest saturation a sampled wallpaper tone keeps after filtering.
///
/// The value is deliberately muted: wallpaper chrome should read as a quiet
/// ambient wash, never as a saturated accent.
const MAX_WALLPAPER_SATURATION: f64 = 0.30;
/// Lowest luminance kept in a sampled tone; a black backdrop still carries a
/// usable ambient level instead of collapsing to pure black.
const MIN_WALLPAPER_LUMINANCE: f64 = 0.12;
/// Highest luminance kept in a sampled tone.
const MAX_WALLPAPER_LUMINANCE: f64 = 0.88;
/// Number of hue bins used to pick the dominant ambient hue.
const HUE_BINS: usize = 24;
/// Pixels below this alpha are ignored while sampling.
const MIN_TONE_ALPHA: u8 = 16;

/// The ambient color sampled from a desktop wallpaper.
///
/// Stored as quantized integers so the palette cache and `Applied` comparison
/// stay deterministic (`f64` equality would be fragile).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct WallpaperTone {
    /// Dominant hue in degrees (`0..=359`).
    pub hue: u16,
    /// Filtered, muted saturation in percent (`0..=100`).
    pub saturation: u8,
    /// Filtered luminance in percent (`0..=100`).
    pub luminance: u8,
}

impl WallpaperTone {
    pub(crate) fn hue_degrees(self) -> f64 {
        f64::from(self.hue % 360)
    }

    pub(crate) fn saturation_fraction(self) -> f64 {
        f64::from(self.saturation) / 100.0
    }

    pub(crate) fn luminance_fraction(self) -> f64 {
        f64::from(self.luminance) / 100.0
    }
}

/// Filters a tiny pixel grid into a muted ambient tone.
///
/// Fully transparent pixels are skipped; every opaque pixel contributes to the
/// average saturation/luminance, while the dominant hue is selected by a
/// chroma-weighted circular histogram so complementary colors do not average
/// into a muddy third hue.
fn sample_pixel_tone(
    data: &[u8],
    width: usize,
    height: usize,
    rowstride: usize,
    channels: usize,
) -> Option<WallpaperTone> {
    if width == 0 || height == 0 || (channels != 3 && channels != 4) {
        return None;
    }
    if rowstride < width.saturating_mul(channels) {
        return None;
    }
    let last_row = (height - 1).checked_mul(rowstride)?;
    let minimum_len = last_row.checked_add(width.checked_mul(channels)?)?;
    if data.len() < minimum_len {
        return None;
    }

    let mut total_weight = 0.0;
    let mut saturation_sum = 0.0;
    let mut luminance_sum = 0.0;
    let mut bin_weights = [0.0_f64; HUE_BINS];
    let mut bin_sin = [0.0_f64; HUE_BINS];
    let mut bin_cos = [0.0_f64; HUE_BINS];

    for y in 0..height {
        let row = y * rowstride;
        for x in 0..width {
            let offset = row + x * channels;
            let (red, green, blue, alpha) = if channels == 4 {
                (
                    data[offset],
                    data[offset + 1],
                    data[offset + 2],
                    data[offset + 3],
                )
            } else {
                (data[offset], data[offset + 1], data[offset + 2], 255)
            };
            if alpha < MIN_TONE_ALPHA {
                continue;
            }
            let weight = f64::from(alpha) / 255.0;
            let (hue, saturation, lightness) = AccentColor::from_rgb(red, green, blue).to_hsl();
            total_weight += weight;
            saturation_sum += saturation * weight;
            luminance_sum += lightness * weight;
            if saturation > 0.02 {
                let bin = ((hue / 360.0) * HUE_BINS as f64).floor() as usize % HUE_BINS;
                let chroma = saturation * saturation * weight;
                let radians = hue.to_radians();
                bin_weights[bin] += chroma;
                bin_sin[bin] += radians.sin() * chroma;
                bin_cos[bin] += radians.cos() * chroma;
            }
        }
    }
    if total_weight <= f64::EPSILON {
        return None;
    }

    let mut winner = 0;
    for bin in 1..HUE_BINS {
        if bin_weights[bin] > bin_weights[winner] {
            winner = bin;
        }
    }
    let hue = if bin_weights[winner] > f64::EPSILON {
        bin_sin[winner]
            .atan2(bin_cos[winner])
            .to_degrees()
            .rem_euclid(360.0)
    } else {
        0.0
    };
    let saturation = (saturation_sum / total_weight).clamp(0.0, MAX_WALLPAPER_SATURATION);
    let luminance =
        (luminance_sum / total_weight).clamp(MIN_WALLPAPER_LUMINANCE, MAX_WALLPAPER_LUMINANCE);
    Some(WallpaperTone {
        hue: (hue.round() as u16) % 360,
        saturation: (saturation * 100.0).round().clamp(0.0, 100.0) as u8,
        luminance: (luminance * 100.0).round().clamp(0.0, 100.0) as u8,
    })
}

/// Samples a downscaled `Pixbuf` without touching the file again.
fn sample_pixbuf_tone(pixbuf: &gdk_pixbuf::Pixbuf) -> Option<WallpaperTone> {
    if pixbuf.bits_per_sample() != 8 {
        return None;
    }
    let channels = usize::try_from(pixbuf.n_channels()).ok()?;
    if channels != 3 && channels != 4 {
        return None;
    }
    let width = usize::try_from(pixbuf.width()).ok()?;
    let height = usize::try_from(pixbuf.height()).ok()?;
    let rowstride = usize::try_from(pixbuf.rowstride()).ok()?;
    let bytes = pixbuf.read_pixel_bytes();
    sample_pixel_tone(bytes.as_ref(), width, height, rowstride, channels)
}

/// Synchronous file sampler used by tests and pure verification.
#[cfg(test)]
fn sample_wallpaper_file(path: &Path) -> Option<WallpaperTone> {
    gdk_pixbuf::Pixbuf::from_file_at_scale(path, TONE_GRID, TONE_GRID, true)
        .ok()
        .and_then(|pixbuf| sample_pixbuf_tone(&pixbuf))
}

/// Cache identity for a sampled wallpaper tone.
///
/// The effective dark state stands in for the resolved color scheme: the
/// sampler output itself does not depend on it, but the palette that consumes
/// it does.
#[derive(Clone, Debug, Eq, PartialEq)]
struct ToneKey {
    path: PathBuf,
    mtime: SystemTime,
    dark: bool,
}

/// Effect used when switching desktop backgrounds.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum WallpaperTransition {
    None,
    #[default]
    Crossfade,
    SlideLeft,
    SlideUp,
}

impl WallpaperTransition {
    pub const ALL: [Self; 4] = [Self::None, Self::Crossfade, Self::SlideLeft, Self::SlideUp];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Crossfade => "crossfade",
            Self::SlideLeft => "slide-left",
            Self::SlideUp => "slide-up",
        }
    }
}

/// The desktop-wide appearance persisted in `appearance.conf`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Appearance {
    /// Primary accent color.
    pub accent: AccentColor,
    /// Chrome treatment.
    pub surface_mode: SurfaceMode,
    /// Light/dark preference.
    pub color_scheme: ColorScheme,
    /// Material-style tinted neutrals derived from [`Self::accent`].
    pub tinted_surfaces: bool,
    /// Desktop backdrop image, `None` for the built-in gradient.
    pub wallpaper: Option<PathBuf>,
    /// Tint opaque Solid chrome from the wallpaper's ambient tone (Mica-style).
    ///
    /// Off by default: Solid chrome stays clean neutral (or follows the accent
    /// with [`Self::tinted_surfaces`]). The two Solid tint sources are mutually
    /// exclusive, so this is only honoured while `tinted_surfaces` is off.
    pub wallpaper_tint: bool,
    pub desktop_icons_enabled: bool,
    pub wallpaper_transition: WallpaperTransition,
    /// Zero leaves advancement under manual control.
    pub wallpaper_interval_secs: u32,
    /// Ordered images. The primary wallpaper remains independently readable.
    pub wallpaper_playlist: Vec<PathBuf>,
    /// Bottom panel height preset.
    pub panel_size: PanelSize,
    /// Explicit panel height in logical pixels; `None` follows [`Self::panel_size`].
    ///
    /// Individual overrides are optional so an appearance file written before
    /// the sizing controls existed keeps its preset's exact geometry.
    pub panel_height: Option<u8>,
    /// Explicit taskbar icon size in logical pixels; `None` follows the preset.
    pub panel_icon_size: Option<u8>,
    /// Start Sheet tile and icon scale in percent (`80..=150`, `100` default).
    pub launcher_scale: u8,
    /// Translucency of the glass chrome, in percent (`20..=95`).
    pub glass_opacity: u8,
    /// Window open/close animation style.
    pub window_animation: WindowAnimation,
    /// When true, geometry transitions land instantly without extra motion.
    pub reduced_motion: bool,
    /// Whether the compositor shows launch placeholder cards while apps start.
    pub launch_placeholder: bool,
    /// Unified compositor window frame policy.
    pub window_shape: WindowShape,
    /// Whether managed non-fullscreen windows draw a unified 1px hairline.
    pub window_border: bool,
    /// Whether desktop sound cues play at all.
    pub sound_enabled: bool,
    /// Sound theme directory name, e.g. `sleepy-fox`.
    pub sound_theme: String,
    /// Whether `delima-gtk-unity` styles external GTK3/GTK4/Libadwaita apps by
    /// injecting `gtk-{3,4}.0/gtk.css`. Off leaves those files untouched, so
    /// only DELIMA's own Tupai chrome is styled.
    pub gtk_unity: bool,
    /// Whether shell and desktop clocks use 24-hour (`%H:%M`) formatting
    /// instead of 12-hour (`%l:%M %p`).
    pub clock_24h: bool,
    /// Interface font family, e.g. `Inter`.
    pub ui_font_family: String,
    /// Interface font size in points (`8..=18`).
    pub ui_font_size: u8,
    /// Desktop icon theme name, e.g. `tupaicons`.
    pub icon_theme: String,
    pub icon_style: IconStyle,
    pub icon_background: IconBackground,
}

impl Default for Appearance {
    fn default() -> Self {
        Self {
            accent: AccentColor::OCEAN,
            surface_mode: SurfaceMode::Transparent,
            color_scheme: ColorScheme::System,
            tinted_surfaces: false,
            wallpaper: None,
            wallpaper_tint: false,
            desktop_icons_enabled: true,
            wallpaper_transition: WallpaperTransition::Crossfade,
            wallpaper_interval_secs: 0,
            wallpaper_playlist: Vec::new(),
            panel_size: PanelSize::Standard,
            panel_height: None,
            panel_icon_size: None,
            launcher_scale: Self::DEFAULT_LAUNCHER_SCALE,
            glass_opacity: Self::DEFAULT_GLASS_OPACITY,
            window_animation: WindowAnimation::Smooth,
            reduced_motion: false,
            launch_placeholder: true,
            window_shape: WindowShape::Unified,
            window_border: true,
            sound_enabled: true,
            sound_theme: DEFAULT_SOUND_THEME.to_string(),
            gtk_unity: true,
            clock_24h: false,
            ui_font_family: DEFAULT_UI_FONT_FAMILY.to_string(),
            ui_font_size: DEFAULT_UI_FONT_SIZE,
            icon_theme: DEFAULT_ICON_THEME.to_string(),
            icon_style: IconStyle::default(),
            icon_background: IconBackground::default(),
        }
    }
}

impl Appearance {
    /// Skip deleted entries and wrap in playlist order, including manual mode.
    pub fn next_wallpaper(&self) -> Option<PathBuf> {
        let items = &self.wallpaper_playlist;
        let start = items
            .iter()
            .position(|item| Some(item) == self.wallpaper.as_ref())
            .map_or(0, |i| i + 1);
        items[start..]
            .iter()
            .chain(&items[..start])
            .find(|path| Some(*path) != self.wallpaper.as_ref() && path.is_file())
            .cloned()
    }

    /// Default chrome translucency, in percent.
    pub const DEFAULT_GLASS_OPACITY: u8 = 68;
    /// Lowest accepted [`Self::glass_opacity`].
    pub const GLASS_OPACITY_MIN: u8 = 20;
    /// Highest accepted [`Self::glass_opacity`].
    pub const GLASS_OPACITY_MAX: u8 = 95;
    /// Lowest accepted [`Self::ui_font_size`].
    pub const UI_FONT_SIZE_MIN: u8 = 8;
    /// Highest accepted [`Self::ui_font_size`].
    pub const UI_FONT_SIZE_MAX: u8 = 18;
    /// Lowest accepted [`Self::panel_height`] override.
    ///
    /// Never below the Compact bar: the shipped chrome metrics are proven to
    /// fit that height.
    pub const PANEL_HEIGHT_MIN: u8 = 34;
    /// Highest accepted [`Self::panel_height`] override.
    pub const PANEL_HEIGHT_MAX: u8 = 128;
    /// Lowest accepted [`Self::panel_icon_size`] override.
    pub const PANEL_ICON_SIZE_MIN: u8 = 14;
    /// Highest accepted [`Self::panel_icon_size`] override.
    pub const PANEL_ICON_SIZE_MAX: u8 = 64;
    /// Chrome kept above and below a taskbar icon, in logical pixels.
    pub const PANEL_ICON_HEADROOM: u8 = 8;
    /// Shipped [`Self::launcher_scale`].
    pub const DEFAULT_LAUNCHER_SCALE: u8 = 100;
    /// Lowest accepted [`Self::launcher_scale`].
    pub const LAUNCHER_SCALE_MIN: u8 = 80;
    /// Highest accepted [`Self::launcher_scale`].
    pub const LAUNCHER_SCALE_MAX: u8 = 250;

    /// Clamped glass opacity for `percent`.
    #[must_use]
    pub fn clamp_glass_opacity(percent: u8) -> u8 {
        percent.clamp(Self::GLASS_OPACITY_MIN, Self::GLASS_OPACITY_MAX)
    }

    /// Clamped UI font size in points.
    #[must_use]
    pub fn clamp_ui_font_size(size: u8) -> u8 {
        size.clamp(Self::UI_FONT_SIZE_MIN, Self::UI_FONT_SIZE_MAX)
    }

    /// Clamped panel height override.
    #[must_use]
    pub fn clamp_panel_height(height: u8) -> u8 {
        height.clamp(Self::PANEL_HEIGHT_MIN, Self::PANEL_HEIGHT_MAX)
    }

    /// Clamped panel icon size override.
    #[must_use]
    pub fn clamp_panel_icon_size(size: u8) -> u8 {
        size.clamp(Self::PANEL_ICON_SIZE_MIN, Self::PANEL_ICON_SIZE_MAX)
    }

    /// Largest icon that still leaves chrome above and below at `height`.
    #[must_use]
    pub fn max_panel_icon_for_height(height: u8) -> u8 {
        height
            .saturating_sub(Self::PANEL_ICON_HEADROOM)
            .clamp(Self::PANEL_ICON_SIZE_MIN, Self::PANEL_ICON_SIZE_MAX)
    }

    /// Clamped Start Sheet scale.
    #[must_use]
    pub fn clamp_launcher_scale(percent: u8) -> u8 {
        percent.clamp(Self::LAUNCHER_SCALE_MIN, Self::LAUNCHER_SCALE_MAX)
    }

    /// Panel height after applying the override to the preset.
    #[must_use]
    pub fn effective_panel_height(&self) -> i32 {
        self.panel_height
            .map_or_else(|| self.panel_size.height(), |height| i32::from(height))
    }

    /// Taskbar icon size after applying the override to the preset.
    #[must_use]
    pub fn effective_panel_icon_size(&self) -> i32 {
        self.panel_icon_size
            .map_or_else(|| self.panel_size.icon_size(), |size| i32::from(size))
    }

    /// Normalized font family, falling back to [`DEFAULT_UI_FONT_FAMILY`].
    #[must_use]
    pub fn effective_ui_font_family(&self) -> String {
        sanitize_ui_font_family(&self.ui_font_family)
    }

    /// Normalized icon theme name, falling back to [`DEFAULT_ICON_THEME`].
    #[must_use]
    pub fn effective_icon_theme(&self) -> String {
        sanitize_icon_theme(&self.icon_theme)
    }

    /// Pango/GTK `gtk-font-name` value such as `Inter 10`.
    #[must_use]
    pub fn gtk_font_name(&self) -> String {
        format!(
            "{} {}",
            self.effective_ui_font_family(),
            Self::clamp_ui_font_size(self.ui_font_size)
        )
    }

    /// Parses the `key=value` appearance file, keeping defaults for unknown or
    /// missing keys.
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
                "accent" => {
                    if let Some(accent) = AccentColor::from_hex(value) {
                        appearance.accent = accent;
                    }
                }
                "surface_mode" | "surface-mode" => {
                    if let Some(mode) = SurfaceMode::parse(value) {
                        appearance.surface_mode = mode;
                    }
                }
                "color_scheme" | "color-scheme" => {
                    if let Some(scheme) = ColorScheme::parse(value) {
                        appearance.color_scheme = scheme;
                    }
                }
                "tinted_surfaces" | "tinted-surfaces" => {
                    if let Some(enabled) = parse_bool(value) {
                        appearance.tinted_surfaces = enabled;
                    }
                }
                "wallpaper_playlist" if !value.trim().is_empty() => {
                    let path = PathBuf::from(value.trim());
                    if !appearance.wallpaper_playlist.contains(&path) {
                        appearance.wallpaper_playlist.push(path);
                    }
                }
                "wallpaper_interval_secs" => {
                    if let Ok(seconds) = value.trim().parse() {
                        appearance.wallpaper_interval_secs = seconds;
                    }
                }
                "wallpaper_transition" => {
                    if let Some(effect) = WallpaperTransition::ALL
                        .into_iter()
                        .find(|effect| effect.as_str().eq_ignore_ascii_case(value.trim()))
                    {
                        appearance.wallpaper_transition = effect;
                    }
                }
                "desktop_icons_enabled" => {
                    if let Some(enabled) = parse_bool(value) {
                        appearance.desktop_icons_enabled = enabled;
                    }
                }
                "wallpaper" => {
                    let path = value.trim();
                    // An explicit empty value clears the backdrop, which is how
                    // `delima-settings` returns to the built-in gradient.
                    appearance.wallpaper = if path.is_empty() {
                        None
                    } else {
                        Some(PathBuf::from(path))
                    };
                }
                "wallpaper_tint" | "wallpaper-tint" => {
                    if let Some(enabled) = parse_bool(value) {
                        appearance.wallpaper_tint = enabled;
                    }
                }
                "panel_size" | "panel-size" => {
                    if let Some(size) = PanelSize::parse(value) {
                        appearance.panel_size = size;
                    }
                }
                "panel_height" | "panel-height" => {
                    if let Ok(height) = value.trim().parse::<u8>() {
                        appearance.panel_height = Some(Self::clamp_panel_height(height));
                    }
                }
                "panel_icon_size" | "panel-icon-size" => {
                    if let Ok(size) = value.trim().parse::<u8>() {
                        appearance.panel_icon_size = Some(Self::clamp_panel_icon_size(size));
                    }
                }
                "launcher_scale" | "launcher-scale" => {
                    if let Ok(percent) = value.trim().parse::<u8>() {
                        appearance.launcher_scale = Self::clamp_launcher_scale(percent);
                    }
                }
                "glass_opacity" | "glass-opacity" => {
                    if let Ok(percent) = value.trim().parse::<u8>() {
                        appearance.glass_opacity = Self::clamp_glass_opacity(percent);
                    }
                }
                "window_animation" | "window-animation" => {
                    // A typo keeps `smooth` instead of disabling animation.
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
                "sound_enabled" | "sound-enabled" => {
                    if let Some(enabled) = parse_bool(value) {
                        appearance.sound_enabled = enabled;
                    }
                }
                "sound_theme" | "sound-theme" => {
                    appearance.sound_theme = sanitize_sound_theme(value);
                }
                "gtk_unity" | "gtk-unity" => {
                    if let Some(enabled) = parse_bool(value) {
                        appearance.gtk_unity = enabled;
                    }
                }
                "clock_24h" | "clock-24h" => {
                    if let Some(enabled) = parse_bool(value) {
                        appearance.clock_24h = enabled;
                    }
                }
                "ui_font_family" | "ui-font-family" => {
                    appearance.ui_font_family = sanitize_ui_font_family(value);
                }
                "ui_font_size" | "ui-font-size" => {
                    if let Ok(size) = value.trim().parse::<u8>() {
                        appearance.ui_font_size = Self::clamp_ui_font_size(size);
                    }
                }
                "icon_style" | "icon-style" => {
                    appearance.icon_style = match value {
                        "monochrome" => IconStyle::Monochrome,
                        "accent" => IconStyle::Accent,
                        "gradient" => IconStyle::Gradient,
                        _ => IconStyle::Adaptive,
                    };
                }
                "icon_background" | "icon-background" => {
                    appearance.icon_background = IconBackground::parse(value);
                }
                "icon_theme" | "icon-theme" => {
                    appearance.icon_theme = sanitize_icon_theme(value);
                }
                _ => {}
            }
        }
        appearance
    }

    /// Selector order for `delima-settings` without naming the type.
    pub fn window_shapes() -> [WindowShape; 3] {
        WindowShape::ALL
    }

    /// Serializes the appearance file.
    pub fn to_config(&self) -> String {
        let panel_overrides = [
            self.panel_height
                .map(|height| format!("panel_height={}\n", Self::clamp_panel_height(height))),
            self.panel_icon_size.map(|size| {
                format!("panel_icon_size={}\n", Self::clamp_panel_icon_size(size))
            }),
            Some(format!(
                "launcher_scale={}\n",
                Self::clamp_launcher_scale(self.launcher_scale)
            )),
        ]
        .into_iter()
        .flatten()
        .collect::<String>();
        format!(
            "accent={}\nsurface_mode={}\ncolor_scheme={}\ntinted_surfaces={}\nwallpaper={}\n\
             {}wallpaper_interval_secs={}\nwallpaper_transition={}\ndesktop_icons_enabled={}\nwallpaper_tint={}\n\
             panel_size={}\n{}glass_opacity={}\nwindow_animation={}\n\
             reduced_motion={}\nlaunch_placeholder={}\n\
             window_shape={}\nwindow_border={}\n\
             sound_enabled={}\nsound_theme={}\ngtk_unity={}\nclock_24h={}\n\
             ui_font_family={}\nui_font_size={}\nicon_theme={}\nicon_style={}\nicon_background={}\n",
            self.accent.to_hex(),
            self.surface_mode.as_str(),
            self.color_scheme.as_str(),
            self.tinted_surfaces,
            self.wallpaper
                .as_deref()
                .map(|path| path.to_string_lossy().into_owned())
                .unwrap_or_default(),
            self.wallpaper_playlist
                .iter()
                .map(|path| format!("wallpaper_playlist={}\n", path.display()))
                .collect::<String>(),
            self.wallpaper_interval_secs,
            self.wallpaper_transition.as_str(),
            self.desktop_icons_enabled,
            self.wallpaper_tint,
            self.panel_size.as_str(),
            panel_overrides,
            self.glass_opacity,
            self.window_animation.as_str(),
            self.reduced_motion,
            self.launch_placeholder,
            self.window_shape.as_str(),
            self.window_border,
            self.sound_enabled,
            self.sound_theme,
            self.gtk_unity,
            self.clock_24h,
            self.effective_ui_font_family(),
            Self::clamp_ui_font_size(self.ui_font_size),
            self.effective_icon_theme(),
            self.icon_style.as_str(),
            self.icon_background.as_str()
        )
    }
}

/// Path of the shared appearance file.
///
/// `DELIMA_APPEARANCE_FILE` overrides it for tests and verification; otherwise
/// it lives under `$XDG_CONFIG_HOME/delima/appearance.conf`.
pub fn appearance_path() -> PathBuf {
    if let Some(path) = std::env::var_os("DELIMA_APPEARANCE_FILE") {
        return PathBuf::from(path);
    }
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("delima").join("appearance.conf")
}

/// Reads an appearance file, falling back to the defaults when it is absent or
/// unreadable.
///
/// A legacy file may have enabled both Solid tint sources. The accent tint
/// keeps the surfaces, matching the live switches: enabling one clears the
/// other, so the palette must never see both.
pub fn load_appearance(path: &Path) -> Appearance {
    let mut appearance = fs::read_to_string(path)
        .map(|text| Appearance::parse(&text))
        .unwrap_or_default();
    if appearance.tinted_surfaces {
        appearance.wallpaper_tint = false;
    }
    appearance
}

/// Writes an appearance file atomically.
///
/// A unique temporary sibling is renamed over the target, so a watcher can
/// never observe a half-written file.
pub fn save_appearance(path: &Path, appearance: Appearance) -> std::io::Result<()> {
    static SERIAL: AtomicU64 = AtomicU64::new(0);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let serial = SERIAL.fetch_add(1, Ordering::Relaxed);
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "appearance.conf".into());
    let temporary = path.with_file_name(format!(".{name}.{}.{serial}.tmp", std::process::id()));
    {
        let mut file = fs::File::create(&temporary)?;
        file.write_all(appearance.to_config().as_bytes())?;
        file.sync_all()?;
    }
    fs::rename(&temporary, path)?;
    Ok(())
}

/// The mode published by the newest [`ThemeManager`] in this process.
///
/// Window glass publishing uses it without threading the manager through every
/// window.
static CURRENT_SURFACE_MODE: AtomicU8 = AtomicU8::new(0);

/// Chrome mode active in this process.
pub fn current_surface_mode() -> SurfaceMode {
    SurfaceMode::from_index(CURRENT_SURFACE_MODE.load(Ordering::Relaxed))
}

/// A palette observer. Held behind `Rc` so the list can be snapshotted
/// without cloning the closure and without holding a borrow across the call.
type Watcher = Rc<dyn Fn(bool)>;
/// A scheme observer, held for the same reason.
type SchemeWatcher = Rc<dyn Fn(ColorScheme)>;
/// An appearance observer (accent or surface mode changed).
type AppearanceWatcher = Rc<dyn Fn()>;

#[derive(Clone, Debug, Eq, PartialEq)]
struct Applied {
    dark: bool,
    mode: SurfaceMode,
    accent: AccentColor,
    tinted: bool,
    glass_opacity: u8,
    wallpaper_tint: bool,
    wallpaper_tone: Option<WallpaperTone>,
    ui_font_name: String,
    icon_theme: String,
    icon_style: IconStyle,
    icon_background: IconBackground,
}

struct State {
    provider: CssProvider,
    settings: gtk::Settings,
    desktop: Option<gio::Settings>,
    scheme: Cell<ColorScheme>,
    dark: Cell<bool>,
    applied: RefCell<Option<Applied>>,
    mode: Cell<SurfaceMode>,
    glass_opacity: Cell<u8>,
    accent: Cell<AccentColor>,
    tinted: Cell<bool>,
    wallpaper: RefCell<Option<PathBuf>>,
    desktop_icons_enabled: Cell<bool>,
    wallpaper_transition: Cell<WallpaperTransition>,
    wallpaper_interval_secs: Cell<u32>,
    wallpaper_playlist: RefCell<Vec<PathBuf>>,
    /// Whether opaque Solid chrome derives its tone from the wallpaper.
    wallpaper_tint: Cell<bool>,
    /// Single-entry cache keyed by wallpaper path, mtime and effective scheme.
    tone_cache: RefCell<Option<(ToneKey, Option<WallpaperTone>)>>,
    /// Key currently being sampled asynchronously, if any.
    tone_pending: RefCell<Option<ToneKey>>,
    /// Monotonic token that discards results from superseded samples.
    tone_generation: Cell<u64>,
    /// Cancellable for the in-flight async wallpaper read.
    tone_cancellable: RefCell<Option<gio::Cancellable>>,
    panel_size: Cell<PanelSize>,
    panel_height: Cell<Option<u8>>,
    panel_icon_size: Cell<Option<u8>>,
    launcher_scale: Cell<u8>,
    window_animation: Cell<WindowAnimation>,
    reduced_motion: Cell<bool>,
    launch_placeholder: Cell<bool>,
    window_shape: Cell<WindowShape>,
    window_border: Cell<bool>,
    sound_enabled: Cell<bool>,
    sound_theme: RefCell<String>,
    gtk_unity: Cell<bool>,
    clock_24h: Cell<bool>,
    ui_font_family: RefCell<String>,
    ui_font_size: Cell<u8>,
    icon_theme: RefCell<String>,
    icon_style: Cell<IconStyle>,
    icon_background: Cell<IconBackground>,
    path: PathBuf,
    /// Keeps the GIO monitor alive for the lifetime of the theme manager.
    monitor: RefCell<Option<gio::FileMonitor>>,
    watchers: RefCell<Vec<Watcher>>,
    scheme_watchers: RefCell<Vec<SchemeWatcher>>,
    appearance_watchers: RefCell<Vec<AppearanceWatcher>>,
}

/// Installs and updates Tupai's stylesheet on the default GDK display.
///
/// Cheap to clone; every clone shares the same provider, appearance and
/// watchers.
#[derive(Clone)]
pub struct ThemeManager {
    state: Rc<State>,
}

impl ThemeManager {
    /// Installs the Tupai CSS provider at application priority.
    ///
    /// Requires GTK to be initialized ([`gtk::init`] or a `GtkApplication`).
    pub fn install() -> Self {
        Self::install_with_path(appearance_path())
    }

    /// Installs against an explicit appearance file.
    ///
    /// Used by tests and verification to avoid touching the desktop's real
    /// `appearance.conf`.
    pub fn install_with_path(path: PathBuf) -> Self {
        let display = gdk::Display::default().expect("tupai: no default GDK display");
        let provider = CssProvider::new();
        gtk::style_context_add_provider_for_display(
            &display,
            &provider,
            // Above USER (800): `~/.config/gtk-4.0/gtk.css` is loaded at USER
            // priority, and on a DELIMA desktop that file is delima-gtk-unity's
            // external-app stylesheet. Tupai must outrank it for its own chrome.
            gtk::STYLE_PROVIDER_PRIORITY_USER + 10,
        );

        let settings = gtk::Settings::default().expect("tupai: no GtkSettings");
        let desktop = gio::SettingsSchemaSource::default()
            .and_then(|source| source.lookup("org.gnome.desktop.interface", true))
            .map(|_| gio::Settings::new("org.gnome.desktop.interface"));

        let loaded = load_appearance(&path);
        let mode = loaded.surface_mode;
        // Make sure the file exists so the directory monitor has a steady
        // target from the first save on.
        if !path.is_file() {
            let _ = save_appearance(&path, loaded.clone());
        }

        let state = Rc::new(State {
            provider,
            settings,
            desktop,
            scheme: Cell::new(loaded.color_scheme),
            dark: Cell::new(false),
            applied: RefCell::new(None),
            mode: Cell::new(mode),
            glass_opacity: Cell::new(loaded.glass_opacity),
            accent: Cell::new(loaded.accent),
            tinted: Cell::new(loaded.tinted_surfaces),
            wallpaper: RefCell::new(loaded.wallpaper.clone()),
            desktop_icons_enabled: Cell::new(loaded.desktop_icons_enabled),
            wallpaper_transition: Cell::new(loaded.wallpaper_transition),
            wallpaper_interval_secs: Cell::new(loaded.wallpaper_interval_secs),
            wallpaper_playlist: RefCell::new(loaded.wallpaper_playlist.clone()),
            wallpaper_tint: Cell::new(loaded.wallpaper_tint),
            tone_cache: RefCell::new(None),
            tone_pending: RefCell::new(None),
            tone_generation: Cell::new(0),
            tone_cancellable: RefCell::new(None),

            panel_size: Cell::new(loaded.panel_size),
            panel_height: Cell::new(
                loaded
                    .panel_height
                    .map(Appearance::clamp_panel_height),
            ),
            panel_icon_size: Cell::new(
                loaded
                    .panel_icon_size
                    .map(Appearance::clamp_panel_icon_size),
            ),
            launcher_scale: Cell::new(Appearance::clamp_launcher_scale(
                loaded.launcher_scale,
            )),
            window_animation: Cell::new(loaded.window_animation),
            reduced_motion: Cell::new(loaded.reduced_motion),
            launch_placeholder: Cell::new(loaded.launch_placeholder),
            window_shape: Cell::new(loaded.window_shape),
            window_border: Cell::new(loaded.window_border),
            sound_enabled: Cell::new(loaded.sound_enabled),
            sound_theme: RefCell::new(loaded.sound_theme.clone()),
            gtk_unity: Cell::new(loaded.gtk_unity),
            clock_24h: Cell::new(loaded.clock_24h),
            ui_font_family: RefCell::new(loaded.effective_ui_font_family()),
            ui_font_size: Cell::new(Appearance::clamp_ui_font_size(loaded.ui_font_size)),
            icon_theme: RefCell::new(loaded.effective_icon_theme()),
            icon_style: Cell::new(loaded.icon_style),
            icon_background: Cell::new(loaded.icon_background),
            path: path.clone(),
            monitor: RefCell::new(None),
            watchers: RefCell::new(Vec::new()),
            scheme_watchers: RefCell::new(Vec::new()),
            appearance_watchers: RefCell::new(Vec::new()),
        });

        if let Some(desktop) = &state.desktop {
            let state = Rc::downgrade(&state);
            desktop.connect_changed(Some("color-scheme"), move |_, _| {
                if let Some(state) = state.upgrade()
                    && state.scheme.get() == ColorScheme::System
                {
                    ThemeManager { state }.apply();
                }
            });
        }

        // Watch the *directory*, not the file: an atomic save renames a new
        // inode over the target, which a single-file inotify watch stops
        // following in every other process.
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        let watched = gio::File::for_path(&path);
        if let Ok(monitor) = gio::File::for_path(parent).monitor_directory(
            gio::FileMonitorFlags::WATCH_MOVES,
            None::<&gio::Cancellable>,
        ) {
            let weak = Rc::downgrade(&state);
            monitor.connect_changed(move |_, file, other_file, event| {
                // A same-directory rename reports the temporary name in
                // `file` and the appearance file in `other_file`.
                let is_target = file.equal(&watched)
                    || other_file.is_some_and(|other_file| other_file.equal(&watched));
                let relevant = matches!(
                    event,
                    gio::FileMonitorEvent::Changed
                        | gio::FileMonitorEvent::ChangesDoneHint
                        | gio::FileMonitorEvent::Created
                        | gio::FileMonitorEvent::MovedIn
                        | gio::FileMonitorEvent::Renamed
                        | gio::FileMonitorEvent::Moved
                );
                if !is_target || !relevant {
                    return;
                }
                let Some(state) = weak.upgrade() else {
                    return;
                };
                // `Moved`/`Renamed` arrive twice for one atomic save (the
                // temporary sibling leaves, the target appears). Reloading on
                // each is cheap and idempotent; what must never happen is a
                // missed event, so no debounce counter guards this.
                ThemeManager { state }.reload_from_file();
            });
            *state.monitor.borrow_mut() = Some(monitor);
        }

        let manager = Self { state };
        manager.apply();
        manager
    }

    /// Active scheme preference.
    pub fn scheme(&self) -> ColorScheme {
        self.state.scheme.get()
    }

    /// Active chrome treatment.
    pub fn surface_mode(&self) -> SurfaceMode {
        self.state.mode.get()
    }

    /// Active accent color.
    pub fn accent(&self) -> AccentColor {
        self.state.accent.get()
    }

    /// Whether surfaces derive a Material-style tint from the accent.
    pub fn tinted_surfaces(&self) -> bool {
        self.state.tinted.get()
    }

    /// Resolved opaque palette tokens matching the active Tupai stylesheet
    /// (including accent tint and wallpaper tint modes).
    #[must_use]
    pub fn surface_tokens(&self) -> css::SurfaceTokens {
        let wallpaper_tone = self
            .state
            .applied
            .borrow()
            .as_ref()
            .and_then(|applied| applied.wallpaper_tone);
        css::resolve_surface_tokens(
            self.is_dark(),
            self.accent(),
            self.tinted_surfaces(),
            wallpaper_tone,
        )
    }

    /// Path of the shared appearance file.
    pub fn appearance_path(&self) -> &Path {
        &self.state.path
    }

    /// Active desktop backdrop, `None` for the built-in gradient.
    pub fn wallpaper(&self) -> Option<PathBuf> {
        self.state.wallpaper.borrow().clone()
    }

    pub fn wallpaper_playlist(&self) -> Vec<PathBuf> {
        self.state.wallpaper_playlist.borrow().clone()
    }

    pub fn set_wallpaper_playlist(&self, value: Vec<PathBuf>) {
        if *self.state.wallpaper_playlist.borrow() != value {
            *self.state.wallpaper_playlist.borrow_mut() = value.clone();
            self.save_desktop(|config| config.wallpaper_playlist = value);
            self.notify_appearance();
        }
    }

    pub fn wallpaper_interval_secs(&self) -> u32 {
        self.state.wallpaper_interval_secs.get()
    }

    pub fn set_wallpaper_interval_secs(&self, value: u32) {
        if self.state.wallpaper_interval_secs.replace(value) != value {
            self.save_desktop(|config| config.wallpaper_interval_secs = value);
            self.notify_appearance();
        }
    }

    pub fn wallpaper_transition(&self) -> WallpaperTransition {
        self.state.wallpaper_transition.get()
    }

    pub fn set_wallpaper_transition(&self, value: WallpaperTransition) {
        if self.state.wallpaper_transition.replace(value) != value {
            self.save_desktop(|config| config.wallpaper_transition = value);
            self.notify_appearance();
        }
    }

    pub fn desktop_icons_enabled(&self) -> bool {
        self.state.desktop_icons_enabled.get()
    }

    pub fn set_desktop_icons_enabled(&self, value: bool) {
        if self.state.desktop_icons_enabled.replace(value) != value {
            self.save_desktop(|config| config.desktop_icons_enabled = value);
            self.notify_appearance();
        }
    }

    /// Whether opaque Solid chrome derives its tone from the wallpaper.
    pub fn wallpaper_tint(&self) -> bool {
        self.state.wallpaper_tint.get()
    }

    /// Active bottom panel height preset.
    pub fn panel_size(&self) -> PanelSize {
        self.state.panel_size.get()
    }

    /// Panel height in logical pixels, after the preset and any override.
    pub fn panel_height(&self) -> i32 {
        self.state.panel_height.get().map_or_else(
            || self.state.panel_size.get().height(),
            i32::from,
        )
    }

    /// Taskbar icon size in logical pixels, after the preset and any override.
    pub fn panel_icon_size(&self) -> i32 {
        self.state.panel_icon_size.get().map_or_else(
            || self.state.panel_size.get().icon_size(),
            i32::from,
        )
    }

    /// Start Sheet tile and icon scale, in percent.
    pub fn launcher_scale(&self) -> u8 {
        self.state.launcher_scale.get()
    }

    /// Active glass translucency, in percent.
    pub fn glass_opacity(&self) -> u8 {
        self.state.glass_opacity.get()
    }

    /// Active window open/close animation style.
    pub fn window_animation(&self) -> WindowAnimation {
        self.state.window_animation.get()
    }

    /// Whether reduced-motion mode is enabled (disables compositor transitions).
    pub fn reduced_motion(&self) -> bool {
        self.state.reduced_motion.get()
    }

    /// Whether animated launch placeholder cards are shown while apps start.
    pub fn launch_placeholder(&self) -> bool {
        self.state.launch_placeholder.get()
    }

    /// Active compositor window frame policy.
    pub fn window_shape(&self) -> WindowShape {
        self.state.window_shape.get()
    }

    /// Whether managed non-fullscreen windows draw a unified 1px hairline.
    pub fn window_border(&self) -> bool {
        self.state.window_border.get()
    }

    /// Whether desktop sound cues play.
    pub fn sound_enabled(&self) -> bool {
        self.state.sound_enabled.get()
    }

    /// Active sound theme directory name.
    pub fn sound_theme(&self) -> String {
        self.state.sound_theme.borrow().clone()
    }

    /// Whether `delima-gtk-unity` styles external GTK apps.
    pub fn gtk_unity(&self) -> bool {
        self.state.gtk_unity.get()
    }

    /// Whether clocks format time in 24-hour (`%H:%M`) mode.
    pub fn clock_24h(&self) -> bool {
        self.state.clock_24h.get()
    }

    /// Active interface font family.
    pub fn ui_font_family(&self) -> String {
        self.state.ui_font_family.borrow().clone()
    }

    /// Active interface font size in points.
    pub fn ui_font_size(&self) -> u8 {
        self.state.ui_font_size.get()
    }

    /// Active desktop icon theme name.
    pub fn icon_theme(&self) -> String {
        self.state.icon_theme.borrow().clone()
    }

    /// Active appearance, for writing or inspection.
    pub fn appearance(&self) -> Appearance {
        Appearance {
            accent: self.state.accent.get(),
            surface_mode: self.state.mode.get(),
            color_scheme: self.state.scheme.get(),
            tinted_surfaces: self.state.tinted.get(),
            wallpaper: self.wallpaper(),
            desktop_icons_enabled: self.desktop_icons_enabled(),
            wallpaper_transition: self.wallpaper_transition(),
            wallpaper_interval_secs: self.wallpaper_interval_secs(),
            wallpaper_playlist: self.wallpaper_playlist(),
            wallpaper_tint: self.wallpaper_tint(),
            panel_size: self.state.panel_size.get(),
            panel_height: self.state.panel_height.get(),
            panel_icon_size: self.state.panel_icon_size.get(),
            launcher_scale: self.state.launcher_scale.get(),
            glass_opacity: self.state.glass_opacity.get(),
            window_animation: self.state.window_animation.get(),
            reduced_motion: self.state.reduced_motion.get(),
            launch_placeholder: self.state.launch_placeholder.get(),
            window_shape: self.state.window_shape.get(),
            window_border: self.state.window_border.get(),
            sound_enabled: self.state.sound_enabled.get(),
            sound_theme: self.sound_theme(),
            gtk_unity: self.state.gtk_unity.get(),
            clock_24h: self.state.clock_24h.get(),
            ui_font_family: self.ui_font_family(),
            ui_font_size: self.ui_font_size(),
            icon_theme: self.icon_theme(),
            icon_style: self.icon_style(),
            icon_background: self.icon_background(),
        }
    }

    /// Replaces the desktop backdrop and persists it for every process.
    ///
    /// In [`SurfaceMode::Solid`] with [`Self::wallpaper_tint`] enabled this
    /// also restarts the wallpaper tone sample, so opaque chrome follows the
    /// new backdrop without waiting for the next app launch.
    pub fn set_wallpaper(&self, wallpaper: Option<PathBuf>) {
        if *self.state.wallpaper.borrow() == wallpaper {
            return;
        }
        *self.state.wallpaper.borrow_mut() = wallpaper;
        self.save_desktop(|config| config.wallpaper = self.wallpaper());
        let notified = self.apply();
        if !notified {
            self.notify_appearance();
        }
    }

    /// Sets the bottom panel height preset and persists it for every process.
    ///
    /// A preset is authoritative: choosing one drops the individual height and
    /// icon overrides so its published geometry is what every process applies.
    pub fn set_panel_size(&self, size: PanelSize) {
        let previous = self.state.panel_size.replace(size);
        // Evaluate both resets: `||` would short-circuit past the second one.
        let had_height = self.state.panel_height.replace(None).is_some();
        let had_icon = self.state.panel_icon_size.replace(None).is_some();
        let had_overrides = had_height || had_icon;
        if previous == size && !had_overrides {
            return;
        }
        self.save();
        self.notify_appearance();
    }

    /// Sets an explicit panel height in logical pixels; `None` follows the preset.
    pub fn set_panel_height(&self, height: Option<u8>) {
        let clamped = height.map(Appearance::clamp_panel_height);
        if self.state.panel_height.replace(clamped) == clamped {
            return;
        }
        self.save();
        self.notify_appearance();
    }

    /// Sets an explicit taskbar icon size; `None` follows the preset.
    pub fn set_panel_icon_size(&self, size: Option<u8>) {
        let clamped = size.map(Appearance::clamp_panel_icon_size);
        if self.state.panel_icon_size.replace(clamped) == clamped {
            return;
        }
        self.save();
        self.notify_appearance();
    }

    /// Sets the Start Sheet scale and persists it for every process.
    pub fn set_launcher_scale(&self, percent: u8) {
        let clamped = Appearance::clamp_launcher_scale(percent);
        if self.state.launcher_scale.replace(clamped) == clamped {
            return;
        }
        self.save();
        self.notify_appearance();
    }

    /// Sets the glass translucency and persists it for every process.
    ///
    /// The value is clamped to [`Appearance::GLASS_OPACITY_RANGE`], so a slider
    /// can never produce unreadable chrome.
    pub fn set_glass_opacity(&self, percent: u8) {
        let clamped = Appearance::clamp_glass_opacity(percent);
        if self.state.glass_opacity.replace(clamped) == clamped {
            return;
        }
        self.apply();
        self.save();
        self.notify_appearance();
    }

    /// Sets the window animation style and persists it for every process.
    ///
    /// No stylesheet is rebuilt: the compositor reads the key from the shared
    /// file and swaps its animation curves live.
    pub fn set_window_animation(&self, animation: WindowAnimation) {
        if self.state.window_animation.replace(animation) == animation {
            return;
        }
        self.save();
        self.notify_appearance();
    }

    /// Enables or disables reduced-motion mode across the compositor.
    pub fn set_reduced_motion(&self, enabled: bool) {
        if self.state.reduced_motion.replace(enabled) == enabled {
            return;
        }
        self.save();
        self.notify_appearance();
    }

    /// Enables or disables launch placeholder cards when apps start.
    pub fn set_launch_placeholder(&self, enabled: bool) {
        if self.state.launch_placeholder.replace(enabled) == enabled {
            return;
        }
        self.save();
        self.notify_appearance();
    }

    /// Sets the compositor window frame policy and persists it for every process.
    ///
    /// No stylesheet is rebuilt: the compositor polls the shared file and
    /// redraws managed windows with the new silhouette live.
    pub fn set_window_shape(&self, shape: WindowShape) {
        if self.state.window_shape.replace(shape) == shape {
            return;
        }
        self.save();
        self.notify_appearance();
    }

    /// Enables or disables the unified 1px window hairline everywhere.
    pub fn set_window_border(&self, enabled: bool) {
        if self.state.window_border.replace(enabled) == enabled {
            return;
        }
        self.save();
        self.notify_appearance();
    }

    /// Enables or disables desktop sound cues everywhere.
    pub fn set_sound_enabled(&self, enabled: bool) {
        if self.state.sound_enabled.replace(enabled) == enabled {
            return;
        }
        self.save();
        self.notify_appearance();
    }

    /// Enables or disables the external GTK theme sync everywhere.
    ///
    /// No stylesheet is rebuilt: `delima-settings` writes the shared file and
    /// `delima-gtk-unity` injects or strips `gtk-{3,4}.0/gtk.css` in response
    /// to the appearance watchers.
    pub fn set_gtk_unity(&self, enabled: bool) {
        if self.state.gtk_unity.replace(enabled) == enabled {
            return;
        }
        self.save();
        self.notify_appearance();
    }

    /// Switches between 12-hour (`false`) and 24-hour (`true`) clock display.
    ///
    /// No stylesheet is rebuilt: shell clocks react to appearance watchers.
    pub fn set_clock_24h(&self, enabled: bool) {
        if self.state.clock_24h.replace(enabled) == enabled {
            return;
        }
        self.save();
        self.notify_appearance();
    }

    /// Sets the interface font family live and persists it.
    ///
    /// An empty or control-bearing name falls back to the default; a family
    /// that is not installed is still stored and GTK/Pango fall back on their
    /// own without failing.
    pub fn set_ui_font_family(&self, family: &str) {
        let sanitized = sanitize_ui_font_family(family);
        if *self.state.ui_font_family.borrow() == sanitized {
            return;
        }
        *self.state.ui_font_family.borrow_mut() = sanitized;
        self.apply();
        self.save();
    }

    /// Sets the interface font size in points (clamped to `8..=18`) live and
    /// persists it.
    pub fn set_ui_font_size(&self, size: u8) {
        let clamped = Appearance::clamp_ui_font_size(size);
        if self.state.ui_font_size.replace(clamped) == clamped {
            return;
        }
        self.apply();
        self.save();
    }

    pub fn icon_style(&self) -> IconStyle {
        self.state.icon_style.get()
    }

    pub fn set_icon_style(&self, style: IconStyle) {
        if self.state.icon_style.replace(style) != style {
            self.apply();
            self.save();
        }
    }

    pub fn icon_background(&self) -> IconBackground {
        self.state.icon_background.get()
    }

    pub fn set_icon_background(&self, background: IconBackground) {
        if self.state.icon_background.replace(background) != background {
            self.apply();
            self.save();
        }
    }

    /// Switches the desktop icon theme live and persists it.
    pub fn set_icon_theme(&self, theme: &str) {
        let sanitized = sanitize_icon_theme(theme);
        if *self.state.icon_theme.borrow() == sanitized {
            return;
        }
        *self.state.icon_theme.borrow_mut() = sanitized;
        self.apply();
        self.save();
    }

    /// Switches the sound theme and persists it for every process.
    ///
    /// The name is sanitized first: it becomes a directory below `sounds/`, so
    /// an empty value or a path fragment falls back to the bundled theme.
    pub fn set_sound_theme(&self, theme: &str) {
        let sanitized = sanitize_sound_theme(theme);
        if *self.state.sound_theme.borrow() == sanitized {
            return;
        }
        *self.state.sound_theme.borrow_mut() = sanitized;
        self.save();
        self.notify_appearance();
    }

    /// Switches the preference and reloads the stylesheet when it changes.
    pub fn set_scheme(&self, scheme: ColorScheme) {
        if scheme == self.state.scheme.get() {
            return;
        }
        self.state.scheme.set(scheme);
        self.apply();
        self.save();
        self.notify_scheme(scheme);
    }

    /// Switches the chrome treatment live and persists it for every app.
    pub fn set_surface_mode(&self, mode: SurfaceMode) {
        if mode == self.state.mode.get() {
            return;
        }
        self.state.mode.set(mode);
        self.apply();
        self.save();
    }

    /// Sets the primary accent color live and persists it for every app.
    pub fn set_accent(&self, accent: AccentColor) {
        if accent == self.state.accent.get() {
            return;
        }
        self.state.accent.set(accent);
        self.apply();
        self.save();
    }

    /// Enables or disables accent-derived surface tinting everywhere.
    ///
    /// Solid chrome has exactly one tint source. Enabling the accent tint
    /// clears [`Self::wallpaper_tint`] instead of leaving two answers that
    /// silently race in the palette.
    pub fn set_tinted_surfaces(&self, enabled: bool) {
        if enabled == self.state.tinted.get() {
            return;
        }
        self.state.tinted.set(enabled);
        if enabled {
            self.state.wallpaper_tint.set(false);
        }
        self.apply();
        self.save();
    }

    /// Enables or disables wallpaper-tinted opaque chrome everywhere.
    ///
    /// Enabling this clears [`Self::tinted_surfaces`] for the same reason:
    /// accent and wallpaper may not both claim the Solid surfaces.
    pub fn set_wallpaper_tint(&self, enabled: bool) {
        if enabled == self.state.wallpaper_tint.get() {
            return;
        }
        self.state.wallpaper_tint.set(enabled);
        if enabled {
            self.state.tinted.set(false);
        }
        self.apply();
        self.save();
    }

    /// Whether the effective palette is dark.
    pub fn is_dark(&self) -> bool {
        self.state.dark.get()
    }

    /// Registers a callback fired with the effective dark state after each
    /// palette change. Watchers are never disconnected.
    pub fn connect_changed(&self, watcher: impl Fn(bool) + 'static) {
        self.state.watchers.borrow_mut().push(Rc::new(watcher));
    }

    /// Registers a callback fired after the [`ColorScheme`] preference changes.
    pub fn connect_scheme_changed(&self, watcher: impl Fn(ColorScheme) + 'static) {
        self.state
            .scheme_watchers
            .borrow_mut()
            .push(Rc::new(watcher));
    }

    /// Registers a callback fired after the accent or surface mode changes.
    pub fn connect_appearance_changed(&self, watcher: impl Fn() + 'static) {
        self.state
            .appearance_watchers
            .borrow_mut()
            .push(Rc::new(watcher));
    }

    /// Re-reads the appearance file after a monitor event.
    fn reload_from_file(&self) {
        let loaded = load_appearance(&self.state.path);
        let mut appearance_changed = false;
        let mut scheme_changed = false;
        if loaded.accent != self.state.accent.get() {
            self.state.accent.set(loaded.accent);
            appearance_changed = true;
        }
        if loaded.surface_mode != self.state.mode.get() {
            self.state.mode.set(loaded.surface_mode);
            appearance_changed = true;
        }
        // Legacy/hand-edited files may enable both Solid tint sources. The
        // accent tint wins, matching `load_appearance` and the live switches,
        // so the palette never sees both and the public getters stay coherent.
        let loaded_tinted = loaded.tinted_surfaces;
        let loaded_wallpaper_tint = loaded.wallpaper_tint && !loaded_tinted;
        if loaded_tinted != self.state.tinted.get() {
            self.state.tinted.set(loaded_tinted);
            appearance_changed = true;
        }
        if loaded.color_scheme != self.state.scheme.get() {
            self.state.scheme.set(loaded.color_scheme);
            scheme_changed = true;
        }
        // Panel size never touches the stylesheet; wallpaper can now retint
        // Solid chrome, so it is tracked separately and still wakes every
        // watcher.
        let mut extras_changed = false;
        if loaded.desktop_icons_enabled
            != self
                .state
                .desktop_icons_enabled
                .replace(loaded.desktop_icons_enabled)
        {
            extras_changed = true;
        }
        if loaded.wallpaper_transition
            != self
                .state
                .wallpaper_transition
                .replace(loaded.wallpaper_transition)
        {
            extras_changed = true;
        }
        if loaded.wallpaper_interval_secs
            != self
                .state
                .wallpaper_interval_secs
                .replace(loaded.wallpaper_interval_secs)
        {
            extras_changed = true;
        }
        if loaded.wallpaper_playlist != *self.state.wallpaper_playlist.borrow() {
            *self.state.wallpaper_playlist.borrow_mut() = loaded.wallpaper_playlist.clone();
            extras_changed = true;
        }
        let mut wallpaper_changed = false;
        if loaded.wallpaper != *self.state.wallpaper.borrow() {
            *self.state.wallpaper.borrow_mut() = loaded.wallpaper.clone();
            wallpaper_changed = true;
            extras_changed = true;
        }
        if loaded_wallpaper_tint != self.state.wallpaper_tint.get() {
            self.state.wallpaper_tint.set(loaded_wallpaper_tint);
            appearance_changed = true;
        }
        if loaded.panel_size != self.state.panel_size.get() {
            self.state.panel_size.set(loaded.panel_size);
            extras_changed = true;
        }
        let panel_height = loaded.panel_height.map(Appearance::clamp_panel_height);
        if panel_height != self.state.panel_height.get() {
            self.state.panel_height.set(panel_height);
            extras_changed = true;
        }
        let panel_icon_size = loaded
            .panel_icon_size
            .map(Appearance::clamp_panel_icon_size);
        if panel_icon_size != self.state.panel_icon_size.get() {
            self.state.panel_icon_size.set(panel_icon_size);
            extras_changed = true;
        }
        let launcher_scale = Appearance::clamp_launcher_scale(loaded.launcher_scale);
        if launcher_scale != self.state.launcher_scale.get() {
            self.state.launcher_scale.set(launcher_scale);
            extras_changed = true;
        }
        if loaded.glass_opacity != self.state.glass_opacity.get() {
            self.state.glass_opacity.set(loaded.glass_opacity);
            appearance_changed = true;
        }
        // Animation and sound never touch the stylesheet; they still have to
        // wake the settings cards and the shell's cue player.
        if loaded.window_animation != self.state.window_animation.get() {
            self.state.window_animation.set(loaded.window_animation);
            extras_changed = true;
        }
        if loaded.reduced_motion != self.state.reduced_motion.get() {
            self.state.reduced_motion.set(loaded.reduced_motion);
            extras_changed = true;
        }
        if loaded.launch_placeholder != self.state.launch_placeholder.get() {
            self.state.launch_placeholder.set(loaded.launch_placeholder);
            extras_changed = true;
        }
        if loaded.window_shape != self.state.window_shape.get() {
            self.state.window_shape.set(loaded.window_shape);
            extras_changed = true;
        }
        if loaded.window_border != self.state.window_border.get() {
            self.state.window_border.set(loaded.window_border);
            extras_changed = true;
        }
        if loaded.sound_enabled != self.state.sound_enabled.get() {
            self.state.sound_enabled.set(loaded.sound_enabled);
            extras_changed = true;
        }
        if loaded.sound_theme != *self.state.sound_theme.borrow() {
            *self.state.sound_theme.borrow_mut() = loaded.sound_theme.clone();
            extras_changed = true;
        }
        if loaded.gtk_unity != self.state.gtk_unity.get() {
            self.state.gtk_unity.set(loaded.gtk_unity);
            extras_changed = true;
        }
        if loaded.clock_24h != self.state.clock_24h.get() {
            self.state.clock_24h.set(loaded.clock_24h);
            extras_changed = true;
        }
        // Font and icon theme apply through `GtkSettings`, so they share the
        // palette path that rebuilds `apply()` and notifies appearance
        // watchers.
        if loaded.effective_ui_font_family() != *self.state.ui_font_family.borrow() {
            *self.state.ui_font_family.borrow_mut() = loaded.effective_ui_font_family();
            appearance_changed = true;
        }
        if Appearance::clamp_ui_font_size(loaded.ui_font_size) != self.state.ui_font_size.get() {
            self.state
                .ui_font_size
                .set(Appearance::clamp_ui_font_size(loaded.ui_font_size));
            appearance_changed = true;
        }
        if self.state.icon_style.replace(loaded.icon_style) != loaded.icon_style {
            appearance_changed = true;
        }
        if self.state.icon_background.replace(loaded.icon_background) != loaded.icon_background {
            appearance_changed = true;
        }
        if loaded.effective_icon_theme() != *self.state.icon_theme.borrow() {
            *self.state.icon_theme.borrow_mut() = loaded.effective_icon_theme();
            appearance_changed = true;
        }
        let notified = if appearance_changed || scheme_changed || wallpaper_changed {
            self.apply()
        } else {
            false
        };
        if scheme_changed {
            self.notify_scheme(loaded.color_scheme);
        }
        if extras_changed && !notified {
            self.notify_appearance();
        }
    }

    fn save(&self) {
        let mut desired = self.appearance();
        let disk = load_appearance(&self.state.path);
        desired.wallpaper = disk.wallpaper;
        desired.wallpaper_playlist = disk.wallpaper_playlist;
        desired.wallpaper_interval_secs = disk.wallpaper_interval_secs;
        desired.wallpaper_transition = disk.wallpaper_transition;
        desired.desktop_icons_enabled = disk.desktop_icons_enabled;
        self.persist(desired);
    }

    // A timer can fire before the file monitor delivers another process's edits.
    // Change only the requested key in the latest on-disk appearance.
    fn save_desktop(&self, update: impl FnOnce(&mut Appearance)) {
        let mut desired = load_appearance(&self.state.path);
        update(&mut desired);
        self.persist(desired);
    }

    fn persist(&self, desired: Appearance) {
        if let Err(error) = save_appearance(&self.state.path, desired) {
            eprintln!("tupai: could not write appearance file: {error}");
        }
    }

    fn system_is_dark(&self) -> bool {
        match &self.state.desktop {
            Some(desktop) => desktop.string("color-scheme").as_str() == "prefer-dark",
            None => self.state.settings.is_gtk_application_prefer_dark_theme(),
        }
    }

    fn notify_appearance(&self) {
        let watchers: Vec<_> = self.state.appearance_watchers.borrow().clone();
        for watcher in &watchers {
            watcher();
        }
    }

    fn notify_scheme(&self, scheme: ColorScheme) {
        // Snapshot before firing: a watcher may change the scheme again.
        let watchers: Vec<_> = self.state.scheme_watchers.borrow().clone();
        for watcher in &watchers {
            watcher(scheme);
        }
    }

    /// Stops any in-flight wallpaper sample and invalidates its result.
    fn cancel_tone_load(&self) {
        let pending = self.state.tone_pending.borrow_mut().take();
        let cancellable = self.state.tone_cancellable.borrow_mut().take();
        if pending.is_some() || cancellable.is_some() {
            self.state
                .tone_generation
                .set(self.state.tone_generation.get().wrapping_add(1));
            if let Some(cancellable) = cancellable {
                cancellable.cancel();
            }
        }
    }

    /// Returns the cached wallpaper tone for the active appearance, starting
    /// an asynchronous sample when the cache misses.
    ///
    /// While a sample is pending the caller gets `None`, which selects the
    /// clean Solid palette; the completion callback re-runs [`Self::apply`] and
    /// swaps in the tinted palette once the tone is ready.
    fn resolve_wallpaper_tone(
        &self,
        dark: bool,
        mode: SurfaceMode,
        wallpaper_tint: bool,
    ) -> Option<WallpaperTone> {
        if !wallpaper_tint || mode != SurfaceMode::Solid {
            self.cancel_tone_load();
            return None;
        }
        let Some(path) = self.wallpaper() else {
            self.cancel_tone_load();
            return None;
        };
        let metadata = match fs::metadata(&path) {
            Ok(metadata) if metadata.is_file() => metadata,
            _ => {
                self.cancel_tone_load();
                return None;
            }
        };
        let Ok(mtime) = metadata.modified() else {
            self.cancel_tone_load();
            return None;
        };
        let key = ToneKey {
            path: path.clone(),
            mtime,
            dark,
        };
        let cached = {
            let cache = self.state.tone_cache.borrow();
            cache
                .as_ref()
                .and_then(|(cached_key, tone)| (*cached_key == key).then_some(*tone))
        };
        if let Some(tone) = cached {
            self.cancel_tone_load();
            return tone;
        }
        if self.state.tone_pending.borrow().as_ref() == Some(&key) {
            return None;
        }
        self.spawn_tone_sample(key, path);
        None
    }

    /// Starts an asynchronous read + downscale to the tiny sampling grid.
    fn spawn_tone_sample(&self, key: ToneKey, path: PathBuf) {
        self.cancel_tone_load();
        let generation = self.state.tone_generation.get().wrapping_add(1);
        self.state.tone_generation.set(generation);
        *self.state.tone_pending.borrow_mut() = Some(key.clone());
        let cancellable = gio::Cancellable::new();
        *self.state.tone_cancellable.borrow_mut() = Some(cancellable.clone());

        let state = self.state.clone();
        let read_cancellable = cancellable.clone();
        let file = gio::File::for_path(&path);
        file.read_async(
            gtk::glib::Priority::DEFAULT,
            Some(&read_cancellable),
            move |result| {
                let Ok(stream) = result else {
                    complete_tone_sample(&state, generation, key.clone(), None);
                    return;
                };
                let stream_state = state.clone();
                gdk_pixbuf::Pixbuf::from_stream_at_scale_async(
                    &stream,
                    TONE_GRID,
                    TONE_GRID,
                    true,
                    Some(&cancellable),
                    move |result| {
                        let tone = result.ok().and_then(|pixbuf| sample_pixbuf_tone(&pixbuf));
                        complete_tone_sample(&stream_state, generation, key, tone);
                    },
                );
            },
        );
    }

    fn apply(&self) -> bool {
        let dark = match self.state.scheme.get() {
            ColorScheme::Light => false,
            ColorScheme::Dark => true,
            ColorScheme::System => self.system_is_dark(),
        };
        let mode = self.state.mode.get();
        let accent = self.state.accent.get();
        let tinted = self.state.tinted.get();
        let glass_opacity = self.state.glass_opacity.get();
        let wallpaper_tint = self.state.wallpaper_tint.get();
        // Another guard below `set_wallpaper_tint`: a manager loaded from a
        // legacy file must not sample or apply a tone that the accent tint
        // has already replaced.
        let wallpaper_tone = self.resolve_wallpaper_tone(dark, mode, wallpaper_tint && !tinted);
        let ui_font_name = format!(
            "{} {}",
            self.state.ui_font_family.borrow().as_str(),
            self.state.ui_font_size.get()
        );
        let icon_theme = self.state.icon_theme.borrow().clone();
        let next = Applied {
            dark,
            mode,
            accent,
            tinted,
            glass_opacity,
            wallpaper_tint,
            wallpaper_tone,
            ui_font_name: ui_font_name.clone(),
            icon_theme: icon_theme.clone(),
            icon_style: self.icon_style(),
            icon_background: self.icon_background(),
        };
        let previous = self.state.applied.replace(Some(next.clone()));
        CURRENT_SURFACE_MODE.store(mode.index(), Ordering::Relaxed);
        if previous.as_ref() == Some(&next) {
            return false;
        }
        self.state.dark.set(dark);
        let mut stylesheet =
            css::theme_css_with_tone(dark, mode, accent, tinted, glass_opacity, wallpaper_tone);
        stylesheet.push_str(&crate::icons::style_css(next.icon_style, accent, dark));
        self.state.provider.load_from_string(&stylesheet);
        self.state
            .settings
            .set_gtk_application_prefer_dark_theme(dark);
        self.state.settings.set_gtk_font_name(Some(&ui_font_name));
        self.state
            .settings
            .set_gtk_icon_theme_name(Some(&icon_theme));

        crate::app_icons::update(next.icon_style, next.icon_background, accent, &icon_theme);
        let dark_changed = previous.as_ref().is_none_or(|applied| applied.dark != dark);
        let appearance_changed = previous.as_ref().is_none_or(|applied| {
            applied.mode != mode
                || applied.accent != accent
                || applied.tinted != tinted
                || applied.glass_opacity != glass_opacity
                || applied.wallpaper_tint != wallpaper_tint
                || applied.wallpaper_tone != wallpaper_tone
                || applied.ui_font_name != ui_font_name
                || applied.icon_theme != icon_theme
                || applied.icon_style != next.icon_style
                || applied.icon_background != next.icon_background
        });
        if dark_changed {
            // Same re-entrancy rule as `set_scheme`: a watcher may itself
            // trigger another restyle.
            let watchers: Vec<_> = self.state.watchers.borrow().clone();
            for watcher in &watchers {
                watcher(dark);
            }
        }
        if appearance_changed {
            let watchers: Vec<_> = self.state.appearance_watchers.borrow().clone();
            for watcher in &watchers {
                watcher();
            }
        }
        appearance_changed
    }
}

/// Stores a completed sample and re-applies the palette when it is still the
/// active request.
fn complete_tone_sample(
    state: &Rc<State>,
    generation: u64,
    key: ToneKey,
    tone: Option<WallpaperTone>,
) {
    if state.tone_generation.get() != generation
        || state.tone_pending.borrow().as_ref() != Some(&key)
    {
        return;
    }
    *state.tone_pending.borrow_mut() = None;
    *state.tone_cancellable.borrow_mut() = None;
    *state.tone_cache.borrow_mut() = Some((key, tone));
    ThemeManager {
        state: state.clone(),
    }
    .apply();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn temporary_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "tupai-appearance-{}-{name}.conf",
            std::process::id()
        ))
    }

    #[test]
    fn parses_three_and_six_digit_hex() {
        assert_eq!(AccentColor::from_hex("#e11d48"), Some(AccentColor::DELIMA));
        assert_eq!(AccentColor::from_hex("2F6BED"), Some(AccentColor::OCEAN));
        assert_eq!(
            AccentColor::from_hex("#0f0"),
            Some(AccentColor::from_rgb(0, 255, 0))
        );
        assert_eq!(AccentColor::from_hex("#12345"), None);
        assert_eq!(AccentColor::from_hex("#gggggg"), None);
        assert_eq!(AccentColor::from_hex(""), None);
        assert_eq!(
            AccentColor::from_hex("  #7C3AED "),
            Some(AccentColor::VIOLET)
        );
    }

    #[test]
    fn hsv_round_trips_through_the_color_wheel_math() {
        for color in [
            AccentColor::OCEAN,
            AccentColor::DELIMA,
            AccentColor::VIOLET,
            AccentColor::EMERALD,
            AccentColor::AMBER,
            AccentColor::ROSE,
            AccentColor::from_rgb(0, 0, 0),
            AccentColor::from_rgb(255, 255, 255),
            AccentColor::from_rgb(128, 128, 128),
            AccentColor::from_rgb(1, 2, 3),
        ] {
            let (hue, saturation, value) = color.to_hsv();
            assert_eq!(
                AccentColor::from_hsv(hue, saturation, value),
                color,
                "HSV round trip lost {color:?}"
            );
        }
        // Primaries sit at the expected ring angles.
        assert_eq!(
            AccentColor::from_hsv(0.0, 1.0, 1.0),
            AccentColor::from_rgb(255, 0, 0)
        );
        assert_eq!(
            AccentColor::from_hsv(120.0, 1.0, 1.0),
            AccentColor::from_rgb(0, 255, 0)
        );
        assert_eq!(
            AccentColor::from_hsv(240.0, 1.0, 1.0),
            AccentColor::from_rgb(0, 0, 255)
        );
        // Out-of-range drags clamp instead of wrapping channels.
        assert_eq!(
            AccentColor::from_hsv(-30.0, 2.0, 2.0),
            AccentColor::from_hsv(330.0, 1.0, 1.0)
        );
        assert_eq!(
            AccentColor::from_hsv(90.0, 0.0, 0.4),
            AccentColor::from_rgb(102, 102, 102)
        );
    }

    #[test]
    fn hex_round_trips_for_every_preset() {
        for (_, preset) in AccentColor::PRESETS {
            assert_eq!(AccentColor::from_hex(&preset.to_hex()), Some(preset));
        }
    }

    #[test]
    fn on_accent_picks_the_higher_contrast_ink() {
        // Near-white accent needs dark ink.
        assert_eq!(
            AccentColor::from_rgb(0xff, 0xeb, 0x3b).on_accent(),
            "#111317"
        );
        assert_eq!(
            AccentColor::from_rgb(0xff, 0xff, 0xff).on_accent(),
            "#111317"
        );
        // Black and saturated dark colors need white ink.
        assert_eq!(AccentColor::from_rgb(0, 0, 0).on_accent(), "#ffffff");
        assert_eq!(AccentColor::DELIMA.on_accent(), "#ffffff");
        // The chosen ink really is the higher-contrast one.
        for sample in [
            AccentColor::OCEAN,
            AccentColor::EMERALD,
            AccentColor::AMBER,
            AccentColor::from_rgb(0x80, 0x80, 0x80),
            AccentColor::from_rgb(0x12, 0x34, 0x56),
        ] {
            let chosen = if sample.on_accent() == "#ffffff" {
                AccentColor::from_rgb(0xff, 0xff, 0xff)
            } else {
                AccentColor::from_rgb(0x11, 0x13, 0x17)
            };
            let other = if chosen.r == 0xff {
                AccentColor::from_rgb(0x11, 0x13, 0x17)
            } else {
                AccentColor::from_rgb(0xff, 0xff, 0xff)
            };
            assert!(sample.contrast_with(chosen) >= sample.contrast_with(other));
        }
    }

    #[test]
    fn gradient_stops_keep_glyph_contrast() {
        for accent in AccentColor::PRESETS.into_iter().map(|(_, color)| color).chain([
            AccentColor::from_rgb(0, 0, 0),
            AccentColor::from_rgb(255, 255, 255),
            AccentColor::from_rgb(120, 120, 120),
        ]) {
            let (base, [cool, warm]) = accent.icon_gradient();
            let background = AccentColor::from_rgb(0x20, 0x20, 0x20);
            assert_ne!(cool, warm);
            assert!(
                [base, cool, warm]
                    .into_iter()
                    .all(|color| background.contrast_with(color) >= 4.5)
            );
            let ink = AccentColor::from_hex(accent.on_accent()).unwrap();
            assert!(
                accent.icon_background_gradient().into_iter()
                    .all(|color| ink.contrast_with(color) >= 4.0)
            );
        }
        let (_, [blue, gold]) = AccentColor::DELIMA.icon_gradient();
        assert!(blue.b > blue.r && blue.b > blue.g);
        assert!(gold.r > gold.b && gold.g > gold.b);
    }

    #[test]
    fn appearance_config_round_trips() {
        let path = temporary_path("round-trip");
        let appearance = Appearance {
            accent: AccentColor::from_hex("#00a3ff").expect("accent"),
            surface_mode: SurfaceMode::Solid,
            color_scheme: ColorScheme::Dark,
            tinted_surfaces: true,
            wallpaper: Some(PathBuf::from("/tmp/wall paper.png")),
            wallpaper_playlist: vec!["/tmp/wall paper.png".into(), "/tmp/a=b;#.jpg".into()],
            wallpaper_interval_secs: 300,
            wallpaper_transition: WallpaperTransition::SlideUp,
            desktop_icons_enabled: false,
            wallpaper_tint: false,
            panel_size: PanelSize::Large,
            panel_height: Some(50),
            panel_icon_size: Some(28),
            launcher_scale: 115,
            glass_opacity: Appearance::DEFAULT_GLASS_OPACITY,
            window_animation: WindowAnimation::Bouncy,
            reduced_motion: true,
            launch_placeholder: false,
            window_shape: WindowShape::Native,
            window_border: false,
            sound_enabled: false,
            sound_theme: "ocean-waves".to_string(),
            gtk_unity: false,
            clock_24h: true,
            ui_font_family: "Noto Sans".to_string(),
            ui_font_size: 13,
            icon_theme: "delima-icons".to_string(),
            icon_style: IconStyle::Accent,
            icon_background: IconBackground::Gradient,
        };
        let original = appearance.clone();
        save_appearance(&path, appearance).expect("write");
        assert_eq!(load_appearance(&path), original);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn appearance_config_ignores_unknown_and_malformed_lines() {
        let appearance = Appearance::parse(
            "# comment\naccent=not-a-color\nsurface_mode=solid\nnonsense\ncolor_scheme=light\n",
        );
        assert_eq!(appearance.accent, AccentColor::OCEAN);
        assert_eq!(appearance.surface_mode, SurfaceMode::Solid);
        assert_eq!(appearance.color_scheme, ColorScheme::Light);
        assert!(!appearance.tinted_surfaces);
        assert!(Appearance::parse("tinted_surfaces=on").tinted_surfaces);
        assert!(Appearance::parse("tinted-surfaces=true").tinted_surfaces);
        assert!(!Appearance::parse("tinted_surfaces=nonsense").tinted_surfaces);
    }

    #[test]
    fn modes_have_distinct_classes() {
        assert!(SurfaceMode::Transparent.translucent());
        assert!(!SurfaceMode::Solid.translucent());
        let classes: Vec<_> = SurfaceMode::ALL
            .iter()
            .map(|mode| mode.css_class())
            .collect();
        assert_eq!(classes.len(), 2);
        assert_ne!(classes[0], classes[1]);
        for mode in SurfaceMode::ALL {
            assert_eq!(SurfaceMode::parse(mode.as_str()), Some(mode));
        }
        // The retired blur spelling still opens the desktop as Transparent.
        assert_eq!(SurfaceMode::parse("blur"), Some(SurfaceMode::Transparent));
    }

    /// Whether GTK initialized *and* handed out a display.
    ///
    /// `gtk::init()` succeeds on a display that then disappears (a compositor
    /// restarting mid-run), so the manager tests gate on the display itself
    /// instead of on the init result alone.
    fn gtk_display_ready() -> bool {
        gtk::init().is_ok() && gtk::gdk::Display::default().is_some()
    }

    fn spin_until(timeout: Duration, predicate: impl Fn() -> bool) -> bool {
        let context = gtk::glib::MainContext::default();
        let started = Instant::now();
        loop {
            while context.pending() {
                let _ = context.iteration(false);
            }
            if predicate() {
                return true;
            }
            if started.elapsed() >= timeout {
                return predicate();
            }
            std::thread::sleep(Duration::from_millis(5));
            let _ = context.iteration(false);
        }
    }

    // `#[gtk::test]` runs the body on one GTK-owning thread, serially: the
    // manager tests install providers on the default display, which GTK only
    // allows from a single thread.
    #[gtk::test]
    fn appearance_file_changes_reach_the_manager_and_watchers() {
        if !gtk_display_ready() {
            eprintln!("no display; skipping the GTK propagation test");
            return;
        }
        let path = temporary_path("propagation");
        let initial = Appearance {
            accent: AccentColor::OCEAN,
            surface_mode: SurfaceMode::Solid,
            color_scheme: ColorScheme::Dark,
            tinted_surfaces: false,
            wallpaper: None,
            panel_size: PanelSize::Standard,
            glass_opacity: Appearance::DEFAULT_GLASS_OPACITY,
            ui_font_family: "Noto Sans".to_string(),
            ui_font_size: 13,
            icon_theme: "Papirus".to_string(),
            ..Appearance::default()
        };
        let settings = gtk::Settings::default().expect("GtkSettings");
        // Other GTK tests share the display settings; restore them at the end
        // so a non-default test font never leaks into a pixel render test.
        let initial_font = settings.gtk_font_name().map(|value| value.to_string());
        let initial_icon = settings
            .gtk_icon_theme_name()
            .map(|value| value.to_string());
        save_appearance(&path, initial).expect("seed");
        let theme = ThemeManager::install_with_path(path.clone());
        assert_eq!(theme.surface_mode(), SurfaceMode::Solid);
        assert_eq!(theme.accent(), AccentColor::OCEAN);
        assert_eq!(theme.ui_font_family(), "Noto Sans");
        assert_eq!(theme.ui_font_size(), 13);
        assert_eq!(theme.icon_theme(), "Papirus");
        assert_eq!(settings.gtk_font_name().as_deref(), Some("Noto Sans 13"));
        assert_eq!(settings.gtk_icon_theme_name().as_deref(), Some("Papirus"));

        let fired = Rc::new(Cell::new(0));
        let counter = fired.clone();
        theme.connect_appearance_changed(move || counter.set(counter.get() + 1));

        // Setters update the live GTK settings and clamp out-of-range sizes.
        theme.set_ui_font_family("Cantarell");
        theme.set_ui_font_size(15);
        theme.set_icon_theme("Adwaita");
        assert_eq!(settings.gtk_font_name().as_deref(), Some("Cantarell 15"));
        assert_eq!(settings.gtk_icon_theme_name().as_deref(), Some("Adwaita"));
        theme.set_ui_font_size(99);
        assert_eq!(theme.ui_font_size(), Appearance::UI_FONT_SIZE_MAX);

        let updated = Appearance {
            accent: AccentColor::DELIMA,
            surface_mode: SurfaceMode::Transparent,
            color_scheme: ColorScheme::Dark,
            tinted_surfaces: true,
            wallpaper: None,
            panel_size: PanelSize::Standard,
            glass_opacity: Appearance::DEFAULT_GLASS_OPACITY,
            ui_font_family: "Inter".to_string(),
            ui_font_size: 11,
            icon_theme: "hicolor".to_string(),
            icon_style: IconStyle::Monochrome,
            icon_background: IconBackground::Monochrome,
            ..Appearance::default()
        };
        save_appearance(&path, updated).expect("update");
        assert!(
            spin_until(Duration::from_secs(2), || {
                theme.surface_mode() == SurfaceMode::Transparent
                    && theme.accent() == AccentColor::DELIMA
                    && theme.tinted_surfaces()
                    && theme.ui_font_family() == "Inter"
                    && theme.ui_font_size() == 11
                    && theme.icon_theme() == "hicolor"
                    && theme.icon_style() == IconStyle::Monochrome
                    && theme.icon_background() == IconBackground::Monochrome
                    && settings.gtk_font_name().as_deref() == Some("Inter 11")
                    && settings.gtk_icon_theme_name().as_deref() == Some("hicolor")
            }),
            "file monitor did not deliver the update"
        );
        assert!(fired.get() >= 1);
        settings.set_gtk_font_name(initial_font.as_deref());
        settings.set_gtk_icon_theme_name(initial_icon.as_deref());
        let _ = fs::remove_file(path);
    }

    // `#[gtk::test]` runs the body on one GTK-owning thread, serially: the
    // manager tests install providers on the default display, which GTK only
    // allows from a single thread.
    #[gtk::test]
    fn atomic_replace_reaches_every_manager() {
        if !gtk_display_ready() {
            eprintln!("no display; skipping the GTK propagation test");
            return;
        }
        let path = temporary_path("multi-manager");
        save_appearance(
            &path,
            Appearance {
                tinted_surfaces: false,
                ..Appearance::default()
            },
        )
        .expect("seed");
        // Two managers stand in for two processes: each owns its own
        // directory monitor and has to survive the inode swap of an atomic
        // temp+rename save.
        let first = ThemeManager::install_with_path(path.clone());
        let second = ThemeManager::install_with_path(path.clone());
        assert!(!first.tinted_surfaces());

        save_appearance(
            &path,
            Appearance {
                accent: AccentColor::VIOLET,
                surface_mode: SurfaceMode::Solid,
                color_scheme: ColorScheme::Light,
                tinted_surfaces: true,
                wallpaper: None,
                panel_size: PanelSize::Standard,
                glass_opacity: Appearance::DEFAULT_GLASS_OPACITY,
                ..Appearance::default()
            },
        )
        .expect("replace");
        assert!(
            spin_until(Duration::from_secs(3), || {
                [&first, &second].iter().all(|manager| {
                    manager.tinted_surfaces()
                        && manager.surface_mode() == SurfaceMode::Solid
                        && manager.accent() == AccentColor::VIOLET
                        && manager.scheme() == ColorScheme::Light
                })
            }),
            "directory monitor missed the atomic replace for a manager"
        );
        let _ = fs::remove_file(path);
    }

    #[test]
    fn glass_opacity_round_trips_and_clamps_and_legacy_blur_is_transparent() {
        let written = Appearance {
            glass_opacity: 42,
            ..Appearance::default()
        };
        let text = written.to_config();
        assert!(text.contains("glass_opacity=42"), "{text}");
        assert_eq!(Appearance::parse(&text), written);

        // An old config with the retired blur keys loads as Transparent and
        // saving it drops both blur keys.
        let legacy = Appearance::parse("accent=#2f6bed\nsurface_mode=blur\nblur_power=3\n");
        assert_eq!(legacy.surface_mode, SurfaceMode::Transparent);
        assert_eq!(legacy.glass_opacity, Appearance::DEFAULT_GLASS_OPACITY);
        let saved = legacy.to_config();
        assert!(!saved.contains("blur"), "{saved}");
        assert!(saved.contains("surface_mode=transparent"), "{saved}");

        // Values from a stale or hand-edited file are clamped on read.
        assert_eq!(
            Appearance::parse("glass_opacity=3\n").glass_opacity,
            Appearance::GLASS_OPACITY_MIN
        );
        assert_eq!(
            Appearance::parse("glass_opacity=255\n").glass_opacity,
            Appearance::GLASS_OPACITY_MAX
        );
        // Garbage keeps the defaults instead of failing the whole file.
        let garbage = Appearance::parse("glass_opacity=abc\n");
        assert_eq!(garbage.glass_opacity, Appearance::DEFAULT_GLASS_OPACITY);
    }

    // `#[gtk::test]` runs the body on one GTK-owning thread, serially: the
    // manager tests install providers on the default display, which GTK only
    // allows from a single thread.
    #[gtk::test]
    fn clearing_one_setting_cannot_erase_another_process_wallpaper() {
        if !gtk_display_ready() {
            eprintln!("no display; skipping the GTK propagation test");
            return;
        }
        let path = temporary_path("wallpaper-preservation");
        let backdrop = PathBuf::from("/tmp/big-backdrop.jpeg");
        save_appearance(
            &path,
            Appearance {
                wallpaper: Some(backdrop.clone()),
                ..Appearance::default()
            },
        )
        .expect("seed");
        // Stand in for `delima-settings`: it loaded the file with the wallpaper
        // and now only toggles the tint.
        let manager = ThemeManager::install_with_path(path.clone());
        assert_eq!(manager.wallpaper(), Some(backdrop.clone()));
        manager.set_tinted_surfaces(true);
        let on_disk = load_appearance(&path);
        assert_eq!(
            on_disk.wallpaper,
            Some(backdrop.clone()),
            "a tint toggle erased the wallpaper"
        );
        assert!(on_disk.tinted_surfaces);

        // The process that picks a wallpaper still writes it.
        manager.set_wallpaper(Some(PathBuf::from("/tmp/other.png")));
        assert_eq!(
            load_appearance(&path).wallpaper,
            Some(PathBuf::from("/tmp/other.png"))
        );
        // And an explicit clear still clears it.
        manager.set_wallpaper(None);
        assert_eq!(load_appearance(&path).wallpaper, None);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn appearance_round_trips_wallpaper_and_panel_size() {
        let written = Appearance {
            accent: AccentColor::DELIMA,
            surface_mode: SurfaceMode::Solid,
            color_scheme: ColorScheme::Dark,
            tinted_surfaces: true,
            // A space in the path is the interesting case: the file is a plain
            // `key=value` list, so nothing may quote or split it.
            wallpaper: Some(PathBuf::from("/home/delima/Wallpapers/Deep Ocean.jpg")),
            panel_size: PanelSize::Large,
            glass_opacity: Appearance::DEFAULT_GLASS_OPACITY,
            ..Appearance::default()
        };
        let config = written.to_config();
        let parsed = Appearance::parse(&config);
        assert_eq!(parsed, written);

        // An empty value clears the backdrop back to the built-in gradient.
        let cleared = Appearance::parse("wallpaper=\npanel_size=compact\n");
        assert_eq!(cleared.wallpaper, None);
        assert_eq!(cleared.panel_size, PanelSize::Compact);

        // Unknown spellings keep the defaults instead of guessing.
        let unknown = Appearance::parse("panel_size=enormous\n");
        assert_eq!(unknown.panel_size, PanelSize::Standard);
    }

    #[test]
    fn panel_and_launcher_sizing_round_trip_with_preset_defaults() {
        // A file written before the sizing controls existed keeps the preset's
        // exact geometry: no override keys, no visual change.
        let legacy = Appearance::parse("panel_size=large\n");
        assert_eq!(legacy.panel_height, None);
        assert_eq!(legacy.panel_icon_size, None);
        assert_eq!(legacy.effective_panel_height(), 46);
        assert_eq!(legacy.effective_panel_icon_size(), 26);
        assert_eq!(legacy.launcher_scale, 100);

        let written = Appearance {
            panel_size: PanelSize::Compact,
            panel_height: Some(52),
            panel_icon_size: Some(30),
            launcher_scale: 125,
            ..Appearance::default()
        };
        let parsed = Appearance::parse(&written.to_config());
        assert_eq!(parsed, written);
        assert_eq!(parsed.effective_panel_height(), 52);
        assert_eq!(parsed.effective_panel_icon_size(), 30);

        // Hand-edited values are clamped to the controls' ranges.
        let clamped = Appearance::parse(
            "panel_height=3\npanel_icon_size=99\nlauncher_scale=12\n",
        );
        assert_eq!(
            clamped.panel_height,
            Some(Appearance::PANEL_HEIGHT_MIN)
        );
        assert_eq!(
            clamped.panel_icon_size,
            Some(Appearance::PANEL_ICON_SIZE_MAX)
        );
        assert_eq!(
            clamped.launcher_scale,
            Appearance::LAUNCHER_SCALE_MIN
        );

        // Only an override is serialized; resetting it drops the key so the
        // preset owns the metric again.
        let preset_only = Appearance {
            panel_size: PanelSize::Large,
            ..Appearance::default()
        };
        let config = preset_only.to_config();
        assert!(!config.contains("panel_height="), "{config}");
        assert!(!config.contains("panel_icon_size="), "{config}");
        assert!(config.contains("launcher_scale=100"), "{config}");
    }

    #[gtk::test]
    fn panel_sizing_overrides_persist_and_a_preset_clears_them() {
        if !gtk_display_ready() {
            eprintln!("no display; skipping the GTK persistence test");
            return;
        }
        let path = temporary_path("panel-sizing");
        let manager = ThemeManager::install_with_path(path.clone());
        manager.set_panel_height(Some(52));
        manager.set_panel_icon_size(Some(30));
        manager.set_launcher_scale(125);

        let disk = load_appearance(&path);
        assert_eq!(disk.panel_height, Some(52));
        assert_eq!(disk.panel_icon_size, Some(30));
        assert_eq!(disk.launcher_scale, 125);

        // Another process sees the same metrics and writes them back.
        let other = ThemeManager::install_with_path(path.clone());
        assert_eq!(other.panel_height(), 52);
        assert_eq!(other.panel_icon_size(), 30);
        assert_eq!(other.launcher_scale(), 125);

        // Choosing a preset is authoritative: it drops both overrides and
        // restores its published height and icon size.
        manager.set_panel_size(PanelSize::Compact);
        let disk = load_appearance(&path);
        assert_eq!(disk.panel_height, None);
        assert_eq!(disk.panel_icon_size, None);
        assert_eq!(disk.panel_size, PanelSize::Compact);
        assert_eq!(manager.panel_height(), 34);
        assert_eq!(manager.panel_icon_size(), 20);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn window_animation_parses_with_a_smooth_default() {
        assert_eq!(WindowAnimation::default(), WindowAnimation::Smooth);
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
        for style in WindowAnimation::ALL {
            assert_eq!(WindowAnimation::parse(style.as_str()), Some(style));
            assert!(!style.label().is_empty());
            assert!(!style.description().is_empty());
        }
        assert!(WindowAnimation::Smooth.animates());
        assert!(WindowAnimation::Bouncy.animates());
        assert!(!WindowAnimation::Off.animates());
    }

    #[test]
    fn window_shape_and_border_round_trip_and_default_unified() {
        assert_eq!(WindowShape::default(), WindowShape::Unified);
        assert_eq!(Appearance::default().window_shape, WindowShape::Unified);
        assert!(Appearance::default().window_border);
        assert_eq!(Appearance::parse("").window_shape, WindowShape::Unified);
        assert!(Appearance::parse("").window_border);

        for shape in WindowShape::ALL {
            assert_eq!(WindowShape::parse(shape.as_str()), Some(shape));
            assert!(!shape.label().is_empty());
            assert!(!shape.description().is_empty());
            assert_eq!(shape.is_native(), shape == WindowShape::Native);
        }
        assert_eq!(Appearance::window_shapes(), WindowShape::ALL);

        let written = Appearance {
            window_shape: WindowShape::Sharp,
            window_border: false,
            ..Appearance::default()
        };
        let config = written.to_config();
        assert!(config.contains("window_shape=sharp"), "{config}");
        assert!(config.contains("window_border=false"), "{config}");
        assert_eq!(Appearance::parse(&config), written);

        for value in ["true", "1", "on", "off", "0", "false"] {
            let expected = matches!(value, "true" | "1" | "on");
            assert_eq!(
                Appearance::parse(&format!("window_border={value}")).window_border,
                expected
            );
            assert_eq!(
                Appearance::parse(&format!("window-border={value}")).window_border,
                expected
            );
        }
        // Unknown spellings keep the defaults instead of unclipping windows.
        assert_eq!(
            Appearance::parse("window_shape=rounder\n").window_shape,
            WindowShape::Unified
        );
        assert!(Appearance::parse("window_border=maybe\n").window_border);
        assert_eq!(
            Appearance::parse("window-shape=native\n").window_shape,
            WindowShape::Native
        );
        assert_eq!(
            Appearance::parse("window-shape=sharp\n").window_shape,
            WindowShape::Sharp
        );
    }

    #[test]
    fn gtk_unity_round_trips_and_defaults_on() {
        let written = Appearance {
            gtk_unity: false,
            ..Appearance::default()
        };
        let config = written.to_config();
        assert!(config.contains("gtk_unity=false"), "{config}");
        assert_eq!(Appearance::parse(&config), written);

        // Every accepted spelling, both key forms.
        for value in ["true", "1", "on", "off", "0", "false"] {
            let expected = matches!(value, "true" | "1" | "on");
            assert_eq!(
                Appearance::parse(&format!("gtk_unity={value}")).gtk_unity,
                expected,
                "gtk_unity={value}"
            );
            assert_eq!(
                Appearance::parse(&format!("gtk-unity={value}")).gtk_unity,
                expected,
                "gtk-unity={value}"
            );
        }
        // Unknown spellings keep the default rather than silently disabling
        // the external theme.
        assert!(Appearance::parse("gtk_unity=maybe").gtk_unity);
        assert!(Appearance::parse("accent=#2f6bed\n").gtk_unity);
        assert!(Appearance::default().gtk_unity);
    }

    #[test]
    fn clock_24h_round_trips_and_defaults_off() {
        let written = Appearance {
            clock_24h: true,
            ..Appearance::default()
        };
        let config = written.to_config();
        assert!(config.contains("clock_24h=true"), "{config}");
        assert_eq!(Appearance::parse(&config), written);

        let path = temporary_path("clock-24h");
        save_appearance(&path, written.clone()).expect("write");
        assert_eq!(load_appearance(&path), written);
        let _ = fs::remove_file(&path);

        for value in ["true", "1", "on", "off", "0", "false"] {
            let expected = matches!(value, "true" | "1" | "on");
            assert_eq!(
                Appearance::parse(&format!("clock_24h={value}")).clock_24h,
                expected,
                "clock_24h={value}"
            );
            assert_eq!(
                Appearance::parse(&format!("clock-24h={value}")).clock_24h,
                expected,
                "clock-24h={value}"
            );
        }
        // Unknown spellings or missing keys keep the 12-hour default.
        assert!(!Appearance::parse("clock_24h=maybe").clock_24h);
        assert!(!Appearance::parse("accent=#2f6bed\n").clock_24h);
        assert!(!Appearance::default().clock_24h);
    }

    #[test]
    fn ui_font_and_icon_theme_round_trip_clamp_and_default() {
        let defaults = Appearance::default();
        assert_eq!(defaults.ui_font_family, DEFAULT_UI_FONT_FAMILY);
        assert_eq!(defaults.ui_font_family, "Inter");
        assert_eq!(defaults.ui_font_size, DEFAULT_UI_FONT_SIZE);
        assert_eq!(defaults.ui_font_size, 10);
        assert_eq!(defaults.icon_theme, DEFAULT_ICON_THEME);
        assert_eq!(defaults.icon_theme, "tupaicons");
        assert_eq!(defaults.gtk_font_name(), "Inter 10");

        // Older files without the new keys keep the defaults.
        let legacy = Appearance::parse("accent=#2f6bed\nsurface_mode=solid\n");
        assert_eq!(legacy.ui_font_family, "Inter");
        assert_eq!(legacy.ui_font_size, 10);
        assert_eq!(legacy.icon_theme, "tupaicons");

        let written = Appearance {
            ui_font_family: "Noto Sans".to_string(),
            ui_font_size: 13,
            icon_theme: "delima-icons".to_string(),
            ..Appearance::default()
        };
        let config = written.to_config();
        assert!(config.contains("ui_font_family=Noto Sans"), "{config}");
        assert!(config.contains("ui_font_size=13"), "{config}");
        assert!(config.contains("icon_theme=delima-icons"), "{config}");
        assert_eq!(Appearance::parse(&config), written);

        // Kebab-case aliases parse too.
        let aliases =
            Appearance::parse("ui-font-family=Cantarell\nui-font-size=12\nicon-theme=Papirus\n");
        assert_eq!(aliases.ui_font_family, "Cantarell");
        assert_eq!(aliases.ui_font_size, 12);
        assert_eq!(aliases.icon_theme, "Papirus");

        // Out-of-range sizes clamp on read and on write, garbage keeps the
        // default, and empty/path-like names fall back instead of escaping.
        assert_eq!(
            Appearance::parse("ui_font_size=3\n").ui_font_size,
            Appearance::UI_FONT_SIZE_MIN
        );
        assert_eq!(
            Appearance::parse("ui_font_size=99\n").ui_font_size,
            Appearance::UI_FONT_SIZE_MAX
        );
        assert_eq!(
            Appearance::parse("ui_font_size=oops\n").ui_font_size,
            DEFAULT_UI_FONT_SIZE
        );
        assert_eq!(
            Appearance::parse("ui_font_family=   \n").ui_font_family,
            DEFAULT_UI_FONT_FAMILY
        );
        for bad_theme in ["", "   ", "../evil", "a/b", "a\\b", ".", ".."] {
            assert_eq!(
                Appearance::parse(&format!("icon_theme={bad_theme}\n")).icon_theme,
                DEFAULT_ICON_THEME,
                "icon_theme={bad_theme:?}"
            );
        }
        assert_eq!(
            Appearance {
                ui_font_family: "Noto Sans".to_string(),
                ui_font_size: 99,
                ..Appearance::default()
            }
            .gtk_font_name(),
            "Noto Sans 18"
        );
    }

    #[test]
    fn sound_keys_round_trip_and_default_to_sleepy_fox() {
        let written = Appearance {
            sound_enabled: false,
            sound_theme: "ocean-waves".to_string(),
            ..Appearance::default()
        };
        let config = written.to_config();
        assert!(config.contains("sound_enabled=false"), "{config}");
        assert!(config.contains("sound_theme=ocean-waves"), "{config}");
        assert_eq!(Appearance::parse(&config), written);

        // An older file with neither key gets the bundled theme and sound on.
        let legacy = Appearance::parse("accent=#2f6bed\nsurface_mode=blur\n");
        assert!(legacy.sound_enabled);
        assert_eq!(legacy.sound_theme, DEFAULT_SOUND_THEME);
        assert_eq!(legacy.sound_theme, "sleepy-fox");

        // Empty and whitespace-only values fall back instead of writing an
        // empty theme directory name.
        for blank in ["", "   ", "\t"] {
            let parsed = Appearance::parse(&format!("sound_theme={blank}\n"));
            assert_eq!(parsed.sound_theme, DEFAULT_SOUND_THEME);
        }
        // A theme name is one path segment: separators cannot escape `sounds/`.
        assert_eq!(
            Appearance::parse("sound_theme=../evil\n").sound_theme,
            DEFAULT_SOUND_THEME
        );
        // A plain name is kept, trimmed.
        assert_eq!(
            Appearance::parse("sound_theme=  ocean-waves \n").sound_theme,
            "ocean-waves"
        );

        assert!(!Appearance::parse("sound_enabled=off\n").sound_enabled);
        assert!(Appearance::parse("sound-enabled=1\n").sound_enabled);
        // Garbage keeps the default (on) instead of silently muting the
        // desktop on a typo.
        assert!(Appearance::parse("sound_enabled=nonsense\n").sound_enabled);
    }

    #[test]
    fn panel_size_presets_are_stable() {
        assert_eq!(PanelSize::ALL.len(), 3);
        assert_eq!(PanelSize::Compact.height(), 34);
        assert_eq!(PanelSize::Standard.height(), 38);
        assert_eq!(PanelSize::Large.height(), 46);
        for size in PanelSize::ALL {
            assert_eq!(PanelSize::parse(size.as_str()), Some(size));
        }
        assert_eq!(PanelSize::default(), PanelSize::Standard);
    }

    // `#[gtk::test]` runs the body on one GTK-owning thread, serially: the
    // manager tests install providers on the default display, which GTK only
    // allows from a single thread.
    #[gtk::test]
    fn animation_and_sound_reach_every_manager() {
        if !gtk_display_ready() {
            eprintln!("no display; skipping the GTK propagation test");
            return;
        }
        let path = temporary_path("animation-sound");
        save_appearance(&path, Appearance::default()).expect("seed");
        let manager = ThemeManager::install_with_path(path.clone());
        assert_eq!(manager.window_animation(), WindowAnimation::Smooth);
        assert!(manager.sound_enabled());
        assert_eq!(manager.sound_theme(), DEFAULT_SOUND_THEME);
        let hits = Rc::new(std::cell::Cell::new(0));
        let hits_clone = hits.clone();
        manager.connect_appearance_changed(move || hits_clone.set(hits_clone.get() + 1));

        // Written by another process (the settings window): only the shared
        // file changes, and the manager still picks the keys up.
        save_appearance(
            &path,
            Appearance {
                window_animation: WindowAnimation::Bouncy,
                sound_enabled: false,
                sound_theme: "ocean-waves".to_string(),
                ..Appearance::default()
            },
        )
        .expect("write");
        assert!(
            spin_until(Duration::from_secs(3), || {
                manager.window_animation() == WindowAnimation::Bouncy
                    && !manager.sound_enabled()
                    && manager.sound_theme() == "ocean-waves"
                    && hits.get() > 0
            }),
            "animation/sound change never reached the manager"
        );

        // And the manager writes them back, so a later save elsewhere keeps
        // the choice.
        manager.set_window_animation(WindowAnimation::Off);
        manager.set_sound_enabled(true);
        manager.set_sound_theme("  ");
        let on_disk = load_appearance(&path);
        assert_eq!(on_disk.window_animation, WindowAnimation::Off);
        assert!(on_disk.sound_enabled);
        assert_eq!(on_disk.sound_theme, DEFAULT_SOUND_THEME);
        let _ = fs::remove_file(path);
    }

    #[gtk::test]
    fn wallpaper_and_panel_size_reach_every_manager() {
        if !gtk_display_ready() {
            eprintln!("no display; skipping the GTK propagation test");
            return;
        }
        let path = temporary_path("wallpaper");
        save_appearance(&path, Appearance::default()).expect("seed");
        let manager = ThemeManager::install_with_path(path.clone());
        let hits = Rc::new(std::cell::Cell::new(0));
        let hits_clone = hits.clone();
        manager.connect_appearance_changed(move || hits_clone.set(hits_clone.get() + 1));

        // Written by another process: only the shared file changes.
        save_appearance(
            &path,
            Appearance {
                wallpaper: Some(PathBuf::from("/tmp/backdrop.png")),
                panel_size: PanelSize::Compact,
                glass_opacity: Appearance::DEFAULT_GLASS_OPACITY,
                ..Appearance::default()
            },
        )
        .expect("write");

        assert!(
            spin_until(Duration::from_secs(3), || {
                manager.wallpaper() == Some(PathBuf::from("/tmp/backdrop.png"))
                    && manager.panel_size() == PanelSize::Compact
                    && hits.get() > 0
            }),
            "wallpaper/panel size change never reached the watchers"
        );
        let _ = fs::remove_file(path);
    }

    #[test]
    fn playlist_wraps_skipping_missing_images() {
        let first = temporary_path("first");
        let last = temporary_path("last");
        fs::write(&first, []).unwrap();
        fs::write(&last, []).unwrap();
        let mut config = Appearance {
            wallpaper_playlist: vec![first.clone(), temporary_path("missing"), last.clone()],
            ..Appearance::default()
        };
        assert_eq!(config.next_wallpaper(), Some(first.clone()));
        config.wallpaper = Some(first.clone());
        assert_eq!(config.next_wallpaper(), Some(last.clone()));
        config.wallpaper = Some(last.clone());
        assert_eq!(config.next_wallpaper(), Some(first.clone()));
        fs::remove_file(first).unwrap();
        assert_eq!(config.next_wallpaper(), None);
        fs::remove_file(last).unwrap();
    }

    #[gtk::test]
    fn desktop_preferences_survive_changes_by_another_manager() {
        let path = temporary_path("desktop-preferences");
        let settings = ThemeManager::install_with_path(path.clone());
        let shell = ThemeManager::install_with_path(path.clone());
        settings.set_wallpaper_playlist(vec!["/a.png".into(), "/b.png".into()]);
        settings.set_wallpaper_interval_secs(900);
        settings.set_wallpaper_transition(WallpaperTransition::SlideLeft);
        settings.set_desktop_icons_enabled(false);
        shell.set_wallpaper(Some("/b.png".into()));
        settings.set_panel_size(PanelSize::Large);
        assert!(spin_until(Duration::from_secs(3), || {
            settings.wallpaper() == Some("/b.png".into())
                && shell.wallpaper_playlist() == settings.wallpaper_playlist()
                && shell.wallpaper_interval_secs() == 900
                && shell.wallpaper_transition() == WallpaperTransition::SlideLeft
                && !shell.desktop_icons_enabled()
        }));
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn desktop_defaults_and_effects_round_trip() {
        let old = Appearance::parse(
            "wallpaper=/old.png\nwallpaper_interval_secs=-1\ndesktop_icons_enabled=oops",
        );
        assert!(old.desktop_icons_enabled && old.wallpaper_playlist.is_empty());
        assert_eq!(old.wallpaper_interval_secs, 0);
        assert_eq!(old.wallpaper_transition, WallpaperTransition::Crossfade);
        for wallpaper_transition in WallpaperTransition::ALL {
            let config = Appearance {
                wallpaper_transition,
                ..old.clone()
            };
            assert_eq!(Appearance::parse(&config.to_config()), config);
        }
    }

    #[test]
    fn wallpaper_tint_round_trips_and_defaults_off() {
        assert!(!Appearance::default().wallpaper_tint);
        // Older files without the new key keep clean Solid chrome: Mica-style
        // wallpaper tinting is opt-in.
        assert!(!Appearance::parse("accent=#2f6bed\nsurface_mode=solid\n").wallpaper_tint);
        assert!(!Appearance::parse("wallpaper_tint=maybe\n").wallpaper_tint);

        let written = Appearance {
            wallpaper_tint: true,
            ..Appearance::default()
        };
        let config = written.to_config();
        assert!(config.contains("wallpaper_tint=true"), "{config}");
        assert_eq!(Appearance::parse(&config), written);

        for value in ["true", "1", "on", "off", "0", "false"] {
            let expected = matches!(value, "true" | "1" | "on");
            assert_eq!(
                Appearance::parse(&format!("wallpaper_tint={value}\n")).wallpaper_tint,
                expected
            );
            assert_eq!(
                Appearance::parse(&format!("wallpaper-tint={value}\n")).wallpaper_tint,
                expected
            );
        }

        // A file that enabled both Solid tint sources keeps the accent tint;
        // the palette never sees both.
        let path = temporary_path("tint-exclusion");
        fs::write(
            &path,
            "tinted_surfaces=true\nwallpaper_tint=true\nsurface_mode=solid\n",
        )
        .expect("write appearance");
        let loaded = load_appearance(&path);
        assert!(loaded.tinted_surfaces);
        assert!(!loaded.wallpaper_tint);
        let _ = fs::remove_file(path);
    }

    #[gtk::test]
    fn reloading_a_legacy_both_tints_file_keeps_the_accent_tint() {
        if !gtk_display_ready() {
            eprintln!("no display; skipping the GTK reload test");
            return;
        }
        let path = temporary_path("reload-tint-exclusion");
        fs::write(
            &path,
            "tinted_surfaces=false\nwallpaper_tint=false\nsurface_mode=solid\n",
        )
        .expect("seed appearance");
        let manager = ThemeManager::install_with_path(path.clone());
        assert!(!manager.tinted_surfaces());
        assert!(!manager.wallpaper_tint());

        // Another process (or a hand edit) writes a legacy file claiming both
        // tint sources. The accent tint must win and the wallpaper tint must
        // be cleared, exactly as `load_appearance` and the live switches do.
        fs::write(
            &path,
            "tinted_surfaces=true\nwallpaper_tint=true\nsurface_mode=solid\n",
        )
        .expect("legacy appearance");
        assert!(
            spin_until(Duration::from_secs(3), || {
                manager.tinted_surfaces() && !manager.wallpaper_tint()
            }),
            "reload did not normalize the mutually exclusive tint sources"
        );
        let _ = fs::remove_file(path);
    }

    fn solid_pixbuf(red: u8, green: u8, blue: u8) -> gdk_pixbuf::Pixbuf {
        let pixbuf =
            gdk_pixbuf::Pixbuf::new(gdk_pixbuf::Colorspace::Rgb, true, 8, 4, 4).expect("pixbuf");
        for y in 0..4 {
            for x in 0..4 {
                pixbuf.put_pixel(x, y, red, green, blue, 255);
            }
        }
        pixbuf
    }

    #[test]
    fn wallpaper_sampler_extracts_a_muted_dominant_tone() {
        let blue = sample_pixbuf_tone(&solid_pixbuf(20, 60, 220)).expect("blue tone");
        assert!(
            (215..=235).contains(&blue.hue),
            "expected blue hue, got {blue:?}"
        );
        assert!(
            (20..=30).contains(&blue.saturation),
            "saturation must be muted: {blue:?}"
        );
        assert!(blue.luminance >= 12 && blue.luminance <= 88, "{blue:?}");

        let grey = sample_pixbuf_tone(&solid_pixbuf(128, 128, 128)).expect("grey tone");
        assert_eq!(grey.saturation, 0);
        assert_eq!(grey.hue, 0);

        // Dominant hue wins over a minority complementary color.
        let pixels = [
            255_u8, 0, 0, 255, // red
            255, 0, 0, 255, // red
            0, 255, 0, 255, // green
        ];
        let dominant = sample_pixel_tone(&pixels, 3, 1, 12, 4).expect("dominant tone");
        assert!(
            dominant.hue <= 5 || dominant.hue >= 355,
            "expected red to dominate, got {dominant:?}"
        );
        assert!((20..=30).contains(&dominant.saturation), "{dominant:?}");

        // Transparent pixels are ignored; an all-transparent grid has no tone.
        let transparent =
            gdk_pixbuf::Pixbuf::new(gdk_pixbuf::Colorspace::Rgb, true, 8, 2, 2).expect("pixbuf");
        for y in 0..2 {
            for x in 0..2 {
                transparent.put_pixel(x, y, 255, 0, 0, 0);
            }
        }
        assert_eq!(sample_pixbuf_tone(&transparent), None);

        // Rowstride padding and three-channel data are handled.
        let mut padded = vec![0_u8; 10];
        padded[2] = 255;
        padded[5] = 255;
        let padded_tone = sample_pixel_tone(&padded, 2, 1, 10, 3).expect("padded tone");
        assert_eq!(padded_tone.hue, 240);
        assert!(padded_tone.saturation > 0);
    }

    #[test]
    fn wallpaper_sampler_file_fallback_and_success() {
        assert_eq!(
            sample_wallpaper_file(Path::new("/nonexistent/delima-wallpaper.png")),
            None
        );

        let path =
            std::env::temp_dir().join(format!("tupai-wallpaper-tone-{}.png", std::process::id()));
        solid_pixbuf(240, 160, 40)
            .savev(&path, "png", &[])
            .expect("write sample wallpaper");
        let tone = sample_wallpaper_file(&path).expect("decoded tone");
        assert!(
            (25..=45).contains(&tone.hue),
            "expected warm orange hue, got {tone:?}"
        );
        assert!(tone.saturation <= 30);
        let _ = fs::remove_file(path);
    }

    #[gtk::test]
    fn wallpaper_tone_is_sampled_async_and_cached() {
        if !gtk_display_ready() {
            eprintln!("no display; skipping the wallpaper sampling test");
            return;
        }
        let settings = gtk::Settings::default().expect("GtkSettings");
        let initial_font = settings.gtk_font_name().map(|value| value.to_string());
        let initial_icon = settings
            .gtk_icon_theme_name()
            .map(|value| value.to_string());
        let initial_dark = settings.is_gtk_application_prefer_dark_theme();
        let image =
            std::env::temp_dir().join(format!("tupai-wallpaper-async-{}.png", std::process::id()));
        solid_pixbuf(30, 110, 220)
            .savev(&image, "png", &[])
            .expect("write sample wallpaper");
        let path = temporary_path("wallpaper-tone");
        save_appearance(
            &path,
            Appearance {
                surface_mode: SurfaceMode::Solid,
                color_scheme: ColorScheme::Dark,
                wallpaper: Some(image.clone()),
                wallpaper_tint: true,
                ..Appearance::default()
            },
        )
        .expect("seed");
        let manager = ThemeManager::install_with_path(path.clone());
        assert!(manager.wallpaper_tint());
        assert!(
            spin_until(Duration::from_secs(5), || {
                manager
                    .state
                    .tone_cache
                    .borrow()
                    .as_ref()
                    .is_some_and(|(_, tone)| tone.is_some())
            }),
            "async wallpaper sample never completed"
        );
        let first_key = manager
            .state
            .tone_cache
            .borrow()
            .as_ref()
            .map(|(key, _)| key.clone())
            .expect("cached tone");
        assert!(first_key.path == image);
        assert!(first_key.dark);

        // Re-applying with the same path, mtime and scheme reuses the cache
        // instead of starting another sample.
        assert_eq!(
            manager.resolve_wallpaper_tone(true, SurfaceMode::Solid, true),
            manager
                .state
                .tone_cache
                .borrow()
                .as_ref()
                .and_then(|(_, tone)| *tone)
        );
        assert!(manager.state.tone_pending.borrow().is_none());

        // Toggling the tint off cancels and falls back to clean Solid chrome.
        manager.set_wallpaper_tint(false);
        assert!(!manager.wallpaper_tint());
        assert_eq!(
            manager.resolve_wallpaper_tone(true, SurfaceMode::Solid, false),
            None
        );

        manager.set_wallpaper_tint(true);
        assert_eq!(
            manager.resolve_wallpaper_tone(true, SurfaceMode::Solid, true),
            manager
                .state
                .tone_cache
                .borrow()
                .as_ref()
                .and_then(|(_, tone)| *tone)
        );
        let _ = fs::remove_file(path);
        let _ = fs::remove_file(image);
        settings.set_gtk_font_name(initial_font.as_deref());
        settings.set_gtk_icon_theme_name(initial_icon.as_deref());
        settings.set_gtk_application_prefer_dark_theme(initial_dark);
    }
}
