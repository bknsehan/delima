//! Built-in archiver: format detection, pure argv planning and non-blocking
//! execution through `gio::Subprocess`.
//!
//! Everything that can be decided without touching a process is pure and
//! unit-tested: which format an archive name describes, how a safe extraction
//! folder is named and the exact argv handed to `bsdtar`, `tar`, `zip`,
//! `unzip` or `7z`.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use gtk::gio;
use gtk::glib;

use crate::loader::Cancel;

/// Archive containers the file manager can inspect or extract.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ArchiveFormat {
    Zip,
    TarGz,
    TarZst,
    TarXz,
    TarBz2,
    Tar,
    SevenZip,
    Rar,
}

impl ArchiveFormat {
    /// Every format understood by [`ArchiveFormat::detect`].
    pub const ALL: [ArchiveFormat; 8] = [
        ArchiveFormat::Zip,
        ArchiveFormat::TarGz,
        ArchiveFormat::TarZst,
        ArchiveFormat::TarXz,
        ArchiveFormat::TarBz2,
        ArchiveFormat::Tar,
        ArchiveFormat::SevenZip,
        ArchiveFormat::Rar,
    ];

    /// Formats offered by the Compress dialog, in display order.
    pub const COMPRESS_FORMATS: [ArchiveFormat; 4] = [
        ArchiveFormat::Zip,
        ArchiveFormat::TarZst,
        ArchiveFormat::TarGz,
        ArchiveFormat::SevenZip,
    ];

    /// Detects the archive format from `path`'s suffix, case-insensitively.
    ///
    /// Compound tar suffixes are checked before the shorter aliases so
    /// `photos.tar.gz` is not mistaken for a plain gzip archive.
    #[must_use]
    pub fn detect(path: &Path) -> Option<Self> {
        let name = path.file_name()?.to_string_lossy().to_ascii_lowercase();
        let name_len = name.len();
        let matches = |suffix: &str| name_len > suffix.len() && name.ends_with(suffix);
        if matches(".tar.gz") || matches(".tgz") {
            Some(ArchiveFormat::TarGz)
        } else if matches(".tar.zst") || matches(".tzst") {
            Some(ArchiveFormat::TarZst)
        } else if matches(".tar.xz") {
            Some(ArchiveFormat::TarXz)
        } else if matches(".tar.bz2") {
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
            ArchiveFormat::TarGz => ".tar.gz",
            ArchiveFormat::TarZst => ".tar.zst",
            ArchiveFormat::TarXz => ".tar.xz",
            ArchiveFormat::TarBz2 => ".tar.bz2",
            ArchiveFormat::Tar => ".tar",
            ArchiveFormat::SevenZip => ".7z",
            ArchiveFormat::Rar => ".rar",
        }
    }

    /// Label for the Compress dialog's format picker.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            ArchiveFormat::Zip => "ZIP (.zip)",
            ArchiveFormat::TarGz => "Tar + GZip (.tar.gz)",
            ArchiveFormat::TarZst => "Tar + Zstandard (.tar.zst)",
            ArchiveFormat::TarXz => "Tar + XZ (.tar.xz)",
            ArchiveFormat::TarBz2 => "Tar + BZip2 (.tar.bz2)",
            ArchiveFormat::Tar => "Tar (.tar)",
            ArchiveFormat::SevenZip => "7-Zip (.7z)",
            ArchiveFormat::Rar => "RAR (.rar)",
        }
    }

    /// Whether this format can be created by the built-in archiver.
    #[must_use]
    pub fn can_compress(self) -> bool {
        matches!(
            self,
            ArchiveFormat::Zip
                | ArchiveFormat::TarGz
                | ArchiveFormat::TarZst
                | ArchiveFormat::SevenZip
        )
    }
}

/// External command-line tool used to build or unpack an archive.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ArchiveTool {
    Bsdtar,
    Tar,
    Zip,
    Unzip,
    SevenZip,
}

impl ArchiveTool {
    /// Program name resolved through `PATH`.
    #[must_use]
    pub fn program(self) -> &'static str {
        match self {
            ArchiveTool::Bsdtar => "bsdtar",
            ArchiveTool::Tar => "tar",
            ArchiveTool::Zip => "zip",
            ArchiveTool::Unzip => "unzip",
            ArchiveTool::SevenZip => "7z",
        }
    }
}

/// A fully resolved command invocation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandPlan {
    /// Tool the argv was written for.
    pub tool: ArchiveTool,
    /// Absolute (when found on disk) program path.
    pub program: PathBuf,
    /// Arguments in spawn order, excluding argv[0].
    pub args: Vec<OsString>,
    /// Working directory the process runs in.
    pub cwd: PathBuf,
}

impl CommandPlan {
    /// Program plus arguments, in spawn order.
    #[must_use]
    pub fn argv(&self) -> Vec<&OsStr> {
        let mut argv = Vec::with_capacity(self.args.len() + 1);
        argv.push(self.program.as_os_str());
        argv.extend(self.args.iter().map(OsString::as_os_str));
        argv
    }
}

/// The same non-colliding folder convention used for archive destinations:
/// `photos`, `photos (2)`, ...
#[must_use]
pub fn unique_directory(parent: &Path, base: &str) -> PathBuf {
    let base = base.trim();
    let base = if base.is_empty() { "archive" } else { base };
    let first = parent.join(base);
    if !occupied(&first) {
        return first;
    }
    let mut counter = 2u32;
    loop {
        let candidate = parent.join(format!("{base} ({counter})"));
        if !occupied(&candidate) {
            return candidate;
        }
        counter = counter.saturating_add(1);
    }
}

/// Whether anything (including a dangling symlink) occupies `path`.
fn occupied(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

/// Strips a known archive suffix, including compound tar suffixes.
#[must_use]
pub fn archive_stem(path: &Path) -> String {
    let Some(name) = path.file_name() else {
        return "archive".to_string();
    };
    let name = name.to_string_lossy();
    let lower = name.to_ascii_lowercase();
    const SUFFIXES: [&str; 11] = [
        ".tar.zst", ".tar.bz2", ".tar.gz", ".tar.xz", ".tzst", ".tgz", ".tar", ".zip", ".7z",
        ".rar", ".xz",
    ];
    for suffix in SUFFIXES {
        if lower.ends_with(suffix) && name.len() > suffix.len() {
            let stem = &name[..name.len() - suffix.len()];
            if !stem.is_empty() {
                return stem.to_string();
            }
        }
    }
    if name.is_empty() {
        "archive".to_string()
    } else {
        name.into_owned()
    }
}

/// Chooses a fresh extraction directory named after the archive.
///
/// `chosen_parent` is the destination picked by "Extract to…"; `None` means
/// "Extract Here" (the archive's own folder). The returned name never collides
/// with an existing entry, so extraction cannot merge into and silently
/// overwrite an existing folder of the same name.
#[must_use]
pub fn extract_destination(archive: &Path, chosen_parent: Option<&Path>) -> PathBuf {
    let parent = chosen_parent
        .map(Path::to_path_buf)
        .or_else(|| archive.parent().map(Path::to_path_buf))
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| PathBuf::from("."));
    unique_directory(&parent, &archive_stem(archive))
}

/// Validates the base name typed into the Compress dialog.
pub fn validate_archive_name(base: &str) -> Result<String, String> {
    let base = base.trim();
    if base.is_empty() {
        return Err("The archive name cannot be empty".to_string());
    }
    if base == "." || base == ".." {
        return Err("`.` and `..` are reserved names".to_string());
    }
    if base.contains('/') {
        return Err("An archive name cannot contain a slash".to_string());
    }
    Ok(base.to_string())
}

/// Builds the file name (`<base><extension>`) for the chosen format.
#[must_use]
pub fn archive_file_name(base: &str, format: ArchiveFormat) -> String {
    format!("{}{}", base.trim(), format.extension())
}

/// Picks a non-colliding archive path in `directory`.
///
/// The counter is inserted before the full extension so `backup.tar.gz`
/// becomes `backup (2).tar.gz`, never `backup.tar (2).gz`.
#[must_use]
pub fn unique_archive_path(directory: &Path, base: &str, format: ArchiveFormat) -> PathBuf {
    let base = base.trim();
    let base = if base.is_empty() { "archive" } else { base };
    let first = directory.join(archive_file_name(base, format));
    if !occupied(&first) {
        return first;
    }
    let mut counter = 2u32;
    loop {
        let candidate = directory.join(format!("{base} ({counter}){}", format.extension()));
        if !occupied(&candidate) {
            return candidate;
        }
        counter = counter.saturating_add(1);
    }
}

/// Relative item argument for a tool whose working directory is `cwd`.
fn item_arg(source: &Path, cwd: &Path) -> OsString {
    let relative = source
        .strip_prefix(cwd)
        .map(Path::to_path_buf)
        .unwrap_or_else(|_| source.to_path_buf());
    if relative.as_os_str().is_empty() {
        return OsString::from(".");
    }
    let mut arg = relative.into_os_string();
    // A leading dash would be parsed as an option by every tool; `./` keeps it
    // a path without changing where the archive entry lands.
    if arg.to_string_lossy().starts_with('-') {
        let mut prefixed = OsString::from("./");
        prefixed.push(&arg);
        arg = prefixed;
    }
    arg
}

fn push_items(args: &mut Vec<OsString>, sources: &[PathBuf], cwd: &Path) {
    for source in sources {
        args.push(item_arg(source, cwd));
    }
}

fn os_args(parts: &[&str]) -> Vec<OsString> {
    parts.iter().map(OsString::from).collect()
}

/// Tools that can create `format`, most preferred first.
#[must_use]
pub fn create_tools(format: ArchiveFormat) -> &'static [ArchiveTool] {
    match format {
        ArchiveFormat::Zip => &[ArchiveTool::Bsdtar, ArchiveTool::Zip, ArchiveTool::SevenZip],
        ArchiveFormat::TarGz
        | ArchiveFormat::TarZst
        | ArchiveFormat::TarXz
        | ArchiveFormat::TarBz2
        | ArchiveFormat::Tar => &[ArchiveTool::Bsdtar, ArchiveTool::Tar],
        ArchiveFormat::SevenZip => &[ArchiveTool::SevenZip],
        ArchiveFormat::Rar => &[],
    }
}

/// Tools that can extract `format`, most preferred first.
#[must_use]
pub fn extract_tools(format: ArchiveFormat) -> &'static [ArchiveTool] {
    match format {
        ArchiveFormat::Zip => &[
            ArchiveTool::Bsdtar,
            ArchiveTool::Unzip,
            ArchiveTool::SevenZip,
        ],
        ArchiveFormat::TarGz
        | ArchiveFormat::TarZst
        | ArchiveFormat::TarXz
        | ArchiveFormat::TarBz2
        | ArchiveFormat::Tar => &[ArchiveTool::Bsdtar, ArchiveTool::Tar],
        ArchiveFormat::SevenZip => &[ArchiveTool::Bsdtar, ArchiveTool::SevenZip],
        ArchiveFormat::Rar => &[ArchiveTool::Bsdtar, ArchiveTool::SevenZip],
    }
}

/// Builds the argv for creating `archive` from `sources` with `tool`, or
/// `None` when that tool cannot create the requested format.
#[must_use]
pub fn create_argv(
    tool: ArchiveTool,
    format: ArchiveFormat,
    archive: &Path,
    sources: &[PathBuf],
    cwd: &Path,
) -> Option<Vec<OsString>> {
    if sources.is_empty() {
        return None;
    }
    let mut args = match (tool, format) {
        (ArchiveTool::Bsdtar, ArchiveFormat::Zip | ArchiveFormat::Tar)
        | (
            ArchiveTool::Bsdtar,
            ArchiveFormat::TarGz
            | ArchiveFormat::TarZst
            | ArchiveFormat::TarXz
            | ArchiveFormat::TarBz2,
        ) => os_args(&["-c", "-a", "-f"]),
        (ArchiveTool::Tar, ArchiveFormat::Tar) => os_args(&["-cf"]),
        (ArchiveTool::Tar, ArchiveFormat::TarGz) => os_args(&["-czf"]),
        (ArchiveTool::Tar, ArchiveFormat::TarXz) => os_args(&["-cJf"]),
        (ArchiveTool::Tar, ArchiveFormat::TarBz2) => os_args(&["-cjf"]),
        (ArchiveTool::Tar, ArchiveFormat::TarZst) => os_args(&["--zstd", "-cf"]),
        (ArchiveTool::Zip, ArchiveFormat::Zip) => os_args(&["-r"]),
        (ArchiveTool::SevenZip, ArchiveFormat::Zip) => os_args(&["a", "-tzip"]),
        (ArchiveTool::SevenZip, ArchiveFormat::SevenZip) => os_args(&["a", "-t7z"]),
        _ => return None,
    };
    args.push(archive.as_os_str().to_os_string());
    push_items(&mut args, sources, cwd);
    Some(args)
}

/// Builds the argv for extracting `archive` into `destination` with `tool`, or
/// `None` when that tool cannot extract the format.
#[must_use]
pub fn extract_argv(
    tool: ArchiveTool,
    format: ArchiveFormat,
    archive: &Path,
    destination: &Path,
) -> Option<Vec<OsString>> {
    let mut args = match (tool, format) {
        (
            ArchiveTool::Bsdtar,
            ArchiveFormat::Zip
            | ArchiveFormat::TarGz
            | ArchiveFormat::TarZst
            | ArchiveFormat::TarXz
            | ArchiveFormat::TarBz2
            | ArchiveFormat::Tar
            | ArchiveFormat::SevenZip
            | ArchiveFormat::Rar,
        ) => {
            let mut args = os_args(&["-xf"]);
            args.push(archive.as_os_str().to_os_string());
            args.push(OsString::from("-C"));
            args.push(destination.as_os_str().to_os_string());
            return Some(args);
        }
        (ArchiveTool::Tar, ArchiveFormat::Tar) => os_args(&["-xf"]),
        (ArchiveTool::Tar, ArchiveFormat::TarGz) => os_args(&["-xzf"]),
        (ArchiveTool::Tar, ArchiveFormat::TarXz) => os_args(&["-xJf"]),
        (ArchiveTool::Tar, ArchiveFormat::TarBz2) => os_args(&["-xjf"]),
        (ArchiveTool::Tar, ArchiveFormat::TarZst) => os_args(&["--zstd", "-xf"]),
        (ArchiveTool::Unzip, ArchiveFormat::Zip) => {
            let mut args = os_args(&["-n", "-q"]);
            args.push(archive.as_os_str().to_os_string());
            args.push(OsString::from("-d"));
            args.push(destination.as_os_str().to_os_string());
            return Some(args);
        }
        (
            ArchiveTool::SevenZip,
            ArchiveFormat::Zip | ArchiveFormat::SevenZip | ArchiveFormat::Rar,
        ) => {
            let mut args = os_args(&["x", "-y"]);
            let mut destination_flag = OsString::from("-o");
            destination_flag.push(destination.as_os_str());
            args.push(destination_flag);
            args.push(archive.as_os_str().to_os_string());
            return Some(args);
        }
        _ => return None,
    };
    args.push(archive.as_os_str().to_os_string());
    args.push(OsString::from("-C"));
    args.push(destination.as_os_str().to_os_string());
    Some(args)
}

/// Builds a concrete plan for `tool` without looking it up on disk.
#[must_use]
pub fn create_plan_with(
    tool: ArchiveTool,
    format: ArchiveFormat,
    archive: &Path,
    sources: &[PathBuf],
    cwd: &Path,
) -> Option<CommandPlan> {
    let args = create_argv(tool, format, archive, sources, cwd)?;
    Some(CommandPlan {
        tool,
        program: PathBuf::from(tool.program()),
        args,
        cwd: cwd.to_path_buf(),
    })
}

/// Builds a concrete extraction plan for `tool` without looking it up on disk.
#[must_use]
pub fn extract_plan_with(
    tool: ArchiveTool,
    format: ArchiveFormat,
    archive: &Path,
    destination: &Path,
) -> Option<CommandPlan> {
    let args = extract_argv(tool, format, archive, destination)?;
    Some(CommandPlan {
        tool,
        program: PathBuf::from(tool.program()),
        args,
        cwd: destination.to_path_buf(),
    })
}

/// Looks up an executable on `PATH` (or at an explicit path).
#[must_use]
pub fn find_program(name: &str) -> Option<PathBuf> {
    if name.contains('/') {
        let path = PathBuf::from(name);
        return path.is_file().then_some(path);
    }
    if let Some(paths) = std::env::var_os("PATH") {
        for directory in std::env::split_paths(&paths) {
            let candidate = directory.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    for directory in ["/usr/bin", "/bin", "/usr/local/bin"] {
        let candidate = Path::new(directory).join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Resolves the first available tool for creating `format`.
pub fn resolve_create_plan(
    format: ArchiveFormat,
    archive: &Path,
    sources: &[PathBuf],
    cwd: &Path,
) -> Result<CommandPlan, String> {
    if create_tools(format).is_empty() {
        return Err(format!(
            "{} archives cannot be created by the built-in archiver",
            format.extension()
        ));
    }
    for tool in create_tools(format) {
        let Some(program) = find_program(tool.program()) else {
            continue;
        };
        if let Some(mut plan) = create_plan_with(*tool, format, archive, sources, cwd) {
            plan.program = program;
            return Ok(plan);
        }
    }
    Err(format!(
        "No archive tool found for {} (install bsdtar, zip or 7z)",
        format.extension()
    ))
}

/// Resolves the first available tool for extracting `format`.
pub fn resolve_extract_plan(
    format: ArchiveFormat,
    archive: &Path,
    destination: &Path,
) -> Result<CommandPlan, String> {
    for tool in extract_tools(format) {
        let Some(program) = find_program(tool.program()) else {
            continue;
        };
        if let Some(mut plan) = extract_plan_with(*tool, format, archive, destination) {
            plan.program = program;
            return Ok(plan);
        }
    }
    Err(format!(
        "No extraction tool found for {} (install bsdtar, unzip or 7z)",
        format.extension()
    ))
}

/// Runs a plan asynchronously through `gio::Subprocess`.
///
/// Captures stderr for the failure sentence and terminates the child when
/// `cancel` is triggered. Cancelling before or during execution yields
/// `"Cancelled"` so callers can stay quiet instead of showing an error.
pub async fn run_plan(plan: CommandPlan, cancel: Cancel) -> Result<(), String> {
    if cancel.is_cancelled() {
        return Err("Cancelled".to_string());
    }
    let launcher = gio::SubprocessLauncher::new(
        gio::SubprocessFlags::STDIN_PIPE
            | gio::SubprocessFlags::STDOUT_PIPE
            | gio::SubprocessFlags::STDERR_PIPE,
    );
    launcher.set_cwd(&plan.cwd);
    let argv = plan.argv();
    let process = launcher
        .spawn(&argv)
        .map_err(|error| format!("Could not start {}: {error}", plan.tool.program()))?;
    let finished = std::rc::Rc::new(std::cell::Cell::new(false));
    let timer_finished = std::rc::Rc::clone(&finished);
    let timer_process = process.clone();
    let timer_cancel = cancel.clone();
    glib::timeout_add_local(std::time::Duration::from_millis(40), move || {
        if timer_finished.get() {
            return glib::ControlFlow::Break;
        }
        if timer_cancel.is_cancelled() {
            let _ = timer_process.force_exit();
            return glib::ControlFlow::Break;
        }
        if timer_process.has_exited() {
            return glib::ControlFlow::Break;
        }
        glib::ControlFlow::Continue
    });
    // `STDIN_PIPE` is set above, so `communicate_async` requires an explicit
    // input buffer; passing `None` trips a GLib assertion and aborts the
    // process. An empty buffer closes the child's stdin immediately.
    let empty = glib::Bytes::from_static(b"");
    let result = process.communicate_future(Some(&empty)).await;
    finished.set(true);
    if cancel.is_cancelled() {
        let _ = process.force_exit();
        return Err("Cancelled".to_string());
    }
    let (_stdout, stderr) = result.map_err(|error| format!("{}: {error}", plan.tool.program()))?;
    if process.is_successful() {
        return Ok(());
    }
    let message = stderr
        .as_ref()
        .map(|bytes| {
            let data: &[u8] = bytes.as_ref();
            String::from_utf8_lossy(data).trim().to_string()
        })
        .filter(|message| !message.is_empty())
        .unwrap_or_else(|| {
            format!(
                "{} exited with status {}",
                plan.tool.program(),
                process.exit_status()
            )
        });
    Err(message)
}

/// Creates an archive in `cwd` from `sources`, removing a partial output on
/// failure. Returns the archive path on success.
pub async fn create_archive(
    format: ArchiveFormat,
    archive: &Path,
    sources: &[PathBuf],
    cwd: &Path,
    cancel: Cancel,
) -> Result<PathBuf, String> {
    let plan = resolve_create_plan(format, archive, sources, cwd)?;
    if let Err(error) = run_plan(plan, cancel).await {
        let _ = std::fs::remove_file(archive);
        return Err(error);
    }
    Ok(archive.to_path_buf())
}

/// Extracts `archive` into a fresh folder under `chosen_parent` (or its own
/// folder for "Extract Here") and returns that destination on success.
pub async fn extract_archive(
    archive: &Path,
    chosen_parent: Option<&Path>,
    cancel: Cancel,
) -> Result<PathBuf, String> {
    let format = ArchiveFormat::detect(archive)
        .ok_or_else(|| format!("`{}` is not a supported archive", archive.display()))?;
    let destination = extract_destination(archive, chosen_parent);
    let plan = resolve_extract_plan(format, archive, &destination)?;
    std::fs::create_dir(&destination)
        .map_err(|error| format!("Creating `{}`: {error}", destination.display()))?;
    if let Err(error) = run_plan(plan, cancel).await {
        let _ = std::fs::remove_dir(&destination);
        return Err(error);
    }
    Ok(destination)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_every_supported_format_and_alias() {
        assert_eq!(
            ArchiveFormat::detect(Path::new("/tmp/a.zip")),
            Some(ArchiveFormat::Zip)
        );
        assert_eq!(
            ArchiveFormat::detect(Path::new("/tmp/a.tar.gz")),
            Some(ArchiveFormat::TarGz)
        );
        assert_eq!(
            ArchiveFormat::detect(Path::new("/tmp/a.tgz")),
            Some(ArchiveFormat::TarGz)
        );
        assert_eq!(
            ArchiveFormat::detect(Path::new("/tmp/a.tar.zst")),
            Some(ArchiveFormat::TarZst)
        );
        assert_eq!(
            ArchiveFormat::detect(Path::new("/tmp/a.tzst")),
            Some(ArchiveFormat::TarZst)
        );
        assert_eq!(
            ArchiveFormat::detect(Path::new("/tmp/a.tar.xz")),
            Some(ArchiveFormat::TarXz)
        );
        assert_eq!(
            ArchiveFormat::detect(Path::new("/tmp/a.tar.bz2")),
            Some(ArchiveFormat::TarBz2)
        );
        assert_eq!(
            ArchiveFormat::detect(Path::new("/tmp/a.tar")),
            Some(ArchiveFormat::Tar)
        );
        assert_eq!(
            ArchiveFormat::detect(Path::new("/tmp/a.7z")),
            Some(ArchiveFormat::SevenZip)
        );
        assert_eq!(
            ArchiveFormat::detect(Path::new("/tmp/a.rar")),
            Some(ArchiveFormat::Rar)
        );
        assert_eq!(
            ArchiveFormat::detect(Path::new("/tmp/A.TAR.GZ")),
            Some(ArchiveFormat::TarGz)
        );
        assert_eq!(ArchiveFormat::detect(Path::new("/tmp/a.txt")), None);
        assert_eq!(ArchiveFormat::detect(Path::new("/tmp/.zip")), None);
    }

    #[test]
    fn only_the_creation_formats_are_compressible() {
        for format in ArchiveFormat::COMPRESS_FORMATS {
            assert!(format.can_compress(), "{format:?} must be creatable");
        }
        assert!(!ArchiveFormat::Rar.can_compress());
        assert!(!ArchiveFormat::TarXz.can_compress());
        assert!(!ArchiveFormat::TarBz2.can_compress());
        assert!(!ArchiveFormat::Tar.can_compress());
    }

    #[test]
    fn stems_strip_compound_extensions() {
        assert_eq!(archive_stem(Path::new("/tmp/photos.tar.gz")), "photos");
        assert_eq!(archive_stem(Path::new("/tmp/photos.tgz")), "photos");
        assert_eq!(archive_stem(Path::new("/tmp/backup.tar.zst")), "backup");
        assert_eq!(archive_stem(Path::new("/tmp/backup.tzst")), "backup");
        assert_eq!(archive_stem(Path::new("/tmp/data.zip")), "data");
        assert_eq!(archive_stem(Path::new("/tmp/setup.7z")), "setup");
        assert_eq!(archive_stem(Path::new("/tmp/plain.txt")), "plain.txt");
    }

    #[test]
    fn extraction_destinations_never_collide() {
        let scratch = std::env::temp_dir().join(format!(
            "delima-files-archive-dest-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&scratch);
        std::fs::create_dir_all(&scratch).unwrap();

        let archive = scratch.join("photos.zip");
        let first = extract_destination(&archive, None);
        assert_eq!(first, scratch.join("photos"));
        std::fs::create_dir(&first).unwrap();
        let second = extract_destination(&archive, None);
        assert_eq!(second, scratch.join("photos (2)"));
        std::fs::create_dir(&second).unwrap();
        let third = extract_destination(&archive, Some(&scratch));
        assert_eq!(third, scratch.join("photos (3)"));

        // A regular file occupying the name is also a collision.
        let other = scratch.join("notes.tar.gz");
        std::fs::write(scratch.join("notes"), b"x").unwrap();
        assert_eq!(
            extract_destination(&other, Some(&scratch)),
            scratch.join("notes (2)")
        );
        let _ = std::fs::remove_dir_all(&scratch);
    }

    #[test]
    fn archive_output_names_deduplicate_before_the_full_extension() {
        let scratch = std::env::temp_dir().join(format!(
            "delima-files-archive-out-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&scratch);
        std::fs::create_dir_all(&scratch).unwrap();

        let first = unique_archive_path(&scratch, "backup", ArchiveFormat::TarGz);
        assert_eq!(first, scratch.join("backup.tar.gz"));
        std::fs::write(&first, b"x").unwrap();
        let second = unique_archive_path(&scratch, "backup", ArchiveFormat::TarGz);
        assert_eq!(second, scratch.join("backup (2).tar.gz"));
        assert_eq!(
            archive_file_name("backup", ArchiveFormat::TarGz),
            "backup.tar.gz"
        );
        assert_eq!(
            archive_file_name("backup", ArchiveFormat::Zip),
            "backup.zip"
        );

        assert_eq!(
            validate_archive_name("  report  "),
            Ok("report".to_string())
        );
        assert!(validate_archive_name("").is_err());
        assert!(validate_archive_name("..").is_err());
        assert!(validate_archive_name("a/b").is_err());
        let _ = std::fs::remove_dir_all(&scratch);
    }

    #[test]
    fn bsdtar_create_argv_covers_all_creation_formats_with_multiple_items() {
        let cwd = Path::new("/tmp/work");
        let archive = Path::new("/tmp/work/bundle.tar.zst");
        let sources = vec![
            cwd.join("one.txt"),
            cwd.join("two words.md"),
            cwd.join("folder"),
        ];
        for format in ArchiveFormat::COMPRESS_FORMATS {
            if format == ArchiveFormat::SevenZip {
                continue;
            }
            let archive = PathBuf::from(format!("/tmp/work/out{}", format.extension()));
            let argv = create_argv(ArchiveTool::Bsdtar, format, &archive, &sources, cwd)
                .expect("bsdtar creates zip and tar formats");
            assert_eq!(
                argv,
                vec![
                    OsString::from("-c"),
                    OsString::from("-a"),
                    OsString::from("-f"),
                    archive.into_os_string(),
                    OsString::from("one.txt"),
                    OsString::from("two words.md"),
                    OsString::from("folder"),
                ]
            );
        }
        assert!(
            create_argv(
                ArchiveTool::Bsdtar,
                ArchiveFormat::SevenZip,
                archive,
                &sources,
                cwd
            )
            .is_none()
        );
    }

    #[test]
    fn gnu_tar_create_argv_uses_per_compression_flags() {
        let cwd = Path::new("/tmp/work");
        let archive = Path::new("/tmp/work/out.tar.gz");
        let sources = vec![cwd.join("a"), cwd.join("b")];
        let gz = create_argv(
            ArchiveTool::Tar,
            ArchiveFormat::TarGz,
            archive,
            &sources,
            cwd,
        )
        .unwrap();
        assert_eq!(gz[0], OsString::from("-czf"));
        assert_eq!(gz[1], OsString::from("/tmp/work/out.tar.gz"));
        assert_eq!(&gz[2..], &[OsString::from("a"), OsString::from("b")]);

        let zst = create_argv(
            ArchiveTool::Tar,
            ArchiveFormat::TarZst,
            Path::new("/tmp/work/out.tar.zst"),
            &sources,
            cwd,
        )
        .unwrap();
        assert_eq!(
            zst,
            vec![
                OsString::from("--zstd"),
                OsString::from("-cf"),
                OsString::from("/tmp/work/out.tar.zst"),
                OsString::from("a"),
                OsString::from("b"),
            ]
        );
        let xz = create_argv(
            ArchiveTool::Tar,
            ArchiveFormat::TarXz,
            Path::new("/tmp/work/out.tar.xz"),
            &sources,
            cwd,
        )
        .unwrap();
        assert_eq!(xz[0], OsString::from("-cJf"));
        let bz2 = create_argv(
            ArchiveTool::Tar,
            ArchiveFormat::TarBz2,
            Path::new("/tmp/work/out.tar.bz2"),
            &sources,
            cwd,
        )
        .unwrap();
        assert_eq!(bz2[0], OsString::from("-cjf"));
        assert!(
            create_argv(ArchiveTool::Tar, ArchiveFormat::Zip, archive, &sources, cwd).is_none()
        );
    }

    #[test]
    fn zip_and_sevenzip_create_argv_pack_every_selected_item() {
        let cwd = Path::new("/tmp/work");
        let archive = Path::new("/tmp/work/out.zip");
        let sources = vec![cwd.join("a.txt"), cwd.join("dir"), cwd.join("-dash.txt")];
        let zip =
            create_argv(ArchiveTool::Zip, ArchiveFormat::Zip, archive, &sources, cwd).unwrap();
        assert_eq!(
            zip,
            vec![
                OsString::from("-r"),
                OsString::from("/tmp/work/out.zip"),
                OsString::from("a.txt"),
                OsString::from("dir"),
                OsString::from("./-dash.txt"),
            ]
        );
        let seven_zip = create_argv(
            ArchiveTool::SevenZip,
            ArchiveFormat::SevenZip,
            Path::new("/tmp/work/out.7z"),
            &sources,
            cwd,
        )
        .unwrap();
        assert_eq!(
            seven_zip,
            vec![
                OsString::from("a"),
                OsString::from("-t7z"),
                OsString::from("/tmp/work/out.7z"),
                OsString::from("a.txt"),
                OsString::from("dir"),
                OsString::from("./-dash.txt"),
            ]
        );
        let seven_zip_tar = create_argv(
            ArchiveTool::SevenZip,
            ArchiveFormat::TarGz,
            archive,
            &sources,
            cwd,
        );
        assert!(seven_zip_tar.is_none());
    }

    #[test]
    fn extraction_argv_covers_bsdtar_tar_unzip_and_7z() {
        let archive = Path::new("/tmp/arc/photos.zip");
        let dest = Path::new("/tmp/arc/photos");
        assert_eq!(
            extract_argv(ArchiveTool::Bsdtar, ArchiveFormat::Zip, archive, dest).unwrap(),
            vec![
                OsString::from("-xf"),
                OsString::from("/tmp/arc/photos.zip"),
                OsString::from("-C"),
                OsString::from("/tmp/arc/photos"),
            ]
        );
        assert_eq!(
            extract_argv(ArchiveTool::Unzip, ArchiveFormat::Zip, archive, dest).unwrap(),
            vec![
                OsString::from("-n"),
                OsString::from("-q"),
                OsString::from("/tmp/arc/photos.zip"),
                OsString::from("-d"),
                OsString::from("/tmp/arc/photos"),
            ]
        );
        assert_eq!(
            extract_argv(
                ArchiveTool::Tar,
                ArchiveFormat::TarGz,
                Path::new("/tmp/arc/a.tar.gz"),
                dest
            )
            .unwrap(),
            vec![
                OsString::from("-xzf"),
                OsString::from("/tmp/arc/a.tar.gz"),
                OsString::from("-C"),
                OsString::from("/tmp/arc/photos"),
            ]
        );
        let seven = extract_argv(
            ArchiveTool::SevenZip,
            ArchiveFormat::SevenZip,
            Path::new("/tmp/arc/a.7z"),
            dest,
        )
        .unwrap();
        assert_eq!(
            seven,
            vec![
                OsString::from("x"),
                OsString::from("-y"),
                OsString::from("-o/tmp/arc/photos"),
                OsString::from("/tmp/arc/a.7z"),
            ]
        );
        assert!(extract_argv(ArchiveTool::Unzip, ArchiveFormat::Rar, archive, dest).is_none());
    }

    #[test]
    fn create_plan_with_keeps_cwd_and_multi_item_args() {
        let cwd = Path::new("/tmp/work");
        let archive = Path::new("/tmp/work/all.tar.gz");
        let sources = vec![cwd.join("a"), cwd.join("b"), cwd.join("c")];
        let plan = create_plan_with(
            ArchiveTool::Bsdtar,
            ArchiveFormat::TarGz,
            archive,
            &sources,
            cwd,
        )
        .unwrap();
        assert_eq!(plan.cwd, cwd);
        assert_eq!(plan.program, PathBuf::from("bsdtar"));
        assert_eq!(plan.argv()[0], OsStr::new("bsdtar"));
        let args: Vec<String> = plan
            .args
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            ["-c", "-a", "-f", "/tmp/work/all.tar.gz", "a", "b", "c"]
        );
    }

    #[test]
    fn tool_preferences_are_defined_for_every_format() {
        for format in ArchiveFormat::ALL {
            if format == ArchiveFormat::Rar {
                assert!(create_tools(format).is_empty());
            } else {
                assert!(!create_tools(format).is_empty());
            }
            assert!(!extract_tools(format).is_empty());
        }
        for format in ArchiveFormat::COMPRESS_FORMATS {
            assert!(format.can_compress());
        }
        assert_eq!(
            extract_tools(ArchiveFormat::Zip),
            &[
                ArchiveTool::Bsdtar,
                ArchiveTool::Unzip,
                ArchiveTool::SevenZip
            ]
        );
    }
}
