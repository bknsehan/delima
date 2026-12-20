//! Terminal color palette derived live from the Tupai appearance.
//!
//! The palette keeps the terminal's own background, foreground, ANSI colors
//! and selection readable while the chrome follows `appearance.conf`. Cursor
//! and selection colors are checked against WCAG 2.1 contrast ratios, so an
//! arbitrary accent can never make the caret or selected text disappear.

use tupai::{AccentColor, SurfaceMode};

/// Lowest backdrop alpha used for terminal text, in percent.
///
/// Below this the desktop starts to compete with glyphs; the chrome can
/// be airier because it carries no body text.
pub const ALPHA_FLOOR: u8 = 82;

/// One opaque sRGB color.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct Rgb {
    /// Red channel.
    pub r: u8,
    /// Green channel.
    pub g: u8,
    /// Blue channel.
    pub b: u8,
}

impl Rgb {
    /// Builds a color from its channels.
    #[must_use]
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }

    /// Parses `#RRGGBB` or `#RGB`.
    #[must_use]
    pub fn from_hex(value: &str) -> Option<Self> {
        let hex = value.trim().trim_start_matches('#');
        match hex.len() {
            3 => {
                let mut digits = hex.chars();
                let r = digits.next()?.to_digit(16)? as u8 * 17;
                let g = digits.next()?.to_digit(16)? as u8 * 17;
                let b = digits.next()?.to_digit(16)? as u8 * 17;
                Some(Self::new(r, g, b))
            }
            6 => Some(Self::new(
                u8::from_str_radix(&hex[0..2], 16).ok()?,
                u8::from_str_radix(&hex[2..4], 16).ok()?,
                u8::from_str_radix(&hex[4..6], 16).ok()?,
            )),
            _ => None,
        }
    }

    /// Builds from a Tupai accent.
    #[must_use]
    pub const fn from_accent(accent: AccentColor) -> Self {
        Self::new(accent.r, accent.g, accent.b)
    }

    /// `#rrggbb` spelling.
    #[must_use]
    pub fn to_hex(self) -> String {
        format!("#{:02x}{:02x}{:02x}", self.r, self.g, self.b)
    }

    /// Cairo components in `0.0..=1.0`.
    #[must_use]
    pub fn components(self) -> (f64, f64, f64) {
        (
            f64::from(self.r) / 255.0,
            f64::from(self.g) / 255.0,
            f64::from(self.b) / 255.0,
        )
    }

    /// WCAG 2.1 relative luminance (`0.0..=1.0`).
    #[must_use]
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

    /// WCAG 2.1 contrast ratio against `other`, in `1.0..=21.0`.
    #[must_use]
    pub fn contrast(self, other: Self) -> f64 {
        let (a, b) = (self.relative_luminance(), other.relative_luminance());
        let (darker, lighter) = if a < b { (a, b) } else { (b, a) };
        (lighter + 0.05) / (darker + 0.05)
    }

    /// Linear interpolation, `t = 0.0` returns `self`.
    #[must_use]
    pub fn mix(self, other: Self, t: f64) -> Self {
        let t = t.clamp(0.0, 1.0);
        let channel =
            |a: u8, b: u8| (f64::from(a) + (f64::from(b) - f64::from(a)) * t).round() as u8;
        Self::new(
            channel(self.r, other.r),
            channel(self.g, other.g),
            channel(self.b, other.b),
        )
    }

    /// Moves the color away from `background` until it reaches `target`
    /// contrast, preferring the direction that needs the least change.
    #[must_use]
    pub fn ensure_contrast(self, background: Self, target: f64) -> Self {
        if self.contrast(background) >= target {
            return self;
        }
        // Walk toward black and toward white, keeping whichever first reaches
        // the target. Both paths are monotonic in luminance.
        let black = Self::new(0, 0, 0);
        let white = Self::new(255, 255, 255);
        let toward_black = (1..=32).find_map(|step| {
            let candidate = self.mix(black, f64::from(step) / 32.0);
            (candidate.contrast(background) >= target).then_some(candidate)
        });
        let toward_white = (1..=32).find_map(|step| {
            let candidate = self.mix(white, f64::from(step) / 32.0);
            (candidate.contrast(background) >= target).then_some(candidate)
        });
        match (toward_black, toward_white) {
            (Some(black), Some(white)) => {
                if self.mix(black, 1.0) == black && self.contrast(black) >= self.contrast(white) {
                    black
                } else {
                    white
                }
            }
            (Some(color), None) | (None, Some(color)) => color,
            (None, None) => white,
        }
    }
}

/// The complete terminal palette for one appearance snapshot.
#[derive(Clone, Debug)]
pub struct Palette {
    /// Terminal background (alpha handled by [`Self::background_alpha`]).
    pub background: Rgb,
    /// Default text color.
    pub foreground: Rgb,
    /// Block/beam cursor color.
    pub cursor: Rgb,
    /// Text drawn over a focused block cursor.
    pub cursor_foreground: Rgb,
    /// Selection fill.
    pub selection_background: Rgb,
    /// Text drawn on a selection.
    pub selection_foreground: Rgb,
    /// Search match fill.
    pub search_background: Rgb,
    /// Current search match fill.
    pub search_current_background: Rgb,
    /// Accent used by the smear and links.
    pub accent: Rgb,
    /// ANSI 0..=15 colors.
    pub ansi: [Rgb; 16],
    /// Background opacity (`1.0` for opaque chrome).
    pub background_alpha: f64,
}

/// Dark ANSI palette (One Dark-inspired, tuned for a near-black background).
const DARK_ANSI: [&str; 16] = [
    "#1f2229", "#e06c75", "#98c379", "#e5c07b", "#61afef", "#c678dd", "#56b6c2", "#c8ccd4",
    "#5c6370", "#ef7b85", "#a9d68a", "#f0cd8e", "#7cc0f5", "#d68ee6", "#6fcbd6", "#f2f4f8",
];

/// Light ANSI palette (Tango-derived, tuned for a near-white background).
const LIGHT_ANSI: [&str; 16] = [
    "#2e3436", "#c01c28", "#26a269", "#a2731a", "#1c71d8", "#a347ba", "#1a8f8f", "#5e5c64",
    "#77767b", "#e01b24", "#2ec27e", "#c8880a", "#3584e4", "#c061cb", "#33c4c4", "#8a8a91",
];

impl Palette {
    /// Builds a palette for the active Tupai appearance.
    ///
    /// `glass_opacity` is a percentage from `appearance.conf`; it only affects
    /// the backdrop alpha, never the text color.
    #[must_use]
    pub fn for_theme(
        dark: bool,
        accent: AccentColor,
        tinted: bool,
        surface: SurfaceMode,
        glass_opacity: u8,
    ) -> Self {
        let accent = Rgb::from_accent(accent);
        let (mut background, foreground) = if dark {
            (Rgb::new(0x10, 0x12, 0x17), Rgb::new(0xdc, 0xe1, 0xea))
        } else {
            (Rgb::new(0xfb, 0xfb, 0xfd), Rgb::new(0x1d, 0x20, 0x27))
        };
        if tinted {
            background = background.mix(accent, if dark { 0.07 } else { 0.045 });
        }

        let table = if dark { DARK_ANSI } else { LIGHT_ANSI };
        let mut ansi = [background; 16];
        for (slot, hex) in ansi.iter_mut().zip(table) {
            *slot = Rgb::from_hex(hex).unwrap_or(foreground);
        }

        let cursor = accent.ensure_contrast(background, 3.0);
        // Text inside a block cursor needs the same guaranteed contrast the
        // selection gets; otherwise an accent cursor can swallow the glyph.
        let cursor_foreground = if dark {
            Rgb::new(0x0c, 0x0e, 0x13)
        } else {
            Rgb::new(0xf7, 0xf8, 0xfb)
        }
        .ensure_contrast(cursor, 4.5);
        // A dark selection fill keeps light text readable; a light selection
        // fill needs dark text. Derive both from the accent and verify.
        let selection_background = if dark {
            background.mix(accent, 0.38)
        } else {
            background.mix(accent, 0.24)
        };
        let selection_foreground = if dark {
            Rgb::new(0xf4, 0xf6, 0xfb)
        } else {
            Rgb::new(0x0c, 0x0e, 0x13)
        }
        .ensure_contrast(selection_background, 4.5);

        let search_background = if dark {
            background.mix(Rgb::new(0xf5, 0xc5, 0x42), 0.30)
        } else {
            background.mix(Rgb::new(0xf5, 0xc5, 0x42), 0.45)
        };
        let search_current_background = if dark {
            background.mix(accent, 0.62)
        } else {
            background.mix(accent, 0.45)
        };

        // Text needs a denser backdrop than chrome does. The chrome slider can
        // go down to 20% because a header holds one short label; a terminal
        // holds body text over whatever the desktop is showing, so the tint
        // stops at `ALPHA_FLOOR` and the pane stays readable while the backdrop
        // still reads as glass.
        let background_alpha = if surface.translucent() {
            f64::from(glass_opacity.clamp(ALPHA_FLOOR, 95)) / 100.0
        } else {
            1.0
        };

        Self {
            background,
            foreground,
            cursor,
            cursor_foreground,
            selection_background,
            selection_foreground,
            search_background,
            search_current_background,
            accent,
            ansi,
            background_alpha,
        }
    }

    /// ANSI color for `index` (0..=15), falling back to the foreground.
    #[must_use]
    pub fn ansi_color(&self, index: u8) -> Rgb {
        self.ansi
            .get(usize::from(index))
            .copied()
            .unwrap_or(self.foreground)
    }

    /// One of the 256 xterm palette entries.
    #[must_use]
    pub fn indexed_color(&self, index: u8) -> Rgb {
        if index < 16 {
            return self.ansi_color(index);
        }
        if index < 232 {
            let index = u32::from(index) - 16;
            let levels = [0u8, 95, 135, 175, 215, 255];
            let r = levels[(index / 36) as usize % 6];
            let g = levels[(index / 6) as usize % 6];
            let b = levels[index as usize % 6];
            return Rgb::new(r, g, b);
        }
        let level = 8 + (u32::from(index) - 232) * 10;
        let level = u8::try_from(level).unwrap_or(255);
        Rgb::new(level, level, level)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PRESETS: [AccentColor; 6] = [
        AccentColor::OCEAN,
        AccentColor::DELIMA,
        AccentColor::VIOLET,
        AccentColor::EMERALD,
        AccentColor::AMBER,
        AccentColor::ROSE,
    ];

    #[test]
    fn parses_and_prints_hex() {
        assert_eq!(Rgb::from_hex("#2f6bed"), Some(Rgb::new(0x2f, 0x6b, 0xed)));
        assert_eq!(Rgb::from_hex("abc"), Some(Rgb::new(0xaa, 0xbb, 0xcc)));
        assert_eq!(Rgb::new(1, 2, 3).to_hex(), "#010203");
    }

    #[test]
    fn maps_light_and_dark_palettes() {
        let dark = Palette::for_theme(true, AccentColor::OCEAN, false, SurfaceMode::Solid, 68);
        let light = Palette::for_theme(false, AccentColor::OCEAN, false, SurfaceMode::Solid, 68);
        assert!(dark.background.relative_luminance() < 0.05);
        assert!(light.background.relative_luminance() > 0.85);
        assert!(dark.foreground.contrast(dark.background) >= 7.0);
        assert!(light.foreground.contrast(light.background) >= 7.0);
        assert_eq!(dark.background_alpha, 1.0);
    }

    #[test]
    fn cursor_and_selection_stay_readable_for_every_accent() {
        for dark in [false, true] {
            for accent in PRESETS {
                let palette = Palette::for_theme(dark, accent, true, SurfaceMode::Transparent, 68);
                assert!(
                    palette.cursor.contrast(palette.background) >= 3.0,
                    "cursor contrast for {accent:?} dark={dark}"
                );
                assert!(
                    palette.cursor_foreground.contrast(palette.cursor) >= 4.5,
                    "cursor text contrast for {accent:?} dark={dark}"
                );
                assert!(
                    palette
                        .selection_foreground
                        .contrast(palette.selection_background)
                        >= 4.5,
                    "selection contrast for {accent:?} dark={dark}"
                );
                assert!(
                    palette.foreground.contrast(palette.selection_background) >= 3.0,
                    "default text on selection for {accent:?} dark={dark}"
                );
            }
        }
    }

    #[test]
    fn translucent_mode_lowers_the_backdrop_alpha() {
        let transparent = Palette::for_theme(
            true,
            AccentColor::OCEAN,
            false,
            SurfaceMode::Transparent,
            68,
        );
        let solid = Palette::for_theme(true, AccentColor::OCEAN, false, SurfaceMode::Solid, 95);
        assert!((transparent.background_alpha - 0.82).abs() < 1e-9);
        assert_eq!(solid.background_alpha, 1.0);
        // A high slider value still lightens the pane.
        let airy = Palette::for_theme(
            true,
            AccentColor::OCEAN,
            false,
            SurfaceMode::Transparent,
            95,
        );
        assert!((airy.background_alpha - 0.95).abs() < 1e-9);
    }

    #[test]
    fn maps_256_color_cube_and_grayscale() {
        let palette = Palette::for_theme(true, AccentColor::OCEAN, false, SurfaceMode::Solid, 68);
        assert_eq!(palette.indexed_color(1), palette.ansi[1]);
        assert_eq!(palette.indexed_color(16), Rgb::new(0, 0, 0));
        assert_eq!(palette.indexed_color(231), Rgb::new(255, 255, 255));
        assert_eq!(palette.indexed_color(232), Rgb::new(8, 8, 8));
        assert_eq!(palette.indexed_color(255), Rgb::new(238, 238, 238));
    }

    #[test]
    fn ensure_contrast_moves_away_from_background() {
        let background = Rgb::new(0x10, 0x12, 0x17);
        let near = Rgb::new(0x14, 0x16, 0x1c);
        let fixed = near.ensure_contrast(background, 3.0);
        assert!(fixed.contrast(background) >= 3.0);
        assert_eq!(near.ensure_contrast(background, 1.0), near);
    }
}
