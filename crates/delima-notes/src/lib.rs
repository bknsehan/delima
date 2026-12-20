//! Pure document, file-lifecycle, settings and recovery model for
//! `delima-notes`.
//!
//! Nothing in this module touches GTK, so the rules for filenames, text
//! encoding, line endings, safe replacement, concurrent edits and draft
//! recovery can be exercised without a display.

#![forbid(unsafe_code)]

pub mod storage;

use std::cmp::Ordering;
use std::env;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// The application ID shared by the binary, windows and desktop integration.
pub const APP_ID: &str = "io.delima.DelimaNotes";
/// The product name shown in the title bar and taskbar.
pub const APP_NAME: &str = "Notes";
/// The custom application icon name shipped under `delima-icons`.
pub const ICON_NAME: &str = "delima-notes";

/// Supported note extensions, lowercase.
pub const NOTE_EXTENSIONS: [&str; 2] = ["txt", "md"];
/// Default extension for a new note.
pub const DEFAULT_EXTENSION: &str = "txt";
/// Markdown extension.
pub const MARKDOWN_EXTENSION: &str = "md";

/// Whether `path` has a `.txt` or `.md` extension (case-insensitive).
#[must_use]
pub fn is_supported_note_path(path: &Path) -> bool {
    extension_of(path).is_some_and(|ext| NOTE_EXTENSIONS.contains(&ext.as_str()))
}

/// Lowercase extension of `path`, when present and non-empty.
#[must_use]
pub fn extension_of(path: &Path) -> Option<String> {
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase)
        .filter(|ext| !ext.is_empty())
}

/// Returns `true` when `path` sits directly inside `folder`.
#[must_use]
pub fn is_in_notes_folder(path: &Path, folder: &Path) -> bool {
    path.parent() == Some(folder)
}

/// How a document is saved: notes-folder documents autosave, external ones
/// use explicit Save.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    /// A note in the selected notes folder.
    NotesFolder,
    /// A file opened outside the notes folder (or through Open File).
    External,
}

impl Origin {
    /// Stable spelling used by the draft and settings files.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotesFolder => "notes",
            Self::External => "external",
        }
    }

    /// Parses the stable spelling.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "notes" => Some(Self::NotesFolder),
            "external" => Some(Self::External),
            _ => None,
        }
    }
}

/// Why a filename was rejected.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FilenameError {
    /// Empty or whitespace-only name.
    Empty,
    /// `.` or `..`.
    DotName,
    /// A path separator or NUL/control character.
    InvalidCharacter,
    /// A hidden name starting with `.`.
    HiddenName,
    /// A trailing dot.
    TrailingDot,
    /// An extension other than `.txt` or `.md`.
    UnsupportedExtension(String),
    /// The supplied default extension itself is unsupported.
    InvalidDefaultExtension(String),
}

impl fmt::Display for FilenameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => write!(f, "Enter a filename."),
            Self::DotName => write!(f, "A note cannot be named . or .."),
            Self::InvalidCharacter => {
                write!(f, "Filenames cannot contain slashes or control characters.")
            }
            Self::HiddenName => write!(f, "Filenames cannot start with a dot."),
            Self::TrailingDot => write!(f, "A filename cannot end with a dot."),
            Self::UnsupportedExtension(ext) => {
                write!(f, "Unsupported extension .{ext}; use .txt or .md instead.")
            }
            Self::InvalidDefaultExtension(ext) => {
                write!(f, "Unsupported default extension .{ext}; use .txt or .md.")
            }
        }
    }
}

impl std::error::Error for FilenameError {}

/// Validates a typed filename and returns the normalized name.
///
/// A name without an extension gets `default_ext` appended. Extensions are
/// normalized to lowercase. Path separators are rejected so a typed rename or
/// new-note name can never escape its folder.
pub fn validate_note_name(input: &str, default_ext: &str) -> Result<String, FilenameError> {
    let default_ext = default_ext.to_ascii_lowercase();
    if !NOTE_EXTENSIONS.contains(&default_ext.as_str()) {
        return Err(FilenameError::InvalidDefaultExtension(default_ext));
    }
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(FilenameError::Empty);
    }
    if trimmed == "." || trimmed == ".." {
        return Err(FilenameError::DotName);
    }
    if trimmed
        .chars()
        .any(|ch| ch == '/' || ch == '\\' || ch == '\0' || ch.is_control())
    {
        return Err(FilenameError::InvalidCharacter);
    }
    if trimmed.starts_with('.') {
        return Err(FilenameError::HiddenName);
    }
    if trimmed.ends_with('.') {
        return Err(FilenameError::TrailingDot);
    }
    if let Some((stem, ext)) = trimmed.rsplit_once('.') {
        if stem.is_empty() {
            return Err(FilenameError::HiddenName);
        }
        let ext_lower = ext.to_ascii_lowercase();
        if !NOTE_EXTENSIONS.contains(&ext_lower.as_str()) {
            return Err(FilenameError::UnsupportedExtension(ext.to_string()));
        }
        Ok(format!("{stem}.{ext_lower}"))
    } else {
        Ok(format!("{trimmed}.{default_ext}"))
    }
}

/// Normalizes a picker result into a supported note filename.
///
/// The parent directory is preserved; only the file name is validated. A name
/// with no extension gets `default_ext` appended.
pub fn ensure_note_extension(path: &Path, default_ext: &str) -> Result<PathBuf, FilenameError> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or(FilenameError::InvalidCharacter)?;
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let validated = validate_note_name(name, default_ext)?;
    Ok(parent.join(validated))
}

/// One note shown in the folder list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NoteEntry {
    /// Full path on disk.
    pub path: PathBuf,
    /// Complete filename including extension.
    pub file_name: String,
    /// Readable title: the filename without its extension.
    pub title: String,
    /// Lowercase extension (`txt` or `md`).
    pub extension: String,
}

/// Scans `dir` (top level only) for regular `.txt` and `.md` files.
///
/// Hidden files and directories are skipped. Unreadable folders yield an
/// empty list.
#[must_use]
pub fn scan_notes(dir: &Path) -> Vec<NoteEntry> {
    let Ok(read_dir) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut notes = Vec::new();
    for entry in read_dir.flatten() {
        let name = entry.file_name();
        let Some(file_name) = name.to_str() else {
            continue;
        };
        if file_name.starts_with('.') {
            continue;
        }
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_file() {
            continue;
        }
        let Some(ext) = extension_of(&path) else {
            continue;
        };
        if !NOTE_EXTENSIONS.contains(&ext.as_str()) {
            continue;
        }
        let title = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or(file_name)
            .to_string();
        notes.push(NoteEntry {
            path,
            file_name: file_name.to_string(),
            title,
            extension: ext,
        });
    }
    notes.sort_by(|a, b| {
        natural_cmp(&a.title, &b.title).then_with(|| natural_cmp(&a.file_name, &b.file_name))
    });
    notes
}

fn natural_cmp(a: &str, b: &str) -> Ordering {
    a.to_lowercase()
        .cmp(&b.to_lowercase())
        .then_with(|| a.cmp(b))
}

/// Case-insensitive title/filename filter for the sidebar.
#[must_use]
pub fn filter_notes(notes: &[NoteEntry], query: &str) -> Vec<NoteEntry> {
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        return notes.to_vec();
    }
    notes
        .iter()
        .filter(|note| {
            note.title.to_lowercase().contains(&needle)
                || note.file_name.to_lowercase().contains(&needle)
        })
        .cloned()
        .collect()
}

/// The line-ending convention of a text file.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LineEnding {
    /// Unix `\n`.
    #[default]
    Lf,
    /// Windows `\r\n`.
    CrLf,
    /// Classic Mac `\r`.
    Cr,
}

impl LineEnding {
    /// Detects the file's convention. Mixed files fall back to the first
    /// encountered convention (with CRLF checked before lone CR).
    #[must_use]
    pub fn detect(text: &str) -> Self {
        let mut crlf = 0usize;
        let mut lf = 0usize;
        let mut cr = 0usize;
        let mut chars = text.chars().peekable();
        while let Some(ch) = chars.next() {
            match ch {
                '\r' => {
                    if chars.peek() == Some(&'\n') {
                        chars.next();
                        crlf += 1;
                    } else {
                        cr += 1;
                    }
                }
                '\n' => lf += 1,
                _ => {}
            }
        }
        if crlf > 0 && crlf >= lf && crlf >= cr {
            Self::CrLf
        } else if cr > 0 && cr > lf {
            Self::Cr
        } else if lf > 0 {
            Self::Lf
        } else if crlf > 0 {
            Self::CrLf
        } else if cr > 0 {
            Self::Cr
        } else {
            Self::Lf
        }
    }

    /// Stable spelling used by the draft file.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Lf => "lf",
            Self::CrLf => "crlf",
            Self::Cr => "cr",
        }
    }

    /// Parses the stable spelling.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "lf" => Some(Self::Lf),
            "crlf" => Some(Self::CrLf),
            "cr" => Some(Self::Cr),
            _ => None,
        }
    }

    /// Converts `text` to the `\n`-only representation used by `GtkTextBuffer`.
    #[must_use]
    pub fn normalize(self, text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let mut chars = text.chars().peekable();
        while let Some(ch) = chars.next() {
            match ch {
                '\r' => {
                    if chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    out.push('\n');
                }
                '\n' => out.push('\n'),
                other => out.push(other),
            }
        }
        out
    }

    /// Converts editor text back to the file's line-ending convention.
    #[must_use]
    pub fn restore(self, text: &str) -> String {
        match self {
            Self::Lf => text.to_string(),
            Self::CrLf => text.replace('\n', "\r\n"),
            Self::Cr => text.replace('\n', "\r"),
        }
    }
}

/// Why a byte stream cannot be opened as plain text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DecodeError {
    /// The bytes are not valid UTF-8.
    InvalidUtf8,
    /// The file contains NUL bytes and looks binary.
    ContainsNul,
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidUtf8 => write!(f, "The file is not valid UTF-8 text."),
            Self::ContainsNul => write!(f, "The file contains binary data (NUL bytes)."),
        }
    }
}

impl std::error::Error for DecodeError {}

/// Decoded text plus the metadata needed to save it back faithfully.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedText {
    /// LF-normalized editor text, with any BOM removed.
    pub text: String,
    /// Original line-ending convention.
    pub line_ending: LineEnding,
    /// Whether the file began with a UTF-8 BOM.
    pub bom: bool,
}

/// Decodes UTF-8 text while preserving line endings, trailing whitespace and
/// an optional BOM.
pub fn decode_text(bytes: &[u8]) -> Result<DecodedText, DecodeError> {
    let bom = bytes.starts_with(&[0xEF, 0xBB, 0xBF]);
    let raw = if bom { &bytes[3..] } else { bytes };
    if raw.contains(&0) {
        return Err(DecodeError::ContainsNul);
    }
    let text = std::str::from_utf8(raw).map_err(|_| DecodeError::InvalidUtf8)?;
    let line_ending = LineEnding::detect(text);
    Ok(DecodedText {
        text: line_ending.normalize(text),
        line_ending,
        bom,
    })
}

/// Encodes editor text back to bytes, restoring the file's line endings and
/// optional BOM. Trailing whitespace and trailing newlines are untouched.
#[must_use]
pub fn encode_text(text: &str, line_ending: LineEnding, bom: bool) -> Vec<u8> {
    let restored = line_ending.restore(text);
    let mut bytes = Vec::with_capacity(restored.len() + 3);
    if bom {
        bytes.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
    }
    bytes.extend_from_slice(restored.as_bytes());
    bytes
}

/// A snapshot of a file's identity, used for concurrent-edit detection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileVersion {
    /// GIO/backend ETag when the backend supports one.
    pub etag: Option<String>,
    /// File length in bytes.
    pub len: u64,
    /// Last modification time when available.
    pub modified: Option<SystemTime>,
}

impl FileVersion {
    /// Whether two snapshots describe the same file version.
    #[must_use]
    pub fn same_version(&self, other: &Self) -> bool {
        match (&self.etag, &other.etag) {
            (Some(a), Some(b)) => a == b,
            _ => self.len == other.len && self.modified == other.modified,
        }
    }
}

/// A detected external change that blocks an ordinary save.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConflictKind {
    /// The file's contents changed on disk.
    ModifiedExternally,
    /// The file was deleted.
    DeletedExternally,
    /// The file was moved or renamed on disk.
    RenamedExternally,
}

/// A blocking conflict banner.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Conflict {
    /// What happened on disk.
    pub kind: ConflictKind,
    /// Human-readable explanation/action hint.
    pub detail: String,
}

/// Errors returned by a save, create, rename or backend operation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SaveError {
    /// The disk version differs from the expected version.
    Conflict(String),
    /// The expected file does not exist.
    NotFound,
    /// A create/rename target already exists.
    AlreadyExists,
    /// The filename or path is not a supported note name.
    InvalidName(String),
    /// Any other I/O failure.
    Io(String),
}

impl fmt::Display for SaveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Conflict(detail) => write!(f, "{detail}"),
            Self::NotFound => write!(f, "The file no longer exists on disk."),
            Self::AlreadyExists => write!(f, "A file with that name already exists."),
            Self::InvalidName(detail) => write!(f, "{detail}"),
            Self::Io(detail) => write!(f, "{detail}"),
        }
    }
}

impl std::error::Error for SaveError {}

/// File operations required by the pure lifecycle model.
pub trait FileBackend {
    /// Current version of `path`, or `None` when it does not exist.
    fn version(&self, path: &Path) -> Result<Option<FileVersion>, String>;
    /// Reads bytes and their version, or `None` when the file is missing.
    fn read(&self, path: &Path) -> Result<Option<(Vec<u8>, Option<FileVersion>)>, String>;
    /// Atomically replaces/creates `path`.
    ///
    /// `expected` is the version the caller last observed. Backends should
    /// enforce it with an ETag when supported. `create_new` asks the backend
    /// not to overwrite an existing file.
    fn write(
        &self,
        path: &Path,
        bytes: &[u8],
        expected: Option<&FileVersion>,
        create_new: bool,
    ) -> Result<Option<FileVersion>, SaveError>;
    /// Renames `from` to `to` without overwriting `to`.
    fn rename(&self, from: &Path, to: &Path) -> Result<(), SaveError>;
}

/// One open note document, independent of GTK widgets.
#[derive(Clone, Debug)]
pub struct Document {
    /// Current path, or `None` for an untitled note.
    pub path: Option<PathBuf>,
    /// Whether this document autosaves (notes folder) or uses explicit Save.
    pub origin: Origin,
    /// Extension used when an untitled document is first saved.
    pub default_extension: String,
    /// LF-normalized editor text.
    pub text: String,
    /// Last saved LF-normalized text (the dirty baseline).
    pub saved_text: String,
    /// Encoding convention used on the next save.
    pub line_ending: LineEnding,
    /// Whether a UTF-8 BOM is written on the next save.
    pub bom: bool,
    /// Version observed at the last load/save.
    pub version: Option<FileVersion>,
    /// External change that blocks ordinary saves.
    pub conflict: Option<Conflict>,
    /// Whether this document came from draft recovery.
    pub recovered: bool,
    /// Last write error to surface in the status strip.
    pub last_error: Option<String>,
}

impl Document {
    /// Builds an empty untitled note in `default_extension`.
    #[must_use]
    pub fn new_untitled(default_extension: &str) -> Self {
        let ext = default_extension.to_ascii_lowercase();
        let default_extension = if NOTE_EXTENSIONS.contains(&ext.as_str()) {
            ext
        } else {
            DEFAULT_EXTENSION.to_string()
        };
        Self {
            path: None,
            origin: Origin::External,
            default_extension,
            text: String::new(),
            saved_text: String::new(),
            line_ending: LineEnding::Lf,
            bom: false,
            version: None,
            conflict: None,
            recovered: false,
            last_error: None,
        }
    }

    /// Loads a document from raw file bytes.
    pub fn from_bytes(
        path: PathBuf,
        bytes: &[u8],
        origin: Origin,
        version: Option<FileVersion>,
    ) -> Result<Self, DecodeError> {
        let decoded = decode_text(bytes)?;
        let default_extension =
            extension_of(&path).unwrap_or_else(|| DEFAULT_EXTENSION.to_string());
        Ok(Self {
            path: Some(path),
            origin,
            default_extension,
            saved_text: decoded.text.clone(),
            text: decoded.text,
            line_ending: decoded.line_ending,
            bom: decoded.bom,
            version,
            conflict: None,
            recovered: false,
            last_error: None,
        })
    }

    /// Restores a recovered draft. When `disk` is available and the draft has
    /// an original path, the disk text becomes the dirty baseline so edits are
    /// correctly marked dirty against the real file.
    pub fn restore_draft(
        draft: Draft,
        disk: Option<(Vec<u8>, Option<FileVersion>)>,
    ) -> Result<Self, DecodeError> {
        let draft_text = draft.line_ending.normalize(&draft.text);
        if let Some(path) = draft.path {
            if let Some((bytes, version)) = disk {
                let mut doc = Self::from_bytes(path, &bytes, draft.origin, version)?;
                doc.default_extension = draft.default_extension;
                doc.line_ending = draft.line_ending;
                doc.bom = draft.bom;
                doc.text = draft_text;
                doc.recovered = true;
                Ok(doc)
            } else {
                Ok(Self {
                    path: Some(path),
                    origin: draft.origin,
                    default_extension: draft.default_extension,
                    text: draft_text,
                    saved_text: String::new(),
                    line_ending: draft.line_ending,
                    bom: draft.bom,
                    version: None,
                    conflict: Some(Conflict {
                        kind: ConflictKind::DeletedExternally,
                        detail:
                            "The original file is no longer on disk. Use Save As to keep a copy."
                                .to_string(),
                    }),
                    recovered: true,
                    last_error: None,
                })
            }
        } else {
            let mut doc = Self::new_untitled(&draft.default_extension);
            doc.origin = draft.origin;
            doc.line_ending = draft.line_ending;
            doc.bom = draft.bom;
            doc.text = draft_text;
            doc.recovered = true;
            Ok(doc)
        }
    }

    /// Whether the buffer differs from the last saved state (or an unsaved
    /// untitled note has content).
    #[must_use]
    pub fn is_dirty(&self) -> bool {
        self.text != self.saved_text
    }

    /// Whether this document should autosave after edits.
    #[must_use]
    pub fn can_autosave(&self) -> bool {
        self.origin == Origin::NotesFolder && self.path.is_some() && self.conflict.is_none()
    }

    /// Replaces the editor text with LF-normalized input.
    pub fn set_text(&mut self, text: String) {
        self.text = self.line_ending.normalize(&text);
        self.last_error = None;
    }

    /// Records a successful save/create.
    pub fn apply_saved(&mut self, path: PathBuf, version: Option<FileVersion>, origin: Origin) {
        self.default_extension =
            extension_of(&path).unwrap_or_else(|| self.default_extension.clone());
        self.path = Some(path);
        self.origin = origin;
        self.saved_text = self.text.clone();
        self.version = version;
        self.conflict = None;
        self.recovered = false;
        self.last_error = None;
    }

    /// Records an external conflict without touching the user's buffer.
    pub fn mark_conflict(&mut self, kind: ConflictKind, detail: impl Into<String>) {
        self.conflict = Some(Conflict {
            kind,
            detail: detail.into(),
        });
    }

    /// Reloads the buffer from disk bytes, clearing conflicts and recovery.
    pub fn reload(
        &mut self,
        bytes: &[u8],
        version: Option<FileVersion>,
    ) -> Result<(), DecodeError> {
        let decoded = decode_text(bytes)?;
        self.saved_text = decoded.text.clone();
        self.text = decoded.text;
        self.line_ending = decoded.line_ending;
        self.bom = decoded.bom;
        self.version = version;
        self.conflict = None;
        self.recovered = false;
        self.last_error = None;
        Ok(())
    }

    /// Readable filename shown in the editor header.
    #[must_use]
    pub fn display_name(&self) -> String {
        self.path
            .as_ref()
            .and_then(|path| path.file_name())
            .and_then(|name| name.to_str())
            .map(str::to_string)
            .unwrap_or_else(|| format!("Untitled.{}", self.default_extension))
    }

    /// Status-strip label.
    #[must_use]
    pub fn status_text(&self, pending: bool) -> String {
        if let Some(conflict) = &self.conflict {
            return match conflict.kind {
                ConflictKind::ModifiedExternally => "Conflict: file changed on disk".to_string(),
                ConflictKind::DeletedExternally => "Conflict: file deleted or moved".to_string(),
                ConflictKind::RenamedExternally => "Conflict: file renamed on disk".to_string(),
            };
        }
        if pending {
            return "Saving…".to_string();
        }
        if let Some(error) = &self.last_error {
            return format!("Save failed: {error}");
        }
        if self.path.is_none() && !self.is_dirty() {
            return if self.recovered {
                "Recovered draft".to_string()
            } else {
                "New note".to_string()
            };
        }
        if self.is_dirty() {
            if self.can_autosave() {
                "Unsaved changes · autosave on".to_string()
            } else {
                "Unsaved changes".to_string()
            }
        } else if self.recovered {
            "Recovered draft".to_string()
        } else {
            "Saved".to_string()
        }
    }
}

/// Saves `doc` to `target`.
///
/// For the current path the backend must confirm that the file still exists
/// and matches the version observed at the last load/save, so a stale autosave
/// can never overwrite a newer version or resurrect a renamed/deleted file.
/// For a different path, an existing file is only overwritten when
/// `allow_overwrite` is true.
pub fn save_document<B: FileBackend + ?Sized>(
    backend: &B,
    doc: &mut Document,
    target: &Path,
    allow_overwrite: bool,
    origin: Origin,
) -> Result<(), SaveError> {
    if !is_supported_note_path(target) {
        return Err(SaveError::InvalidName(format!(
            "{} is not a .txt or .md file.",
            target.display()
        )));
    }
    let bytes = encode_text(&doc.text, doc.line_ending, doc.bom);
    let same_path = doc.path.as_deref() == Some(target);
    if same_path {
        let current = backend.version(target).map_err(SaveError::Io)?;
        let Some(current) = current else {
            return Err(SaveError::NotFound);
        };
        if let Some(expected) = doc.version.as_ref() {
            if !expected.same_version(&current) {
                return Err(SaveError::Conflict(
                    "The file changed on disk since it was opened.".to_string(),
                ));
            }
        }
        let expected = doc.version.as_ref().unwrap_or(&current);
        let new_version = backend.write(target, &bytes, Some(expected), false)?;
        let new_version = match new_version {
            Some(version) => Some(version),
            None => backend.version(target).map_err(SaveError::Io)?,
        };
        doc.apply_saved(target.to_path_buf(), new_version, origin);
        Ok(())
    } else {
        let existing = backend.version(target).map_err(SaveError::Io)?;
        if existing.is_some() && !allow_overwrite {
            return Err(SaveError::AlreadyExists);
        }
        let create_new = existing.is_none();
        let new_version = backend.write(target, &bytes, existing.as_ref(), create_new)?;
        let new_version = match new_version {
            Some(version) => Some(version),
            None => backend.version(target).map_err(SaveError::Io)?,
        };
        doc.apply_saved(target.to_path_buf(), new_version, origin);
        Ok(())
    }
}

/// Renames the current document in place.
///
/// The typed name is validated, an existing target is rejected, and the
/// document path/version are updated after a successful backend rename.
pub fn rename_document<B: FileBackend + ?Sized>(
    backend: &B,
    doc: &mut Document,
    new_name: &str,
) -> Result<PathBuf, SaveError> {
    let Some(current_path) = doc.path.clone() else {
        return Err(SaveError::NotFound);
    };
    let parent = current_path
        .parent()
        .ok_or_else(|| SaveError::InvalidName("The note has no parent folder.".to_string()))?
        .to_path_buf();
    let default_ext = extension_of(&current_path).unwrap_or_else(|| doc.default_extension.clone());
    let validated = validate_note_name(new_name, &default_ext)
        .map_err(|error| SaveError::InvalidName(error.to_string()))?;
    let target = parent.join(&validated);
    if target == current_path {
        return Ok(target);
    }
    if backend.version(&target).map_err(SaveError::Io)?.is_some() {
        return Err(SaveError::AlreadyExists);
    }
    backend.rename(&current_path, &target)?;
    let version = backend.version(&target).map_err(SaveError::Io)?;
    doc.default_extension = extension_of(&target).unwrap_or(default_ext);
    doc.path = Some(target.clone());
    doc.version = version;
    doc.conflict = None;
    Ok(target)
}

/// A recovered unsaved edit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Draft {
    /// Original file path, or `None` for an untitled note.
    pub path: Option<PathBuf>,
    /// Notes-folder vs external/manual save behavior.
    pub origin: Origin,
    /// Default extension for an untitled draft.
    pub default_extension: String,
    /// Line ending to restore on save.
    pub line_ending: LineEnding,
    /// Whether to write a BOM on save.
    pub bom: bool,
    /// LF-normalized buffer text.
    pub text: String,
}

/// Atomic draft storage under the application's XDG state directory.
#[derive(Clone, Debug)]
pub struct DraftStore {
    path: PathBuf,
}

impl DraftStore {
    /// Stores the draft in `dir` as `draft.v1`.
    #[must_use]
    pub fn new(dir: &Path) -> Self {
        Self {
            path: dir.join("draft.v1"),
        }
    }

    /// The default `$XDG_STATE_HOME/delima-notes` store.
    #[must_use]
    pub fn default_store() -> Self {
        Self::new(&state_dir())
    }

    /// Path of the draft file.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Saves `doc`'s current buffer as the single recovery draft.
    pub fn save(&self, doc: &Document) -> Result<(), String> {
        let default_ext = if NOTE_EXTENSIONS.contains(&doc.default_extension.as_str()) {
            doc.default_extension.as_str()
        } else {
            DEFAULT_EXTENSION
        };
        let path_hex = doc
            .path
            .as_ref()
            .map(|path| hex_encode(path.to_string_lossy().as_bytes()))
            .unwrap_or_default();
        let mut header = String::new();
        header.push_str("DELIMA-NOTES-DRAFT 1\n");
        header.push_str(&format!("path_hex={path_hex}\n"));
        header.push_str(&format!("origin={}\n", doc.origin.as_str()));
        header.push_str(&format!("default_ext={default_ext}\n"));
        header.push_str(&format!("line_ending={}\n", doc.line_ending.as_str()));
        header.push_str(&format!("bom={}\n", u8::from(doc.bom)));
        header.push_str(&format!("text_len={}\n", doc.text.len()));
        header.push('\n');
        let mut bytes = header.into_bytes();
        bytes.extend_from_slice(doc.text.as_bytes());
        atomic_write(&self.path, &bytes)
    }

    /// Loads the recovery draft, if one exists.
    pub fn load(&self) -> Result<Option<Draft>, String> {
        let bytes = match fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(format!(
                    "Could not read draft recovery file {}: {error}",
                    self.path.display()
                ));
            }
        };
        let split = bytes
            .windows(2)
            .position(|window| window == b"\n\n")
            .ok_or_else(|| {
                "Draft recovery file is corrupt (missing header terminator).".to_string()
            })?;
        let header = std::str::from_utf8(&bytes[..split])
            .map_err(|_| "Draft recovery file header is not UTF-8.".to_string())?;
        let body = &bytes[split + 2..];
        let mut lines = header.lines();
        if lines.next() != Some("DELIMA-NOTES-DRAFT 1") {
            return Err("Unsupported draft recovery file version.".to_string());
        }
        let mut path: Option<PathBuf> = None;
        let mut origin = Origin::External;
        let mut default_extension = DEFAULT_EXTENSION.to_string();
        let mut line_ending = LineEnding::Lf;
        let mut bom = false;
        let mut text_len: Option<usize> = None;
        for line in lines {
            let Some((key, value)) = line.split_once('=') else {
                return Err("Draft recovery file has a malformed header line.".to_string());
            };
            match key {
                "path_hex" => {
                    if !value.is_empty() {
                        let decoded = hex_decode(value)
                            .ok_or_else(|| "Draft recovery path is corrupt.".to_string())?;
                        let path_str = String::from_utf8(decoded)
                            .map_err(|_| "Draft recovery path is not UTF-8.".to_string())?;
                        path = Some(PathBuf::from(path_str));
                    }
                }
                "origin" => {
                    origin = Origin::parse(value)
                        .ok_or_else(|| "Draft recovery origin is invalid.".to_string())?;
                }
                "default_ext" => {
                    let ext = value.to_ascii_lowercase();
                    if NOTE_EXTENSIONS.contains(&ext.as_str()) {
                        default_extension = ext;
                    }
                }
                "line_ending" => {
                    line_ending = LineEnding::parse(value)
                        .ok_or_else(|| "Draft recovery line ending is invalid.".to_string())?;
                }
                "bom" => {
                    bom = match value {
                        "0" => false,
                        "1" => true,
                        _ => return Err("Draft recovery BOM flag is invalid.".to_string()),
                    };
                }
                "text_len" => {
                    text_len = Some(
                        value
                            .parse::<usize>()
                            .map_err(|_| "Draft recovery length is invalid.".to_string())?,
                    );
                }
                _ => {}
            }
        }
        let expected_len = text_len
            .ok_or_else(|| "Draft recovery file is missing its text length.".to_string())?;
        if body.len() != expected_len {
            return Err("Draft recovery text length does not match the file.".to_string());
        }
        let text = String::from_utf8(body.to_vec())
            .map_err(|_| "Draft recovery text is not valid UTF-8.".to_string())?;
        Ok(Some(Draft {
            path,
            origin,
            default_extension,
            line_ending,
            bom,
            text,
        }))
    }

    /// Removes the recovery draft. Missing files are not an error.
    pub fn clear(&self) -> Result<(), String> {
        match fs::remove_file(&self.path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(format!(
                "Could not clear draft recovery file {}: {error}",
                self.path.display()
            )),
        }
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn hex_decode(input: &str) -> Option<Vec<u8>> {
    if input.len() % 2 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(input.len() / 2);
    for chunk in input.as_bytes().chunks(2) {
        let text = std::str::from_utf8(chunk).ok()?;
        out.push(u8::from_str_radix(text, 16).ok()?);
    }
    Some(out)
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("Could not create {}: {error}", parent.display()))?;
    }
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("file");
    let tmp = path.with_file_name(format!(".{file_name}.tmp-{}", std::process::id()));
    if let Err(error) = fs::write(&tmp, bytes) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("Could not write {}: {error}", tmp.display()));
    }
    if let Err(error) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("Could not replace {}: {error}", path.display()));
    }
    Ok(())
}

/// Persistent application settings.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Settings {
    /// Last explicitly chosen notes folder.
    pub notes_folder: Option<PathBuf>,
}

/// `$XDG_CONFIG_HOME/delima-notes` (or `~/.config/delima-notes`).
#[must_use]
pub fn config_dir() -> PathBuf {
    let base = env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| home_dir().join(".config"));
    base.join("delima-notes")
}

/// `$XDG_STATE_HOME/delima-notes` (or `~/.local/state/delima-notes`).
#[must_use]
pub fn state_dir() -> PathBuf {
    let base = env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| home_dir().join(".local/state"));
    base.join("delima-notes")
}

fn home_dir() -> PathBuf {
    env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("~"))
}

/// Settings file path under [`config_dir`].
#[must_use]
pub fn settings_path() -> PathBuf {
    config_dir().join("settings.conf")
}

/// Loads settings; a missing or malformed file yields defaults.
#[must_use]
pub fn load_settings(path: &Path) -> Settings {
    let Ok(text) = fs::read_to_string(path) else {
        return Settings::default();
    };
    let mut settings = Settings::default();
    for line in text.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if key == "notes_folder_hex" {
            if let Some(bytes) = hex_decode(value.trim()) {
                if let Ok(path) = String::from_utf8(bytes) {
                    settings.notes_folder = Some(PathBuf::from(path));
                }
            }
        }
    }
    settings
}

/// Saves settings atomically.
pub fn save_settings(path: &Path, settings: &Settings) -> Result<(), String> {
    let mut text = String::new();
    if let Some(folder) = &settings.notes_folder {
        let encoded = hex_encode(folder.to_string_lossy().as_bytes());
        text.push_str(&format!("notes_folder_hex={encoded}\n"));
    }
    atomic_write(path, text.as_bytes())
}

/// Chooses notes-folder vs external behavior from the current folder.
#[must_use]
pub fn origin_for_path(path: &Path, notes_folder: Option<&Path>) -> Origin {
    match notes_folder {
        Some(folder) if is_in_notes_folder(path, folder) => Origin::NotesFolder,
        _ => Origin::External,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

    struct MemoryDisk {
        files: RefCell<HashMap<PathBuf, (Vec<u8>, FileVersion)>>,
    }

    impl MemoryDisk {
        fn new() -> Self {
            Self {
                files: RefCell::new(HashMap::new()),
            }
        }

        fn put(&self, path: &Path, bytes: &[u8]) {
            static NEXT_ETAG: AtomicU64 = AtomicU64::new(1);
            let etag = NEXT_ETAG.fetch_add(1, AtomicOrdering::Relaxed).to_string();
            self.files.borrow_mut().insert(
                path.to_path_buf(),
                (
                    bytes.to_vec(),
                    FileVersion {
                        etag: Some(etag),
                        len: bytes.len() as u64,
                        modified: None,
                    },
                ),
            );
        }

        fn bytes(&self, path: &Path) -> Vec<u8> {
            self.files.borrow()[path].0.clone()
        }
    }

    impl FileBackend for MemoryDisk {
        fn version(&self, path: &Path) -> Result<Option<FileVersion>, String> {
            Ok(self
                .files
                .borrow()
                .get(path)
                .map(|(_, version)| version.clone()))
        }

        fn read(&self, path: &Path) -> Result<Option<(Vec<u8>, Option<FileVersion>)>, String> {
            Ok(self
                .files
                .borrow()
                .get(path)
                .map(|(bytes, version)| (bytes.clone(), Some(version.clone()))))
        }

        fn write(
            &self,
            path: &Path,
            bytes: &[u8],
            expected: Option<&FileVersion>,
            create_new: bool,
        ) -> Result<Option<FileVersion>, SaveError> {
            let mut files = self.files.borrow_mut();
            if create_new && files.contains_key(path) {
                return Err(SaveError::AlreadyExists);
            }
            if let Some(expected) = expected {
                let Some((_, current)) = files.get(path) else {
                    return Err(SaveError::NotFound);
                };
                if !expected.same_version(current) {
                    return Err(SaveError::Conflict("ETag mismatch".to_string()));
                }
            }
            static NEXT_ETAG: AtomicU64 = AtomicU64::new(100);
            let version = FileVersion {
                etag: Some(NEXT_ETAG.fetch_add(1, AtomicOrdering::Relaxed).to_string()),
                len: bytes.len() as u64,
                modified: None,
            };
            files.insert(path.to_path_buf(), (bytes.to_vec(), version.clone()));
            Ok(Some(version))
        }

        fn rename(&self, from: &Path, to: &Path) -> Result<(), SaveError> {
            let mut files = self.files.borrow_mut();
            let Some(value) = files.remove(from) else {
                return Err(SaveError::NotFound);
            };
            files.insert(to.to_path_buf(), value);
            Ok(())
        }
    }

    #[test]
    fn validates_names_and_extensions() {
        assert_eq!(validate_note_name("idea", "txt").unwrap(), "idea.txt");
        assert_eq!(validate_note_name("idea.md", "txt").unwrap(), "idea.md");
        assert_eq!(validate_note_name(" Idea.MD ", "txt").unwrap(), "Idea.md");
        assert_eq!(
            validate_note_name("bad.pdf", "txt"),
            Err(FilenameError::UnsupportedExtension("pdf".to_string()))
        );
        assert_eq!(validate_note_name("", "txt"), Err(FilenameError::Empty));
        assert_eq!(
            validate_note_name("../x", "txt"),
            Err(FilenameError::InvalidCharacter)
        );
        assert_eq!(
            validate_note_name("a/b.txt", "txt"),
            Err(FilenameError::InvalidCharacter)
        );
        assert_eq!(
            validate_note_name(".hidden", "txt"),
            Err(FilenameError::HiddenName)
        );
        assert_eq!(
            validate_note_name("trail.", "txt"),
            Err(FilenameError::TrailingDot)
        );
    }

    #[test]
    fn scans_top_level_txt_and_md_only() {
        let dir = temp_dir("scan");
        fs::create_dir_all(dir.join("nested.txt")).unwrap();
        fs::write(dir.join("b.md"), "b").unwrap();
        fs::write(dir.join("A.TXT"), "a").unwrap();
        fs::write(dir.join(".hidden.txt"), "h").unwrap();
        fs::write(dir.join("ignore.pdf"), "p").unwrap();
        let notes = scan_notes(&dir);
        let names: Vec<&str> = notes.iter().map(|note| note.file_name.as_str()).collect();
        assert_eq!(names, vec!["A.TXT", "b.md"]);
        assert_eq!(notes[0].title, "A");
        assert_eq!(notes[1].extension, "md");
        let filtered = filter_notes(&notes, "B");
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].file_name, "b.md");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn preserves_line_endings_trailing_spaces_and_newlines() {
        let original = b"# Title\r\n\r\nline with hard break  \r\n  indented\r\n\r\n";
        let decoded = decode_text(original).unwrap();
        assert_eq!(decoded.line_ending, LineEnding::CrLf);
        assert_eq!(
            decoded.text,
            "# Title\n\nline with hard break  \n  indented\n\n"
        );
        assert_eq!(
            encode_text(&decoded.text, decoded.line_ending, decoded.bom),
            original
        );

        let lf = b"one\ntwo";
        let decoded = decode_text(lf).unwrap();
        assert_eq!(decoded.line_ending, LineEnding::Lf);
        assert_eq!(
            encode_text(&decoded.text, decoded.line_ending, decoded.bom),
            lf
        );
    }

    #[test]
    fn decodes_bom_and_rejects_binary_or_invalid_utf8() {
        let bom = [0xEF, 0xBB, 0xBF, b'o', b'k'];
        let decoded = decode_text(&bom).unwrap();
        assert!(decoded.bom);
        assert_eq!(decoded.text, "ok");
        assert_eq!(
            encode_text(&decoded.text, decoded.line_ending, decoded.bom),
            bom
        );
        assert_eq!(decode_text(&[0, 1, 2]), Err(DecodeError::ContainsNul));
        assert_eq!(decode_text(&[0xFF, 0xFE]), Err(DecodeError::InvalidUtf8));
    }

    #[test]
    fn new_untitled_stays_unsaved_until_a_real_path_is_used() {
        let disk = MemoryDisk::new();
        let mut doc = Document::new_untitled("txt");
        assert!(!doc.is_dirty());
        doc.set_text("hello".to_string());
        assert!(doc.is_dirty());
        assert_eq!(doc.path, None);
        let target = Path::new("/notes/hello.txt");
        save_document(&disk, &mut doc, target, false, Origin::NotesFolder).unwrap();
        assert_eq!(doc.path.as_deref(), Some(target));
        assert!(!doc.is_dirty());
        assert_eq!(disk.bytes(target), b"hello");
    }

    #[test]
    fn save_as_round_trips_markdown_edits() {
        let disk = MemoryDisk::new();
        let target = Path::new("/notes/readme.md");
        let mut doc = Document::from_bytes(
            target.to_path_buf(),
            b"# Head\r\n\r\ntext  \r\n",
            Origin::NotesFolder,
            None,
        )
        .unwrap();
        doc.version = disk.version(target).unwrap();
        disk.put(target, b"# Head\r\n\r\ntext  \r\n");
        doc.version = disk.version(target).unwrap();
        doc.set_text("# Head\n\nedited  \n".to_string());
        save_document(&disk, &mut doc, target, false, Origin::NotesFolder).unwrap();
        assert_eq!(disk.bytes(target), b"# Head\r\n\r\nedited  \r\n");
        assert!(!doc.is_dirty());
    }

    #[test]
    fn autosave_refuses_to_overwrite_newer_disk_version() {
        let disk = MemoryDisk::new();
        let target = Path::new("/notes/a.txt");
        disk.put(target, b"old");
        let mut doc =
            Document::from_bytes(target.to_path_buf(), b"old", Origin::NotesFolder, None).unwrap();
        doc.version = disk.version(target).unwrap();
        doc.set_text("local edit".to_string());
        // Another writer replaces the file before the pending autosave runs.
        disk.put(target, b"newer external text");
        let result = save_document(&disk, &mut doc, target, false, Origin::NotesFolder);
        assert_eq!(
            result,
            Err(SaveError::Conflict(
                "The file changed on disk since it was opened.".to_string()
            ))
        );
        assert_eq!(disk.bytes(target), b"newer external text");
        assert!(doc.is_dirty());
    }

    #[test]
    fn autosave_never_resurrects_deleted_or_renamed_file() {
        let disk = MemoryDisk::new();
        let target = Path::new("/notes/gone.txt");
        disk.put(target, b"old");
        let mut doc =
            Document::from_bytes(target.to_path_buf(), b"old", Origin::NotesFolder, None).unwrap();
        doc.version = disk.version(target).unwrap();
        doc.set_text("local".to_string());
        disk.files.borrow_mut().remove(target);
        assert_eq!(
            save_document(&disk, &mut doc, target, false, Origin::NotesFolder),
            Err(SaveError::NotFound)
        );
        assert!(!disk.files.borrow().contains_key(target));
    }

    #[test]
    fn rename_rejects_collisions_and_never_overwrites() {
        let disk = MemoryDisk::new();
        let a = Path::new("/notes/a.txt");
        let b = Path::new("/notes/b.txt");
        disk.put(a, b"a");
        disk.put(b, b"b");
        let mut doc =
            Document::from_bytes(a.to_path_buf(), b"a", Origin::NotesFolder, None).unwrap();
        doc.version = disk.version(a).unwrap();
        assert_eq!(
            rename_document(&disk, &mut doc, "b.txt"),
            Err(SaveError::AlreadyExists)
        );
        assert_eq!(disk.bytes(a), b"a");
        assert_eq!(disk.bytes(b), b"b");
        assert!(rename_document(&disk, &mut doc, "renamed").is_ok());
        assert_eq!(doc.path.as_deref(), Some(Path::new("/notes/renamed.txt")));
        assert!(!disk.files.borrow().contains_key(a));
        assert_eq!(disk.bytes(Path::new("/notes/renamed.txt")), b"a");
    }

    #[test]
    fn draft_round_trip_restores_path_and_clears() {
        let dir = temp_dir("draft");
        let store = DraftStore::new(&dir);
        let mut doc = Document::new_untitled("md");
        doc.origin = Origin::NotesFolder;
        doc.line_ending = LineEnding::CrLf;
        doc.bom = true;
        doc.set_text("unsaved  \nbody".to_string());
        let mut doc = {
            let mut d = doc;
            d.path = Some(PathBuf::from("/notes/draft note.md"));
            d
        };
        store.save(&doc).unwrap();
        let draft = store.load().unwrap().expect("draft");
        assert_eq!(
            draft.path.as_deref(),
            Some(Path::new("/notes/draft note.md"))
        );
        assert_eq!(draft.origin, Origin::NotesFolder);
        assert_eq!(draft.default_extension, "md");
        assert_eq!(draft.line_ending, LineEnding::CrLf);
        assert!(draft.bom);
        assert_eq!(draft.text, "unsaved  \nbody");

        let restored = Document::restore_draft(draft, Some((b"disk".to_vec(), None))).unwrap();
        assert!(restored.is_dirty());
        assert_eq!(restored.saved_text, "disk");
        assert_eq!(restored.text, "unsaved  \nbody");

        store.clear().unwrap();
        assert_eq!(store.load().unwrap(), None);
        store.clear().unwrap();
        let _ = fs::remove_dir_all(dir);
        let _ = &mut doc;
    }

    #[test]
    fn draft_missing_original_marks_deleted_conflict() {
        let draft = Draft {
            path: Some(PathBuf::from("/notes/missing.txt")),
            origin: Origin::NotesFolder,
            default_extension: "txt".to_string(),
            line_ending: LineEnding::Lf,
            bom: false,
            text: "kept".to_string(),
        };
        let doc = Document::restore_draft(draft, None).unwrap();
        assert_eq!(doc.text, "kept");
        assert!(doc.is_dirty());
        assert_eq!(
            doc.conflict.as_ref().map(|c| c.kind),
            Some(ConflictKind::DeletedExternally)
        );
    }

    #[test]
    fn settings_round_trip() {
        let dir = temp_dir("settings");
        let path = dir.join("settings.conf");
        let settings = Settings {
            notes_folder: Some(PathBuf::from("/tmp/my notes — ü")),
        };
        save_settings(&path, &settings).unwrap();
        assert_eq!(load_settings(&path), settings);
        let _ = fs::remove_dir_all(dir);
    }

    fn temp_dir(label: &str) -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let dir = env::temp_dir().join(format!(
            "delima-notes-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, AtomicOrdering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }
}
