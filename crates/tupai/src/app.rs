//! Application bootstrap: GTK application plus the Tupai theme manager.

use std::path::{Path, PathBuf};

use gtk::prelude::*;
use gtk::{Application, gdk, glib};

use crate::theme::{DEFAULT_ICON_THEME, ThemeManager};

/// A `GtkApplication` that installs Tupai's stylesheet at startup.
pub struct TupaiApplication {
    app: Application,
    theme: ThemeManager,
}

impl TupaiApplication {
    /// Initializes GTK, builds the application and installs the Tupai theme.
    ///
    /// GTK is initialized eagerly so the CSS provider can be attached before
    /// the application starts; `gtk::init` is idempotent.
    pub fn new(application_id: &str) -> Self {
        gtk::init().expect("tupai: failed to initialize GTK");
        configure_icon_theme();
        let app = Application::builder()
            .application_id(application_id)
            .build();
        let theme = ThemeManager::install();
        Self { app, theme }
    }

    /// The underlying GTK application.
    pub fn application(&self) -> &Application {
        &self.app
    }

    /// The shared theme manager.
    pub fn theme(&self) -> &ThemeManager {
        &self.theme
    }

    /// Registers the activation handler with access to the theme manager.
    pub fn connect_activate<F>(&self, handler: F)
    where
        F: Fn(&Application, &ThemeManager) + 'static,
    {
        let theme = self.theme.clone();
        self.app.connect_activate(move |app| handler(app, &theme));
    }

    /// Runs the application main loop.
    pub fn run(&self) -> glib::ExitCode {
        self.app.run()
    }
}

/// Makes the bundled Tupaicons (and Delima Icons) theme resolvable for Tupai
/// apps.
///
/// When running from a build tree (`target/...`), the checkout's
/// `assets/icons` directory is added to the icon search path so the theme
/// resolves without being installed to `/usr/share/icons`. The active theme
/// name and the interface font are applied by [`ThemeManager`] from
/// `appearance.conf`, so the user's selection survives startup.
fn configure_icon_theme() {
    if let Some(display) = gdk::Display::default()
        && let Some(root) = checkout_icon_root()
    {
        gtk::IconTheme::for_display(&display).add_search_path(root);
    }
}

/// `<repo>/assets/icons` when this binary lives in a checkout; installed
/// builds do not have that tree and return `None`.
fn checkout_icon_root() -> Option<PathBuf> {
    let is_icon_root = |path: &Path| path.join(DEFAULT_ICON_THEME).join("index.theme").is_file();
    if let Ok(executable) = std::env::current_exe() {
        for ancestor in executable.ancestors() {
            let candidate = ancestor.join("assets").join("icons");
            if is_icon_root(&candidate) {
                return Some(candidate);
            }
        }
    }
    let candidate = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("assets")
        .join("icons");
    is_icon_root(&candidate).then_some(candidate)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkout_icon_root_resolves_tupaicons_in_this_repo() {
        let root = checkout_icon_root().expect("checkout icon root");
        assert!(root.join(DEFAULT_ICON_THEME).join("index.theme").is_file());
    }
}
