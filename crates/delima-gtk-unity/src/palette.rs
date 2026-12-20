//! Resolved palette for external GTK applications.
//!
//! Tupai windows are allowed to be translucent. Stock GTK3, GTK4 and
//! Libadwaita clients cannot draw DELIMA glass, so every surface token emitted
//! here is an opaque `#rrggbb` color: a translucent headerbar in a foreign
//! toolkit would be a hole straight through to the wallpaper.
//!
//! The tone formulas mirror `tupai::css` exactly. Neutral surfaces are copied
//! verbatim from `tupai::css::neutral_tokens` (that module is private, so the
//! literals live here) and tinted surfaces call the very same
//! [`AccentColor::tinted_tone`] saturation/lightness pairs.

use gtk::gio;
use gtk::gio::prelude::SettingsExt;
use tupai::{AccentColor, Appearance, ColorScheme};

/// One resolved palette, ready to be emitted as GTK CSS tokens.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Palette {
    /// Whether the palette is the dark one.
    pub dark: bool,
    /// Whether surfaces borrow the accent hue.
    pub tinted: bool,
    /// Primary accent.
    pub accent: String,
    /// Hover shade of the accent.
    pub accent_hover: String,
    /// Pressed shade of the accent.
    pub accent_active: String,
    /// Legible text/icon color on the accent.
    pub on_accent: String,
    /// Opaque composite of the accent at 18% over the content surface.
    pub accent_soft: String,
    /// Window background.
    pub bg: String,
    /// Text view / content column background.
    pub content: String,
    /// Headerbar and sidebar background.
    pub chrome: String,
    /// Cards, popovers and other elevated surfaces.
    pub surface: String,
    /// Primary text.
    pub text: String,
    /// Secondary text.
    pub text_muted: String,
    /// Hairline border.
    pub border: String,
    /// Emphasised border.
    pub border_strong: String,
    /// Hover fill.
    pub hover: String,
    /// Active/pressed fill.
    pub active: String,
    /// Switch track.
    pub switch_track: String,
    /// Destructive action color.
    pub destructive: String,
}

/// Neutral (untinted) tokens, verbatim from `tupai::css::neutral_tokens`.
struct Neutral {
    bg: &'static str,
    content: &'static str,
    chrome: &'static str,
    surface: &'static str,
    text: &'static str,
    text_muted: &'static str,
    border: &'static str,
    border_strong: &'static str,
    hover: &'static str,
    active: &'static str,
    switch_track: &'static str,
    destructive: &'static str,
}

const DARK_NEUTRAL: Neutral = Neutral {
    bg: "#19191c",
    content: "#1d1d21",
    chrome: "#232327",
    surface: "#202024",
    text: "#f0f0f3",
    text_muted: "#a2a2ac",
    border: "#33333a",
    border_strong: "#414149",
    hover: "#2c2c32",
    active: "#34343b",
    switch_track: "#45454e",
    destructive: "#ff5f5f",
};

const LIGHT_NEUTRAL: Neutral = Neutral {
    bg: "#f6f6f7",
    content: "#ffffff",
    chrome: "#f1f1f3",
    surface: "#ffffff",
    text: "#1c1c1e",
    text_muted: "#6e6e76",
    border: "#d8d8de",
    border_strong: "#c6c6cd",
    hover: "#ececef",
    active: "#e2e2e6",
    switch_track: "#b9b9c2",
    destructive: "#d93f3f",
};

/// Alpha tupai gives `cr_accent_soft`; composited here into an opaque tone.
const SOFT_ALPHA: f64 = 0.18;

impl Palette {
    /// Resolves the palette, querying the desktop for [`ColorScheme::System`].
    #[must_use]
    pub fn resolve(appearance: &Appearance) -> Self {
        Self::resolve_with_system(appearance, system_is_dark())
    }

    /// Resolves the palette with an explicit system preference.
    ///
    /// Tests pass the flag directly so they never read (or depend on) the
    /// machine's GNOME settings.
    #[must_use]
    pub fn resolve_with_system(appearance: &Appearance, system_dark: bool) -> Self {
        let dark = match appearance.color_scheme {
            ColorScheme::Light => false,
            ColorScheme::Dark => true,
            ColorScheme::System => system_dark,
        };
        let accent = appearance.accent;
        let tinted = appearance.tinted_surfaces;
        let neutral = if dark { &DARK_NEUTRAL } else { &LIGHT_NEUTRAL };
        let tone =
            |saturation: f64, lightness: f64| accent.tinted_tone(saturation, lightness).to_hex();
        let (bg, content, chrome, surface, border, border_strong, hover, active, switch_track) =
            if tinted {
                if dark {
                    (
                        tone(0.16, 0.105),
                        tone(0.17, 0.125),
                        tone(0.18, 0.145),
                        tone(0.17, 0.13),
                        tone(0.16, 0.215),
                        tone(0.15, 0.27),
                        tone(0.17, 0.18),
                        tone(0.17, 0.22),
                        tone(0.14, 0.29),
                    )
                } else {
                    (
                        tone(0.32, 0.935),
                        tone(0.36, 0.96),
                        tone(0.34, 0.905),
                        tone(0.38, 0.975),
                        tone(0.26, 0.81),
                        tone(0.22, 0.73),
                        tone(0.30, 0.885),
                        tone(0.28, 0.845),
                        tone(0.20, 0.70),
                    )
                }
            } else {
                (
                    neutral.bg.to_string(),
                    neutral.content.to_string(),
                    neutral.chrome.to_string(),
                    neutral.surface.to_string(),
                    neutral.border.to_string(),
                    neutral.border_strong.to_string(),
                    neutral.hover.to_string(),
                    neutral.active.to_string(),
                    neutral.switch_track.to_string(),
                )
            };
        let accent_soft = blend_over(&content, accent, SOFT_ALPHA);
        Self {
            dark,
            tinted,
            accent: accent.to_hex(),
            accent_hover: accent.hover(dark).to_hex(),
            accent_active: accent.active(dark).to_hex(),
            on_accent: accent.on_accent().to_string(),
            accent_soft,
            bg,
            content,
            chrome,
            surface,
            text: neutral.text.to_string(),
            text_muted: neutral.text_muted.to_string(),
            border,
            border_strong,
            hover,
            active,
            switch_track,
            destructive: neutral.destructive.to_string(),
        }
    }
}

/// Composites `overlay` at `alpha` over an opaque `base` hex color.
fn blend_over(base: &str, overlay: AccentColor, alpha: f64) -> String {
    let base = AccentColor::from_hex(base).unwrap_or(AccentColor::from_rgb(0, 0, 0));
    let alpha = alpha.clamp(0.0, 1.0);
    let channel = |from: u8, to: u8| {
        (f64::from(from) * (1.0 - alpha) + f64::from(to) * alpha)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    AccentColor::from_rgb(
        channel(base.r, overlay.r),
        channel(base.g, overlay.g),
        channel(base.b, overlay.b),
    )
    .to_hex()
}

/// Whether the effective palette for `appearance` is dark.
#[must_use]
pub fn resolve_dark(appearance: &Appearance) -> bool {
    match appearance.color_scheme {
        ColorScheme::Light => false,
        ColorScheme::Dark => true,
        ColorScheme::System => system_is_dark(),
    }
}

/// Whether `org.gnome.desktop.interface color-scheme` asks for dark.
///
/// Reads through GIO only; when the schema or key is unavailable (headless
/// sessions and containers) there is no preference and DELIMA's default look
/// is dark. Never spawns a `gsettings` subprocess, so it is safe to call from
/// the portal main loop.
#[must_use]
pub fn system_is_dark() -> bool {
    system_is_dark_with(gnome_color_scheme().as_deref())
}

/// Interprets a raw `color-scheme` value.
///
/// `None` and empty values mean "unavailable", which resolves dark; `default`
/// and `prefer-light` resolve light.
#[must_use]
pub fn system_is_dark_with(value: Option<&str>) -> bool {
    match value.map(str::trim).filter(|value| !value.is_empty()) {
        Some(value) => value.trim_matches('\'').trim() == "prefer-dark",
        None => true,
    }
}

/// Reads `org.gnome.desktop.interface color-scheme` through GIO.
fn gnome_color_scheme() -> Option<String> {
    let source = gio::SettingsSchemaSource::default()?;
    let schema = source.lookup("org.gnome.desktop.interface", true)?;
    if !schema.has_key("color-scheme") {
        return None;
    }
    let settings = gio::Settings::new("org.gnome.desktop.interface");
    let value = settings.string("color-scheme");
    (!value.is_empty()).then(|| value.to_string())
}

#[cfg(test)]
mod tests {
    use super::{Palette, blend_over, resolve_dark, system_is_dark_with};
    use tupai::{AccentColor, Appearance, ColorScheme};

    fn appearance(color_scheme: ColorScheme, tinted_surfaces: bool) -> Appearance {
        Appearance {
            accent: AccentColor::OCEAN,
            color_scheme,
            tinted_surfaces,
            ..Appearance::default()
        }
    }

    #[test]
    fn neutral_dark_tokens_match_tupai_verbatim() {
        let palette = Palette::resolve_with_system(&appearance(ColorScheme::Dark, false), true);
        assert!(palette.dark);
        assert!(!palette.tinted);
        assert_eq!(palette.bg, "#19191c");
        assert_eq!(palette.content, "#1d1d21");
        assert_eq!(palette.chrome, "#232327");
        assert_eq!(palette.surface, "#202024");
        assert_eq!(palette.text, "#f0f0f3");
        assert_eq!(palette.text_muted, "#a2a2ac");
        assert_eq!(palette.border, "#33333a");
        assert_eq!(palette.border_strong, "#414149");
        assert_eq!(palette.hover, "#2c2c32");
        assert_eq!(palette.active, "#34343b");
        assert_eq!(palette.switch_track, "#45454e");
        assert_eq!(palette.destructive, "#ff5f5f");
    }

    #[test]
    fn neutral_light_tokens_match_tupai_verbatim() {
        let palette = Palette::resolve_with_system(&appearance(ColorScheme::Light, false), true);
        assert!(!palette.dark);
        assert_eq!(palette.bg, "#f6f6f7");
        assert_eq!(palette.content, "#ffffff");
        assert_eq!(palette.chrome, "#f1f1f3");
        assert_eq!(palette.surface, "#ffffff");
        assert_eq!(palette.text, "#1c1c1e");
        assert_eq!(palette.text_muted, "#6e6e76");
        assert_eq!(palette.border, "#d8d8de");
        assert_eq!(palette.border_strong, "#c6c6cd");
        assert_eq!(palette.hover, "#ececef");
        assert_eq!(palette.active, "#e2e2e6");
        assert_eq!(palette.switch_track, "#b9b9c2");
        assert_eq!(palette.destructive, "#d93f3f");
    }

    #[test]
    fn tinted_surfaces_use_tupai_saturation_and_lightness() {
        let accent = AccentColor::VIOLET;
        let mut dark = appearance(ColorScheme::Dark, true);
        dark.accent = accent;
        let palette = Palette::resolve_with_system(&dark, true);
        assert!(palette.tinted);
        assert_eq!(palette.bg, accent.tinted_tone(0.16, 0.105).to_hex());
        assert_eq!(palette.content, accent.tinted_tone(0.17, 0.125).to_hex());
        assert_eq!(palette.chrome, accent.tinted_tone(0.18, 0.145).to_hex());
        assert_eq!(palette.surface, accent.tinted_tone(0.17, 0.13).to_hex());
        assert_eq!(palette.border, accent.tinted_tone(0.16, 0.215).to_hex());
        assert_eq!(
            palette.border_strong,
            accent.tinted_tone(0.15, 0.27).to_hex()
        );
        assert_eq!(palette.hover, accent.tinted_tone(0.17, 0.18).to_hex());
        assert_eq!(palette.active, accent.tinted_tone(0.17, 0.22).to_hex());
        assert_eq!(
            palette.switch_track,
            accent.tinted_tone(0.14, 0.29).to_hex()
        );

        let mut light = appearance(ColorScheme::Light, true);
        light.accent = accent;
        let palette = Palette::resolve_with_system(&light, false);
        assert_eq!(palette.bg, accent.tinted_tone(0.32, 0.935).to_hex());
        assert_eq!(palette.content, accent.tinted_tone(0.36, 0.96).to_hex());
        assert_eq!(palette.chrome, accent.tinted_tone(0.34, 0.905).to_hex());
        assert_eq!(palette.surface, accent.tinted_tone(0.38, 0.975).to_hex());
        assert_eq!(palette.border, accent.tinted_tone(0.26, 0.81).to_hex());
        assert_eq!(
            palette.border_strong,
            accent.tinted_tone(0.22, 0.73).to_hex()
        );
        assert_eq!(palette.hover, accent.tinted_tone(0.30, 0.885).to_hex());
        assert_eq!(palette.active, accent.tinted_tone(0.28, 0.845).to_hex());
        assert_eq!(
            palette.switch_track,
            accent.tinted_tone(0.20, 0.70).to_hex()
        );
    }

    #[test]
    fn accent_tokens_match_tupai_shading() {
        let accent = AccentColor::DELIMA;
        let mut dark = appearance(ColorScheme::Dark, false);
        dark.accent = accent;
        let palette = Palette::resolve_with_system(&dark, true);
        assert_eq!(palette.accent, accent.to_hex());
        assert_eq!(palette.accent_hover, accent.hover(true).to_hex());
        assert_eq!(palette.accent_active, accent.active(true).to_hex());
        assert_eq!(palette.on_accent, accent.on_accent());

        let mut light = appearance(ColorScheme::Light, false);
        light.accent = accent;
        let palette = Palette::resolve_with_system(&light, false);
        assert_eq!(palette.accent_hover, accent.hover(false).to_hex());
        assert_eq!(palette.accent_active, accent.active(false).to_hex());
    }

    #[test]
    fn soft_accent_is_an_opaque_blend_not_an_alpha() {
        let accent = AccentColor::EMERALD;
        let mut appearance = appearance(ColorScheme::Dark, false);
        appearance.accent = accent;
        let palette = Palette::resolve_with_system(&appearance, true);
        assert_eq!(
            palette.accent_soft,
            blend_over(&palette.content, accent, 0.18)
        );
        assert!(!palette.accent_soft.contains("alpha"));
        assert_eq!(palette.accent_soft.len(), 7);
        assert!(palette.accent_soft.starts_with('#'));
    }

    #[test]
    fn system_scheme_resolution_defaults_to_dark() {
        assert!(system_is_dark_with(None));
        assert!(system_is_dark_with(Some("")));
        assert!(system_is_dark_with(Some("prefer-dark")));
        assert!(system_is_dark_with(Some("'prefer-dark'")));
        assert!(!system_is_dark_with(Some("default")));
        assert!(!system_is_dark_with(Some("prefer-light")));
        assert!(!system_is_dark_with(Some("'default'")));
    }

    #[test]
    fn explicit_schemes_ignore_the_system_preference() {
        assert!(!resolve_dark(&appearance(ColorScheme::Light, false)));
        assert!(resolve_dark(&appearance(ColorScheme::Dark, false)));
    }

    #[test]
    fn system_scheme_follows_the_system_flag() {
        let system = appearance(ColorScheme::System, false);
        assert!(Palette::resolve_with_system(&system, true).dark);
        assert!(!Palette::resolve_with_system(&system, false).dark);
    }
}
