//! File operations: copy, move, rename, trash, permanent delete.
//!
//! Each operation is a plain function over paths so it can be exercised on a
//! temporary directory without a window. The UI runs them on the blocking pool
//! and reports the returned [`Outcome`]; nothing here touches GTK except trashing,
//! which goes through `gio` so it honours the XDG trash spec and `Trash::move`
//! semantics (including the `.trashinfo` sidecar).

use std::collections::VecDeque;
use std::path::{Path, PathBuf};

use crate::mounts::Mount;
use gtk::gio::prelude::FileExt;

const PROTECTED_RENAME_ERROR: &str = "Cannot rename protected system or home folder";

/// Critical FHS root directories that must never be renamed.
const PROTECTED_SYSTEM_ROOTS: [&str; 18] = [
    "/bin", "/boot", "/dev", "/etc", "/home", "/lib", "/lib64", "/mnt", "/opt", "/proc", "/root",
    "/run", "/sbin", "/srv", "/sys", "/tmp", "/usr", "/var",
];

/// Virtual filesystem trees whose entries must never be renamed.
const VIRTUAL_FILESYSTEM_ROOTS: [&str; 4] = ["/proc", "/sys", "/dev", "/run"];

/// Result of an operation the UI reports to the user.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Completed, with a sentence describing what happened.
    Done(String),
    /// Failed, with a sentence describing why.
    Failed(String),
}

impl Outcome {
    /// Whether the operation succeeded.
    pub fn is_ok(&self) -> bool {
        matches!(self, Outcome::Done(_))
    }

    /// The sentence to show, regardless of outcome.
    pub fn message(&self) -> &str {
        match self {
            Outcome::Done(message) | Outcome::Failed(message) => message,
        }
    }
}

/// Whether a directory entry already occupies `path`.
///
/// `symlink_metadata`, not `exists`: a dangling symlink still occupies the
/// name (and `mkdir`/`rename` would fail with `AlreadyExists`), while `exists`
/// follows the link and reports `false`.
fn occupied(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

/// Picks a non-colliding name inside `directory` for `name`.
///
/// Mirrors the "copy (2)" convention: `a.txt` → `a (2).txt`, and a name that
/// already carries a counter keeps counting up.
pub fn unique_name(directory: &Path, name: &str) -> String {
    if !occupied(&directory.join(name)) {
        return name.to_string();
    }
    let (stem, extension) = split_extension(name);
    let mut counter = 2;
    loop {
        let candidate = if extension.is_empty() {
            format!("{stem} ({counter})")
        } else {
            format!("{stem} ({counter}).{extension}")
        };
        if !occupied(&directory.join(&candidate)) {
            return candidate;
        }
        counter += 1;
    }
}

/// Splits `report.tar.gz` into (`report.tar`, `gz`); dotfiles keep no extension.
fn split_extension(name: &str) -> (&str, &str) {
    match name.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() && !extension.is_empty() => (stem, extension),
        _ => (name, ""),
    }
}

/// Copies a file or directory tree into `destination` (a directory).
///
/// Returns the path that was created. Symlinks are recreated, not followed.
pub fn copy_into(source: &Path, destination: &Path) -> Result<PathBuf, String> {
    let name = source
        .file_name()
        .ok_or_else(|| "The item has no name".to_string())?
        .to_string_lossy()
        .into_owned();
    let target = destination.join(unique_name(destination, &name));
    copy_recursive(source, &target)?;
    Ok(target)
}

/// Recursively copies `source` to `target`.
fn copy_recursive(source: &Path, target: &Path) -> Result<(), String> {
    let meta = std::fs::symlink_metadata(source)
        .map_err(|error| format!("Reading {}: {error}", source.display()))?;
    if meta.file_type().is_symlink() {
        let link = std::fs::read_link(source)
            .map_err(|error| format!("Reading link {}: {error}", source.display()))?;
        std::os::unix::fs::symlink(link, target)
            .map_err(|error| format!("Creating link {}: {error}", target.display()))?;
        return Ok(());
    }
    if meta.is_dir() {
        std::fs::create_dir(target)
            .map_err(|error| format!("Creating {}: {error}", target.display()))?;
        let reader = std::fs::read_dir(source)
            .map_err(|error| format!("Reading {}: {error}", source.display()))?;
        for item in reader {
            let item = item.map_err(|error| format!("Reading {}: {error}", source.display()))?;
            copy_recursive(&item.path(), &target.join(item.file_name()))?;
        }
        // Preserve the directory's own permissions after the children land.
        std::fs::set_permissions(target, meta.permissions())
            .map_err(|error| format!("Copying permissions: {error}"))?;
        return Ok(());
    }
    std::fs::copy(source, target)
        .map_err(|error| format!("Copying {}: {error}", source.display()))?;
    Ok(())
}

/// Moves `source` into `destination` (a directory).
///
/// Renames when both paths share a filesystem and falls back to copy-then-delete
/// across devices, which is what a file manager must do for a USB stick.
pub fn move_into(source: &Path, destination: &Path) -> Result<PathBuf, String> {
    let name = source
        .file_name()
        .ok_or_else(|| "The item has no name".to_string())?
        .to_string_lossy()
        .into_owned();
    let target = destination.join(unique_name(destination, &name));
    move_to(source, &target)?;
    Ok(target)
}

/// Moves `source` to the exact `target` path, crossing filesystems if needed.
fn move_to(source: &Path, target: &Path) -> Result<(), String> {
    if std::fs::rename(source, target).is_ok() {
        return Ok(());
    }
    copy_recursive(source, target)?;
    remove_recursive(source)?;
    Ok(())
}

/// Refuses renaming `/` , FHS system roots, virtual filesystems, `$HOME`, or mount roots.
pub fn rename_guard(path: &Path, home: &Path, mounts: &[Mount]) -> Result<(), String> {
    let normalized = crate::path::normalize(path);
    if normalized == Path::new("/") {
        return Err(PROTECTED_RENAME_ERROR.to_string());
    }
    if PROTECTED_SYSTEM_ROOTS
        .iter()
        .any(|root| normalized == Path::new(root))
    {
        return Err(PROTECTED_RENAME_ERROR.to_string());
    }
    if VIRTUAL_FILESYSTEM_ROOTS
        .iter()
        .any(|root| normalized.starts_with(root))
    {
        return Err(PROTECTED_RENAME_ERROR.to_string());
    }
    if !home.as_os_str().is_empty() && normalized == crate::path::normalize(home) {
        return Err(PROTECTED_RENAME_ERROR.to_string());
    }
    if mounts
        .iter()
        .any(|mount| crate::path::normalize(&mount.mount_point) == normalized)
    {
        return Err(PROTECTED_RENAME_ERROR.to_string());
    }
    Ok(())
}

/// Checks [`rename_guard`] against the current process's `$HOME` and `/proc/mounts`.
pub fn check_rename_allowed(path: &Path) -> Result<(), String> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(gtk::glib::home_dir);
    let mounts = std::fs::read_to_string("/proc/mounts")
        .map(|contents| crate::mounts::parse_mounts(&contents))
        .unwrap_or_default();
    rename_guard(path, &home, &mounts)
}

/// Rejects names that can never be a single directory entry.
fn validate_file_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("The name cannot be empty".to_string());
    }
    if name == "." || name == ".." {
        return Err("`.` and `..` are reserved names".to_string());
    }
    if name.contains('/') {
        return Err("A name cannot contain a slash".to_string());
    }
    Ok(())
}

/// Validates a new entry name inside `parent`, including dangling symlinks.
pub fn validate_new_name(parent: &Path, name: &str) -> Result<(), String> {
    let name = name.trim();
    validate_file_name(name)?;
    if occupied(&parent.join(name)) {
        return Err(format!("`{name}` already exists here"));
    }
    Ok(())
}

/// Validates renaming `path` to `new_name` before anything is written.
///
/// The unchanged name is always valid; every other candidate must be a single
/// path component that no entry (including a broken symlink) occupies.
pub fn validate_rename(path: &Path, new_name: &str) -> Result<(), String> {
    let new_name = new_name.trim();
    validate_file_name(new_name)?;
    let parent = path
        .parent()
        .ok_or_else(|| "The item has no parent folder".to_string())?;
    let target = parent.join(new_name);
    if target == path {
        return Ok(());
    }
    if occupied(&target) {
        return Err(format!("`{new_name}` already exists here"));
    }
    Ok(())
}

/// Renames an item inside its own directory.
pub fn rename(path: &Path, new_name: &str) -> Result<PathBuf, String> {
    check_rename_allowed(path)?;
    let new_name = new_name.trim();
    let parent = path
        .parent()
        .ok_or_else(|| "The item has no parent folder".to_string())?;
    let target = parent.join(new_name);
    if target == path {
        return Ok(target);
    }
    validate_new_name(parent, new_name)?;
    std::fs::rename(path, &target).map_err(|error| format!("Renaming to {new_name}: {error}"))?;
    Ok(target)
}

/// Creates a folder inside `directory`, choosing a free name.
pub fn create_folder(directory: &Path, name: &str) -> Result<PathBuf, String> {
    let name = name.trim();
    validate_file_name(name)?;
    let target = directory.join(unique_name(directory, name));
    std::fs::create_dir(&target)
        .map_err(|error| format!("Creating `{}`: {error}", target.display()))?;
    Ok(target)
}

/// Creates an empty file inside `directory`, choosing a free name.
pub fn create_file(directory: &Path, name: &str) -> Result<PathBuf, String> {
    let name = name.trim();
    validate_file_name(name)?;
    let target = directory.join(unique_name(directory, name));
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&target)
        .map_err(|error| format!("Creating `{}`: {error}", target.display()))?;
    Ok(target)
}

/// Duplicates an item next to itself.
pub fn duplicate(path: &Path) -> Result<PathBuf, String> {
    let parent = path
        .parent()
        .ok_or_else(|| "The item has no parent folder".to_string())?;
    copy_into(path, parent)
}

/// Moves an item to the desktop trash.
pub fn trash(path: &Path) -> Result<(), String> {
    let file = gtk::gio::File::for_path(path);
    file.trash(gtk::gio::Cancellable::NONE)
        .map_err(|error| format!("Moving to trash: {error}"))
}

/// The `.trashinfo` metadata for one trashed item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrashInfo {
    /// Original absolute path, or the relative path as recorded by the spec.
    pub path: PathBuf,
    /// When the item was moved to trash, as recorded in `DeletionDate=`.
    pub deletion_date: Option<String>,
}

/// Decodes `%XX` sequences in a UTF-8 string without treating `+` as a space.
#[must_use]
pub fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let (Some(high), Some(low)) =
                (hex_value(bytes[index + 1]), hex_value(bytes[index + 2]))
        {
            decoded.push((high << 4) | low);
            index += 3;
            continue;
        }
        decoded.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Parses a `.trashinfo` sidecar, percent-decoding `Path=` and `DeletionDate=`.
///
/// Returns `None` when the sidecar has no usable `Path=` entry.
#[must_use]
pub fn parse_trashinfo(content: &str) -> Option<TrashInfo> {
    let mut path = None;
    let mut deletion_date = None;
    for raw in content.lines() {
        let line = raw.trim_end_matches('\r').trim();
        if line.is_empty() || line.starts_with('[') || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        match key.trim() {
            "Path" => {
                let decoded = percent_decode(value.trim());
                if !decoded.is_empty() {
                    path = Some(PathBuf::from(decoded));
                }
            }
            "DeletionDate" => {
                deletion_date = Some(percent_decode(value.trim()));
            }
            _ => {}
        }
    }
    path.map(|path| TrashInfo {
        path,
        deletion_date,
    })
}

/// The `info/` directory sibling to a trash `files/` directory.
#[must_use]
pub fn trash_info_dir(files_dir: &Path) -> PathBuf {
    files_dir
        .parent()
        .map(|root| root.join("info"))
        .unwrap_or_else(|| files_dir.join("info"))
}

/// The `.trashinfo` sidecar path for a trashed item.
#[must_use]
pub fn trashinfo_path(item: &Path) -> Option<PathBuf> {
    let files_dir = item.parent()?;
    let name = item.file_name()?;
    let mut sidecar = name.to_os_string();
    sidecar.push(".trashinfo");
    Some(trash_info_dir(files_dir).join(sidecar))
}

/// Reads and parses the `.trashinfo` sidecar belonging to a trashed item.
pub fn read_trashinfo(item: &Path) -> Result<TrashInfo, String> {
    let info_path =
        trashinfo_path(item).ok_or_else(|| "The trash item has no metadata path".to_string())?;
    let text = std::fs::read_to_string(&info_path)
        .map_err(|error| format!("Reading {}: {error}", info_path.display()))?;
    parse_trashinfo(&text)
        .ok_or_else(|| format!("No restore information in {}", info_path.display()))
}

/// Restores a trashed item to its original location and removes its sidecar.
///
/// Missing parent directories are created, and an occupied destination falls
/// back to [`unique_name`]. Returns the path the item was restored to.
pub fn restore(item: &Path) -> Result<PathBuf, String> {
    let info = read_trashinfo(item)?;
    let files_dir = item
        .parent()
        .ok_or_else(|| "The trash item has no parent folder".to_string())?;
    let mut original = info.path;
    if !original.is_absolute() {
        // Relative `Path=` values are relative to the directory holding Trash/.
        let base = files_dir
            .parent()
            .and_then(Path::parent)
            .ok_or_else(|| "Cannot locate the trash base directory".to_string())?;
        original = base.join(original);
    }
    let parent = original
        .parent()
        .ok_or_else(|| "The original path has no parent folder".to_string())?;
    let name = original
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
        .or_else(|| {
            item.file_name()
                .map(|name| name.to_string_lossy().into_owned())
        })
        .ok_or_else(|| "The trash item has no name".to_string())?;
    std::fs::create_dir_all(parent)
        .map_err(|error| format!("Creating {}: {error}", parent.display()))?;
    let target = parent.join(unique_name(parent, &name));
    move_to(item, &target)?;
    if let Some(info_path) = trashinfo_path(item) {
        std::fs::remove_file(&info_path).map_err(|error| {
            format!(
                "Restored to {} but could not remove {}: {error}",
                target.display(),
                info_path.display()
            )
        })?;
    }
    Ok(target)
}

/// Permanently clears both the `files/` and `info/` trash directories.
///
/// Returns how many items were removed from `files/`.
pub fn empty_trash(files_dir: &Path) -> Result<usize, String> {
    let mut removed = 0usize;
    let mut failures = Vec::new();
    let info_dir = files_dir.parent().map(|root| root.join("info"));
    for (is_files, directory) in [(true, Some(files_dir.to_path_buf())), (false, info_dir)] {
        let Some(directory) = directory else {
            continue;
        };
        let reader = match std::fs::read_dir(&directory) {
            Ok(reader) => reader,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                failures.push(format!("Reading {}: {error}", directory.display()));
                continue;
            }
        };
        for item in reader {
            match item {
                Ok(item) => {
                    if let Err(error) = remove_recursive(&item.path()) {
                        failures.push(error);
                    } else if is_files {
                        removed += 1;
                    }
                }
                Err(error) => {
                    failures.push(format!("Reading {}: {error}", directory.display()));
                }
            }
        }
    }
    if failures.is_empty() {
        Ok(removed)
    } else {
        Err(failures.join("; "))
    }
}

/// How many reversible operations the in-session undo stack keeps.
pub const UNDO_LIMIT: usize = 20;

/// Which reversible file operation an undo entry represents.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UndoKind {
    /// An in-place rename (`from` → `to`).
    Rename,
    /// A move to another directory (`from` → `to`).
    Move,
}

/// One reversible rename or move recorded for `Ctrl+Z`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UndoOp {
    pub kind: UndoKind,
    /// Path before the operation.
    pub from: PathBuf,
    /// Path after the operation.
    pub to: PathBuf,
}

impl UndoOp {
    /// Records a rename from `from` to `to`.
    #[must_use]
    pub fn rename(from: PathBuf, to: PathBuf) -> Self {
        Self {
            kind: UndoKind::Rename,
            from,
            to,
        }
    }

    /// Records a move from `from` to `to`.
    #[must_use]
    pub fn move_item(from: PathBuf, to: PathBuf) -> Self {
        Self {
            kind: UndoKind::Move,
            from,
            to,
        }
    }
}

/// A bounded last-in-first-out stack of reversible operations.
#[derive(Clone, Debug, Default)]
pub struct UndoStack {
    entries: VecDeque<UndoOp>,
}

impl UndoStack {
    /// An empty stack.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Records an operation, dropping the oldest entry beyond [`UNDO_LIMIT`].
    ///
    /// A no-op (`from == to`) is ignored.
    pub fn push(&mut self, op: UndoOp) {
        if op.from == op.to {
            return;
        }
        self.entries.push_back(op);
        while self.entries.len() > UNDO_LIMIT {
            self.entries.pop_front();
        }
    }

    /// Removes and returns the latest operation.
    pub fn pop(&mut self) -> Option<UndoOp> {
        self.entries.pop_back()
    }

    /// Number of recorded operations.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether no operation is recorded.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Reverses a recorded rename or move, returning the restored path.
///
/// Refuses when the moved item is gone or the original path is occupied, and
/// applies [`check_rename_allowed`] before touching the filesystem.
pub fn undo(op: &UndoOp) -> Result<PathBuf, String> {
    if !occupied(&op.to) {
        return Err(format!("`{}` no longer exists", op.to.display()));
    }
    if occupied(&op.from) {
        return Err(format!("`{}` already exists", op.from.display()));
    }
    check_rename_allowed(&op.to)?;
    check_rename_allowed(&op.from)?;
    if let Some(parent) = op.from.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("Creating {}: {error}", parent.display()))?;
    }
    move_to(&op.to, &op.from)?;
    Ok(op.from.clone())
}

/// Deletes an item permanently.
pub fn delete(path: &Path) -> Result<(), String> {
    remove_recursive(path)
}

/// Removes a file or directory tree.
fn remove_recursive(path: &Path) -> Result<(), String> {
    let meta = std::fs::symlink_metadata(path)
        .map_err(|error| format!("Reading {}: {error}", path.display()))?;
    if meta.is_dir() {
        std::fs::remove_dir_all(path)
            .map_err(|error| format!("Deleting {}: {error}", path.display()))
    } else {
        std::fs::remove_file(path).map_err(|error| format!("Deleting {}: {error}", path.display()))
    }
}

/// The clipboard payload for a set of paths: a `text/uri-list` body.
///
/// Percent-encodes only what the format requires, so the text stays readable and
/// interoperates with Nautilus, Thunar and terminals.
pub fn uri_list(paths: &[PathBuf]) -> String {
    let mut out = String::new();
    for path in paths {
        out.push_str(&file_uri(path));
        out.push_str("\r\n");
    }
    out
}

/// Builds a `file://` URI for a local path.
pub fn file_uri(path: &Path) -> String {
    let mut out = String::from("file://");
    for segment in path.to_string_lossy().split('/') {
        if segment.is_empty() {
            continue;
        }
        out.push('/');
        for byte in segment.bytes() {
            // Keep the URI readable: only encode what RFC 3986 forbids.
            if byte.is_ascii_alphanumeric()
                || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'+' | b'@' | b':' | b'=')
            {
                out.push(byte as char);
            } else {
                out.push_str(&format!("%{byte:02X}"));
            }
        }
    }
    if path == Path::new("/") {
        out.push('/');
    }
    out
}

/// Parses a `text/uri-list` body back into local paths.
pub fn parse_uri_list(text: &str) -> Vec<PathBuf> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .filter_map(uri_to_path)
        .collect()
}

/// Decodes a `file://` URI into a path, ignoring non-file schemes.
pub fn uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    // `file://host/path` carries an authority; only local (empty) hosts resolve.
    let slash = rest.find('/')?;
    let host = &rest[..slash];
    if !host.is_empty() && host != "localhost" {
        return None;
    }
    Some(PathBuf::from(percent_decode(&rest[slash..])))
}

/// The `x-special/gnome-copied-files` payload: `copy` or `cut`, then URIs.
pub fn gnome_copied_files(paths: &[PathBuf], cut: bool) -> String {
    let mut out = String::from(if cut { "cut" } else { "copy" });
    for path in paths {
        out.push('\n');
        out.push_str(&file_uri(path));
    }
    out
}

/// Parses an `x-special/gnome-copied-files` payload into `(cut, paths)`.
///
/// Returns `None` when the action is unknown or no local file is listed.
pub fn parse_gnome_copied_files(text: &str) -> Option<(bool, Vec<PathBuf>)> {
    let mut lines = text.lines();
    let cut = match lines.next()?.trim() {
        "cut" => true,
        "copy" => false,
        _ => return None,
    };
    let paths: Vec<PathBuf> = lines
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .filter_map(uri_to_path)
        .collect();
    if paths.is_empty() {
        None
    } else {
        Some((cut, paths))
    }
}

/// Newline-joined local paths for the plain-text clipboard flavour.
pub fn plain_paths(paths: &[PathBuf]) -> String {
    paths
        .iter()
        .map(|path| path.to_string_lossy())
        .collect::<Vec<_>>()
        .join("\n")
}

/// MIME flavours published by Copy Path. Text only: Copy Path never advertises
/// file-copy flavours (`x-special/gnome-copied-files`, `text/uri-list`).
pub const COPY_PATH_MIME_TYPES: [&str; 2] = ["text/plain;charset=utf-8", "UTF8_STRING"];

/// Pure Copy Path clipboard payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CopyPathPayload {
    /// Newline-joined absolute paths.
    pub text: String,
    /// Flavour names, in provider order.
    pub mime_types: Vec<&'static str>,
}

/// Builds the Copy Path clipboard payload from selected paths.
///
/// Relative paths resolve against `base` — the active tab's folder, never the
/// process working directory — and every path is lexically normalized.
#[must_use]
pub fn copy_path_payload(paths: &[PathBuf], base: &Path) -> Option<CopyPathPayload> {
    if paths.is_empty() {
        return None;
    }
    let resolved: Vec<PathBuf> = paths
        .iter()
        .map(|path| {
            let absolute = if path.is_absolute() {
                path.clone()
            } else {
                base.join(path)
            };
            crate::path::normalize(&absolute)
        })
        .collect();
    Some(CopyPathPayload {
        text: plain_paths(&resolved),
        mime_types: COPY_PATH_MIME_TYPES.to_vec(),
    })
}

/// Parses a plain-text clipboard body made exclusively of absolute local paths.
///
/// Returns an empty vector when any non-empty line is not absolute, so arbitrary
/// text (a URL, prose, a relative name) is never mistaken for files.
#[must_use]
pub fn parse_plain_paths(text: &str) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let path = PathBuf::from(line);
        if !path.is_absolute() {
            return Vec::new();
        }
        paths.push(path);
    }
    paths
}

/// Parses plain text that is made of absolute paths that all exist locally.
///
/// This is the paste fallback for Copy Path payloads from other applications.
#[must_use]
pub fn parse_existing_plain_paths(text: &str) -> Vec<PathBuf> {
    let paths = parse_plain_paths(text);
    if paths.is_empty() || !paths.iter().all(|path| path.exists()) {
        return Vec::new();
    }
    paths
}

#[cfg(test)]
mod tests {
    #[test]
    fn gnome_copied_files_round_trips() {
        let paths = vec![PathBuf::from("/tmp/a b"), PathBuf::from("/x/y")];
        let copy = gnome_copied_files(&paths, false);
        assert_eq!(copy, "copy\nfile:///tmp/a%20b\nfile:///x/y");
        assert_eq!(
            parse_gnome_copied_files(&copy),
            Some((false, paths.clone()))
        );
        let cut = gnome_copied_files(&paths, true);
        assert_eq!(parse_gnome_copied_files(&cut), Some((true, paths)));
        assert_eq!(parse_gnome_copied_files("move\nfile:///a"), None);
        assert_eq!(parse_gnome_copied_files("copy\n"), None);
        assert_eq!(
            parse_gnome_copied_files("copy\r\nfile:///a\r\n")
                .unwrap()
                .1
                .len(),
            1
        );
    }

    #[test]
    fn plain_paths_are_newline_joined() {
        let paths = vec![PathBuf::from("/a b"), PathBuf::from("/c")];
        assert_eq!(plain_paths(&paths), "/a b\n/c");
    }

    #[test]
    fn copy_path_payload_is_text_only_and_resolves_relative_against_the_tab() {
        assert_eq!(copy_path_payload(&[], Path::new("/home/user")), None);
        let payload = copy_path_payload(
            &[PathBuf::from("notes/a.txt"), PathBuf::from("/tmp/b.txt")],
            Path::new("/home/user/Documents"),
        )
        .expect("payload");
        assert_eq!(
            payload.text,
            "/home/user/Documents/notes/a.txt\n/tmp/b.txt"
        );
        assert_eq!(
            payload.mime_types,
            ["text/plain;charset=utf-8", "UTF8_STRING"]
        );
        assert!(!payload.mime_types.contains(&"text/uri-list"));
        assert!(!payload.mime_types.contains(&"x-special/gnome-copied-files"));
    }

    #[test]
    fn plain_path_paste_parser_accepts_only_absolute_paths() {
        let parsed = parse_plain_paths("  /tmp/a \n\n/tmp/b c\n");
        assert_eq!(
            parsed,
            [PathBuf::from("/tmp/a"), PathBuf::from("/tmp/b c")]
        );
        assert!(parse_plain_paths("relative/file\n/tmp/a").is_empty());
        assert!(parse_plain_paths("https://example.com/a").is_empty());
        assert!(parse_plain_paths("   \n").is_empty());
    }

    use super::*;

    /// A unique scratch directory removed on drop.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "delima-files-ops-{name}-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("scratch dir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn unique_name_counts_up() {
        let scratch = Scratch::new("unique");
        assert_eq!(unique_name(scratch.path(), "a.txt"), "a.txt");
        std::fs::write(scratch.path().join("a.txt"), b"x").unwrap();
        assert_eq!(unique_name(scratch.path(), "a.txt"), "a (2).txt");
        std::fs::write(scratch.path().join("a (2).txt"), b"x").unwrap();
        assert_eq!(unique_name(scratch.path(), "a.txt"), "a (3).txt");
        // No extension keeps the whole name as the stem.
        std::fs::write(scratch.path().join("README"), b"x").unwrap();
        assert_eq!(unique_name(scratch.path(), "README"), "README (2)");
    }

    #[test]
    fn copies_a_file_and_a_tree() {
        let scratch = Scratch::new("copy");
        let source_dir = scratch.path().join("src");
        let target_dir = scratch.path().join("dst");
        std::fs::create_dir_all(&source_dir).unwrap();
        std::fs::create_dir_all(&target_dir).unwrap();
        std::fs::write(source_dir.join("one.txt"), b"one").unwrap();
        std::fs::create_dir(source_dir.join("nested")).unwrap();
        std::fs::write(source_dir.join("nested/two.txt"), b"two").unwrap();

        let copied = copy_into(&source_dir, &target_dir).expect("copy dir");
        assert_eq!(std::fs::read(copied.join("one.txt")).unwrap(), b"one");
        assert_eq!(
            std::fs::read(copied.join("nested/two.txt")).unwrap(),
            b"two"
        );
        // The original survives a copy.
        assert!(source_dir.join("one.txt").exists());
    }

    #[test]
    fn copying_twice_does_not_overwrite() {
        let scratch = Scratch::new("copy-twice");
        let target_dir = scratch.path().join("dst");
        std::fs::create_dir_all(&target_dir).unwrap();
        std::fs::write(scratch.path().join("a.txt"), b"first").unwrap();

        let first = copy_into(&scratch.path().join("a.txt"), &target_dir).unwrap();
        let second = copy_into(&scratch.path().join("a.txt"), &target_dir).unwrap();
        assert_ne!(first, second);
        assert_eq!(std::fs::read(&first).unwrap(), b"first");
        assert_eq!(std::fs::read(&second).unwrap(), b"first");
    }

    #[test]
    fn moves_a_file_and_removes_the_source() {
        let scratch = Scratch::new("move");
        let target_dir = scratch.path().join("dst");
        std::fs::create_dir_all(&target_dir).unwrap();
        let source = scratch.path().join("move-me.txt");
        std::fs::write(&source, b"payload").unwrap();

        let moved = move_into(&source, &target_dir).expect("move");
        assert!(!source.exists());
        assert_eq!(std::fs::read(moved).unwrap(), b"payload");
    }

    #[test]
    fn renames_within_the_parent() {
        let scratch = Scratch::new("rename");
        let source = scratch.path().join("old.txt");
        std::fs::write(&source, b"x").unwrap();
        let renamed = rename(&source, "new.txt").expect("rename");
        assert_eq!(renamed, scratch.path().join("new.txt"));
        assert!(renamed.exists());
        assert!(!source.exists());
    }

    #[test]
    fn rename_rejects_empty_slash_and_collisions() {
        let scratch = Scratch::new("rename-bad");
        let source = scratch.path().join("a.txt");
        std::fs::write(&source, b"x").unwrap();
        std::fs::write(scratch.path().join("b.txt"), b"x").unwrap();
        assert!(rename(&source, "   ").is_err());
        assert!(rename(&source, "nested/name").is_err());
        assert!(rename(&source, "b.txt").is_err());
        // The item is untouched by the rejected attempts.
        assert!(source.exists());
    }

    #[test]
    fn rename_validation_rejects_reserved_names_and_broken_links() {
        let scratch = Scratch::new("rename-validate");
        let source = scratch.path().join("a.txt");
        std::fs::write(&source, b"x").unwrap();
        std::os::unix::fs::symlink(
            scratch.path().join("missing"),
            scratch.path().join("dangling"),
        )
        .unwrap();

        // `.`, `..`, blank and slashes can never be a single entry name.
        assert!(validate_rename(&source, ".").is_err());
        assert!(validate_rename(&source, "..").is_err());
        assert!(validate_rename(&source, "   ").is_err());
        assert!(validate_rename(&source, "nested/name").is_err());
        // The unchanged name is always allowed, even though it exists.
        assert!(validate_rename(&source, "a.txt").is_ok());
        // A dangling symlink still occupies the name: `exists()` would say no,
        // `symlink_metadata` says yes.
        assert!(validate_rename(&source, "dangling").is_err());
        assert!(validate_new_name(scratch.path(), "dangling").is_err());
        assert!(rename(&source, "dangling").is_err());
        // A genuinely free name passes, and `unique_name` dodges the link.
        assert!(validate_rename(&source, "fresh.txt").is_ok());
        assert_eq!(unique_name(scratch.path(), "dangling"), "dangling (2)");
        assert!(source.exists());
    }

    #[test]
    fn creates_folders_without_collisions() {
        let scratch = Scratch::new("mkdir");
        let first = create_folder(scratch.path(), "New Folder").expect("mkdir");
        assert!(first.is_dir());
        let second = create_folder(scratch.path(), "New Folder").expect("mkdir again");
        assert_ne!(first, second);
        assert!(second.is_dir());
        assert!(create_folder(scratch.path(), "bad/name").is_err());
        assert!(create_folder(scratch.path(), "  ").is_err());
    }

    #[test]
    fn duplicates_next_to_the_original() {
        let scratch = Scratch::new("duplicate");
        let source = scratch.path().join("a.txt");
        std::fs::write(&source, b"payload").unwrap();
        let copy = duplicate(&source).expect("duplicate");
        assert_eq!(copy, scratch.path().join("a (2).txt"));
        assert_eq!(std::fs::read(copy).unwrap(), b"payload");
        assert!(source.exists());
    }

    #[test]
    fn permanent_delete_removes_a_tree() {
        let scratch = Scratch::new("delete");
        let tree = scratch.path().join("tree");
        std::fs::create_dir(&tree).unwrap();
        std::fs::write(tree.join("inside"), b"x").unwrap();
        delete(&tree).expect("delete");
        assert!(!tree.exists());
    }

    #[test]
    fn trash_moves_the_item_out_of_place() {
        let scratch = Scratch::new("trash");
        let item = scratch.path().join("trash-me.txt");
        std::fs::write(&item, b"x").unwrap();
        // The XDG trash may be unavailable in a sandbox; when it works the item
        // must be gone from its folder.
        if trash(&item).is_ok() {
            assert!(!item.exists());
        }
    }

    #[test]
    fn existing_plain_paths_require_every_path_to_exist() {
        let scratch = Scratch::new("plain-paste");
        let first = scratch.path().join("one.txt");
        let second = scratch.path().join("two.txt");
        std::fs::write(&first, b"1").unwrap();
        std::fs::write(&second, b"2").unwrap();
        let text = plain_paths(&[first.clone(), second.clone()]);
        assert_eq!(parse_existing_plain_paths(&text), [first, second]);
        let missing = format!("{text}\n{}/missing", scratch.path().display());
        assert!(parse_existing_plain_paths(&missing).is_empty());
        assert!(parse_existing_plain_paths("not/a/path").is_empty());
    }

    #[test]
    fn uri_list_round_trips_paths() {
        let paths = vec![
            PathBuf::from("/tmp/plain.txt"),
            PathBuf::from("/tmp/with space/ü.txt"),
        ];
        let text = uri_list(&paths);
        assert!(text.contains("file:///tmp/plain.txt"));
        assert!(text.contains("%20"));
        assert!(text.ends_with("\r\n"));
        assert_eq!(parse_uri_list(&text), paths);
    }

    #[test]
    fn uri_list_ignores_comments_and_foreign_schemes() {
        let text = "# a comment\r\nfile:///tmp/a.txt\r\nhttps://example.com/x\r\n\r\n";
        assert_eq!(parse_uri_list(text), vec![PathBuf::from("/tmp/a.txt")]);
    }

    #[test]
    fn uri_conversion_handles_root_and_remote_hosts() {
        assert_eq!(file_uri(Path::new("/")), "file:///");
        assert_eq!(uri_to_path("file:///"), Some(PathBuf::from("/")));
        assert_eq!(
            uri_to_path("file://localhost/tmp/a"),
            Some(PathBuf::from("/tmp/a"))
        );
        assert_eq!(uri_to_path("file://remote/tmp/a"), None);
        assert_eq!(uri_to_path("/tmp/a"), None);
    }

    #[test]
    fn outcome_messages_are_stable() {
        assert!(Outcome::Done("ok".into()).is_ok());
        assert!(!Outcome::Failed("no".into()).is_ok());
        assert_eq!(Outcome::Failed("no".into()).message(), "no");
    }

    #[test]
    fn rename_guard_protects_system_virtual_home_and_mount_roots() {
        let home = Path::new("/home/tester");
        let mounts = vec![
            Mount {
                device: "/dev/nvme0n1p2".to_string(),
                mount_point: PathBuf::from("/"),
                filesystem: "ext4".to_string(),
                label: "Filesystem".to_string(),
            },
            Mount {
                device: "/dev/sda1".to_string(),
                mount_point: PathBuf::from("/mnt/extra"),
                filesystem: "ext4".to_string(),
                label: "Extra".to_string(),
            },
        ];

        for protected in [
            "/",
            "/bin",
            "/boot",
            "/dev",
            "/dev/null",
            "/etc",
            "/home",
            "/home/tester",
            "/home/tester/",
            "/lib",
            "/lib64",
            "/mnt",
            "/mnt/extra",
            "/opt",
            "/proc",
            "/proc/self",
            "/root",
            "/run",
            "/run/user/1000",
            "/sbin",
            "/srv",
            "/sys",
            "/sys/class",
            "/tmp",
            "/usr",
            "/var",
        ] {
            let err = rename_guard(Path::new(protected), home, &mounts)
                .expect_err(&format!("{protected} must be protected"));
            assert_eq!(err, PROTECTED_RENAME_ERROR);
        }

        // Ordinary folders and files inside $HOME or under a non-virtual parent remain renameable.
        for allowed in [
            "/home/tester/Documents",
            "/home/tester/Projects/delima",
            "/home/tester/.config",
            "/mnt/extra/photos",
            "/tmp/delima-test-folder",
        ] {
            assert!(
                rename_guard(Path::new(allowed), home, &mounts).is_ok(),
                "{allowed} must remain renameable"
            );
        }
    }

    #[test]
    fn parse_trashinfo_decodes_percent_encoded_fields() {
        let info = parse_trashinfo(
            "[Trash Info]\nPath=/home/tester/My%20Docs/r%C3%A9sum%C3%A9.txt\nDeletionDate=2024-05-06T07%3A08%3A09\n",
        )
        .expect("trash info");
        assert_eq!(info.path, PathBuf::from("/home/tester/My Docs/résumé.txt"));
        assert_eq!(info.deletion_date.as_deref(), Some("2024-05-06T07:08:09"));
        assert_eq!(parse_trashinfo("[Trash Info]\nDeletionDate=x\n"), None);
        assert_eq!(
            parse_trashinfo("[Trash Info]\r\nPath=/tmp/a+b\r\n")
                .unwrap()
                .path,
            PathBuf::from("/tmp/a+b")
        );
    }

    fn make_trashed_item(
        scratch: &Scratch,
        item_name: &str,
        original: &Path,
        contents: &[u8],
    ) -> PathBuf {
        let trash = scratch.path().join("Trash");
        let files = trash.join("files");
        let info = trash.join("info");
        std::fs::create_dir_all(&files).unwrap();
        std::fs::create_dir_all(&info).unwrap();
        let item = files.join(item_name);
        std::fs::write(&item, contents).unwrap();
        let encoded = original
            .to_string_lossy()
            .replace('%', "%25")
            .replace(' ', "%20");
        std::fs::write(
            info.join(format!("{item_name}.trashinfo")),
            format!("[Trash Info]\nPath={encoded}\nDeletionDate=2024-01-02T03%3A04%3A05\n"),
        )
        .unwrap();
        item
    }

    #[test]
    fn restore_creates_missing_parents_and_removes_sidecar() {
        let scratch = Scratch::new("restore");
        let original = scratch.path().join("missing parent/my file.txt");
        let item = make_trashed_item(&scratch, "my file.txt", &original, b"payload");

        let restored = restore(&item).expect("restore");
        assert_eq!(restored, original);
        assert_eq!(std::fs::read(&original).unwrap(), b"payload");
        assert!(!item.exists());
        assert!(!trashinfo_path(&item).unwrap().exists());
    }

    #[test]
    fn restore_uses_unique_name_when_original_is_occupied() {
        let scratch = Scratch::new("restore-collision");
        let original = scratch.path().join("docs/report.txt");
        std::fs::create_dir_all(original.parent().unwrap()).unwrap();
        std::fs::write(&original, b"existing").unwrap();
        let item = make_trashed_item(&scratch, "report.txt", &original, b"trashed");

        let restored = restore(&item).expect("restore collision");
        assert_eq!(restored, scratch.path().join("docs/report (2).txt"));
        assert_eq!(std::fs::read(&original).unwrap(), b"existing");
        assert_eq!(std::fs::read(&restored).unwrap(), b"trashed");
        assert!(!trashinfo_path(&item).unwrap().exists());
    }

    #[test]
    fn restore_fails_without_trashinfo_sidecar() {
        let scratch = Scratch::new("restore-missing-info");
        let files = scratch.path().join("Trash/files");
        std::fs::create_dir_all(&files).unwrap();
        let item = files.join("orphan.txt");
        std::fs::write(&item, b"x").unwrap();
        assert!(restore(&item).is_err());
        assert!(item.exists());
    }

    #[test]
    fn empty_trash_clears_both_files_and_info() {
        let scratch = Scratch::new("empty-trash");
        let trash = scratch.path().join("Trash");
        let files = trash.join("files");
        let info = trash.join("info");
        std::fs::create_dir_all(files.join("nested")).unwrap();
        std::fs::create_dir_all(&info).unwrap();
        std::fs::write(files.join("a.txt"), b"a").unwrap();
        std::fs::write(files.join("nested/b.txt"), b"b").unwrap();
        std::fs::write(info.join("a.txt.trashinfo"), b"x").unwrap();
        std::fs::write(info.join("b.txt.trashinfo"), b"y").unwrap();

        assert_eq!(empty_trash(&files).expect("empty trash"), 2);
        assert_eq!(std::fs::read_dir(&files).unwrap().count(), 0);
        assert_eq!(std::fs::read_dir(&info).unwrap().count(), 0);
        // The directory shells remain so the sidebar Trash place stays valid.
        assert!(files.is_dir());
        assert!(info.is_dir());
    }

    #[test]
    fn create_file_creates_an_empty_file_without_overwriting() {
        let scratch = Scratch::new("create-file");
        let first = create_file(scratch.path(), "notes.txt").expect("create file");
        assert_eq!(first, scratch.path().join("notes.txt"));
        assert_eq!(std::fs::metadata(&first).unwrap().len(), 0);

        let second = create_file(scratch.path(), "notes.txt").expect("create unique file");
        assert_eq!(second, scratch.path().join("notes (2).txt"));
        assert!(create_file(scratch.path(), "bad/name").is_err());
        assert!(create_file(scratch.path(), "  ").is_err());
    }

    #[test]
    fn undo_reverses_rename_and_move() {
        let scratch = Scratch::new("undo");
        let source = scratch.path().join("old.txt");
        std::fs::write(&source, b"one").unwrap();
        let renamed = rename(&source, "new.txt").expect("rename");
        let rename_op = UndoOp::rename(source.clone(), renamed.clone());
        assert_eq!(undo(&rename_op).expect("undo rename"), source);
        assert!(source.exists());
        assert!(!renamed.exists());

        let destination = scratch.path().join("dst");
        std::fs::create_dir_all(&destination).unwrap();
        let moved = move_into(&source, &destination).expect("move");
        let move_op = UndoOp::move_item(source.clone(), moved.clone());
        assert_eq!(undo(&move_op).expect("undo move"), source);
        assert_eq!(std::fs::read(&source).unwrap(), b"one");
        assert!(!moved.exists());
    }

    #[test]
    fn undo_refuses_when_target_is_missing_or_occupied() {
        let scratch = Scratch::new("undo-guard");
        let from = scratch.path().join("from.txt");
        let to = scratch.path().join("to.txt");
        let missing = UndoOp::rename(from.clone(), scratch.path().join("gone.txt"));
        assert!(undo(&missing).is_err());

        std::fs::write(&to, b"moved").unwrap();
        let mut blocked = UndoOp::rename(from.clone(), to.clone());
        std::fs::write(&from, b"intruder").unwrap();
        assert!(undo(&blocked).is_err());
        blocked.from = scratch.path().join("free.txt");
        assert_eq!(undo(&blocked).expect("undo to free name"), blocked.from);
        assert!(!to.exists());
    }

    #[test]
    fn undo_stack_is_bounded_and_last_in_first_out() {
        let mut stack = UndoStack::new();
        assert!(stack.is_empty());
        for index in 0..25 {
            stack.push(UndoOp::rename(
                PathBuf::from(format!("/tmp/from-{index}")),
                PathBuf::from(format!("/tmp/to-{index}")),
            ));
        }
        assert_eq!(stack.len(), UNDO_LIMIT);
        let mut popped = Vec::new();
        while let Some(op) = stack.pop() {
            popped.push(op.to);
        }
        assert_eq!(popped.len(), UNDO_LIMIT);
        assert_eq!(popped[0], PathBuf::from("/tmp/to-24"));
        assert_eq!(popped[UNDO_LIMIT - 1], PathBuf::from("/tmp/to-5"));
        assert!(stack.is_empty());

        // A no-op entry is never recorded.
        stack.push(UndoOp::rename(
            PathBuf::from("/tmp/same"),
            PathBuf::from("/tmp/same"),
        ));
        assert!(stack.is_empty());
    }
}
