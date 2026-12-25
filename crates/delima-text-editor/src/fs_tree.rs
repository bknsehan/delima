//! Directory tree model, filtering, and external-change comparison helpers.
//!
//! Owned by Track 3 (pure filesystem logic + unit tests; no GTK widget code).

use std::path::{Path, PathBuf};

/// One entry in the sidebar folder tree.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TreeEntry {
    pub path: PathBuf,
    pub name: String,
    pub is_dir: bool,
    pub depth: usize,
    pub expanded: bool,
}

/// Default ignored directory names when browsing project folders.
pub const DEFAULT_IGNORED_DIRS: &[&str] = &[".git", "target", "node_modules", "__pycache__"];

/// Lists direct children of `dir`, directories first, sorted case-insensitively.
pub fn list_children(dir: &Path, show_hidden: bool) -> Result<Vec<TreeEntry>, String> {
    let read = std::fs::read_dir(dir)
        .map_err(|error| format!("Could not read {}: {error}", dir.display()))?;
    let mut entries = Vec::new();
    for item in read.flatten() {
        let name = item.file_name().to_string_lossy().to_string();
        if !show_hidden && name.starts_with('.') {
            continue;
        }
        let is_dir = item.file_type().map(|ft| ft.is_dir()).unwrap_or(false);
        if is_dir && !show_hidden && DEFAULT_IGNORED_DIRS.contains(&name.as_str()) {
            continue;
        }
        entries.push(TreeEntry {
            path: item.path(),
            name,
            is_dir,
            depth: 0,
            expanded: false,
        });
    }
    entries.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
    });
    Ok(entries)
}
