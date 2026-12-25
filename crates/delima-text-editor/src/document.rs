//! Document model, atomic save, EOL/encoding metadata, and session persistence.
//!
//! Owned by Track 1 (pure logic + unit tests; no GTK widget code).

use std::path::{Path, PathBuf};

/// Line-ending convention detected from or selected for a document.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum LineEnding {
    /// Unix LF (`\n`).
    #[default]
    Lf,
    /// Windows CRLF (`\r\n`).
    CrLf,
}

impl LineEnding {
    /// Short label for the status bar.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Lf => "LF",
            Self::CrLf => "CRLF",
        }
    }
}

/// Indentation style for a document buffer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IndentStyle {
    Spaces(u8),
    Tabs(u8),
}

impl Default for IndentStyle {
    fn default() -> Self {
        Self::Spaces(4)
    }
}

/// Snapshot of one open document tab's metadata.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DocumentMeta {
    pub path: Option<PathBuf>,
    pub title: String,
    pub language_id: Option<String>,
    pub line_ending: LineEnding,
    pub indent: IndentStyle,
    pub dirty: bool,
    pub read_only: bool,
}

impl DocumentMeta {
    /// Creates metadata for a new unsaved document (`Untitled`, `Untitled 2`, ...).
    #[must_use]
    pub fn untitled(number: usize) -> Self {
        let title = if number <= 1 {
            "Untitled".to_string()
        } else {
            format!("Untitled {number}")
        };
        Self {
            path: None,
            title,
            language_id: None,
            line_ending: LineEnding::Lf,
            indent: IndentStyle::default(),
            dirty: false,
            read_only: false,
        }
    }
}

/// Loaded text file normalized to LF for GTK text buffers.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LoadedFile {
    pub text: String,
    pub line_ending: LineEnding,
    pub had_bom: bool,
    pub read_only: bool,
}

/// Persisted editor session state.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SessionState {
    pub open_files: Vec<PathBuf>,
    pub active_index: usize,
    pub root_folder: Option<PathBuf>,
    pub sidebar_visible: bool,
    pub word_wrap: bool,
    pub show_minimap: bool,
    pub font_size: u16,
}

/// Detects line endings and reads a UTF-8 file from disk.
pub fn load_file(path: &Path) -> Result<LoadedFile, String> {
    let bytes = std::fs::read(path)
        .map_err(|error| format!("Could not read {}: {error}", path.display()))?;
    let (had_bom, slice) = if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        (true, &bytes[3..])
    } else {
        (false, bytes.as_slice())
    };
    let raw = std::str::from_utf8(slice)
        .map_err(|_| format!("{} is not valid UTF-8 text.", path.display()))?;
    let line_ending = if raw.contains("\r\n") {
        LineEnding::CrLf
    } else {
        LineEnding::Lf
    };
    let text = raw.replace("\r\n", "\n");
    let read_only = std::fs::metadata(path)
        .map(|meta| meta.permissions().readonly())
        .unwrap_or(false);
    Ok(LoadedFile {
        text,
        line_ending,
        had_bom,
        read_only,
    })
}

/// Placeholder for atomic write (to be hardened by Track 1).
pub fn save_file_atomic(
    path: &Path,
    text: &str,
    line_ending: LineEnding,
    include_bom: bool,
) -> Result<(), String> {
    let _ = (line_ending, include_bom);
    std::fs::write(path, text)
        .map_err(|error| format!("Could not save {}: {error}", path.display()))
}

/// Placeholder session config path (`$XDG_CONFIG_HOME/delima/text-editor-session.conf`).
#[must_use]
pub fn session_path() -> PathBuf {
    if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(dir).join("delima/text-editor-session.conf");
    }
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(home).join(".config/delima/text-editor-session.conf");
    }
    PathBuf::from("text-editor-session.conf")
}
