//! `delima-system-monitor`: DELIMA system monitor desktop application.

#![forbid(unsafe_code)]

pub mod procfs;
pub mod sysfs;
pub mod telemetry;
pub mod ui;

pub use telemetry::{Collector, Snapshot};
pub use ui::{SysmonWindow, ViewTab};

/// The application ID shared by the window and desktop integration.
pub const APP_ID: &str = "io.delima.DelimaSystemMonitor";

/// The product name shown in the title bar and taskbar.
pub const APP_NAME: &str = "System Monitor";

/// The icon theme name installed by the desktop package.
pub const APP_ICON: &str = "delima-system-monitor";
