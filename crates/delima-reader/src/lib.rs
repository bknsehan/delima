//! Pure model, CLI parsing and document helpers for `delima-reader`.
//!
//! The Poppler subprocess wrappers and page cache live in [`backend`], recent
//! documents and view math in [`state`], and the Tupai GTK4 interface in
//! [`ui`]. Nothing in this module touches GTK.

#![forbid(unsafe_code)]

pub mod annotate;
pub mod backend;
pub mod state;
pub mod ui;

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

/// The application ID shared by the binary, windows and desktop integration.
pub const APP_ID: &str = "io.delima.DelimaReader";
/// The product name shown in the title bar and taskbar.
pub const APP_NAME: &str = "Reader";
/// The custom application icon name shipped under the DELIMA icon theme.
pub const ICON_NAME: &str = "delima-reader";

/// Supported PDF extension.
pub const PDF_EXTENSION: &str = "pdf";
/// Supported lightweight plain-text extensions.
pub const TEXT_EXTENSIONS: [&str; 2] = ["txt", "md"];
/// All extensions accepted by the fallback/PDF reader.
pub const SUPPORTED_EXTENSIONS: [&str; 3] = ["pdf", "txt", "md"];

/// What kind of document a path refers to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DocumentKind {
    /// A PDF rendered and indexed through Poppler.
    Pdf,
    /// Plain text or Markdown shown in a lightweight text view.
    Text,
}

impl DocumentKind {
    /// Human-readable name used by status labels and errors.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Pdf => "PDF Document",
            Self::Text => "Text Document",
        }
    }
}

/// Lowercase extension of `path`, when present and non-empty.
#[must_use]
pub fn extension_of(path: &Path) -> Option<String> {
    path.extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase)
        .filter(|extension| !extension.is_empty())
}

/// Whether `path` ends in `.pdf` (case-insensitive).
#[must_use]
pub fn is_pdf_path(path: &Path) -> bool {
    extension_of(path).as_deref() == Some(PDF_EXTENSION)
}

/// Whether `path` ends in `.txt` or `.md` (case-insensitive).
#[must_use]
pub fn is_text_path(path: &Path) -> bool {
    extension_of(path)
        .is_some_and(|extension| TEXT_EXTENSIONS.contains(&extension.as_str()))
}

/// Whether `path` has an extension directly supported by the reader.
#[must_use]
pub fn is_supported_path(path: &Path) -> bool {
    is_pdf_path(path) || is_text_path(path)
}

/// Detects a document kind from the extension, falling back to sniffing the
/// `%PDF-` magic bytes for extensionless files.
///
/// Returns a user-facing error for files that are neither PDF nor text.
pub fn document_kind(path: &Path) -> Result<DocumentKind, String> {
    if is_pdf_path(path) {
        return Ok(DocumentKind::Pdf);
    }
    if is_text_path(path) {
        return Ok(DocumentKind::Text);
    }
    let mut header = [0u8; 5];
    let mut file = File::open(path)
        .map_err(|error| format!("Could not open {}: {error}", path.display()))?;
    let read = file.read(&mut header).unwrap_or(0);
    if read >= 5 && header == *b"%PDF-" {
        return Ok(DocumentKind::Pdf);
    }
    Err(format!(
        "{} is not a supported document. Reader opens PDF, TXT and Markdown files.",
        path.display()
    ))
}

/// Parsed command-line arguments for `delima-reader`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CliOptions {
    /// File or document passed on the command line.
    pub path: Option<PathBuf>,
    /// Print usage and exit.
    pub help: bool,
}

impl CliOptions {
    /// Parses arguments (without argv[0]).
    ///
    /// Unknown flags are ignored, `--` ends option parsing, and only the first
    /// positional path is kept.
    #[must_use]
    pub fn parse<I>(args: I) -> Self
    where
        I: IntoIterator<Item = OsString>,
    {
        let mut options = Self::default();
        let mut positional = false;
        for argument in args {
            if !positional {
                if argument == OsStr::new("--") {
                    positional = true;
                    continue;
                }
                if argument == OsStr::new("--help") || argument == OsStr::new("-h") {
                    options.help = true;
                    continue;
                }
                if argument.to_string_lossy().starts_with('-') && argument != OsStr::new("-") {
                    continue;
                }
            }
            if options.path.is_none() {
                options.path = Some(PathBuf::from(argument));
            }
        }
        options
    }
}

/// Usage text printed for `--help`.
#[must_use]
pub fn usage() -> &'static str {
    "Usage: delima-reader [FILE]\n\nRead PDF, plain-text and Markdown documents with Reader.\n\nOptions:\n  -h, --help    Show this help\n"
}

/// Builds the argument list forwarded to `GApplication`, keeping any file path
/// supplied on the command line so `open` is emitted for the primary instance
/// instead of activating it without a document.
#[must_use]
pub fn application_run_args(program: &str, path: Option<&Path>) -> Vec<String> {
    let mut arguments = vec![program.to_string()];
    if let Some(path) = path {
        arguments.push(path.to_string_lossy().into_owned());
    }
    arguments
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_pdf_and_text_paths_case_insensitively() {
        assert!(is_pdf_path(Path::new("/tmp/Report.PDF")));
        assert!(is_text_path(Path::new("/tmp/notes.md")));
        assert!(is_text_path(Path::new("/tmp/README.TXT")));
        assert!(is_supported_path(Path::new("/tmp/book.pdf")));
        assert!(!is_supported_path(Path::new("/tmp/photo.png")));
        assert_eq!(extension_of(Path::new("/tmp/BOOK.Pdf")), Some("pdf".into()));
        assert_eq!(extension_of(Path::new("/tmp/.hidden")), None);
    }

    #[test]
    fn cli_options_parse_path_help_and_double_dash() {
        assert_eq!(
            CliOptions::parse(["--help".into()]),
            CliOptions {
                path: None,
                help: true
            }
        );
        assert_eq!(
            CliOptions::parse(["/tmp/book.pdf".into()]),
            CliOptions {
                path: Some(PathBuf::from("/tmp/book.pdf")),
                help: false
            }
        );
        assert_eq!(
            CliOptions::parse(["--".into(), "-dash.pdf".into()]),
            CliOptions {
                path: Some(PathBuf::from("-dash.pdf")),
                help: false
            }
        );
        assert_eq!(
            CliOptions::parse(["--unknown".into(), "one.pdf".into(), "two.pdf".into()]),
            CliOptions {
                path: Some(PathBuf::from("one.pdf")),
                help: false
            }
        );
    }

    #[test]
    fn application_run_args_forwards_document_path() {
        assert_eq!(
            application_run_args("delima-reader", None),
            vec!["delima-reader".to_string()]
        );
        assert_eq!(
            application_run_args("delima-reader", Some(Path::new("/tmp/book.pdf"))),
            vec!["delima-reader".to_string(), "/tmp/book.pdf".to_string()]
        );
    }

    #[test]
    fn document_kind_sniffs_pdf_magic_for_extensionless_files() {
        let dir = std::env::temp_dir().join(format!(
            "delima-reader-lib-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let pdf = dir.join("book");
        std::fs::write(&pdf, b"%PDF-1.7\nrest").expect("fixture");
        let text = dir.join("plain.bin");
        std::fs::write(&text, b"hello world").expect("fixture");

        assert_eq!(document_kind(&pdf), Ok(DocumentKind::Pdf));
        assert_eq!(
            document_kind(&text),
            Err(format!(
                "{} is not a supported document. Reader opens PDF, TXT and Markdown files.",
                text.display()
            ))
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
