//! Link detection under the pointer: `OSC 8` hyperlinks first, then URLs and
//! filesystem paths recognised in the visible text.

use std::path::{Path, PathBuf};

/// A clickable target.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LinkTarget {
    /// A web URL.
    Url(String),
    /// A local path, either absolute or relative to `base`.
    Path {
        /// Path as written in the terminal.
        raw: String,
        /// Directory relative paths resolve against.
        base: Option<PathBuf>,
    },
}

/// A span of one viewport line that is clickable.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LinkSpan {
    /// Row inside the viewport.
    pub row: usize,
    /// First cell.
    pub start: usize,
    /// One past the last cell.
    pub end: usize,
    /// Where the span points.
    pub target: LinkTarget,
}

impl LinkTarget {
    /// Whether this target is worth highlighting or opening.
    ///
    /// URLs and `OSC 8` hyperlinks are always valid. A filesystem path is only
    /// valid when it resolves to something that exists on disk, so a stray
    /// slash-word in compiler or log output never turns into a false link.
    #[must_use]
    pub fn is_clickable(&self) -> bool {
        match self {
            Self::Url(_) => true,
            Self::Path { raw, base } => resolve_path(raw, base.as_deref()).exists(),
        }
    }

    /// Resolved filesystem path for a local target.
    #[must_use]
    pub fn resolved_path(&self) -> Option<PathBuf> {
        match self {
            Self::Url(_) => None,
            Self::Path { raw, base } => Some(resolve_path(raw, base.as_deref())),
        }
    }
}

impl LinkSpan {
    /// Whether `column` falls inside the span.
    #[must_use]
    pub fn contains(&self, row: usize, column: usize) -> bool {
        self.row == row && column >= self.start && column < self.end
    }

    /// Whether this span points at a real, actionable target.
    #[must_use]
    pub fn is_clickable(&self) -> bool {
        self.target.is_clickable()
    }

    /// Directory to reveal in a file manager: the path itself when it is a
    /// directory, otherwise its parent.
    #[must_use]
    pub fn directory(&self) -> Option<PathBuf> {
        self.target.resolved_path().map(|path| directory_for(&path))
    }

    /// URI to hand to `gio::AppInfo`/`gtk::UriLauncher`.
    #[must_use]
    pub fn uri(&self) -> String {
        match &self.target {
            LinkTarget::Url(url) => url.clone(),
            LinkTarget::Path { raw, base } => {
                let path = resolve_path(raw, base.as_deref());
                format!("file://{}", path.display())
            }
        }
    }
}

/// Directory containing `path`, or `path` itself when it is a directory.
///
/// A missing path still resolves to its parent directory so "Open in Files"
/// has a sensible place to land.
#[must_use]
pub fn directory_for(path: &Path) -> PathBuf {
    if path.is_dir() {
        return path.to_path_buf();
    }
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .map_or_else(|| PathBuf::from("/"), Path::to_path_buf)
}

/// Resolves a helper binary from a sibling directory first, then `PATH`.
///
/// The sibling lookup makes an installed DELIMA bundle self-contained even
/// when `delima-files` is not on `PATH`; the `PATH` walk is the fallback.
#[must_use]
pub fn tool_path(
    name: &str,
    sibling_dir: Option<&Path>,
    path_env: Option<&std::ffi::OsStr>,
) -> Option<PathBuf> {
    if let Some(dir) = sibling_dir {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    path_env
        .into_iter()
        .flat_map(std::env::split_paths)
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
}

/// Resolves a path as written in the terminal against `base`.
///
/// `~` expands to the home directory; a relative path joins `base` when the
/// shell reported one.
#[must_use]
pub fn resolve_path(raw: &str, base: Option<&Path>) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    let path = Path::new(raw);
    if path.is_absolute() {
        return path.to_path_buf();
    }
    match base {
        Some(base) => base.join(path),
        None => path.to_path_buf(),
    }
}

/// Finds the link covering `(row, column)`.
///
/// An `OSC 8` hyperlink on the cell wins: the application declared it, so it is
/// authoritative even if the text does not look like a URL. Only the URI is
/// known here, so an `OSC 8` span is limited to the hovered cell; callers that
/// can read the cell run use [`link_at_with_osc8`] to keep the full span.
#[must_use]
pub fn link_at(
    row: usize,
    column: usize,
    lines: &[String],
    osc8: Option<&str>,
    base: Option<&Path>,
) -> Option<LinkSpan> {
    let osc8 = osc8.map(|uri| (uri, column, column + 1));
    link_at_with_osc8(row, column, lines, osc8, base)
}

/// Finds the link covering `(row, column)`, with an explicit `OSC 8` span.
///
/// `osc8` carries the URI and the half-open grid-column range `start..end` of
/// the contiguous cells on `row` sharing that hyperlink. An `OSC 8` hyperlink
/// wins over detected URLs and paths, but never extends outside its cells.
#[must_use]
pub fn link_at_with_osc8(
    row: usize,
    column: usize,
    lines: &[String],
    osc8: Option<(&str, usize, usize)>,
    base: Option<&Path>,
) -> Option<LinkSpan> {
    if let Some((uri, start, end)) = osc8 {
        let uri = uri.trim();
        if uri.is_empty() {
            return None;
        }
        let mut start = start;
        let mut end = end;
        if let Some(line) = lines.get(row) {
            let chars: Vec<char> = line.chars().collect();
            end = end.min(chars.len());
            // The application may attach the hyperlink to leading padding
            // cells; trim them so the underline never starts left of the
            // visible link text (or at column 0).
            while start < end && chars[start].is_whitespace() {
                start += 1;
            }
            if start >= end
                || chars[start..end]
                    .iter()
                    .all(|character| character.is_whitespace() || *character == '\0')
            {
                return None;
            }
        } else if start >= end {
            return None;
        }
        if column < start || column >= end {
            return None;
        }
        return Some(LinkSpan {
            row,
            start,
            end,
            target: classify(uri, base),
        });
    }
    links_on_row(row, lines, base)
        .into_iter()
        .find(|span| span.contains(row, column))
}

/// Every valid clickable span on `row`, in reading order.
///
/// Path-like words are filtered through [`LinkTarget::is_clickable`], so only
/// existing files and directories are returned; URLs stay unconditional.
#[must_use]
pub fn links_on_row(row: usize, lines: &[String], base: Option<&Path>) -> Vec<LinkSpan> {
    let Some(line) = lines.get(row) else {
        return Vec::new();
    };
    let row_lines = std::slice::from_ref(line);
    find_links(row_lines, base)
        .into_iter()
        .filter(LinkSpan::is_clickable)
        .map(|mut span| {
            span.row = row;
            span
        })
        .collect()
}

/// Classifies a URI or path-like string.
#[must_use]
pub fn classify(text: &str, base: Option<&Path>) -> LinkTarget {
    if text.starts_with("file://") {
        if let Some(path) = crate::osc::parse_file_uri(text) {
            return LinkTarget::Path {
                raw: path.to_string_lossy().into_owned(),
                base: None,
            };
        }
        LinkTarget::Path {
            raw: text.trim_start_matches("file://").to_owned(),
            base: base.map(Path::to_path_buf),
        }
    } else if text.contains("://") || text.starts_with("mailto:") {
        LinkTarget::Url(text.to_owned())
    } else {
        LinkTarget::Path {
            raw: text.to_owned(),
            base: base.map(Path::to_path_buf),
        }
    }
}

/// Every URL and path-looking span in `lines`.
///
/// Deliberately conservative: URLs need a scheme, and paths need a slash or a
/// `~` prefix, so ordinary words in shell output never turn into links.
#[must_use]
pub fn find_links(lines: &[String], base: Option<&Path>) -> Vec<LinkSpan> {
    let mut spans = Vec::new();
    for (row, line) in lines.iter().enumerate() {
        let chars: Vec<char> = line.chars().collect();
        let mut index = 0;
        while index < chars.len() {
            if let Some((end, text)) = url_at(&chars, index) {
                spans.push(LinkSpan {
                    row,
                    start: index,
                    end,
                    target: LinkTarget::Url(text),
                });
                index = end;
                continue;
            }
            if let Some((end, text)) = path_at(&chars, index, base.is_some()) {
                spans.push(LinkSpan {
                    row,
                    start: index,
                    end,
                    target: LinkTarget::Path {
                        raw: text,
                        base: base.map(Path::to_path_buf),
                    },
                });
                index = end;
                continue;
            }
            index += 1;
        }
    }
    spans
}

fn url_at(chars: &[char], start: usize) -> Option<(usize, String)> {
    const SCHEMES: [&str; 2] = ["https://", "http://"];
    if start > 0 && !is_boundary(chars[start - 1]) {
        return None;
    }
    let rest: String = chars[start..].iter().collect();
    let scheme = SCHEMES.iter().find(|scheme| rest.starts_with(**scheme))?;
    let mut end = start + scheme.chars().count();
    while end < chars.len() && !is_url_terminator(chars[end]) {
        end += 1;
    }
    // A trailing punctuation mark belongs to the sentence, not the URL.
    while end > start + scheme.chars().count()
        && matches!(
            chars[end - 1],
            '.' | ',' | ';' | ':' | ')' | ']' | '}' | '\'' | '"'
        )
    {
        end -= 1;
    }
    let text: String = chars[start..end].iter().collect();
    (end > start + scheme.chars().count()).then_some((end, text))
}

fn path_at(chars: &[char], start: usize, allow_relative: bool) -> Option<(usize, String)> {
    if start > 0 && !is_boundary(chars[start - 1]) {
        return None;
    }
    let first = *chars.get(start)?;
    let looks_absolute = first == '/' || (first == '~' && chars.get(start + 1) == Some(&'/'));
    let mut end = start;
    while end < chars.len()
        && !chars[end].is_whitespace()
        && !matches!(chars[end], '"' | '\'' | '`')
    {
        end += 1;
    }
    while end > start + 1 && matches!(chars[end - 1], '.' | ',' | ';' | ':' | ')' | ']') {
        end -= 1;
    }
    if end <= start + 1 {
        return None;
    }
    if !looks_absolute {
        // Relative paths need the shell's cwd and a path-looking token
        // (contains a slash, is not a flag).
        if !allow_relative || first == '-' || !chars[start..end].contains(&'/') {
            return None;
        }
    }
    let text: String = chars[start..end].iter().collect();
    Some((end, text))
}

fn is_boundary(previous: char) -> bool {
    previous.is_whitespace() || matches!(previous, '(' | '[' | '{' | '"' | '\'' | '<' | '=' | ':')
}

fn is_url_terminator(character: char) -> bool {
    character.is_whitespace() || matches!(character, '<' | '>' | '"' | '`' | '\u{1b}' | '\u{7}')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_urls_and_skips_sentence_punctuation() {
        let lines = vec!["see https://example.com/path?q=1, then stop".to_owned()];
        let spans = find_links(&lines, None);
        assert_eq!(spans.len(), 1);
        assert_eq!(
            spans[0].target,
            LinkTarget::Url("https://example.com/path?q=1".to_owned())
        );
        assert_eq!(spans[0].start, 4);
        assert_eq!(spans[0].end, 4 + "https://example.com/path?q=1".len());
    }

    #[test]
    fn finds_absolute_and_home_paths() {
        let lines = vec!["open /tmp/report.txt and ~/notes.md".to_owned()];
        let spans = find_links(&lines, None);
        assert_eq!(spans.len(), 2);
        assert_eq!(
            spans[0].target,
            LinkTarget::Path {
                raw: "/tmp/report.txt".to_owned(),
                base: None
            }
        );
        assert!(matches!(&spans[1].target, LinkTarget::Path { raw, .. } if raw == "~/notes.md"));
    }

    #[test]
    fn plain_words_are_not_links() {
        let lines = vec!["total 42 src/main.rs Cargo.toml".to_owned()];
        assert!(find_links(&lines, None).is_empty());
    }

    #[test]
    fn relative_paths_resolve_against_the_reported_directory() {
        let span = LinkSpan {
            row: 0,
            start: 0,
            end: 4,
            target: LinkTarget::Path {
                raw: "./x".to_owned(),
                base: Some(PathBuf::from("/home/user/project")),
            },
        };
        assert_eq!(span.uri(), "file:///home/user/project/./x");
    }

    #[test]
    fn relative_paths_are_detected_only_with_a_reported_directory() {
        let lines = vec!["see src/main.rs and ./run.sh and --flag=x".to_owned()];
        assert!(find_links(&lines, None).is_empty());
        let spans = find_links(&lines, Some(Path::new("/tmp/project")));
        let texts: Vec<String> = spans
            .iter()
            .map(|span| match &span.target {
                LinkTarget::Path { raw, .. } => raw.clone(),
                LinkTarget::Url(url) => url.clone(),
            })
            .collect();
        assert_eq!(texts, ["src/main.rs", "./run.sh"]);
    }

    #[test]
    fn file_uri_spaces_decode_to_a_local_path() {
        let lines = vec!["file link".to_owned()];
        let span = link_at(0, 0, &lines, Some("file:///tmp/a%20b.txt"), None).unwrap();
        assert_eq!(
            span.target,
            LinkTarget::Path {
                raw: "/tmp/a b.txt".to_owned(),
                base: None,
            }
        );
    }

    #[test]
    fn osc8_links_stay_clickable_even_without_a_scheme() {
        let lines = vec!["click me".to_owned()];
        let span = link_at(0, 3, &lines, Some("mailto:dev@example.com"), None).unwrap();
        assert!(span.is_clickable());
        assert_eq!(span.uri(), "mailto:dev@example.com");
    }

    #[test]
    fn osc8_link_span_starts_at_its_first_cell() {
        let lines = vec!["prefix [link] suffix".to_owned()];
        let start = 7;
        let end = start + "[link]".len();
        let span = link_at_with_osc8(
            0,
            start + 1,
            &lines,
            Some(("https://example.com", start, end)),
            None,
        )
        .unwrap();
        assert_eq!(span.uri(), "https://example.com");
        assert_eq!((span.start, span.end), (start, end));
        assert!(!span.contains(0, start - 1));
        assert!(span.contains(0, start));
        assert!(!span.contains(0, end));
    }

    #[test]
    fn wide_and_multibyte_glyphs_keep_link_columns_aligned() {
        // A wide glyph occupies one character plus its spacer cell, so the
        // aligned line has one char per grid column.
        let lines = vec![
            "你  https://example.com/x".to_owned(),
            "é https://example.com/y".to_owned(),
            "你  /tmp/report.txt".to_owned(),
        ];
        let spans = find_links(&lines, None);
        assert_eq!(spans.len(), 3);
        assert_eq!(spans[0].row, 0);
        assert_eq!(spans[0].start, 3);
        assert_eq!(spans[0].end, 3 + "https://example.com/x".len());
        assert_eq!(spans[1].row, 1);
        assert_eq!(spans[1].start, 2);
        assert_eq!(spans[1].end, 2 + "https://example.com/y".len());
        assert_eq!(spans[2].row, 2);
        assert_eq!(spans[2].start, 3);
        assert_eq!(spans[2].end, 3 + "/tmp/report.txt".len());

        let url = link_at(0, 3, &lines, None, None).expect("url at its first column");
        assert_eq!(url.start, 3);
        assert!(link_at(0, 2, &lines, None, None).is_none());
    }

    #[test]
    fn osc8_spans_reject_padding_and_whitespace_only_regions() {
        let lines = vec!["  link".to_owned(), "      ".to_owned()];
        assert!(link_at_with_osc8(0, 0, &lines, Some(("https://e.example", 0, 6)), None).is_none());
        let span = link_at_with_osc8(0, 3, &lines, Some(("https://e.example", 0, 6)), None)
            .expect("trimmed link span");
        assert_eq!((span.start, span.end), (2, 6));
        assert!(link_at_with_osc8(1, 2, &lines, Some(("https://e.example", 0, 6)), None).is_none());
        assert!(link_at_with_osc8(0, 2, &lines, Some(("   ", 0, 6)), None).is_none());
    }

    #[test]
    fn mid_row_url_span_starts_at_the_scheme() {
        let lines = vec!["see https://example.com/a now".to_owned()];
        let start = lines[0].find("https://").expect("url start");
        let span = link_at(0, start, &lines, None, None).unwrap();
        assert_eq!(span.start, start);
        assert_eq!(span.end, start + "https://example.com/a".len());
        assert!(!span.contains(0, start - 1));
        assert!(link_at(0, start - 1, &lines, None, None).is_none());
        let spans = links_on_row(0, &lines, None);
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].start, start);
    }

    #[test]
    fn link_lookup_uses_the_cell() {
        let lines = vec!["x https://a.example y".to_owned()];
        assert!(link_at(0, 0, &lines, None, None).is_none());
        let span = link_at(0, 4, &lines, None, None).unwrap();
        assert_eq!(span.uri(), "https://a.example");
    }

    #[test]
    fn tilde_expands_to_home() {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let resolved = resolve_path("~/notes.md", None);
        if let Some(home) = home {
            assert_eq!(resolved, home.join("notes.md"));
        }
    }

    #[test]
    fn existing_paths_are_clickable_and_missing_ones_are_not() {
        let dir = std::env::temp_dir().join(format!("delima-links-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let file = dir.join("report.txt");
        std::fs::write(&file, b"x").expect("temp file");
        let base = dir.to_str().unwrap().to_owned();
        let lines = vec![
            format!("{base}/report.txt and {base}/missing.txt"),
            format!("{base}/report.txt https://example.com"),
        ];
        let existing = LinkTarget::Path {
            raw: format!("{base}/report.txt"),
            base: None,
        };
        let missing = LinkTarget::Path {
            raw: format!("{base}/missing.txt"),
            base: None,
        };
        assert!(existing.is_clickable());
        assert!(!missing.is_clickable());

        // Only the real path is returned; the missing sibling is filtered out.
        let row0 = links_on_row(0, &lines, None);
        assert_eq!(row0.len(), 1);
        assert_eq!(row0[0].target, existing);
        let missing_col = lines[0].find("/missing.txt").expect("missing span");
        assert!(link_at(0, missing_col, &lines, None, None).is_none());

        // URLs and existing paths both survive on a row.
        let row1 = links_on_row(1, &lines, None);
        assert_eq!(row1.len(), 2);
        assert!(matches!(row1[1].target, LinkTarget::Url(_)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn folder_parent_resolution_handles_dirs_files_and_missing_paths() {
        let dir = std::env::temp_dir().join(format!("delima-links-dir-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let file = dir.join("a.txt");
        std::fs::write(&file, b"x").expect("temp file");

        assert_eq!(directory_for(&dir), dir);
        assert_eq!(directory_for(&file), dir);
        assert_eq!(directory_for(&dir.join("missing.txt")), dir);
        assert_eq!(directory_for(Path::new("/")), PathBuf::from("/"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tool_path_prefers_a_sibling_binary_then_path() {
        let dir = std::env::temp_dir().join(format!("delima-links-tool-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let sibling = dir.join("sibling-bin");
        let on_path = dir.join("path-bin");
        std::fs::write(&sibling, b"x").expect("sibling");
        std::fs::write(&on_path, b"x").expect("path bin");
        let path_env = std::ffi::OsString::from(dir.as_os_str());

        assert_eq!(
            tool_path("sibling-bin", Some(&dir), Some(&path_env)),
            Some(sibling.clone())
        );
        assert_eq!(tool_path("path-bin", None, Some(&path_env)), Some(on_path));
        assert_eq!(tool_path("absent-bin", Some(&dir), Some(&path_env)), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
