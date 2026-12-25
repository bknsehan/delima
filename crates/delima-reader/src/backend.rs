//! Poppler subprocess backend and pure parsers for `delima-reader`.
//!
//! The parser and command builders are pure Rust so they can be unit tested
//! without a display or Poppler installation. Rendering uses
//! `pdftoppm -png -r <dpi> -f <page> -l <page> -singlefile`; text extraction
//! uses `pdftotext -f <page> -l <page> - -` (per page) or a document-wide
//! pass for the search index. Missing tools and failed files produce clear
//! user-facing error strings.

use std::collections::{HashMap, VecDeque};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use crate::state::{DEFAULT_PAGE_HEIGHT_PT, DEFAULT_PAGE_WIDTH_PT};

/// Metadata parsed from `pdfinfo`.
#[derive(Clone, Debug, PartialEq)]
pub struct PdfInfo {
    /// Document title.
    pub title: Option<String>,
    /// Document author.
    pub author: Option<String>,
    /// Number of pages (always >= 1 for a successful parse).
    pub pages: u32,
    /// Width of the first page in PostScript points.
    pub page_width_pt: f64,
    /// Height of the first page in PostScript points.
    pub page_height_pt: f64,
    /// Page rotation reported by `Page rot` (degrees).
    pub page_rotation: i32,
    /// PDF version string, e.g. `1.7`.
    pub pdf_version: Option<String>,
    /// Page size label, e.g. `A4`.
    pub page_size_label: Option<String>,
    /// Whether the document is encrypted / password protected.
    pub encrypted: bool,
}

impl PdfInfo {
    /// Effective aspect dimensions after applying the document's built-in page
    /// rotation.
    #[must_use]
    pub fn display_title(&self, fallback: &str) -> String {
        self.title
            .as_deref()
            .map(str::trim)
            .filter(|title| !title.is_empty())
            .unwrap_or(fallback)
            .to_string()
    }
}

/// Failures from parsing or running Poppler metadata commands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PdfError {
    /// Document is encrypted or requires a password.
    Encrypted,
    /// A required field was missing or malformed.
    Invalid(String),
    /// The external tool failed or printed an error.
    Tool(String),
}

impl std::fmt::Display for PdfError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Encrypted => {
                write!(
                    formatter,
                    "This PDF is encrypted or password-protected and cannot be opened."
                )
            }
            Self::Invalid(message) => write!(formatter, "Could not read PDF information: {message}"),
            Self::Tool(message) => write!(formatter, "{message}"),
        }
    }
}

impl std::error::Error for PdfError {}

/// Per-page size and built-in rotation parsed from `pdfinfo -f 1 -l <N>`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PageGeometry {
    /// Displayed page width in PostScript points.
    pub width_pt: f64,
    /// Displayed page height in PostScript points.
    pub height_pt: f64,
    /// Built-in PDF page rotation in degrees.
    pub rotation: i32,
}

/// One extracted word bounding box in normalized document-display coordinates
/// (`0.0..=1.0`, top-left origin).
#[derive(Clone, Debug, PartialEq)]
pub struct WordBox {
    /// Decoded word text.
    pub text: String,
    /// Left edge (`0.0..=1.0`).
    pub x_min: f64,
    /// Top edge (`0.0..=1.0`).
    pub y_min: f64,
    /// Right edge (`0.0..=1.0`).
    pub x_max: f64,
    /// Bottom edge (`0.0..=1.0`).
    pub y_max: f64,
    /// Zero-based line index within the page, used to preserve line breaks.
    pub line_index: usize,
}

/// Paths to the Poppler and optional PDF export command-line tools on `PATH`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Tools {
    /// `pdfinfo` executable.
    pub pdfinfo: Option<PathBuf>,
    /// `pdftoppm` executable.
    pub pdftoppm: Option<PathBuf>,
    /// `pdftotext` executable.
    pub pdftotext: Option<PathBuf>,
    /// `qpdf` executable (used for non-destructive annotated PDF export).
    pub qpdf: Option<PathBuf>,
}

impl Tools {
    /// Locates each tool on `PATH`.
    #[must_use]
    pub fn detect() -> Self {
        Self {
            pdfinfo: find_in_path("pdfinfo"),
            pdftoppm: find_in_path("pdftoppm"),
            pdftotext: find_in_path("pdftotext"),
            qpdf: find_in_path("qpdf"),
        }
    }

    /// Requires the tools needed to open and render a PDF.
    ///
    /// Returns the executable paths, or a clear user-facing message naming
    /// every missing tool.
    pub fn require_pdf(&self) -> Result<(&Path, &Path), String> {
        let mut missing = Vec::new();
        if self.pdfinfo.is_none() {
            missing.push("pdfinfo");
        }
        if self.pdftoppm.is_none() {
            missing.push("pdftoppm");
        }
        if !missing.is_empty() {
            return Err(missing_tool_message(&missing));
        }
        let pdfinfo = self.pdfinfo.as_deref().expect("checked above");
        let pdftoppm = self.pdftoppm.as_deref().expect("checked above");
        Ok((pdfinfo, pdftoppm))
    }

    /// Returns the `pdftotext` executable or a clear user-facing message.
    pub fn require_text_tool(&self) -> Result<&Path, String> {
        self.pdftotext
            .as_deref()
            .ok_or_else(|| missing_tool_message(&["pdftotext"]))
    }

    /// Returns the `qpdf` executable or a clear user-facing message.
    pub fn require_qpdf(&self) -> Result<&Path, String> {
        self.qpdf.as_deref().ok_or_else(|| {
            "Exporting annotated PDFs needs qpdf. Install qpdf and try again.".to_string()
        })
    }
}

/// Builds the user-facing message for missing Poppler tools.
#[must_use]
pub fn missing_tool_message(missing: &[&str]) -> String {
    format!(
        "Reader needs the Poppler tools ({}) to work with PDF files. Install poppler-utils and reopen the document.",
        missing.join(", ")
    )
}

fn find_in_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for directory in std::env::split_paths(&path) {
        if directory.as_os_str().is_empty() {
            continue;
        }
        let candidate = directory.join(name);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// A reproducible external command invocation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandSpec {
    /// Program to execute.
    pub program: PathBuf,
    /// Arguments in order.
    pub args: Vec<OsString>,
}

impl CommandSpec {
    /// Builds a `std::process::Command` with a stable C locale so Poppler's
    /// field names parse consistently.
    #[must_use]
    pub fn command(&self) -> Command {
        let mut command = Command::new(&self.program);
        command.args(&self.args);
        command.env("LC_ALL", "C");
        command.env("LANG", "C");
        command
    }
}

/// Command for `pdfinfo <path>`.
#[must_use]
pub fn pdfinfo_spec(tool: &Path, path: &Path) -> CommandSpec {
    CommandSpec {
        program: tool.to_path_buf(),
        args: vec![path.as_os_str().to_os_string()],
    }
}

/// Command for rendering one page as PNG.
///
/// Runs `pdftoppm -png -r <dpi> -f <page> -l <page> -singlefile <path>
/// <output_prefix>`, which writes `<output_prefix>.png`.
#[must_use]
pub fn render_page_spec(
    tool: &Path,
    path: &Path,
    page: u32,
    dpi: u32,
    output_prefix: &Path,
) -> CommandSpec {
    CommandSpec {
        program: tool.to_path_buf(),
        args: vec![
            OsString::from("-png"),
            OsString::from("-r"),
            OsString::from(dpi.to_string()),
            OsString::from("-f"),
            OsString::from(page.to_string()),
            OsString::from("-l"),
            OsString::from(page.to_string()),
            OsString::from("-singlefile"),
            path.as_os_str().to_os_string(),
            output_prefix.as_os_str().to_os_string(),
        ],
    }
}

/// Command for extracting one page's text to stdout:
/// `pdftotext -f <page> -l <page> -enc UTF-8 <path> -`.
#[must_use]
pub fn page_text_spec(tool: &Path, path: &Path, page: u32) -> CommandSpec {
    CommandSpec {
        program: tool.to_path_buf(),
        args: vec![
            OsString::from("-f"),
            OsString::from(page.to_string()),
            OsString::from("-l"),
            OsString::from(page.to_string()),
            OsString::from("-enc"),
            OsString::from("UTF-8"),
            path.as_os_str().to_os_string(),
            OsString::from("-"),
        ],
    }
}

/// Command for extracting the whole document's text to stdout.
#[must_use]
pub fn document_text_spec(tool: &Path, path: &Path) -> CommandSpec {
    CommandSpec {
        program: tool.to_path_buf(),
        args: vec![
            OsString::from("-enc"),
            OsString::from("UTF-8"),
            path.as_os_str().to_os_string(),
            OsString::from("-"),
        ],
    }
}

/// Command for extracting per-word bounding boxes for one page via
/// `pdftotext -bbox-layout -f <page> -l <page> -enc UTF-8 <path> -`.
#[must_use]
pub fn page_bbox_spec(tool: &Path, path: &Path, page: u32) -> CommandSpec {
    CommandSpec {
        program: tool.to_path_buf(),
        args: vec![
            OsString::from("-bbox-layout"),
            OsString::from("-f"),
            OsString::from(page.to_string()),
            OsString::from("-l"),
            OsString::from(page.to_string()),
            OsString::from("-enc"),
            OsString::from("UTF-8"),
            path.as_os_str().to_os_string(),
            OsString::from("-"),
        ],
    }
}

/// Command for querying per-page sizes/rotations via `pdfinfo -f 1 -l <last>`.
#[must_use]
pub fn pdfinfo_pages_spec(tool: &Path, path: &Path, last_page: u32) -> CommandSpec {
    CommandSpec {
        program: tool.to_path_buf(),
        args: vec![
            OsString::from("-f"),
            OsString::from("1"),
            OsString::from("-l"),
            OsString::from(last_page.to_string()),
            path.as_os_str().to_os_string(),
        ],
    }
}

/// Parses `pdfinfo` output into [`PdfInfo`].
///
/// Detects encryption (`Encrypted: yes`), password errors and malformed
/// output with user-facing messages.
pub fn parse_pdfinfo(output: &str) -> Result<PdfInfo, PdfError> {
    let mut title = None;
    let mut author = None;
    let mut pages: Option<u32> = None;
    let mut page_size: Option<(f64, f64)> = None;
    let mut page_size_label = None;
    let mut page_rotation: i32 = 0;
    let mut pdf_version = None;
    let mut encrypted = false;
    let mut password_error = false;
    let mut error_line: Option<String> = None;

    for raw_line in output.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let lower = line.to_ascii_lowercase();
        if lower.contains("incorrect password") || lower.contains("password required") {
            password_error = true;
            continue;
        }
        if let Some(rest) = line.strip_prefix("Error:") {
            let message = rest.trim();
            if !message.is_empty() {
                error_line = Some(message.to_string());
            }
            continue;
        }
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim();
        match key {
            "Title" => title = non_empty(value),
            "Author" => author = non_empty(value),
            "Pages" => {
                let parsed = value
                    .split_whitespace()
                    .next()
                    .and_then(|token| token.parse::<u32>().ok());
                match parsed {
                    Some(count) => pages = Some(count),
                    None => return Err(PdfError::Invalid(format!("invalid page count “{value}”"))),
                }
            }
            "Page size" => {
                page_size = parse_page_size(value);
                page_size_label = parse_page_size_label(value);
            }
            "Page rot" => {
                if let Some(token) = value.split_whitespace().next()
                    && let Ok(rotation) = token.parse::<i32>()
                {
                    page_rotation = rotation;
                }
            }
            "PDF version" => pdf_version = non_empty(value),
            "Encrypted" => {
                let flag = value.split_whitespace().next().unwrap_or("").to_ascii_lowercase();
                encrypted = matches!(flag.as_str(), "yes" | "true" | "1");
            }
            _ => {}
        }
    }

    if password_error {
        return Err(PdfError::Encrypted);
    }
    if let Some(message) = error_line {
        if message.to_ascii_lowercase().contains("password") {
            return Err(PdfError::Encrypted);
        }
        if pages.is_none() {
            return Err(PdfError::Tool(message));
        }
    }
    let Some(pages) = pages else {
        if encrypted {
            return Err(PdfError::Encrypted);
        }
        return Err(PdfError::Invalid(
            "the file did not report a page count".to_string(),
        ));
    };
    if pages == 0 {
        return Err(PdfError::Invalid(
            "the document contains no pages".to_string(),
        ));
    }
    let (page_width_pt, page_height_pt) =
        page_size.unwrap_or((DEFAULT_PAGE_WIDTH_PT, DEFAULT_PAGE_HEIGHT_PT));
    if page_width_pt <= 0.0 || page_height_pt <= 0.0 {
        return Err(PdfError::Invalid(
            "the reported page size is invalid".to_string(),
        ));
    }

    Ok(PdfInfo {
        title,
        author,
        pages,
        page_width_pt,
        page_height_pt,
        page_rotation,
        pdf_version,
        page_size_label,
        encrypted,
    })
}

fn non_empty(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn parse_page_size(value: &str) -> Option<(f64, f64)> {
    let tokens: Vec<&str> = value.split_whitespace().collect();
    if tokens.len() < 3 || tokens[1] != "x" {
        return None;
    }
    let width: f64 = tokens[0].parse().ok()?;
    let height: f64 = tokens[2].parse().ok()?;
    (width > 0.0 && height > 0.0).then_some((width, height))
}

fn parse_page_size_label(value: &str) -> Option<String> {
    let start = value.find('(')?;
    let end = value.rfind(')')?;
    if end <= start + 1 {
        return None;
    }
    non_empty(&value[start + 1..end])
}

fn command_failure(tool: &str, stderr: &str, stdout: &str) -> String {
    for source in [stderr, stdout] {
        for line in source.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let detail = line.strip_prefix("Error:").map(str::trim).unwrap_or(line);
            if !detail.is_empty() {
                return format!("{tool} failed: {detail}");
            }
        }
    }
    format!("{tool} failed without an error message")
}

/// Runs `pdfinfo` on `path` and parses its metadata.
pub fn run_pdfinfo(tool: &Path, path: &Path) -> Result<PdfInfo, String> {
    let output = pdfinfo_spec(tool, path)
        .command()
        .output()
        .map_err(|error| {
            format!(
                "Could not run pdfinfo ({error}). Install poppler-utils to read PDF files."
            )
        })?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let combined_lower = format!("{stdout}\n{stderr}").to_ascii_lowercase();
    if combined_lower.contains("incorrect password") || combined_lower.contains("password required")
    {
        return Err(PdfError::Encrypted.to_string());
    }
    match parse_pdfinfo(&stdout) {
        Ok(info) => {
            if !output.status.success() && !info.encrypted {
                return Err(command_failure("pdfinfo", &stderr, &stdout));
            }
            Ok(info)
        }
        Err(PdfError::Encrypted) => Err(PdfError::Encrypted.to_string()),
        Err(error) => {
            if !stderr.trim().is_empty() || !stdout.trim().is_empty() {
                Err(command_failure("pdfinfo", &stderr, &stdout))
            } else {
                Err(error.to_string())
            }
        }
    }
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Renders one PDF page to PNG bytes using `pdftoppm`.
///
/// The temporary file is always cleaned up after reading. Errors include the
/// tool's diagnostic so the UI can show a clear message.
pub fn render_page_png(tool: &Path, path: &Path, page: u32, dpi: u32) -> Result<Vec<u8>, String> {
    if page == 0 {
        return Err("Invalid page number 0.".to_string());
    }
    let dpi = dpi.clamp(36, 600);
    let unique = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let prefix = std::env::temp_dir().join(format!(
        "delima-reader-{}-{}-{}-{unique}",
        std::process::id(),
        page,
        dpi
    ));
    let output_path = append_extension(&prefix, "png");
    let _ = std::fs::remove_file(&output_path);
    let result = render_page_png_inner(tool, path, page, dpi, &prefix, &output_path);
    let _ = std::fs::remove_file(&output_path);
    result
}

fn append_extension(path: &Path, extension: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".");
    name.push(extension);
    PathBuf::from(name)
}

fn render_page_png_inner(
    tool: &Path,
    path: &Path,
    page: u32,
    dpi: u32,
    prefix: &Path,
    output_path: &Path,
) -> Result<Vec<u8>, String> {
    let output = render_page_spec(tool, path, page, dpi, prefix)
        .command()
        .output()
        .map_err(|error| {
            format!(
                "Could not run pdftoppm ({error}). Install poppler-utils to render PDF pages."
            )
        })?;
    if !output.status.success() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(command_failure("pdftoppm", &stderr, &stdout));
    }
    let bytes = std::fs::read(output_path).map_err(|error| {
        format!(
            "pdftoppm did not produce an image for page {page}: {error}"
        )
    })?;
    if bytes.is_empty() {
        return Err(format!(
            "pdftoppm produced an empty image for page {page}."
        ));
    }
    Ok(bytes)
}

/// Extracts one page's text via `pdftotext -f <page> -l <page> -enc UTF-8
/// <path> -`.
pub fn extract_page_text(tool: &Path, path: &Path, page: u32) -> Result<String, String> {
    if page == 0 {
        return Err("Invalid page number 0.".to_string());
    }
    let output = page_text_spec(tool, path, page)
        .command()
        .output()
        .map_err(|error| {
            format!(
                "Could not run pdftotext ({error}). Install poppler-utils to search and copy text."
            )
        })?;
    if !output.status.success() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(command_failure("pdftotext", &stderr, &stdout));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Extracts the whole document's text as pages split on Poppler's form-feed
/// page delimiter (`\x0c`).
pub fn extract_document_pages(tool: &Path, path: &Path) -> Result<Vec<String>, String> {
    let output = document_text_spec(tool, path)
        .command()
        .output()
        .map_err(|error| {
            format!(
                "Could not run pdftotext ({error}). Install poppler-utils to search and copy text."
            )
        })?;
    if !output.status.success() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(command_failure("pdftotext", &stderr, &stdout));
    }
    Ok(split_text_pages(&String::from_utf8_lossy(&output.stdout)))
}

/// Splits Poppler's form-feed-delimited text output into per-page strings.
#[must_use]
pub fn split_text_pages(text: &str) -> Vec<String> {
    let mut pages: Vec<String> = text
        .split('\x0c')
        .map(|page| page.trim_matches('\n').to_string())
        .collect();
    // Poppler terminates every page with form feed, leaving one empty trailing
    // entry; drop only that trailing empty page.
    if pages.len() > 1 && pages.last().is_some_and(String::is_empty) {
        pages.pop();
    }
    if pages.is_empty() {
        pages.push(String::new());
    }
    pages
}

/// Parses per-page size and rotation entries from `pdfinfo -f 1 -l <N>`.
#[must_use]
pub fn parse_pdfinfo_page_geometry(
    output: &str,
    total_pages: u32,
    fallback_width_pt: f64,
    fallback_height_pt: f64,
    fallback_rotation: i32,
) -> Vec<PageGeometry> {
    let mut pages = vec![
        PageGeometry {
            width_pt: fallback_width_pt,
            height_pt: fallback_height_pt,
            rotation: fallback_rotation,
        };
        total_pages.max(1) as usize
    ];
    for raw in output.lines() {
        let line = raw.trim();
        let Some(rest) = line.strip_prefix("Page") else {
            continue;
        };
        let rest = rest.trim_start();
        let mut parts = rest.splitn(2, char::is_whitespace);
        let Some(index_str) = parts.next() else {
            continue;
        };
        let Ok(page_num) = index_str.parse::<usize>() else {
            continue;
        };
        if page_num == 0 || page_num > pages.len() {
            continue;
        }
        let Some(tail) = parts.next().map(str::trim_start) else {
            continue;
        };
        if let Some(value) = tail.strip_prefix("size:") {
            if let Some((w, h)) = parse_page_size(value.trim()) {
                pages[page_num - 1].width_pt = w;
                pages[page_num - 1].height_pt = h;
            }
        } else if let Some(value) = tail.strip_prefix("rot:")
            && let Some(token) = value.split_whitespace().next()
            && let Ok(rot) = token.parse::<i32>()
        {
            pages[page_num - 1].rotation = rot;
        }
    }
    pages
}

/// Queries per-page geometry using `pdfinfo -f 1 -l <N>` (capped at 300 pages
/// for snappy open times), falling back to the first page's geometry.
#[must_use]
pub fn run_pdfinfo_pages(tool: &Path, path: &Path, info: &PdfInfo) -> Vec<PageGeometry> {
    let fallback = vec![
        PageGeometry {
            width_pt: info.page_width_pt,
            height_pt: info.page_height_pt,
            rotation: info.page_rotation,
        };
        info.pages.max(1) as usize
    ];
    if info.pages <= 1 || info.pages > 300 {
        return fallback;
    }
    let Ok(output) = pdfinfo_pages_spec(tool, path, info.pages).command().output() else {
        return fallback;
    };
    if !output.status.success() {
        return fallback;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_pdfinfo_page_geometry(
        &stdout,
        info.pages,
        info.page_width_pt,
        info.page_height_pt,
        info.page_rotation,
    )
}

fn xml_attr(tag: &str, name: &str) -> Option<String> {
    let needle = format!("{name}=\"");
    let start = tag.find(&needle)? + needle.len();
    let rest = &tag[start..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

fn unescape_xml(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        let Some(semi) = after.find(';') else {
            out.push('&');
            rest = after;
            continue;
        };
        let entity = &after[..semi];
        match entity {
            "amp" => out.push('&'),
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "quot" => out.push('"'),
            "apos" => out.push('\''),
            _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                if let Ok(code) = u32::from_str_radix(&entity[2..], 16)
                    && let Some(ch) = char::from_u32(code)
                {
                    out.push(ch);
                }
            }
            _ if entity.starts_with('#') => {
                if let Ok(code) = entity[1..].parse::<u32>()
                    && let Some(ch) = char::from_u32(code)
                {
                    out.push(ch);
                }
            }
            _ => {
                out.push('&');
                out.push_str(entity);
                out.push(';');
            }
        }
        rest = &after[semi + 1..];
    }
    out.push_str(rest);
    out
}

/// Parses `pdftotext -bbox-layout` XML into normalized [`WordBox`] entries.
#[must_use]
pub fn parse_bbox_words(xml: &str) -> Vec<WordBox> {
    let mut words = Vec::new();
    let mut page_w = 0.0_f64;
    let mut page_h = 0.0_f64;
    let mut line_index = 0usize;
    let mut saw_line = false;
    let mut rest = xml;

    while let Some(open) = rest.find('<') {
        let after_open = &rest[open + 1..];
        let Some(close) = after_open.find('>') else {
            break;
        };
        let tag = &after_open[..close];
        rest = &after_open[close + 1..];

        if tag.starts_with("page ") {
            if let (Some(w), Some(h)) = (
                xml_attr(tag, "width").and_then(|s| s.parse::<f64>().ok()),
                xml_attr(tag, "height").and_then(|s| s.parse::<f64>().ok()),
            ) && w > 0.0
                && h > 0.0
            {
                page_w = w;
                page_h = h;
            }
        } else if tag.starts_with("line ") || tag == "line" {
            if saw_line {
                line_index += 1;
            }
            saw_line = true;
        } else if tag.starts_with("word ") {
            let Some(end_word) = rest.find("</word>") else {
                break;
            };
            let raw_text = &rest[..end_word];
            rest = &rest[end_word + "</word>".len()..];
            if page_w <= 0.0 || page_h <= 0.0 {
                continue;
            }
            let (Some(x_min), Some(y_min), Some(x_max), Some(y_max)) = (
                xml_attr(tag, "xMin").and_then(|s| s.parse::<f64>().ok()),
                xml_attr(tag, "yMin").and_then(|s| s.parse::<f64>().ok()),
                xml_attr(tag, "xMax").and_then(|s| s.parse::<f64>().ok()),
                xml_attr(tag, "yMax").and_then(|s| s.parse::<f64>().ok()),
            ) else {
                continue;
            };
            let text = unescape_xml(raw_text);
            if text.is_empty() {
                continue;
            }
            words.push(WordBox {
                text,
                x_min: (x_min / page_w).clamp(0.0, 1.0),
                y_min: (y_min / page_h).clamp(0.0, 1.0),
                x_max: (x_max / page_w).clamp(0.0, 1.0),
                y_max: (y_max / page_h).clamp(0.0, 1.0),
                line_index,
            });
        }
    }
    words
}

/// Extracts word bounding boxes for one page via `pdftotext -bbox-layout`.
pub fn extract_page_words(tool: &Path, path: &Path, page: u32) -> Result<Vec<WordBox>, String> {
    if page == 0 {
        return Err("Invalid page number 0.".to_string());
    }
    let output = page_bbox_spec(tool, path, page)
        .command()
        .output()
        .map_err(|error| format!("Could not run pdftotext ({error})."))?;
    if !output.status.success() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(command_failure("pdftotext", &stderr, &stdout));
    }
    Ok(parse_bbox_words(&String::from_utf8_lossy(&output.stdout)))
}

fn nearest_word_index(words: &[WordBox], x: f64, y: f64) -> Option<usize> {
    if words.is_empty() {
        return None;
    }
    // Prefer exact hit first.
    if let Some((idx, _)) = words
        .iter()
        .enumerate()
        .find(|(_, w)| x >= w.x_min && x <= w.x_max && y >= w.y_min && y <= w.y_max)
    {
        return Some(idx);
    }
    // Otherwise pick closest word, weighting vertical distance higher so
    // selecting along a line stays accurate.
    words
        .iter()
        .enumerate()
        .min_by(|(_, a), (_, b)| {
            let dist = |w: &WordBox| {
                let dx = if x < w.x_min {
                    w.x_min - x
                } else if x > w.x_max {
                    x - w.x_max
                } else {
                    0.0
                };
                let dy = if y < w.y_min {
                    w.y_min - y
                } else if y > w.y_max {
                    y - w.y_max
                } else {
                    0.0
                };
                dx * dx + (dy * 4.0) * (dy * 4.0)
            };
            dist(a).total_cmp(&dist(b))
        })
        .map(|(idx, _)| idx)
}

/// Returns the inclusive reading-order range of word indices between normalized
/// drag endpoints `start` and `end`.
#[must_use]
pub fn selected_word_indices(
    words: &[WordBox],
    start: (f64, f64),
    end: (f64, f64),
) -> Vec<usize> {
    let (Some(a), Some(b)) = (
        nearest_word_index(words, start.0, start.1),
        nearest_word_index(words, end.0, end.1),
    ) else {
        return Vec::new();
    };
    let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
    (lo..=hi).collect()
}

/// Joins selected words into plain text, preserving line breaks between lines.
#[must_use]
pub fn selected_text(words: &[WordBox], indices: &[usize]) -> String {
    let mut out = String::new();
    let mut prev_line: Option<usize> = None;
    for &idx in indices {
        let Some(word) = words.get(idx) else {
            continue;
        };
        if let Some(prev) = prev_line {
            if word.line_index != prev {
                out.push('\n');
            } else {
                out.push(' ');
            }
        }
        out.push_str(&word.text);
        prev_line = Some(word.line_index);
    }
    out
}

/// Result of searching a document's per-page text index.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SearchResult {
    /// Matching page numbers, 1-based, ascending.
    pub pages: Vec<u32>,
    /// Total non-overlapping matches across all pages.
    pub total_matches: usize,
}

/// Counts case-insensitive, non-overlapping occurrences of `query` in `text`.
#[must_use]
pub fn count_matches(text: &str, query: &str) -> usize {
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        return 0;
    }
    text.to_lowercase().matches(&needle).count()
}

/// Searches every page for `query` (case-insensitive) and reports matching
/// pages plus total occurrences.
#[must_use]
pub fn search_document(pages: &[String], query: &str) -> SearchResult {
    let needle = query.trim();
    if needle.is_empty() {
        return SearchResult::default();
    }
    let mut result = SearchResult::default();
    for (index, page) in pages.iter().enumerate() {
        let matches = count_matches(page, needle);
        if matches > 0 {
            result.pages.push((index + 1) as u32);
            result.total_matches += matches;
        }
    }
    result
}

/// Key identifying a rendered page in the in-memory LRU cache.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PageKey {
    /// 1-based page number.
    pub page: u32,
    /// Raster resolution.
    pub dpi: u32,
}

/// Bounded in-memory LRU cache of rendered PNG page bytes.
#[derive(Debug)]
pub struct PageCache {
    capacity: usize,
    entries: HashMap<PageKey, Arc<Vec<u8>>>,
    /// Least-recently used keys at the front, most recent at the back.
    order: VecDeque<PageKey>,
}

impl PageCache {
    /// Builds a cache holding at most `capacity` pages (0 disables caching).
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            entries: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    /// Returns the cached page bytes and marks the entry as most recently used.
    pub fn get(&mut self, key: &PageKey) -> Option<Arc<Vec<u8>>> {
        let value = self.entries.get(key).cloned()?;
        if let Some(position) = self.order.iter().position(|entry| entry == key) {
            self.order.remove(position);
        }
        self.order.push_back(*key);
        Some(value)
    }

    /// Inserts or replaces a page, evicting the least recently used entry past
    /// capacity.
    pub fn insert(&mut self, key: PageKey, bytes: Arc<Vec<u8>>) {
        if self.capacity == 0 {
            return;
        }
        if self.entries.contains_key(&key) {
            if let Some(position) = self.order.iter().position(|entry| entry == &key) {
                self.order.remove(position);
            }
        } else if self.entries.len() >= self.capacity
            && let Some(evicted) = self.order.pop_front()
        {
            self.entries.remove(&evicted);
        }
        self.entries.insert(key, bytes);
        self.order.push_back(key);
    }

    /// Removes every cached page.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
    }

    /// Number of cached pages.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the cache holds no pages.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Whether `key` is currently cached.
    #[must_use]
    pub fn contains(&self, key: &PageKey) -> bool {
        self.entries.contains_key(key)
    }
}

/// Monotonic generation token used to discard stale background render or text
/// jobs after the user switches documents or pages quickly.
#[derive(Clone, Debug)]
pub struct GenerationToken {
    inner: Arc<AtomicU64>,
}

impl Default for GenerationToken {
    fn default() -> Self {
        Self::new()
    }
}

impl GenerationToken {
    /// Creates a token starting at generation 0.
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Advances the generation and returns the new value.
    pub fn next(&self) -> u64 {
        self.inner.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Current generation value.
    #[must_use]
    pub fn current(&self) -> u64 {
        self.inner.load(Ordering::SeqCst)
    }

    /// Whether `token` is still the current generation.
    #[must_use]
    pub fn is_current(&self, token: u64) -> bool {
        self.current() == token
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "\
Title:           Operating Systems: Principles
Author:          Jane Doe
Creator:         LaTeX with hyperref
Producer:        pdfTeX-1.40.25
CreationDate:    Mon Jan  1 12:00:00 2024 UTC
ModDate:         Tue Jan  2 12:00:00 2024 UTC
Custom Metadata: no
Metadata Stream: yes
Tagged:          yes
UserProperties:  no
Suspects:        no
Form:            none
JavaScript:      no
Pages:           42
Encrypted:       no
Page size:       595.28 x 841.89 pts (A4)
Page rot:        0
File size:       123456 bytes
Optimized:       no
PDF version:     1.7
";

    #[test]
    fn parses_full_pdfinfo_output() {
        let info = parse_pdfinfo(SAMPLE).expect("parsed");
        assert_eq!(info.title.as_deref(), Some("Operating Systems: Principles"));
        assert_eq!(info.author.as_deref(), Some("Jane Doe"));
        assert_eq!(info.pages, 42);
        assert!((info.page_width_pt - 595.28).abs() < 0.001);
        assert!((info.page_height_pt - 841.89).abs() < 0.001);
        assert_eq!(info.page_rotation, 0);
        assert_eq!(info.pdf_version.as_deref(), Some("1.7"));
        assert_eq!(info.page_size_label.as_deref(), Some("A4"));
        assert!(!info.encrypted);
        assert_eq!(info.display_title("fallback.pdf"), "Operating Systems: Principles");
    }

    #[test]
    fn parses_letter_rotation_and_missing_metadata() {
        let text = "\
Pages: 3
Encrypted: no
Page size: 612 x 792 pts (letter)
Page rot: 90
PDF version: 1.4
";
        let info = parse_pdfinfo(text).expect("parsed");
        assert_eq!(info.title, None);
        assert_eq!(info.author, None);
        assert_eq!(info.pages, 3);
        assert_eq!(info.page_width_pt, 612.0);
        assert_eq!(info.page_height_pt, 792.0);
        assert_eq!(info.page_rotation, 90);
        assert_eq!(info.page_size_label.as_deref(), Some("letter"));
        assert_eq!(info.display_title("file.pdf"), "file.pdf");
    }

    #[test]
    fn detects_encryption_and_errors() {
        let encrypted = SAMPLE.replace("Encrypted:       no", "Encrypted:       yes (print:no copy:no)");
        let info = parse_pdfinfo(&encrypted).expect("encrypted metadata");
        assert!(info.encrypted);

        assert_eq!(
            parse_pdfinfo("Error: Incorrect password\n"),
            Err(PdfError::Encrypted)
        );
        assert_eq!(
            parse_pdfinfo("Error: May not be a PDF file\n"),
            Err(PdfError::Tool("May not be a PDF file".to_string()))
        );
        assert!(matches!(
            parse_pdfinfo("Title: Nothing useful\n"),
            Err(PdfError::Invalid(_))
        ));
        assert!(matches!(
            parse_pdfinfo("Pages: 0\n"),
            Err(PdfError::Invalid(_))
        ));
        assert!(matches!(
            parse_pdfinfo("Pages: many\n"),
            Err(PdfError::Invalid(_))
        ));
    }

    #[test]
    fn builds_expected_poppler_commands() {
        let tool = Path::new("/usr/bin/pdftoppm");
        let pdf = Path::new("/tmp/book.pdf");
        let spec = render_page_spec(tool, pdf, 7, 192, Path::new("/tmp/out"));
        assert_eq!(spec.program, PathBuf::from(tool));
        assert_eq!(
            spec.args,
            vec![
                OsString::from("-png"),
                OsString::from("-r"),
                OsString::from("192"),
                OsString::from("-f"),
                OsString::from("7"),
                OsString::from("-l"),
                OsString::from("7"),
                OsString::from("-singlefile"),
                OsString::from("/tmp/book.pdf"),
                OsString::from("/tmp/out"),
            ]
        );

        let text = page_text_spec(Path::new("/usr/bin/pdftotext"), pdf, 2);
        assert_eq!(
            text.args,
            vec![
                OsString::from("-f"),
                OsString::from("2"),
                OsString::from("-l"),
                OsString::from("2"),
                OsString::from("-enc"),
                OsString::from("UTF-8"),
                OsString::from("/tmp/book.pdf"),
                OsString::from("-"),
            ]
        );

        let doc = document_text_spec(Path::new("/usr/bin/pdftotext"), pdf);
        assert_eq!(
            doc.args,
            vec![
                OsString::from("-enc"),
                OsString::from("UTF-8"),
                OsString::from("/tmp/book.pdf"),
                OsString::from("-"),
            ]
        );
        assert_eq!(
            pdfinfo_spec(Path::new("/usr/bin/pdfinfo"), pdf).args,
            vec![OsString::from("/tmp/book.pdf")]
        );
    }

    #[test]
    fn splits_form_feed_pages_and_searches_case_insensitively() {
        let pages = split_text_pages("Alpha beta\n\x0cBeta GAMMA gamma\n\x0c");
        assert_eq!(pages, vec!["Alpha beta", "Beta GAMMA gamma"]);
        assert_eq!(split_text_pages(""), vec![""]);
        assert_eq!(split_text_pages("single page"), vec!["single page"]);

        let result = search_document(&pages, "beta");
        assert_eq!(result.pages, vec![1, 2]);
        assert_eq!(result.total_matches, 2);
        let result = search_document(&pages, "gamma");
        assert_eq!(result.pages, vec![2]);
        assert_eq!(result.total_matches, 2);
        assert!(search_document(&pages, "missing").pages.is_empty());
        assert_eq!(search_document(&pages, "   "), SearchResult::default());
        assert_eq!(count_matches("aaaa", "aa"), 2);
    }

    #[test]
    fn lru_cache_evicts_least_recently_used() {
        let mut cache = PageCache::new(2);
        let key_a = PageKey { page: 1, dpi: 96 };
        let key_b = PageKey { page: 2, dpi: 96 };
        let key_c = PageKey { page: 3, dpi: 96 };
        cache.insert(key_a, Arc::new(vec![1]));
        cache.insert(key_b, Arc::new(vec![2]));
        assert_eq!(cache.len(), 2);
        assert!(cache.contains(&key_a));
        // Touching A makes B the least recently used.
        assert_eq!(cache.get(&key_a).as_deref().map(Vec::as_slice), Some(&[1u8][..]));
        cache.insert(key_c, Arc::new(vec![3]));
        assert_eq!(cache.len(), 2);
        assert!(!cache.contains(&key_b));
        assert!(cache.contains(&key_a));
        assert!(cache.contains(&key_c));
        // Replacing an existing key updates its bytes without growing.
        cache.insert(key_a, Arc::new(vec![9, 9]));
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.get(&key_a).as_deref().map(Vec::as_slice), Some(&[9u8, 9][..]));
        cache.clear();
        assert!(cache.is_empty());
        assert!(cache.get(&key_a).is_none());

        let mut disabled = PageCache::new(0);
        disabled.insert(key_a, Arc::new(vec![1]));
        assert!(disabled.is_empty());
    }

    #[test]
    fn generation_token_advances_and_detects_stale_work() {
        let token = GenerationToken::new();
        assert_eq!(token.current(), 0);
        let first = token.next();
        assert_eq!(first, 1);
        assert!(token.is_current(first));
        let second = token.next();
        assert!(!token.is_current(first));
        assert!(token.is_current(second));
    }

    #[test]
    fn missing_tools_produce_clear_messages() {
        let tools = Tools::default();
        let error = tools.require_pdf().unwrap_err();
        assert!(error.contains("pdfinfo"));
        assert!(error.contains("pdftoppm"));
        assert!(error.contains("poppler-utils"));
        let text_error = tools.require_text_tool().unwrap_err();
        assert!(text_error.contains("pdftotext"));
        let tools = Tools {
            pdfinfo: Some(PathBuf::from("/usr/bin/pdfinfo")),
            pdftoppm: Some(PathBuf::from("/usr/bin/pdftoppm")),
            pdftotext: None,
            qpdf: None,
        };
        assert!(tools.require_pdf().is_ok());
        assert!(tools.require_text_tool().is_err());
        assert!(tools.require_qpdf().is_err());
    }

    #[test]
    fn parses_bbox_xml_and_extracts_selected_range() {
        let xml = r#"
<doc>
  <page width="600.0" height="800.0">
    <flow><block><line>
      <word xMin="60" yMin="80" xMax="120" yMax="100">Hello</word>
      <word xMin="130" yMin="80" xMax="210" yMax="100">Reader</word>
    </line><line>
      <word xMin="60" yMin="120" xMax="180" yMax="140">A&amp;B</word>
      <word xMin="190" yMin="120" xMax="260" yMax="140">&lt;tag&gt;</word>
    </line></block></flow>
  </page>
</doc>"#;
        let words = parse_bbox_words(xml);
        assert_eq!(words.len(), 4);
        assert_eq!(words[0].text, "Hello");
        assert!((words[0].x_min - 0.1).abs() < 1e-6);
        assert!((words[0].y_min - 0.1).abs() < 1e-6);
        assert_eq!(words[2].text, "A&B");
        assert_eq!(words[3].text, "<tag>");
        let indices = selected_word_indices(&words, (0.25, 0.11), (0.2, 0.16));
        assert_eq!(indices, vec![1, 2]);
        assert_eq!(selected_text(&words, &indices), "Reader\nA&B");
    }

    #[test]
    fn parses_multipage_pdfinfo_geometry() {
        let output = "\
Pages: 2
Page    1 size:  612 x 792 pts (letter)
Page    1 rot:   0
Page    2 size:  842 x 595 pts (A4)
Page    2 rot:   90
";
        let geom = parse_pdfinfo_page_geometry(output, 2, 595.28, 841.89, 0);
        assert_eq!(geom.len(), 2);
        assert_eq!(geom[0].width_pt, 612.0);
        assert_eq!(geom[0].height_pt, 792.0);
        assert_eq!(geom[0].rotation, 0);
        assert_eq!(geom[1].width_pt, 842.0);
        assert_eq!(geom[1].height_pt, 595.0);
        assert_eq!(geom[1].rotation, 90);
    }

    #[test]
    fn missing_executable_reports_gracefully() {
        let err = render_page_png(Path::new("/nonexistent/pdftoppm"), Path::new("/tmp/none.pdf"), 1, 96)
            .unwrap_err();
        assert!(err.contains("Could not run pdftoppm"), "unexpected: {err}");
        let err = run_pdfinfo(Path::new("/nonexistent/pdfinfo"), Path::new("/tmp/none.pdf")).unwrap_err();
        assert!(err.contains("Could not run pdfinfo"), "unexpected: {err}");
    }

    /// Builds a tiny valid one-page PDF with correct xref offsets so the
    /// Poppler subprocess round trip can be verified when tools are present.
    fn minimal_pdf() -> Vec<u8> {
        let content = b"BT /F1 18 Tf 72 720 Td (Hello Reader) Tj ET";
        let mut objects: Vec<Vec<u8>> = Vec::new();
        objects.push(b"<< /Type /Catalog /Pages 2 0 R >>".to_vec());
        objects.push(b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec());
        objects.push(b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>".to_vec());
        objects.push(b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec());
        objects.push(
            [
                format!("<< /Length {} >>\nstream\n", content.len()).as_bytes(),
                content,
                b"\nendstream",
            ]
            .concat(),
        );

        let mut pdf = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::with_capacity(objects.len());
        for (index, object) in objects.iter().enumerate() {
            offsets.push(pdf.len());
            pdf.extend_from_slice(format!("{} 0 obj\n", index + 1).as_bytes());
            pdf.extend_from_slice(object);
            pdf.extend_from_slice(b"\nendobj\n");
        }
        let xref_offset = pdf.len();
        pdf.extend_from_slice(format!("xref\n0 {}\n", objects.len() + 1).as_bytes());
        pdf.extend_from_slice(b"0000000000 65535 f \n");
        for offset in offsets {
            pdf.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
        }
        pdf.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_offset}\n%%EOF\n",
                objects.len() + 1
            )
            .as_bytes(),
        );
        pdf
    }

    #[test]
    fn poppler_round_trip_when_tools_are_installed() {
        let tools = Tools::detect();
        let (Some(pdfinfo), Some(pdftoppm), Some(pdftotext)) = (
            tools.pdfinfo.clone(),
            tools.pdftoppm.clone(),
            tools.pdftotext.clone(),
        ) else {
            return;
        };
        let dir = std::env::temp_dir().join(format!(
            "delima-reader-poppler-{}-{}",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let pdf_path = dir.join("fixture.pdf");
        std::fs::write(&pdf_path, minimal_pdf()).expect("write fixture");

        let info = run_pdfinfo(&pdfinfo, &pdf_path).expect("pdfinfo");
        assert_eq!(info.pages, 1);
        assert!((info.page_width_pt - 612.0).abs() < 0.01);
        assert!((info.page_height_pt - 792.0).abs() < 0.01);
        assert!(!info.encrypted);

        // Use a non-default DPI so the leftover scan below cannot collide with
        // concurrent UI tests rendering page 1 at 96 DPI in the shared temp dir.
        let png = render_page_png(&pdftoppm, &pdf_path, 1, 97).expect("pdftoppm");
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        // No temporary PNG should be left behind.
        let leftover = std::fs::read_dir(std::env::temp_dir())
            .map(|entries| {
                entries
                    .filter_map(Result::ok)
                    .filter(|entry| {
                        let name = entry.file_name();
                        let name = name.to_string_lossy();
                        name.starts_with(&format!("delima-reader-{}-1-97-", std::process::id()))
                    })
                    .count()
            })
            .unwrap_or(0);
        assert_eq!(leftover, 0);

        let page_text = extract_page_text(&pdftotext, &pdf_path, 1).expect("page text");
        assert!(page_text.contains("Hello Reader"), "text: {page_text}");
        let pages = extract_document_pages(&pdftotext, &pdf_path).expect("document text");
        assert_eq!(pages.len(), 1);
        assert!(pages[0].contains("Hello Reader"));
        let search = search_document(&pages, "reader");
        assert_eq!(search.pages, vec![1]);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
