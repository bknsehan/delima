//! Serialises the tests that initialise GTK.
//!
//! `#[gtk::test]` makes its own `gtk::init()` call, but `cargo test` runs every
//! test in a binary on separate threads: two GTK-initialising tests race and the
//! loser panics or stalls. The generated harness cannot coordinate across test
//! functions, so the lock lives here and each GTK test takes it first.

use std::sync::{Mutex, MutexGuard};

static LOCK: Mutex<()> = Mutex::new(());

/// Holds the GTK initialisation lock for the duration of a test.
///
/// The guard is returned so the caller keeps the lock alive; a poisoned lock
/// (a previous test panicked while holding it) is recovered instead of
/// cascading the failure into every later test.
pub fn lock() -> MutexGuard<'static, ()> {
    LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Emit startup before attaching any application windows in GTK tests.
pub fn application() -> gtk::Application {
    use gtk::prelude::ApplicationExt;

    use std::sync::atomic::{AtomicUsize, Ordering};

    // A previous window may still own its application and D-Bus object path.
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let id = format!(
        "org.delima.Terminal.Test{}",
        NEXT.fetch_add(1, Ordering::Relaxed)
    );
    let app = gtk::Application::new(Some(&id), gtk::gio::ApplicationFlags::NON_UNIQUE);
    app.register(None::<&gtk::gio::Cancellable>).unwrap();
    app
}
