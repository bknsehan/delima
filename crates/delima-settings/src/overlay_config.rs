//! Performance overlay (FPS HUD) configuration.
//!
//! Stored in `~/.config/delima/overlay.conf` (`$XDG_CONFIG_HOME` when set).
//! Writes go through a temporary sibling and `rename`, and unknown keys and
//! comments in an existing file are preserved.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::default_apps::write_atomic;

/// How the compositor draws its performance HUD.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum OverlayMode {
    /// HUD disabled; the compositor does no overlay work.
    #[default]
    Off,
    /// Compact FPS readout.
    Compact,
    /// Detailed HUD with FPS, frametime and 1% low.
    Detailed,
}

impl OverlayMode {
    /// Every mode in display order.
    pub const ALL: [Self; 3] = [Self::Off, Self::Compact, Self::Detailed];

    /// Parses a config value.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "off" => Some(Self::Off),
            "compact" => Some(Self::Compact),
            "detailed" => Some(Self::Detailed),
            _ => None,
        }
    }

    /// Canonical config spelling.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Compact => "compact",
            Self::Detailed => "detailed",
        }
    }

    /// Human label for the settings UI.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Compact => "Compact",
            Self::Detailed => "Detailed",
        }
    }

    /// Index in [`OverlayMode::ALL`].
    #[must_use]
    pub fn index(self) -> u32 {
        Self::ALL
            .iter()
            .position(|mode| *mode == self)
            .map_or(0, |index| index as u32)
    }
}

/// Where the HUD sits on the output.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum OverlayCorner {
    /// Top-left corner.
    #[default]
    TopLeft,
    /// Top-right corner.
    TopRight,
    /// Bottom-left corner.
    BottomLeft,
    /// Bottom-right corner.
    BottomRight,
}

impl OverlayCorner {
    /// Every corner in display order.
    pub const ALL: [Self; 4] = [
        Self::TopLeft,
        Self::TopRight,
        Self::BottomLeft,
        Self::BottomRight,
    ];

    /// Parses a config value.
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

    /// Canonical config spelling.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TopLeft => "top-left",
            Self::TopRight => "top-right",
            Self::BottomLeft => "bottom-left",
            Self::BottomRight => "bottom-right",
        }
    }

    /// Human label for the settings UI.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::TopLeft => "Top-Left",
            Self::TopRight => "Top-Right",
            Self::BottomLeft => "Bottom-Left",
            Self::BottomRight => "Bottom-Right",
        }
    }

    /// Index in [`OverlayCorner::ALL`].
    #[must_use]
    pub fn index(self) -> u32 {
        Self::ALL
            .iter()
            .position(|corner| *corner == self)
            .map_or(0, |index| index as u32)
    }
}

/// Performance overlay settings.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct OverlayConfig {
    /// HUD mode.
    pub mode: OverlayMode,
    /// HUD corner.
    pub corner: OverlayCorner,
}

impl OverlayConfig {
    /// Path to `overlay.conf` under the user's config home.
    #[must_use]
    pub fn path() -> PathBuf {
        default_path()
    }

    /// Loads the user's config, falling back to defaults on error.
    #[must_use]
    pub fn load() -> Self {
        Self::load_from(&default_path())
    }

    /// Loads a config from an explicit path, falling back to defaults when the
    /// file is missing or unreadable.
    #[must_use]
    pub fn load_from(path: &Path) -> Self {
        match fs::read_to_string(path) {
            Ok(content) => parse_content(&content),
            Err(_) => Self::default(),
        }
    }

    /// Writes the user's config atomically.
    pub fn save(&self) -> io::Result<()> {
        self.save_to(&default_path())
    }

    /// Writes the config to an explicit path atomically, preserving comments
    /// and unknown keys already present in the file.
    pub fn save_to(&self, path: &Path) -> io::Result<()> {
        let existing = match fs::read_to_string(path) {
            Ok(content) => content,
            Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
            Err(error) => return Err(error),
        };
        let content = render_content(&existing, *self);
        write_atomic(path, &content)
    }
}

/// `$XDG_CONFIG_HOME/delima/overlay.conf`, else `~/.config/delima/overlay.conf`.
#[must_use]
pub fn default_path() -> PathBuf {
    let config_home = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|value| !value.is_empty())
                .map(|home| PathBuf::from(home).join(".config"))
        })
        .unwrap_or_else(|| PathBuf::from(".").join(".config"));
    config_home.join("delima").join("overlay.conf")
}

fn parse_content(content: &str) -> OverlayConfig {
    let mut config = OverlayConfig::default();
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
            continue;
        }
        let Some((key, value)) = trimmed.split_once('=') else {
            continue;
        };
        match key.trim() {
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

fn render_content(existing: &str, config: OverlayConfig) -> String {
    let mut lines = Vec::new();
    let mut wrote_mode = false;
    let mut wrote_corner = false;
    for line in existing.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with('#') || trimmed.starts_with(';') {
            lines.push(line.to_string());
            continue;
        }
        if let Some((key, _)) = trimmed.split_once('=') {
            match key.trim() {
                "mode" => {
                    if !wrote_mode {
                        lines.push(format!("mode = {}", config.mode.as_str()));
                        wrote_mode = true;
                    }
                    continue;
                }
                "corner" => {
                    if !wrote_corner {
                        lines.push(format!("corner = {}", config.corner.as_str()));
                        wrote_corner = true;
                    }
                    continue;
                }
                _ => {}
            }
        }
        lines.push(line.to_string());
    }
    if !wrote_mode {
        lines.push(format!("mode = {}", config.mode.as_str()));
    }
    if !wrote_corner {
        lines.push(format!("corner = {}", config.corner.as_str()));
    }
    let mut output = lines.join("\n");
    output.push('\n');
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn scratch_dir(name: &str) -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default();
        std::env::temp_dir().join(format!(
            "delima-settings-overlay-{name}-{}-{unique}",
            std::process::id()
        ))
    }

    #[test]
    fn defaults_and_parsing_cover_both_enums() {
        assert_eq!(
            OverlayConfig::default(),
            OverlayConfig {
                mode: OverlayMode::Off,
                corner: OverlayCorner::TopLeft,
            }
        );
        let missing = scratch_dir("missing");
        assert_eq!(
            OverlayConfig::load_from(&missing.join("overlay.conf")),
            OverlayConfig::default()
        );

        for mode in OverlayMode::ALL {
            assert_eq!(OverlayMode::parse(mode.as_str()), Some(mode));
            assert_eq!(OverlayMode::ALL[mode.index() as usize], mode);
        }
        for corner in OverlayCorner::ALL {
            assert_eq!(OverlayCorner::parse(corner.as_str()), Some(corner));
            assert_eq!(OverlayCorner::ALL[corner.index() as usize], corner);
        }
        assert_eq!(OverlayMode::parse("DETAILED"), Some(OverlayMode::Detailed));
        assert_eq!(OverlayMode::parse("bogus"), None);
        assert_eq!(
            OverlayCorner::parse("Bottom-Right"),
            Some(OverlayCorner::BottomRight)
        );
        assert_eq!(OverlayCorner::parse("bogus"), None);
    }

    #[test]
    fn atomic_round_trip_preserves_comments_and_unknown_keys() {
        let dir = scratch_dir("roundtrip");
        let path = dir.join("overlay.conf");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            &path,
            "# Performance HUD settings\n\
             mode = off\n\
             # keep this vendor key\n\
             vendor_key = preserve-me\n\
             corner = bottom-right\n",
        )
        .unwrap();

        let loaded = OverlayConfig::load_from(&path);
        assert_eq!(loaded.mode, OverlayMode::Off);
        assert_eq!(loaded.corner, OverlayCorner::BottomRight);

        let updated = OverlayConfig {
            mode: OverlayMode::Detailed,
            corner: OverlayCorner::TopRight,
        };
        updated.save_to(&path).unwrap();

        let content = fs::read_to_string(&path).unwrap();
        assert!(content.contains("# Performance HUD settings"));
        assert!(content.contains("# keep this vendor key"));
        assert!(content.contains("vendor_key = preserve-me"));
        assert!(content.contains("mode = detailed"));
        assert!(content.contains("corner = top-right"));
        assert!(!content.contains("mode = off"));
        assert_eq!(OverlayConfig::load_from(&path), updated);

        // No temporary siblings survive the atomic rename.
        let names: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["overlay.conf".to_string()]);

        // A second save replaces the known keys without duplicating them.
        let off = OverlayConfig::default();
        off.save_to(&path).unwrap();
        let content = fs::read_to_string(&path).unwrap();
        assert!(content.contains("# keep this vendor key"));
        assert!(content.contains("vendor_key = preserve-me"));
        assert_eq!(content.matches("mode =").count(), 1);
        assert_eq!(content.matches("corner =").count(), 1);
        assert!(content.contains("mode = off"));
        assert!(content.contains("corner = top-left"));
        assert_eq!(OverlayConfig::load_from(&path), off);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_keys_are_appended_without_dropping_existing_lines() {
        let dir = scratch_dir("append");
        let path = dir.join("overlay.conf");
        fs::create_dir_all(&dir).unwrap();
        fs::write(&path, "# note\nother = value\n").unwrap();

        let config = OverlayConfig {
            mode: OverlayMode::Compact,
            corner: OverlayCorner::BottomLeft,
        };
        config.save_to(&path).unwrap();
        let content = fs::read_to_string(&path).unwrap();
        assert!(content.contains("# note"));
        assert!(content.contains("other = value"));
        assert!(content.contains("mode = compact"));
        assert!(content.contains("corner = bottom-left"));
        assert_eq!(OverlayConfig::load_from(&path), config);

        let _ = fs::remove_dir_all(&dir);
    }
}
