//! Archive engine: format detection, external tool discovery, command
//! planning, async execution and listing parsing.
//!
//! Everything that can be decided without touching a process is pure and
//! unit-tested: format detection, the exact argv handed to `7z`, `bsdtar`,
//! `unzip`, `zip` or `tar`, listing parsers, and the virtual folder tree used
//! by the browser.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use gtk::{gio, glib};

/// Archive containers the manager can inspect or extract.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ArchiveFormat {
    Zip,
    SevenZip,
    Tar,
    TarGz,
    TarXz,
    TarZst,
    TarBz2,
    Rar,
}

impl ArchiveFormat {
    /// Every format understood by [`ArchiveFormat::detect`].
    pub const ALL: [ArchiveFormat; 8] = [
        ArchiveFormat::Zip,
        ArchiveFormat::SevenZip,
        ArchiveFormat::Tar,
        ArchiveFormat::TarGz,
        ArchiveFormat::TarXz,
        ArchiveFormat::TarZst,
        ArchiveFormat::TarBz2,
        ArchiveFormat::Rar,
    ];

    /// Formats offered by the Create Archive dialog, in display order.
    pub const CREATE_FORMATS: [ArchiveFormat; 5] = [
        ArchiveFormat::Zip,
        ArchiveFormat::SevenZip,
        ArchiveFormat::TarGz,
        ArchiveFormat::TarZst,
        ArchiveFormat::TarXz,
    ];

    /// Detects the archive format from `path`'s suffix, case-insensitively.
    ///
    /// Compound tar suffixes are checked before the shorter aliases so
    /// `photos.tar.gz` is not mistaken for a plain gzip archive.
    #[must_use]
    pub fn detect(path: &Path) -> Option<Self> {
        let name = path.file_name()?.to_string_lossy().to_ascii_lowercase();
        let matches = |suffix: &str| name.len() > suffix.len() && name.ends_with(suffix);
        if matches(".tar.gz") || matches(".tgz") {
            Some(ArchiveFormat::TarGz)
        } else if matches(".tar.xz") || matches(".txz") {
            Some(ArchiveFormat::TarXz)
        } else if matches(".tar.zst") || matches(".tzst") {
            Some(ArchiveFormat::TarZst)
        } else if matches(".tar.bz2") || matches(".tbz2") {
            Some(ArchiveFormat::TarBz2)
        } else if matches(".tar") {
            Some(ArchiveFormat::Tar)
        } else if matches(".zip") {
            Some(ArchiveFormat::Zip)
        } else if matches(".7z") {
            Some(ArchiveFormat::SevenZip)
        } else if matches(".rar") {
            Some(ArchiveFormat::Rar)
        } else {
            None
        }
    }

    /// Canonical extension appended when creating an archive.
    #[must_use]
    pub fn extension(self) -> &'static str {
        match self {
            ArchiveFormat::Zip => ".zip",
            ArchiveFormat::SevenZip => ".7z",
            ArchiveFormat::Tar => ".tar",
            ArchiveFormat::TarGz => ".tar.gz",
            ArchiveFormat::TarXz => ".tar.xz",
            ArchiveFormat::TarZst => ".tar.zst",
            ArchiveFormat::TarBz2 => ".tar.bz2",
            ArchiveFormat::Rar => ".rar",
        }
    }

    /// Human label used in headers, status bars and dialogs.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            ArchiveFormat::Zip => "ZIP (.zip)",
            ArchiveFormat::SevenZip => "7-Zip (.7z)",
            ArchiveFormat::Tar => "Tar (.tar)",
            ArchiveFormat::TarGz => "Tar + GZip (.tar.gz)",
            ArchiveFormat::TarXz => "Tar + XZ (.tar.xz)",
            ArchiveFormat::TarZst => "Tar + Zstandard (.tar.zst)",
            ArchiveFormat::TarBz2 => "Tar + BZip2 (.tar.bz2)",
            ArchiveFormat::Rar => "RAR (.rar)",
        }
    }

    /// Short format name without the extension, for the Type/status columns.
    #[must_use]
    pub fn short_name(self) -> &'static str {
        match self {
            ArchiveFormat::Zip => "ZIP",
            ArchiveFormat::SevenZip => "7-Zip",
            ArchiveFormat::Tar => "Tar",
            ArchiveFormat::TarGz => "Tar GZip",
            ArchiveFormat::TarXz => "Tar XZ",
            ArchiveFormat::TarZst => "Tar Zstd",
            ArchiveFormat::TarBz2 => "Tar BZip2",
            ArchiveFormat::Rar => "RAR",
        }
    }

    /// Whether the built-in engine can create this format.
    #[must_use]
    pub fn can_create(self) -> bool {
        matches!(
            self,
            ArchiveFormat::Zip
                | ArchiveFormat::SevenZip
                | ArchiveFormat::TarGz
                | ArchiveFormat::TarZst
                | ArchiveFormat::TarXz
        )
    }

    /// Whether the backend can modify this archive in place (add/delete).
    #[must_use]
    pub fn can_modify(self) -> bool {
        matches!(self, ArchiveFormat::Zip | ArchiveFormat::SevenZip)
    }

    /// Whether a password can be attached when creating this format.
    #[must_use]
    pub fn supports_password(self) -> bool {
        matches!(self, ArchiveFormat::Zip | ArchiveFormat::SevenZip)
    }
}

/// External command-line tool used to build, list or unpack an archive.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Tool {
    SevenZip,
    Bsdtar,
    Unzip,
    Zip,
    Tar,
}

impl Tool {
    /// Program name used in human-facing error messages.
    #[must_use]
    pub fn program_name(self) -> &'static str {
        match self {
            Tool::SevenZip => "7z",
            Tool::Bsdtar => "bsdtar",
            Tool::Unzip => "unzip",
            Tool::Zip => "zip",
            Tool::Tar => "tar",
        }
    }
}

/// Archive tools discovered on `PATH`.
#[derive(Clone, Debug, Default)]
pub struct Tools {
    pub seven_zip: Option<PathBuf>,
    pub bsdtar: Option<PathBuf>,
    pub unzip: Option<PathBuf>,
    pub zip: Option<PathBuf>,
    pub tar: Option<PathBuf>,
}

impl Tools {
    /// Resolves every supported tool through the current `PATH`.
    #[must_use]
    pub fn discover() -> Self {
        Self {
            seven_zip: find_program(&["7z", "7zz", "7za"]),
            bsdtar: find_program(&["bsdtar"]),
            unzip: find_program(&["unzip"]),
            zip: find_program(&["zip"]),
            tar: find_program(&["tar"]),
        }
    }
}

fn find_program(names: &[&str]) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        for name in names {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// A fully resolved external command invocation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandSpec {
    pub tool: Tool,
    pub program: PathBuf,
    pub args: Vec<OsString>,
    pub cwd: Option<PathBuf>,
}

impl CommandSpec {
    /// Program plus arguments, in spawn order.
    #[must_use]
    pub fn argv(&self) -> Vec<&OsStr> {
        let mut argv = Vec::with_capacity(self.args.len() + 1);
        argv.push(self.program.as_os_str());
        argv.extend(self.args.iter().map(OsString::as_os_str));
        argv
    }
}

/// Captured result of one external command.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CommandOutput {
    pub success: bool,
    pub status: i32,
    pub stdout: String,
    pub stderr: String,
}

/// One entry in an archive listing or inside the virtual folder tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArchiveEntry {
    /// Basename shown in the Name column.
    pub name: String,
    /// Full path inside the archive, normalized without a leading `./` or
    /// trailing slash.
    pub archive_path: String,
    pub is_dir: bool,
    pub size: u64,
    pub packed_size: u64,
    /// Raw modification timestamp reported by the listing tool.
    pub modified: String,
    pub encrypted: bool,
}

/// A virtual directory tree over a flat archive listing.
#[derive(Clone, Debug, Default)]
pub struct ArchiveTree {
    entries: Vec<ArchiveEntry>,
    children: BTreeMap<String, Vec<usize>>,
}

impl ArchiveTree {
    /// Builds the tree, synthesizing missing parent folders and merging
    /// duplicate entries.
    #[must_use]
    pub fn from_entries(input: Vec<ArchiveEntry>) -> Self {
        let mut map: BTreeMap<String, ArchiveEntry> = BTreeMap::new();
        for mut entry in input {
            let path = normalize_archive_path(&entry.archive_path);
            if path.is_empty() {
                continue;
            }
            entry.archive_path = path.clone();
            entry.name = path.rsplit('/').next().unwrap_or(&path).to_string();
            if let Some(existing) = map.get(&path) {
                if existing.is_dir && !entry.is_dir {
                    continue;
                }
                if !existing.is_dir && !entry.is_dir && existing.size != 0 && entry.size == 0 {
                    continue;
                }
            }
            map.insert(path, entry);
        }

        // Synthesize parents that are implied by nested files but absent from
        // the listing (some zip writers omit directory entries entirely).
        let paths: Vec<String> = map.keys().cloned().collect();
        let mut synthetic: Vec<ArchiveEntry> = Vec::new();
        for path in &paths {
            let parts: Vec<&str> = path.split('/').collect();
            let mut prefix = String::new();
            for part in &parts[..parts.len().saturating_sub(1)] {
                if !prefix.is_empty() {
                    prefix.push('/');
                }
                prefix.push_str(part);
                if !map.contains_key(&prefix)
                    && !synthetic.iter().any(|entry| entry.archive_path == prefix)
                {
                    synthetic.push(ArchiveEntry {
                        name: (*part).to_string(),
                        archive_path: prefix.clone(),
                        is_dir: true,
                        size: 0,
                        packed_size: 0,
                        modified: String::new(),
                        encrypted: false,
                    });
                }
            }
        }
        for entry in synthetic {
            map.insert(entry.archive_path.clone(), entry);
        }

        let entries: Vec<ArchiveEntry> = map.into_values().collect();
        let mut children: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        for (index, entry) in entries.iter().enumerate() {
            let parent = parent_of(&entry.archive_path).to_string();
            children.entry(parent).or_default().push(index);
        }
        Self { entries, children }
    }

    /// Direct children of `folder`, folders first then names case-insensitively.
    #[must_use]
    pub fn children(&self, folder: &str) -> Vec<&ArchiveEntry> {
        let folder = normalize_archive_path(folder);
        let Some(indices) = self.children.get(&folder) else {
            return Vec::new();
        };
        let mut out: Vec<&ArchiveEntry> =
            indices.iter().map(|&index| &self.entries[index]).collect();
        out.sort_by_key(|entry| (!entry.is_dir, entry.name.to_lowercase(), entry.name.clone()));
        out
    }

    /// Looks up one entry by its normalized archive path.
    #[must_use]
    pub fn entry(&self, archive_path: &str) -> Option<&ArchiveEntry> {
        let path = normalize_archive_path(archive_path);
        self.entries.iter().find(|entry| entry.archive_path == path)
    }

    /// Whether `folder` exists (`""` is always the archive root).
    #[must_use]
    pub fn folder_exists(&self, folder: &str) -> bool {
        let folder = normalize_archive_path(folder);
        folder.is_empty()
            || self.children.contains_key(&folder)
            || self.entry(&folder).is_some_and(|entry| entry.is_dir)
    }

    /// Every entry at or below `folder`, for extraction selection helpers.
    #[must_use]
    pub fn all_under(&self, folder: &str) -> Vec<String> {
        let folder = normalize_archive_path(folder);
        if folder.is_empty() {
            return self
                .entries
                .iter()
                .map(|entry| entry.archive_path.clone())
                .collect();
        }
        let prefix = format!("{folder}/");
        self.entries
            .iter()
            .filter(|entry| entry.archive_path == folder || entry.archive_path.starts_with(&prefix))
            .map(|entry| entry.archive_path.clone())
            .collect()
    }

    /// Total unpacked size of all files.
    #[must_use]
    pub fn total_size(&self) -> u64 {
        self.entries
            .iter()
            .filter(|entry| !entry.is_dir)
            .map(|entry| entry.size)
            .sum()
    }

    /// Number of file entries.
    #[must_use]
    pub fn file_count(&self) -> usize {
        self.entries.iter().filter(|entry| !entry.is_dir).count()
    }

    /// Number of folder entries, including synthesized parents.
    #[must_use]
    pub fn folder_count(&self) -> usize {
        self.entries.iter().filter(|entry| entry.is_dir).count()
    }

    /// Number of entries in the virtual tree.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the tree has no entries.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Flat access for tests and summaries.
    #[must_use]
    pub fn entries(&self) -> &[ArchiveEntry] {
        &self.entries
    }
}

/// Normalizes a path inside an archive: forward slashes, no `.`/`..`
/// components, no leading or trailing slash.
#[must_use]
pub fn normalize_archive_path(raw: &str) -> String {
    let replaced = raw.replace('\\', "/");
    let mut parts: Vec<&str> = Vec::new();
    for part in replaced.split('/') {
        match part {
            "" | "." => continue,
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    parts.join("/")
}

/// Parent folder of a normalized archive path (`""` for root children).
#[must_use]
pub fn parent_of(path: &str) -> &str {
    match path.trim_end_matches('/').rsplit_once('/') {
        Some((parent, _)) => parent,
        None => "",
    }
}

/// Joins one child name to a folder path, normalizing both.
#[must_use]
pub fn join_archive_path(folder: &str, name: &str) -> String {
    let folder = normalize_archive_path(folder);
    let name = normalize_archive_path(name);
    if folder.is_empty() {
        name
    } else if name.is_empty() {
        folder
    } else {
        format!("{folder}/{name}")
    }
}

/// Summary statistics for an archive, computed purely from its entry list.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ArchiveStats {
    pub total_files: usize,
    pub total_folders: usize,
    pub uncompressed_bytes: u64,
    pub packed_bytes: u64,
    /// Percentage of uncompressed bytes saved by compression, clamped to
    /// `0.0..=100.0`. Unknown/zero inputs report `0.0`.
    pub compression_ratio_percent: f64,
}

impl ArchiveStats {
    /// Computes stats from the entries of a virtual archive tree.
    #[must_use]
    pub fn from_tree(tree: &ArchiveTree) -> Self {
        Self::from_entries(tree.entries())
    }

    /// Computes stats from a flat entry slice. Directories contribute to the
    /// folder count but never to byte totals.
    #[must_use]
    pub fn from_entries(entries: &[ArchiveEntry]) -> Self {
        let mut total_files = 0usize;
        let mut total_folders = 0usize;
        let mut uncompressed_bytes = 0u64;
        let mut packed_bytes = 0u64;
        for entry in entries {
            if entry.is_dir {
                total_folders += 1;
            } else {
                total_files += 1;
                uncompressed_bytes = uncompressed_bytes.saturating_add(entry.size);
                packed_bytes = packed_bytes.saturating_add(entry.packed_size);
            }
        }
        Self {
            total_files,
            total_folders,
            uncompressed_bytes,
            packed_bytes,
            compression_ratio_percent: compression_ratio_percent(uncompressed_bytes, packed_bytes),
        }
    }
}

/// Percentage of bytes saved by compression. Missing size information (either
/// side zero) yields `0.0`, as does incompressible data where packed bytes
/// exceed the original size.
#[must_use]
pub fn compression_ratio_percent(uncompressed_bytes: u64, packed_bytes: u64) -> f64 {
    if uncompressed_bytes == 0 || packed_bytes == 0 {
        return 0.0;
    }
    let saved = 1.0 - (packed_bytes as f64 / uncompressed_bytes as f64);
    (saved * 100.0).clamp(0.0, 100.0)
}

/// Recursively searches the whole archive tree for entries whose basename or
/// archive path contains `query`, case-insensitively. Folders sort before
/// files, then by name.
#[must_use]
pub fn search_entries(tree: &ArchiveTree, query: &str) -> Vec<ArchiveEntry> {
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        return Vec::new();
    }
    let mut matches: Vec<ArchiveEntry> = tree
        .entries()
        .iter()
        .filter(|entry| {
            entry.name.to_lowercase().contains(&needle)
                || entry.archive_path.to_lowercase().contains(&needle)
        })
        .cloned()
        .collect();
    matches.sort_by(|left, right| {
        (!left.is_dir)
            .cmp(&(!right.is_dir))
            .then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase()))
            .then_with(|| left.archive_path.cmp(&right.archive_path))
    });
    matches
}

/// Archive display name without its recognized archive suffix.
#[must_use]
pub fn archive_stem(archive: &Path) -> String {
    let name = archive
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    if let Some(format) = ArchiveFormat::detect(archive) {
        let extension = format.extension();
        if name.len() > extension.len()
            && name.to_ascii_lowercase().ends_with(extension)
            && name.is_char_boundary(name.len() - extension.len())
        {
            let stem = name[..name.len() - extension.len()].trim();
            if !stem.is_empty() {
                return stem.to_string();
            }
        }
    }
    Path::new(&name)
        .file_stem()
        .map(|stem| stem.to_string_lossy().trim().to_string())
        .filter(|stem| !stem.is_empty())
        .unwrap_or_else(|| "extracted".to_string())
}

/// Plans a conflict-safe "Extract Here" folder next to `archive`.
///
/// The folder is named after the archive stem; if it already exists, the
/// first free `name (N)` variant is selected so existing files are never
/// overwritten.
#[must_use]
pub fn plan_extract_here<F>(archive: &Path, exists: F) -> PathBuf
where
    F: Fn(&Path) -> bool,
{
    let parent = archive
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let base = archive_stem(archive);
    let first = parent.join(&base);
    if !exists(&first) {
        return first;
    }
    for index in 2u32..=9_999 {
        let candidate = parent.join(format!("{base} ({index})"));
        if !exists(&candidate) {
            return candidate;
        }
    }
    parent.join(format!("{base} (extracted)"))
}

/// Resolves the on-disk destination for the Extract Here quick action,
/// probing the filesystem for existing conflicts.
#[must_use]
pub fn extract_here_destination(archive: &Path) -> PathBuf {
    plan_extract_here(archive, |candidate| candidate.exists())
}

static PREVIEW_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Deterministic preview directory path for a process/sequence pair.
#[must_use]
pub fn preview_directory(pid: u32, sequence: u64) -> PathBuf {
    std::env::temp_dir().join(format!("delima-archive-preview-{pid}-{sequence}"))
}

/// Creates a fresh private preview directory under the system temp directory.
pub fn create_preview_directory() -> std::io::Result<PathBuf> {
    let pid = std::process::id();
    loop {
        let sequence = PREVIEW_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let directory = preview_directory(pid, sequence);
        match std::fs::create_dir(&directory) {
            Ok(()) => return Ok(directory),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
}

/// Removes one preview directory, refusing paths outside the preview naming
/// scheme so a corrupted selection can never delete unrelated data.
pub fn remove_preview_directory(directory: &Path) {
    let is_preview = directory
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with("delima-archive-preview-"));
    if is_preview {
        let _ = std::fs::remove_dir_all(directory);
    }
}

/// Drains and removes every tracked preview directory.
pub fn cleanup_preview_directories(directories: &mut Vec<PathBuf>) {
    for directory in directories.drain(..) {
        remove_preview_directory(&directory);
    }
}

/// Formats a byte count using binary units for status bars and dialogs.
#[must_use]
pub fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if value >= 100.0 {
        format!("{value:.0} {}", UNITS[unit])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// Resolves the output file for the Create Archive dialog.
#[must_use]
pub fn archive_output_path(directory: &Path, name: &str, format: ArchiveFormat) -> PathBuf {
    let trimmed = name.trim();
    let file_name = Path::new(trimmed)
        .file_name()
        .map(|value| value.to_string_lossy().trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "archive".to_string());
    let lower = file_name.to_ascii_lowercase();
    let extension = format.extension();
    let with_extension = if lower.ends_with(extension) {
        file_name
    } else {
        format!("{file_name}{extension}")
    };
    directory.join(with_extension)
}

/// Prepares selected source paths for archiving: resolves relative paths,
/// finds their common parent directory and returns paths relative to it so
/// archives store clean top-level names rather than absolute paths.
pub fn prepare_sources(sources: &[PathBuf]) -> Result<(PathBuf, Vec<PathBuf>), String> {
    if sources.is_empty() {
        return Err("No files or folders selected.".to_string());
    }
    let current = std::env::current_dir().map_err(|error| format!("Current directory: {error}"))?;
    let absolute: Vec<PathBuf> = sources
        .iter()
        .map(|source| {
            let joined = if source.is_absolute() {
                source.clone()
            } else {
                current.join(source)
            };
            joined.canonicalize().unwrap_or(joined)
        })
        .collect();
    let parents: Vec<PathBuf> = absolute
        .iter()
        .map(|source| {
            source
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| PathBuf::from("/"))
        })
        .collect();
    let base = common_ancestor(&parents).unwrap_or_else(|| PathBuf::from("/"));
    let mut relative = Vec::with_capacity(absolute.len());
    for source in &absolute {
        let rel = source.strip_prefix(&base).map_err(|_| {
            format!(
                "`{}` is not inside the common folder `{}`.",
                source.display(),
                base.display()
            )
        })?;
        if rel.as_os_str().is_empty() {
            continue;
        }
        relative.push(rel.to_path_buf());
    }
    if relative.is_empty() {
        return Err("No files or folders selected.".to_string());
    }
    Ok((base, relative))
}

fn common_ancestor(directories: &[PathBuf]) -> Option<PathBuf> {
    let mut iter = directories.iter();
    let first = iter.next()?;
    let mut common: Vec<OsString> = first
        .components()
        .map(|component: Component<'_>| component.as_os_str().to_os_string())
        .collect();
    for directory in iter {
        let next: Vec<OsString> = directory
            .components()
            .map(|component| component.as_os_str().to_os_string())
            .collect();
        let kept = common
            .iter()
            .zip(&next)
            .take_while(|(left, right)| left == right)
            .count();
        common.truncate(kept);
    }
    if common.is_empty() {
        return None;
    }
    let mut path = PathBuf::new();
    for component in common {
        path.push(component);
    }
    Some(path)
}

fn os(value: impl AsRef<OsStr>) -> OsString {
    value.as_ref().to_os_string()
}

fn os_path(path: &Path) -> OsString {
    path.as_os_str().to_os_string()
}

fn option_switch(prefix: &str, value: &Path) -> OsString {
    let mut arg = OsString::from(prefix);
    arg.push(value.as_os_str());
    arg
}

fn seven_zip_password(password: Option<&str>) -> Option<OsString> {
    let password = password.filter(|value| !value.is_empty())?;
    let mut arg = OsString::from("-p");
    arg.push(password);
    Some(arg)
}

fn tool_spec(tool: Tool, program: &Path, args: Vec<OsString>, cwd: Option<PathBuf>) -> CommandSpec {
    CommandSpec {
        tool,
        program: program.to_path_buf(),
        args,
        cwd,
    }
}

fn unsupported_archive(archive: &Path) -> String {
    format!(
        "`{}` is not a supported archive (supported: zip, 7z, tar, tar.gz, tar.xz, tar.zst, tar.bz2, rar).",
        archive.display()
    )
}

fn missing_tools(action: &str, archive: &Path) -> String {
    format!(
        "No archive tool found to {action} `{}` (install 7z, bsdtar, unzip, zip or tar).",
        archive.display()
    )
}

/// Builds the argv for listing `archive`.
///
/// `password` is only passed to tools that accept it; like every command in
/// this module an empty password is treated as absent.
pub fn list_command(
    tools: &Tools,
    archive: &Path,
    password: Option<&str>,
) -> Result<CommandSpec, String> {
    let format = ArchiveFormat::detect(archive).ok_or_else(|| unsupported_archive(archive))?;
    match format {
        ArchiveFormat::SevenZip | ArchiveFormat::Rar => {
            if let Some(program) = &tools.seven_zip {
                let mut args = vec![os("l"), os("-slt"), os("-sccUTF-8")];
                if let Some(switch) = seven_zip_password(password) {
                    args.push(switch);
                }
                args.push(os_path(archive));
                return Ok(tool_spec(Tool::SevenZip, program, args, None));
            }
            if let Some(program) = &tools.bsdtar {
                return Ok(bsdtar_list_spec(program, archive, password));
            }
            Err(missing_tools("list", archive))
        }
        ArchiveFormat::Zip => {
            if let Some(program) = &tools.seven_zip {
                let mut args = vec![os("l"), os("-slt"), os("-sccUTF-8")];
                if let Some(switch) = seven_zip_password(password) {
                    args.push(switch);
                }
                args.push(os_path(archive));
                return Ok(tool_spec(Tool::SevenZip, program, args, None));
            }
            if let Some(program) = &tools.bsdtar {
                return Ok(bsdtar_list_spec(program, archive, password));
            }
            if let Some(program) = &tools.unzip {
                return Ok(tool_spec(
                    Tool::Unzip,
                    program,
                    vec![os("-l"), os_path(archive)],
                    None,
                ));
            }
            Err(missing_tools("list", archive))
        }
        ArchiveFormat::Tar
        | ArchiveFormat::TarGz
        | ArchiveFormat::TarXz
        | ArchiveFormat::TarZst
        | ArchiveFormat::TarBz2 => {
            if let Some(program) = &tools.bsdtar {
                return Ok(bsdtar_list_spec(program, archive, password));
            }
            if let Some(program) = &tools.seven_zip {
                let mut args = vec![os("l"), os("-slt"), os("-sccUTF-8")];
                if let Some(switch) = seven_zip_password(password) {
                    args.push(switch);
                }
                args.push(os_path(archive));
                return Ok(tool_spec(Tool::SevenZip, program, args, None));
            }
            if let Some(program) = &tools.tar {
                return Ok(tool_spec(
                    Tool::Tar,
                    program,
                    vec![os("-tvf"), os_path(archive)],
                    None,
                ));
            }
            Err(missing_tools("list", archive))
        }
    }
}

fn bsdtar_list_spec(program: &Path, archive: &Path, password: Option<&str>) -> CommandSpec {
    let mut args = Vec::new();
    if let Some(password) = password.filter(|value| !value.is_empty()) {
        args.push(os("--passphrase"));
        args.push(os(password));
    }
    args.push(os("-tvf"));
    args.push(os_path(archive));
    tool_spec(Tool::Bsdtar, program, args, None)
}

/// Builds the argv for extracting `archive` into `destination`.
///
/// `selection` contains normalized archive paths; an empty slice extracts the
/// full archive.
pub fn extract_command(
    tools: &Tools,
    archive: &Path,
    destination: &Path,
    selection: &[String],
    password: Option<&str>,
) -> Result<CommandSpec, String> {
    let format = ArchiveFormat::detect(archive).ok_or_else(|| unsupported_archive(archive))?;
    match format {
        ArchiveFormat::SevenZip | ArchiveFormat::Rar => {
            if let Some(program) = &tools.seven_zip {
                return Ok(seven_zip_extract_spec(
                    program,
                    archive,
                    destination,
                    selection,
                    password,
                ));
            }
            if let Some(program) = &tools.bsdtar {
                return Ok(bsdtar_extract_spec(
                    program,
                    archive,
                    destination,
                    selection,
                    password,
                ));
            }
            Err(missing_tools("extract", archive))
        }
        ArchiveFormat::Zip => {
            if let Some(program) = &tools.seven_zip {
                return Ok(seven_zip_extract_spec(
                    program,
                    archive,
                    destination,
                    selection,
                    password,
                ));
            }
            if let Some(program) = &tools.bsdtar {
                return Ok(bsdtar_extract_spec(
                    program,
                    archive,
                    destination,
                    selection,
                    password,
                ));
            }
            if let Some(program) = &tools.unzip {
                let mut args = vec![os("-o"), os("-d"), os_path(destination)];
                if let Some(password) = password.filter(|value| !value.is_empty()) {
                    args.push(os("-P"));
                    args.push(os(password));
                }
                args.push(os_path(archive));
                for entry in selection {
                    args.push(os(entry));
                }
                return Ok(tool_spec(Tool::Unzip, program, args, None));
            }
            Err(missing_tools("extract", archive))
        }
        ArchiveFormat::Tar
        | ArchiveFormat::TarGz
        | ArchiveFormat::TarXz
        | ArchiveFormat::TarZst
        | ArchiveFormat::TarBz2 => {
            if let Some(program) = &tools.bsdtar {
                return Ok(bsdtar_extract_spec(
                    program,
                    archive,
                    destination,
                    selection,
                    password,
                ));
            }
            if let Some(program) = &tools.seven_zip {
                return Ok(seven_zip_extract_spec(
                    program,
                    archive,
                    destination,
                    selection,
                    password,
                ));
            }
            if let Some(program) = &tools.tar {
                let mut args = Vec::new();
                match format {
                    ArchiveFormat::TarGz => args.push(os("-xzf")),
                    ArchiveFormat::TarXz => args.push(os("-xJf")),
                    ArchiveFormat::TarBz2 => args.push(os("-xjf")),
                    ArchiveFormat::TarZst => {
                        args.push(os("--zstd"));
                        args.push(os("-xf"));
                    }
                    _ => args.push(os("-xf")),
                }
                args.push(os_path(archive));
                args.push(os("-C"));
                args.push(os_path(destination));
                for entry in selection {
                    args.push(os(entry));
                }
                return Ok(tool_spec(Tool::Tar, program, args, None));
            }
            Err(missing_tools("extract", archive))
        }
    }
}

fn seven_zip_extract_spec(
    program: &Path,
    archive: &Path,
    destination: &Path,
    selection: &[String],
    password: Option<&str>,
) -> CommandSpec {
    let mut args = vec![
        os("x"),
        os("-y"),
        option_switch("-o", destination),
        os("-sccUTF-8"),
    ];
    if let Some(switch) = seven_zip_password(password) {
        args.push(switch);
    }
    args.push(os_path(archive));
    for entry in selection {
        args.push(os(entry));
    }
    tool_spec(Tool::SevenZip, program, args, None)
}

fn bsdtar_extract_spec(
    program: &Path,
    archive: &Path,
    destination: &Path,
    selection: &[String],
    password: Option<&str>,
) -> CommandSpec {
    let mut args = Vec::new();
    if let Some(password) = password.filter(|value| !value.is_empty()) {
        args.push(os("--passphrase"));
        args.push(os(password));
    }
    args.push(os("-xf"));
    args.push(os_path(archive));
    args.push(os("-C"));
    args.push(os_path(destination));
    for entry in selection {
        args.push(os(entry));
    }
    tool_spec(Tool::Bsdtar, program, args, None)
}

/// Builds the argv for creating (or updating) an archive.
///
/// `sources` are relative to `cwd`; `archive` is expected to be absolute (or
/// otherwise valid from `cwd`).
pub fn create_command(
    tools: &Tools,
    format: ArchiveFormat,
    archive: &Path,
    sources: &[PathBuf],
    cwd: &Path,
    password: Option<&str>,
) -> Result<CommandSpec, String> {
    if sources.is_empty() {
        return Err("No files or folders selected.".to_string());
    }
    if !format.can_create() {
        return Err(format!(
            "Creating {} archives is not supported.",
            format.label()
        ));
    }
    let password = password.filter(|value| !value.is_empty());
    match format {
        ArchiveFormat::SevenZip => {
            let program = tools.seven_zip.as_ref().ok_or_else(|| {
                "7z is required to create .7z archives (install 7zip or p7zip).".to_string()
            })?;
            let mut args = vec![os("a"), os("-t7z"), os("-y"), os("-bd")];
            if let Some(password) = password {
                let mut switch = OsString::from("-p");
                switch.push(password);
                args.push(switch);
                args.push(os("-mhe=on"));
            }
            args.push(os_path(archive));
            for source in sources {
                args.push(os_path(source));
            }
            Ok(tool_spec(
                Tool::SevenZip,
                program,
                args,
                Some(cwd.to_path_buf()),
            ))
        }
        ArchiveFormat::Zip => {
            if let Some(program) = &tools.zip {
                let mut args = vec![os("-r")];
                if let Some(password) = password {
                    args.push(os("-P"));
                    args.push(os(password));
                }
                args.push(os_path(archive));
                for source in sources {
                    args.push(os_path(source));
                }
                return Ok(tool_spec(Tool::Zip, program, args, Some(cwd.to_path_buf())));
            }
            if let Some(program) = &tools.seven_zip {
                let mut args = vec![os("a"), os("-tzip"), os("-y"), os("-bd")];
                if let Some(password) = password {
                    let mut switch = OsString::from("-p");
                    switch.push(password);
                    args.push(switch);
                }
                args.push(os_path(archive));
                for source in sources {
                    args.push(os_path(source));
                }
                return Ok(tool_spec(
                    Tool::SevenZip,
                    program,
                    args,
                    Some(cwd.to_path_buf()),
                ));
            }
            Err("zip or 7z is required to create .zip archives (install zip or 7zip).".to_string())
        }
        ArchiveFormat::Tar
        | ArchiveFormat::TarGz
        | ArchiveFormat::TarXz
        | ArchiveFormat::TarZst
        | ArchiveFormat::TarBz2 => {
            let (program, tool) = if let Some(program) = &tools.tar {
                (program, Tool::Tar)
            } else if let Some(program) = &tools.bsdtar {
                (program, Tool::Bsdtar)
            } else {
                return Err(
                    "tar or bsdtar is required to create tar archives (install tar).".to_string(),
                );
            };
            let mut args = Vec::new();
            match format {
                ArchiveFormat::TarGz => args.push(os("-czf")),
                ArchiveFormat::TarXz => args.push(os("-cJf")),
                ArchiveFormat::TarBz2 => args.push(os("-cjf")),
                ArchiveFormat::TarZst => {
                    args.push(os("--zstd"));
                    args.push(os("-cf"));
                }
                _ => args.push(os("-cf")),
            }
            args.push(os_path(archive));
            for source in sources {
                args.push(os_path(source));
            }
            Ok(tool_spec(tool, program, args, Some(cwd.to_path_buf())))
        }
        _ => Err(format!(
            "Creating {} archives is not supported.",
            format.label()
        )),
    }
}

/// Builds the argv for adding files to an existing mutable archive.
pub fn add_command(
    tools: &Tools,
    format: ArchiveFormat,
    archive: &Path,
    sources: &[PathBuf],
    cwd: &Path,
    password: Option<&str>,
) -> Result<CommandSpec, String> {
    if !format.can_modify() {
        return Err(format!(
            "{} archives cannot be modified in place (only .zip and .7z).",
            format.label()
        ));
    }
    create_command(tools, format, archive, sources, cwd, password)
}

/// Builds the argv for testing an archive's integrity.
pub fn test_command(
    tools: &Tools,
    archive: &Path,
    password: Option<&str>,
) -> Result<CommandSpec, String> {
    let format = ArchiveFormat::detect(archive).ok_or_else(|| unsupported_archive(archive))?;
    if let Some(program) = &tools.seven_zip {
        let mut args = vec![os("t"), os("-sccUTF-8")];
        if let Some(switch) = seven_zip_password(password) {
            args.push(switch);
        }
        args.push(os_path(archive));
        return Ok(tool_spec(Tool::SevenZip, program, args, None));
    }
    match format {
        ArchiveFormat::Zip => {
            if let Some(program) = &tools.unzip {
                let mut args = Vec::new();
                if let Some(password) = password.filter(|value| !value.is_empty()) {
                    args.push(os("-P"));
                    args.push(os(password));
                }
                args.push(os("-t"));
                args.push(os_path(archive));
                return Ok(tool_spec(Tool::Unzip, program, args, None));
            }
            if let Some(program) = &tools.bsdtar {
                return Ok(bsdtar_list_spec(program, archive, password));
            }
            Err(missing_tools("test", archive))
        }
        ArchiveFormat::Tar
        | ArchiveFormat::TarGz
        | ArchiveFormat::TarXz
        | ArchiveFormat::TarZst
        | ArchiveFormat::TarBz2 => {
            if let Some(program) = &tools.bsdtar {
                return Ok(bsdtar_list_spec(program, archive, password));
            }
            if let Some(program) = &tools.tar {
                let mut args = Vec::new();
                match format {
                    ArchiveFormat::TarGz => args.push(os("-tzf")),
                    ArchiveFormat::TarXz => args.push(os("-tJf")),
                    ArchiveFormat::TarBz2 => args.push(os("-tjf")),
                    ArchiveFormat::TarZst => {
                        args.push(os("--zstd"));
                        args.push(os("-tf"));
                    }
                    _ => args.push(os("-tf")),
                }
                args.push(os_path(archive));
                return Ok(tool_spec(Tool::Tar, program, args, None));
            }
            Err(missing_tools("test", archive))
        }
        ArchiveFormat::SevenZip | ArchiveFormat::Rar => {
            if let Some(program) = &tools.bsdtar {
                return Ok(bsdtar_list_spec(program, archive, password));
            }
            Err(missing_tools("test", archive))
        }
    }
}

/// Builds the argv for deleting entries from a mutable archive.
pub fn delete_command(
    tools: &Tools,
    archive: &Path,
    entries: &[String],
    password: Option<&str>,
) -> Result<CommandSpec, String> {
    let format = ArchiveFormat::detect(archive).ok_or_else(|| unsupported_archive(archive))?;
    if !format.can_modify() {
        return Err(format!(
            "{} archives cannot be modified in place (only .zip and .7z).",
            format.label()
        ));
    }
    if entries.is_empty() {
        return Err("No entries selected for deletion.".to_string());
    }
    if let Some(program) = &tools.seven_zip {
        let mut args = vec![os("d"), os("-y")];
        if let Some(switch) = seven_zip_password(password) {
            args.push(switch);
        }
        args.push(os_path(archive));
        for entry in entries {
            args.push(os(entry));
        }
        return Ok(tool_spec(Tool::SevenZip, program, args, None));
    }
    if let Some(program) = &tools.zip {
        let mut args = Vec::new();
        if let Some(password) = password.filter(|value| !value.is_empty()) {
            args.push(os("-P"));
            args.push(os(password));
        }
        args.push(os("-d"));
        args.push(os_path(archive));
        for entry in entries {
            args.push(os(entry));
        }
        return Ok(tool_spec(Tool::Zip, program, args, None));
    }
    Err(missing_tools("modify", archive))
}

/// Splits `line` into `count` leading whitespace-separated fields and the
/// remaining text (preserving spaces in file names).
fn split_leading_fields(line: &str, count: usize) -> Option<(Vec<&str>, &str)> {
    let bytes = line.as_bytes();
    let mut fields = Vec::with_capacity(count);
    let mut index = 0;
    while fields.len() < count {
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        if index >= bytes.len() {
            return None;
        }
        let start = index;
        while index < bytes.len() && !bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        fields.push(&line[start..index]);
    }
    while index < bytes.len() && bytes[index].is_ascii_whitespace() {
        index += 1;
    }
    if index >= bytes.len() {
        return None;
    }
    Some((fields, &line[index..]))
}

fn mode_is_archive_entry(mode: &str) -> bool {
    mode.len() >= 10
        && matches!(
            mode.as_bytes()[0],
            b'-' | b'd' | b'l' | b'b' | b'c' | b'p' | b's'
        )
}

fn entry_from_tar_line(line: &str) -> Option<ArchiveEntry> {
    let line = line.trim_end();
    if line.is_empty() {
        return None;
    }
    // bsdtar: mode links owner group size month day time name...
    // GNU tar: mode owner/group size date time name...
    let bsdtar = split_leading_fields(line, 8)
        .filter(|(fields, _)| fields[1].parse::<u64>().is_ok() && fields[4].parse::<u64>().is_ok());
    let (fields, raw_name, gnu_layout) = match bsdtar {
        Some((fields, rest)) => (fields, rest, false),
        None => {
            let (fields, rest) = split_leading_fields(line, 5)?;
            if fields[2].parse::<u64>().is_err() {
                return None;
            }
            (fields, rest, true)
        }
    };
    let mode = fields[0];
    if !mode_is_archive_entry(mode) {
        return None;
    }
    let (size, modified) = if gnu_layout {
        (
            fields[2].parse::<u64>().unwrap_or(0),
            format!("{} {}", fields[3], fields[4]),
        )
    } else {
        (
            fields[4].parse::<u64>().unwrap_or(0),
            format!("{} {} {}", fields[5], fields[6], fields[7]),
        )
    };
    let mut name = raw_name.trim_end();
    if mode.starts_with('l') {
        if let Some((target, _)) = name.split_once(" -> ") {
            name = target;
        }
    }
    let is_dir = mode.starts_with('d') || name.ends_with('/');
    let archive_path = normalize_archive_path(name);
    if archive_path.is_empty() {
        return None;
    }
    Some(ArchiveEntry {
        name: archive_path
            .rsplit('/')
            .next()
            .unwrap_or(&archive_path)
            .to_string(),
        archive_path,
        is_dir,
        size,
        packed_size: 0,
        modified,
        encrypted: false,
    })
}

/// Parses the `-tvf` output of `bsdtar` (and the similar GNU `tar` format).
#[must_use]
pub fn parse_bsdtar_listing(output: &str) -> Vec<ArchiveEntry> {
    output.lines().filter_map(entry_from_tar_line).collect()
}

/// Parses the `l -slt` output of `7z`.
#[must_use]
pub fn parse_7z_slt(output: &str) -> Vec<ArchiveEntry> {
    #[derive(Default)]
    struct Block {
        path: Option<String>,
        folder: bool,
        attributes: String,
        size: u64,
        packed_size: u64,
        modified: String,
        encrypted: bool,
    }
    impl Block {
        fn reset(&mut self) {
            self.path = None;
            self.folder = false;
            self.attributes.clear();
            self.size = 0;
            self.packed_size = 0;
            self.modified.clear();
            self.encrypted = false;
        }
    }
    fn flush(block: &mut Block, entries: &mut Vec<ArchiveEntry>) {
        if let Some(raw_path) = block.path.take() {
            let trailing_dir = raw_path.ends_with('/') || raw_path.ends_with('\\');
            let archive_path = normalize_archive_path(&raw_path);
            if !archive_path.is_empty() {
                let is_dir =
                    block.folder || trailing_dir || block.attributes.trim_start().starts_with('D');
                entries.push(ArchiveEntry {
                    name: archive_path
                        .rsplit('/')
                        .next()
                        .unwrap_or(&archive_path)
                        .to_string(),
                    archive_path,
                    is_dir,
                    size: block.size,
                    packed_size: block.packed_size,
                    modified: std::mem::take(&mut block.modified),
                    encrypted: block.encrypted,
                });
            }
        }
        block.reset();
    }

    let mut entries = Vec::new();
    let mut block = Block::default();
    let mut in_entries = false;
    for line in output.lines() {
        let trimmed = line.trim();
        if !in_entries {
            if trimmed.len() >= 5 && trimmed.bytes().all(|byte| byte == b'-') {
                in_entries = true;
            }
            continue;
        }
        if trimmed.is_empty() {
            flush(&mut block, &mut entries);
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim();
        if key == "Path" && block.path.is_some() {
            flush(&mut block, &mut entries);
        }
        match key {
            "Path" => block.path = Some(value.to_string()),
            "Folder" => block.folder = value == "+",
            "Attributes" => block.attributes = value.to_string(),
            "Size" => block.size = value.parse::<u64>().unwrap_or(0),
            "Packed Size" => block.packed_size = value.parse::<u64>().unwrap_or(0),
            "Modified" => block.modified = value.to_string(),
            "Encrypted" => block.encrypted = value == "+",
            _ => {}
        }
    }
    flush(&mut block, &mut entries);
    entries
}

/// Parses `unzip -l` output (used only when neither `7z` nor `bsdtar` exists).
#[must_use]
pub fn parse_unzip_listing(output: &str) -> Vec<ArchiveEntry> {
    let mut entries = Vec::new();
    for line in output.lines() {
        let Some((fields, raw_name)) = split_leading_fields(line, 3) else {
            continue;
        };
        let Ok(size) = fields[0].parse::<u64>() else {
            continue;
        };
        if fields[1].len() < 8 || !fields[1].contains('-') {
            continue;
        }
        let is_dir = raw_name.trim_end().ends_with('/');
        let archive_path = normalize_archive_path(raw_name);
        if archive_path.is_empty() {
            continue;
        }
        entries.push(ArchiveEntry {
            name: archive_path
                .rsplit('/')
                .next()
                .unwrap_or(&archive_path)
                .to_string(),
            archive_path,
            is_dir,
            size,
            packed_size: 0,
            modified: format!("{} {}", fields[1], fields[2]),
            encrypted: false,
        });
    }
    entries
}

/// Dispatches listing output to the parser matching the tool that produced it.
#[must_use]
pub fn parse_listing(tool: Tool, output: &str) -> Vec<ArchiveEntry> {
    match tool {
        Tool::SevenZip => parse_7z_slt(output),
        Tool::Unzip => parse_unzip_listing(output),
        Tool::Bsdtar | Tool::Tar | Tool::Zip => parse_bsdtar_listing(output),
    }
}

/// Lowercases an error message and tests whether the tool is asking for or
/// rejecting a password.
#[must_use]
pub fn requires_password(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    [
        "wrong password",
        "incorrect password",
        "enter password",
        "cannot open encrypted",
        "encrypted archive",
        "password is required",
        "need password",
        "passphrase",
        "password was incorrect",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// Picks the most useful error sentence out of a failed command result.
#[must_use]
pub fn command_error(spec: &CommandSpec, output: &CommandOutput) -> String {
    let stderr = output.stderr.trim();
    if !stderr.is_empty() {
        return stderr.to_string();
    }
    let flagged: Vec<&str> = output
        .stdout
        .lines()
        .map(str::trim)
        .filter(|line| {
            line.starts_with("ERROR")
                || line.contains("Error")
                || line.starts_with("Cannot open")
                || line.starts_with("Can't open")
                || line.starts_with("Enter password")
        })
        .collect();
    if !flagged.is_empty() {
        return flagged.join("\n");
    }
    format!(
        "{} exited with status {}",
        spec.tool.program_name(),
        output.status
    )
}

fn bytes_to_string(bytes: Option<glib::Bytes>) -> String {
    let Some(bytes) = bytes else {
        return String::new();
    };
    let data: &[u8] = bytes.as_ref();
    String::from_utf8_lossy(data).into_owned()
}

/// Runs a command asynchronously through `gio::Subprocess`.
///
/// The child's stdin is an empty pipe that is closed immediately, so tools
/// that would otherwise print "Enter password:" or ask to overwrite fail fast
/// instead of hanging on the GUI process's terminal.
pub async fn run_command(spec: CommandSpec) -> Result<CommandOutput, String> {
    let flags = gio::SubprocessFlags::STDIN_PIPE
        | gio::SubprocessFlags::STDOUT_PIPE
        | gio::SubprocessFlags::STDERR_PIPE;
    let launcher = gio::SubprocessLauncher::new(flags);
    if let Some(cwd) = &spec.cwd {
        launcher.set_cwd(cwd);
    }
    let argv = spec.argv();
    let process = launcher
        .spawn(&argv)
        .map_err(|error| format!("Could not start `{}`: {error}", spec.program.display()))?;
    let empty = glib::Bytes::from_static(b"");
    let (stdout, stderr) = process
        .communicate_future(Some(&empty))
        .await
        .map_err(|error| format!("`{}`: {error}", spec.program.display()))?;
    Ok(CommandOutput {
        success: process.is_successful(),
        status: process.exit_status(),
        stdout: bytes_to_string(stdout),
        stderr: bytes_to_string(stderr),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tools(seven_zip: bool, bsdtar: bool, unzip: bool, zip: bool, tar: bool) -> Tools {
        let path =
            |enabled: bool, name: &str| enabled.then(|| PathBuf::from(format!("/tools/{name}")));
        Tools {
            seven_zip: path(seven_zip, "7z"),
            bsdtar: path(bsdtar, "bsdtar"),
            unzip: path(unzip, "unzip"),
            zip: path(zip, "zip"),
            tar: path(tar, "tar"),
        }
    }

    #[test]
    fn detects_every_supported_format_and_alias() {
        let cases = [
            ("/tmp/a.zip", ArchiveFormat::Zip),
            ("/tmp/a.ZIP", ArchiveFormat::Zip),
            ("/tmp/a.7z", ArchiveFormat::SevenZip),
            ("/tmp/a.tar", ArchiveFormat::Tar),
            ("/tmp/a.tar.gz", ArchiveFormat::TarGz),
            ("/tmp/a.tgz", ArchiveFormat::TarGz),
            ("/tmp/a.tar.xz", ArchiveFormat::TarXz),
            ("/tmp/a.txz", ArchiveFormat::TarXz),
            ("/tmp/a.tar.zst", ArchiveFormat::TarZst),
            ("/tmp/a.tzst", ArchiveFormat::TarZst),
            ("/tmp/a.tar.bz2", ArchiveFormat::TarBz2),
            ("/tmp/a.TAR.GZ", ArchiveFormat::TarGz),
            ("/tmp/a.rar", ArchiveFormat::Rar),
        ];
        for (path, expected) in cases {
            assert_eq!(
                ArchiveFormat::detect(Path::new(path)),
                Some(expected),
                "{path}"
            );
        }
        assert_eq!(ArchiveFormat::detect(Path::new("/tmp/a.txt")), None);
        assert_eq!(ArchiveFormat::detect(Path::new("/tmp/.zip")), None);
    }

    #[test]
    fn format_capabilities_match_the_backend() {
        assert!(ArchiveFormat::Zip.can_modify());
        assert!(ArchiveFormat::SevenZip.can_modify());
        assert!(!ArchiveFormat::TarGz.can_modify());
        assert!(!ArchiveFormat::Rar.can_modify());
        assert!(ArchiveFormat::TarZst.can_create());
        assert!(!ArchiveFormat::Rar.can_create());
        assert!(ArchiveFormat::Zip.supports_password());
        assert!(!ArchiveFormat::TarXz.supports_password());
        assert_eq!(ArchiveFormat::CREATE_FORMATS.len(), 5);
    }

    #[test]
    fn parses_7z_slt_zip_listing() {
        let sample = r#"
7-Zip 26.06 (x64) : Copyright (c) 1999-2026 Igor Pavlov : 2026-11-06

Listing archive: /tmp/t.zip

--
Path = /tmp/t.zip
Type = zip
Physical Size = 459

----------
Path = a.txt
Folder = -
Size = 6
Packed Size = 6
Modified = 2026-12-16 06:47:35
Attributes =  -rw-r--r--
Encrypted = -

Path = sub
Folder = +
Size = 0
Packed Size = 0
Modified = 2026-12-16 06:47:35
Attributes = D drwxr-xr-x
Encrypted = -

Path = sub/secret.txt
Folder = -
Size = 11
Packed Size = 23
Modified = 2026-12-16 06:47:35
Attributes =  -rw-r--r--
Encrypted = +
"#;
        let entries = parse_7z_slt(sample);
        assert_eq!(entries.len(), 3);
        assert_eq!(
            entries[0],
            ArchiveEntry {
                name: "a.txt".to_string(),
                archive_path: "a.txt".to_string(),
                is_dir: false,
                size: 6,
                packed_size: 6,
                modified: "2026-12-16 06:47:35".to_string(),
                encrypted: false,
            }
        );
        assert!(entries[1].is_dir);
        assert_eq!(entries[1].name, "sub");
        assert!(!entries[2].is_dir);
        assert_eq!(entries[2].archive_path, "sub/secret.txt");
        assert!(entries[2].encrypted);
        assert_eq!(entries[2].packed_size, 23);
    }

    #[test]
    fn parses_7z_slt_variant_without_folder_key() {
        // 7z's own archive format omits `Folder =`; folder-ness comes from
        // `Attributes = D...` and paths in tar listings use `./` prefixes.
        let sample = r#"
----------
Path = sub
Size = 0
Packed Size = 0
Modified = 2026-12-16 06:47:35.0677548
Attributes = D drwxr-xr-x
CRC = 
Encrypted = -

Path = ./sub/file name.txt
Size = 11
Packed Size = 
Modified = 2026-12-16 06:47:35
Attributes = A -rw-r--r--
Encrypted = -
"#;
        let entries = parse_7z_slt(sample);
        assert_eq!(entries.len(), 2);
        assert!(entries[0].is_dir);
        assert_eq!(entries[1].archive_path, "sub/file name.txt");
        assert_eq!(entries[1].name, "file name.txt");
        assert_eq!(entries[1].packed_size, 0);
        assert_eq!(entries[1].modified, "2026-12-16 06:47:35");
    }

    #[test]
    fn parses_bsdtar_listing() {
        let sample = "drwxr-xr-x  0 user group    0 Dec 16 06:47 ./\n\
-rw-r--r--  1 user group    6 Dec 16 06:47 ./a.txt\n\
drwxr-xr-x  0 user group    0 Dec 16 06:47 ./sub/\n\
-rw-r--r--  1 user group   11 Dec 16 06:47 ./sub/b.txt\n\
lrwxrwxrwx  1 user group    5 Jan  2 2025 ./link -> a.txt\n";
        let entries = parse_bsdtar_listing(sample);
        assert_eq!(entries.len(), 4);
        assert_eq!(entries[0].name, "a.txt");
        assert_eq!(entries[0].size, 6);
        assert_eq!(entries[0].modified, "Dec 16 06:47");
        assert!(entries[1].is_dir);
        assert_eq!(entries[1].archive_path, "sub");
        assert_eq!(entries[2].archive_path, "sub/b.txt");
        assert_eq!(entries[2].size, 11);
        assert_eq!(entries[3].name, "link");
        assert!(!entries[3].is_dir);
    }

    #[test]
    fn parses_gnu_tar_listing_fallback() {
        let sample = "drwxr-xr-x user/group 0 2026-12-16 06:47 ./\n\
-rw-r--r-- user/group 6 2026-12-16 06:47 ./a.txt\n\
-rw-r--r-- user/group 11 2026-12-16 06:47 ./sub/b file.txt\n";
        let entries = parse_bsdtar_listing(sample);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name, "a.txt");
        assert_eq!(entries[0].size, 6);
        assert_eq!(entries[0].modified, "2026-12-16 06:47");
        assert_eq!(entries[1].archive_path, "sub/b file.txt");
        assert_eq!(entries[1].name, "b file.txt");
    }

    #[test]
    fn parses_unzip_listing() {
        let sample = "Archive:  t.zip\n\
  Length      Date    Time    Name\n\
---------  ---------- -----   ----\n\
        6  2026-12-16 06:47   a.txt\n\
        0  2026-12-16 06:47   sub/\n\
       11  2026-12-16 06:47   sub/b.txt\n\
---------                     -------\n\
       17                     3 files\n";
        let entries = parse_unzip_listing(sample);
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].name, "a.txt");
        assert_eq!(entries[0].size, 6);
        assert!(entries[1].is_dir);
        assert_eq!(entries[2].archive_path, "sub/b.txt");
    }

    #[test]
    fn builds_virtual_folder_tree_and_navigates_it() {
        let entries = vec![
            ArchiveEntry {
                name: "a.txt".into(),
                archive_path: "a.txt".into(),
                is_dir: false,
                size: 6,
                packed_size: 6,
                modified: "2026-12-16 06:47:35".into(),
                encrypted: false,
            },
            ArchiveEntry {
                name: "c.txt".into(),
                archive_path: "sub/deep/c.txt".into(),
                is_dir: false,
                size: 3,
                packed_size: 4,
                modified: String::new(),
                encrypted: false,
            },
            ArchiveEntry {
                name: "b.txt".into(),
                archive_path: "./sub/b.txt".into(),
                is_dir: false,
                size: 11,
                packed_size: 11,
                modified: String::new(),
                encrypted: true,
            },
        ];
        let tree = ArchiveTree::from_entries(entries);
        assert!(tree.folder_exists(""));
        assert!(tree.folder_exists("sub"));
        assert!(tree.folder_exists("sub/deep"));
        assert!(!tree.folder_exists("missing"));
        assert_eq!(tree.file_count(), 3);
        assert_eq!(tree.folder_count(), 2);
        assert_eq!(tree.total_size(), 20);
        assert!(tree.entry("sub").is_some_and(|entry| entry.is_dir));
        assert_eq!(
            tree.entry("sub/b.txt").map(|entry| entry.name.as_str()),
            Some("b.txt")
        );

        let root = tree.children("");
        let root_names: Vec<&str> = root.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(root_names, vec!["sub", "a.txt"]);
        let sub = tree.children("sub");
        let sub_names: Vec<&str> = sub.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(sub_names, vec!["deep", "b.txt"]);
        let deep = tree.children("sub/deep");
        assert_eq!(deep.len(), 1);
        assert_eq!(deep[0].name, "c.txt");
        assert_eq!(tree.children("missing").len(), 0);

        assert_eq!(
            tree.all_under("sub"),
            vec![
                "sub".to_string(),
                "sub/b.txt".to_string(),
                "sub/deep".to_string(),
                "sub/deep/c.txt".to_string(),
            ]
        );
        assert_eq!(parent_of("sub/deep/c.txt"), "sub/deep");
        assert_eq!(parent_of("a.txt"), "");
        assert_eq!(join_archive_path("sub", "x.txt"), "sub/x.txt");
        assert_eq!(join_archive_path("", "x.txt"), "x.txt");
        assert_eq!(normalize_archive_path("/./a/../b.txt/"), "b.txt");
    }

    #[test]
    fn tree_synthesizes_empty_folders_and_dedupes() {
        let entries = vec![
            ArchiveEntry {
                name: "empty".into(),
                archive_path: "empty".into(),
                is_dir: true,
                size: 0,
                packed_size: 0,
                modified: String::new(),
                encrypted: false,
            },
            ArchiveEntry {
                name: "dup".into(),
                archive_path: "dir/dup.txt".into(),
                is_dir: false,
                size: 5,
                packed_size: 5,
                modified: String::new(),
                encrypted: false,
            },
            ArchiveEntry {
                name: "dup".into(),
                archive_path: "dir/dup.txt".into(),
                is_dir: false,
                size: 0,
                packed_size: 0,
                modified: String::new(),
                encrypted: false,
            },
        ];
        let tree = ArchiveTree::from_entries(entries);
        assert!(tree.folder_exists("empty"));
        assert_eq!(tree.children("empty").len(), 0);
        assert_eq!(tree.entry("dir/dup.txt").map(|entry| entry.size), Some(5));
        assert_eq!(tree.len(), 3);
    }

    #[test]
    fn archive_output_path_appends_only_missing_extensions() {
        let dir = Path::new("/tmp/out");
        assert_eq!(
            archive_output_path(dir, "backup", ArchiveFormat::Zip),
            PathBuf::from("/tmp/out/backup.zip")
        );
        assert_eq!(
            archive_output_path(dir, "backup.zip", ArchiveFormat::Zip),
            PathBuf::from("/tmp/out/backup.zip")
        );
        assert_eq!(
            archive_output_path(dir, "backup.ZIP", ArchiveFormat::Zip),
            PathBuf::from("/tmp/out/backup.ZIP")
        );
        assert_eq!(
            archive_output_path(dir, "backup.tar.zst", ArchiveFormat::TarZst),
            PathBuf::from("/tmp/out/backup.tar.zst")
        );
        assert_eq!(
            archive_output_path(dir, "  ", ArchiveFormat::TarGz),
            PathBuf::from("/tmp/out/archive.tar.gz")
        );
        assert_eq!(
            archive_output_path(dir, "nested/thing", ArchiveFormat::SevenZip),
            PathBuf::from("/tmp/out/thing.7z")
        );
    }

    #[test]
    fn prepares_sources_relative_to_common_parent() {
        let (cwd, relative) = prepare_sources(&[
            PathBuf::from("/tmp/archive-src/one.txt"),
            PathBuf::from("/tmp/archive-src/two.txt"),
        ])
        .expect("sources");
        assert_eq!(cwd, PathBuf::from("/tmp/archive-src"));
        assert_eq!(
            relative,
            vec![PathBuf::from("one.txt"), PathBuf::from("two.txt")]
        );

        let (cwd, relative) =
            prepare_sources(&[PathBuf::from("/tmp/archive-src/folder")]).expect("sources");
        assert_eq!(cwd, PathBuf::from("/tmp/archive-src"));
        assert_eq!(relative, vec![PathBuf::from("folder")]);

        let (cwd, relative) = prepare_sources(&[
            PathBuf::from("/tmp/archive-src/dir/a.txt"),
            PathBuf::from("/tmp/other/b.txt"),
        ])
        .expect("sources");
        assert_eq!(cwd, PathBuf::from("/tmp"));
        assert_eq!(
            relative,
            vec![
                PathBuf::from("archive-src/dir/a.txt"),
                PathBuf::from("other/b.txt")
            ]
        );
        assert!(prepare_sources(&[]).is_err());
    }

    fn strings(args: &[OsString]) -> Vec<String> {
        args.iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn list_argv_uses_7z_slt_and_falls_back() {
        let all = tools(true, true, true, true, true);
        let archive = Path::new("/tmp/photos.zip");
        let spec = list_command(&all, archive, None).expect("list");
        assert_eq!(spec.tool, Tool::SevenZip);
        assert_eq!(spec.program, PathBuf::from("/tools/7z"));
        assert_eq!(
            strings(&spec.args),
            vec!["l", "-slt", "-sccUTF-8", "/tmp/photos.zip"]
        );

        let spec = list_command(&all, archive, Some("s3cret")).expect("list");
        assert_eq!(
            strings(&spec.args),
            vec!["l", "-slt", "-sccUTF-8", "-ps3cret", "/tmp/photos.zip"]
        );

        let no_7z = tools(false, true, true, true, true);
        let spec = list_command(&no_7z, archive, None).expect("bsdtar list");
        assert_eq!(spec.tool, Tool::Bsdtar);
        assert_eq!(strings(&spec.args), vec!["-tvf", "/tmp/photos.zip"]);

        let only_unzip = tools(false, false, true, true, true);
        let spec = list_command(&only_unzip, archive, None).expect("unzip list");
        assert_eq!(spec.tool, Tool::Unzip);
        assert_eq!(strings(&spec.args), vec!["-l", "/tmp/photos.zip"]);

        let tar_path = Path::new("/tmp/photos.tar.zst");
        let spec = list_command(&all, tar_path, None).expect("bsdtar tar list");
        assert_eq!(spec.tool, Tool::Bsdtar);
        assert_eq!(strings(&spec.args), vec!["-tvf", "/tmp/photos.tar.zst"]);

        let only_tar = tools(false, false, false, false, true);
        let spec = list_command(&only_tar, tar_path, None).expect("tar list");
        assert_eq!(spec.tool, Tool::Tar);
        assert_eq!(strings(&spec.args), vec!["-tvf", "/tmp/photos.tar.zst"]);

        assert!(list_command(&tools(false, false, false, false, false), archive, None).is_err());
        assert!(list_command(&all, Path::new("/tmp/notes.txt"), None).is_err());
    }

    #[test]
    fn extract_argv_handles_full_selection_and_password() {
        let all = tools(true, true, true, true, true);
        let archive = Path::new("/tmp/photos.zip");
        let dest = Path::new("/tmp/out");
        let spec = extract_command(&all, archive, dest, &[], None).expect("extract");
        assert_eq!(spec.tool, Tool::SevenZip);
        assert_eq!(
            strings(&spec.args),
            vec!["x", "-y", "-o/tmp/out", "-sccUTF-8", "/tmp/photos.zip"]
        );

        let selection = vec!["sub".to_string(), "a.txt".to_string()];
        let spec = extract_command(&all, archive, dest, &selection, Some("pw")).expect("extract");
        assert_eq!(
            strings(&spec.args),
            vec![
                "x",
                "-y",
                "-o/tmp/out",
                "-sccUTF-8",
                "-ppw",
                "/tmp/photos.zip",
                "sub",
                "a.txt"
            ]
        );

        let no_7z = tools(false, true, true, true, true);
        let spec = extract_command(&no_7z, archive, dest, &selection, None).expect("bsdtar");
        assert_eq!(spec.tool, Tool::Bsdtar);
        assert_eq!(
            strings(&spec.args),
            vec!["-xf", "/tmp/photos.zip", "-C", "/tmp/out", "sub", "a.txt"]
        );

        let only_unzip = tools(false, false, true, true, true);
        let spec =
            extract_command(&only_unzip, archive, dest, &selection, Some("pw")).expect("unzip");
        assert_eq!(spec.tool, Tool::Unzip);
        assert_eq!(
            strings(&spec.args),
            vec![
                "-o",
                "-d",
                "/tmp/out",
                "-P",
                "pw",
                "/tmp/photos.zip",
                "sub",
                "a.txt"
            ]
        );

        let only_tar = tools(false, false, false, false, true);
        let txz = Path::new("/tmp/photos.tar.xz");
        let spec = extract_command(&only_tar, txz, dest, &[], None).expect("tar");
        assert_eq!(spec.tool, Tool::Tar);
        assert_eq!(
            strings(&spec.args),
            vec!["-xJf", "/tmp/photos.tar.xz", "-C", "/tmp/out"]
        );
    }

    #[test]
    fn create_and_add_argv_cover_every_create_format() {
        let all = tools(true, true, true, true, true);
        let cwd = Path::new("/tmp/src");
        let archive = Path::new("/tmp/backup.7z");
        let sources = vec![PathBuf::from("a.txt"), PathBuf::from("folder")];

        let spec = create_command(&all, ArchiveFormat::SevenZip, archive, &sources, cwd, None)
            .expect("7z create");
        assert_eq!(spec.tool, Tool::SevenZip);
        assert_eq!(spec.cwd.as_deref(), Some(cwd));
        assert_eq!(
            strings(&spec.args),
            vec![
                "a",
                "-t7z",
                "-y",
                "-bd",
                "/tmp/backup.7z",
                "a.txt",
                "folder"
            ]
        );

        let spec = create_command(
            &all,
            ArchiveFormat::SevenZip,
            archive,
            &sources,
            cwd,
            Some("pw"),
        )
        .expect("7z create encrypted");
        let args = strings(&spec.args);
        assert!(args.contains(&"-ppw".to_string()));
        assert!(args.contains(&"-mhe=on".to_string()));

        let spec = create_command(
            &all,
            ArchiveFormat::Zip,
            Path::new("/tmp/backup.zip"),
            &sources,
            cwd,
            Some("pw"),
        )
        .expect("zip create");
        assert_eq!(spec.tool, Tool::Zip);
        assert_eq!(
            strings(&spec.args),
            vec!["-r", "-P", "pw", "/tmp/backup.zip", "a.txt", "folder"]
        );

        let no_zip = tools(true, false, false, false, false);
        let spec = create_command(
            &no_zip,
            ArchiveFormat::Zip,
            Path::new("/tmp/backup.zip"),
            &sources,
            cwd,
            None,
        )
        .expect("7z zip fallback");
        assert_eq!(spec.tool, Tool::SevenZip);
        assert_eq!(
            strings(&spec.args),
            vec![
                "a",
                "-tzip",
                "-y",
                "-bd",
                "/tmp/backup.zip",
                "a.txt",
                "folder"
            ]
        );

        let spec = create_command(
            &all,
            ArchiveFormat::TarGz,
            Path::new("/tmp/backup.tar.gz"),
            &sources,
            cwd,
            None,
        )
        .expect("tar.gz create");
        assert_eq!(spec.tool, Tool::Tar);
        assert_eq!(
            strings(&spec.args),
            vec!["-czf", "/tmp/backup.tar.gz", "a.txt", "folder"]
        );

        let spec = create_command(
            &all,
            ArchiveFormat::TarXz,
            Path::new("/tmp/backup.tar.xz"),
            &sources,
            cwd,
            None,
        )
        .expect("tar.xz create");
        assert_eq!(strings(&spec.args)[0], "-cJf");

        let spec = create_command(
            &all,
            ArchiveFormat::TarZst,
            Path::new("/tmp/backup.tar.zst"),
            &sources,
            cwd,
            None,
        )
        .expect("tar.zst create");
        assert_eq!(
            strings(&spec.args),
            vec!["--zstd", "-cf", "/tmp/backup.tar.zst", "a.txt", "folder"]
        );

        assert!(create_command(&all, ArchiveFormat::Rar, archive, &sources, cwd, None).is_err());
        assert!(create_command(&all, ArchiveFormat::Zip, archive, &[], cwd, None).is_err());

        let spec = add_command(
            &all,
            ArchiveFormat::Zip,
            Path::new("/tmp/backup.zip"),
            &sources,
            cwd,
            None,
        )
        .expect("add");
        assert_eq!(
            strings(&spec.args),
            vec!["-r", "/tmp/backup.zip", "a.txt", "folder"]
        );
        assert!(add_command(&all, ArchiveFormat::TarGz, archive, &sources, cwd, None).is_err());
    }

    #[test]
    fn test_and_delete_argv_are_format_aware() {
        let all = tools(true, true, true, true, true);
        let archive = Path::new("/tmp/backup.7z");
        let spec = test_command(&all, archive, None).expect("test");
        assert_eq!(spec.tool, Tool::SevenZip);
        assert_eq!(
            strings(&spec.args),
            vec!["t", "-sccUTF-8", "/tmp/backup.7z"]
        );

        let spec = test_command(&all, archive, Some("pw")).expect("test password");
        assert_eq!(
            strings(&spec.args),
            vec!["t", "-sccUTF-8", "-ppw", "/tmp/backup.7z"]
        );

        let only_unzip = tools(false, false, true, true, true);
        let spec = test_command(&only_unzip, Path::new("/tmp/backup.zip"), Some("pw"))
            .expect("unzip test");
        assert_eq!(spec.tool, Tool::Unzip);
        assert_eq!(
            strings(&spec.args),
            vec!["-P", "pw", "-t", "/tmp/backup.zip"]
        );

        let entries = vec!["sub".to_string(), "a.txt".to_string()];
        let spec =
            delete_command(&all, Path::new("/tmp/backup.zip"), &entries, None).expect("delete 7z");
        assert_eq!(spec.tool, Tool::SevenZip);
        assert_eq!(
            strings(&spec.args),
            vec!["d", "-y", "/tmp/backup.zip", "sub", "a.txt"]
        );

        let no_7z = tools(false, true, true, true, true);
        let spec = delete_command(&no_7z, Path::new("/tmp/backup.zip"), &entries, Some("pw"))
            .expect("delete zip");
        assert_eq!(spec.tool, Tool::Zip);
        assert_eq!(
            strings(&spec.args),
            vec!["-P", "pw", "-d", "/tmp/backup.zip", "sub", "a.txt"]
        );

        assert!(delete_command(&all, Path::new("/tmp/backup.tar"), &entries, None).is_err());
        assert!(delete_command(&all, Path::new("/tmp/backup.zip"), &[], None).is_err());
        assert!(
            delete_command(
                &tools(false, false, false, false, false),
                Path::new("/tmp/a.zip"),
                &entries,
                None
            )
            .is_err()
        );
    }

    #[test]
    fn detects_password_errors_and_chooses_command_messages() {
        assert!(requires_password("ERROR: Wrong password : in/a.txt"));
        assert!(requires_password(
            "Cannot open encrypted archive. Wrong password?"
        ));
        assert!(requires_password("Enter password:"));
        assert!(requires_password("skipping: file.txt incorrect password"));
        assert!(!requires_password("No such file or directory"));
        assert!(!requires_password("exit status 2"));

        let spec = list_command(
            &tools(true, true, true, true, true),
            Path::new("/tmp/a.zip"),
            None,
        )
        .expect("spec");
        let output = CommandOutput {
            success: false,
            status: 2,
            stdout: "Scanning\nERROR: Wrong password : a.txt\n".to_string(),
            stderr: String::new(),
        };
        let message = command_error(&spec, &output);
        assert!(message.contains("Wrong password"));
        assert!(requires_password(&message));

        let output = CommandOutput {
            success: false,
            status: 2,
            stdout: String::new(),
            stderr: "7-Zip: broken file\n".to_string(),
        };
        assert_eq!(command_error(&spec, &output), "7-Zip: broken file");
    }

    fn entry(name: &str, path: &str, is_dir: bool, size: u64, packed_size: u64) -> ArchiveEntry {
        ArchiveEntry {
            name: name.to_string(),
            archive_path: path.to_string(),
            is_dir,
            size,
            packed_size,
            modified: String::new(),
            encrypted: false,
        }
    }

    #[test]
    fn recursive_search_matches_names_and_paths_case_insensitively() {
        let tree = ArchiveTree::from_entries(vec![
            entry("a.txt", "a.txt", false, 6, 6),
            entry("secret.txt", "sub/secret.txt", false, 11, 23),
            entry("c.bin", "sub/deep/c.bin", false, 2048, 1024),
            entry("deep", "sub/deep", true, 0, 0),
            entry("report.pdf", "reports/2026/report.pdf", false, 100, 40),
        ]);

        let matches = search_entries(&tree, "  SECRET  ");
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].archive_path, "sub/secret.txt");

        // Path matches recurse through nested folders too.
        let nested = search_entries(&tree, "SUB/DEEP");
        let paths: Vec<&str> = nested
            .iter()
            .map(|entry| entry.archive_path.as_str())
            .collect();
        assert_eq!(paths, vec!["sub/deep", "sub/deep/c.bin"]);

        // Path matches include implied folders, sorted folders-first.
        let reports = search_entries(&tree, "REPORT");
        let report_paths: Vec<&str> = reports
            .iter()
            .map(|entry| entry.archive_path.as_str())
            .collect();
        assert_eq!(
            report_paths,
            vec!["reports/2026", "reports", "reports/2026/report.pdf"]
        );
        let exact = search_entries(&tree, "REPORT.PDF");
        assert_eq!(exact.len(), 1);
        assert_eq!(exact[0].archive_path, "reports/2026/report.pdf");

        assert!(search_entries(&tree, "   ").is_empty());
        assert!(search_entries(&tree, "missing").is_empty());
    }

    #[test]
    fn archive_stats_computes_totals_and_ratio_with_zero_edges() {
        let stats = ArchiveStats::from_entries(&[
            entry("a.txt", "a.txt", false, 1_000, 250),
            entry("empty.txt", "empty.txt", false, 0, 0),
            entry("sub", "sub", true, 0, 0),
            entry("b.bin", "sub/b.bin", false, 3_000, 750),
        ]);
        assert_eq!(stats.total_files, 3);
        assert_eq!(stats.total_folders, 1);
        assert_eq!(stats.uncompressed_bytes, 4_000);
        assert_eq!(stats.packed_bytes, 1_000);
        assert!((stats.compression_ratio_percent - 75.0).abs() < 1e-9);

        // Zero-byte and unknown-packed inputs never divide by zero or NaN.
        let zero = ArchiveStats::from_entries(&[entry("empty", "empty", false, 0, 0)]);
        assert_eq!(zero.compression_ratio_percent, 0.0);
        assert_eq!(compression_ratio_percent(0, 10), 0.0);
        assert_eq!(compression_ratio_percent(10, 0), 0.0);
        assert_eq!(compression_ratio_percent(100, 100), 0.0);
        assert_eq!(compression_ratio_percent(100, 150), 0.0);
        assert_eq!(compression_ratio_percent(100, 25), 75.0);

        let tree = ArchiveTree::from_entries(vec![entry("a", "dir/a", false, 80, 20)]);
        let from_tree = ArchiveStats::from_tree(&tree);
        assert_eq!(from_tree.total_files, 1);
        assert_eq!(
            from_tree.total_folders,
            tree.folder_count(),
            "synthesized parents are counted"
        );
        assert_eq!(from_tree.uncompressed_bytes, 80);
        assert!((from_tree.compression_ratio_percent - 75.0).abs() < 1e-9);
    }

    #[test]
    fn extract_here_plans_conflict_safe_folders() {
        let archive = Path::new("/tmp/out/photos.tar.gz");
        assert_eq!(archive_stem(archive), "photos");
        assert_eq!(archive_stem(Path::new("/tmp/out/backup.ZIP")), "backup");

        let existing = [PathBuf::from("/tmp/out/photos")];
        let plan = plan_extract_here(archive, |candidate| {
            existing.contains(&candidate.to_path_buf())
        });
        assert_eq!(plan, PathBuf::from("/tmp/out/photos (2)"));

        let existing = [
            PathBuf::from("/tmp/out/photos"),
            PathBuf::from("/tmp/out/photos (2)"),
        ];
        let plan = plan_extract_here(archive, |candidate| {
            existing.contains(&candidate.to_path_buf())
        });
        assert_eq!(plan, PathBuf::from("/tmp/out/photos (3)"));

        let archive = Path::new("/tmp/out/archive.7z");
        let plan = plan_extract_here(archive, |_| false);
        assert_eq!(plan, PathBuf::from("/tmp/out/archive"));
    }

    #[test]
    fn preview_directories_are_unique_and_cleaned_up() {
        let first = create_preview_directory().expect("preview dir");
        let second = create_preview_directory().expect("second preview dir");
        assert_ne!(first, second);
        assert!(first.is_dir());
        assert!(second.is_dir());
        let name = first.file_name().unwrap().to_string_lossy();
        assert!(name.starts_with(&format!("delima-archive-preview-{}-", std::process::id())));
        std::fs::write(first.join("preview.txt"), b"data").expect("write preview");

        let mut tracked = vec![first.clone(), second.clone()];
        cleanup_preview_directories(&mut tracked);
        assert!(tracked.is_empty());
        assert!(!first.exists());
        assert!(!second.exists());
        // Cleanup is idempotent on already-removed directories.
        cleanup_preview_directories(&mut tracked);

        // A path outside the preview naming scheme is left untouched.
        let unrelated =
            std::env::temp_dir().join(format!("delima-archive-unrelated-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&unrelated);
        std::fs::create_dir_all(&unrelated).expect("unrelated dir");
        remove_preview_directory(&unrelated);
        assert!(unrelated.exists());
        let _ = std::fs::remove_dir_all(&unrelated);
    }
}
