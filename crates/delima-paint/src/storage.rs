//! Atomic project save and bounded load.
//!
//! Saving serializes completely in memory, writes a uniquely named temporary
//! file in the destination directory, syncs it, and atomically renames it
//! over the target. Any failure removes the temporary file and leaves an
//! existing target untouched.
//!
//! Loading enforces the file-size limit from metadata and a bounded read
//! before parsing; a failed load never replaces the current document.

use std::ffi::OsString;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::document::Document;
use crate::format::{self, FormatError, ParseLimits, MAX_PROJECT_BYTES};

pub use crate::format::PROJECT_EXTENSION;

static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

#[derive(Debug)]
pub enum StorageError {
    Io(std::io::Error),
    Format(FormatError),
    TooLarge { limit: usize },
    InvalidPath,
    InvalidDraftKey,
    InvalidDraft(&'static str),
    DraftChecksumMismatch,
    DraftUnsupportedVersion { major: u16, minor: u16 },
}

impl fmt::Display for StorageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "I/O error: {error}"),
            Self::Format(error) => write!(f, "{error}"),
            Self::TooLarge { limit } => write!(f, "input exceeds {limit} byte limit"),
            Self::InvalidPath => write!(f, "invalid path"),
            Self::InvalidDraftKey => write!(f, "invalid draft key"),
            Self::InvalidDraft(reason) => write!(f, "invalid draft: {reason}"),
            Self::DraftChecksumMismatch => write!(f, "draft checksum mismatch"),
            Self::DraftUnsupportedVersion { major, minor } => {
                write!(f, "unsupported draft version {major}.{minor}")
            }
        }
    }
}

impl std::error::Error for StorageError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Format(error) => Some(error),
            _ => None,
        }
    }
}

impl From<std::io::Error> for StorageError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<FormatError> for StorageError {
    fn from(error: FormatError) -> Self {
        Self::Format(error)
    }
}

/// Save a document atomically to `path` (the caller chooses the
/// `.delimapaint` extension; the writer does not require it).
pub fn save_project(path: &Path, document: &Document) -> Result<(), StorageError> {
    let bytes = format::encode(document);
    if bytes.len() > MAX_PROJECT_BYTES {
        return Err(StorageError::TooLarge {
            limit: MAX_PROJECT_BYTES,
        });
    }
    write_atomic(path, &bytes)
}

/// Load and validate a project with default parse limits.
pub fn load_project(path: &Path) -> Result<Document, StorageError> {
    let bytes = read_bounded_file(path, MAX_PROJECT_BYTES)?;
    Ok(format::decode(&bytes)?)
}

/// Load with explicit parse limits (used by tests and constrained hosts).
pub fn load_project_with_limits(
    path: &Path,
    limits: &ParseLimits,
) -> Result<Document, StorageError> {
    let bytes = read_bounded_file(path, limits.max_bytes.min(MAX_PROJECT_BYTES))?;
    Ok(format::decode_with_limits(&bytes, limits)?)
}

impl Document {
    /// Replace `self` with the document loaded from `path` only if loading
    /// and validation succeed; otherwise `self` (including undo history) is
    /// left completely unchanged.
    pub fn replace_from_file(&mut self, path: &Path) -> Result<(), StorageError> {
        let replacement = load_project(path)?;
        *self = replacement;
        Ok(())
    }
}

pub(crate) fn read_bounded_file(path: &Path, max_bytes: usize) -> Result<Vec<u8>, StorageError> {
    let file = File::open(path)?;
    let metadata = file.metadata()?;
    if metadata.len() > max_bytes as u64 {
        return Err(StorageError::TooLarge { limit: max_bytes });
    }
    let mut bytes = Vec::with_capacity(metadata.len().min(max_bytes as u64) as usize);
    file.take(max_bytes as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > max_bytes {
        return Err(StorageError::TooLarge { limit: max_bytes });
    }
    Ok(bytes)
}

/// Write bytes atomically: temp file in same directory, sync, rename.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), StorageError> {
    let file_name = path.file_name().ok_or(StorageError::InvalidPath)?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut temp_path: PathBuf;
    let mut file;
    let mut attempts = 0u32;
    loop {
        let seq = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let mut temp_name = OsString::from(".");
        temp_name.push(file_name);
        temp_name.push(format!(".tmp-{}-{}", std::process::id(), seq));
        temp_path = parent.join(temp_name);
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)
        {
            Ok(opened) => {
                file = opened;
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists && attempts < 16 => {
                attempts += 1;
            }
            Err(error) => return Err(error.into()),
        }
    }
    let write_result = (|| -> std::io::Result<()> {
        file.write_all(bytes)?;
        file.sync_all()
    })();
    drop(file);
    if let Err(error) = write_result {
        let _ = fs::remove_file(&temp_path);
        return Err(error.into());
    }
    if let Err(error) = fs::rename(&temp_path, path) {
        let _ = fs::remove_file(&temp_path);
        return Err(error.into());
    }
    if let Ok(dir) = File::open(parent) {
        let _ = dir.sync_all();
    }
    Ok(())
}
