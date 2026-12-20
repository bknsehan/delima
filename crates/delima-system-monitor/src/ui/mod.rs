//! Tupai GTK4 interface and application stylesheet.

pub mod chart;
pub mod filesystems;
pub mod processes;
pub mod resources;
pub mod window;

use gtk::{CssProvider, gdk};

pub use window::{SysmonWindow, ViewTab};

/// Stylesheet scoped under `.sysmon-*` classes, using Tupai `@cr_*` tokens.
pub const APP_CSS: &str = include_str!("../style.css");

/// Installs the System Monitor stylesheet above Tupai's provider priority.
///
/// The `@cr_*` named colors are defined by Tupai on the same display, so the
/// monitor follows light/dark, accent and surface-mode changes automatically.
pub fn install_style() {
    let Some(display) = gdk::Display::default() else {
        return;
    };
    let provider = CssProvider::new();
    provider.load_from_string(APP_CSS);
    gtk::style_context_add_provider_for_display(
        &display,
        &provider,
        gtk::STYLE_PROVIDER_PRIORITY_USER + 11,
    );
}
