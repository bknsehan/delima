//! Path handling: location-bar parsing, lexical normalization and breadcrumbs.
//!
//! Nothing here touches the filesystem. A location bar must accept typed text
//! and turn it into a path without resolving symlinks or touching the disk, so
//! the rules are pure and testable.

use std::path::{Component, Path, PathBuf};

/// One clickable segment of the breadcrumb bar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Crumb {
    /// Text shown on the button.
    pub label: String,
    /// Absolute path the button navigates to.
    pub path: PathBuf,
}

/// Expands a leading `~` against `home` and makes the result absolute.
///
/// Relative input resolves against `base`; a bare `~` becomes `home`.
pub fn parse_location(input: &str, base: &Path, home: &Path) -> PathBuf {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return base.to_path_buf();
    }
    let expanded = if trimmed == "~" {
        home.to_path_buf()
    } else if let Some(rest) = trimmed.strip_prefix("~/") {
        home.join(rest)
    } else {
        let candidate = PathBuf::from(trimmed);
        if candidate.is_absolute() {
            candidate
        } else {
            base.join(candidate)
        }
    };
    normalize(&expanded)
}

/// Renders `path` for the editable location entry, collapsing a leading home.
///
/// Typing is easier when the home directory shows as `~`, and it round-trips
/// through [`parse_location`].
#[must_use]
pub fn display_input(path: &Path, home: &Path) -> String {
    if path == home {
        return "~".to_string();
    }
    match path.strip_prefix(home) {
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => path.display().to_string(),
    }
}

/// Resolves `.` and `..` lexically, without consulting the filesystem.
///
/// `..` at the root stays at the root, which is what a location bar must do:
/// `/..` is `/`, not an error.
pub fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::RootDir => out.push(Path::new("/")),
            Component::CurDir => {}
            Component::ParentDir => {
                // Never pop past the root.
                if !out.pop() {
                    out.push(Path::new("/"));
                }
            }
            Component::Normal(name) => out.push(name),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from("/")
    } else {
        out
    }
}

/// How many trailing segments the breadcrumb bar shows before collapsing.
///
/// Four segments plus the `...` affordance fit the header at the window's
/// minimum width; anything deeper would push the toolbar controls.
pub const MAX_INLINE_CRUMBS: usize = 4;

/// The inline breadcrumb split: hidden ancestors behind `...`, then the tail.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CrumbLayout<'a> {
    /// Leading ancestors collapsed into the `...` button, root first.
    pub hidden: &'a [Crumb],
    /// Trailing segments drawn inline, oldest first.
    pub visible: &'a [Crumb],
}

impl CrumbLayout<'_> {
    /// Whether a `...` button is needed.
    #[must_use]
    pub fn collapsed(&self) -> bool {
        !self.hidden.is_empty()
    }
}

/// Splits `crumbs` so at most `max_visible` trailing segments stay inline.
///
/// The hidden slice always starts at the root, so the overflow popover can list
/// every ancestor from `/` (or the home directory) down to the current folder.
#[must_use]
pub fn layout_crumbs(crumbs: &[Crumb], max_visible: usize) -> CrumbLayout<'_> {
    let max_visible = max_visible.max(1);
    if crumbs.len() <= max_visible {
        return CrumbLayout {
            hidden: &[],
            visible: crumbs,
        };
    }
    let split = crumbs.len() - max_visible;
    CrumbLayout {
        hidden: &crumbs[..split],
        visible: &crumbs[split..],
    }
}

/// Splits an absolute path into breadcrumb segments.
///
/// The root is always the first crumb, so the bar can always navigate up to `/`.
pub fn breadcrumbs(path: &Path) -> Vec<Crumb> {
    let path = normalize(path);
    let mut crumbs = vec![Crumb {
        label: "/".to_string(),
        path: PathBuf::from("/"),
    }];
    let mut accumulated = PathBuf::from("/");
    for component in path.components() {
        if let Component::Normal(name) = component {
            accumulated.push(name);
            crumbs.push(Crumb {
                label: name.to_string_lossy().into_owned(),
                path: accumulated.clone(),
            });
        }
    }
    crumbs
}

/// Replaces a home-directory prefix with `~` for display.
pub fn display_path(path: &Path, home: &Path) -> String {
    if path == home {
        return "~".to_string();
    }
    match path.strip_prefix(home) {
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => path.display().to_string(),
    }
}

/// The directory a `--select` target lives in.
///
/// A directory selects itself, so `--select /tmp/dir` opens `/tmp/dir`.
pub fn selection_parent(target: &Path) -> PathBuf {
    if target.is_dir() {
        normalize(target)
    } else {
        target
            .parent()
            .map(normalize)
            .unwrap_or_else(|| PathBuf::from("/"))
    }
}

/// Directory names offered as sidebar places, in display order.
pub const PLACE_DIRS: [(&str, &str); 9] = [
    ("Home", ""),
    ("Desktop", "Desktop"),
    ("Documents", "Documents"),
    ("Downloads", "Downloads"),
    ("Projects", "Projects"),
    ("Pictures", "Pictures"),
    ("Music", "Music"),
    ("Videos", "Videos"),
    ("Trash", ""),
];

/// Resolves the user's trash directory under `data_home`.
pub fn trash_dir(data_home: &Path) -> PathBuf {
    data_home.join("Trash").join("files")
}

/// True when `name` should be hidden by default.
pub fn is_hidden_name(name: &str) -> bool {
    name.starts_with('.') && name != "." && name != ".."
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn location_input_round_trips_tilde() {
        let home = Path::new("/home/user");
        // Display collapses home to `~`, including the bare home case.
        assert_eq!(display_input(Path::new("/home/user"), home), "~");
        assert_eq!(
            display_input(Path::new("/home/user/Documents"), home),
            "~/Documents"
        );
        assert_eq!(display_input(Path::new("/srv/data"), home), "/srv/data");

        // And what is displayed parses back to the same folder.
        assert_eq!(parse_location("~", Path::new("/tmp"), home), home);
        assert_eq!(
            parse_location("~/Documents", Path::new("/tmp"), home),
            Path::new("/home/user/Documents")
        );
        assert_eq!(
            display_input(Path::new("/home/user"), home),
            "~",
            "bare home must not render as ~/."
        );
    }

    fn home() -> PathBuf {
        PathBuf::from("/home/tester")
    }

    #[test]
    fn expands_tilde_and_relative_input() {
        let home = home();
        assert_eq!(parse_location("~", &home, &home), home);
        assert_eq!(
            parse_location("~/Docs", &home, &home),
            PathBuf::from("/home/tester/Docs")
        );
        assert_eq!(
            parse_location("Docs", &PathBuf::from("/home/tester"), &home),
            PathBuf::from("/home/tester/Docs")
        );
        assert_eq!(
            parse_location("/usr/bin", &home, &home),
            PathBuf::from("/usr/bin")
        );
        assert_eq!(parse_location("   ", &home, &home), home);
    }

    #[test]
    fn normalizes_dot_segments_without_touching_disk() {
        assert_eq!(normalize(Path::new("/a/./b/../c")), PathBuf::from("/a/c"));
        assert_eq!(normalize(Path::new("/..")), PathBuf::from("/"));
        assert_eq!(normalize(Path::new("/../../a")), PathBuf::from("/a"));
        assert_eq!(normalize(Path::new("a/b/..")), PathBuf::from("a"));
        assert_eq!(normalize(Path::new("")), PathBuf::from("/"));
    }

    #[test]
    fn breadcrumbs_start_at_root_and_accumulate() {
        let crumbs = breadcrumbs(Path::new("/home/tester/Documents"));
        let labels: Vec<_> = crumbs.iter().map(|crumb| crumb.label.as_str()).collect();
        assert_eq!(labels, ["/", "home", "tester", "Documents"]);
        assert_eq!(crumbs[0].path, PathBuf::from("/"));
        assert_eq!(crumbs[3].path, PathBuf::from("/home/tester/Documents"));
    }

    #[test]
    fn breadcrumbs_of_root_is_just_root() {
        let crumbs = breadcrumbs(Path::new("/"));
        assert_eq!(crumbs.len(), 1);
        assert_eq!(crumbs[0].label, "/");
    }

    #[test]
    fn deep_paths_collapse_to_the_trailing_segments() {
        let crumbs = breadcrumbs(Path::new("/home/tester/src/delima/crates/tupai"));
        let layout = layout_crumbs(&crumbs, MAX_INLINE_CRUMBS);
        assert!(layout.collapsed());
        let hidden: Vec<_> = layout
            .hidden
            .iter()
            .map(|crumb| crumb.label.as_str())
            .collect();
        assert_eq!(hidden, ["/", "home", "tester"]);
        let visible: Vec<_> = layout
            .visible
            .iter()
            .map(|crumb| crumb.label.as_str())
            .collect();
        assert_eq!(visible, ["src", "delima", "crates", "tupai"]);
        assert_eq!(
            layout.hidden.len() + layout.visible.len(),
            crumbs.len(),
            "the popover still needs every ancestor"
        );

        // Shallow paths keep their root crumb inline.
        let shallow = breadcrumbs(Path::new("/home/tester"));
        let layout = layout_crumbs(&shallow, MAX_INLINE_CRUMBS);
        assert!(!layout.collapsed());
        assert_eq!(layout.visible.len(), shallow.len());

        // A nonsensical cap still keeps the current folder visible.
        let layout = layout_crumbs(&shallow, 0);
        assert_eq!(layout.visible.len(), 1);
    }

    #[test]
    fn breadcrumb_paths_are_clickable_ancestors() {
        let crumbs = breadcrumbs(Path::new("/a/b/c"));
        // Every crumb after the first is the parent of the next one.
        for window in crumbs.windows(2) {
            assert_eq!(window[1].path.parent(), Some(window[0].path.as_path()));
        }
    }

    #[test]
    fn display_path_shortens_home() {
        let home = home();
        assert_eq!(display_path(&home, &home), "~");
        assert_eq!(
            display_path(Path::new("/home/tester/Documents"), &home),
            "~/Documents"
        );
        assert_eq!(display_path(Path::new("/etc"), &home), "/etc");
    }

    #[test]
    fn hidden_names_are_dotfiles_only() {
        assert!(is_hidden_name(".bashrc"));
        assert!(!is_hidden_name("Documents"));
        assert!(!is_hidden_name("."));
        assert!(!is_hidden_name(".."));
    }

    #[test]
    fn trash_dir_follows_xdg_layout() {
        assert_eq!(
            trash_dir(Path::new("/home/tester/.local/share")),
            PathBuf::from("/home/tester/.local/share/Trash/files")
        );
    }

    #[test]
    fn selection_parent_of_a_missing_file_is_its_directory() {
        assert_eq!(
            selection_parent(Path::new("/tmp/definitely-missing-xyz/report.pdf")),
            PathBuf::from("/tmp/definitely-missing-xyz")
        );
        assert_eq!(selection_parent(Path::new("/")), PathBuf::from("/"));
    }
}
