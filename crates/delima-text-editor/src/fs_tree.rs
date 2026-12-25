//! Directory tree model, filtering, and external-change comparison helpers.
//!
//! Owned by Track 3 (pure filesystem logic + unit tests; no GTK widget code).

use std::collections::HashSet;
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

/// Maximum directory depth explored by [`collect_files_for_search`].
const MAX_SEARCH_DEPTH: usize = 12;

/// Returns whether `item` is a directory, following directory symlinks.
///
/// Broken symlinks and unreadable metadata are reported as non-directories so
/// callers never panic on them.
fn entry_is_dir(item: &std::fs::DirEntry) -> bool {
    match item.file_type() {
        Ok(file_type) if file_type.is_dir() => true,
        Ok(file_type) if file_type.is_symlink() => std::fs::metadata(item.path())
            .map(|meta| meta.is_dir())
            .unwrap_or(false),
        _ => false,
    }
}

/// Returns whether `path` is a regular file (or a symlink resolving to one).
fn entry_is_file(path: &Path) -> bool {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => std::fs::metadata(path)
            .map(|target| target.is_file())
            .unwrap_or(false),
        Ok(meta) => meta.is_file(),
        Err(_) => false,
    }
}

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
        let is_dir = entry_is_dir(&item);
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
            .then_with(|| a.name.cmp(&b.name))
    });
    Ok(entries)
}

/// Stateful folder tree model for the editor sidebar.
///
/// Holds the root directory, hidden-file preference, and the set of expanded
/// directories. [`FolderTree::visible_entries`] flattens the currently visible
/// part of the tree in depth-first order.
#[derive(Clone, Debug)]
pub struct FolderTree {
    root: PathBuf,
    show_hidden: bool,
    expanded: HashSet<PathBuf>,
}

impl FolderTree {
    /// Creates a collapsed tree rooted at `root`.
    pub fn new(root: PathBuf, show_hidden: bool) -> Self {
        Self {
            root,
            show_hidden,
            expanded: HashSet::new(),
        }
    }

    /// Root directory of this tree.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Whether dotfiles and [`DEFAULT_IGNORED_DIRS`] are shown.
    pub fn show_hidden(&self) -> bool {
        self.show_hidden
    }

    /// Updates the hidden-file preference.
    pub fn set_show_hidden(&mut self, show: bool) {
        self.show_hidden = show;
    }

    /// Whether `path` is currently expanded.
    pub fn is_expanded(&self, path: &Path) -> bool {
        self.expanded.contains(path)
    }

    /// Toggles the expanded state of directory `path`, returning the new state.
    ///
    /// Collapsing an already-expanded path always succeeds (even if the
    /// directory disappeared since it was expanded); expanding requires `path`
    /// to resolve to an existing directory.
    pub fn toggle_dir(&mut self, path: &Path) -> Result<bool, String> {
        if self.expanded.remove(path) {
            return Ok(false);
        }
        let meta = std::fs::metadata(path)
            .map_err(|error| format!("Could not access {}: {error}", path.display()))?;
        if !meta.is_dir() {
            return Err(format!("{} is not a directory", path.display()));
        }
        self.expanded.insert(path.to_path_buf());
        Ok(true)
    }

    /// Expands every ancestor directory between `self.root` and `file`.
    ///
    /// Does nothing when `file` is not inside the root. The file itself is not
    /// expanded, even if it is a directory.
    pub fn expand_to(&mut self, file: &Path) {
        if !file.starts_with(&self.root) {
            return;
        }
        let mut current = file.parent();
        while let Some(dir) = current {
            if dir == self.root || !dir.starts_with(&self.root) {
                break;
            }
            if dir.is_dir() {
                self.expanded.insert(dir.to_path_buf());
            }
            current = dir.parent();
        }
    }

    /// Flattens the currently visible tree in depth-first order.
    ///
    /// Children of each directory are directories-first, case-insensitive
    /// alphabetical. Unreadable subdirectories are skipped without error, and
    /// directory symlinks that would revisit an already-seen directory are not
    /// descended into, preventing loops.
    pub fn visible_entries(&self) -> Vec<TreeEntry> {
        let mut out = Vec::new();
        let mut visited = HashSet::new();
        let root_key = std::fs::canonicalize(&self.root).unwrap_or_else(|_| self.root.clone());
        visited.insert(root_key);
        self.flatten_dir(&self.root, 0, &mut visited, &mut out);
        out
    }

    fn flatten_dir(
        &self,
        dir: &Path,
        depth: usize,
        visited: &mut HashSet<PathBuf>,
        out: &mut Vec<TreeEntry>,
    ) {
        let Ok(children) = list_children(dir, self.show_hidden) else {
            return;
        };
        for mut child in children {
            let is_dir = child.is_dir;
            child.depth = depth;
            let expanded = is_dir && self.expanded.contains(&child.path);
            child.expanded = expanded;
            let path = child.path.clone();
            out.push(child);
            if is_dir && expanded {
                let key = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
                if visited.insert(key) {
                    self.flatten_dir(&path, depth + 1, visited, out);
                }
            }
        }
    }

    /// Drops expanded directories that no longer exist as directories.
    pub fn refresh(&mut self) {
        self.expanded.retain(|path| path.is_dir());
    }
}

/// Searches files under `root` whose relative path contains `query`
/// (case-insensitive), up to `max_results` matches.
///
/// Hidden entries and [`DEFAULT_IGNORED_DIRS`] are skipped unless `show_hidden`
/// is true. Traversal is bounded to [`MAX_SEARCH_DEPTH`] directory levels and
/// tracks canonical directory paths to avoid symlink loops; unreadable or
/// missing directories are skipped silently.
pub fn collect_files_for_search(
    root: &Path,
    query: &str,
    show_hidden: bool,
    max_results: usize,
) -> Vec<PathBuf> {
    let mut results = Vec::new();
    if max_results == 0 {
        return results;
    }
    let needle = query.to_lowercase();
    let mut visited = HashSet::new();
    let root_key = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    visited.insert(root_key);

    let mut stack = vec![(root.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        let Ok(children) = list_children(&dir, show_hidden) else {
            continue;
        };
        let mut subdirs = Vec::new();
        for entry in children {
            if entry.is_dir {
                if depth + 1 < MAX_SEARCH_DEPTH {
                    let key = std::fs::canonicalize(&entry.path)
                        .unwrap_or_else(|_| entry.path.clone());
                    if visited.insert(key) {
                        subdirs.push((entry.path, depth + 1));
                    }
                }
                continue;
            }
            if !entry_is_file(&entry.path) {
                continue;
            }
            let relative = entry.path.strip_prefix(root).unwrap_or(&entry.path);
            let relative = relative.to_string_lossy().to_lowercase();
            if relative.contains(&needle) {
                results.push(entry.path);
                if results.len() >= max_results {
                    return results;
                }
            }
        }
        // Push in reverse so the stack yields entries in the sorted order.
        for subdir in subdirs.into_iter().rev() {
            stack.push(subdir);
        }
    }
    results
}

/// Returns a symbolic icon name for the file type implied by `path`'s extension.
///
/// Falls back to `"text-x-generic-symbolic"` for unknown or missing extensions.
pub fn language_hint_for_path(path: &Path) -> &'static str {
    let Some(extension) = path.extension().and_then(|ext| ext.to_str()) else {
        return "text-x-generic-symbolic";
    };
    match extension.to_ascii_lowercase().as_str() {
        "rs" => "text-x-rust-symbolic",
        "py" | "pyw" | "pyi" => "text-x-python-symbolic",
        "js" | "mjs" | "cjs" => "text-x-javascript-symbolic",
        "jsx" => "text-x-javascript-symbolic",
        "ts" => "text-x-typescript-symbolic",
        "tsx" => "text-x-typescript-symbolic",
        "c" | "h" => "text-x-csrc-symbolic",
        "cc" | "cpp" | "cxx" | "c++" | "hpp" | "hh" | "hxx" => "text-x-c++src-symbolic",
        "cs" => "text-x-csharp-symbolic",
        "java" => "text-x-java-symbolic",
        "kt" | "kts" => "text-x-kotlin-symbolic",
        "go" => "text-x-go-symbolic",
        "rb" => "text-x-ruby-symbolic",
        "php" => "text-x-php-symbolic",
        "swift" => "text-x-swift-symbolic",
        "lua" => "text-x-lua-symbolic",
        "sh" | "bash" | "zsh" | "fish" => "text-x-script-symbolic",
        "html" | "htm" | "xhtml" => "text-html-symbolic",
        "css" | "scss" | "sass" | "less" => "text-css-symbolic",
        "json" | "jsonc" => "application-json-symbolic",
        "xml" | "xsl" | "xslt" => "application-xml-symbolic",
        "yaml" | "yml" => "application-x-yaml-symbolic",
        "toml" => "application-x-toml-symbolic",
        "ini" | "cfg" | "conf" => "text-x-generic-symbolic",
        "md" | "markdown" | "mdx" => "text-x-markdown-symbolic",
        "txt" | "text" | "log" => "text-plain-symbolic",
        "tex" | "latex" => "application-x-tex-symbolic",
        "sql" => "text-x-sql-symbolic",
        "csv" => "text-csv-symbolic",
        "png" | "jpg" | "jpeg" | "gif" | "bmp" | "webp" | "svg" | "ico" => {
            "image-x-generic-symbolic"
        }
        "pdf" => "application-pdf-symbolic",
        "zip" | "tar" | "gz" | "xz" | "bz2" | "7z" | "rar" => "package-x-generic-symbolic",
        _ => "text-x-generic-symbolic",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SERIAL: AtomicU64 = AtomicU64::new(0);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            let serial = SERIAL.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "delima-fs-tree-{}-{}-{}",
                std::process::id(),
                serial,
                label
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("create temp root");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }

        fn join(&self, rel: &str) -> PathBuf {
            self.path.join(rel)
        }

        fn mkdir(&self, rel: &str) -> PathBuf {
            let path = self.join(rel);
            std::fs::create_dir_all(&path).expect("create dir");
            path
        }

        fn write(&self, rel: &str, content: &str) -> PathBuf {
            let path = self.join(rel);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).expect("create parent");
            }
            std::fs::write(&path, content).expect("write file");
            path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn names(entries: &[TreeEntry]) -> Vec<&str> {
        entries.iter().map(|entry| entry.name.as_str()).collect()
    }

    fn depths(entries: &[TreeEntry]) -> Vec<usize> {
        entries.iter().map(|entry| entry.depth).collect()
    }

    #[test]
    fn sorting_and_hidden_ignored_filtering() {
        let tmp = TempDir::new("sorting");
        tmp.mkdir("Beta");
        tmp.mkdir("alpha");
        tmp.mkdir("target");
        tmp.mkdir(".hidden");
        tmp.write("Zeta.txt", "z");
        tmp.write("beta.txt", "b");
        tmp.write(".secret", "s");

        let visible = list_children(tmp.path(), false).expect("list children");
        assert_eq!(
            names(&visible),
            vec!["alpha", "Beta", "beta.txt", "Zeta.txt"]
        );
        assert!(visible[0].is_dir);
        assert!(visible[1].is_dir);
        assert!(!visible[2].is_dir);
        assert!(!visible[3].is_dir);
        assert!(visible.iter().all(|entry| entry.depth == 0 && !entry.expanded));

        let all = list_children(tmp.path(), true).expect("list all children");
        assert_eq!(
            names(&all),
            vec![
                ".hidden",
                "alpha",
                "Beta",
                "target",
                ".secret",
                "beta.txt",
                "Zeta.txt"
            ]
        );

        let mut tree = FolderTree::new(tmp.path().to_path_buf(), false);
        assert_eq!(tree.root(), tmp.path());
        assert!(!tree.show_hidden());
        assert_eq!(
            names(&tree.visible_entries()),
            vec!["alpha", "Beta", "beta.txt", "Zeta.txt"]
        );

        tree.set_show_hidden(true);
        assert!(tree.show_hidden());
        assert_eq!(
            names(&tree.visible_entries()),
            vec![
                ".hidden",
                "alpha",
                "Beta",
                "target",
                ".secret",
                "beta.txt",
                "Zeta.txt"
            ]
        );

        tree.set_show_hidden(false);
        assert_eq!(
            names(&tree.visible_entries()),
            vec!["alpha", "Beta", "beta.txt", "Zeta.txt"]
        );

        // Listing a missing directory reports an error instead of panicking.
        assert!(list_children(&tmp.join("missing"), false).is_err());
    }

    #[test]
    fn expand_collapse_depths_and_toggle_errors() {
        let tmp = TempDir::new("toggle");
        let a = tmp.mkdir("a");
        let b = tmp.mkdir("a/b");
        let c = tmp.mkdir("a/b/c");
        let file = tmp.write("a/b/c/file.txt", "x");
        tmp.write("a/x.txt", "x");
        tmp.write("z.txt", "z");

        let mut tree = FolderTree::new(tmp.path().to_path_buf(), false);
        let visible = tree.visible_entries();
        assert_eq!(names(&visible), vec!["a", "z.txt"]);
        assert_eq!(depths(&visible), vec![0, 0]);
        assert!(!visible[0].expanded);
        assert!(!tree.is_expanded(&a));

        assert_eq!(tree.toggle_dir(&a).expect("expand a"), true);
        assert!(tree.is_expanded(&a));
        let visible = tree.visible_entries();
        assert_eq!(names(&visible), vec!["a", "b", "x.txt", "z.txt"]);
        assert_eq!(depths(&visible), vec![0, 1, 1, 0]);
        assert!(visible[0].expanded);
        assert!(!visible[1].expanded);

        assert_eq!(tree.toggle_dir(&b).expect("expand b"), true);
        assert_eq!(tree.toggle_dir(&c).expect("expand c"), true);
        let visible = tree.visible_entries();
        assert_eq!(
            names(&visible),
            vec!["a", "b", "c", "file.txt", "x.txt", "z.txt"]
        );
        assert_eq!(depths(&visible), vec![0, 1, 2, 3, 1, 0]);
        assert!(visible[0].expanded);
        assert!(visible[1].expanded);
        assert!(visible[2].expanded);
        assert!(!visible[3].expanded);

        // Collapsing an ancestor hides descendants but preserves their state.
        assert_eq!(tree.toggle_dir(&a).expect("collapse a"), false);
        assert!(!tree.is_expanded(&a));
        assert!(tree.is_expanded(&b));
        assert!(tree.is_expanded(&c));
        let visible = tree.visible_entries();
        assert_eq!(names(&visible), vec!["a", "z.txt"]);
        assert_eq!(depths(&visible), vec![0, 0]);
        assert!(!visible[0].expanded);

        // Toggling non-directories and missing paths is an error.
        assert!(tree.toggle_dir(&file).is_err());
        assert!(tree.toggle_dir(&tmp.join("missing")).is_err());
        assert!(!tree.is_expanded(&file));
        assert!(!tree.is_expanded(&tmp.join("missing")));

        // A stale expanded directory collapses without touching the filesystem,
        // and re-expanding it reports an error.
        assert!(tree.is_expanded(&c));
        std::fs::remove_dir_all(&c).expect("remove c");
        assert_eq!(tree.toggle_dir(&c).expect("collapse deleted c"), false);
        assert!(!tree.is_expanded(&c));
        assert!(tree.toggle_dir(&c).is_err());
        assert!(!tree.is_expanded(&c));
    }

    #[test]
    fn expand_to_reveals_active_file() {
        let tmp = TempDir::new("expand-to");
        let a = tmp.mkdir("a");
        let b = tmp.mkdir("a/b");
        let c = tmp.mkdir("a/b/c");
        let file = tmp.write("a/b/c/file.txt", "x");
        let sibling = tmp.write("a/b/other.txt", "x");

        let mut tree = FolderTree::new(tmp.path().to_path_buf(), false);
        tree.expand_to(&file);
        assert!(tree.is_expanded(&a));
        assert!(tree.is_expanded(&b));
        assert!(tree.is_expanded(&c));

        let visible = tree.visible_entries();
        let found = visible
            .iter()
            .find(|entry| entry.path == file)
            .expect("active file visible");
        assert_eq!(found.depth, 3);
        assert!(!found.is_dir);
        assert!(!found.expanded);
        assert!(visible.iter().any(|entry| entry.path == sibling));

        // Paths outside the root are ignored.
        let outside = std::env::temp_dir().join(format!(
            "delima-fs-tree-outside-{}.txt",
            std::process::id()
        ));
        tree.expand_to(&outside);
        if let Some(parent) = outside.parent() {
            assert!(!tree.is_expanded(parent));
        }

        // A file directly under root needs no expansion; the root itself is
        // never added to the expanded set.
        let top = tmp.write("top.txt", "x");
        tree.expand_to(&top);
        assert!(!tree.is_expanded(tmp.path()));
        tree.expand_to(tmp.path());
        assert!(!tree.is_expanded(tmp.path()));
    }

    #[test]
    fn refresh_drops_deleted_directories() {
        let tmp = TempDir::new("refresh");
        let a = tmp.mkdir("a");
        let b = tmp.mkdir("a/b");
        let c = tmp.mkdir("c");
        let mut tree = FolderTree::new(tmp.path().to_path_buf(), false);
        assert_eq!(tree.toggle_dir(&a).expect("expand a"), true);
        assert_eq!(tree.toggle_dir(&b).expect("expand b"), true);
        assert_eq!(tree.toggle_dir(&c).expect("expand c"), true);

        std::fs::remove_dir_all(&b).expect("remove b");
        tree.refresh();
        assert!(tree.is_expanded(&a));
        assert!(!tree.is_expanded(&b));
        assert!(tree.is_expanded(&c));

        // A directory replaced by a regular file is also stale.
        std::fs::remove_dir_all(&c).expect("remove c");
        std::fs::write(&c, "not a dir").expect("replace c with file");
        tree.refresh();
        assert!(!tree.is_expanded(&c));

        std::fs::remove_dir_all(&a).expect("remove a");
        tree.refresh();
        assert!(!tree.is_expanded(&a));
        let visible = tree.visible_entries();
        assert!(visible.iter().all(|entry| entry.path.exists()));
        assert!(names(&visible).contains(&"c"));
    }

    #[cfg(unix)]
    #[test]
    fn symlink_loops_are_not_followed() {
        use std::os::unix::fs::symlink;

        let tmp = TempDir::new("symlink");
        let sub = tmp.mkdir("sub");
        tmp.write("sub/file.txt", "x");
        let loop_link = sub.join("loop");
        symlink(tmp.path(), &loop_link).expect("symlink loop");
        let self_link = tmp.path().join("self");
        symlink(tmp.path(), &self_link).expect("symlink self");

        let mut tree = FolderTree::new(tmp.path().to_path_buf(), false);
        assert_eq!(tree.toggle_dir(&sub).expect("expand sub"), true);
        assert_eq!(tree.toggle_dir(&loop_link).expect("expand loop"), true);
        assert_eq!(tree.toggle_dir(&self_link).expect("expand self"), true);

        let visible = tree.visible_entries();
        assert!(
            visible.len() < 50,
            "tree flattening looped: {} entries",
            visible.len()
        );
        let self_entry = visible
            .iter()
            .find(|entry| entry.path == self_link)
            .expect("self link visible");
        assert_eq!(self_entry.depth, 0);
        assert!(self_entry.is_dir);
        assert!(self_entry.expanded);

        let loop_index = visible
            .iter()
            .position(|entry| entry.path == loop_link)
            .expect("loop link visible");
        assert_eq!(visible[loop_index].depth, 1);
        assert!(visible[loop_index].expanded);
        assert!(
            visible[loop_index + 1..]
                .iter()
                .all(|entry| entry.depth <= 1),
            "descendants leaked beneath symlink loop"
        );

        // Quick search must terminate and skip the loops too.
        let found = collect_files_for_search(tmp.path(), "file.txt", false, 100);
        assert_eq!(found, vec![sub.join("file.txt")]);
        let all = collect_files_for_search(tmp.path(), "", false, 1000);
        assert!(all.len() < 50, "search looped: {} results", all.len());

        // Broken symlinks are tolerated everywhere.
        let broken = tmp.path().join("broken");
        symlink(tmp.path().join("does-not-exist"), &broken).expect("broken symlink");
        let visible = tree.visible_entries();
        assert!(visible.iter().any(|entry| entry.path == broken));
        let all = collect_files_for_search(tmp.path(), "broken", false, 100);
        assert!(all.is_empty());
        let all = collect_files_for_search(tmp.path(), "", false, 1000);
        assert!(!all.iter().any(|path| path == &broken));
    }

    #[test]
    fn collect_files_for_search_filters_and_caps() {
        let tmp = TempDir::new("search");
        tmp.write("src/main.rs", "");
        tmp.write("src/lib.rs", "");
        tmp.write("docs/readme.md", "");
        tmp.write("README.MD", "");
        tmp.write(".env", "");
        tmp.write(".hidden/secret.rs", "");
        tmp.write("target/generated.rs", "");
        tmp.write("node_modules/pkg/index.js", "");

        let deep_ok = tmp.write(
            "d1/d2/d3/d4/d5/d6/d7/d8/d9/d10/d11/ok.txt",
            "",
        );
        tmp.write(
            "e1/e2/e3/e4/e5/e6/e7/e8/e9/e10/e11/e12/deep.txt",
            "",
        );

        // Query is case-insensitive and matched against relative paths.
        let mut found = collect_files_for_search(tmp.path(), "RS", false, 100);
        found.sort();
        let expected = vec![tmp.join("src/lib.rs"), tmp.join("src/main.rs")];
        assert_eq!(found, expected);
        assert_eq!(
            collect_files_for_search(tmp.path(), "MAIN", false, 100),
            vec![tmp.join("src/main.rs")]
        );
        assert_eq!(
            collect_files_for_search(tmp.path(), "docs/readme", false, 100),
            vec![tmp.join("docs/readme.md")]
        );

        // Hidden entries and ignored dirs are skipped unless show_hidden.
        assert!(collect_files_for_search(tmp.path(), "secret", false, 100).is_empty());
        assert!(collect_files_for_search(tmp.path(), "generated", false, 100).is_empty());
        assert!(collect_files_for_search(tmp.path(), "env", false, 100).is_empty());
        assert_eq!(
            collect_files_for_search(tmp.path(), "secret", true, 100),
            vec![tmp.join(".hidden/secret.rs")]
        );
        assert_eq!(
            collect_files_for_search(tmp.path(), "generated", true, 100),
            vec![tmp.join("target/generated.rs")]
        );
        assert_eq!(
            collect_files_for_search(tmp.path(), "env", true, 100),
            vec![tmp.join(".env")]
        );
        assert_eq!(
            collect_files_for_search(tmp.path(), "index.js", true, 100),
            vec![tmp.join("node_modules/pkg/index.js")]
        );

        // max_results caps output and zero disables it.
        assert_eq!(
            collect_files_for_search(tmp.path(), "rs", true, 1).len(),
            1
        );
        assert_eq!(
            collect_files_for_search(tmp.path(), "rs", true, 2).len(),
            2
        );
        assert!(
            collect_files_for_search(tmp.path(), "rs", true, 100).len() >= 4
        );
        assert!(collect_files_for_search(tmp.path(), "", false, 0).is_empty());

        // Depth limit: 11 nested dirs + file (12 components) is included,
        // 12 nested dirs + file (13 components) is excluded.
        assert_eq!(
            collect_files_for_search(tmp.path(), "ok.txt", false, 100),
            vec![deep_ok]
        );
        assert!(collect_files_for_search(tmp.path(), "deep.txt", false, 100).is_empty());

        // Missing root is empty, not a panic.
        assert!(
            collect_files_for_search(&tmp.join("missing"), "", false, 100).is_empty()
        );
    }

    #[test]
    fn language_hints_cover_common_extensions_and_fallback() {
        let cases = [
            ("main.rs", "text-x-rust-symbolic"),
            ("script.PY", "text-x-python-symbolic"),
            ("app.js", "text-x-javascript-symbolic"),
            ("component.tsx", "text-x-typescript-symbolic"),
            ("header.h", "text-x-csrc-symbolic"),
            ("engine.cpp", "text-x-c++src-symbolic"),
            ("Program.cs", "text-x-csharp-symbolic"),
            ("Main.java", "text-x-java-symbolic"),
            ("server.go", "text-x-go-symbolic"),
            ("run.sh", "text-x-script-symbolic"),
            ("index.html", "text-html-symbolic"),
            ("style.css", "text-css-symbolic"),
            ("data.json", "application-json-symbolic"),
            ("config.xml", "application-xml-symbolic"),
            ("settings.yaml", "application-x-yaml-symbolic"),
            ("Cargo.toml", "application-x-toml-symbolic"),
            ("README.md", "text-x-markdown-symbolic"),
            ("notes.txt", "text-plain-symbolic"),
            ("paper.tex", "application-x-tex-symbolic"),
            ("query.sql", "text-x-sql-symbolic"),
            ("sheet.csv", "text-csv-symbolic"),
            ("photo.PNG", "image-x-generic-symbolic"),
            ("manual.pdf", "application-pdf-symbolic"),
            ("bundle.zip", "package-x-generic-symbolic"),
        ];
        for (name, expected) in cases {
            assert_eq!(
                language_hint_for_path(Path::new(name)),
                expected,
                "unexpected hint for {name}"
            );
        }

        for name in ["Makefile", "file", "archive.unknown", ".gitignore", "dir/file"] {
            assert_eq!(
                language_hint_for_path(Path::new(name)),
                "text-x-generic-symbolic",
                "unexpected fallback for {name}"
            );
        }
    }
}
