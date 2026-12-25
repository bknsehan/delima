//! Palette values and theme stylesheet assembly.
//!
//! GTK CSS has no custom properties, so the active palette is emitted as
//! `@define-color` tokens in front of the static rules in `style.css`. Both
//! parts are loaded into the same `GtkCssProvider`, which makes a theme switch
//! a single provider reload.

use crate::theme::{AccentColor, SurfaceMode, WallpaperTone};

/// Static layout/decoration rules, with `@cr_*` palette references.
pub(crate) const BASE_CSS: &str = include_str!("style.css");

/// Rules shared by the two translucent modes.
///
/// A client surface is opaque by default: the window background would paint
/// over the glass and show its own tint instead of the desktop behind it.
/// These rules punch the chrome areas transparent and move the solid fill to
/// the content column, so the header band and the sidebar really are holes
/// the desktop reads through.
const TRANSLUCENT_CSS: &str = r#"
/* Translucent chrome: the window itself is a hole; content stays solid. */
window.csd {
  background-color: transparent;
  box-shadow: none;
}

.tupai-main {
  background-color: transparent;
}

.tupai-content {
  background-color: @cr_content;
  border-radius: 0 0 8px 0;
}

.tupai-shell:not(.tupai-with-sidebar) .tupai-content {
  border-radius: 0 0 8px 8px;
}

window.maximized .tupai-shell .tupai-content,
window.tiled .tupai-shell .tupai-content,
window.tiled-top .tupai-shell .tupai-content,
window.tiled-bottom .tupai-shell .tupai-content,
window.tiled-left .tupai-shell .tupai-content,
window.tiled-right .tupai-shell .tupai-content,
window.fullscreen .tupai-shell .tupai-content {
  border-radius: 0;
}
"#;

/// Rules that force opaque chrome in [`SurfaceMode::Solid`].
///
/// `.tupai-glass` may still be present on a header/sidebar/popover, so the
/// mode has to override the translucent class rather than rely on it being
/// absent.
const SOLID_CSS: &str = r#"
/* Solid chrome: every chrome surface paints an opaque fill. */
.tupai-headerbar,
.tupai-sidebar,
.tupai-headerbar.tupai-glass,
.tupai-sidebar.tupai-glass {
  background-color: @cr_chrome;
}

/* `popover.background` is the shell around the menu card: GTK sizes it to
 * include the shadow/padding margin. Painting it opaque draws a solid square
 * behind the rounded card, so only the contents carry the fill. */
popover.background {
  background-color: transparent;
}

popover > contents,
popover.tupai-glass > contents {
  background-color: @cr_content;
}
"#;

/// Alpha offsets for the three glass roles.
///
/// One `glass_opacity` value drives all of them: shell surfaces float directly
/// over the wallpaper, so they sit slightly airier than window chrome, while
/// cards carry a little more to keep text crisp. The offsets are constants, so
/// the slider moves every role together.
const FLOAT_DELTA: f64 = -0.06;
const CARD_DELTA: f64 = 0.06;

/// How much airier `Transparent` reads than an opaque fill.
///
/// The desktop reads through the glass, so it sits a little lower and the
/// slider still moves it.
const TRANSPARENT_DELTA: f64 = -0.12;

/// Base glass alpha for the user's opacity percentage.
fn mode_alpha(opacity: u8) -> f64 {
    let base = f64::from(crate::theme::Appearance::clamp_glass_opacity(opacity)) / 100.0;
    (base + TRANSPARENT_DELTA).max(0.20)
}

/// Glass alpha for one role, from the base plus a role offset.
fn glass_alpha(opacity: u8, delta: f64) -> f64 {
    (mode_alpha(opacity) + delta).clamp(0.20, 0.99)
}

/// Neutral (untinted) glass colors.
const LIGHT_GLASS_RGB: (u8, u8, u8) = (249, 249, 251);
const DARK_GLASS_RGB: (u8, u8, u8) = (31, 31, 36);

/// Opaque chrome/content fills used by the solid mode.
const LIGHT_CONTENT: &str = "#ffffff";
const DARK_CONTENT: &str = "#1d1d21";

/// RGB of the glass tint for one palette.
///
/// Tinting derives the chrome tone from the accent, so `Transparent` colours
/// its glass; `Solid` ignores the alpha.
fn glass_rgb(dark: bool, accent: AccentColor, tinted: bool) -> (u8, u8, u8) {
    if tinted {
        let tone = if dark {
            accent.tinted_tone(0.18, 0.145)
        } else {
            accent.tinted_tone(0.34, 0.905)
        };
        (tone.r, tone.g, tone.b)
    } else if dark {
        DARK_GLASS_RGB
    } else {
        LIGHT_GLASS_RGB
    }
}

/// The three glass tokens for one mode and palette: window chrome, floating
/// shell chrome and cards.
///
/// `Solid` emits opaque colors, so a mode switch needs no separate shell rules:
/// the palette itself carries the treatment, the Material tint and the slider.
fn glass_tokens(
    dark: bool,
    mode: SurfaceMode,
    accent: AccentColor,
    tinted: bool,
    opacity: u8,
) -> (String, String, String) {
    if mode == SurfaceMode::Solid {
        let (chrome, content) = if dark {
            (
                if tinted {
                    accent.tinted_tone(0.18, 0.145).to_hex()
                } else {
                    DARK_CONTENT.to_string()
                },
                if tinted {
                    accent.tinted_tone(0.17, 0.125).to_hex()
                } else {
                    DARK_CONTENT.to_string()
                },
            )
        } else {
            (
                if tinted {
                    accent.tinted_tone(0.34, 0.905).to_hex()
                } else {
                    LIGHT_CONTENT.to_string()
                },
                if tinted {
                    accent.tinted_tone(0.36, 0.96).to_hex()
                } else {
                    LIGHT_CONTENT.to_string()
                },
            )
        };
        return (content.clone(), chrome, content);
    }
    let (r, g, b) = glass_rgb(dark, accent, tinted);
    let token = |delta: f64| format!("rgba({r}, {g}, {b}, {:.2})", glass_alpha(opacity, delta));
    (token(0.0), token(FLOAT_DELTA), token(CARD_DELTA))
}

/// Resolved opaque surface palette matching the active Tupai stylesheet.
///
/// Consumed by embedded surfaces that cannot read GTK CSS `@define-color`
/// tokens directly (such as `GtkSourceView` style schemes).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SurfaceTokens {
    pub bg: String,
    pub content: String,
    pub chrome: String,
    pub surface: String,
    pub text: String,
    pub text_muted: String,
    pub border: String,
    pub accent: String,
}

/// Computes the exact opaque [`SurfaceTokens`] matching [`theme_css_with_tone`].
pub(crate) fn resolve_surface_tokens(
    dark: bool,
    accent: AccentColor,
    tinted: bool,
    wallpaper_tone: Option<WallpaperTone>,
) -> SurfaceTokens {
    let text = if dark { "#f0f0f3" } else { "#1c1c1e" }.to_string();
    let text_muted = if dark { "#a2a2ac" } else { "#6e6e76" }.to_string();
    if tinted {
        let tone = |saturation: f64, lightness: f64| accent.tinted_tone(saturation, lightness).to_hex();
        return if dark {
            SurfaceTokens {
                bg: tone(0.16, 0.105),
                content: tone(0.17, 0.125),
                chrome: tone(0.18, 0.145),
                surface: tone(0.17, 0.13),
                text,
                text_muted,
                border: tone(0.16, 0.215),
                accent: accent.to_hex(),
            }
        } else {
            SurfaceTokens {
                bg: tone(0.32, 0.935),
                content: tone(0.36, 0.96),
                chrome: tone(0.34, 0.905),
                surface: tone(0.38, 0.975),
                text,
                text_muted,
                border: tone(0.26, 0.81),
                accent: accent.to_hex(),
            }
        };
    }
    if let Some(tone) = wallpaper_tone
        && wallpaper_palette(dark, tone).is_some()
    {
        let hue = tone.hue_degrees();
        let base_saturation = tone.saturation_fraction();
        let ambient_scale = 0.85 + 0.15 * tone.luminance_fraction();
        let tone_at = |strength: f64, lightness: f64| {
            AccentColor::from_hsl(
                hue,
                (base_saturation * strength * ambient_scale).min(1.0),
                lightness,
            )
            .to_hex()
        };
        return if dark {
            SurfaceTokens {
                bg: tone_at(0.45, 0.105),
                content: tone_at(0.25, 0.125),
                chrome: tone_at(1.0, 0.145),
                surface: tone_at(0.75, 0.13),
                text,
                text_muted,
                border: tone_at(0.70, 0.215),
                accent: accent.to_hex(),
            }
        } else {
            SurfaceTokens {
                bg: tone_at(0.45, 0.96),
                content: tone_at(0.25, 0.98),
                chrome: tone_at(1.0, 0.96),
                surface: tone_at(0.75, 0.985),
                text,
                text_muted,
                border: tone_at(0.70, 0.81),
                accent: accent.to_hex(),
            }
        };
    }
    if dark {
        SurfaceTokens {
            bg: "#19191c".to_string(),
            content: "#1d1d21".to_string(),
            chrome: "#232327".to_string(),
            surface: "#202024".to_string(),
            text,
            text_muted,
            border: "#33333a".to_string(),
            accent: accent.to_hex(),
        }
    } else {
        SurfaceTokens {
            bg: "#f6f6f7".to_string(),
            content: "#ffffff".to_string(),
            chrome: "#f1f1f3".to_string(),
            surface: "#ffffff".to_string(),
            text,
            text_muted,
            border: "#d8d8de".to_string(),
            accent: accent.to_hex(),
        }
    }
}

/// Neutral surface tokens, emitted verbatim when tinting is off.
fn neutral_tokens(dark: bool) -> &'static str {
    if dark {
        "\
@define-color cr_bg #19191c;
@define-color cr_content #1d1d21;
@define-color cr_chrome #232327;
@define-color cr_surface #202024;
@define-color cr_text #f0f0f3;
@define-color cr_text_muted #a2a2ac;
@define-color cr_border #33333a;
@define-color cr_border_strong #414149;
@define-color cr_hover #2c2c32;
@define-color cr_active #34343b;
@define-color cr_switch_track #45454e;
@define-color cr_destructive #ff5f5f;
"
    } else {
        "\
@define-color cr_bg #f6f6f7;
@define-color cr_content #ffffff;
@define-color cr_chrome #f1f1f3;
@define-color cr_surface #ffffff;
@define-color cr_text #1c1c1e;
@define-color cr_text_muted #6e6e76;
@define-color cr_border #d8d8de;
@define-color cr_border_strong #c6c6cd;
@define-color cr_hover #ececef;
@define-color cr_active #e2e2e6;
@define-color cr_switch_track #b9b9c2;
@define-color cr_destructive #d93f3f;
"
    }
}

/// Accent-derived Material-style neutrals.
///
/// Each tone keeps its neutral lightness and only borrows a restrained slice
/// of the accent hue; text tokens stay untouched, so contrast is preserved.
fn tinted_tokens(dark: bool, accent: AccentColor) -> String {
    let tone = |saturation: f64, lightness: f64| accent.tinted_tone(saturation, lightness).to_hex();
    if dark {
        format!(
            "\
@define-color cr_bg {bg};
@define-color cr_content {content};
@define-color cr_chrome {chrome};
@define-color cr_surface {surface};
@define-color cr_text #f0f0f3;
@define-color cr_text_muted #a2a2ac;
@define-color cr_border {border};
@define-color cr_border_strong {border_strong};
@define-color cr_hover {hover};
@define-color cr_active {active};
@define-color cr_switch_track {switch_track};
@define-color cr_destructive #ff5f5f;
",
            bg = tone(0.16, 0.105),
            content = tone(0.17, 0.125),
            chrome = tone(0.18, 0.145),
            surface = tone(0.17, 0.13),
            border = tone(0.16, 0.215),
            border_strong = tone(0.15, 0.27),
            hover = tone(0.17, 0.18),
            active = tone(0.17, 0.22),
            switch_track = tone(0.14, 0.29),
        )
    } else {
        format!(
            "\
@define-color cr_bg {bg};
@define-color cr_content {content};
@define-color cr_chrome {chrome};
@define-color cr_surface {surface};
@define-color cr_text #1c1c1e;
@define-color cr_text_muted #6e6e76;
@define-color cr_border {border};
@define-color cr_border_strong {border_strong};
@define-color cr_hover {hover};
@define-color cr_active {active};
@define-color cr_switch_track {switch_track};
@define-color cr_destructive #d93f3f;
",
            bg = tone(0.32, 0.935),
            content = tone(0.36, 0.96),
            chrome = tone(0.34, 0.905),
            surface = tone(0.38, 0.975),
            border = tone(0.26, 0.81),
            border_strong = tone(0.22, 0.73),
            hover = tone(0.30, 0.885),
            active = tone(0.28, 0.845),
            switch_track = tone(0.20, 0.70),
        )
    }
}

/// Surface tokens produced by blending a sampled wallpaper tone into the
/// opaque palette.
struct WallpaperPalette {
    colors: String,
    glass: String,
    glass_float: String,
    glass_card: String,
}

/// Minimum contrast for `@cr_text` on a wallpaper-tinted surface.
const WALLPAPER_TEXT_CONTRAST: f64 = 9.0;
/// Minimum WCAG AA normal-text contrast for `@cr_text_muted` on a
/// wallpaper-tinted surface.
const WALLPAPER_MUTED_CONTRAST: f64 = 4.5;

/// Builds opaque Mica-inspired surface tokens from a sampled wallpaper tone.
///
/// The sampled hue and muted saturation colour the chrome and compatible
/// surfaces at palette-appropriate lightness, so dark mode stays dark and
/// light mode stays light. `None` means the candidate blend compromised text
/// legibility and the caller must fall back to the clean Solid palette.
fn wallpaper_palette(dark: bool, tone: WallpaperTone) -> Option<WallpaperPalette> {
    let hue = tone.hue_degrees();
    let base_saturation = tone.saturation_fraction();
    // Brighter backdrops can afford a slightly broader wash; dark backdrops
    // keep the blend quieter. The scale stays <= 1.0 so the muted sampler cap
    // remains the ceiling.
    let ambient_scale = 0.85 + 0.15 * tone.luminance_fraction();
    let tone_at = |strength: f64, lightness: f64| {
        AccentColor::from_hsl(
            hue,
            (base_saturation * strength * ambient_scale).min(1.0),
            lightness,
        )
    };
    let (bg, content, chrome, surface, border, border_strong, hover, active, switch_track) = if dark
    {
        (
            tone_at(0.45, 0.105),
            tone_at(0.25, 0.125),
            tone_at(1.0, 0.145),
            tone_at(0.75, 0.13),
            tone_at(0.70, 0.215),
            tone_at(0.60, 0.27),
            tone_at(0.80, 0.18),
            tone_at(0.85, 0.22),
            tone_at(0.55, 0.29),
        )
    } else {
        // Light chrome sits at 0.96 lightness: high enough that even the
        // darkest muted hue stays above 4.5:1 against `@cr_text_muted`.
        (
            tone_at(0.45, 0.96),
            tone_at(0.25, 0.98),
            tone_at(1.0, 0.96),
            tone_at(0.75, 0.985),
            tone_at(0.70, 0.81),
            tone_at(0.60, 0.73),
            tone_at(0.80, 0.925),
            tone_at(0.85, 0.895),
            tone_at(0.55, 0.70),
        )
    };
    let text = AccentColor::from_hex(if dark { "#f0f0f3" } else { "#1c1c1e" })?;
    let muted = AccentColor::from_hex(if dark { "#a2a2ac" } else { "#6e6e76" })?;
    for background in [bg, content, chrome, surface] {
        if text.contrast_with(background) < WALLPAPER_TEXT_CONTRAST
            || muted.contrast_with(background) < WALLPAPER_MUTED_CONTRAST
        {
            return None;
        }
    }
    let destructive = if dark { "#ff5f5f" } else { "#d93f3f" };
    let colors = format!(
        "\
@define-color cr_bg {bg};
@define-color cr_content {content};
@define-color cr_chrome {chrome};
@define-color cr_surface {surface};
@define-color cr_text {text};
@define-color cr_text_muted {muted};
@define-color cr_border {border};
@define-color cr_border_strong {border_strong};
@define-color cr_hover {hover};
@define-color cr_active {active};
@define-color cr_switch_track {switch_track};
@define-color cr_destructive {destructive};
",
        bg = bg.to_hex(),
        content = content.to_hex(),
        chrome = chrome.to_hex(),
        surface = surface.to_hex(),
        text = if dark { "#f0f0f3" } else { "#1c1c1e" },
        muted = if dark { "#a2a2ac" } else { "#6e6e76" },
        border = border.to_hex(),
        border_strong = border_strong.to_hex(),
        hover = hover.to_hex(),
        active = active.to_hex(),
        switch_track = switch_track.to_hex(),
    );
    let chrome = chrome.to_hex();
    Some(WallpaperPalette {
        colors,
        glass: chrome.clone(),
        glass_float: chrome,
        glass_card: content.to_hex(),
    })
}

/// Emits the `@define-color` block for the requested appearance.
#[cfg(test)]
fn palette_defs(
    dark: bool,
    mode: SurfaceMode,
    accent: AccentColor,
    tinted: bool,
    opacity: u8,
) -> String {
    palette_defs_with_tone(dark, mode, accent, tinted, opacity, None)
}

/// Emits the `@define-color` block, optionally tinting opaque Solid chrome
/// from a sampled wallpaper tone.
fn palette_defs_with_tone(
    dark: bool,
    mode: SurfaceMode,
    accent: AccentColor,
    tinted: bool,
    opacity: u8,
    wallpaper: Option<WallpaperTone>,
) -> String {
    // Accent-derived and wallpaper-derived chrome are two answers to the same
    // question. `Tinted Surfaces` is an explicit request for the accent-led
    // palette, so a wallpaper tone may never silently replace it: without this
    // guard a teal wallpaper turned Solid chrome green even with a red accent.
    let wallpaper = (mode == SurfaceMode::Solid && !tinted)
        .then(|| wallpaper.and_then(|tone| wallpaper_palette(dark, tone)))
        .flatten();
    let (glass, glass_float, glass_card) = match &wallpaper {
        Some(palette) => (
            palette.glass.clone(),
            palette.glass_float.clone(),
            palette.glass_card.clone(),
        ),
        None => glass_tokens(dark, mode, accent, tinted, opacity),
    };
    let colors = match &wallpaper {
        Some(palette) => palette.colors.clone(),
        None if tinted => tinted_tokens(dark, accent),
        None => neutral_tokens(dark).to_string(),
    };
    let accent_hex = accent.to_hex();
    let accent_hover = accent.hover(dark).to_hex();
    let accent_active = accent.active(dark).to_hex();
    let accent_soft = accent.soft();
    let on_accent = accent.on_accent();
    format!(
        "{colors}\
@define-color cr_accent {accent_hex};
@define-color cr_accent_hover {accent_hover};
@define-color cr_accent_active {accent_active};
@define-color cr_on_accent {on_accent};
@define-color cr_accent_soft {accent_soft};
@define-color cr_glass {glass};
@define-color accent_bg_color @cr_accent;
@define-color accent_color @cr_accent;
@define-color accent_fg_color @cr_on_accent;
@define-color cr_glass_float {glass_float};
@define-color cr_glass_card {glass_card};
"
    )
}

/// Full stylesheet for the requested appearance: palette tokens plus rules.
#[cfg(test)]
pub(crate) fn theme_css(
    dark: bool,
    mode: SurfaceMode,
    accent: AccentColor,
    tinted: bool,
    opacity: u8,
) -> String {
    theme_css_with_tone(dark, mode, accent, tinted, opacity, None)
}

/// Full stylesheet with an optional wallpaper tone for opaque chrome.
pub(crate) fn theme_css_with_tone(
    dark: bool,
    mode: SurfaceMode,
    accent: AccentColor,
    tinted: bool,
    opacity: u8,
    wallpaper: Option<WallpaperTone>,
) -> String {
    let defs = palette_defs_with_tone(dark, mode, accent, tinted, opacity, wallpaper);
    let extra = match mode {
        SurfaceMode::Transparent => TRANSLUCENT_CSS,
        SurfaceMode::Solid => SOLID_CSS,
    };
    let mut css = String::with_capacity(defs.len() + BASE_CSS.len() + extra.len() + 2);
    css.push_str(&defs);
    css.push('\n');
    css.push_str(BASE_CSS);
    css.push('\n');
    css.push_str(extra);
    css
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::{
        BASE_CSS, SOLID_CSS, palette_defs, palette_defs_with_tone, theme_css, theme_css_with_tone,
    };
    use crate::theme::Appearance;
    use crate::theme::{AccentColor, SurfaceMode, WallpaperTone};

    fn defined(css: &str) -> HashSet<&str> {
        css.lines()
            .filter_map(|line| line.trim().strip_prefix("@define-color "))
            .filter_map(|line| line.split_whitespace().next())
            .collect()
    }

    fn referenced(css: &str) -> HashSet<&str> {
        let mut names = HashSet::new();
        let mut rest = css;
        while let Some(start) = rest.find("@cr_") {
            rest = &rest[start + 1..];
            let end = rest
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(rest.len());
            if end > 3 {
                names.insert(&rest[..end]);
            }
            rest = &rest[end..];
        }
        names
    }

    #[test]
    fn dialog_shell_never_paints_behind_its_glass_header() {
        // The regression: `.tupai-shell` wraps header + body + footer, so an
        // opaque background there hides the translucent header and the dialog
        // reads as a black box in Transparent mode.
        let body = rule_body(BASE_CSS, "window.tupai-dialog .tupai-shell");
        assert!(!body.is_empty(), "the dialog shell is styled");
        assert!(
            body.contains("background-color: transparent"),
            "the dialog shell must stay transparent, got: {body}"
        );
        // The footer sits over the shell's bottom corners and must be opaque.
        let footer = rule_body(BASE_CSS, ".tupai-dialog-footer");
        assert!(!footer.is_empty(), "the dialog footer is styled");
        assert!(
            footer.contains("@cr_chrome"),
            "the dialog footer must use opaque chrome, got: {footer}"
        );
        assert!(
            !footer.contains("alpha("),
            "the dialog footer must never be translucent, got: {footer}"
        );
        // A secondary button needs a visible surface, not a hole.
        let secondary = rule_body(BASE_CSS, "button.tupai-secondary");
        assert!(!secondary.is_empty(), "the secondary button is styled");
        assert!(
            !secondary.contains("background-color: transparent"),
            "a secondary button must not read as a hole: {secondary}"
        );
    }

    #[test]
    fn dialog_internal_seams_are_square_and_exterior_radius_stays_scoped() {
        let css = strip_css_comments(BASE_CSS);
        let body = rule_body(
            &css,
            "window.tupai-window.tupai-dialog .tupai-shell .tupai-dialog-body",
        );
        assert!(
            body.contains("border-radius: 0;"),
            "dialog body must stay square above the footer, got: {body}"
        );
        for selector in [
            "window.tupai-window.tupai-dialog .tupai-shell .tupai-dialog-body .tupai-content",
            "window.tupai-window.tupai-dialog .tupai-shell .tupai-dialog-body .tupai-main",
            "window.tupai-window.tupai-dialog .tupai-shell .tupai-dialog-body .tupai-sidebar",
        ] {
            let inner = rule_body(&css, selector);
            assert!(
                inner.contains("border-radius: 0;"),
                "internal dialog child `{selector}` must be square, got: {inner}"
            );
        }
        let no_footer_body = rule_body(
            &css,
            "window.tupai-window.tupai-dialog.tupai-dialog-no-footer .tupai-shell .tupai-dialog-body",
        );
        assert!(
            no_footer_body.contains("border-radius: 0 0 8px 8px;"),
            "a dialog without a footer rounds the body's exterior corners, got: {no_footer_body}"
        );
        let no_footer_sidebar = rule_body(
            &css,
            "window.tupai-window.tupai-dialog.tupai-dialog-no-footer .tupai-shell .tupai-dialog-body .tupai-sidebar",
        );
        assert!(
            no_footer_sidebar.contains("border-radius: 0 0 0 8px;"),
            "a footerless dialog sidebar shares the bottom-left curve, got: {no_footer_sidebar}"
        );
        for mode in SurfaceMode::ALL {
            let sheet = theme_css(
                true,
                mode,
                AccentColor::DELIMA,
                false,
                Appearance::DEFAULT_GLASS_OPACITY,
            );
            assert!(
                sheet.contains("window.tupai-window.tupai-dialog .tupai-shell .tupai-dialog-body"),
                "{mode:?} must carry the dialog seam override"
            );
        }
    }

    #[test]
    fn context_menu_idle_and_keyboard_active_states_are_styled() {
        let css = strip_css_comments(BASE_CSS);
        let idle = rule_body(
            &css,
            ".tupai-menu-idle .tupai-context-item:hover:not(.tupai-menu-active)",
        );
        assert!(
            idle.contains("background-color: transparent;"),
            "idle hover must stay neutral, got: {idle}"
        );
        assert!(
            idle.contains("outline: none;") && idle.contains("box-shadow: none;"),
            "idle rows must never paint a focus ring, got: {idle}"
        );
        for selector in [
            ".tupai-menu-idle .tupai-context-item:focus:not(.tupai-menu-active)",
            ".tupai-menu-idle .tupai-context-item:focus-visible:not(.tupai-menu-active)",
            ".tupai-menu-idle .tupai-context-item:active:not(.tupai-menu-active)",
            ".tupai-menu-idle .tupai-context-item:selected:not(.tupai-menu-active)",
        ] {
            assert!(
                css.contains(selector),
                "idle menu CSS is missing `{selector}`"
            );
        }
        // The keyboard-active class shares the hover group's accent wash.
        let active_rule = css
            .split_once(".tupai-context-item.tupai-menu-active {")
            .map(|(before, after)| {
                let _ = before;
                after.split('}').next().unwrap_or_default().to_string()
            })
            .unwrap_or_default();
        assert!(
            active_rule.contains("alpha(@cr_accent, 0.16)"),
            "keyboard-active rows need the shared accent wash, got: {active_rule}"
        );
        let accel = css
            .split_once(".tupai-context-item.tupai-menu-active .tupai-menu-accel")
            .map(|(_, after)| after.split('}').next().unwrap_or_default().to_string())
            .unwrap_or_default();
        assert!(
            accel.contains("color: @cr_text;"),
            "keyboard-active accel labels need readable colour, got: {accel}"
        );
    }

    #[test]
    fn scrollbar_slider_resets_the_stock_negative_margin() {
        // Adwaita gives the slider a negative margin; leaving it while
        // shrinking the size makes GTK report a negative minimum on every
        // window that opens a scroller.
        let body = rule_body(BASE_CSS, "scrollbar > range > trough > slider");
        assert!(!body.is_empty(), "the slider is styled");
        assert!(
            body.contains("margin: 0"),
            "the slider must reset the stock margin, got: {body}"
        );
    }

    /// The scrollbar chain must not inherit a wide gutter: the visible 6px
    /// slider is the whole hit target.
    #[test]
    fn scrollbar_hit_area_is_constrained_to_the_slider() {
        let css = strip_css_comments(BASE_CSS);
        for selector in [
            "scrollbar",
            "scrollbar > range",
            "scrollbar > range > trough",
        ] {
            let body = rule_body(&css, selector);
            assert!(!body.is_empty(), "`{selector}` must be styled");
            for declaration in [
                "padding: 0;",
                "margin: 0;",
                "min-width: 6px;",
                "min-height: 6px;",
            ] {
                assert!(
                    body.contains(declaration),
                    "`{selector}` is missing `{declaration}`, got: {body}"
                );
            }
        }
        let slider = rule_body(&css, "scrollbar > range > trough > slider");
        assert!(
            slider.contains("margin: 0;"),
            "slider keeps a tight hit box"
        );
    }

    /// File-manager tab styling: flat tabs and a borderless circular close
    /// pill that inherits its colour from the selected/unselected tab.
    #[test]
    fn tab_and_close_button_use_flat_tupai_styling() {
        let css = strip_css_comments(BASE_CSS);
        let tab = rule_body(&css, ".tupai-tab");
        assert!(
            tab.contains("background: transparent;"),
            "tab is flat: {tab}"
        );
        assert!(tab.contains("border: none;"), "tab draws no box: {tab}");
        let selected = rule_body(&css, ".tupai-tab.tupai-selected");
        assert!(
            selected.contains("background: @cr_accent;"),
            "selected tab carries the accent pill: {selected}"
        );
        let close = rule_body(&css, ".tupai-tab-close");
        assert!(!close.is_empty(), ".tupai-tab-close must be styled");
        for declaration in [
            "min-width: 18px;",
            "min-height: 18px;",
            "padding: 2px;",
            "border: none;",
            "background: transparent;",
            "border-radius: 999px;",
        ] {
            assert!(
                close.contains(declaration),
                ".tupai-tab-close is missing `{declaration}`, got: {close}"
            );
        }
        let hover = rule_body(&css, ".tupai-tab-close:hover");
        assert!(
            hover.contains("background-color: alpha("),
            "close hover is a subtle pill: {hover}"
        );
    }

    #[test]
    fn every_palette_reference_is_defined() {
        for dark in [false, true] {
            for tinted in [false, true] {
                for mode in SurfaceMode::ALL {
                    let css = theme_css(
                        dark,
                        mode,
                        AccentColor::OCEAN,
                        tinted,
                        Appearance::DEFAULT_GLASS_OPACITY,
                    );
                    let defined = defined(&css);
                    let missing: Vec<_> = referenced(&css)
                        .into_iter()
                        .filter(|name| !defined.contains(name))
                        .collect();
                    assert!(
                        missing.is_empty(),
                        "{mode:?}/{dark}/{tinted}: unresolved palette tokens: {missing:?}"
                    );
                    assert!(defined.contains("cr_bg"));
                    assert!(defined.contains("cr_glass"));
                    assert!(defined.contains("cr_accent"));
                    assert!(defined.contains("cr_on_accent"));
                }
            }
        }
    }

    #[test]
    fn stylesheet_braces_are_balanced() {
        for dark in [false, true] {
            for mode in SurfaceMode::ALL {
                let css = theme_css(
                    dark,
                    mode,
                    AccentColor::OCEAN,
                    false,
                    Appearance::DEFAULT_GLASS_OPACITY,
                );
                let open = css.matches('{').count();
                let close = css.matches('}').count();
                assert_eq!(open, close, "unbalanced CSS braces");
            }
        }
    }

    #[test]
    fn light_and_dark_palettes_differ() {
        assert_ne!(
            theme_css(
                false,
                SurfaceMode::Transparent,
                AccentColor::OCEAN,
                false,
                68
            ),
            theme_css(
                true,
                SurfaceMode::Transparent,
                AccentColor::OCEAN,
                false,
                68
            )
        );
    }

    #[test]
    fn glass_opacity_sets_the_glass_alpha() {
        // One slider drives the translucent roles; the shell tokens move by
        // fixed offsets so their layering stays readable at any setting.
        for dark in [false, true] {
            let mut previous = 0.0;
            for percent in [20_u8, 45, 68, 95] {
                let css = palette_defs(
                    dark,
                    SurfaceMode::Transparent,
                    AccentColor::DELIMA,
                    false,
                    percent,
                );
                let alpha = glass_alpha_of(&css).expect("translucent glass");
                assert!(alpha > previous, "{dark}/{percent}: {alpha}");
                previous = alpha;
            }
        }
        // Every role follows the same control, in a fixed stacking order.
        let css = palette_defs(
            true,
            SurfaceMode::Transparent,
            AccentColor::OCEAN,
            false,
            60,
        );
        let shell = glass_alpha_of(&css).expect("glass");
        let float = token_alpha(&css, "cr_glass_float").expect("float glass");
        let card = token_alpha(&css, "cr_glass_card").expect("card glass");
        assert!(float < shell && shell < card, "{float} {shell} {card}");
        // Out-of-range values are clamped, never emitted raw.
        let low = glass_alpha_of(&palette_defs(
            false,
            SurfaceMode::Transparent,
            AccentColor::OCEAN,
            false,
            0,
        ))
        .expect("glass");
        assert!(
            (low - (f64::from(Appearance::GLASS_OPACITY_MIN) / 100.0 - 0.12).max(0.20)).abs()
                < 0.005
        );
        let high = glass_alpha_of(&palette_defs(
            true,
            SurfaceMode::Transparent,
            AccentColor::OCEAN,
            false,
            255,
        ))
        .expect("glass");
        assert!(high <= f64::from(Appearance::GLASS_OPACITY_MAX) / 100.0 + 0.005);
    }

    #[test]
    fn tinted_glass_is_colored_in_transparent_mode() {
        let accent = AccentColor::DELIMA;
        for dark in [false, true] {
            let mode = SurfaceMode::Transparent;
            let neutral = palette_defs(dark, mode, accent, false, 68);
            let tinted = palette_defs(dark, mode, accent, true, 68);
            assert_ne!(glass_rgb_of(&neutral), glass_rgb_of(&tinted));
            let (r, g, b) = glass_rgb_of(&tinted);
            // Delima pulls the glass warm; the neutral does not.
            assert!(r > b, "{dark}: {r},{g},{b}");
        }
    }

    /// Extracts the alpha of one `rgba(...)` palette token.
    fn token_alpha(css: &str, name: &str) -> Option<f64> {
        let needle = format!("@define-color {name} rgba(");
        let start = css.find(&needle)?;
        let rest = &css[start + needle.len()..];
        let end = rest.find(')')?;
        rest[..end].rsplit(',').next()?.trim().parse().ok()
    }

    /// Extracts the RGB of `@define-color cr_glass rgba(...)`.
    fn glass_rgb_of(css: &str) -> (u8, u8, u8) {
        let start = css
            .find("@define-color cr_glass rgba(")
            .expect("rgba glass");
        let rest = &css[start + "@define-color cr_glass rgba(".len()..];
        let end = rest.find(')').expect("closes");
        let mut parts = rest[..end].split(',').map(|part| part.trim());
        let channel = |part: Option<&str>| part.and_then(|v| v.parse::<u8>().ok()).unwrap_or(0);
        (
            channel(parts.next()),
            channel(parts.next()),
            channel(parts.next()),
        )
    }

    /// Extracts the alpha of `@define-color cr_glass rgba(...)`.
    fn glass_alpha_of(css: &str) -> Option<f64> {
        let start = css.find("@define-color cr_glass rgba(")?;
        let rest = &css[start + "@define-color cr_glass rgba(".len()..];
        let end = rest.find(')')?;
        rest[..end].rsplit(',').next()?.trim().parse().ok()
    }

    #[test]
    fn surface_modes_generate_distinct_glass() {
        for dark in [false, true] {
            let transparent = theme_css(
                dark,
                SurfaceMode::Transparent,
                AccentColor::OCEAN,
                false,
                68,
            );
            let solid = theme_css(dark, SurfaceMode::Solid, AccentColor::OCEAN, false, 68);

            // Transparent reads a little airier than the slider nominal.
            let alpha = glass_alpha_of(&transparent).expect("transparent glass is translucent");
            let expected = (f64::from(Appearance::DEFAULT_GLASS_OPACITY) / 100.0 - 0.12).max(0.20);
            assert!((alpha - expected).abs() < 0.005, "{alpha}");

            // Transparent makes the window a hole.
            assert!(transparent.contains("window.csd {\n  background-color: transparent;"));
            // Solid does not: its glass token is an opaque fill and the window
            // keeps its normal background.
            assert!(glass_alpha_of(&solid).is_none());
            assert!(!solid.contains("window.csd {\n  background-color: transparent;"));
            assert!(solid.contains(".tupai-headerbar.tupai-glass"));
            let opaque = if dark { "#1d1d21" } else { "#ffffff" };
            assert!(solid.contains(&format!("@define-color cr_glass {opaque};")));
            assert!(solid.contains(&format!("@define-color cr_content {opaque};")));
        }
    }

    #[test]
    fn accent_tokens_are_exact_and_contrast_safe() {
        let delima = AccentColor::from_hex("#e11d48").expect("delima");
        let css = palette_defs(false, SurfaceMode::Transparent, delima, false, 68);
        assert!(css.contains("@define-color cr_accent #e11d48;"));
        assert!(css.contains("@define-color cr_accent_soft alpha(#e11d48, 0.18);"));
        assert!(css.contains(&format!(
            "@define-color cr_on_accent {};",
            delima.on_accent()
        )));
        assert_ne!(delima.hover(false), delima);
        assert_ne!(delima.active(false), delima);

        let pale = AccentColor::from_hex("#ffeb3b").expect("amber");
        let css = palette_defs(false, SurfaceMode::Transparent, pale, false, 68);
        assert!(css.contains("@define-color cr_on_accent #111317;"));
    }

    /// Every accent-bearing control must resolve to `@cr_accent`.
    ///
    /// The stock theme hard-codes its own blue on sliders, focus rings,
    /// selections and progress bars. Each of those is reachable from a DELIMA
    /// window, so the stylesheet has to override all of them; a missing rule
    /// only shows up as a blue control after a custom accent is picked, which
    /// is exactly the regression this pins.
    #[test]
    fn every_accent_control_is_overridden() {
        let css = theme_css(
            true,
            SurfaceMode::Transparent,
            AccentColor::DELIMA,
            false,
            Appearance::DEFAULT_GLASS_OPACITY,
        );
        for rule in [
            // Sliders: track fill and knob.
            "scale > trough > highlight",
            "scale > trough > fill",
            "scale > trough > slider",
            // Focus borders for both entry flavours.
            "entry:focus-within",
            "searchentry:focus-within",
            // Keyboard focus rings, listed per leaf control. A wildcard
            // `*:focus-visible` is deliberately absent: it drew a ring around
            // every container (sidebar, header bar, window) on Tab.
            "button:focus-visible",
            "checkbutton:focus-visible",
            "checkbutton radio:focus-visible",
            "switch:focus-visible",
            "row:focus-visible",
            // Text selection in every widget that renders editable text.
            "text selection",
            "selection",
            // Selectable rows and views.
            "row:selected",
            "modelbutton.flat:selected",
            "flowbox > flowboxchild:selected",
            // Check and radio marks.
            "checkbutton check:checked",
            "checkbutton radio:checked",
            // Progress and level readouts.
            "progressbar > trough > progress",
            "levelbar > trough > block",
        ] {
            assert!(css.contains(rule), "missing accent override for `{rule}`");
        }
        // The stock themes put a 1px border in their own accent on the filled
        // track. Overriding only the background leaves that rim behind, which
        // is exactly the thin blue edge a custom accent exposed; the fill rule
        // must clear it (and any stock gradient) itself.
        for rule in ["scale > trough > highlight", "scale > trough > fill"] {
            let body = rule_body(&css, rule);
            assert!(
                body.contains("border: none;"),
                "`{rule}` keeps the stock theme's border: {body}"
            );
            assert!(
                body.contains("background-image: none;"),
                "`{rule}` keeps a stock theme gradient: {body}"
            );
        }
        // One focus ring, in the accent: the stock ring on the trough/knob
        // would otherwise stay blue under a custom accent.
        assert!(
            css.contains("scale:focus:focus-visible > trough > slider"),
            "the inherited focus ring on the trough/knob must be cleared"
        );
        // The accent rules must reference the token, never a literal colour.
        for line in css.lines().filter(|line| line.contains("@cr_accent")) {
            assert!(
                !line.contains("#3584e4"),
                "accent rule still names the stock blue: {line}"
            );
        }
    }

    /// Tab must never draw a ring around a window region.
    ///
    /// The regression: `*:focus-visible` matched every container, so pressing
    /// Tab painted a 2px outline around the sidebar, the header bar and the
    /// whole window. A wildcard focus rule cannot be scoped back down, so it is
    /// forbidden outright and containers must opt out explicitly.
    #[test]
    fn focus_rings_are_never_wildcards_and_containers_opt_out() {
        let sheets = [
            ("tupai style.css", BASE_CSS),
            (
                "delima shell.css",
                include_str!("../../delima-shell/src/shell.css"),
            ),
        ];
        for (name, sheet) in sheets {
            // Strip block comments so a rule only mentioned in prose cannot
            // pass.
            let mut live = String::with_capacity(sheet.len());
            let mut depth = 0usize;
            let mut chars = sheet.chars().peekable();
            while let Some(ch) = chars.next() {
                if ch == '/' && chars.peek() == Some(&'*') {
                    chars.next();
                    depth += 1;
                    continue;
                }
                if ch == '*' && chars.peek() == Some(&'/') && depth > 0 {
                    chars.next();
                    depth -= 1;
                    continue;
                }
                if depth == 0 {
                    live.push(ch);
                }
            }
            assert!(
                !live.contains("*:focus-visible"),
                "{name} still has a wildcard focus ring"
            );
            assert!(
                live.contains("outline: none"),
                "{name} must opt containers out of outlines"
            );
            // The containers the QA report named.
            for container in [
                "window",
                "headerbar",
                "windowhandle",
                "scrolledwindow",
                "box",
            ] {
                assert!(
                    live.contains(&format!("{container},"))
                        || live.contains(&format!("{container} {{")),
                    "{name} does not list the `{container}` container"
                );
            }
        }
    }

    /// No shipped stylesheet may contain the stock theme's accent literals.
    /// The popover shell must stay transparent: a border, shadow or padding on
    /// `.tupai-context-menu` itself draws a faint frame outside the visible
    /// menu, because a popover's own allocation includes its margin area.
    #[test]
    fn context_menu_draws_only_on_its_contents() {
        let css = strip_css_comments(BASE_CSS);
        let shell = rule_body(&css, "popover.tupai-context-menu");
        assert!(!shell.is_empty(), "the popover shell rule must exist");
        assert!(
            shell.contains("background-color: transparent;"),
            "the popover shell must be transparent, got: {shell}"
        );
        assert!(
            shell.contains("border: none;"),
            "the popover shell must not draw a border, got: {shell}"
        );
        assert!(
            !shell.contains("box-shadow: 0") && !shell.contains("box-shadow: 0 8px"),
            "the ghost frame came from a shadow on the shell, got: {shell}"
        );
        let contents = rule_body(&css, "popover.tupai-context-menu > contents");
        assert!(
            contents.contains("border: 1px solid @cr_border;"),
            "the visible frame belongs on > contents, got: {contents}"
        );
        assert!(
            contents.contains("box-shadow: 0 8px 24px"),
            "the menu shadow belongs on > contents, got: {contents}"
        );
        for (selector, body) in [
            ("popover.tupai-context-menu", shell),
            ("popover.tupai-context-menu > contents", contents),
            (
                ".tupai-context-item",
                rule_body(&css, ".tupai-context-item"),
            ),
        ] {
            assert!(
                body.contains("transition: none;"),
                "{selector} must not animate its initial appearance, got: {body}"
            );
            assert!(
                body.contains("animation: none;"),
                "{selector} must not run an initial animation, got: {body}"
            );
        }
    }

    /// Solid mode fills the popover card, never its shell. The shell's
    /// allocation includes the margin that holds the card's shadow, so an
    /// opaque shell paints a square behind every rounded context menu.
    #[test]
    fn solid_popovers_paint_only_their_contents() {
        let css = strip_css_comments(SOLID_CSS);
        let shell = rule_body(&css, "popover.background");
        assert_eq!(
            shell.trim(),
            "background-color: transparent;",
            "the solid popover shell must stay transparent"
        );
        for selector in ["popover > contents", "popover.tupai-glass > contents"] {
            let body = rule_body(&css, selector);
            assert!(
                body.contains("background-color: @cr_content;"),
                "{selector} must keep the opaque card fill, got: {body}"
            );
        }
        // The override is appended after `BASE_CSS`, so it wins the cascade.
        for dark in [false, true] {
            let full = theme_css(dark, SurfaceMode::Solid, AccentColor::OCEAN, false, 68);
            let start = full
                .rfind("popover.background")
                .expect("the solid shell rule is generated");
            let tail = &full[start..];
            let end = tail.find('}').expect("the rule is closed");
            assert!(
                tail[..end].contains("background-color: transparent;"),
                "the last popover.background rule must be transparent, got: {}",
                &tail[..end]
            );
        }
    }

    /// A right-click must leave every row unhighlighted until the pointer or a
    /// key selects one, so plain `:focus` and an inactive `:active` state stay
    /// transparent even though they are explicitly reset by the stylesheet.
    #[test]
    fn context_menu_rows_never_highlight_on_plain_focus() {
        let css = strip_css_comments(BASE_CSS);
        let wash = rule_body(&css, ".tupai-context-item:hover");
        assert!(
            wash.contains("alpha(@cr_accent, 0.16)"),
            "hover must paint the accent wash, got: {wash}"
        );
        for selector in [
            ".tupai-context-item:focus",
            ".tupai-context-item:active:not(:hover):not(.tupai-menu-active)",
        ] {
            let body = rule_body(&css, selector);
            assert!(
                body.contains("background-color: transparent;"),
                "{selector} must stay transparent, got: {body}"
            );
            assert!(
                body.contains("outline: none;"),
                "{selector} must not paint an outline, got: {body}"
            );
            assert!(
                body.contains("box-shadow: none;"),
                "{selector} must not paint a shadow, got: {body}"
            );
        }
        assert!(
            css.contains(".tupai-context-item:focus-visible"),
            "keyboard focus still needs its accent treatment"
        );
    }

    /// Rubberband selection, drop targets and leaf focus rings use Tupai
    /// tokens instead of Adwaita's blue, and whole-view containers stay
    /// frameless when focused.
    #[test]
    fn view_selection_drop_and_focus_states_use_tupai_tokens() {
        let css = strip_css_comments(BASE_CSS);

        let rubberband = rule_body(&css, "rubberband");
        assert!(
            rubberband.contains("background-color: alpha(@cr_accent, 0.18);"),
            "rubberband background must use @cr_accent, got: {rubberband}"
        );
        assert!(
            rubberband.contains("border: 1px solid alpha(@cr_accent, 0.78);"),
            "rubberband border must use @cr_accent, got: {rubberband}"
        );
        assert!(
            rubberband.contains("border-radius: 3px;"),
            "rubberband radius is missing, got: {rubberband}"
        );
        for selector in [
            "view rubberband",
            "gridview rubberband",
            "listview rubberband",
            "flowbox rubberband",
        ] {
            assert!(
                css.contains(selector),
                "style.css is missing the `{selector}` rule"
            );
        }

        let drop = rule_body(&css, "*:drop(active)");
        assert!(
            drop.contains("outline: 2px solid alpha(@cr_accent, 0.72);"),
            "drop target outline must use @cr_accent, got: {drop}"
        );
        assert!(
            drop.contains("outline-offset: -2px;"),
            "drop target outline must stay inside the widget, got: {drop}"
        );
        assert!(
            drop.contains("box-shadow: none;"),
            "drop target must not keep a stock shadow, got: {drop}"
        );
        for selector in [
            "gridview > child:drop(active)",
            "listview > row:drop(active)",
            ".tupai-file-cell:drop(active)",
            ".tupai-file-row:drop(active)",
        ] {
            assert!(
                css.contains(selector),
                "style.css is missing the `{selector}` rule"
            );
        }
        let container_drop = rule_body(&css, "window:drop(active)");
        assert!(
            container_drop.contains("outline: none;")
                && container_drop.contains("outline-width: 0;")
                && container_drop.contains("box-shadow: none;"),
            "containers must opt out of the wild drop border, got: {container_drop}"
        );

        let view_item_focus = rule_body(&css, "gridview > child:focus-visible");
        assert!(
            view_item_focus.contains("outline: 2px solid alpha(@cr_accent, 0.65);")
                && view_item_focus.contains("outline-offset: -2px;"),
            "view item focus ring must use @cr_accent, got: {view_item_focus}"
        );
        for selector in [
            "listview > row:focus-visible",
            "flowbox > flowboxchild:focus-visible",
        ] {
            assert!(
                css.contains(selector),
                "style.css is missing the `{selector}` rule"
            );
        }

        let scale_focus = rule_body(&css, "scale:focus-visible");
        assert!(
            scale_focus.contains("outline: 2px solid alpha(@cr_accent, 0.65);")
                && scale_focus.contains("outline-offset: 2px;"),
            "slider focus ring must use @cr_accent, got: {scale_focus}"
        );
        for selector in [
            "scale > trough:focus-visible",
            "scale > trough > slider:focus-visible",
        ] {
            assert!(
                css.contains(selector),
                "style.css is missing the `{selector}` rule"
            );
        }

        let scroller_focus = rule_body(&css, "scrolledwindow:focus-visible");
        assert!(
            scroller_focus.contains("outline: none;")
                && scroller_focus.contains("outline-width: 0;")
                && scroller_focus.contains("box-shadow: none;"),
            "scrolledwindow focus must stay suppressed, got: {scroller_focus}"
        );
        for selector in [
            "gridview:focus-visible",
            "listview:focus-visible",
            "viewport:focus-visible",
        ] {
            assert!(
                css.contains(selector),
                "style.css is missing the `{selector}` rule"
            );
        }
    }

    #[test]
    fn stylesheets_never_hard_code_the_stock_accent() {
        const STOCK_BLUES: [&str; 5] = ["#3584e4", "#1c71d8", "#1b6acb", "#15539e", "#2c7fe3"];
        let mut sheets = vec![("tupai style.css", BASE_CSS)];
        sheets.push((
            "delima shell.css",
            include_str!("../../delima-shell/src/shell.css"),
        ));
        for (name, sheet) in sheets {
            for blue in STOCK_BLUES {
                assert!(
                    !sheet.to_ascii_lowercase().contains(blue),
                    "{name} hard-codes the stock accent {blue}"
                );
            }
        }
    }

    /// The focused notebook tab must not fall back to Adwaita's blue ring, and
    /// the toolbar/scrollbar/disabled-switch rules must be present so a live
    /// audit has something to match.
    #[test]
    fn notebook_tab_focus_and_toolbar_states_use_tupai_tokens() {
        let css = strip_css_comments(BASE_CSS);
        for rule in [
            "notebook > header > tabs > tab:focus-visible",
            "button.tupai-flat:checked",
            "scrollbar > range > trough > slider",
            "switch.tupai-switch:disabled",
            ".tupai-places-row",
        ] {
            assert!(css.contains(rule), "style.css is missing `{rule}`");
        }
        // The tab ring is the accent, never a literal colour.
        let start = css
            .find("notebook > header > tabs > tab:focus-visible")
            .expect("rule present");
        let block = &css[start..css[start..].find('}').map_or(css.len(), |end| start + end)];
        assert!(block.contains("@cr_accent"), "tab ring must use @cr_accent");
        assert!(block.contains("outline"), "tab ring must be an outline");
    }

    /// Removes `/* ... */` blocks so a rule named only in prose cannot satisfy
    /// or fail an assertion.
    fn strip_css_comments(css: &str) -> String {
        let mut out = String::with_capacity(css.len());
        let mut rest = css;
        while let Some(start) = rest.find("/*") {
            out.push_str(&rest[..start]);
            match rest[start + 2..].find("*/") {
                Some(end) => rest = &rest[start + 2 + end + 2..],
                None => return out,
            }
        }
        out.push_str(rest);
        out
    }

    /// The declarations of the rule whose selector list starts with `selector`.
    ///
    /// The selector must begin a line, so `popover.x ` cannot accidentally
    /// match the separate `popover.x > contents` rule that follows it.
    fn rule_body(css: &str, selector: &str) -> String {
        let mut from = 0;
        while let Some(found) = css[from..].find(selector) {
            let start = from + found;
            from = start + selector.len();
            let line_start = css[..start]
                .rfind('\n')
                .is_none_or(|newline| css[newline + 1..start].trim().is_empty());
            if !line_start {
                continue;
            }
            let Some(open) = css[start..].find('{') else {
                return String::new();
            };
            // The selector must run straight into its opening brace: anything
            // else (a comma, `> contents`) is a different rule.
            // A multi-selector rule legitimately continues after a comma.
            let between = css[start + selector.len()..start + open].trim();
            if !between.is_empty() && !between.starts_with(',') {
                continue;
            }
            let body = &css[start + open + 1..];
            let Some(close) = body.find('}') else {
                return String::new();
            };
            return body[..close].to_string();
        }
        String::new()
    }

    /// First value of one `@define-color` token.
    fn token<'a>(css: &'a str, name: &str) -> &'a str {
        let needle = format!("@define-color {name} ");
        let start = css.find(&needle).expect("token present") + needle.len();
        let rest = &css[start..];
        let end = rest.find(';').expect("token ends");
        rest[..end].trim()
    }

    fn rgb(css: &str, name: &str) -> AccentColor {
        AccentColor::from_hex(token(css, name)).expect("hex token")
    }

    #[test]
    fn tinted_surfaces_are_calibrated_and_keep_text_contrast() {
        let samples = [
            AccentColor::OCEAN,
            AccentColor::DELIMA,
            AccentColor::VIOLET,
            AccentColor::EMERALD,
            AccentColor::AMBER,
            AccentColor::ROSE,
            AccentColor::from_hsl(15.0, 0.9, 0.5),
            AccentColor::from_hsl(140.0, 0.9, 0.5),
            AccentColor::from_hsl(265.0, 0.9, 0.5),
        ];
        for dark in [false, true] {
            let text = if dark { "#f0f0f3" } else { "#1c1c1e" };
            let ink = AccentColor::from_hex(text).expect("text");
            for accent in samples {
                let css = palette_defs(dark, SurfaceMode::Transparent, accent, true, 68);
                for name in [
                    "cr_bg",
                    "cr_content",
                    "cr_chrome",
                    "cr_surface",
                    "cr_border",
                    "cr_hover",
                    "cr_active",
                    "cr_glass",
                ] {
                    assert!(css.contains(&format!("@define-color {name} ")));
                }
                for background in ["cr_bg", "cr_content", "cr_chrome", "cr_surface"] {
                    let contrast = ink.contrast_with(rgb(&css, background));
                    assert!(
                        contrast >= 9.0,
                        "{background} {dark} {accent:?}: contrast {contrast:.1}"
                    );
                }
                // The tint is restrained: no channel spread beyond 40.
                for name in ["cr_bg", "cr_content", "cr_chrome", "cr_border"] {
                    let color = rgb(&css, name);
                    let spread = color
                        .r
                        .max(color.g)
                        .max(color.b)
                        .abs_diff(color.r.min(color.g).min(color.b));
                    assert!(spread < 40, "{name}: chroma spread {spread}");
                }
            }
        }
    }

    #[test]
    fn tinting_off_emits_the_exact_neutrals() {
        let dark = palette_defs(
            true,
            SurfaceMode::Transparent,
            AccentColor::DELIMA,
            false,
            68,
        );
        assert_eq!(token(&dark, "cr_bg"), "#19191c");
        assert_eq!(token(&dark, "cr_content"), "#1d1d21");
        assert_eq!(token(&dark, "cr_chrome"), "#232327");
        let light = palette_defs(
            false,
            SurfaceMode::Transparent,
            AccentColor::DELIMA,
            false,
            68,
        );
        assert_eq!(token(&light, "cr_bg"), "#f6f6f7");
        assert_eq!(token(&light, "cr_content"), "#ffffff");
        assert_eq!(token(&light, "cr_chrome"), "#f1f1f3");

        // Tinted darks lean toward the accent hue while staying dark.
        let tinted = palette_defs(
            true,
            SurfaceMode::Transparent,
            AccentColor::DELIMA,
            true,
            68,
        );
        let content = rgb(&tinted, "cr_content");
        assert!(content.r > content.b, "delima tint is red-warm");
        assert!(content.relative_luminance() < 0.06);
        let neutral = rgb(&dark, "cr_content");
        assert!(neutral.b >= neutral.r);
    }

    #[test]
    fn light_mode_tinted_surfaces_are_distinct_from_neutral_white() {
        let white = AccentColor::from_rgb(0xff, 0xff, 0xff);
        let neutral_chrome = AccentColor::from_hex("#f1f1f3").expect("neutral chrome");
        for accent in [
            AccentColor::OCEAN,
            AccentColor::DELIMA,
            AccentColor::VIOLET,
            AccentColor::EMERALD,
            AccentColor::AMBER,
            AccentColor::ROSE,
        ] {
            for mode in SurfaceMode::ALL {
                let css = palette_defs(false, mode, accent, true, 68);
                let content = rgb(&css, "cr_content");
                let chrome = rgb(&css, "cr_chrome");
                assert_ne!(content, white, "{accent:?}/{mode:?}: content is pure white");
                let content_dist = i32::from(white.r.abs_diff(content.r))
                    + i32::from(white.g.abs_diff(content.g))
                    + i32::from(white.b.abs_diff(content.b));
                assert!(
                    content_dist >= 15,
                    "{accent:?}/{mode:?}: light cr_content {content:?} is too close to white"
                );
                let chrome_spread = chrome
                    .r
                    .max(chrome.g)
                    .max(chrome.b)
                    .abs_diff(chrome.r.min(chrome.g).min(chrome.b));
                assert!(
                    chrome_spread >= 10,
                    "{accent:?}/{mode:?}: light cr_chrome {chrome:?} lacks visible tint"
                );
                assert_ne!(chrome, neutral_chrome);
            }
        }
    }

    #[test]
    fn notebook_stack_and_viewport_stay_transparent() {
        let css = strip_css_comments(BASE_CSS);
        let stack = rule_body(&css, "notebook");
        assert!(
            stack.contains("background-color: transparent"),
            "notebook > stack must stay transparent, got: {stack}"
        );
        assert!(
            css.contains("notebook > stack {\n  background-color: transparent;"),
            "notebook > stack rule must stay transparent"
        );
        assert!(
            css.contains("viewport {\n  background-color: transparent;"),
            "viewport must stay transparent"
        );
    }

    #[test]
    fn accent_tinted_surfaces_ignore_the_wallpaper_tone() {
        // The reported case: Tinted Surfaces on, red Primary Accent, teal
        // wallpaper. The accent palette must win instead of turning green.
        let accent = AccentColor::from_hex("#e11d48").expect("red accent");
        let tone = WallpaperTone {
            hue: 160,
            saturation: 30,
            luminance: 50,
        };
        for dark in [false, true] {
            let tinted = palette_defs(dark, SurfaceMode::Solid, accent, true, 68);
            let with_tone =
                palette_defs_with_tone(dark, SurfaceMode::Solid, accent, true, 68, Some(tone));
            assert_eq!(
                tinted, with_tone,
                "{dark}: a wallpaper tone must never replace the accent tint"
            );
            let neutral = palette_defs(dark, SurfaceMode::Solid, accent, false, 68);
            assert_ne!(
                token(&with_tone, "cr_chrome"),
                token(&neutral, "cr_chrome"),
                "{dark}: Tinted Surfaces must still follow the accent"
            );
        }
    }

    #[test]
    fn dropdown_popover_rows_paint_tupai_tokens() {
        let popover = rule_body(BASE_CSS, "popover > contents");
        assert!(
            popover.contains("color: @cr_text;"),
            "popover contents must define readable text, got: {popover}"
        );
        let glass = rule_body(BASE_CSS, "popover.tupai-glass > contents");
        assert!(
            glass.contains("color: @cr_text;"),
            "glass popover contents must define readable text, got: {glass}"
        );

        let button = rule_body(BASE_CSS, "dropdown > button");
        for declaration in [
            "background-color: @cr_surface;",
            "border: 1px solid @cr_border;",
            "border-radius: 5px;",
            "color: @cr_text;",
        ] {
            assert!(
                button.contains(declaration),
                "dropdown button is missing `{declaration}`, got: {button}"
            );
        }
        let hover = rule_body(BASE_CSS, "dropdown > button:hover");
        assert!(
            hover.contains("background-color: @cr_hover;") && hover.contains("color: @cr_text;"),
            "dropdown button hover must use Tupai tokens, got: {hover}"
        );
        let checked = rule_body(BASE_CSS, "dropdown > button:checked");
        assert!(
            checked.contains("background-color: @cr_active;")
                && checked.contains("color: @cr_text;"),
            "checked dropdown button must use Tupai tokens, got: {checked}"
        );
        assert!(
            rule_body(BASE_CSS, "dropdown > button:focus-visible")
                .contains("outline: 2px solid alpha(@cr_accent, 0.58);"),
            "dropdown button focus ring must use the accent"
        );

        let contents = rule_body(BASE_CSS, "dropdown popover > contents");
        assert!(
            contents.contains("color: @cr_text;"),
            "dropdown popover contents must define readable text, got: {contents}"
        );
        let list = rule_body(BASE_CSS, "dropdown popover listview");
        assert!(
            list.contains("background-color: transparent;") && list.contains("color: @cr_text;"),
            "dropdown listview must stay transparent with readable text, got: {list}"
        );
        let row = rule_body(BASE_CSS, "dropdown popover listview > row");
        for declaration in [
            "background-color: transparent;",
            "color: @cr_text;",
            "padding: 5px;",
            "border-radius: 5px;",
        ] {
            assert!(
                row.contains(declaration),
                "dropdown row is missing `{declaration}`, got: {row}"
            );
        }
        let row_hover = rule_body(BASE_CSS, "dropdown popover listview > row:hover");
        assert!(
            row_hover.contains("background-color: @cr_hover;")
                && row_hover.contains("color: @cr_text;"),
            "dropdown row hover must use Tupai tokens, got: {row_hover}"
        );
        let selected = rule_body(BASE_CSS, "dropdown popover listview > row:selected");
        assert!(
            selected.contains("background-color: @cr_accent_soft;")
                && selected.contains("color: @cr_text;"),
            "selected dropdown row must use the soft accent, got: {selected}"
        );
        let selected_image = rule_body(BASE_CSS, "dropdown popover listview > row:selected image");
        assert!(
            selected_image.contains("color: @cr_accent;"),
            "selected dropdown checkmark must use the accent, got: {selected_image}"
        );
    }

    #[test]
    fn wallpaper_tone_tints_only_opaque_solid_chrome() {
        let tone = WallpaperTone {
            hue: 210,
            saturation: 30,
            luminance: 50,
        };
        for dark in [false, true] {
            let neutral = palette_defs(dark, SurfaceMode::Solid, AccentColor::OCEAN, false, 68);
            let tinted = palette_defs_with_tone(
                dark,
                SurfaceMode::Solid,
                AccentColor::OCEAN,
                false,
                68,
                Some(tone),
            );
            assert_ne!(
                token(&neutral, "cr_chrome"),
                token(&tinted, "cr_chrome"),
                "{dark}: wallpaper tone must colour solid chrome"
            );
            assert_eq!(token(&tinted, "cr_glass"), token(&tinted, "cr_chrome"));
            let chrome = rgb(&tinted, "cr_chrome");
            assert!(
                chrome.b > chrome.r,
                "{dark}: blue wallpaper should push chrome blue, got {chrome:?}"
            );

            // Transparent mode already reads the wallpaper through glass, so
            // the sampled tone must not alter its palette.
            let transparent = palette_defs(
                dark,
                SurfaceMode::Transparent,
                AccentColor::OCEAN,
                false,
                68,
            );
            let transparent_with_tone = palette_defs_with_tone(
                dark,
                SurfaceMode::Transparent,
                AccentColor::OCEAN,
                false,
                68,
                Some(tone),
            );
            assert_eq!(transparent, transparent_with_tone);
        }
    }

    #[test]
    fn wallpaper_tone_keeps_wcag_contrast_and_falls_back_when_unsafe() {
        for dark in [false, true] {
            let text =
                AccentColor::from_hex(if dark { "#f0f0f3" } else { "#1c1c1e" }).expect("text");
            let muted = AccentColor::from_hex(if dark { "#a2a2ac" } else { "#6e6e76" })
                .expect("muted text");
            for hue in (0..360).step_by(15) {
                for saturation in [0, 12, 30] {
                    let tone = WallpaperTone {
                        hue,
                        saturation,
                        luminance: 50,
                    };
                    let css = palette_defs_with_tone(
                        dark,
                        SurfaceMode::Solid,
                        AccentColor::OCEAN,
                        false,
                        68,
                        Some(tone),
                    );
                    for name in ["cr_bg", "cr_content", "cr_chrome", "cr_surface"] {
                        let background = rgb(&css, name);
                        assert!(
                            text.contrast_with(background) >= 9.0,
                            "{dark}/{hue}/{saturation} {name}: text contrast {:.2}",
                            text.contrast_with(background)
                        );
                        assert!(
                            muted.contrast_with(background) >= 4.5,
                            "{dark}/{hue}/{saturation} {name}: muted contrast {:.2}",
                            muted.contrast_with(background)
                        );
                    }
                }
            }

            // In light mode an over-saturated tone would compromise muted
            // text contrast, so the palette falls back to clean Solid chrome.
            let fallback_base =
                palette_defs(dark, SurfaceMode::Solid, AccentColor::OCEAN, false, 68);
            let fallback = palette_defs_with_tone(
                dark,
                SurfaceMode::Solid,
                AccentColor::OCEAN,
                false,
                68,
                Some(WallpaperTone {
                    hue: 0,
                    saturation: 100,
                    luminance: 50,
                }),
            );
            if dark {
                // Dark chrome stays legible at any hue/chroma, so it keeps the
                // tint instead of needlessly discarding the wallpaper.
                assert_ne!(fallback, fallback_base);
            } else {
                assert_eq!(fallback, fallback_base);
            }

            let tinted = palette_defs_with_tone(
                dark,
                SurfaceMode::Solid,
                AccentColor::OCEAN,
                false,
                68,
                Some(WallpaperTone {
                    hue: 0,
                    saturation: 30,
                    luminance: 50,
                }),
            );
            let tinted_chrome = rgb(&tinted, "cr_chrome");
            let neutral_chrome = rgb(&fallback_base, "cr_chrome");
            assert_ne!(tinted_chrome, neutral_chrome);
            assert!(
                tinted_chrome.r > tinted_chrome.b,
                "{dark}: warm wallpaper should push chrome warm, got {tinted_chrome:?}"
            );
        }
    }

    #[test]
    fn wallpaper_tinted_stylesheets_define_every_token() {
        for dark in [false, true] {
            for mode in SurfaceMode::ALL {
                for tinted in [false, true] {
                    let css = theme_css_with_tone(
                        dark,
                        mode,
                        AccentColor::OCEAN,
                        tinted,
                        68,
                        Some(WallpaperTone {
                            hue: 120,
                            saturation: 30,
                            luminance: 50,
                        }),
                    );
                    let defined = defined(&css);
                    let missing: Vec<_> = referenced(&css)
                        .into_iter()
                        .filter(|name| !defined.contains(name))
                        .collect();
                    assert!(
                        missing.is_empty(),
                        "{dark}/{mode:?}/{tinted}: unresolved tokens {missing:?}"
                    );
                    assert!(css.contains("@define-color cr_chrome "));
                    assert!(css.contains("@define-color cr_glass "));
                }
            }
        }
    }
}

#[cfg(test)]
mod rendered_accent {
    //! Pixel proof that the accent overrides reach real widgets.
    //!
    //! The token tests above prove the stylesheet *contains* the rules; these
    //! render an actual `GtkScale`, `GtkEntry` and `GtkProgressBar` through a
    //! `GskCairoRenderer` and inspect the resulting texture. A rule that loses
    //! a specificity fight with the stock theme still renders its own blue, so
    //! only the pixels can prove the override won.

    use gtk::glib;
    use gtk::prelude::*;

    use super::theme_css;
    use crate::theme::{AccentColor, Appearance, SurfaceMode};

    /// Accent used by the render tests, distinct from every stock theme blue.
    const DELIMA: (u8, u8, u8) = (0xe1, 0x1d, 0x48);
    /// The stock theme's accent, which must never appear.
    const STOCK_BLUE: (u8, u8, u8) = (0x35, 0x84, 0xe4);
    /// The stock dark theme's accent, used by `scale > trough > highlight`'s
    /// inherited border and therefore the exact blue this test pins.
    const STOCK_BLUE_DARK: (u8, u8, u8) = (0x15, 0x53, 0x9e);
    /// Render size shared by every case: wide enough for a track, tall enough
    /// for a border ring.
    const SIZE: (i32, i32) = (240, 34);
    /// Margin around the widget so an outline drawn outside its box survives.
    const RING_MARGIN: i32 = 6;

    /// Installs the Delima palette and rules on the default display.
    fn install_theme() {
        let display = gtk::gdk::Display::default().expect("display");
        let provider = gtk::CssProvider::new();
        provider.load_from_string(&theme_css(
            true,
            SurfaceMode::Solid,
            AccentColor::DELIMA,
            false,
            Appearance::DEFAULT_GLASS_OPACITY,
        ));
        gtk::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk::STYLE_PROVIDER_PRIORITY_USER + 10,
        );
    }

    /// Pumps the main context until the widget is mapped and laid out.
    fn wait_for_layout(widget: &gtk::Widget) -> bool {
        let context = gtk::glib::MainContext::default();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while !widget.is_mapped() || widget.width() <= 0 {
            while context.pending() {
                let _ = context.iteration(false);
            }
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        settle();
        true
    }

    /// Lets one style cascade and paint pass complete.
    fn settle() {
        let context = gtk::glib::MainContext::default();
        for _ in 0..3 {
            while context.pending() {
                let _ = context.iteration(false);
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// Renders an already laid-out widget, returning straight RGBA8.
    ///
    /// GTK hands back a render node; the Cairo renderer turns it into a
    /// texture, whose byte order follows the memory format (BGRA on little
    /// endian), so the channels are reordered here instead of in each test.
    fn snapshot_widget(widget: &gtk::Widget) -> Option<Vec<u8>> {
        let (width, height) = (widget.width(), widget.height());
        let paintable = gtk::WidgetPaintable::new(Some(widget));
        let snapshot = gtk::Snapshot::new();
        paintable.snapshot(&snapshot, f64::from(width), f64::from(height));
        let node = snapshot.to_node()?;

        let renderer = gtk::gsk::CairoRenderer::new();
        renderer
            .realize(None)
            .expect("a Cairo renderer always realizes without a surface");
        let texture = renderer.render_texture(
            &node,
            Some(&gtk::graphene::Rect::new(
                0.0,
                0.0,
                width as f32,
                height as f32,
            )),
        );
        renderer.unrealize();

        let stride = texture.width() as usize * 4;
        let mut data = vec![0u8; stride * texture.height() as usize];
        texture.download(&mut data, stride);
        let format = texture.format();
        let bgra = format == gtk::gdk::MemoryFormat::B8g8r8a8
            || format == gtk::gdk::MemoryFormat::B8g8r8a8Premultiplied;
        let premultiplied = format == gtk::gdk::MemoryFormat::B8g8r8a8Premultiplied
            || format == gtk::gdk::MemoryFormat::R8g8b8a8Premultiplied;
        for pixel in data.as_chunks_mut::<4>().0 {
            if bgra {
                pixel.swap(0, 2);
            }
            // A translucent stroke (a focus ring, an anti-aliased edge) is
            // stored multiplied by its alpha; undo that so its colour can be
            // compared with the palette at all.
            if premultiplied && pixel[3] > 0 && pixel[3] < 255 {
                let alpha = u32::from(pixel[3]);
                for channel in &mut pixel[..3] {
                    *channel = ((u32::from(*channel) * 255 + alpha / 2) / alpha).min(255) as u8;
                }
            }
        }
        Some(data)
    }

    /// Renders `widget` once it has been laid out, returning straight RGBA8.
    fn render(widget: &impl IsA<gtk::Widget>) -> Option<Vec<u8>> {
        let widget = widget.upcast_ref::<gtk::Widget>();
        if !wait_for_layout(widget) {
            return None;
        }
        snapshot_widget(widget)
    }

    /// Presents `widget` in a padded frame, waits for layout, runs `prepare`
    /// against the widget, and renders the frame.
    fn present_and_render_prepared(
        widget: &impl IsA<gtk::Widget>,
        size: (i32, i32),
        prepare: impl FnOnce(&gtk::Widget),
    ) -> Option<Vec<u8>> {
        gtk::gdk::Display::default()?;
        install_theme();
        widget.set_size_request(size.0, size.1);
        let frame = gtk::Box::new(gtk::Orientation::Vertical, 0);
        frame.set_margin_top(RING_MARGIN);
        frame.set_margin_bottom(RING_MARGIN);
        frame.set_margin_start(RING_MARGIN);
        frame.set_margin_end(RING_MARGIN);
        frame.append(widget);
        let window = gtk::Window::new();
        window.set_child(Some(&frame));
        window.set_default_size(size.0 + RING_MARGIN * 2, size.1 + RING_MARGIN * 2);
        window.present();
        let root = widget.upcast_ref::<gtk::Widget>();
        if !wait_for_layout(&frame.upcast_ref::<gtk::Widget>()) {
            window.close();
            return None;
        }
        prepare(root);
        settle();
        let data = snapshot_widget(frame.upcast_ref::<gtk::Widget>());
        window.close();
        data
    }

    /// Every widget below `root` in the widget tree.
    fn descendants(root: &gtk::Widget) -> Vec<gtk::Widget> {
        let mut out = Vec::new();
        let mut stack = vec![root.clone()];
        while let Some(widget) = stack.pop() {
            let mut child = widget.first_child();
            while let Some(next) = child {
                out.push(next.clone());
                stack.push(next.clone());
                child = next.next_sibling();
            }
        }
        out
    }

    /// A minimal widget using GTK's rubberband CSS node name, so the rendered
    /// test can paint the same node a `GtkGridView` uses internally. GTK does
    /// not expose its rubberband widget while no drag is active.
    mod rubberband_probe {
        use gtk::glib;
        use gtk::subclass::prelude::*;

        #[derive(Default)]
        pub struct RubberbandProbe;

        #[glib::object_subclass]
        impl ObjectSubclass for RubberbandProbe {
            const NAME: &'static str = "TupaiTestRubberband";
            type Type = super::RubberbandProbe;
            type ParentType = gtk::Widget;

            fn class_init(klass: &mut Self::Class) {
                klass.set_css_name("rubberband");
            }
        }

        impl ObjectImpl for RubberbandProbe {}
        impl WidgetImpl for RubberbandProbe {}
    }

    glib::wrapper! {
        pub struct RubberbandProbe(ObjectSubclass<rubberband_probe::RubberbandProbe>)
            @extends gtk::Widget,
            @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
    }

    impl RubberbandProbe {
        fn new() -> Self {
            glib::Object::new()
        }
    }

    /// How many opaque pixels are within `tolerance` of `target` in RGB.
    fn count_near(data: &[u8], target: (u8, u8, u8), tolerance: u8) -> usize {
        data.as_chunks::<4>()
            .0
            .iter()
            .filter(|pixel| pixel[3] > 24)
            .filter(|pixel| {
                pixel[0].abs_diff(target.0) <= tolerance
                    && pixel[1].abs_diff(target.1) <= tolerance
                    && pixel[2].abs_diff(target.2) <= tolerance
            })
            .count()
    }

    /// How many opaque pixels are clearly blue.
    ///
    /// A rendered slider has no legitimate blue: the fill and knob use the
    /// configured accent and `@cr_on_accent`, and the remaining strokes are
    /// neutral. The stock themes' accents are the only blue that can appear
    /// (the fill's inherited border), so any such pixel is leaked chrome.
    /// Comparing channels rather than exact values also catches the light and
    /// dark stock accents at any antialiasing alpha.
    fn count_bluish(data: &[u8]) -> usize {
        data.as_chunks::<4>()
            .0
            .iter()
            .filter(|pixel| pixel[3] > 24)
            .filter(|pixel| {
                pixel[2] > pixel[0].saturating_add(24)
                    && pixel[2] > pixel[1].saturating_add(24)
            })
            .count()
    }

    /// Presents `widget` in a window and renders it.
    ///
    /// `focus` runs after the window is presented but before the frame is
    /// rendered, so a focus ring is actually in the pixels. Rendering after the
    /// window closed would return `None` and make a focus test pass vacuously.
    ///
    /// The widget is wrapped in a padded box and the *box* is rendered: GTK
    /// clips an outline to the bounds of the node it is drawn for, so a widget
    /// that fills its own allocation (a button) would lose the ring that is
    /// drawn 1px outside its border box.
    fn present_and_render_focused(widget: &impl IsA<gtk::Widget>, focus: bool) -> Option<Vec<u8>> {
        gtk::gdk::Display::default()?;
        install_theme();
        widget.set_size_request(SIZE.0, SIZE.1);
        let frame = gtk::Box::new(gtk::Orientation::Vertical, 0);
        frame.set_margin_top(RING_MARGIN);
        frame.set_margin_bottom(RING_MARGIN);
        frame.set_margin_start(RING_MARGIN);
        frame.set_margin_end(RING_MARGIN);
        frame.append(widget);
        let window = gtk::Window::new();
        window.set_child(Some(&frame));
        window.set_default_size(SIZE.0 + RING_MARGIN * 2, SIZE.1 + RING_MARGIN * 2);
        window.present();
        if focus {
            widget.grab_focus();
            widget.set_state_flags(gtk::StateFlags::FOCUS_VISIBLE, false);
        }
        let data = render(&frame);
        window.close();
        data
    }

    /// Presents `widget` unfocused and renders it.
    fn present_and_render(widget: &impl IsA<gtk::Widget>) -> Option<Vec<u8>> {
        present_and_render_focused(widget, false)
    }

    /// Renders a presented, focused widget, or skips when there is no display.
    ///
    /// A missing frame with a display present is a real failure: silently
    /// returning would let the assertion never run.
    fn focused_frame(widget: &impl IsA<gtk::Widget>) -> Option<Vec<u8>> {
        if gtk::gdk::Display::default().is_none() {
            eprintln!("no display; skipping rendered accent test");
            return None;
        }
        Some(present_and_render_focused(widget, true).expect("a presented widget renders"))
    }

    #[gtk::test]
    fn a_slider_paints_its_fill_in_the_accent() {
        let scale = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, 100.0, 1.0);
        scale.set_value(80.0);
        scale.set_valign(gtk::Align::Center);
        let Some(data) = present_and_render(&scale) else {
            eprintln!("no display; skipping rendered accent test");
            return;
        };
        let accent = count_near(&data, DELIMA, 40);
        assert!(accent > 20, "slider fill is not the accent: {accent} px");
        // The fill's inherited border is the exact stock accent in each
        // scheme; both must be gone, not merely outside a loose tolerance.
        for (name, stock) in [("light", STOCK_BLUE), ("dark", STOCK_BLUE_DARK)] {
            let leaked = count_near(&data, stock, 8);
            assert_eq!(leaked, 0, "slider paints the stock {name} blue: {leaked} px");
        }
        let bluish = count_bluish(&data);
        assert_eq!(bluish, 0, "slider fill keeps a blue edge: {bluish} px");
    }

    #[gtk::test]
    fn a_focused_slider_paints_no_stock_blue() {
        let scale = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, 100.0, 1.0);
        scale.set_value(80.0);
        scale.set_valign(gtk::Align::Center);
        let Some(data) = focused_frame(&scale) else {
            return;
        };
        let bluish = count_bluish(&data);
        assert_eq!(
            bluish, 0,
            "focused slider still paints the stock blue: {bluish} px"
        );
    }

    /// A grid view's item child and rubberband must not fall back to Adwaita's
    /// blue selection/drop colour when focused or selected.
    #[gtk::test]
    fn a_grid_view_child_and_rubberband_paint_no_stock_blue() {
        if gtk::gdk::Display::default().is_none() {
            eprintln!("no display; skipping rendered accent test");
            return;
        }
        let model = gtk::StringList::new(&["Alpha", "Beta", "Gamma"]);
        let selection = gtk::SingleSelection::new(Some(model));
        selection.set_selected(0);
        let factory = gtk::SignalListItemFactory::new();
        factory.connect_setup(|_, item| {
            let Some(item) = item.downcast_ref::<gtk::ListItem>() else {
                return;
            };
            let cell = gtk::Box::new(gtk::Orientation::Vertical, 0);
            cell.add_css_class("tupai-file-cell");
            cell.append(&gtk::Label::new(Some("Item")));
            item.set_child(Some(&cell));
        });
        let grid = gtk::GridView::new(Some(selection), Some(factory));
        grid.set_enable_rubberband(true);
        grid.add_css_class("tupai-file-grid");
        grid.set_vexpand(true);
        let probe = RubberbandProbe::new();
        probe.set_size_request(120, 40);
        let scene = gtk::Box::new(gtk::Orientation::Vertical, 0);
        scene.append(&grid);
        scene.append(&probe);
        let Some(data) = present_and_render_prepared(&scene, (240, 160), move |root| {
            let found = descendants(root);
            let names: Vec<_> = found
                .iter()
                .map(|widget| widget.css_name().to_string())
                .collect();
            let mut saw_child = false;
            let mut saw_rubberband = false;
            for widget in found {
                match widget.css_name().as_str() {
                    "child" => {
                        saw_child = true;
                        widget.set_state_flags(
                            gtk::StateFlags::FOCUS_VISIBLE | gtk::StateFlags::SELECTED,
                            false,
                        );
                    }
                    "rubberband" => {
                        saw_rubberband = true;
                        widget.set_visible(true);
                    }
                    _ => {}
                }
            }
            assert!(
                saw_child,
                "grid view has no rendered item child; descendants: {names:?}"
            );
            assert!(
                saw_rubberband,
                "grid view has no rubberband node; descendants: {names:?}"
            );
        }) else {
            return;
        };
        let blue = count_near(&data, STOCK_BLUE, 40);
        assert_eq!(
            blue, 0,
            "grid view child/rubberband still paint the stock blue: {blue} px"
        );
    }

    #[gtk::test]
    fn a_focused_entry_draws_an_accent_border() {
        let entry = gtk::Entry::new();
        let Some(data) = focused_frame(&entry) else {
            return;
        };
        let accent = count_near(&data, DELIMA, 40);
        let blue = count_near(&data, STOCK_BLUE, 40);
        assert!(
            accent > 8,
            "focused entry has no accent border: {accent} px"
        );
        assert_eq!(
            blue, 0,
            "focused entry still paints the stock blue: {blue} px"
        );
    }

    /// A focused container must paint no ring at all.
    ///
    /// This is the live QA bug: Tab into a sidebar or header bar drew a 2px
    /// outline around the whole region. The container is focused *visibly* and
    /// rendered; any accent pixels around it would be the regression.
    #[gtk::test]
    fn a_focused_container_draws_no_outline() {
        let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let inner = gtk::Label::new(Some("Preferences"));
        content.append(&inner);
        content.add_css_class("tupai-sidebar");
        let Some(data) = focused_frame(&content) else {
            return;
        };
        let accent = count_near(&data, DELIMA, 40);
        let blue = count_near(&data, STOCK_BLUE, 40);
        assert_eq!(
            accent, 0,
            "a focused container must not paint an accent ring: {accent} px"
        );
        assert_eq!(
            blue, 0,
            "a focused container must not paint blue: {blue} px"
        );
    }

    /// Focus rings are outlines, so a rule that loses to the stock theme still
    /// paints its blue around the widget. These render the focused widget.
    #[gtk::test]
    fn a_focused_radio_draws_an_accent_ring() {
        let radio = gtk::CheckButton::new();
        let Some(data) = focused_frame(&radio) else {
            return;
        };
        let accent = count_near(&data, DELIMA, 40);
        let blue = count_near(&data, STOCK_BLUE, 40);
        assert!(accent > 8, "focused radio has no accent ring: {accent} px");
        assert_eq!(blue, 0, "focused radio still paints blue: {blue} px");
    }

    #[gtk::test]
    fn a_focused_button_draws_an_accent_ring() {
        let button = gtk::Button::with_label("System");
        let Some(data) = focused_frame(&button) else {
            return;
        };
        let accent = count_near(&data, DELIMA, 40);
        let blue = count_near(&data, STOCK_BLUE, 40);
        assert!(accent > 8, "focused button has no accent ring: {accent} px");
        assert_eq!(blue, 0, "focused button still paints blue: {blue} px");
    }

    #[gtk::test]
    fn a_progress_bar_fills_with_the_accent() {
        let bar = gtk::ProgressBar::new();
        bar.set_fraction(0.7);
        let Some(data) = present_and_render(&bar) else {
            eprintln!("no display; skipping rendered accent test");
            return;
        };
        let accent = count_near(&data, DELIMA, 40);
        let blue = count_near(&data, STOCK_BLUE, 40);
        assert!(accent > 20, "progress fill is not the accent: {accent} px");
        assert_eq!(
            blue, 0,
            "progress bar still paints the stock blue: {blue} px"
        );
    }
}
