//! Dynamic GtkSourceView 5 style scheme XML generator synced with Tupai palettes.
//!
//! Owned by Track 2 (pure XML generation + filesystem install + unit tests).

use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Style scheme ID used for the dark Tupai palette.
pub const SCHEME_DARK_ID: &str = "delima-dark";
/// Style scheme ID used for the light Tupai palette.
pub const SCHEME_LIGHT_ID: &str = "delima-light";

/// Input palette colors (6-digit `#rrggbb` hex strings) for generating a scheme.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SchemePalette {
    pub dark: bool,
    pub accent: String,
    pub background: String,
    pub surface: String,
    pub text: String,
    pub text_muted: String,
    pub border: String,
}

impl SchemePalette {
    /// Returns the scheme ID matching `self.dark`.
    #[must_use]
    pub const fn id(&self) -> &'static str {
        if self.dark {
            SCHEME_DARK_ID
        } else {
            SCHEME_LIGHT_ID
        }
    }

    /// Default dark Tupai palette, tinted by `accent` when it is valid hex.
    #[must_use]
    pub fn dark_default(accent: &str) -> Self {
        Self {
            dark: true,
            accent: normalize_hex(accent).unwrap_or_else(|| "#3584e4".to_string()),
            background: "#1e1e22".to_string(),
            surface: "#26262c".to_string(),
            text: "#e6e6ea".to_string(),
            text_muted: "#9a9aa6".to_string(),
            border: "#3a3a44".to_string(),
        }
    }

    /// Default light Tupai palette, tinted by `accent` when it is valid hex.
    #[must_use]
    pub fn light_default(accent: &str) -> Self {
        Self {
            dark: false,
            accent: normalize_hex(accent).unwrap_or_else(|| "#1c71d8".to_string()),
            background: "#fafafa".to_string(),
            surface: "#f0f0f4".to_string(),
            text: "#1e1e24".to_string(),
            text_muted: "#5a5a66".to_string(),
            border: "#d0d0d8".to_string(),
        }
    }
}

/// Returns the per-user directory for generated style schemes.
///
/// Uses `$XDG_DATA_HOME/delima/text-editor/styles`, falling back to
/// `$HOME/.local/share/delima/text-editor/styles`, then the temp directory.
#[must_use]
pub fn scheme_cache_dir() -> PathBuf {
    let relative = Path::new("delima").join("text-editor").join("styles");
    if let Some(xdg) = std::env::var_os("XDG_DATA_HOME").filter(|value| !value.is_empty()) {
        return PathBuf::from(xdg).join(relative);
    }
    if let Some(home) = std::env::var_os("HOME").filter(|value| !value.is_empty()) {
        return PathBuf::from(home).join(".local").join("share").join(relative);
    }
    std::env::temp_dir().join(relative)
}

/// Parses `#rgb` or `#rrggbb` and returns a lowercase `#rrggbb` string.
fn normalize_hex(input: &str) -> Option<String> {
    let hex = input.trim().strip_prefix('#')?;
    if !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let lower = hex.to_ascii_lowercase();
    match lower.len() {
        3 => {
            let mut expanded = String::with_capacity(7);
            expanded.push('#');
            for ch in lower.chars() {
                expanded.push(ch);
                expanded.push(ch);
            }
            Some(expanded)
        }
        6 => Some(format!("#{lower}")),
        _ => None,
    }
}

fn parse_rgb(color: &str) -> Option<(u8, u8, u8)> {
    let normalized = normalize_hex(color)?;
    let r = u8::from_str_radix(&normalized[1..3], 16).ok()?;
    let g = u8::from_str_radix(&normalized[3..5], 16).ok()?;
    let b = u8::from_str_radix(&normalized[5..7], 16).ok()?;
    Some((r, g, b))
}

fn channel_luminance(channel: u8) -> f64 {
    let value = f64::from(channel) / 255.0;
    if value <= 0.039_28 {
        value / 12.92
    } else {
        ((value + 0.055) / 1.055).powf(2.4)
    }
}

fn luminance(rgb: (u8, u8, u8)) -> f64 {
    0.2126 * channel_luminance(rgb.0)
        + 0.7152 * channel_luminance(rgb.1)
        + 0.0722 * channel_luminance(rgb.2)
}

/// Computes the WCAG 2.x contrast ratio between two hex colors.
///
/// Returns `None` when either color is not a valid `#rgb` / `#rrggbb` value.
#[must_use]
pub fn contrast_ratio(fg: &str, bg: &str) -> Option<f64> {
    let fg_lum = luminance(parse_rgb(fg)?);
    let bg_lum = luminance(parse_rgb(bg)?);
    let lighter = fg_lum.max(bg_lum);
    let darker = fg_lum.min(bg_lum);
    Some((lighter + 0.05) / (darker + 0.05))
}

fn mix(a: &str, b: &str, amount: f64) -> String {
    let (Some((ar, ag, ab)), Some((br, bg, bb))) = (parse_rgb(a), parse_rgb(b)) else {
        return normalize_hex(a).unwrap_or_else(|| "#000000".to_string());
    };
    let t = amount.clamp(0.0, 1.0);
    let blend = |x: u8, y: u8| -> u8 {
        (f64::from(x) + (f64::from(y) - f64::from(x)) * t)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    format!(
        "#{:02x}{:02x}{:02x}",
        blend(ar, br),
        blend(ag, bg),
        blend(ab, bb)
    )
}

/// Pushes `fg` toward whichever extreme (white or black) contrasts best with
/// `bg` until `min_ratio` is reached, preserving hue as much as possible.
fn ensure_contrast(fg: &str, bg: &str, min_ratio: f64) -> String {
    let fg = normalize_hex(fg).unwrap_or_else(|| "#000000".to_string());
    let bg = normalize_hex(bg).unwrap_or_else(|| "#000000".to_string());
    if contrast_ratio(&fg, &bg).unwrap_or(0.0) >= min_ratio {
        return fg;
    }
    let white_ratio = contrast_ratio("#ffffff", &bg).unwrap_or(0.0);
    let black_ratio = contrast_ratio("#000000", &bg).unwrap_or(0.0);
    let target = if white_ratio >= black_ratio {
        "#ffffff"
    } else {
        "#000000"
    };
    for step in 1..=20 {
        let candidate = mix(&fg, target, f64::from(step) / 20.0);
        if contrast_ratio(&candidate, &bg).unwrap_or(0.0) >= min_ratio {
            return candidate;
        }
    }
    target.to_string()
}

fn sanitize(input: &str, fallback: &str) -> String {
    normalize_hex(input).unwrap_or_else(|| {
        normalize_hex(fallback).unwrap_or_else(|| "#000000".to_string())
    })
}

fn escape_xml_attr(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            other => escaped.push(other),
        }
    }
    escaped
}

struct Defaults {
    accent: &'static str,
    background: &'static str,
    surface: &'static str,
    text: &'static str,
    text_muted: &'static str,
    border: &'static str,
}

const fn defaults(dark: bool) -> Defaults {
    if dark {
        Defaults {
            accent: "#3584e4",
            background: "#1e1e22",
            surface: "#26262c",
            text: "#e6e6ea",
            text_muted: "#9a9aa6",
            border: "#3a3a44",
        }
    } else {
        Defaults {
            accent: "#1c71d8",
            background: "#fafafa",
            surface: "#f0f0f4",
            text: "#1e1e24",
            text_muted: "#5a5a66",
            border: "#d0d0d8",
        }
    }
}

struct BaseHues {
    comment: &'static str,
    doc_comment: &'static str,
    constant: &'static str,
    string: &'static str,
    special_char: &'static str,
    character: &'static str,
    function: &'static str,
    builtin: &'static str,
    keyword: &'static str,
    operator: &'static str,
    preprocessor: &'static str,
    type_: &'static str,
    special_constant: &'static str,
    error: &'static str,
    warning: &'static str,
    heading: &'static str,
    shebang: &'static str,
}

const fn base_hues(dark: bool) -> BaseHues {
    if dark {
        BaseHues {
            comment: "#8b93a1",
            doc_comment: "#a6b0c8",
            constant: "#f78c6c",
            string: "#98c379",
            special_char: "#e5a06b",
            character: "#e5c07b",
            function: "#82aaff",
            builtin: "#7dcfff",
            keyword: "#c792ea",
            operator: "#89ddff",
            preprocessor: "#f07178",
            type_: "#ffcb6b",
            special_constant: "#ff9e64",
            error: "#ff5370",
            warning: "#ffcb6b",
            heading: "#89ddff",
            shebang: "#c0c8d8",
        }
    } else {
        BaseHues {
            comment: "#5f6470",
            doc_comment: "#4b5563",
            constant: "#b45309",
            string: "#2e7d32",
            special_char: "#b45309",
            character: "#8a5a00",
            function: "#1d5bbf",
            builtin: "#0e7490",
            keyword: "#7c3aed",
            operator: "#0b7285",
            preprocessor: "#b02a37",
            type_: "#8a5a00",
            special_constant: "#b02a37",
            error: "#c62828",
            warning: "#8a5a00",
            heading: "#0b7285",
            shebang: "#4b5563",
        }
    }
}

struct Resolved {
    bg: String,
    surface: String,
    text: String,
    muted: String,
    border: String,
    // chrome
    selection_bg: String,
    selection_fg: String,
    selection_unfocused_bg: String,
    selection_unfocused_fg: String,
    cursor: String,
    secondary_cursor: String,
    current_line_bg: String,
    current_line_number_bg: String,
    current_line_number_fg: String,
    search_bg: String,
    search_fg: String,
    bracket_match_bg: String,
    bracket_match_fg: String,
    bracket_mismatch_bg: String,
    bracket_mismatch_fg: String,
    draw_spaces: String,
    // syntax
    comment: String,
    doc_comment: String,
    constant: String,
    string: String,
    special_char: String,
    character: String,
    number: String,
    boolean: String,
    identifier: String,
    function: String,
    builtin: String,
    statement: String,
    keyword: String,
    operator: String,
    preprocessor: String,
    type_: String,
    special_constant: String,
    error: String,
    warning: String,
    note: String,
    heading: String,
    link: String,
    insertion: String,
    deletion: String,
    shebang: String,
}

fn resolve(palette: &SchemePalette) -> Resolved {
    let dark = palette.dark;
    let fallback = defaults(dark);
    let bg = sanitize(&palette.background, fallback.background);
    let mut surface = sanitize(&palette.surface, fallback.surface);
    let accent = sanitize(&palette.accent, fallback.accent);
    if surface == bg {
        surface = mix(&bg, &accent, 0.08);
    }
    let text = ensure_contrast(&sanitize(&palette.text, fallback.text), &bg, 4.5);
    let muted = ensure_contrast(&sanitize(&palette.text_muted, fallback.text_muted), &bg, 3.0);
    let border = sanitize(&palette.border, fallback.border);

    let base = base_hues(dark);
    let syntax = |hue: &str, min_ratio: f64| ensure_contrast(hue, &bg, min_ratio);

    let comment = syntax(base.comment, 4.5);
    let doc_comment = syntax(&mix(base.doc_comment, &accent, 0.2), 4.5);
    let constant = syntax(base.constant, 4.5);
    let string = syntax(base.string, 4.5);
    let special_char = syntax(base.special_char, 4.5);
    let character = syntax(base.character, 4.5);
    let number = syntax(base.constant, 4.5);
    let boolean = syntax(base.constant, 4.5);
    let identifier = text.clone();
    let function = syntax(base.function, 4.5);
    let builtin = syntax(base.builtin, 4.5);
    let statement = syntax(base.keyword, 4.5);
    let keyword = syntax(base.keyword, 4.5);
    let operator = syntax(base.operator, 4.5);
    let preprocessor = syntax(base.preprocessor, 4.5);
    let type_ = syntax(base.type_, 4.5);
    let special_constant = syntax(base.special_constant, 4.5);
    let error = syntax(base.error, 4.5);
    let warning = syntax(base.warning, 4.5);
    let note = syntax(base.function, 4.5);
    let heading = syntax(&mix(base.heading, &accent, 0.55), 4.5);
    let link = syntax(&mix(base.heading, &accent, 0.65), 4.5);
    let insertion = syntax(base.string, 4.5);
    let deletion = syntax(base.error, 4.5);
    let shebang = syntax(base.shebang, 4.5);

    let selection_bg = mix(&bg, &accent, if dark { 0.35 } else { 0.25 });
    let selection_fg = ensure_contrast(&text, &selection_bg, 4.5);
    let selection_unfocused_bg = mix(&bg, &accent, if dark { 0.16 } else { 0.12 });
    let selection_unfocused_fg = ensure_contrast(&text, &selection_unfocused_bg, 4.5);
    let cursor = ensure_contrast(&accent, &bg, 3.0);
    let secondary_cursor = ensure_contrast(&mix(&accent, &muted, 0.5), &bg, 3.0);
    let search_bg = mix(&bg, &accent, if dark { 0.5 } else { 0.4 });
    let search_fg = ensure_contrast(&text, &search_bg, 4.5);
    let bracket_match_bg = mix(&bg, &accent, 0.4);
    let bracket_match_fg = ensure_contrast(&text, &bracket_match_bg, 4.5);
    let bracket_mismatch_bg = mix(&bg, &base.error, 0.45);
    let bracket_mismatch_fg = ensure_contrast(&text, &bracket_mismatch_bg, 4.5);
    let draw_spaces = mix(&muted, &bg, 0.55);

    Resolved {
        bg,
        surface: surface.clone(),
        text: text.clone(),
        muted,
        border,
        selection_bg,
        selection_fg,
        selection_unfocused_bg,
        selection_unfocused_fg,
        cursor,
        secondary_cursor,
        current_line_bg: surface.clone(),
        current_line_number_bg: surface,
        current_line_number_fg: text.clone(),
        search_bg,
        search_fg,
        bracket_match_bg,
        bracket_match_fg,
        bracket_mismatch_bg,
        bracket_mismatch_fg,
        draw_spaces,
        comment,
        doc_comment,
        constant,
        string,
        special_char,
        character,
        number,
        boolean,
        identifier,
        function,
        builtin,
        statement,
        keyword,
        operator,
        preprocessor,
        type_,
        special_constant,
        error,
        warning,
        note,
        heading,
        link,
        insertion,
        deletion,
        shebang,
    }
}

fn push_style(out: &mut String, name: &str, attrs: &[(&str, &str)]) {
    out.push_str("  <style name=\"");
    out.push_str(&escape_xml_attr(name));
    out.push('"');
    for (key, value) in attrs {
        out.push(' ');
        out.push_str(key);
        out.push_str("=\"");
        out.push_str(&escape_xml_attr(value));
        out.push('"');
    }
    out.push_str("/>\n");
}

/// Renders a GtkSourceView 5 `.xml` style scheme document.
///
/// All palette colors are validated; malformed values fall back to the
/// mode's defaults so invalid XML or invalid color attributes are never emitted.
#[must_use]
pub fn render_style_scheme_xml(palette: &SchemePalette) -> String {
    let dark = palette.dark;
    let id = palette.id();
    let name = if dark {
        "DELIMA Dark"
    } else {
        "DELIMA Light"
    };
    let kind = if dark { "dark" } else { "light" };
    let r = resolve(palette);

    let mut out = String::with_capacity(4096);
    out.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    out.push_str(&format!(
        "<style-scheme id=\"{}\" _name=\"{}\" version=\"1.0\">\n",
        escape_xml_attr(id),
        escape_xml_attr(name)
    ));
    out.push_str("  <metadata>\n");
    out.push_str(&format!(
        "    <property name=\"variant\">{}</property>\n",
        escape_xml_attr(kind)
    ));
    out.push_str("  </metadata>\n");

    // Editor chrome.
    push_style(
        &mut out,
        "text",
        &[("foreground", &r.text), ("background", &r.bg)],
    );
    push_style(
        &mut out,
        "selection",
        &[("foreground", &r.selection_fg), ("background", &r.selection_bg)],
    );
    push_style(
        &mut out,
        "selection-unfocused",
        &[
            ("foreground", &r.selection_unfocused_fg),
            ("background", &r.selection_unfocused_bg),
        ],
    );
    push_style(&mut out, "cursor", &[("foreground", &r.cursor)]);
    push_style(
        &mut out,
        "secondary-cursor",
        &[("foreground", &r.secondary_cursor)],
    );
    push_style(
        &mut out,
        "current-line",
        &[("background", &r.current_line_bg)],
    );
    push_style(
        &mut out,
        "current-line-number",
        &[
            ("foreground", &r.current_line_number_fg),
            ("background", &r.current_line_number_bg),
        ],
    );
    push_style(
        &mut out,
        "line-numbers",
        &[("foreground", &r.muted), ("background", &r.bg)],
    );
    push_style(
        &mut out,
        "right-margin",
        &[("foreground", &r.border), ("background", &r.bg)],
    );
    push_style(
        &mut out,
        "background-pattern",
        &[("background", &r.surface)],
    );
    push_style(
        &mut out,
        "bracket-match",
        &[("foreground", &r.bracket_match_fg), ("background", &r.bracket_match_bg)],
    );
    push_style(
        &mut out,
        "bracket-mismatch",
        &[
            ("foreground", &r.bracket_mismatch_fg),
            ("background", &r.bracket_mismatch_bg),
        ],
    );
    push_style(
        &mut out,
        "draw-spaces",
        &[("foreground", &r.draw_spaces)],
    );
    push_style(
        &mut out,
        "search-match",
        &[("foreground", &r.search_fg), ("background", &r.search_bg)],
    );

    // Syntax tokens (`def:*`).
    push_style(&mut out, "def:comment", &[("foreground", &r.comment), ("italic", "true")]);
    push_style(
        &mut out,
        "def:doc-comment-element",
        &[("foreground", &r.doc_comment)],
    );
    push_style(&mut out, "def:constant", &[("foreground", &r.constant)]);
    push_style(&mut out, "def:string", &[("foreground", &r.string)]);
    push_style(
        &mut out,
        "def:special-char",
        &[("foreground", &r.special_char), ("bold", "true")],
    );
    push_style(&mut out, "def:character", &[("foreground", &r.character)]);
    push_style(&mut out, "def:number", &[("foreground", &r.number)]);
    push_style(
        &mut out,
        "def:floating-point",
        &[("foreground", &r.number)],
    );
    push_style(&mut out, "def:boolean", &[("foreground", &r.boolean)]);
    push_style(&mut out, "def:identifier", &[("foreground", &r.identifier)]);
    push_style(&mut out, "def:function", &[("foreground", &r.function)]);
    push_style(&mut out, "def:builtin", &[("foreground", &r.builtin)]);
    push_style(
        &mut out,
        "def:statement",
        &[("foreground", &r.statement), ("bold", "true")],
    );
    push_style(
        &mut out,
        "def:keyword",
        &[("foreground", &r.keyword), ("bold", "true")],
    );
    push_style(&mut out, "def:operator", &[("foreground", &r.operator)]);
    push_style(
        &mut out,
        "def:preprocessor",
        &[("foreground", &r.preprocessor)],
    );
    push_style(
        &mut out,
        "def:type",
        &[("foreground", &r.type_), ("bold", "true")],
    );
    push_style(
        &mut out,
        "def:special-constant",
        &[("foreground", &r.special_constant), ("bold", "true")],
    );
    push_style(
        &mut out,
        "def:error",
        &[("foreground", &r.error), ("bold", "true")],
    );
    push_style(&mut out, "def:warning", &[("foreground", &r.warning)]);
    push_style(
        &mut out,
        "def:note",
        &[("foreground", &r.note), ("bold", "true")],
    );
    push_style(
        &mut out,
        "def:heading",
        &[("foreground", &r.heading), ("bold", "true")],
    );
    push_style(&mut out, "def:emphasis", &[("italic", "true")]);
    push_style(&mut out, "def:strong-emphasis", &[("bold", "true")]);
    push_style(&mut out, "def:underlined", &[("underline", "single")]);
    push_style(
        &mut out,
        "def:link-destination",
        &[("foreground", &r.link), ("underline", "single")],
    );
    push_style(
        &mut out,
        "def:insertion",
        &[("foreground", &r.insertion), ("bold", "true")],
    );
    push_style(
        &mut out,
        "def:deletion",
        &[("foreground", &r.deletion), ("strikethrough", "true")],
    );
    push_style(
        &mut out,
        "def:shebang",
        &[("foreground", &r.shebang), ("bold", "true")],
    );

    out.push_str("</style-scheme>\n");
    out
}

fn open_unique_temp(dir: &Path, id: &str) -> Result<(PathBuf, fs::File), String> {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let pid = std::process::id();
    let mut last_error = None;
    for attempt in 0..8u32 {
        let path = dir.join(format!(".{id}.{pid}.{stamp}.{attempt}.tmp"));
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                last_error = Some(error);
            }
            Err(error) => {
                return Err(format!(
                    "Could not create temporary scheme {}: {error}",
                    path.display()
                ));
            }
        }
    }
    Err(format!(
        "Could not allocate a temporary scheme file in {}: {}",
        dir.display(),
        last_error.map_or_else(|| "unknown error".to_string(), |error| error.to_string())
    ))
}

/// Writes the scheme XML into `dir/{id}.xml` atomically and returns the path.
///
/// The XML is written to a unique temporary file in `dir`, flushed with
/// `sync_all()`, then renamed over the destination so readers never observe a
/// partial scheme. A failed write or rename removes the temporary file.
pub fn write_style_scheme(dir: &Path, palette: &SchemePalette) -> Result<PathBuf, String> {
    fs::create_dir_all(dir)
        .map_err(|error| format!("Could not create style directory {}: {error}", dir.display()))?;
    let xml = render_style_scheme_xml(palette);
    let path = dir.join(format!("{}.xml", palette.id()));
    let (tmp_path, mut file) = open_unique_temp(dir, palette.id())?;
    let write_result = file
        .write_all(xml.as_bytes())
        .and_then(|()| file.sync_all());
    drop(file);
    if let Err(error) = write_result {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!(
            "Could not write temporary scheme {}: {error}",
            tmp_path.display()
        ));
    }
    if let Err(error) = fs::rename(&tmp_path, &path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("Could not install {}: {error}", path.display()));
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn style_names(xml: &str) -> Vec<String> {
        let mut names = Vec::new();
        let mut rest = xml;
        while let Some(start) = rest.find("<style name=\"") {
            rest = &rest[start + "<style name=\"".len()..];
            if let Some(end) = rest.find('"') {
                names.push(rest[..end].to_string());
                rest = &rest[end + 1..];
            } else {
                break;
            }
        }
        names
    }

    fn style_attr(xml: &str, style: &str, attr: &str) -> Option<String> {
        let needle = format!("<style name=\"{style}\"");
        let start = xml.find(&needle)?;
        let rest = &xml[start..];
        let tag_end = rest.find('>')?;
        let tag = &rest[..tag_end];
        let attr_needle = format!(" {attr}=\"");
        let attr_start = tag.find(&attr_needle)? + attr_needle.len();
        let attr_rest = &tag[attr_start..];
        let attr_end = attr_rest.find('"')?;
        Some(attr_rest[..attr_end].to_string())
    }

    fn check_balanced_tags(xml: &str) -> Result<(), String> {
        let mut stack: Vec<String> = Vec::new();
        let mut rest = xml;
        while let Some(open) = rest.find('<') {
            rest = &rest[open + 1..];
            let Some(close) = rest.find('>') else {
                return Err("unterminated tag".to_string());
            };
            let content = &rest[..close];
            rest = &rest[close + 1..];
            if content.starts_with('?') || content.starts_with('!') {
                continue;
            }
            if let Some(name) = content.strip_prefix('/') {
                let name = name.trim();
                match stack.pop() {
                    Some(open_name) if open_name == name => {}
                    Some(open_name) => {
                        return Err(format!("mismatched closing tag </{name}> for <{open_name}>"));
                    }
                    None => return Err(format!("unexpected closing tag </{name}>")),
                }
            } else if content.ends_with('/') {
                continue;
            } else {
                let name = content
                    .split(|ch: char| ch.is_whitespace())
                    .next()
                    .unwrap_or("")
                    .to_string();
                if name.is_empty() {
                    return Err("empty tag name".to_string());
                }
                stack.push(name);
            }
        }
        if stack.is_empty() {
            Ok(())
        } else {
            Err(format!("unclosed tags: {stack:?}"))
        }
    }

    fn assert_valid_scheme(xml: &str, id: &str, variant: &str) {
        assert!(xml.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>"));
        assert!(xml.contains(&format!("<style-scheme id=\"{id}\"")));
        assert!(xml.contains(&format!(
            "<property name=\"variant\">{variant}</property>"
        )));
        assert!(xml.contains("</style-scheme>"));
        check_balanced_tags(xml).expect("balanced tags");
    }

    #[test]
    fn dark_scheme_is_well_formed_xml() {
        let xml = render_style_scheme_xml(&SchemePalette::dark_default("#3584e4"));
        assert_valid_scheme(&xml, SCHEME_DARK_ID, "dark");
        assert!(xml.contains("_name=\"DELIMA Dark\""));
    }

    #[test]
    fn light_scheme_is_well_formed_xml() {
        let xml = render_style_scheme_xml(&SchemePalette::light_default("#1c71d8"));
        assert_valid_scheme(&xml, SCHEME_LIGHT_ID, "light");
        assert!(xml.contains("_name=\"DELIMA Light\""));
    }

    #[test]
    fn all_standard_styles_are_present() {
        let chrome = [
            "text",
            "selection",
            "selection-unfocused",
            "cursor",
            "secondary-cursor",
            "current-line",
            "current-line-number",
            "line-numbers",
            "right-margin",
            "background-pattern",
            "bracket-match",
            "bracket-mismatch",
            "draw-spaces",
            "search-match",
        ];
        let syntax = [
            "def:comment",
            "def:doc-comment-element",
            "def:constant",
            "def:string",
            "def:special-char",
            "def:character",
            "def:number",
            "def:floating-point",
            "def:boolean",
            "def:identifier",
            "def:function",
            "def:builtin",
            "def:statement",
            "def:keyword",
            "def:operator",
            "def:preprocessor",
            "def:type",
            "def:special-constant",
            "def:error",
            "def:warning",
            "def:note",
            "def:heading",
            "def:emphasis",
            "def:strong-emphasis",
            "def:underlined",
            "def:link-destination",
            "def:insertion",
            "def:deletion",
            "def:shebang",
        ];
        for palette in [
            SchemePalette::dark_default("#3584e4"),
            SchemePalette::light_default("#1c71d8"),
        ] {
            let xml = render_style_scheme_xml(&palette);
            let names = style_names(&xml);
            for required in chrome.iter().chain(syntax.iter()) {
                assert!(names.iter().any(|name| name == required), "missing {required}");
            }
            assert_eq!(names.len(), chrome.len() + syntax.len(), "unexpected duplicate or extra styles");
        }
    }

    #[test]
    fn dark_and_light_differ_and_meet_wcag_contrast() {
        let dark = render_style_scheme_xml(&SchemePalette::dark_default("#3584e4"));
        let light = render_style_scheme_xml(&SchemePalette::light_default("#1c71d8"));
        assert_ne!(dark, light);
        assert_ne!(
            style_attr(&dark, "text", "background"),
            style_attr(&light, "text", "background")
        );

        for (label, xml) in [("dark", &dark), ("light", &light)] {
            let bg = style_attr(xml, "text", "background").expect("text background");
            for style in ["text", "def:keyword", "def:string", "def:function"] {
                let fg = style_attr(xml, style, "foreground")
                    .unwrap_or_else(|| panic!("{label}: missing foreground for {style}"));
                let ratio = contrast_ratio(&fg, &bg).expect("valid hex");
                assert!(
                    ratio >= 4.5,
                    "{label}: {style} contrast {ratio:.2} < 4.5 (fg {fg}, bg {bg})"
                );
            }
            let comment_fg =
                style_attr(xml, "def:comment", "foreground").expect("comment foreground");
            let ratio = contrast_ratio(&comment_fg, &bg).expect("valid hex");
            assert!(
                ratio >= 3.0,
                "{label}: comment contrast {ratio:.2} < 3.0"
            );
            let heading_fg =
                style_attr(xml, "def:heading", "foreground").expect("heading foreground");
            let ratio = contrast_ratio(&heading_fg, &bg).expect("valid hex");
            assert!(ratio >= 4.5, "{label}: heading contrast {ratio:.2} < 4.5");
            let link_fg = style_attr(xml, "def:link-destination", "foreground")
                .expect("link foreground");
            let ratio = contrast_ratio(&link_fg, &bg).expect("valid hex");
            assert!(ratio >= 4.5, "{label}: link contrast {ratio:.2} < 4.5");
        }
    }

    #[test]
    fn hostile_accents_keep_accent_derived_tokens_readable() {
        for accent in ["#ffff00", "#000000", "#ffffff", "#123456", "not-a-color"] {
            for palette in [
                SchemePalette::dark_default(accent),
                SchemePalette::light_default(accent),
            ] {
                let xml = render_style_scheme_xml(&palette);
                assert_valid_scheme(&xml, palette.id(), if palette.dark { "dark" } else { "light" });
                let bg = style_attr(&xml, "text", "background").expect("text background");
                for style in ["def:heading", "def:link-destination", "def:doc-comment-element"] {
                    let fg = style_attr(&xml, style, "foreground")
                        .unwrap_or_else(|| panic!("missing foreground for {style}"));
                    let ratio = contrast_ratio(&fg, &bg).expect("valid hex");
                    assert!(
                        ratio >= 4.5,
                        "accent {accent}: {style} contrast {ratio:.2} < 4.5"
                    );
                }
            }
        }
    }

    #[test]
    fn contrast_ratio_rejects_malformed_colors() {
        assert!(contrast_ratio("#ffffff", "#000000").is_some());
        assert!(contrast_ratio("#fff", "#000").is_some());
        assert!(contrast_ratio("not-a-color", "#000000").is_none());
        assert!(contrast_ratio("#ffffff", "#12345").is_none());
        assert!(contrast_ratio("#ffffff", "#gggggg").is_none());
        assert!(contrast_ratio("#ffffff", "rgba(0,0,0,1)").is_none());
        let ratio = contrast_ratio("#ffffff", "#000000").expect("valid hex");
        assert!((ratio - 21.0).abs() < 1e-6);
    }

    #[test]
    fn malformed_palette_colors_fall_back_safely() {
        let palette = SchemePalette {
            dark: true,
            accent: "#ff\"><evil".to_string(),
            background: "not-a-color".to_string(),
            surface: "#12".to_string(),
            text: "#gggggg".to_string(),
            text_muted: String::new(),
            border: "#ffff".to_string(),
        };
        let xml = render_style_scheme_xml(&palette);
        assert_valid_scheme(&xml, SCHEME_DARK_ID, "dark");
        assert!(!xml.contains("evil"));
        assert!(!xml.contains("not-a-color"));
        assert!(!xml.contains("gggggg"));
        let mut color_attrs = 0;
        for attr in ["foreground", "background"] {
            let needle = format!(" {attr}=\"");
            let mut scan = xml.as_str();
            while let Some(start) = scan.find(&needle) {
                scan = &scan[start + needle.len()..];
                let end = scan.find('"').expect("closing quote");
                let value = &scan[..end];
                assert!(
                    normalize_hex(value).is_some(),
                    "invalid {attr} value emitted: {value}"
                );
                color_attrs += 1;
                scan = &scan[end + 1..];
            }
        }
        assert!(color_attrs > 40, "expected many color attributes, got {color_attrs}");
        // Fallback background must be the dark default.
        assert_eq!(
            style_attr(&xml, "text", "background").as_deref(),
            Some("#1e1e22")
        );
    }

    #[test]
    fn xml_special_characters_are_escaped() {
        assert_eq!(
            escape_xml_attr("a&b<c>\"d'"),
            "a&amp;b&lt;c&gt;&quot;d&apos;"
        );
        let palette = SchemePalette {
            dark: false,
            accent: "#fff\"><tag&".to_string(),
            background: "#fafafa\"><boom".to_string(),
            surface: "#f0f0f4".to_string(),
            text: "#1e1e24".to_string(),
            text_muted: "#5a5a66".to_string(),
            border: "#d0d0d8".to_string(),
        };
        let xml = render_style_scheme_xml(&palette);
        assert_valid_scheme(&xml, SCHEME_LIGHT_ID, "light");
        assert!(!xml.contains("<boom"));
        assert!(!xml.contains("<tag&"));
    }

    #[test]
    fn atomic_write_creates_dir_overwrites_and_leaves_no_temp_file() {
        let root = unique_temp_dir("atomic");
        let dir = root.join("nested").join("styles");
        let dark = SchemePalette::dark_default("#3584e4");
        let path = write_style_scheme(&dir, &dark).expect("first write");
        assert_eq!(path, dir.join("delima-dark.xml"));
        let first = fs::read_to_string(&path).expect("read first");
        assert!(first.contains("<style-scheme id=\"delima-dark\""));

        let mut updated = dark.clone();
        updated.background = "#101014".to_string();
        let path_again = write_style_scheme(&dir, &updated).expect("overwrite");
        assert_eq!(path_again, path);
        let second = fs::read_to_string(&path).expect("read second");
        assert!(second.contains("background=\"#101014\""));
        assert_ne!(first, second);

        let entries: Vec<String> = fs::read_dir(&dir)
            .expect("read dir")
            .map(|entry| entry.expect("dir entry").file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["delima-dark.xml".to_string()]);
        assert!(!entries.iter().any(|name| name.ends_with(".tmp") || name.starts_with('.')));

        let light = SchemePalette::light_default("#1c71d8");
        let light_path = write_style_scheme(&dir, &light).expect("light write");
        assert!(light_path.exists());
        assert_eq!(fs::read_dir(&dir).expect("read dir").count(), 2);

        fs::remove_dir_all(&root).expect("cleanup");
    }

    #[test]
    fn cache_dir_uses_expected_suffix() {
        let dir = scheme_cache_dir();
        assert!(dir.ends_with(Path::new("delima").join("text-editor").join("styles")));
    }

    #[test]
    fn defaults_normalize_accent_and_fall_back() {
        let dark = SchemePalette::dark_default("#ABC");
        assert_eq!(dark.accent, "#aabbcc");
        assert!(dark.dark);
        let dark_fallback = SchemePalette::dark_default("bogus");
        assert_eq!(dark_fallback.accent, "#3584e4");
        let light = SchemePalette::light_default("#123456");
        assert_eq!(light.accent, "#123456");
        assert!(!light.dark);
        let light_fallback = SchemePalette::light_default("bogus");
        assert_eq!(light_fallback.accent, "#1c71d8");
    }

    fn unique_temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        std::env::temp_dir().join(format!(
            "delima-scheme-test-{tag}-{}-{nanos}",
            std::process::id()
        ))
    }
}
