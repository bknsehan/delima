//! `delima-terminal`: the DELIMA terminal emulator.
//!
//! The crate is split so the delicate parts are testable without a display:
//!
//! - [`session`] wraps one `alacritty_terminal` grid and its PTY;
//! - [`layout`] holds the tab and split-pane tree;
//! - [`osc`] scans `OSC 7`/`OSC 133` on the byte stream;
//! - [`mouse`] decides between mouse reporting, selection and
//!   click-to-move-cursor;
//! - [`smear`] is the cursor comet animation;
//! - [`color`] derives the palette from the Tupai appearance;
//! - [`search`] finds and navigates viewport matches;
//! - [`links`] recognises URLs and file paths under the pointer.

#![forbid(unsafe_code)]

pub mod color;
pub mod config;
pub mod keys;
pub mod layout;
pub mod links;
pub mod mouse;
pub mod osc;
pub mod search;
pub mod session;
pub mod smear;
pub mod style;

pub mod app;
pub mod pane;
pub mod render;
pub mod window;

#[cfg(test)]
pub mod gtk_test_lock;

/// Application ID used by the desktop entry and single-instance handling.
pub const APP_ID: &str = "dev.delima.Terminal";

/// Display name shown by the launcher and the window.
pub const APP_NAME: &str = "Terminal";

/// Default monospace family. Pango substitutes an installed fallback when this
/// family is missing, and still resolves CJK and emoji through its own
/// fallbacks per glyph.
pub const FONT_FAMILY: &str = "Monospace";

/// Default font size in points.
pub const FONT_SIZE: f64 = 11.0;

/// Lowest zoom level.
pub const FONT_SIZE_MIN: f64 = 5.0;

/// Highest zoom level.
pub const FONT_SIZE_MAX: f64 = 40.0;
