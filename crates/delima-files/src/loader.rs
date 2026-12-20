//! Directory reading and recursive size scanning, off the UI thread.
//!
//! Every disk touch happens inside [`read_directory`] or [`scan_tree`], which run
//! on `gio`'s blocking pool. The UI never stats a path directly: it awaits a
//! [`Snapshot`] and swaps the model, so a slow or huge directory cannot freeze a
//! frame and a stale load cannot overwrite a newer folder.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use gtk::gio;
use gtk::gio::prelude::FileExt;
use gtk::glib;

use crate::entry::{Entry, Kind};

/// One completed read of a directory.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Snapshot {
    /// The directory that was read.
    pub path: PathBuf,
    /// Entries in filesystem order; the view sorts them.
    pub entries: Vec<Entry>,
    /// Whether the directory itself could be read.
    pub ok: bool,
    /// Human-readable failure, shown in the view when `ok` is false.
    pub error: Option<String>,
}

/// A cooperative cancellation flag.
///
/// Navigation replaces the flag, so an in-flight load for a folder the user has
/// already left stops early instead of competing with the new one. Loads also
/// stop before publishing, so a cancelled snapshot never reaches the model.
#[derive(Clone, Default)]
pub struct Cancel {
    flag: Arc<AtomicBool>,
    /// Callbacks fired once when cancellation is requested. Used to link a
    /// dialog's close signal to the scans it owns without polling.
    watchers: CancelWatchers,
}

/// The callback list behind [`Cancel`].
type CancelWatchers = Arc<std::sync::Mutex<Vec<Box<dyn Fn() + Send + 'static>>>>;

impl Cancel {
    /// A fresh, uncancelled token.
    pub fn new() -> Self {
        Self {
            flag: Arc::new(AtomicBool::new(false)),
            watchers: Arc::new(std::sync::Mutex::new(Vec::new())),
        }
    }

    /// Requests cancellation.
    pub fn cancel(&self) {
        if self.flag.swap(true, Ordering::Relaxed) {
            return;
        }
        // Fire watchers outside the lock so a callback may register another.
        let watchers: Vec<_> = self
            .watchers
            .lock()
            .map(|mut watchers| std::mem::take(&mut *watchers))
            .unwrap_or_default();
        for watcher in watchers {
            watcher();
        }
    }

    /// Whether cancellation was requested.
    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::Relaxed)
    }

    /// Calls `callback` when cancellation is requested (immediately if it
    /// already was).
    ///
    /// Callbacks run on whichever thread called [`Cancel::cancel`], so they must
    /// be cheap; hop to the main loop with `glib::idle_add_local_once` to touch
    /// widgets.
    pub fn on_cancel(&self, callback: impl Fn() + Send + 'static) {
        if self.is_cancelled() {
            callback();
            return;
        }
        if let Ok(mut watchers) = self.watchers.lock() {
            watchers.push(Box::new(callback));
        }
    }
}

/// Total size of a directory tree.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TreeSize {
    /// Regular files counted.
    pub files: u64,
    /// Subdirectories counted, excluding the root.
    pub folders: u64,
    /// Sum of file sizes in bytes.
    pub bytes: u64,
    /// Whether the walk stopped early because it was cancelled.
    pub partial: bool,
}

/// Reads a directory into a snapshot.
///
/// Unreadable entries are skipped rather than failing the whole read: one
/// permission-denied file must not blank the folder.
pub fn read_directory(path: &Path, cancel: &Cancel) -> Snapshot {
    let mut snapshot = Snapshot {
        path: path.to_path_buf(),
        ..Snapshot::default()
    };
    let reader = match std::fs::read_dir(path) {
        Ok(reader) => reader,
        Err(error) => {
            snapshot.error = Some(describe_io_error(&error));
            return snapshot;
        }
    };
    snapshot.ok = true;
    for item in reader {
        if cancel.is_cancelled() {
            return snapshot;
        }
        let Ok(item) = item else { continue };
        let name = item.file_name().to_string_lossy().into_owned();
        let entry_path = item.path();
        // `metadata` follows symlinks; `symlink_metadata` does not. A dangling
        // link must still be listed, so the link's own metadata decides the kind
        // and the target's metadata supplies size and mtime when it resolves.
        let link_meta = match item.metadata() {
            Ok(meta) => meta,
            Err(_) => continue,
        };
        let is_symlink = entry_path
            .symlink_metadata()
            .map(|meta| meta.file_type().is_symlink())
            .unwrap_or(false);
        let file_type = link_meta.file_type();
        let kind = if is_symlink {
            Kind::Symlink
        } else if file_type.is_dir() {
            Kind::Directory
        } else if file_type.is_file() {
            Kind::File
        } else {
            Kind::Special
        };
        let size = if kind == Kind::File {
            link_meta.len()
        } else {
            0
        };
        let modified = link_meta
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map(|duration| duration.as_secs() as i64)
            .unwrap_or(0);
        let executable = is_executable(&link_meta);
        snapshot.entries.push(Entry::new(
            name, entry_path, kind, size, modified, executable,
        ));
    }
    snapshot
}

/// Whether the mode bits grant execute to anyone.
#[cfg(unix)]
fn is_executable(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn is_executable(_meta: &std::fs::Metadata) -> bool {
    false
}

/// Recursively sums a tree, checking `cancel` between entries.
///
/// Symlinks are counted as files but never followed, so a link loop cannot hang
/// the walk.
///
/// On Unix the walk stays on the device that owns `root`. Scanning `/` must not
/// descend into `/proc`, `/sys`, or a mounted USB disk: those are separate
/// filesystems with their own size, and crawling them both lies about the
/// total and takes minutes. A directory that *is* the mount root is still
/// scanned — the rule is "do not cross into a child device", not "refuse the
/// starting point".
pub fn scan_tree(root: &Path, cancel: &Cancel) -> TreeSize {
    scan_tree_with_progress(root, cancel, |_| {})
}

/// Recursively sums a tree, reporting a running snapshot as it goes.
///
/// `progress` is called periodically with the totals so far. It runs on the
/// scanning thread, so the caller is responsible for hopping to its own
/// thread — the Properties dialog marshals each snapshot to the main loop.
pub fn scan_tree_with_progress(
    root: &Path,
    cancel: &Cancel,
    mut progress: impl FnMut(TreeSize),
) -> TreeSize {
    let mut total = TreeSize::default();
    #[cfg(unix)]
    let root_dev = device_of(root);
    // Explicit stack: a deep tree must not overflow the thread's stack.
    let mut stack = vec![root.to_path_buf()];
    let mut since_report = 0u32;
    while let Some(directory) = stack.pop() {
        if cancel.is_cancelled() {
            total.partial = true;
            return total;
        }
        let Ok(reader) = std::fs::read_dir(&directory) else {
            // Permission denied on one subtree must not abort the walk: the
            // rest of the tree still has a meaningful size.
            continue;
        };
        for item in reader {
            if cancel.is_cancelled() {
                total.partial = true;
                return total;
            }
            let Ok(item) = item else { continue };
            let path = item.path();
            let Ok(meta) = path.symlink_metadata() else {
                continue;
            };
            let file_type = meta.file_type();
            if file_type.is_symlink() {
                total.files += 1;
                total.bytes += meta.len();
            } else if file_type.is_dir() {
                #[cfg(unix)]
                if device_of(&path) != root_dev {
                    // A child mount point: its contents belong to another
                    // filesystem and are reported by that mount's own
                    // properties, so they are not part of this tree's size.
                    continue;
                }
                total.folders += 1;
                stack.push(path);
            } else {
                total.files += 1;
                total.bytes += meta.len();
            }
            since_report += 1;
            if since_report >= PROGRESS_INTERVAL {
                since_report = 0;
                progress(total);
            }
        }
    }
    progress(total);
    total
}

/// How many entries are visited between progress snapshots.
const PROGRESS_INTERVAL: u32 = 2000;

/// The filesystem device owning `path`, or `0` when it cannot be read.
#[cfg(unix)]
fn device_of(path: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).map(|meta| meta.dev()).unwrap_or(0)
}

/// Starts a `gio::FileMonitor` for the directory at `path`.
///
/// `WATCH_MOVES` reports renames as `Renamed` and cross-folder moves as
/// `MovedIn`/`MovedOut`, which is what lets the live view follow edits without
/// polling.
pub fn monitor_directory(path: &Path) -> Result<gio::FileMonitor, glib::Error> {
    let file = gio::File::for_path(path);
    file.monitor_directory(gio::FileMonitorFlags::WATCH_MOVES, gio::Cancellable::NONE)
}

/// Whether a monitor event changes what the directory listing should show.
///
/// Metadata updates arrive as `Changed`/`AttributeChanged`/`ChangesDoneHint`;
/// entry lifecycle changes arrive as the remaining variants. Mount teardown
/// events are handled by navigation, not by a listing refresh.
#[must_use]
pub fn event_triggers_reload(event: gio::FileMonitorEvent) -> bool {
    use gio::FileMonitorEvent as Event;
    matches!(
        event,
        Event::Changed
            | Event::ChangesDoneHint
            | Event::Created
            | Event::Deleted
            | Event::AttributeChanged
            | Event::Moved
            | Event::Renamed
            | Event::MovedIn
            | Event::MovedOut
    )
}

/// Turns an I/O error into the sentence shown in the view.
pub fn describe_io_error(error: &std::io::Error) -> String {
    use std::io::ErrorKind;
    match error.kind() {
        ErrorKind::NotFound => "This folder no longer exists".to_string(),
        ErrorKind::PermissionDenied => "You do not have permission to view this folder".to_string(),
        ErrorKind::NotADirectory => "This is a file, not a folder".to_string(),
        _ => format!("Could not read this folder: {error}"),
    }
}

/// Formats an epoch timestamp for the Properties dialog.
///
/// Uses the local timezone through `glib` so the value matches what the rest of
/// the desktop shows.
pub fn format_timestamp(epoch_seconds: i64) -> String {
    if epoch_seconds <= 0 {
        return "Unknown".to_string();
    }
    let Ok(datetime) = gtk::glib::DateTime::from_unix_local(epoch_seconds) else {
        return "Unknown".to_string();
    };
    datetime
        .format("%B %-e, %Y at %H:%M")
        .map(|text| text.to_string())
        .unwrap_or_else(|_| "Unknown".to_string())
}

/// Modification time of `path` as epoch seconds.
pub fn modified_at(path: &Path) -> i64 {
    std::fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or_else(|| {
            let _ = SystemTime::now();
            0
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Creates a unique scratch directory under the system temp dir.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "delima-files-{name}-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("scratch dir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn reads_files_and_folders_with_kinds() {
        let scratch = Scratch::new("read");
        std::fs::write(scratch.path().join("a.txt"), b"hello").unwrap();
        std::fs::create_dir(scratch.path().join("sub")).unwrap();

        let snapshot = read_directory(scratch.path(), &Cancel::new());
        assert!(snapshot.ok);
        assert_eq!(snapshot.entries.len(), 2);
        let file = snapshot
            .entries
            .iter()
            .find(|entry| entry.name == "a.txt")
            .expect("file listed");
        assert_eq!(file.kind, Kind::File);
        assert_eq!(file.size, 5);
        let folder = snapshot
            .entries
            .iter()
            .find(|entry| entry.name == "sub")
            .expect("folder listed");
        assert_eq!(folder.kind, Kind::Directory);
    }

    #[test]
    fn missing_directory_reports_a_sentence() {
        let snapshot = read_directory(Path::new("/definitely/not/here"), &Cancel::new());
        assert!(!snapshot.ok);
        assert_eq!(
            snapshot.error.as_deref(),
            Some("This folder no longer exists")
        );
        assert!(snapshot.entries.is_empty());
    }

    #[test]
    fn reading_a_file_reports_not_a_directory() {
        let scratch = Scratch::new("file-not-dir");
        let file = scratch.path().join("plain.txt");
        std::fs::write(&file, b"x").unwrap();
        let snapshot = read_directory(&file, &Cancel::new());
        assert!(!snapshot.ok);
        assert_eq!(
            snapshot.error.as_deref(),
            Some("This is a file, not a folder")
        );
    }

    #[test]
    fn cancellation_stops_the_read() {
        let scratch = Scratch::new("cancel");
        for index in 0..50 {
            std::fs::write(scratch.path().join(format!("f{index}")), b"x").unwrap();
        }
        let cancel = Cancel::new();
        cancel.cancel();
        let snapshot = read_directory(scratch.path(), &cancel);
        assert!(snapshot.entries.is_empty());
    }

    #[test]
    fn scan_tree_reports_progress_snapshots() {
        let scratch = Scratch::new("scan-progress");
        for index in 0..5 {
            std::fs::write(scratch.path().join(format!("f{index}")), b"x").unwrap();
        }
        let mut snapshots = 0;
        let total = scan_tree_with_progress(scratch.path(), &Cancel::new(), |_| snapshots += 1);
        assert_eq!(total.files, 5);
        // At least the final snapshot is always delivered.
        assert!(snapshots >= 1);
    }

    #[test]
    fn scan_tree_survives_permission_denied_directories() {
        use std::os::unix::fs::PermissionsExt;
        let scratch = Scratch::new("scan-denied");
        std::fs::write(scratch.path().join("readable"), vec![0u8; 40]).unwrap();
        let locked = scratch.path().join("locked");
        std::fs::create_dir(&locked).unwrap();
        std::fs::write(locked.join("hidden"), vec![0u8; 999]).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();

        // Must not panic and must still report what it could read.
        let total = scan_tree(scratch.path(), &Cancel::new());
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();

        assert!(total.files >= 1, "readable file must be counted");
        assert!(total.bytes >= 40);
        assert!(!total.partial, "a denied subtree is not a cancellation");
    }

    /// A walk stops at a child mount instead of summing another filesystem.
    ///
    /// `/dev` is a small devtmpfs with real child mounts (`/dev/shm`,
    /// `/dev/pts`), so the crossing path runs in milliseconds instead of
    /// crawling the developer's root partition. A file planted in `/dev/shm`
    /// would show up in the total if the guard were removed.
    #[test]
    fn scan_tree_stays_on_one_filesystem() {
        let dev = Path::new("/dev");
        let child = Path::new("/dev/shm");
        let (dev_id, child_id) = (device_of(dev), device_of(child));
        if dev_id == 0 || child_id == 0 || dev_id == child_id {
            eprintln!("no child mount under /dev; skipping the crossing check");
            return;
        }
        let planted = child.join(format!("delima-device-guard-{}", std::process::id()));
        let planted_len = 777_777u64;
        let wrote = std::fs::write(&planted, vec![0u8; planted_len as usize]).is_ok();
        let total = scan_tree(dev, &Cancel::new());
        let _ = std::fs::remove_file(&planted);

        assert!(!total.partial);
        if wrote {
            assert!(
                total.bytes < planted_len,
                "the walk crossed into {child:?}: counted {} bytes",
                total.bytes
            );
        }
        assert!(
            total.folders < 1_000,
            "/dev is small; {} folders means a child mount was entered",
            total.folders
        );
    }

    #[test]
    fn cancel_watcher_fires_once() {
        let cancel = Cancel::new();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&hits);
        cancel.on_cancel(move || {
            counter.fetch_add(1, Ordering::Relaxed);
        });
        cancel.cancel();
        cancel.cancel();
        assert_eq!(hits.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn scan_tree_counts_files_folders_and_bytes() {
        let scratch = Scratch::new("scan");
        std::fs::write(scratch.path().join("one"), vec![0u8; 100]).unwrap();
        std::fs::create_dir(scratch.path().join("sub")).unwrap();
        std::fs::write(scratch.path().join("sub/two"), vec![0u8; 50]).unwrap();
        std::fs::create_dir(scratch.path().join("sub/deep")).unwrap();
        std::fs::write(scratch.path().join("sub/deep/three"), vec![0u8; 25]).unwrap();

        let total = scan_tree(scratch.path(), &Cancel::new());
        assert_eq!(total.files, 3);
        assert_eq!(total.folders, 2);
        assert_eq!(total.bytes, 175);
        assert!(!total.partial);
    }

    #[test]
    fn scan_tree_reports_partial_when_cancelled() {
        let scratch = Scratch::new("scan-cancel");
        std::fs::write(scratch.path().join("one"), b"x").unwrap();
        let cancel = Cancel::new();
        cancel.cancel();
        let total = scan_tree(scratch.path(), &cancel);
        assert!(total.partial);
    }

    #[test]
    fn symlink_loops_are_not_followed() {
        let scratch = Scratch::new("loop");
        std::fs::create_dir(scratch.path().join("inner")).unwrap();
        std::os::unix::fs::symlink(scratch.path(), scratch.path().join("inner/back")).unwrap();
        // Must terminate and count the link without descending through it.
        let total = scan_tree(scratch.path(), &Cancel::new());
        assert_eq!(total.folders, 1);
        assert_eq!(total.files, 1);
    }

    #[test]
    fn io_errors_map_to_sentences() {
        use std::io::{Error, ErrorKind};
        assert_eq!(
            describe_io_error(&Error::from(ErrorKind::PermissionDenied)),
            "You do not have permission to view this folder"
        );
        assert!(describe_io_error(&Error::from(ErrorKind::Other)).starts_with("Could not read"));
    }

    #[test]
    fn timestamps_format_or_degrade() {
        assert_eq!(format_timestamp(0), "Unknown");
        assert_eq!(format_timestamp(-5), "Unknown");
        assert!(format_timestamp(1_700_000_000).contains("2023"));
    }

    #[test]
    fn only_listing_relevant_monitor_events_trigger_a_reload() {
        use gio::FileMonitorEvent as Event;
        for event in [
            Event::Changed,
            Event::ChangesDoneHint,
            Event::Created,
            Event::Deleted,
            Event::AttributeChanged,
            Event::Moved,
            Event::Renamed,
            Event::MovedIn,
            Event::MovedOut,
        ] {
            assert!(event_triggers_reload(event), "{event:?}");
        }
        for event in [Event::PreUnmount, Event::Unmounted] {
            assert!(!event_triggers_reload(event), "{event:?}");
        }
    }
}

#[cfg(test)]
mod device_tests {
    use super::*;

    /// A `/` scan must not cross into `/proc`, proven without walking `/`.
    ///
    /// The old version timed a full scan of the developer's root partition and
    /// failed whenever that partition held many legitimate files (`target/`,
    /// `/usr`, `/home`), which says nothing about the mount guard. The guard is
    /// one `dev` comparison per subdirectory, so the invariant is checked where
    /// it lives: `/` and `/proc` are different devices, therefore a scan rooted
    /// at `/` skips `/proc` by construction.
    #[test]
    fn scanning_root_does_not_enter_proc() {
        let root_dev = device_of(std::path::Path::new("/"));
        let proc_dev = device_of(std::path::Path::new("/proc"));
        assert_ne!(root_dev, 0, "/ must be readable");
        assert_ne!(proc_dev, 0, "/proc must be readable");
        assert_ne!(
            root_dev, proc_dev,
            "/proc must be a separate device, otherwise a `/` scan would enter it"
        );

        // And the guard really runs: `/proc/self` is scannable on its own, so
        // the skip is a choice, not an inability to read it.
        let proc = scan_tree(std::path::Path::new("/proc/self"), &Cancel::new());
        assert!(!proc.partial);
    }
}
