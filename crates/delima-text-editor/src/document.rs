//! Document model, atomic save, EOL/encoding metadata, and session persistence.
//!
//! Owned by Track 1 (pure logic + unit tests; no GTK widget code).

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

/// Minimum persisted font size.
pub const MIN_FONT_SIZE: u16 = 8;
/// Maximum persisted font size.
pub const MAX_FONT_SIZE: u16 = 48;
/// Default persisted font size.
pub const DEFAULT_FONT_SIZE: u16 = 13;

/// Serial number used to build unique sibling temporary file names.
static TEMP_SERIAL: AtomicU64 = AtomicU64::new(0);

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

    /// Title shown in the tab strip or window title, with a dirty marker.
    #[must_use]
    pub fn display_title(&self) -> String {
        display_title(self)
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

/// Cheap identity snapshot of a file on disk, used to detect external edits.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileFingerprint {
    /// Size of the file in bytes.
    pub size: u64,
    /// Last modification time, when the platform/filesystem reports one.
    pub modified: Option<SystemTime>,
}

/// Persisted editor session state.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionState {
    pub open_files: Vec<PathBuf>,
    pub active_index: usize,
    pub root_folder: Option<PathBuf>,
    pub sidebar_visible: bool,
    pub word_wrap: bool,
    pub show_minimap: bool,
    pub font_size: u16,
}

impl Default for SessionState {
    fn default() -> Self {
        Self {
            open_files: Vec::new(),
            active_index: 0,
            root_folder: None,
            sidebar_visible: true,
            word_wrap: false,
            show_minimap: false,
            font_size: DEFAULT_FONT_SIZE,
        }
    }
}

impl SessionState {
    /// Open files that currently exist as regular files on disk.
    #[must_use]
    pub fn existing_files(&self) -> Vec<PathBuf> {
        self.open_files
            .iter()
            .filter(|path| path.is_file())
            .cloned()
            .collect()
    }

    /// Returns a copy with missing files, stale root folder, and out-of-range
    /// values removed or clamped.
    #[must_use]
    pub fn sanitized(&self) -> Self {
        let mut open_files = Vec::new();
        let mut active_index = None;
        for (index, path) in self.open_files.iter().enumerate() {
            if path.is_file() {
                if index == self.active_index {
                    active_index = Some(open_files.len());
                }
                open_files.push(path.clone());
            }
        }
        let active_index = active_index
            .unwrap_or_else(|| self.active_index.min(open_files.len().saturating_sub(1)));
        Self {
            open_files,
            active_index,
            root_folder: self
                .root_folder
                .clone()
                .filter(|path| path.is_dir()),
            sidebar_visible: self.sidebar_visible,
            word_wrap: self.word_wrap,
            show_minimap: self.show_minimap,
            font_size: self.font_size.clamp(MIN_FONT_SIZE, MAX_FONT_SIZE),
        }
    }
}

/// Detects the dominant line ending of a text file.
///
/// Mixed files choose whichever ending occurs more often; ties prefer CRLF.
/// Files with only lone CRs are reported as LF because buffers are normalized
/// to LF.
fn detect_line_ending(raw: &str) -> LineEnding {
    let bytes = raw.as_bytes();
    let mut crlf = 0usize;
    let mut lf = 0usize;
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] == b'\r' && bytes.get(index + 1) == Some(&b'\n') {
            crlf += 1;
            index += 2;
        } else if bytes[index] == b'\n' {
            lf += 1;
            index += 1;
        } else {
            index += 1;
        }
    }
    if crlf > 0 && crlf >= lf {
        LineEnding::CrLf
    } else {
        LineEnding::Lf
    }
}

/// Normalizes CRLF and lone CR line endings to LF.
fn normalize_to_lf(raw: &str) -> String {
    if !raw.contains('\r') {
        return raw.to_string();
    }
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            out.push('\n');
        } else {
            out.push(ch);
        }
    }
    out
}

/// Encodes buffer text (LF) for disk using the requested line ending.
///
/// Existing CRLF or lone CR sequences are normalized first, so saving CRLF
/// never produces `\r\r\n`.
fn encode_text(text: &str, line_ending: LineEnding) -> String {
    let lf = normalize_to_lf(text);
    match line_ending {
        LineEnding::Lf => lf,
        LineEnding::CrLf => {
            let mut out = String::with_capacity(lf.len() + lf.matches('\n').count());
            for ch in lf.chars() {
                if ch == '\n' {
                    out.push_str("\r\n");
                } else {
                    out.push(ch);
                }
            }
            out
        }
    }
}

/// Detects line endings and reads a UTF-8 file from disk.
///
/// The returned text is normalized to LF for GTK buffers. Directories,
/// permission errors, IO errors, and non-UTF-8 files are reported as errors.
pub fn load_file(path: &Path) -> Result<LoadedFile, String> {
    let metadata = std::fs::metadata(path)
        .map_err(|error| format!("Could not read {}: {error}", path.display()))?;
    if metadata.is_dir() {
        return Err(format!(
            "{} is a directory, not a text file.",
            path.display()
        ));
    }
    let bytes = std::fs::read(path)
        .map_err(|error| format!("Could not read {}: {error}", path.display()))?;
    let (had_bom, slice) = if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        (true, &bytes[3..])
    } else {
        (false, bytes.as_slice())
    };
    let raw = std::str::from_utf8(slice).map_err(|error| {
        let offset = error.valid_up_to() + if had_bom { 3 } else { 0 };
        format!(
            "{} is not valid UTF-8 text (invalid byte at offset {offset}).",
            path.display()
        )
    })?;
    let line_ending = detect_line_ending(raw);
    let text = normalize_to_lf(raw);
    Ok(LoadedFile {
        text,
        line_ending,
        had_bom,
        read_only: metadata.permissions().readonly(),
    })
}

/// Saves text atomically using a unique sibling temp file, `sync_all`, and
/// `rename`.
///
/// Preserves the permissions of an existing target. The parent directory must
/// already exist.
pub fn save_file_atomic(
    path: &Path,
    text: &str,
    line_ending: LineEnding,
    include_bom: bool,
) -> Result<(), String> {
    let encoded = encode_text(text, line_ending);
    let mut bytes = Vec::with_capacity(encoded.len() + usize::from(include_bom) * 3);
    if include_bom {
        bytes.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
    }
    bytes.extend_from_slice(encoded.as_bytes());
    atomic_write(path, &bytes, true)
}

/// Writes `bytes` to `path` via a unique sibling temp file and atomic rename.
fn atomic_write(path: &Path, bytes: &[u8], preserve_permissions: bool) -> Result<(), String> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if !parent.is_dir() {
        return Err(format!(
            "Parent directory {} does not exist.",
            parent.display()
        ));
    }
    if path.is_dir() {
        return Err(format!("{} is a directory, not a file.", path.display()));
    }
    let existing_permissions = if preserve_permissions {
        std::fs::metadata(path)
            .ok()
            .map(|metadata| metadata.permissions())
    } else {
        None
    };
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("document");
    let pid = std::process::id();
    let mut last_error = None;
    for _ in 0..16 {
        let serial = TEMP_SERIAL.fetch_add(1, Ordering::Relaxed);
        let temp_path = parent.join(format!(".{file_name}.{pid}.{serial}.tmp"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)
        {
            Ok(mut file) => {
                let write_result = (|| -> std::io::Result<()> {
                    file.write_all(bytes)?;
                    if let Some(permissions) = existing_permissions.clone() {
                        file.set_permissions(permissions)?;
                    }
                    file.sync_all()
                })();
                drop(file);
                if let Err(error) = write_result {
                    let _ = std::fs::remove_file(&temp_path);
                    return Err(format!("Could not write {}: {error}", path.display()));
                }
                if let Err(error) = std::fs::rename(&temp_path, path) {
                    let _ = std::fs::remove_file(&temp_path);
                    return Err(format!("Could not replace {}: {error}", path.display()));
                }
                return Ok(());
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                last_error = Some(error);
            }
            Err(error) => {
                return Err(format!(
                    "Could not create a temporary file beside {}: {error}",
                    path.display()
                ));
            }
        }
    }
    Err(format!(
        "Could not create a temporary file beside {}: {}",
        path.display(),
        last_error
            .map(|error| error.to_string())
            .unwrap_or_else(|| "too many collisions".to_string())
    ))
}

/// Lightweight indentation detector.
///
/// Counts lines whose leading whitespace is tabs versus spaces, skipping blank
/// and comment-like lines to avoid false positives. Space indentation is
/// snapped to 2, 4, or 8 columns.
#[must_use]
pub fn detect_indent(text: &str) -> IndentStyle {
    let mut tab_lines = 0usize;
    let mut space_widths: Vec<usize> = Vec::new();
    for line in text.lines() {
        let line = line.strip_suffix('\r').unwrap_or(line);
        let trimmed = line.trim_start_matches([' ', '\t']);
        if trimmed.is_empty() || looks_like_comment(trimmed) {
            continue;
        }
        let leading = &line[..line.len() - trimmed.len()];
        if leading.contains('\t') {
            tab_lines += 1;
        } else if !leading.is_empty() {
            space_widths.push(leading.len());
        }
    }
    if tab_lines > space_widths.len() {
        return IndentStyle::Tabs(4);
    }
    let Some(min_width) = space_widths.into_iter().min() else {
        return IndentStyle::default();
    };
    let width = if min_width <= 2 {
        2
    } else if min_width <= 4 {
        4
    } else {
        8
    };
    IndentStyle::Spaces(width)
}

/// Whether a trimmed line starts with a common comment marker.
fn looks_like_comment(trimmed: &str) -> bool {
    trimmed.starts_with("//")
        || trimmed.starts_with('#')
        || trimmed.starts_with("/*")
        || trimmed.starts_with('*')
        || trimmed.starts_with("--")
        || trimmed.starts_with(';')
        || trimmed.starts_with("<!--")
}

/// Returns a lightweight fingerprint for `path`, or `None` when the path is
/// missing, unreadable, or not a regular file.
#[must_use]
pub fn file_fingerprint(path: &Path) -> Option<FileFingerprint> {
    let metadata = std::fs::metadata(path).ok()?;
    if !metadata.is_file() {
        return None;
    }
    Some(FileFingerprint {
        size: metadata.len(),
        modified: metadata.modified().ok(),
    })
}

/// Title for tabs/window chrome; appends ` •` when the document is dirty.
#[must_use]
pub fn display_title(meta: &DocumentMeta) -> String {
    if meta.dirty {
        format!("{} •", meta.title)
    } else {
        meta.title.clone()
    }
}

/// Compares two paths, resolving symlinks and `.`/`..` when both exist.
#[must_use]
pub fn path_equals(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

/// Formats character/word/line counts for a selection (or the whole buffer).
#[must_use]
pub fn format_selection_stats(text: &str) -> String {
    let chars = text.chars().count();
    let words = text.split_whitespace().count();
    let lines = if text.is_empty() {
        0
    } else {
        text.lines().count()
    };
    format!(
        "{} {}, {} {}, {} {}",
        chars,
        plural(chars, "char", "chars"),
        words,
        plural(words, "word", "words"),
        lines,
        plural(lines, "line", "lines")
    )
}

/// Picks the singular or plural noun for `count`.
fn plural<'a>(count: usize, singular: &'a str, plural: &'a str) -> &'a str {
    if count == 1 { singular } else { plural }
}

/// Escapes a session value so it fits on one `key=value` line.
fn escape_session_value(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ => out.push(ch),
        }
    }
    out
}

/// Reverses [`escape_session_value`], leaving unknown escapes intact.
fn unescape_session_value(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('\\') => out.push('\\'),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

/// Parses tolerant boolean spellings.
fn parse_bool(value: &str) -> Option<bool> {
    match value.to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Some(true),
        "false" | "0" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// Clamps index/range fields to sensible bounds.
fn normalize_session(state: &mut SessionState) {
    state.font_size = state.font_size.clamp(MIN_FONT_SIZE, MAX_FONT_SIZE);
    state.active_index = state
        .active_index
        .min(state.open_files.len().saturating_sub(1));
}

/// Renders a session in the line-based `key=value` format.
#[must_use]
pub fn format_session(state: &SessionState) -> String {
    let mut out = String::from("# delima-text-editor session\nversion=1\n");
    out.push_str(&format!("active_index={}\n", state.active_index));
    if let Some(root) = &state.root_folder {
        out.push_str("root_folder=");
        out.push_str(&escape_session_value(&root.to_string_lossy()));
        out.push('\n');
    }
    out.push_str(&format!("sidebar_visible={}\n", state.sidebar_visible));
    out.push_str(&format!("word_wrap={}\n", state.word_wrap));
    out.push_str(&format!("show_minimap={}\n", state.show_minimap));
    out.push_str(&format!(
        "font_size={}\n",
        state.font_size.clamp(MIN_FONT_SIZE, MAX_FONT_SIZE)
    ));
    for file in &state.open_files {
        out.push_str("file=");
        out.push_str(&escape_session_value(&file.to_string_lossy()));
        out.push('\n');
    }
    out
}

/// Tolerantly parses session text; unknown/malformed lines are ignored.
#[must_use]
pub fn load_session_from_str(content: &str) -> SessionState {
    let mut state = SessionState::default();
    for raw in content.lines() {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        match key.trim() {
            "version" => {}
            "file" => {
                let path = unescape_session_value(value);
                if !path.is_empty() {
                    state.open_files.push(PathBuf::from(path));
                }
            }
            "root_folder" => {
                let path = unescape_session_value(value);
                state.root_folder = if path.is_empty() {
                    None
                } else {
                    Some(PathBuf::from(path))
                };
            }
            "active_index" => {
                if let Ok(index) = value.trim().parse::<usize>() {
                    state.active_index = index;
                }
            }
            "sidebar_visible" => {
                if let Some(flag) = parse_bool(value.trim()) {
                    state.sidebar_visible = flag;
                }
            }
            "word_wrap" => {
                if let Some(flag) = parse_bool(value.trim()) {
                    state.word_wrap = flag;
                }
            }
            "show_minimap" => {
                if let Some(flag) = parse_bool(value.trim()) {
                    state.show_minimap = flag;
                }
            }
            "font_size" => {
                if let Ok(size) = value.trim().parse::<u16>() {
                    state.font_size = size;
                }
            }
            _ => {}
        }
    }
    normalize_session(&mut state);
    state
}

/// Reads and parses a session file; missing/unreadable files yield defaults.
#[must_use]
pub fn load_session(path: &Path) -> SessionState {
    match std::fs::read_to_string(path) {
        Ok(content) => load_session_from_str(&content),
        Err(_) => SessionState::default(),
    }
}

/// Writes a session file atomically, creating parent directories if needed.
pub fn save_session(path: &Path, state: &SessionState) -> Result<(), String> {
    if let Some(parent) = path.parent().filter(|parent| !parent.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).map_err(|error| {
            format!(
                "Could not create session directory {}: {error}",
                parent.display()
            )
        })?;
    }
    let content = format_session(state);
    atomic_write(path, content.as_bytes(), false)
}

/// Default session config path (`$XDG_CONFIG_HOME/delima/text-editor-session.conf`).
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SERIAL: AtomicU64 = AtomicU64::new(0);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            let serial = TEST_SERIAL.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "delima-text-editor-{label}-{}-{serial}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }

        fn join(&self, name: &str) -> PathBuf {
            self.path.join(name)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn load_plain_lf_and_crlf_with_bom() {
        let dir = TempDir::new("load-eol");
        let lf = dir.join("lf.txt");
        std::fs::write(&lf, b"one\ntwo\n").unwrap();
        let loaded = load_file(&lf).expect("load lf");
        assert_eq!(loaded.text, "one\ntwo\n");
        assert_eq!(loaded.line_ending, LineEnding::Lf);
        assert!(!loaded.had_bom);
        assert!(!loaded.read_only);

        let crlf = dir.join("crlf.txt");
        std::fs::write(&crlf, b"\xEF\xBB\xBFone\r\ntwo\r\n").unwrap();
        let loaded = load_file(&crlf).expect("load crlf");
        assert_eq!(loaded.text, "one\ntwo\n");
        assert_eq!(loaded.line_ending, LineEnding::CrLf);
        assert!(loaded.had_bom);
    }

    #[test]
    fn load_mixed_and_lone_cr_normalizes_to_lf() {
        let dir = TempDir::new("mixed");
        let mixed = dir.join("mixed.txt");
        std::fs::write(&mixed, b"a\r\nb\nc\r\nd").unwrap();
        let loaded = load_file(&mixed).expect("load mixed");
        assert_eq!(loaded.line_ending, LineEnding::CrLf);
        assert_eq!(loaded.text, "a\nb\nc\nd");

        let lone_cr = dir.join("cr.txt");
        std::fs::write(&lone_cr, b"a\rb\rc").unwrap();
        let loaded = load_file(&lone_cr).expect("load lone cr");
        assert_eq!(loaded.line_ending, LineEnding::Lf);
        assert_eq!(loaded.text, "a\nb\nc");

        let tie = dir.join("tie.txt");
        std::fs::write(&tie, b"a\r\nb\n").unwrap();
        let loaded = load_file(&tie).expect("load tie");
        assert_eq!(loaded.line_ending, LineEnding::CrLf);
        assert_eq!(loaded.text, "a\nb\n");
    }

    #[test]
    fn load_rejects_directory_missing_and_non_utf8() {
        let dir = TempDir::new("load-errors");
        let error = load_file(&dir.path).expect_err("directory must fail");
        assert!(error.contains("directory"), "unexpected error: {error}");

        let missing = dir.join("missing.txt");
        let error = load_file(&missing).expect_err("missing must fail");
        assert!(error.contains("Could not read"), "unexpected error: {error}");

        let binary = dir.join("binary.bin");
        std::fs::write(&binary, [0x66, 0x6F, 0x80, 0xFF]).unwrap();
        let error = load_file(&binary).expect_err("non-utf8 must fail");
        assert!(error.contains("UTF-8"), "unexpected error: {error}");
    }

    #[test]
    fn save_round_trips_lf_and_crlf_without_double_cr() {
        let dir = TempDir::new("roundtrip");
        let crlf = dir.join("crlf.txt");
        save_file_atomic(&crlf, "one\ntwo\n", LineEnding::CrLf, false).unwrap();
        let bytes = std::fs::read(&crlf).unwrap();
        assert_eq!(bytes, b"one\r\ntwo\r\n");
        let loaded = load_file(&crlf).expect("reload crlf");
        assert_eq!(loaded.text, "one\ntwo\n");
        assert_eq!(loaded.line_ending, LineEnding::CrLf);
        assert!(!loaded.had_bom);

        // Input that already contains CRLF and lone CR must not become \r\r\n.
        save_file_atomic(&crlf, "a\r\nb\rc\nd", LineEnding::CrLf, false).unwrap();
        let bytes = std::fs::read(&crlf).unwrap();
        assert_eq!(bytes, b"a\r\nb\r\nc\r\nd");
        assert!(!bytes.windows(4).any(|window| window == b"\r\r\n\r"));

        let lf = dir.join("lf.txt");
        save_file_atomic(&lf, "a\r\nb\rc\n", LineEnding::Lf, false).unwrap();
        let bytes = std::fs::read(&lf).unwrap();
        assert_eq!(bytes, b"a\nb\nc\n");
    }

    #[test]
    fn save_bom_round_trip() {
        let dir = TempDir::new("bom");
        let path = dir.join("bom.txt");
        save_file_atomic(&path, "hello\n", LineEnding::Lf, true).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(bytes, b"\xEF\xBB\xBFhello\n");
        let loaded = load_file(&path).expect("load bom");
        assert!(loaded.had_bom);
        assert_eq!(loaded.text, "hello\n");
    }

    #[test]
    fn atomic_save_replaces_content_and_leaves_no_temp_files() {
        let dir = TempDir::new("atomic");
        let path = dir.join("doc.txt");
        std::fs::write(&path, "old").unwrap();
        save_file_atomic(&path, "new content", LineEnding::Lf, false).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new content");
        let names: Vec<String> = std::fs::read_dir(&dir.path)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["doc.txt".to_string()]);
    }

    #[cfg(unix)]
    #[test]
    fn atomic_save_preserves_unix_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new("perms");
        let path = dir.join("secret.txt");
        std::fs::write(&path, "old").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        save_file_atomic(&path, "new", LineEnding::Lf, false).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o640);
    }

    #[test]
    fn save_reports_missing_parent_directory() {
        let dir = TempDir::new("missing-parent");
        let path = dir.join("nope").join("file.txt");
        let error = save_file_atomic(&path, "data", LineEnding::Lf, false)
            .expect_err("missing parent must fail");
        assert!(
            error.contains("Parent directory") || error.contains("parent"),
            "unexpected error: {error}"
        );
        assert!(!dir.join("nope").exists());
        assert!(
            std::fs::read_dir(&dir.path).unwrap().next().is_none(),
            "no temp files should be left behind"
        );
    }

    #[test]
    fn detect_indent_prefers_tabs_and_snaps_spaces() {
        assert_eq!(
            detect_indent("fn main() {\n\tprintln!();\n}\n"),
            IndentStyle::Tabs(4)
        );
        assert_eq!(
            detect_indent("fn main() {\n  let x = 1;\n  if x {\n    return;\n  }\n}\n"),
            IndentStyle::Spaces(2)
        );
        assert_eq!(
            detect_indent("fn main() {\n    let x = 1;\n    if x {\n        return;\n    }\n}\n"),
            IndentStyle::Spaces(4)
        );
        assert_eq!(
            detect_indent("fn main() {\n        let x = 1;\n}\n"),
            IndentStyle::Spaces(8)
        );
        assert_eq!(detect_indent(""), IndentStyle::Spaces(4));
        assert_eq!(detect_indent("plain text\nno indent\n"), IndentStyle::Spaces(4));
    }

    #[test]
    fn detect_indent_ignores_blank_and_comment_lines() {
        let text = "\n    \n  // comment\n    # another\n\t/* block */\n    let x = 1;\n";
        assert_eq!(detect_indent(text), IndentStyle::Spaces(4));
        let tabbed = "\t// comment\n\tlet x = 1;\n\tlet y = 2;\n";
        assert_eq!(detect_indent(tabbed), IndentStyle::Tabs(4));
    }

    #[test]
    fn file_fingerprint_tracks_changes_and_deletions() {
        let dir = TempDir::new("fingerprint");
        let path = dir.join("data.txt");
        assert_eq!(file_fingerprint(&path), None);
        assert_eq!(file_fingerprint(&dir.path), None);

        std::fs::write(&path, "abc").unwrap();
        let first = file_fingerprint(&path).expect("fingerprint after create");
        assert_eq!(first.size, 3);
        assert!(first.modified.is_some());

        std::fs::write(&path, "abcdef").unwrap();
        let second = file_fingerprint(&path).expect("fingerprint after edit");
        assert_eq!(second.size, 6);
        assert_ne!(first, second);

        std::fs::remove_file(&path).unwrap();
        assert_eq!(file_fingerprint(&path), None);
    }

    #[test]
    fn display_title_and_path_helpers() {
        let mut meta = DocumentMeta::untitled(1);
        assert_eq!(display_title(&meta), "Untitled");
        assert_eq!(meta.display_title(), "Untitled");
        meta.dirty = true;
        assert_eq!(display_title(&meta), "Untitled •");
        assert_eq!(meta.display_title(), "Untitled •");

        let dir = TempDir::new("paths");
        let path = dir.join("a.txt");
        std::fs::write(&path, "x").unwrap();
        let dotted = dir.path.join(".").join("a.txt");
        assert!(path_equals(&path, &path));
        assert!(path_equals(&path, &dotted));
        assert!(!path_equals(&path, &dir.join("b.txt")));
    }

    #[test]
    fn selection_stats_formatting() {
        assert_eq!(format_selection_stats(""), "0 chars, 0 words, 0 lines");
        assert_eq!(format_selection_stats("hello"), "5 chars, 1 word, 1 line");
        assert_eq!(
            format_selection_stats("hello world\nsecond line\n"),
            "24 chars, 4 words, 2 lines"
        );
    }

    #[test]
    fn session_format_round_trips_special_paths() {
        let state = SessionState {
            open_files: vec![
                PathBuf::from("/tmp/my file.txt"),
                PathBuf::from("/tmp/with=equals/ünïcode.txt"),
                PathBuf::from("/tmp/back\\slash\nand\rnewline.txt"),
            ],
            active_index: 2,
            root_folder: Some(PathBuf::from("/tmp/root folder")),
            sidebar_visible: false,
            word_wrap: true,
            show_minimap: true,
            font_size: 17,
        };
        let formatted = format_session(&state);
        assert!(formatted.contains("version=1"));
        assert_eq!(load_session_from_str(&formatted), state);
    }

    #[test]
    fn session_parser_is_tolerant_and_clamps_values() {
        let content = "\
# comment
version=1
unknown_key=whatever
garbage line without separator
file=/tmp/a.txt
file=
file=/tmp/b.txt
active_index=99
sidebar_visible=maybe
word_wrap=yes
font_size=999
font_size=oops
";
        let state = load_session_from_str(content);
        assert_eq!(
            state.open_files,
            vec![PathBuf::from("/tmp/a.txt"), PathBuf::from("/tmp/b.txt")]
        );
        assert_eq!(state.active_index, 1);
        assert!(state.sidebar_visible);
        assert!(state.word_wrap);
        assert!(!state.show_minimap);
        assert_eq!(state.font_size, MAX_FONT_SIZE);

        let low = load_session_from_str("font_size=1\nactive_index=5\n");
        assert_eq!(low.font_size, MIN_FONT_SIZE);
        assert_eq!(low.active_index, 0);

        let defaults = load_session_from_str("");
        assert_eq!(defaults, SessionState::default());
        assert!(defaults.sidebar_visible);
        assert_eq!(defaults.font_size, DEFAULT_FONT_SIZE);
    }

    #[test]
    fn save_and_load_session_file_creates_parents() {
        let dir = TempDir::new("session-file");
        let path = dir.join("nested").join("config").join("session.conf");
        assert_eq!(load_session(&path), SessionState::default());

        let doc = dir.join("doc.txt");
        std::fs::write(&doc, "hello").unwrap();
        let state = SessionState {
            open_files: vec![doc.clone()],
            active_index: 0,
            root_folder: Some(dir.path.clone()),
            sidebar_visible: false,
            word_wrap: true,
            show_minimap: true,
            font_size: 20,
        };
        save_session(&path, &state).unwrap();
        assert_eq!(load_session(&path), state);

        let names: Vec<String> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["session.conf".to_string()]);
    }

    #[test]
    fn existing_files_and_sanitized_drop_missing_paths() {
        let dir = TempDir::new("sanitized");
        let first = dir.join("first.txt");
        let second = dir.join("second.txt");
        let missing = dir.join("missing.txt");
        std::fs::write(&first, "a").unwrap();
        std::fs::write(&second, "b").unwrap();

        let state = SessionState {
            open_files: vec![first.clone(), missing.clone(), second.clone()],
            active_index: 2,
            root_folder: Some(dir.join("no-such-root")),
            sidebar_visible: true,
            word_wrap: false,
            show_minimap: true,
            font_size: 100,
        };
        assert_eq!(state.existing_files(), vec![first.clone(), second.clone()]);

        let sanitized = state.sanitized();
        assert_eq!(sanitized.open_files, vec![first, second.clone()]);
        assert_eq!(sanitized.active_index, 1);
        assert_eq!(sanitized.root_folder, None);
        assert_eq!(sanitized.font_size, MAX_FONT_SIZE);

        let active_missing = SessionState {
            open_files: vec![missing, second],
            active_index: 0,
            ..SessionState::default()
        };
        let sanitized = active_missing.sanitized();
        assert_eq!(sanitized.open_files.len(), 1);
        assert_eq!(sanitized.active_index, 0);
    }
}
