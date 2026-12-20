//! Recently opened archives, persisted as one path per line under the user's
//! state directory so the welcome page can offer one-click reopen.

use std::path::{Path, PathBuf};

const MAX_RECENT: usize = 8;

/// Parses the persisted file, dropping empty/duplicate lines.
#[must_use]
pub fn parse_recent(text: &str) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let path = PathBuf::from(trimmed);
        if !paths.contains(&path) {
            paths.push(path);
        }
    }
    paths
}

/// Serializes recent paths, one per line.
#[must_use]
pub fn serialize_recent(paths: &[PathBuf]) -> String {
    let mut text = String::new();
    for path in paths {
        text.push_str(&path.to_string_lossy());
        text.push('\n');
    }
    text
}

/// Moves `path` to the front, deduplicating and capping the list.
pub fn push_recent(paths: &mut Vec<PathBuf>, path: &Path) {
    paths.retain(|existing| existing != path);
    paths.insert(0, path.to_path_buf());
    paths.truncate(MAX_RECENT);
}

/// Default state file: `$XDG_STATE_HOME/delima-archive/recent` or
/// `~/.local/state/delima-archive/recent`.
#[must_use]
pub fn recent_file_path() -> Option<PathBuf> {
    if let Some(state) = std::env::var_os("XDG_STATE_HOME")
        && !state.is_empty()
    {
        return Some(PathBuf::from(state).join("delima-archive").join("recent"));
    }
    let home = std::env::var_os("HOME")?;
    if home.is_empty() {
        return None;
    }
    Some(
        PathBuf::from(home)
            .join(".local")
            .join("state")
            .join("delima-archive")
            .join("recent"),
    )
}

/// Loads recent paths from `path`, keeping only entries that still exist.
#[must_use]
pub fn load_recent_from(path: &Path) -> Vec<PathBuf> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    parse_recent(&text)
        .into_iter()
        .filter(|entry| entry.is_file())
        .take(MAX_RECENT)
        .collect()
}

/// Saves recent paths to `path`, ignoring IO failures (recents are a
/// convenience, never a hard requirement).
pub fn save_recent_to(path: &Path, paths: &[PathBuf]) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(path, serialize_recent(paths));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_serializes_recent_paths() {
        let parsed = parse_recent("/a/one.zip\n\n/a/two.7z\n/a/one.zip\n  /b/three.tar.gz  \n");
        assert_eq!(
            parsed,
            vec![
                PathBuf::from("/a/one.zip"),
                PathBuf::from("/a/two.7z"),
                PathBuf::from("/b/three.tar.gz"),
            ]
        );
        let text = serialize_recent(&parsed);
        assert_eq!(text, "/a/one.zip\n/a/two.7z\n/b/three.tar.gz\n");
        assert_eq!(parse_recent(&text), parsed);
    }

    #[test]
    fn push_recent_moves_to_front_dedupes_and_caps() {
        let mut list = Vec::new();
        for index in 0..10 {
            push_recent(&mut list, Path::new(&format!("/tmp/archive-{index}.zip")));
        }
        assert_eq!(list.len(), MAX_RECENT);
        assert_eq!(list[0], PathBuf::from("/tmp/archive-9.zip"));
        push_recent(&mut list, Path::new("/tmp/archive-5.zip"));
        assert_eq!(list[0], PathBuf::from("/tmp/archive-5.zip"));
        assert_eq!(list.len(), MAX_RECENT);
        assert_eq!(
            list.iter()
                .filter(|path| path.ends_with("archive-5.zip"))
                .count(),
            1
        );
    }
}
