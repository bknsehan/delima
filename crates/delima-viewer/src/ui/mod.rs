//! Tupai GTK4 interface for `delima-viewer`.

pub mod canvas;
pub mod raster;
pub mod window;

use std::cell::Cell;

use gtk::{CssProvider, gdk};

/// Stylesheet scoped under `.viewer-*` classes, using Tupai `@cr_*` tokens.
pub const APP_CSS: &str = include_str!("../style.css");

thread_local! {
    static STYLE_INSTALLED: Cell<bool> = const { Cell::new(false) };
}

/// Installs the viewer stylesheet above Tupai's provider priority.
pub fn install_style() {
    STYLE_INSTALLED.with(|installed| {
        if installed.get() {
            return;
        }
        let Some(display) = gdk::Display::default() else {
            return;
        };
        let provider = CssProvider::new();
        provider.load_from_string(APP_CSS);
        gtk::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk::STYLE_PROVIDER_PRIORITY_USER + 12,
        );
        installed.set(true);
    });
}
