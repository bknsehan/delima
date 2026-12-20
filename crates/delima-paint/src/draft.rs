//! Recoverable drafts stored in a dedicated directory, separate from source
//! project/image files.
//!
//! Draft keys are validated ASCII tokens (`[A-Za-z0-9_-]{1,64}`) mapped to
//! `<key>.dlmdraft` inside the draft store root. A draft envelope stores a
//! timestamp, the optional origin path, and a complete native project
//! payload, all covered by CRC-32. Writing a draft is atomic and never
//! touches the source project file; the app only replaces the project on an
//! explicit atomic save.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::document::Document;
use crate::format::{self, ParseLimits, MAX_PROJECT_BYTES};
use crate::storage::{StorageError, read_bounded_file, write_atomic};

/// Magic prefix for draft envelope files.
pub const DRAFT_MAGIC: &[u8; 8] = b"DLMDRAFT";
pub const DRAFT_VERSION_MAJOR: u16 = 1;
pub const DRAFT_VERSION_MINOR: u16 = 0;
pub const DRAFT_EXTENSION: &str = "dlmdraft";
/// Maximum bytes for an encoded origin path.
pub const MAX_DRAFT_SOURCE_BYTES: usize = 4096;
/// Maximum total draft envelope bytes (project limit + fixed overhead).
pub const MAX_DRAFT_BYTES: usize = MAX_PROJECT_BYTES + 64 * 1024;

/// Metadata for one draft.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DraftInfo {
    pub key: String,
    pub source_path: Option<PathBuf>,
    pub saved_at_ms: u64,
}

/// A fully decoded recovered draft.
pub struct DraftRecord {
    pub info: DraftInfo,
    pub document: Document,
}

/// Directory-backed draft store.
#[derive(Clone, Debug)]
pub struct DraftStore {
    root: PathBuf,
}

impl DraftStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Draft path for a validated key.
    pub fn path_for(&self, key: &str) -> Result<PathBuf, StorageError> {
        validate_key(key)?;
        Ok(self.root.join(format!("{key}.{DRAFT_EXTENSION}")))
    }

    /// Atomically write a draft of `document` to this store.
    pub fn write(
        &self,
        key: &str,
        source_path: Option<&Path>,
        document: &Document,
    ) -> Result<DraftInfo, StorageError> {
        validate_key(key)?;
        let source_bytes = match source_path {
            Some(path) => {
                let text = path.to_str().ok_or(StorageError::InvalidDraft(
                    "source path is not valid UTF-8",
                ))?;
                if text.is_empty() {
                    return Err(StorageError::InvalidDraft("source path is empty"));
                }
                if text.len() > MAX_DRAFT_SOURCE_BYTES {
                    return Err(StorageError::InvalidDraft("source path is too long"));
                }
                text.as_bytes()
            }
            None => &[],
        };
        let project = format::encode(document);
        let overhead = 8 + 2 + 2 + 2 + 2 + 8 + 4 + 4 + 4;
        let total = overhead + source_bytes.len() + project.len();
        if total > MAX_DRAFT_BYTES {
            return Err(StorageError::TooLarge {
                limit: MAX_DRAFT_BYTES,
            });
        }
        let saved_at_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_millis() as u64)
            .unwrap_or(0);
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(DRAFT_MAGIC);
        out.extend_from_slice(&DRAFT_VERSION_MAJOR.to_le_bytes());
        out.extend_from_slice(&DRAFT_VERSION_MINOR.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // flags
        out.extend_from_slice(&0u16.to_le_bytes()); // reserved
        out.extend_from_slice(&saved_at_ms.to_le_bytes());
        out.extend_from_slice(&(source_bytes.len() as u32).to_le_bytes());
        out.extend_from_slice(source_bytes);
        out.extend_from_slice(&(project.len() as u32).to_le_bytes());
        out.extend_from_slice(&project);
        let checksum = format::crc32(&out);
        out.extend_from_slice(&checksum.to_le_bytes());
        fs::create_dir_all(&self.root)?;
        let path = self.path_for(key)?;
        write_atomic(&path, &out)?;
        Ok(DraftInfo {
            key: key.to_owned(),
            source_path: source_path.map(Path::to_path_buf),
            saved_at_ms,
        })
    }

    /// Read and decode a draft with default limits.
    pub fn read(&self, key: &str) -> Result<DraftRecord, StorageError> {
        self.read_with_limits(key, &ParseLimits::default())
    }

    /// Read and decode a draft with explicit project parse limits.
    pub fn read_with_limits(
        &self,
        key: &str,
        limits: &ParseLimits,
    ) -> Result<DraftRecord, StorageError> {
        let path = self.path_for(key)?;
        let bytes = read_bounded_file(&path, MAX_DRAFT_BYTES)?;
        let parsed = parse_envelope(&bytes)?;
        let document = format::decode_with_limits(parsed.project, limits)?;
        Ok(DraftRecord {
            info: DraftInfo {
                key: key.to_owned(),
                source_path: parsed.source_path,
                saved_at_ms: parsed.saved_at_ms,
            },
            document,
        })
    }

    /// List valid draft envelopes (sorted by key). Corrupt or unreadable
    /// entries are skipped; a missing draft directory lists as empty.
    pub fn list(&self) -> Result<Vec<DraftInfo>, StorageError> {
        let entries = match fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        };
        let suffix = format!(".{DRAFT_EXTENSION}");
        let mut infos = Vec::new();
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(_) => continue,
            };
            let file_name = entry.file_name();
            let Some(name) = file_name.to_str() else {
                continue;
            };
            let Some(key) = name.strip_suffix(&suffix) else {
                continue;
            };
            if validate_key(key).is_err() {
                continue;
            }
            let Ok(bytes) = read_bounded_file(&entry.path(), MAX_DRAFT_BYTES) else {
                continue;
            };
            let Ok(parsed) = parse_envelope(&bytes) else {
                continue;
            };
            infos.push(DraftInfo {
                key: key.to_owned(),
                source_path: parsed.source_path,
                saved_at_ms: parsed.saved_at_ms,
            });
        }
        infos.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(infos)
    }

    /// Discard a draft. Returns `true` if a file was removed.
    pub fn remove(&self, key: &str) -> Result<bool, StorageError> {
        let path = self.path_for(key)?;
        match fs::remove_file(path) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error.into()),
        }
    }
}

/// Stable draft key derived from a project path (FNV-1a 64, hex).
#[must_use]
pub fn draft_key_for_path(path: &Path) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &byte in path.to_string_lossy().as_bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

fn validate_key(key: &str) -> Result<(), StorageError> {
    if key.is_empty() || key.len() > 64 {
        return Err(StorageError::InvalidDraftKey);
    }
    if !key
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    {
        return Err(StorageError::InvalidDraftKey);
    }
    Ok(())
}

struct ParsedEnvelope<'a> {
    saved_at_ms: u64,
    source_path: Option<PathBuf>,
    project: &'a [u8],
}

impl fmt::Debug for ParsedEnvelope<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ParsedEnvelope")
            .field("saved_at_ms", &self.saved_at_ms)
            .field("source_path", &self.source_path)
            .field("project_len", &self.project.len())
            .finish()
    }
}

fn parse_envelope(bytes: &[u8]) -> Result<ParsedEnvelope<'_>, StorageError> {
    const MIN_ENVELOPE: usize = 8 + 2 + 2 + 2 + 2 + 8 + 4 + 4 + 4;
    if bytes.len() > MAX_DRAFT_BYTES {
        return Err(StorageError::TooLarge {
            limit: MAX_DRAFT_BYTES,
        });
    }
    if bytes.len() < MIN_ENVELOPE {
        return Err(StorageError::InvalidDraft("truncated envelope"));
    }
    let content_len = bytes.len() - 4;
    let (content, checksum_bytes) = bytes.split_at(content_len);
    let stored = u32::from_le_bytes([
        checksum_bytes[0],
        checksum_bytes[1],
        checksum_bytes[2],
        checksum_bytes[3],
    ]);
    if format::crc32(content) != stored {
        return Err(StorageError::DraftChecksumMismatch);
    }
    let mut cursor = EnvelopeCursor::new(content);
    let magic = cursor.take(8)?;
    if magic != DRAFT_MAGIC {
        return Err(StorageError::InvalidDraft("bad magic"));
    }
    let major = cursor.read_u16()?;
    let minor = cursor.read_u16()?;
    if major != DRAFT_VERSION_MAJOR || minor > DRAFT_VERSION_MINOR {
        return Err(StorageError::DraftUnsupportedVersion { major, minor });
    }
    let flags = cursor.read_u16()?;
    let reserved = cursor.read_u16()?;
    if flags != 0 || reserved != 0 {
        return Err(StorageError::InvalidDraft("unsupported envelope flags"));
    }
    let saved_at_ms = cursor.read_u64()?;
    let source_len = cursor.read_u32()? as usize;
    if source_len > MAX_DRAFT_SOURCE_BYTES {
        return Err(StorageError::InvalidDraft("source path too long"));
    }
    let source_bytes = cursor.take(source_len)?;
    let source_path = if source_len == 0 {
        None
    } else {
        let text = std::str::from_utf8(source_bytes)
            .map_err(|_| StorageError::InvalidDraft("source path is not UTF-8"))?;
        Some(PathBuf::from(text))
    };
    let project_len = cursor.read_u32()? as usize;
    if project_len > MAX_PROJECT_BYTES {
        return Err(StorageError::TooLarge {
            limit: MAX_PROJECT_BYTES,
        });
    }
    let project = cursor.take(project_len)?;
    if cursor.remaining() != 0 {
        return Err(StorageError::InvalidDraft("trailing bytes"));
    }
    Ok(ParsedEnvelope {
        saved_at_ms,
        source_path,
        project,
    })
}

struct EnvelopeCursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> EnvelopeCursor<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.data.len() - self.pos
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8], StorageError> {
        if len > self.remaining() {
            return Err(StorageError::InvalidDraft("truncated"));
        }
        let slice = &self.data[self.pos..self.pos + len];
        self.pos += len;
        Ok(slice)
    }

    fn read_u16(&mut self) -> Result<u16, StorageError> {
        let bytes = self.take(2)?;
        Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
    }

    fn read_u32(&mut self) -> Result<u32, StorageError> {
        let bytes = self.take(4)?;
        Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    fn read_u64(&mut self) -> Result<u64, StorageError> {
        let bytes = self.take(8)?;
        Ok(u64::from_le_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]))
    }
}
