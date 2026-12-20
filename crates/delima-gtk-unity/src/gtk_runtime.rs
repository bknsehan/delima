//! Shared GTK/Wayland bootstrap for portal dialogs.
//!
//! The daemon starts without any GTK initialization so it can own its bus name
//! and answer `Settings` immediately. UI portal services call
//! [`ensure_theme`] lazily when a dialog is actually requested, and every dialog
//! shares the single installed theme. Service units set
//! `GDK_DEBUG=no-portals` so GTK inside the portal backend never queries
//! `org.freedesktop.portal.Settings` back through the portal bus.

use std::cell::RefCell;
use std::ffi::OsStr;
use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};

thread_local! {
    static THEME: RefCell<Option<tupai::ThemeManager>> = const { RefCell::new(None) };
}

/// Resolves the runtime directory from `XDG_RUNTIME_DIR` and, when absent,
/// from the uid in `/proc/self/status`.
#[must_use]
pub(crate) fn resolve_runtime_dir(
    xdg_runtime_dir: Option<&OsStr>,
    proc_status: Option<&str>,
) -> PathBuf {
    if let Some(dir) = xdg_runtime_dir {
        let dir = PathBuf::from(dir);
        if !dir.as_os_str().is_empty() {
            return dir;
        }
    }
    let uid = proc_status.and_then(parse_proc_uid).unwrap_or(1000);
    PathBuf::from(format!("/run/user/{uid}"))
}

fn parse_proc_uid(status: &str) -> Option<u32> {
    status.lines().find_map(|line| {
        let rest = line.strip_prefix("Uid:")?;
        rest.split_whitespace().next()?.parse::<u32>().ok()
    })
}

/// Runtime directory for this process.
pub(crate) fn runtime_dir() -> PathBuf {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR");
    let status = std::fs::read_to_string("/proc/self/status").ok();
    resolve_runtime_dir(runtime.as_deref(), status.as_deref())
}

/// Sort key for `wayland-<number>` sockets: numeric order, non-numeric last.
fn wayland_socket_sort_key(name: &str) -> (u32, &str) {
    let suffix = name
        .strip_prefix("wayland-")
        .and_then(|rest| rest.parse::<u32>().ok());
    (suffix.unwrap_or(u32::MAX), name)
}

fn push_candidate(candidates: &mut Vec<String>, name: &str) {
    let trimmed = name.trim();
    if !trimmed.is_empty() && !candidates.iter().any(|existing| existing == trimmed) {
        candidates.push(trimmed.to_owned());
    }
}

/// Display names to try when GDK has no default display yet.
///
/// `WAYLAND_DISPLAY` is tried first when present; otherwise (or if it is stale)
/// every active `wayland-*` socket in the runtime directory is offered in
/// numeric order so the portal can open the compositor's socket directly.
#[must_use]
pub(crate) fn wayland_display_candidates(
    runtime_dir: Option<&Path>,
    env_display: Option<&OsStr>,
) -> Vec<String> {
    let mut candidates: Vec<String> = Vec::new();
    if let Some(display) = env_display.and_then(OsStr::to_str) {
        push_candidate(&mut candidates, display);
    }
    if let Some(dir) = runtime_dir
        && let Ok(entries) = std::fs::read_dir(dir)
    {
        let mut scanned = Vec::new();
        for entry in entries.flatten() {
            let file_name = entry.file_name();
            let Some(name) = file_name.to_str() else {
                continue;
            };
            if !name.starts_with("wayland-") {
                continue;
            }
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_socket() {
                scanned.push(name.to_owned());
            }
        }
        scanned.sort_by(|left, right| {
            wayland_socket_sort_key(left).cmp(&wayland_socket_sort_key(right))
        });
        for name in scanned {
            push_candidate(&mut candidates, &name);
        }
    }
    candidates
}

/// Ensures GTK owns a live display, opening the Wayland socket explicitly
/// when the portal process did not inherit `WAYLAND_DISPLAY`.
pub fn open_display() -> Result<gtk::gdk::Display, String> {
    if gtk::init().is_ok()
        && let Some(display) = gtk::gdk::Display::default()
    {
        return Ok(display);
    }
    let runtime = runtime_dir();
    let env_display = std::env::var_os("WAYLAND_DISPLAY");
    let candidates = wayland_display_candidates(Some(&runtime), env_display.as_deref());
    for name in &candidates {
        let Some(display) = gtk::gdk::Display::open(Some(name.as_str())) else {
            continue;
        };
        gtk::gdk::DisplayManager::get().set_default_display(&display);
        if gtk::init().is_ok() && gtk::gdk::Display::default().is_some() {
            return Ok(display);
        }
    }
    if candidates.is_empty() {
        Err(format!(
            "GTK display unavailable: WAYLAND_DISPLAY is unset and no active wayland-* socket was found in {}",
            runtime.display()
        ))
    } else {
        Err(format!(
            "GTK display unavailable: could not open Wayland display (tried {}) in {}",
            candidates.join(", "),
            runtime.display()
        ))
    }
}

/// Installs the shared Tupai theme once per process and returns a clone.
///
/// Requires the caller to be on the GTK main thread when first initialized.
pub fn ensure_theme() -> Result<tupai::ThemeManager, String> {
    if let Some(theme) = THEME.with(|slot| slot.borrow().clone()) {
        return Ok(theme);
    }
    let _display = open_display()?;
    let theme = tupai::ThemeManager::install();
    Ok(THEME.with(|slot| {
        let mut slot = slot.borrow_mut();
        if let Some(existing) = slot.as_ref() {
            return existing.clone();
        }
        *slot = Some(theme.clone());
        theme
    }))
}

#[cfg(test)]
mod tests {
    use super::wayland_display_candidates;
    use std::ffi::OsStr;

    #[test]
    fn wayland_display_candidates_prefer_env_then_numeric_sockets() {
        let directory = std::env::temp_dir().join(format!(
            "delima-wayland-scan-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&directory).expect("scratch directory");
        let _two =
            std::os::unix::net::UnixListener::bind(directory.join("wayland-2")).expect("bind 2");
        let _ten =
            std::os::unix::net::UnixListener::bind(directory.join("wayland-10")).expect("bind 10");
        std::fs::write(directory.join("wayland-3"), b"not a socket").expect("decoy file");
        let _other =
            std::os::unix::net::UnixListener::bind(directory.join("other-1")).expect("bind other");

        assert_eq!(
            wayland_display_candidates(Some(&directory), Some(OsStr::new("wayland-7"))),
            vec!["wayland-7", "wayland-2", "wayland-10"]
        );
        assert_eq!(
            wayland_display_candidates(Some(&directory), Some(OsStr::new("  "))),
            vec!["wayland-2", "wayland-10"]
        );
        assert_eq!(
            wayland_display_candidates(Some(&directory), Some(OsStr::new("wayland-2"))),
            vec!["wayland-2", "wayland-10"]
        );
        assert!(wayland_display_candidates(None, None).is_empty());

        let _ = std::fs::remove_dir_all(&directory);
    }
}
