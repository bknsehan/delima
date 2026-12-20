//! GIO-backed file operations for `delima-notes`.
//!
//! Saves use `GFile::replace_contents`, which writes a temporary sibling and
//! atomically replaces the destination. When GIO exposes an ETag for the file,
//! it is passed back to `replace_contents` so a concurrent external edit fails
//! with `G_IO_ERROR_WRONG_ETAG` instead of being overwritten. Backends without
//! ETags fall back to a length + modification-time fingerprint checked before
//! the replace.

use std::fs;
use std::path::Path;

use gtk::gio::{self, prelude::*};

use crate::{FileBackend, FileVersion, SaveError};

/// GIO implementation of [`FileBackend`].
#[derive(Clone, Copy, Debug, Default)]
pub struct GioBackend;

impl GioBackend {
    fn query_version(&self, path: &Path) -> Result<Option<FileVersion>, String> {
        let file = gio::File::for_path(path);
        match file.query_info(
            "etag::value,standard::size",
            gio::FileQueryInfoFlags::NONE,
            gio::Cancellable::NONE,
        ) {
            Ok(info) => {
                let metadata = fs::metadata(path)
                    .map_err(|error| format!("Could not inspect {}: {error}", path.display()))?;
                let modified = metadata.modified().ok();
                Ok(Some(FileVersion {
                    etag: info.etag().map(|etag| etag.to_string()),
                    len: metadata.len(),
                    modified,
                }))
            }
            Err(error) if error.matches(gio::IOErrorEnum::NotFound) => Ok(None),
            Err(error) => Err(format!("Could not inspect {}: {error}", path.display())),
        }
    }

    fn map_write_error(error: gtk::glib::Error) -> SaveError {
        if error.matches(gio::IOErrorEnum::WrongEtag) {
            SaveError::Conflict("The file changed on disk since it was opened.".to_string())
        } else if error.matches(gio::IOErrorEnum::NotFound) {
            SaveError::NotFound
        } else if error.matches(gio::IOErrorEnum::Exists) {
            SaveError::AlreadyExists
        } else {
            SaveError::Io(error.to_string())
        }
    }
}

impl FileBackend for GioBackend {
    fn version(&self, path: &Path) -> Result<Option<FileVersion>, String> {
        self.query_version(path)
    }

    fn read(&self, path: &Path) -> Result<Option<(Vec<u8>, Option<FileVersion>)>, String> {
        let file = gio::File::for_path(path);
        match file.load_contents(gio::Cancellable::NONE) {
            Ok((contents, _etag)) => {
                let bytes = contents.as_slice().to_vec();
                let version = self.query_version(path)?;
                Ok(Some((bytes, version)))
            }
            Err(error) if error.matches(gio::IOErrorEnum::NotFound) => Ok(None),
            Err(error) => Err(format!("Could not read {}: {error}", path.display())),
        }
    }

    fn write(
        &self,
        path: &Path,
        bytes: &[u8],
        expected: Option<&FileVersion>,
        create_new: bool,
    ) -> Result<Option<FileVersion>, SaveError> {
        if create_new {
            match self.query_version(path).map_err(SaveError::Io)? {
                Some(_) => return Err(SaveError::AlreadyExists),
                None => {}
            }
        }

        let etag = expected.and_then(|version| version.etag.as_deref());
        // Backends without ETags need an explicit fingerprint check before the
        // replace; with an ETag GIO enforces the same invariant atomically.
        if let Some(expected) = expected {
            if etag.is_none() {
                match self.query_version(path).map_err(SaveError::Io)? {
                    Some(current) if current.same_version(expected) => {}
                    Some(_) => {
                        return Err(SaveError::Conflict(
                            "The file changed on disk since it was opened.".to_string(),
                        ));
                    }
                    None => return Err(SaveError::NotFound),
                }
            }
        }

        let file = gio::File::for_path(path);
        let new_etag = file
            .replace_contents(
                bytes,
                etag,
                false,
                gio::FileCreateFlags::NONE,
                gio::Cancellable::NONE,
            )
            .map_err(Self::map_write_error)?;

        match self.query_version(path).map_err(SaveError::Io)? {
            Some(version) => Ok(Some(version)),
            None => Ok(Some(FileVersion {
                etag: new_etag.map(|etag| etag.to_string()),
                len: bytes.len() as u64,
                modified: None,
            })),
        }
    }

    fn rename(&self, from: &Path, to: &Path) -> Result<(), SaveError> {
        if self.version(to).map_err(SaveError::Io)?.is_some() {
            return Err(SaveError::AlreadyExists);
        }
        fs::rename(from, to).map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => SaveError::NotFound,
            std::io::ErrorKind::AlreadyExists => SaveError::AlreadyExists,
            _ => SaveError::Io(format!("Could not rename file: {error}")),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_dir(label: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let dir = std::env::temp_dir().join(format!(
            "delima-notes-storage-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn gio_backend_creates_reads_and_rejects_stale_update() {
        let dir = temp_dir("roundtrip");
        let path = dir.join("note.txt");
        let backend = GioBackend;

        let version = backend
            .write(&path, b"first", None, true)
            .expect("create")
            .expect("version");
        let (bytes, read_version) = backend.read(&path).unwrap().expect("file");
        assert_eq!(bytes, b"first");
        let read_version = read_version.expect("read version");
        assert!(read_version.same_version(&version));

        // Simulate another writer updating the file after our snapshot.
        fs::write(&path, b"newer external").unwrap();
        let result = backend.write(&path, b"local", Some(&version), false);
        assert!(
            matches!(result, Err(SaveError::Conflict(_))),
            "expected conflict, got {result:?}"
        );
        assert_eq!(fs::read(&path).unwrap(), b"newer external");

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn gio_backend_does_not_overwrite_on_create() {
        let dir = temp_dir("create");
        let path = dir.join("note.txt");
        let backend = GioBackend;
        backend.write(&path, b"one", None, true).unwrap();
        assert_eq!(
            backend.write(&path, b"two", None, true),
            Err(SaveError::AlreadyExists)
        );
        assert_eq!(fs::read(&path).unwrap(), b"one");
        let _ = fs::remove_dir_all(dir);
    }
}
