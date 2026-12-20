//! Pure parsers, local discovery, report formatting and the Tupai GTK4 UI for
//! `delima-crash-reporter`.
//!
//! The crate is a transparent local diagnostic viewer and report exporter: it
//! never uploads reports or contacts a network service.

#![forbid(unsafe_code)]

pub mod cli;
pub mod discovery;
pub mod model;
pub mod parser;
pub mod report;
pub mod ui;

/// GApplication identifier used by the crash reporter.
pub const APP_ID: &str = "io.delima.DelimaCrashReporter";
/// Visible application name.
pub const APP_NAME: &str = "Crash Reporter";
/// Icon name shared with the desktop entry.
pub const ICON_NAME: &str = "delima-crash-reporter";

pub use cli::{CliError, CliOptions, USAGE, parse_cli};
pub use discovery::{
    CrashQuery, collect_crashes_blocking, collect_host, fetch_info_blocking, filter_entries,
    filter_query, load_report_file, mock_crashes, mock_entries,
};
pub use model::{CrashEntry, CrashSource};
pub use parser::{
    merge_info, parse_coredumpctl_info, parse_coredumpctl_list, parse_journal, parse_report_text,
};
pub use report::{
    ReportContext, format_report, parse_os_release, redact_sensitive, sanitize_text,
};
