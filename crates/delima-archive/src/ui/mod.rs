//! Tupai GTK4 interface for the Archive Manager.

pub mod dialogs;
pub mod window;

use gtk::{CssProvider, gdk};

pub use window::ArchiveWindow;

/// Stylesheet scoped under `.archive-*` classes, using Tupai `@cr_*` tokens.
pub const APP_CSS: &str = include_str!("style.css");

/// Installs the Archive Manager stylesheet above Tupai's provider priority.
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

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use super::*;

    #[gtk::test]
    fn stylesheet_parses_without_errors() {
        if gtk::init().is_err() || gdk::Display::default().is_none() {
            return;
        }
        let provider = CssProvider::new();
        let errors: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let sink = Rc::clone(&errors);
        provider.connect_parsing_error(move |_, _section, error| {
            sink.borrow_mut().push(error.to_string());
        });
        provider.load_from_string(APP_CSS);
        assert!(
            errors.borrow().is_empty(),
            "CSS parse errors: {:?}",
            errors.borrow()
        );
    }
}
