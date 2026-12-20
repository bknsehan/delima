//! User-pinned sidebar folders, persisted in `$XDG_CONFIG_HOME/delima/bookmarks.conf`.
//!
//! The file is one path per line, deduplicated and normalised lexically. Writes
//! go through a temporary file beside the target and an atomic rename, so a
//! crash mid-write can never truncate the bookmark list.

use std::path::{Path, PathBuf};

use crate::path::normalize;

/// The user's pinned sidebar folders, in display order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Bookmarks {
    paths: Vec<PathBuf>,
}

impl Bookmarks {
    /// Parses `bookmarks.conf` content.
    ///
    /// Blank lines and `#` comments are ignored; duplicate paths (after lexical
    /// normalisation) keep their first position.
    #[must_use]
    pub fn parse(content: &str) -> Self {
        let mut paths = Vec::new();
        for line in content.lines() {
            let line = line.trim_end_matches('\r').trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let path = normalize(Path::new(line));
            if !paths.contains(&path) {
                paths.push(path);
            }
        }
        Self { paths }
    }

    /// Renders the bookmarks back to `bookmarks.conf` form.
    #[must_use]
    pub fn render(&self) -> String {
        let mut out = String::new();
        for path in &self.paths {
            out.push_str(&path.to_string_lossy());
            out.push('\n');
        }
        out
    }

    /// The pinned paths in display order.
    #[must_use]
    pub fn paths(&self) -> &[PathBuf] {
        &self.paths
    }

    /// Whether `path` is already pinned.
    #[must_use]
    pub fn contains(&self, path: &Path) -> bool {
        let path = normalize(path);
        self.paths.contains(&path)
    }

    /// Pins `path`; returns whether the list changed.
    pub fn add(&mut self, path: &Path) -> bool {
        let path = normalize(path);
        if self.paths.contains(&path) {
            return false;
        }
        self.paths.push(path);
        true
    }

    /// Removes `path`; returns whether the list changed.
    pub fn remove(&mut self, path: &Path) -> bool {
        let path = normalize(path);
        let before = self.paths.len();
        self.paths.retain(|pinned| pinned != &path);
        self.paths.len() != before
    }

    /// Whether any folder is pinned.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.paths.is_empty()
    }
}

/// The bookmark file under `$XDG_CONFIG_HOME/delima/bookmarks.conf`.
#[must_use]
pub fn bookmarks_path(config_home: &Path) -> PathBuf {
    config_home.join("delima").join("bookmarks.conf")
}

/// Reads the bookmark file, returning an empty set when it is absent or unreadable.
#[must_use]
pub fn load_bookmarks(config_home: &Path) -> Bookmarks {
    std::fs::read_to_string(bookmarks_path(config_home))
        .map(|text| Bookmarks::parse(&text))
        .unwrap_or_default()
}

/// Writes the bookmark file atomically.
pub fn save_bookmarks(config_home: &Path, bookmarks: &Bookmarks) -> std::io::Result<()> {
    let path = bookmarks_path(config_home);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temporary = path.with_extension("conf.tmp");
    std::fs::write(&temporary, bookmarks.render())?;
    std::fs::rename(&temporary, &path)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "delima-files-bookmarks-{name}-{}-{:?}",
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
    fn parse_deduplicates_and_ignores_comments_and_blanks() {
        let parsed = Bookmarks::parse(
            "# my pins\n\n/home/tester/Projects\r\n/home/tester/Documents\n/home/tester/Projects\n",
        );
        assert_eq!(
            parsed.paths(),
            [
                PathBuf::from("/home/tester/Projects"),
                PathBuf::from("/home/tester/Documents")
            ]
        );
        // Trailing slashes and dot segments normalise to the same pin.
        let mut updated = parsed.clone();
        assert!(!updated.add(Path::new("/home/tester/Projects/")));
        assert!(updated.add(Path::new("/home/tester/Downloads")));
        assert!(updated.remove(Path::new("/home/tester/Documents")));
        assert!(!updated.remove(Path::new("/home/tester/Documents")));
    }

    #[test]
    fn render_round_trips_through_parse() {
        let mut bookmarks = Bookmarks::default();
        bookmarks.add(Path::new("/a b/projects"));
        bookmarks.add(Path::new("/c"));
        let rendered = bookmarks.render();
        assert_eq!(rendered, "/a b/projects\n/c\n");
        assert_eq!(Bookmarks::parse(&rendered), bookmarks);
    }

    #[test]
    fn save_and_load_use_atomic_config_file() {
        let scratch = Scratch::new("persist");
        let config = scratch.path();
        assert!(load_bookmarks(config).is_empty());

        let mut bookmarks = Bookmarks::default();
        bookmarks.add(Path::new("/home/tester/Projects"));
        bookmarks.add(Path::new("/home/tester/Pictures"));
        bookmarks.add(Path::new("/home/tester/Projects"));
        save_bookmarks(config, &bookmarks).expect("save bookmarks");

        let path = bookmarks_path(config);
        assert_eq!(path, config.join("delima/bookmarks.conf"));
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "/home/tester/Projects\n/home/tester/Pictures\n"
        );
        // The temporary file must not survive a successful save.
        assert!(!path.with_extension("conf.tmp").exists());
        assert_eq!(load_bookmarks(config), bookmarks);
    }
}
