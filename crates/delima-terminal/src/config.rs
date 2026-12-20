//! User configuration: `$XDG_CONFIG_HOME/delima/terminal.conf`.
//!
//! A small `key=value` file in the same shape as `appearance.conf`, read once
//! at startup. Every key is optional and an unknown or malformed line is
//! ignored, so a half-edited file never stops the terminal from opening.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::{FONT_SIZE, FONT_SIZE_MAX, FONT_SIZE_MIN};

/// Default terminal monospace family.
///
/// Pango and fontconfig substitute an installed fallback when `JetBrains Mono`
/// (`ttf-jetbrains-mono`) is missing, so the terminal still opens with a
/// monospace face rather than failing.
pub const DEFAULT_FONT_FAMILY: &str = "JetBrains Mono";

/// Runtime settings for the terminal.
#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    /// Font family; Pango falls back per glyph for CJK and emoji.
    pub font_family: String,
    /// Font size in points.
    pub font_size: f64,
    /// Cursor shape preference.
    pub cursor_shape: CursorShape,
    /// Blink the cursor while the pane is focused.
    pub cursor_blink: bool,
    /// Draw the cursor comet on large jumps.
    pub cursor_smear: bool,
    /// Scrollback lines per pane.
    pub scrollback: usize,
}

/// Cursor shape selected in preferences.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CursorShape {
    /// Solid block caret.
    #[default]
    Block,
    /// Vertical beam caret.
    Beam,
    /// Horizontal underline caret.
    Underline,
}

impl CursorShape {
    /// Every shape in preference-menu order.
    pub const ALL: [Self; 3] = [Self::Block, Self::Beam, Self::Underline];

    /// Stable spelling used in `terminal.conf`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Block => "block",
            Self::Beam => "beam",
            Self::Underline => "underline",
        }
    }

    /// Human-readable label for the preferences selector.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Block => "Block",
            Self::Beam => "Beam",
            Self::Underline => "Underline",
        }
    }

    /// Parses either spelling accepted from the config file.
    #[must_use]
    fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "block" => Some(Self::Block),
            "beam" => Some(Self::Beam),
            "underline" => Some(Self::Underline),
            _ => None,
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            font_family: DEFAULT_FONT_FAMILY.to_owned(),
            font_size: FONT_SIZE,
            cursor_shape: CursorShape::Block,
            cursor_blink: true,
            cursor_smear: true,
            scrollback: crate::session::SCROLLBACK_LINES,
        }
    }
}

impl Config {
    /// Highest accepted scrollback, in lines.
    ///
    /// The grid keeps one row per line, so an unbounded value is a memory leak
    /// with extra steps.
    pub const SCROLLBACK_MAX: usize = 200_000;

    /// Parses a configuration file, keeping defaults for missing keys.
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
            let value = value.trim();
            match key.trim() {
                "font_family" | "font-family" => {
                    if !value.is_empty() {
                        config.font_family = value.to_owned();
                    }
                }
                "font_size" | "font-size" => {
                    if let Ok(size) = value.parse::<f64>()
                        && size.is_finite()
                    {
                        config.font_size = size.clamp(FONT_SIZE_MIN, FONT_SIZE_MAX);
                    }
                }
                "cursor_shape" | "cursor-shape" => {
                    if let Some(shape) = CursorShape::parse(value) {
                        config.cursor_shape = shape;
                    }
                }
                "cursor_blink" | "cursor-blink" => {
                    if let Some(enabled) = parse_bool(value) {
                        config.cursor_blink = enabled;
                    }
                }
                "cursor_smear" | "cursor-smear" => {
                    if let Some(enabled) = parse_bool(value) {
                        config.cursor_smear = enabled;
                    }
                }
                "scrollback" => {
                    if let Ok(lines) = value.parse::<usize>() {
                        config.scrollback = lines.clamp(100, Self::SCROLLBACK_MAX);
                    }
                }
                _ => {}
            }
        }
        config
    }

    /// Reads the configuration, falling back to the defaults when it is absent.
    #[must_use]
    pub fn load(path: &Path) -> Self {
        std::fs::read_to_string(path)
            .map(|text| Self::parse(&text))
            .unwrap_or_default()
    }

    /// Serializes every setting into the `key=value` format accepted by [`Self::parse`].
    #[must_use]
    pub fn serialize(&self) -> String {
        format!(
            "font_family={}\nfont_size={}\ncursor_shape={}\ncursor_blink={}\ncursor_smear={}\nscrollback={}\n",
            self.font_family,
            self.font_size,
            self.cursor_shape.as_str(),
            self.cursor_blink,
            self.cursor_smear,
            self.scrollback,
        )
    }

    /// Atomically writes this configuration to `path`.
    ///
    /// The temporary sibling is written in the same directory so the final
    /// rename never crosses filesystems, and the parent directory is created
    /// when it does not exist yet.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        static SERIAL: AtomicU64 = AtomicU64::new(0);

        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let serial = SERIAL.fetch_add(1, Ordering::Relaxed);
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "terminal.conf".into());
        let temp = path.with_file_name(format!(".{name}.{}.{serial}.tmp", std::process::id()));
        {
            let mut file = fs::File::create(&temp)?;
            file.write_all(self.serialize().as_bytes())?;
            file.sync_all()?;
        }
        if let Err(error) = fs::rename(&temp, path) {
            let _ = fs::remove_file(&temp);
            return Err(error);
        }
        Ok(())
    }
}

/// Path of the terminal's configuration file.
///
/// `DELIMA_TERMINAL_CONFIG` overrides it, which is what the tests and the
/// verification runs use.
#[must_use]
pub fn config_path() -> PathBuf {
    resolve_path(
        std::env::var_os("DELIMA_TERMINAL_CONFIG"),
        std::env::var_os("XDG_CONFIG_HOME"),
        std::env::var_os("HOME"),
    )
}

/// Resolves the configuration path from explicit environment values.
///
/// Split out so the precedence can be tested without mutating the process
/// environment (which `forbid(unsafe_code)` rules out).
#[must_use]
pub fn resolve_path(
    override_path: Option<std::ffi::OsString>,
    xdg_config_home: Option<std::ffi::OsString>,
    home: Option<std::ffi::OsString>,
) -> PathBuf {
    if let Some(path) = override_path {
        return PathBuf::from(path);
    }
    let base = xdg_config_home
        .map(PathBuf::from)
        .or_else(|| home.map(|home| PathBuf::from(home).join(".config")))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("delima").join("terminal.conf")
}

/// Parses the spellings accepted for a boolean setting.
fn parse_bool(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "on" | "yes" => Some(true),
        "0" | "false" | "off" | "no" => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_used_for_missing_keys() {
        let config = Config::parse("");
        assert_eq!(config, Config::default());
        assert_eq!(config.cursor_shape, CursorShape::Block);
        assert!(config.cursor_blink);
        assert!(config.cursor_smear);
        assert_eq!(config.font_family, "JetBrains Mono");
        assert_eq!(config.font_family, DEFAULT_FONT_FAMILY);
    }

    #[test]
    fn configured_font_family_overrides_the_default() {
        let config = Config::parse("font_family=Monospace\n");
        assert_eq!(config.font_family, "Monospace");
        let missing = Config::parse("");
        assert_eq!(missing.font_family, "JetBrains Mono");
    }

    #[test]
    fn parses_every_key() {
        let config = Config::parse(
            "# comment\nfont_family=JetBrains Mono\nfont_size=14.5\ncursor_shape=beam\ncursor_blink=off\ncursor_smear=off\nscrollback=5000\n",
        );
        assert_eq!(config.font_family, "JetBrains Mono");
        assert!((config.font_size - 14.5).abs() < 1e-9);
        assert_eq!(config.cursor_shape, CursorShape::Beam);
        assert!(!config.cursor_blink);
        assert!(!config.cursor_smear);
        assert_eq!(config.scrollback, 5000);
    }

    #[test]
    fn clamps_out_of_range_values() {
        let config = Config::parse("font_size=400\nscrollback=999999999");
        assert!((config.font_size - FONT_SIZE_MAX).abs() < 1e-9);
        assert_eq!(config.scrollback, Config::SCROLLBACK_MAX);
        let tiny = Config::parse("font_size=0.1");
        assert!((tiny.font_size - FONT_SIZE_MIN).abs() < 1e-9);
    }

    #[test]
    fn ignores_malformed_lines() {
        let config = Config::parse(
            "garbage\nfont_size=abc\ncursor_shape=triangle\ncursor_blink=maybe\ncursor_smear=maybe\n=9\n",
        );
        assert_eq!(config, Config::default());
    }

    #[test]
    fn serialize_round_trip_preserves_every_field() {
        let config = Config {
            font_family: "JetBrains Mono".to_owned(),
            font_size: 14.5,
            cursor_shape: CursorShape::Underline,
            cursor_blink: false,
            cursor_smear: false,
            scrollback: 5000,
        };
        assert_eq!(Config::parse(&config.serialize()), config);
    }

    #[test]
    fn save_and_load_round_trip_persists_updated_font_size() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default();
        let path = std::env::temp_dir()
            .join(format!(
                "delima-terminal-config-{}-{unique}",
                std::process::id()
            ))
            .join("terminal.conf");
        let config = Config {
            font_size: 17.0,
            cursor_shape: CursorShape::Beam,
            cursor_blink: false,
            cursor_smear: false,
            scrollback: 8000,
            ..Config::default()
        };

        config.save(&path).expect("save terminal.conf");
        let loaded = Config::load(&path);
        assert_eq!(loaded, config);
        assert!((loaded.font_size - 17.0).abs() < 1e-9);

        if let Some(parent) = path.parent() {
            let _ = fs::remove_dir_all(parent);
        }
    }

    #[test]
    fn cursor_spellings_and_aliases_round_trip() {
        for (value, shape) in [
            ("block", CursorShape::Block),
            ("beam", CursorShape::Beam),
            ("underline", CursorShape::Underline),
        ] {
            let parsed = Config::parse(&format!("cursor-shape={value}\ncursor-blink=no\n"));
            assert_eq!(parsed.cursor_shape, shape);
            assert!(!parsed.cursor_blink);
            assert!(
                parsed
                    .serialize()
                    .contains(&format!("cursor_shape={value}\n"))
            );
            assert!(parsed.serialize().contains("cursor_blink=false\n"));
        }
    }

    #[test]
    fn override_path_wins_over_xdg_and_home() {
        assert_eq!(
            resolve_path(
                Some("/tmp/example-terminal.conf".into()),
                Some("/xdg".into()),
                Some("/home/user".into()),
            ),
            PathBuf::from("/tmp/example-terminal.conf")
        );
        assert_eq!(
            resolve_path(None, Some("/xdg".into()), Some("/home/user".into())),
            PathBuf::from("/xdg/delima/terminal.conf")
        );
        assert_eq!(
            resolve_path(None, None, Some("/home/user".into())),
            PathBuf::from("/home/user/.config/delima/terminal.conf")
        );
    }
}
