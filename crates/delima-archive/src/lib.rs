#![forbid(unsafe_code)]

//! `delima-archive`: DELIMA Archive Manager — a 7-Zip-style GTK4 front end
//! built on the Tupai design system.
//!
//! The crate is split into a pure archive engine (`backend`), recent-file
//! persistence (`recent`) and the Tupai interface (`ui`). External tools
//! (`7z`, `bsdtar`, `unzip`, `zip`, `tar`) are discovered through `PATH` and
//! run asynchronously through `gio::Subprocess`.

pub mod backend;
pub mod recent;
pub mod ui;

pub use backend::{ArchiveEntry, ArchiveFormat, ArchiveTree, CommandSpec, Tools};
pub use ui::ArchiveWindow;

/// The application ID shared by the window and desktop integration.
pub const APP_ID: &str = "io.delima.DelimaArchive";

/// The product name shown in the title bar and taskbar.
pub const APP_NAME: &str = "Archive Manager";
