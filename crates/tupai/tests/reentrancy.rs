//! Regression: a scheme watcher that switches the scheme must not panic.
//!
//! `set_scheme` used to iterate `scheme_watchers` while holding its `RefCell`
//! borrow. A watcher that reacted by calling `set_scheme` — which a radio group
//! does, because changing the group fires `toggled` on the other buttons —
//! re-entered that loop and panicked with "already borrowed". Inside a GTK
//! main loop that panic looks like the application hanging.
//!
//! Both tests drive `ThemeManager`, which persists to the shared appearance
//! file. `cargo test` runs them on separate threads in one process, so a shared
//! path would let one test read the other's write — and with no override at all
//! they would overwrite the user's live `~/.config/delima/appearance.conf`.
//! Each test therefore installs its manager with its own file.

use std::path::PathBuf;

use tupai::{ColorScheme, ThemeManager};

/// A private appearance file, removed on drop.
///
/// The path is unique per test, so the two tests can run concurrently and never
/// touch the user's configuration.
struct IsolatedAppearance {
    path: PathBuf,
}

impl IsolatedAppearance {
    fn new(name: &str) -> Self {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default();
        let path = std::env::temp_dir().join(format!(
            "delima-reentrancy-{name}-{}-{unique}.conf",
            std::process::id()
        ));
        // A stale file from an earlier run must not seed the theme.
        let _ = std::fs::remove_file(&path);
        Self { path }
    }

    /// Installs the theme manager, or skips when there is no display.
    fn manager(&self) -> Option<ThemeManager> {
        gtk::init().ok()?;
        Some(ThemeManager::install_with_path(self.path.clone()))
    }
}

impl Drop for IsolatedAppearance {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        // The atomic save writes a unique temporary sibling; remove any that
        // a panicking test left behind.
        if let Some(parent) = self.path.parent()
            && let Some(name) = self.path.file_name().and_then(|name| name.to_str())
            && let Ok(entries) = std::fs::read_dir(parent)
        {
            for entry in entries.flatten() {
                let file = entry.file_name();
                let file = file.to_string_lossy();
                if file.starts_with(&format!(".{name}.")) && file.ends_with(".tmp") {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
        }
    }
}

#[test]
fn scheme_watcher_may_reenter_set_scheme() {
    let appearance = IsolatedAppearance::new("scheme");
    let Some(theme) = appearance.manager() else {
        eprintln!("no display; skipping");
        return;
    };
    let inner = theme.clone();
    theme.connect_scheme_changed(move |scheme| {
        if scheme == ColorScheme::Light {
            // The shape of the showcase's radio wiring: switching to one
            // scheme makes the group emit `toggled`, which calls back in.
            inner.set_scheme(ColorScheme::Dark);
        }
    });
    theme.set_scheme(ColorScheme::Light);
    assert!(theme.is_dark(), "re-entrant switch must land on Dark");
    // The write went to this test's file, not the user's configuration.
    assert_eq!(theme.appearance_path(), appearance.path.as_path());
}

#[test]
fn palette_watcher_may_reenter_apply() {
    let appearance = IsolatedAppearance::new("palette");
    let Some(theme) = appearance.manager() else {
        eprintln!("no display; skipping");
        return;
    };
    let inner = theme.clone();
    theme.connect_changed(move |dark| {
        // A palette observer that asks for the other palette is legal; it must
        // not panic or deadlock on the watcher list. (The nested call runs to
        // completion; the outer one then finishes, so the final state is the
        // outer request — what matters is that it returns at all.)
        if dark {
            inner.set_scheme(ColorScheme::Light);
        }
    });
    theme.set_scheme(ColorScheme::Dark);
    assert_eq!(theme.scheme(), ColorScheme::Dark);
    assert_eq!(theme.appearance_path(), appearance.path.as_path());
}
