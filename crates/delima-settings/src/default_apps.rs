//! Pure default-application persistence for `delima-settings`.
//!
//! Four files cooperate for defaults:
//! - `~/.config/delima/default-apps.conf`: DELIMA-native consumers.
//! - `~/.config/delima-mimeapps.list`: DELIMA-scoped freedesktop MIME
//!   associations (the file manager only, so other desktops keep their own
//!   `inode/directory` choice).
//! - `~/.config/mimeapps.list`: generic freedesktop MIME associations.
//! - `~/.config/xdg-terminals.list`: `xdg-terminal-exec` / DELIMA tools.
//!
//! Every write preserves unrelated comments, sections and keys and lands via a
//! temporary sibling + `rename`, so a crash never leaves a truncated config.

use gtk::gio::prelude::AppInfoExt;
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Desktop ID of DELIMA's file manager.
pub const DELIMA_FILES_DESKTOP: &str = "delima-files.desktop";
/// Desktop ID of DELIMA's terminal.
pub const DELIMA_TERMINAL_DESKTOP: &str = "delima-terminal.desktop";
/// Desktop ID of DELIMA's image viewer.
pub const DELIMA_VIEWER_DESKTOP: &str = "delima-viewer.desktop";
/// Desktop ID of DELIMA's raster paint editor.
pub const DELIMA_PAINT_DESKTOP: &str = "delima-paint.desktop";
/// Desktop ID of DELIMA's archive manager.
pub const DELIMA_ARCHIVE_DESKTOP: &str = "delima-archive.desktop";
/// Desktop ID of DELIMA's calculator.
pub const DELIMA_CALC_DESKTOP: &str = "delima-calc.desktop";
/// Desktop ID of DELIMA's media player.
pub const DELIMA_MEDIA_DESKTOP: &str = "delima-media.desktop";
/// Desktop ID of DELIMA's document reader.
pub const DELIMA_READER_DESKTOP: &str = "delima-reader.desktop";
/// Desktop ID of DELIMA's calendar.
pub const DELIMA_CALENDAR_DESKTOP: &str = "delima-calendar.desktop";
/// Desktop ID of DELIMA's Windows compatibility manager.
pub const DELIMA_WIN_DESKTOP: &str = "delima-win.desktop";
/// Every application desktop ID DELIMA ships with the desktop session.
pub const DELIMA_DESKTOP_IDS: [&str; 10] = [
    DELIMA_FILES_DESKTOP,
    DELIMA_TERMINAL_DESKTOP,
    DELIMA_VIEWER_DESKTOP,
    DELIMA_PAINT_DESKTOP,
    DELIMA_ARCHIVE_DESKTOP,
    DELIMA_CALC_DESKTOP,
    DELIMA_MEDIA_DESKTOP,
    DELIMA_READER_DESKTOP,
    DELIMA_CALENDAR_DESKTOP,
    DELIMA_WIN_DESKTOP,
];

/// A configurable default-app category.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum Category {
    /// File manager: directories only. DELIMA Files is not a generic
    /// `x-scheme-handler/file` handler, and this choice is written to
    /// `delima-mimeapps.list` rather than the shared `mimeapps.list`.
    FileManager,
    /// Terminal emulator (`Categories=TerminalEmulator`).
    Terminal,
    /// Web browser.
    Browser,
    /// Text / Markdown editor.
    Editor,
    /// Image viewer.
    ImageViewer,
    /// Raster paint editor (`application/x-delimapaint`).
    ImageEditor,
    /// Audio / video player.
    MediaPlayer,
    /// PDF / document viewer.
    DocumentViewer,
    /// Calendar (`text/calendar`).
    Calendar,
}

impl Category {
    /// Categories in UI order.
    pub const ALL: [Self; 9] = [
        Self::FileManager,
        Self::Terminal,
        Self::Browser,
        Self::Editor,
        Self::ImageViewer,
        Self::ImageEditor,
        Self::MediaPlayer,
        Self::DocumentViewer,
        Self::Calendar,
    ];

    /// Key written to `delima/default-apps.conf`.
    #[must_use]
    pub fn key(self) -> &'static str {
        match self {
            Self::FileManager => "file_manager",
            Self::Terminal => "terminal",
            Self::Browser => "browser",
            Self::Editor => "editor",
            Self::ImageViewer => "image_viewer",
            Self::ImageEditor => "image_editor",
            Self::MediaPlayer => "media_player",
            Self::DocumentViewer => "document_viewer",
            Self::Calendar => "calendar",
        }
    }

    /// Human-readable card title.
    #[must_use]
    pub fn title(self) -> &'static str {
        match self {
            Self::FileManager => "File Manager",
            Self::Terminal => "Terminal Emulator",
            Self::Browser => "Web Browser",
            Self::Editor => "Text Editor",
            Self::ImageViewer => "Image Viewer",
            Self::ImageEditor => "Image Editor",
            Self::MediaPlayer => "Media Player",
            Self::DocumentViewer => "Document / PDF Viewer",
            Self::Calendar => "Calendar",
        }
    }

    /// MIME types this category owns. Terminal selection uses
    /// `xdg-terminals.list` instead of MIME associations.
    #[must_use]
    pub fn mime_types(self) -> &'static [&'static str] {
        match self {
            Self::FileManager => &["inode/directory"],
            Self::Terminal => &[],
            Self::Browser => &[
                "x-scheme-handler/http",
                "x-scheme-handler/https",
                "text/html",
            ],
            Self::Editor => &["text/plain", "text/markdown"],
            Self::ImageViewer => &["image/png", "image/jpeg", "image/webp"],
            Self::ImageEditor => &["application/x-delimapaint"],
            Self::MediaPlayer => &["video/mp4", "video/x-matroska", "audio/mpeg", "audio/flac"],
            Self::DocumentViewer => &["application/pdf"],
            Self::Calendar => &["text/calendar"],
        }
    }

    /// DELIMA's own handler for this category, when it ships one.
    #[must_use]
    pub fn preferred_desktop(self) -> Option<&'static str> {
        match self {
            Self::FileManager => Some(DELIMA_FILES_DESKTOP),
            Self::Terminal => Some(DELIMA_TERMINAL_DESKTOP),
            Self::ImageViewer => Some(DELIMA_VIEWER_DESKTOP),
            Self::ImageEditor => Some(DELIMA_PAINT_DESKTOP),
            Self::MediaPlayer => Some(DELIMA_MEDIA_DESKTOP),
            Self::DocumentViewer => Some(DELIMA_READER_DESKTOP),
            Self::Calendar => Some(DELIMA_CALENDAR_DESKTOP),
            Self::Browser | Self::Editor => None,
        }
    }
}

/// Paths of the three config files, rooted under one config home.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DefaultAppsPaths {
    /// `$XDG_CONFIG_HOME` (usually `~/.config`).
    pub config_home: PathBuf,
}

impl DefaultAppsPaths {
    /// Builds paths under an explicit config directory.
    #[must_use]
    pub fn new(config_home: impl Into<PathBuf>) -> Self {
        Self {
            config_home: config_home.into(),
        }
    }

    /// Resolves the user's config home from the environment.
    #[must_use]
    pub fn from_env() -> Self {
        let config_home = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME")
                    .filter(|value| !value.is_empty())
                    .map(|home| PathBuf::from(home).join(".config"))
            })
            .unwrap_or_else(|| PathBuf::from(".").join(".config"));
        Self { config_home }
    }

    /// `mimeapps.list` path.
    #[must_use]
    pub fn mimeapps(&self) -> PathBuf {
        self.config_home.join("mimeapps.list")
    }

    /// DELIMA-scoped `delima-mimeapps.list` path.
    #[must_use]
    pub fn delima_mimeapps(&self) -> PathBuf {
        self.config_home.join("delima-mimeapps.list")
    }

    /// `xdg-terminals.list` path.
    #[must_use]
    pub fn xdg_terminals(&self) -> PathBuf {
        self.config_home.join("xdg-terminals.list")
    }

    /// DELIMA-native `default-apps.conf` path.
    #[must_use]
    pub fn delima_conf(&self) -> PathBuf {
        self.config_home.join("delima").join("default-apps.conf")
    }
}

/// Manager for the three default-app config files.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DefaultApps {
    paths: DefaultAppsPaths,
}

impl DefaultApps {
    /// Builds a manager rooted at an explicit config home.
    #[must_use]
    pub fn new(config_home: impl Into<PathBuf>) -> Self {
        Self {
            paths: DefaultAppsPaths::new(config_home),
        }
    }

    /// Builds a manager rooted at the current user's config home.
    #[must_use]
    pub fn from_env() -> Self {
        Self {
            paths: DefaultAppsPaths::from_env(),
        }
    }

    /// The paths this manager reads and writes.
    #[must_use]
    pub fn paths(&self) -> &DefaultAppsPaths {
        &self.paths
    }

    /// The currently configured desktop ID for `category`, if any.
    ///
    /// The file-manager choice follows GIO's resolution order inside the
    /// DELIMA session: `delima-mimeapps.list`, then the generic
    /// `mimeapps.list` (whose `Added Associations` fallback GIO also honours),
    /// rather than a possibly stale `default-apps.conf` seed.
    #[must_use]
    pub fn current(&self, category: Category) -> Option<String> {
        if category == Category::FileManager {
            let scoped = fs::read_to_string(self.paths.delima_mimeapps()).unwrap_or_default();
            if let Some(value) = scoped_file_manager_default(&scoped) {
                return Some(value);
            }
            let mimeapps = fs::read_to_string(self.paths.mimeapps()).unwrap_or_default();
            return generic_file_manager_default(&mimeapps);
        }
        let conf = fs::read_to_string(self.paths.delima_conf()).unwrap_or_default();
        if let Some(value) = parse_conf_value(&conf, category.key())
            && !value.is_empty()
        {
            return Some(value);
        }
        if category == Category::Terminal {
            let list = fs::read_to_string(self.paths.xdg_terminals()).unwrap_or_default();
            return parse_xdg_terminals_first(&list);
        }
        let mimeapps = fs::read_to_string(self.paths.mimeapps()).unwrap_or_default();
        category.mime_types().iter().find_map(|mime| {
            parse_ini_value(&mimeapps, "Default Applications", mime)
                .map(|value| first_desktop_id(&value))
                .filter(|value| !value.is_empty())
        })
    }

    /// Persists `desktop_id` as the default for `category`.
    ///
    /// When `sync_gio` is true and this manager targets the live config home
    /// (and the process is not mocked), `gio::AppInfo::set_as_default_for_type`
    /// is called first so GIO's cache stays coherent before the atomic rewrite.
    pub fn apply(
        &self,
        category: Category,
        desktop_id: &str,
        sync_gio: bool,
    ) -> Result<(), String> {
        let desktop_id = validate_desktop_id(desktop_id)?;
        let live_paths = self.paths == DefaultAppsPaths::from_env();
        // `set_as_default_for_type` writes the generic `mimeapps.list`, which
        // would leak a DELIMA-only file-manager choice into other desktops.
        // The scoped `delima-mimeapps.list` is read by GIO directly.
        if category != Category::FileManager
            && sync_gio
            && live_paths
            && !delima_system::mock()
            && !cfg!(test)
        {
            sync_gio_defaults(category, desktop_id)?;
        }

        if category == Category::Terminal {
            let path = self.paths.xdg_terminals();
            let existing = read_optional(&path)?;
            let updated = update_xdg_terminals_content(&existing, desktop_id);
            write_atomic(&path, &updated)
                .map_err(|error| format!("could not write {}: {error}", path.display()))?;
        } else if category == Category::FileManager {
            let path = self.paths.delima_mimeapps();
            let existing = read_optional(&path)?;
            // GLib ignores `[Added Associations]` in desktop-specific
            // mimeapps files, so the scoped file only carries the default.
            let updated = set_ini_value(
                &existing,
                "Default Applications",
                "inode/directory",
                desktop_id,
            );
            write_atomic(&path, &updated)
                .map_err(|error| format!("could not write {}: {error}", path.display()))?;
            // Old DELIMA versions seeded generic `mimeapps.list`. Remove only
            // the entries DELIMA itself owned, leaving user-managed values and
            // other desktops' handlers untouched.
            let shared = self.paths.mimeapps();
            let existing = read_optional(&shared)?;
            let cleaned = remove_legacy_file_manager_entries(&existing);
            if cleaned != existing {
                write_atomic(&shared, &cleaned)
                    .map_err(|error| format!("could not write {}: {error}", shared.display()))?;
            }
        } else {
            let path = self.paths.mimeapps();
            let existing = read_optional(&path)?;
            let updated = update_mimeapps_content(&existing, category, desktop_id);
            write_atomic(&path, &updated)
                .map_err(|error| format!("could not write {}: {error}", path.display()))?;
        }

        let path = self.paths.delima_conf();
        let existing = read_optional(&path)?;
        let updated = update_conf_content(&existing, category.key(), desktop_id);
        write_atomic(&path, &updated)
            .map_err(|error| format!("could not write {}: {error}", path.display()))?;
        Ok(())
    }

    /// Applies DELIMA's own file manager, terminal, and image viewer defaults.
    pub fn apply_delima_defaults(&self, sync_gio: bool) -> Result<(), String> {
        self.apply(Category::FileManager, DELIMA_FILES_DESKTOP, sync_gio)?;
        self.apply(Category::Terminal, DELIMA_TERMINAL_DESKTOP, sync_gio)?;
        self.apply(Category::ImageViewer, DELIMA_VIEWER_DESKTOP, sync_gio)?;
        Ok(())
    }
}

fn read_optional(path: &Path) -> Result<String, String> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(error) => Err(format!("could not read {}: {error}", path.display())),
    }
}

fn validate_desktop_id(desktop_id: &str) -> Result<&str, String> {
    let trimmed = desktop_id.trim();
    if trimmed.is_empty() {
        return Err("desktop ID is empty".to_string());
    }
    if trimmed
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || c == '/' || c == '\\' || c == '=')
    {
        return Err(format!("invalid desktop ID: {desktop_id:?}"));
    }
    Ok(trimmed)
}

/// Writes `content` through a temporary sibling and renames it into place.
pub fn write_atomic(path: &Path, content: &str) -> std::io::Result<()> {
    static SERIAL: AtomicU64 = AtomicU64::new(0);
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "config".to_string());
    let serial = SERIAL.fetch_add(1, Ordering::Relaxed);
    let temp = path.with_file_name(format!(".{name}.{}.{serial}.tmp", std::process::id()));
    let result = (|| {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
        fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

fn section_name(line: &str) -> Option<&str> {
    let trimmed = line.trim();
    if trimmed.len() >= 2 && trimmed.starts_with('[') && trimmed.ends_with(']') {
        Some(trimmed[1..trimmed.len() - 1].trim())
    } else {
        None
    }
}

fn is_comment(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.starts_with('#') || trimmed.starts_with(';')
}

fn find_section_range(lines: &[String], section: &str) -> Option<(usize, usize)> {
    for (index, line) in lines.iter().enumerate() {
        if section_name(line).is_some_and(|name| name.eq_ignore_ascii_case(section)) {
            let end = lines
                .iter()
                .enumerate()
                .skip(index + 1)
                .find(|(_, candidate)| section_name(candidate).is_some())
                .map(|(offset, _)| offset)
                .unwrap_or(lines.len());
            return Some((index, end));
        }
    }
    None
}

/// Reads the first matching `key=` value inside `[section]`.
#[must_use]
pub fn parse_ini_value(content: &str, section: &str, key: &str) -> Option<String> {
    let mut current: Option<&str> = None;
    for line in content.lines() {
        if let Some(name) = section_name(line) {
            current = Some(name);
            continue;
        }
        let Some(active) = current else {
            continue;
        };
        if !active.eq_ignore_ascii_case(section) || is_comment(line) {
            continue;
        }
        if let Some((candidate, value)) = line.split_once('=')
            && candidate.trim().eq_ignore_ascii_case(key)
        {
            return Some(value.trim().to_string());
        }
    }
    None
}

fn set_ini_value(content: &str, section: &str, key: &str, value: &str) -> String {
    let mut lines: Vec<String> = content.lines().map(str::to_owned).collect();
    if let Some((header, mut end)) = find_section_range(&lines, section) {
        let mut found = None;
        for (index, line) in lines.iter().enumerate().take(end).skip(header + 1) {
            if is_comment(line) || line.trim().is_empty() {
                continue;
            }
            if let Some((candidate, _)) = line.split_once('=')
                && candidate.trim().eq_ignore_ascii_case(key)
            {
                found = Some(index);
                break;
            }
        }
        if let Some(index) = found {
            let key_text = lines[index]
                .split_once('=')
                .map(|(candidate, _)| candidate.trim())
                .unwrap_or(key);
            lines[index] = format!("{key_text}={value}");
        } else {
            while end > header + 1 && lines[end - 1].trim().is_empty() {
                end -= 1;
            }
            lines.insert(end, format!("{key}={value}"));
        }
    } else {
        if !lines.is_empty() && !lines.last().is_some_and(|line| line.trim().is_empty()) {
            lines.push(String::new());
        }
        lines.push(format!("[{section}]"));
        lines.push(format!("{key}={value}"));
    }
    join_lines(&lines)
}

fn join_lines(lines: &[String]) -> String {
    if lines.is_empty() {
        return String::new();
    }
    let mut out = lines.join("\n");
    out.push('\n');
    out
}

/// Reads the first `key=value` entry from a sectionless key/value file.
#[must_use]
pub fn parse_conf_value(content: &str, key: &str) -> Option<String> {
    for line in content.lines() {
        if is_comment(line) || section_name(line).is_some() {
            continue;
        }
        if let Some((candidate, value)) = line.split_once('=')
            && candidate.trim() == key
        {
            let value = value.trim();
            let value = value
                .strip_prefix('"')
                .and_then(|inner| inner.strip_suffix('"'))
                .or_else(|| {
                    value
                        .strip_prefix('\'')
                        .and_then(|inner| inner.strip_suffix('\''))
                })
                .unwrap_or(value);
            return Some(value.trim().to_string());
        }
    }
    None
}

/// Updates or appends `key=value` in a `key=value` file, preserving comments
/// and every unrelated key.
pub fn update_conf_content(content: &str, key: &str, value: &str) -> String {
    let mut lines: Vec<String> = content.lines().map(str::to_owned).collect();
    let mut found = None;
    for (index, line) in lines.iter().enumerate() {
        if is_comment(line) || section_name(line).is_some() {
            continue;
        }
        if let Some((candidate, _)) = line.split_once('=')
            && candidate.trim() == key
        {
            found = Some(index);
            break;
        }
    }
    if let Some(index) = found {
        let key_text = lines[index]
            .split_once('=')
            .map(|(candidate, _)| candidate.trim())
            .unwrap_or(key);
        lines[index] = format!("{key_text}={value}");
    } else {
        while lines.last().is_some_and(|line| line.trim().is_empty()) {
            lines.pop();
        }
        lines.push(format!("{key}={value}"));
    }
    join_lines(&lines)
}

fn first_desktop_id(value: &str) -> String {
    value
        .split(';')
        .map(str::trim)
        .find(|part| !part.is_empty())
        .unwrap_or_default()
        .to_string()
}

fn ini_first_desktop_id(content: &str, section: &str, mime: &str) -> Option<String> {
    parse_ini_value(content, section, mime)
        .map(|value| first_desktop_id(&value))
        .filter(|value| !value.is_empty())
}

fn scoped_file_manager_default(content: &str) -> Option<String> {
    ini_first_desktop_id(content, "Default Applications", "inode/directory")
}

fn generic_file_manager_default(content: &str) -> Option<String> {
    ini_first_desktop_id(content, "Default Applications", "inode/directory")
        .or_else(|| ini_first_desktop_id(content, "Added Associations", "inode/directory"))
}

fn merge_added_association(existing: Option<&str>, desktop_id: &str) -> String {
    let mut ids: Vec<String> = Vec::new();
    if let Some(existing) = existing {
        for part in existing.split(';') {
            let part = part.trim();
            if !part.is_empty() && part != desktop_id && !ids.iter().any(|id| id == part) {
                ids.push(part.to_string());
            }
        }
    }
    let mut out = String::from(desktop_id);
    out.push(';');
    for id in ids {
        out.push_str(&id);
        out.push(';');
    }
    out
}

fn legacy_file_manager_id(id: &str) -> bool {
    matches!(id, "delima-files.desktop" | "cherry-files.desktop")
}

fn legacy_file_manager_key(key: &str) -> bool {
    key.eq_ignore_ascii_case("inode/directory") || key.eq_ignore_ascii_case("x-scheme-handler/file")
}

fn split_desktop_ids(value: &str) -> Vec<&str> {
    value
        .split(';')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect()
}

fn is_single_legacy_file_manager(value: &str) -> bool {
    let ids = split_desktop_ids(value);
    ids.len() == 1 && legacy_file_manager_id(ids[0])
}

/// Strips a leading DELIMA/CHERRY file-manager ID from an `Added Associations`
/// list. Older DELIMA versions prepended their handler, so a leading legacy ID
/// is attributable to DELIMA; other handlers survive, while a legacy ID later
/// in the list is left as the ambiguous user choice it is.
fn strip_leading_legacy_file_manager(value: &str) -> Option<String> {
    let ids = split_desktop_ids(value);
    let first = *ids.first()?;
    if !legacy_file_manager_id(first) {
        return None;
    }
    let mut remaining = ids.as_slice();
    while let Some((first, rest)) = remaining.split_first()
        && legacy_file_manager_id(first)
    {
        remaining = rest;
    }
    if remaining.is_empty() {
        Some(String::new())
    } else {
        Some(format!("{};", remaining.join(";")))
    }
}

/// Removes legacy generic associations that can be identified as
/// DELIMA-generated.
///
/// Older DELIMA versions seeded `[Default Applications]` with *both*
/// `inode/directory` and `x-scheme-handler/file` set to their file manager, and
/// prepended their desktop ID to `[Added Associations]`. Cleanup therefore:
/// - removes a legacy generic `x-scheme-handler/file` default outright, since
///   DELIMA no longer registers as a generic `file://` handler;
/// - removes `inode/directory` only when it forms that legacy pair with
///   `x-scheme-handler/file`; a lone
///   `inode/directory=delima-files.desktop` (or a multi-entry list) is
///   preserved as an ambiguous explicit user choice;
/// - strips legacy file-manager IDs only from the *front* of
///   `[Added Associations]` lists for those keys, keeping every other handler;
/// - leaves every unrelated MIME association, section and comment untouched.
#[must_use]
pub fn remove_legacy_file_manager_entries(content: &str) -> String {
    let legacy_default_pair = [
        parse_ini_value(content, "Default Applications", "inode/directory"),
        parse_ini_value(content, "Default Applications", "x-scheme-handler/file"),
    ]
    .iter()
    .all(|value| value.as_deref().is_some_and(is_single_legacy_file_manager));

    let mut out: Vec<String> = Vec::new();
    let mut section: Option<String> = None;
    for line in content.lines() {
        if let Some(name) = section_name(line) {
            section = Some(name.to_string());
            out.push(line.to_string());
            continue;
        }
        let active = section.as_deref();
        if let Some((key, value)) = line.split_once('=')
            && !is_comment(line)
            && legacy_file_manager_key(key.trim())
        {
            if active.is_some_and(|name| name.eq_ignore_ascii_case("Default Applications")) {
                if key.trim().eq_ignore_ascii_case("x-scheme-handler/file")
                    && is_single_legacy_file_manager(value)
                {
                    continue;
                }
                if key.trim().eq_ignore_ascii_case("inode/directory")
                    && legacy_default_pair
                    && is_single_legacy_file_manager(value)
                {
                    continue;
                }
            }
            if active.is_some_and(|name| name.eq_ignore_ascii_case("Added Associations"))
                && let Some(kept) = strip_leading_legacy_file_manager(value)
            {
                if kept.is_empty() {
                    continue;
                }
                out.push(format!("{}={kept}", key.trim_end()));
                continue;
            }
        }
        out.push(line.to_string());
    }
    join_lines(&out)
}

/// Returns `content` with `[Default Applications]` and `[Added Associations]`
/// updated for every MIME type of `category`.
#[must_use]
pub fn update_mimeapps_content(content: &str, category: Category, desktop_id: &str) -> String {
    let mut out = content.to_string();
    for mime in category.mime_types() {
        out = set_ini_value(&out, "Default Applications", mime, desktop_id);
        let existing = parse_ini_value(&out, "Added Associations", mime);
        let merged = merge_added_association(existing.as_deref(), desktop_id);
        out = set_ini_value(&out, "Added Associations", mime, &merged);
    }
    out
}

/// The first non-comment entry of `xdg-terminals.list`.
#[must_use]
pub fn parse_xdg_terminals_first(content: &str) -> Option<String> {
    content
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with('#'))
        .map(str::to_owned)
}

/// Returns `content` with `desktop_id` as the first entry of
/// `xdg-terminals.list`, keeping comments and unrelated entries.
#[must_use]
pub fn update_xdg_terminals_content(content: &str, desktop_id: &str) -> String {
    let mut lines: Vec<&str> = content
        .lines()
        .filter(|line| line.trim() != desktop_id)
        .collect();
    let mut out = String::from(desktop_id);
    out.push('\n');
    for line in lines.drain(..) {
        out.push_str(line);
        out.push('\n');
    }
    out
}

fn sync_gio_defaults(category: Category, desktop_id: &str) -> Result<(), String> {
    if category.mime_types().is_empty() {
        return Ok(());
    }
    let all = gtk::gio::AppInfo::all();
    let app = all
        .iter()
        .find(|app| app.id().as_deref() == Some(desktop_id))
        .cloned()
        .or_else(|| {
            category.mime_types().iter().find_map(|mime| {
                gtk::gio::AppInfo::all_for_type(mime)
                    .into_iter()
                    .find(|app| app.id().as_deref() == Some(desktop_id))
            })
        });
    let Some(app) = app else {
        return Ok(());
    };
    for mime in category.mime_types() {
        if let Err(error) = app.set_as_default_for_type(mime) {
            return Err(format!("could not set {mime} default through GIO: {error}"));
        }
    }
    Ok(())
}

/// Parsed fields of a `.desktop` file's `[Desktop Entry]` group.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DesktopEntry {
    /// Desktop ID (filename relative to the applications directory).
    pub id: String,
    /// Untranslated `Name=` value.
    pub name: String,
    /// `Categories=` entries, trimmed.
    pub categories: Vec<String>,
    /// Whether the entry is explicitly hidden.
    pub hidden: bool,
    /// Whether the entry asked to stay out of menus.
    pub no_display: bool,
}

impl DesktopEntry {
    /// Whether the entry is a terminal emulator.
    #[must_use]
    pub fn is_terminal(&self) -> bool {
        self.categories
            .iter()
            .any(|category| category == "TerminalEmulator")
            && !self.hidden
    }
}

/// Parses the `[Desktop Entry]` group of one `.desktop` file.
#[must_use]
pub fn parse_desktop_entry(id: &str, content: &str) -> DesktopEntry {
    let mut entry = DesktopEntry {
        id: id.to_string(),
        ..DesktopEntry::default()
    };
    let mut in_entry = false;
    for line in content.lines() {
        let trimmed = line.trim();
        if let Some(section) = section_name(trimmed) {
            in_entry = section == "Desktop Entry";
            continue;
        }
        if !in_entry || trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((key, value)) = trimmed.split_once('=') else {
            continue;
        };
        let value = value.trim();
        match key.trim() {
            "Name" => {
                if entry.name.is_empty() {
                    entry.name = value.to_string();
                }
            }
            "Categories" => {
                entry.categories = value
                    .split(';')
                    .map(str::trim)
                    .filter(|part| !part.is_empty())
                    .map(str::to_owned)
                    .collect();
            }
            "Hidden" => entry.hidden = value.eq_ignore_ascii_case("true"),
            "NoDisplay" => entry.no_display = value.eq_ignore_ascii_case("true"),
            _ => {}
        }
    }
    entry
}

/// Standard application directories, in precedence order.
#[must_use]
pub fn application_dirs_from_env() -> Vec<PathBuf> {
    let data_home = std::env::var_os("XDG_DATA_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|value| !value.is_empty())
                .map(|home| PathBuf::from(home).join(".local").join("share"))
        });
    let data_dirs = std::env::var_os("XDG_DATA_DIRS").filter(|value| !value.is_empty());
    application_dirs(data_home.as_deref(), data_dirs.as_deref())
}

/// Builds the application directory search path from explicit XDG inputs.
#[must_use]
pub fn application_dirs(data_home: Option<&Path>, data_dirs: Option<&OsStr>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(home) = data_home {
        dirs.push(home.join("applications"));
    }
    if let Some(data_dirs) = data_dirs {
        for dir in std::env::split_paths(data_dirs) {
            let candidate = dir.join("applications");
            if !dirs.contains(&candidate) {
                dirs.push(candidate);
            }
        }
    } else {
        for fallback in ["/usr/local/share", "/usr/share"] {
            let candidate = PathBuf::from(fallback).join("applications");
            if !dirs.contains(&candidate) {
                dirs.push(candidate);
            }
        }
    }
    dirs
}

/// Scans `dirs` for `.desktop` entries; earlier directories win on duplicate
/// IDs. Hidden entries are included so callers can filter as needed.
#[must_use]
pub fn scan_desktop_entries(dirs: &[PathBuf]) -> Vec<DesktopEntry> {
    let mut entries = Vec::new();
    let mut seen = HashSet::new();
    for dir in dirs {
        let Ok(read_dir) = fs::read_dir(dir) else {
            continue;
        };
        let mut files: Vec<PathBuf> = read_dir
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.extension().and_then(OsStr::to_str) == Some("desktop"))
            .collect();
        files.sort();
        for path in files {
            let Some(file_name) = path.file_name().and_then(OsStr::to_str) else {
                continue;
            };
            if !seen.insert(file_name.to_string()) {
                continue;
            }
            let Ok(content) = fs::read_to_string(&path) else {
                continue;
            };
            let entry = parse_desktop_entry(file_name, &content);
            if !entry.name.is_empty() || !entry.categories.is_empty() {
                entries.push(entry);
            }
        }
    }
    entries
}

/// Terminal emulator entries from `entries`, with `delima-terminal.desktop`
/// first when present.
#[must_use]
pub fn terminal_entries(entries: &[DesktopEntry]) -> Vec<DesktopEntry> {
    let mut terminals: Vec<DesktopEntry> = entries
        .iter()
        .filter(|entry| entry.is_terminal())
        .cloned()
        .collect();
    terminals.sort_by(|left, right| {
        let left_rank = left.id != DELIMA_TERMINAL_DESKTOP;
        let right_rank = right.id != DELIMA_TERMINAL_DESKTOP;
        left_rank
            .cmp(&right_rank)
            .then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase()))
            .then_with(|| left.id.cmp(&right.id))
    });
    terminals
}

/// Indexes entries by desktop ID.
#[must_use]
pub fn entries_by_id(entries: &[DesktopEntry]) -> HashMap<String, DesktopEntry> {
    entries
        .iter()
        .map(|entry| (entry.id.clone(), entry.clone()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch_home(name: &str) -> PathBuf {
        static SERIAL: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "delima-settings-default-apps-{}-{name}-{}",
            std::process::id(),
            SERIAL.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&path);
        path
    }

    #[test]
    fn mimeapps_update_preserves_unrelated_sections_and_mime_types() {
        let original = "\
# user comment
[Default Applications]
text/plain=old-editor.desktop
inode/directory=nautilus.desktop

[Added Associations]
inode/directory=nautilus.desktop;dolphin.desktop;
text/plain=old-editor.desktop;

[Removed Associations]
image/png=bad.desktop

[Custom Section]
keep=me
";
        let updated =
            update_mimeapps_content(original, Category::FileManager, "delima-files.desktop");

        assert!(updated.contains("# user comment"));
        assert!(updated.contains("[Custom Section]\nkeep=me"));
        assert!(updated.contains("[Removed Associations]\nimage/png=bad.desktop"));
        assert!(updated.contains("text/plain=old-editor.desktop"));
        assert_eq!(
            parse_ini_value(&updated, "Default Applications", "inode/directory").as_deref(),
            Some("delima-files.desktop")
        );
        assert_eq!(
            parse_ini_value(&updated, "Default Applications", "x-scheme-handler/file").as_deref(),
            None,
            "file manager update must not claim generic file:// handling"
        );
        assert_eq!(
            parse_ini_value(&updated, "Added Associations", "inode/directory").as_deref(),
            Some("delima-files.desktop;nautilus.desktop;dolphin.desktop;")
        );
        assert_eq!(
            parse_ini_value(&updated, "Added Associations", "x-scheme-handler/file").as_deref(),
            None
        );
        assert_eq!(
            parse_ini_value(&updated, "Added Associations", "text/plain").as_deref(),
            Some("old-editor.desktop;")
        );
        // Re-applying the same choice is idempotent, including the added list.
        assert_eq!(
            update_mimeapps_content(&updated, Category::FileManager, "delima-files.desktop"),
            updated
        );
    }

    #[test]
    fn mimeapps_update_creates_missing_sections_and_replaces_existing_key() {
        let created = update_mimeapps_content("", Category::Browser, "firefox.desktop");
        assert!(created.contains("[Default Applications]"));
        assert!(created.contains("[Added Associations]"));
        for mime in Category::Browser.mime_types() {
            assert_eq!(
                parse_ini_value(&created, "Default Applications", mime).as_deref(),
                Some("firefox.desktop")
            );
            assert_eq!(
                parse_ini_value(&created, "Added Associations", mime).as_deref(),
                Some("firefox.desktop;")
            );
        }

        let replaced = update_mimeapps_content(
            "[Default Applications]\ntext/plain=old.desktop\n",
            Category::Editor,
            "new.desktop",
        );
        assert_eq!(
            parse_ini_value(&replaced, "Default Applications", "text/plain").as_deref(),
            Some("new.desktop")
        );
        assert!(replaced.contains("text/plain=new.desktop"));
        assert!(!replaced.contains("old.desktop"));
    }

    #[test]
    fn default_apps_conf_round_trips_and_keeps_unrelated_keys() {
        let original = "# DELIMA defaults\nbrowser=firefox.desktop\nfile_manager=dolphin.desktop\n";
        let updated = update_conf_content(original, "file_manager", "delima-files.desktop");
        assert!(updated.contains("# DELIMA defaults"));
        assert!(updated.contains("browser=firefox.desktop"));
        assert_eq!(
            parse_conf_value(&updated, "file_manager").as_deref(),
            Some("delima-files.desktop")
        );
        assert_eq!(
            parse_conf_value(&updated, "browser").as_deref(),
            Some("firefox.desktop")
        );

        let appended = update_conf_content(&updated, "terminal", "delima-terminal.desktop");
        assert_eq!(
            parse_conf_value(&appended, "terminal").as_deref(),
            Some("delima-terminal.desktop")
        );
        assert_eq!(
            parse_conf_value(&appended, "file_manager").as_deref(),
            Some("delima-files.desktop")
        );
        assert_eq!(
            parse_conf_value(&appended, "browser").as_deref(),
            Some("firefox.desktop")
        );
    }

    #[test]
    fn xdg_terminals_round_trips_prepends_and_preserves_comments() {
        let original = "# preferred terminals\nkitty.desktop\nfoot.desktop\n";
        let updated = update_xdg_terminals_content(original, "delima-terminal.desktop");
        assert_eq!(
            updated,
            "delima-terminal.desktop\n# preferred terminals\nkitty.desktop\nfoot.desktop\n"
        );
        assert_eq!(
            parse_xdg_terminals_first(&updated).as_deref(),
            Some("delima-terminal.desktop")
        );
        let again = update_xdg_terminals_content(&updated, "delima-terminal.desktop");
        assert_eq!(again, updated);
        let switched = update_xdg_terminals_content(&updated, "kitty.desktop");
        assert_eq!(
            switched,
            "kitty.desktop\ndelima-terminal.desktop\n# preferred terminals\nfoot.desktop\n"
        );
        assert_eq!(
            parse_xdg_terminals_first(&switched).as_deref(),
            Some("kitty.desktop")
        );
    }

    #[test]
    fn apply_writes_atomically_and_preserves_unrelated_files() {
        let home = scratch_home("atomic");
        let apps = DefaultApps::new(&home);
        fs::create_dir_all(home.join("delima")).unwrap();
        fs::write(
            apps.paths().mimeapps(),
            "# keep\n[Default Applications]\ntext/plain=vim.desktop\n\n[Other]\nfoo=bar\n",
        )
        .unwrap();
        fs::write(apps.paths().xdg_terminals(), "# keep list\nkitty.desktop\n").unwrap();
        fs::write(
            apps.paths().delima_conf(),
            "# keep conf\nbrowser=firefox.desktop\n",
        )
        .unwrap();

        apps.apply(Category::Terminal, "delima-terminal.desktop", false)
            .unwrap();
        apps.apply(Category::FileManager, "delima-files.desktop", false)
            .unwrap();

        let mimeapps = fs::read_to_string(apps.paths().mimeapps()).unwrap();
        assert!(mimeapps.contains("# keep"));
        assert!(mimeapps.contains("[Other]\nfoo=bar"));
        assert!(mimeapps.contains("text/plain=vim.desktop"));
        assert_eq!(
            parse_ini_value(&mimeapps, "Default Applications", "inode/directory").as_deref(),
            None,
            "generic mimeapps.list must not receive DELIMA's folder choice"
        );
        assert_eq!(
            parse_ini_value(&mimeapps, "Default Applications", "x-scheme-handler/file").as_deref(),
            None
        );
        let scoped = fs::read_to_string(apps.paths().delima_mimeapps()).unwrap();
        assert_eq!(
            parse_ini_value(&scoped, "Default Applications", "inode/directory").as_deref(),
            Some("delima-files.desktop")
        );
        assert_eq!(
            parse_ini_value(&scoped, "Default Applications", "x-scheme-handler/file").as_deref(),
            None
        );

        let terminals = fs::read_to_string(apps.paths().xdg_terminals()).unwrap();
        assert_eq!(
            terminals,
            "delima-terminal.desktop\n# keep list\nkitty.desktop\n"
        );

        let conf = fs::read_to_string(apps.paths().delima_conf()).unwrap();
        assert!(conf.contains("# keep conf"));
        assert_eq!(
            parse_conf_value(&conf, "browser").as_deref(),
            Some("firefox.desktop")
        );
        assert_eq!(
            parse_conf_value(&conf, "file_manager").as_deref(),
            Some("delima-files.desktop")
        );
        assert_eq!(
            parse_conf_value(&conf, "terminal").as_deref(),
            Some("delima-terminal.desktop")
        );
        assert_eq!(
            apps.current(Category::FileManager).as_deref(),
            Some("delima-files.desktop")
        );
        assert_eq!(
            apps.current(Category::Terminal).as_deref(),
            Some("delima-terminal.desktop")
        );

        // No temporary siblings left behind.
        for entry in fs::read_dir(&home).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            assert!(!name.ends_with(".tmp"), "stray temp file {name}");
        }
        let delima_dir = home.join("delima");
        for entry in fs::read_dir(&delima_dir).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            assert!(!name.ends_with(".tmp"), "stray temp file {name}");
        }

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn apply_delima_defaults_populates_all_three_files() {
        let home = scratch_home("delima-defaults");
        let apps = DefaultApps::new(&home);
        apps.apply_delima_defaults(false).unwrap();
        let scoped = fs::read_to_string(apps.paths().delima_mimeapps()).unwrap();
        assert_eq!(
            parse_ini_value(&scoped, "Default Applications", "inode/directory").as_deref(),
            Some(DELIMA_FILES_DESKTOP)
        );
        assert_eq!(
            parse_ini_value(&scoped, "Default Applications", "x-scheme-handler/file").as_deref(),
            None
        );
        let generic = fs::read_to_string(apps.paths().mimeapps()).unwrap_or_default();
        assert_eq!(
            parse_ini_value(&generic, "Default Applications", "inode/directory").as_deref(),
            None
        );
        assert_eq!(
            fs::read_to_string(apps.paths().xdg_terminals()).unwrap(),
            format!("{DELIMA_TERMINAL_DESKTOP}\n")
        );
        let conf = fs::read_to_string(apps.paths().delima_conf()).unwrap();
        assert_eq!(
            parse_conf_value(&conf, "file_manager").as_deref(),
            Some(DELIMA_FILES_DESKTOP)
        );
        assert_eq!(
            parse_conf_value(&conf, "terminal").as_deref(),
            Some(DELIMA_TERMINAL_DESKTOP)
        );
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn ambiguous_legacy_entries_are_preserved() {
        let lone_directory_default =
            "[Default Applications]\ninode/directory=delima-files.desktop\n";
        assert_eq!(
            remove_legacy_file_manager_entries(lone_directory_default),
            lone_directory_default,
            "a lone generic directory default may be an explicit user choice"
        );

        let added_later = "\
[Added Associations]
inode/directory=nautilus.desktop;delima-files.desktop;
text/plain=vim.desktop;
";
        assert_eq!(
            remove_legacy_file_manager_entries(added_later),
            added_later,
            "a legacy handler later in Added Associations is ambiguous"
        );

        let legacy_file_handler = "\
[Default Applications]
inode/directory=nautilus.desktop
x-scheme-handler/file=delima-files.desktop
";
        let cleaned = remove_legacy_file_manager_entries(legacy_file_handler);
        assert_eq!(
            parse_ini_value(&cleaned, "Default Applications", "inode/directory").as_deref(),
            Some("nautilus.desktop"),
            "the explicit generic directory default must survive"
        );
        assert_eq!(
            parse_ini_value(&cleaned, "Default Applications", "x-scheme-handler/file"),
            None,
            "the legacy generic file:// handler must be removed"
        );
    }

    #[test]
    fn legacy_generic_file_manager_entries_are_removed_but_user_values_stay() {
        let legacy = "\
# keep
[Default Applications]
inode/directory=delima-files.desktop
x-scheme-handler/file=cherry-files.desktop
text/plain=vim.desktop

[Added Associations]
inode/directory=delima-files.desktop;nautilus.desktop;
x-scheme-handler/file=cherry-files.desktop;
text/plain=vim.desktop;

[Removed Associations]
image/png=bad.desktop
";
        let cleaned = remove_legacy_file_manager_entries(legacy);
        assert!(cleaned.contains("# keep"));
        assert_eq!(
            parse_ini_value(&cleaned, "Default Applications", "inode/directory"),
            None
        );
        assert_eq!(
            parse_ini_value(&cleaned, "Default Applications", "x-scheme-handler/file"),
            None
        );
        assert_eq!(
            parse_ini_value(&cleaned, "Default Applications", "text/plain").as_deref(),
            Some("vim.desktop")
        );
        assert_eq!(
            parse_ini_value(&cleaned, "Added Associations", "inode/directory").as_deref(),
            Some("nautilus.desktop;")
        );
        assert_eq!(
            parse_ini_value(&cleaned, "Added Associations", "x-scheme-handler/file"),
            None
        );
        assert_eq!(
            parse_ini_value(&cleaned, "Removed Associations", "image/png").as_deref(),
            Some("bad.desktop")
        );

        let user_managed = "\
[Default Applications]
inode/directory=nautilus.desktop
x-scheme-handler/file=other.desktop
[Added Associations]
inode/directory=delima-files.desktop;nautilus.desktop;
";
        let kept = remove_legacy_file_manager_entries(user_managed);
        assert_eq!(
            parse_ini_value(&kept, "Default Applications", "inode/directory").as_deref(),
            Some("nautilus.desktop")
        );
        assert_eq!(
            parse_ini_value(&kept, "Default Applications", "x-scheme-handler/file").as_deref(),
            Some("other.desktop")
        );
        assert_eq!(
            parse_ini_value(&kept, "Added Associations", "inode/directory").as_deref(),
            Some("nautilus.desktop;")
        );

        let multi =
            "[Default Applications]\ninode/directory=delima-files.desktop;nautilus.desktop;\n";
        assert_eq!(
            remove_legacy_file_manager_entries(multi),
            multi,
            "a user-authored multi-entry default must not be treated as DELIMA-owned"
        );
    }

    #[test]
    fn current_file_manager_follows_gio_resolution() {
        let home = scratch_home("current-file-manager");
        let apps = DefaultApps::new(&home);
        fs::create_dir_all(home.join("delima")).unwrap();
        // A stale DELIMA-native seed must not hide the generic GIO choice.
        fs::write(
            apps.paths().delima_conf(),
            "file_manager=delima-files.desktop\n",
        )
        .unwrap();
        fs::write(
            apps.paths().mimeapps(),
            "[Default Applications]\ninode/directory=nautilus.desktop\n",
        )
        .unwrap();
        assert_eq!(
            apps.current(Category::FileManager).as_deref(),
            Some("nautilus.desktop")
        );
        // A scoped DELIMA choice wins, as it does in GIO.
        fs::write(
            apps.paths().delima_mimeapps(),
            "[Default Applications]\ninode/directory=dolphin.desktop\n",
        )
        .unwrap();
        assert_eq!(
            apps.current(Category::FileManager).as_deref(),
            Some("dolphin.desktop")
        );
        // Without a scoped choice, GIO falls back to Added Associations.
        fs::remove_file(apps.paths().delima_mimeapps()).unwrap();
        fs::write(
            apps.paths().mimeapps(),
            "[Added Associations]\ninode/directory=thunar.desktop;\n",
        )
        .unwrap();
        assert_eq!(
            apps.current(Category::FileManager).as_deref(),
            Some("thunar.desktop")
        );
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn applying_file_manager_cleans_only_legacy_generic_entries() {
        let home = scratch_home("cleanup");
        let apps = DefaultApps::new(&home);
        fs::create_dir_all(&home).unwrap();
        fs::write(
            apps.paths().mimeapps(),
            "[Default Applications]\ninode/directory=delima-files.desktop\nx-scheme-handler/file=delima-files.desktop\ntext/plain=vim.desktop\n",
        )
        .unwrap();
        apps.apply(Category::FileManager, "delima-files.desktop", false)
            .unwrap();
        let generic = fs::read_to_string(apps.paths().mimeapps()).unwrap();
        assert_eq!(
            parse_ini_value(&generic, "Default Applications", "inode/directory"),
            None
        );
        assert_eq!(
            parse_ini_value(&generic, "Default Applications", "x-scheme-handler/file"),
            None
        );
        assert_eq!(
            parse_ini_value(&generic, "Default Applications", "text/plain").as_deref(),
            Some("vim.desktop")
        );
        let scoped = fs::read_to_string(apps.paths().delima_mimeapps()).unwrap();
        assert_eq!(
            parse_ini_value(&scoped, "Default Applications", "inode/directory").as_deref(),
            Some("delima-files.desktop")
        );

        fs::write(
            apps.paths().mimeapps(),
            "[Default Applications]\ninode/directory=nautilus.desktop\n",
        )
        .unwrap();
        apps.apply(Category::FileManager, "delima-files.desktop", false)
            .unwrap();
        let generic = fs::read_to_string(apps.paths().mimeapps()).unwrap();
        assert_eq!(
            parse_ini_value(&generic, "Default Applications", "inode/directory").as_deref(),
            Some("nautilus.desktop"),
            "a user-managed generic file manager must be preserved"
        );
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn current_falls_back_to_mimeapps_and_xdg_terminals() {
        let home = scratch_home("fallback");
        let apps = DefaultApps::new(&home);
        fs::create_dir_all(&home).unwrap();
        fs::write(
            apps.paths().mimeapps(),
            "[Default Applications]\ntext/plain=gedit.desktop;other.desktop\n",
        )
        .unwrap();
        fs::write(
            apps.paths().xdg_terminals(),
            "# c\nfoot.desktop\nkitty.desktop\n",
        )
        .unwrap();
        assert_eq!(
            apps.current(Category::Editor).as_deref(),
            Some("gedit.desktop")
        );
        assert_eq!(
            apps.current(Category::Terminal).as_deref(),
            Some("foot.desktop")
        );
        assert_eq!(apps.current(Category::Browser), None);
        fs::write(
            apps.paths().delima_mimeapps(),
            "[Default Applications]\ninode/directory=delima-files.desktop\n",
        )
        .unwrap();
        assert_eq!(
            apps.current(Category::FileManager).as_deref(),
            Some("delima-files.desktop"),
            "scoped DELIMA choice wins over the generic file manager"
        );
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn invalid_desktop_ids_are_rejected_before_writing() {
        let home = scratch_home("invalid");
        let apps = DefaultApps::new(&home);
        assert!(apps.apply(Category::Browser, "", false).is_err());
        assert!(
            apps.apply(Category::Browser, "bad\ninjected=1", false)
                .is_err()
        );
        assert!(
            apps.apply(Category::Browser, "path/evil.desktop", false)
                .is_err()
        );
        assert!(!home.exists());
    }

    #[test]
    fn desktop_entry_parsing_and_terminal_priority() {
        let entries = vec![
            parse_desktop_entry(
                "foot.desktop",
                "[Desktop Entry]\nName=Foot\nCategories=System;TerminalEmulator;\n",
            ),
            parse_desktop_entry(
                "delima-terminal.desktop",
                "[Desktop Entry]\nName=Terminal\nCategories=System;TerminalEmulator;\n",
            ),
            parse_desktop_entry(
                "hidden.desktop",
                "[Desktop Entry]\nName=Hidden\nCategories=TerminalEmulator;\nHidden=true\n",
            ),
            parse_desktop_entry(
                "browser.desktop",
                "[Desktop Entry]\nName=Web\nCategories=Network;WebBrowser;\n",
            ),
        ];
        let terminals = terminal_entries(&entries);
        let ids: Vec<&str> = terminals.iter().map(|entry| entry.id.as_str()).collect();
        assert_eq!(ids, ["delima-terminal.desktop", "foot.desktop"]);
        assert!(entries[0].is_terminal());
        assert!(!entries[2].is_terminal());
        assert!(!entries[3].is_terminal());
    }

    #[test]
    fn preferred_desktop_names_delima_handlers() {
        assert_eq!(
            Category::FileManager.preferred_desktop(),
            Some(DELIMA_FILES_DESKTOP)
        );
        assert_eq!(
            Category::Terminal.preferred_desktop(),
            Some(DELIMA_TERMINAL_DESKTOP)
        );
        assert_eq!(
            Category::ImageViewer.preferred_desktop(),
            Some(DELIMA_VIEWER_DESKTOP)
        );
        assert_eq!(
            Category::ImageEditor.preferred_desktop(),
            Some(DELIMA_PAINT_DESKTOP)
        );
        assert_eq!(
            Category::MediaPlayer.preferred_desktop(),
            Some(DELIMA_MEDIA_DESKTOP)
        );
        assert_eq!(
            Category::DocumentViewer.preferred_desktop(),
            Some(DELIMA_READER_DESKTOP)
        );
        assert_eq!(
            Category::Calendar.preferred_desktop(),
            Some(DELIMA_CALENDAR_DESKTOP)
        );
        assert_eq!(Category::Browser.preferred_desktop(), None);
        assert_eq!(Category::Editor.preferred_desktop(), None);
    }

    #[test]
    fn calendar_category_and_extra_desktop_ids_are_available() {
        assert_eq!(Category::Calendar.key(), "calendar");
        assert_eq!(Category::Calendar.title(), "Calendar");
        assert_eq!(Category::Calendar.mime_types(), ["text/calendar"]);
        assert!(Category::ALL.contains(&Category::Calendar));
        assert_eq!(
            DELIMA_CALENDAR_DESKTOP,
            "delima-calendar.desktop"
        );
        assert_eq!(DELIMA_WIN_DESKTOP, "delima-win.desktop");
        assert_eq!(DELIMA_PAINT_DESKTOP, "delima-paint.desktop");
        assert!(DELIMA_DESKTOP_IDS.contains(&DELIMA_CALENDAR_DESKTOP));
        assert!(DELIMA_DESKTOP_IDS.contains(&DELIMA_WIN_DESKTOP));
        assert!(DELIMA_DESKTOP_IDS.contains(&DELIMA_PAINT_DESKTOP));
        assert_eq!(DELIMA_DESKTOP_IDS.len(), 10);
    }
}
