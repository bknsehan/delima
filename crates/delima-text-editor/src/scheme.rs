//! Dynamic GtkSourceView 5 style scheme XML generator synced with Tupai palettes.
//!
//! Owned by Track 2 (pure XML generation + filesystem install + unit tests).

use std::path::{Path, PathBuf};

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
}

/// Renders a GtkSourceView 5 `.xml` style scheme document (placeholder for Track 2).
#[must_use]
pub fn render_style_scheme_xml(palette: &SchemePalette) -> String {
    let id = palette.id();
    let name = if palette.dark {
        "DELIMA Dark"
    } else {
        "DELIMA Light"
    };
    let kind = if palette.dark { "dark" } else { "light" };
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<style-scheme id="{id}" _name="{name}" version="1.0">
  <metadata>
    <property name="variant">{kind}</property>
  </metadata>
  <style name="text" foreground="{fg}" background="{bg}"/>
  <style name="cursor" foreground="{accent}"/>
  <style name="current-line" background="{surface}"/>
  <style name="line-numbers" foreground="{muted}" background="{bg}"/>
  <style name="line-numbers-current" foreground="{fg}" background="{surface}"/>
  <style name="bracket-match" background="{border}" bold="true"/>
</style-scheme>
"#,
        fg = palette.text,
        bg = palette.background,
        accent = palette.accent,
        surface = palette.surface,
        muted = palette.text_muted,
        border = palette.border,
    )
}

/// Writes the scheme XML into `dir/{id}.xml` and returns the written path.
pub fn write_style_scheme(dir: &Path, palette: &SchemePalette) -> Result<PathBuf, String> {
    std::fs::create_dir_all(dir)
        .map_err(|error| format!("Could not create style directory {}: {error}", dir.display()))?;
    let path = dir.join(format!("{}.xml", palette.id()));
    std::fs::write(&path, render_style_scheme_xml(palette))
        .map_err(|error| format!("Could not write {}: {error}", path.display()))?;
    Ok(path)
}
