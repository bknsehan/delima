#![forbid(unsafe_code)]
//! `delima-files`: the DELIMA desktop file manager.
//!
//! The crate is split so every rule that can be wrong without a window is pure:
//!
//! - [`path`] — location-bar parsing, lexical normalisation, breadcrumbs
//! - [`entry`] — directory entries, sorting, filtering, size formatting
//! - [`mounts`] — `/proc/mounts` parsing and filesystem usage
//! - [`loader`] — off-thread directory reads and recursive size scans
//! - [`ops`] — copy, move, rename, trash, delete, URI-list clipboard
//! - [`archive`] — archive format detection, argv planning and execution
//! - [`thumbs`] — asynchronous thumbnail decoding and LRU caching
//! - [`tabs`] — per-tab history and the smart tab-reuse rule
//!
//! The `ui` module builds the window on Tupai; it owns no filesystem logic.

pub mod archive;
pub mod bookmarks;
pub mod entry;
pub mod filemanager1;
pub mod launch;
pub mod loader;
pub use tupai::mounts;
pub mod ops;
pub mod path;
pub mod tabs;
pub mod thumbs;
pub mod ui;

pub use entry::{
    DateOrder, Entry, Filter, Kind, SortDirection, SortKey, SortOrder, format_modified,
    format_modified_at, format_size, format_timestamp_exact, sort_entries,
};
pub use loader::{Cancel, Snapshot, TreeSize, read_directory, scan_tree};
pub use mounts::{Mount, Usage, parse_mounts, usage_for};
pub use ops::Outcome;
pub use path::{Crumb, breadcrumbs, display_path, parse_location, selection_parent};
pub use tabs::{SelectPlan, TabState, Tabs, plan_select};

/// The application ID shared by the window, the D-Bus name and the desktop entry.
pub const APP_ID: &str = "io.delima.DelimaFiles";

/// The name shown in the window title, the desktop entry and every menu.
///
/// Deliberately not "DELIMA Files": the desktop's internal namespace is not a
/// product name.
pub const APP_NAME: &str = "File Manager";

/// `org.freedesktop.FileManager1`, exported so other apps can reveal a file.
pub const FILE_MANAGER1_NAME: &str = "org.freedesktop.FileManager1";
/// Object path for the file-manager interface.
pub const FILE_MANAGER1_PATH: &str = "/org/freedesktop/FileManager1";
