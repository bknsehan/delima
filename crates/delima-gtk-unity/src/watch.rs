//! Live watcher for `appearance.conf` and the GNOME color scheme.
//!
//! Atomic saves replace the inode, so the *directory* is watched: a single
//! file watch would stop following the appearance file after the first
//! rename. Both `delima-gtk-unity watch` and the portal daemon use this loop.

use std::cell::{Cell, RefCell};
use std::fmt;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use gtk::gio;
use gtk::gio::prelude::*;
use gtk::glib;
use tupai::Appearance;

/// Failure to install the watches.
#[derive(Debug)]
pub enum WatchError {
    /// The appearance directory could not be created or read.
    Io(std::io::Error),
    /// GIO refused to create a monitor or settings object.
    Glib(glib::Error),
}

impl fmt::Display for WatchError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "{error}"),
            Self::Glib(error) => write!(formatter, "{error}"),
        }
    }
}

impl std::error::Error for WatchError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Glib(error) => Some(error),
        }
    }
}

impl From<std::io::Error> for WatchError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<glib::Error> for WatchError {
    fn from(error: glib::Error) -> Self {
        Self::Glib(error)
    }
}

/// Installed appearance/watcher resources.
///
/// Holding this keeps the file and settings monitors alive; dropping it stops
/// them. The first callback is queued on the current main context's idle
/// priority so installing the watcher never runs a sync before the caller's
/// main loop (and D-Bus bus name) starts.
pub struct Watcher {
    _monitor: gio::FileMonitor,
    _desktop: Option<gio::Settings>,
    initial: Option<glib::SourceId>,
}

impl Drop for Watcher {
    fn drop(&mut self) {
        if let Some(source) = self.initial.take() {
            source.remove();
        }
    }
}

impl Watcher {
    /// Installs the appearance and GNOME color-scheme watches.
    ///
    /// `on_change` fires once with the current file after the main context
    /// starts running, then after every appearance write (palette, font, icon
    /// theme or other setting) and after every
    /// `org.gnome.desktop.interface color-scheme` change that actually flips
    /// the resolved palette ([`tupai::ColorScheme::System`] resolves through
    /// that key, so the file alone is not enough). Syncing writes the same key
    /// back, so the resolved state is cached and an echo of our own write never
    /// re-enters the callback.
    pub fn install<F>(on_change: F) -> Result<Self, WatchError>
    where
        F: FnMut(&Appearance) + 'static,
    {
        Self::install_at(tupai::appearance_path(), on_change)
    }

    fn install_at<F>(path: PathBuf, on_change: F) -> Result<Self, WatchError>
    where
        F: FnMut(&Appearance) + 'static,
    {
        let parent = path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        std::fs::create_dir_all(&parent)?;

        let watched = gio::File::for_path(&path);
        let monitor = gio::File::for_path(&parent).monitor_directory(
            gio::FileMonitorFlags::WATCH_MOVES,
            None::<&gio::Cancellable>,
        )?;

        let handler: Rc<RefCell<F>> = Rc::new(RefCell::new(on_change));
        let last = Rc::new(RefCell::new(tupai::load_appearance(&path)));
        // The resolved dark state is cached too: syncing writes the GNOME
        // `color-scheme` key, and that write echoes back through the settings
        // watch. Firing on it would make the daemon sync itself in a loop.
        let last_dark = Rc::new(Cell::new(None));
        let fire: Rc<dyn Fn(bool)> = {
            let handler = handler.clone();
            let last = last.clone();
            let last_dark = last_dark.clone();
            let path = path.clone();
            Rc::new(move |force: bool| {
                let current = tupai::load_appearance(&path);
                let dark = crate::palette::resolve_dark(&current);
                if force || *last.borrow() != current || last_dark.get() != Some(dark) {
                    *last.borrow_mut() = current.clone();
                    last_dark.set(Some(dark));
                    (handler.borrow_mut())(&current);
                }
            })
        };

        {
            let fire = fire.clone();
            monitor.connect_changed(move |_, file, other_file, event| {
                let relevant = matches!(
                    event,
                    gio::FileMonitorEvent::Changed
                        | gio::FileMonitorEvent::ChangesDoneHint
                        | gio::FileMonitorEvent::Created
                        | gio::FileMonitorEvent::MovedIn
                        | gio::FileMonitorEvent::Renamed
                        | gio::FileMonitorEvent::Moved
                );
                let target = file.equal(&watched)
                    || other_file.is_some_and(|other_file| other_file.equal(&watched));
                if relevant && target {
                    fire(false);
                }
            });
        }

        let desktop = gio::SettingsSchemaSource::default()
            .and_then(|source| source.lookup("org.gnome.desktop.interface", true))
            .filter(|schema| schema.has_key("color-scheme"))
            .map(|_| gio::Settings::new("org.gnome.desktop.interface"));
        if let Some(desktop) = desktop.as_ref() {
            let fire = fire.clone();
            desktop.connect_changed(Some("color-scheme"), move |_, _| fire(false));
        }

        // One pass so a freshly started daemon is never stale, but deferred
        // until the caller's main loop is running.
        let initial = glib::idle_add_local_once(move || fire(true));

        Ok(Self {
            _monitor: monitor,
            _desktop: desktop,
            initial: Some(initial),
        })
    }
}

/// Runs the default main loop, calling `on_change` for every new appearance.
///
/// See [`Watcher::install`] for callback semantics.
pub fn run<F>(on_change: F) -> Result<(), WatchError>
where
    F: FnMut(&Appearance) + 'static,
{
    let _watcher = Watcher::install(on_change)?;
    glib::MainLoop::new(None, false).run();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{WatchError, Watcher};
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn temporary_root(name: &str) -> PathBuf {
        static SERIAL: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "delima-gtk-unity-watch-{}-{name}-{}",
            std::process::id(),
            SERIAL.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&path);
        path
    }

    #[test]
    fn install_reports_unwritable_config_directory() {
        let root = temporary_root("blocked");
        fs::create_dir_all(&root).expect("scratch root");
        let blocker = root.join("blocker");
        fs::write(&blocker, b"not a directory").expect("blocker file");
        let appearance = blocker.join("delima").join("appearance.conf");

        match Watcher::install_at(appearance, |_| {}) {
            Err(WatchError::Io(error)) => {
                assert_eq!(
                    error.kind(),
                    std::io::ErrorKind::NotADirectory,
                    "unexpected io error: {error}"
                );
            }
            Err(other) => panic!("expected an io watch error, got {other}"),
            Ok(_) => panic!("watcher installed under a regular file"),
        }
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn install_reports_permission_denied_for_read_only_config_root() {
        let root = temporary_root("readonly");
        let locked = root.join("locked");
        fs::create_dir_all(&locked).expect("locked directory");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).expect("chmod locked");
        let probe = locked.join(".writable-probe");
        if fs::create_dir(&probe).is_ok() {
            // Running as root: permission bits do not block directory creation.
            let _ = fs::remove_dir(&probe);
            let _ = fs::set_permissions(&locked, fs::Permissions::from_mode(0o755));
            let _ = fs::remove_dir_all(root);
            return;
        }

        let appearance = locked.join("delima").join("appearance.conf");
        let result = Watcher::install_at(appearance, |_| {});
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).expect("restore locked");
        match result {
            Err(WatchError::Io(error)) => assert_eq!(
                error.kind(),
                std::io::ErrorKind::PermissionDenied,
                "unexpected io error: {error}"
            ),
            Err(other) => panic!("expected an io watch error, got {other}"),
            Ok(_) => panic!("watcher installed under a read-only config root"),
        }
        let _ = fs::remove_dir_all(root);
    }
}
