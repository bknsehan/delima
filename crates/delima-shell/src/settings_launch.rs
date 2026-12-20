//! Launching `delima-settings` from the shell.
//!
//! The shell looks for the binary next to its own executable first (the
//! workspace build layout), then in `PATH`. A missing binary is a status hint,
//! never a panic and never a blocked UI.

use std::path::PathBuf;

/// Environment variable naming an explicit `delima-settings` binary.
pub const SETTINGS_ENV: &str = "DELIMA_SETTINGS";

/// Program name searched on `PATH`.
pub const SETTINGS_PROGRAM: &str = "delima-settings";

/// Resolves the settings binary from explicit inputs.
///
/// `exe_dir` is the directory holding the running shell; `path` is the `PATH`
/// value. Split out so the lookup order is testable without spawning anything.
#[must_use]
pub fn resolve_settings_binary(
    explicit: Option<&std::ffi::OsStr>,
    exe_dir: Option<&std::path::Path>,
    path: Option<&std::ffi::OsStr>,
) -> Option<PathBuf> {
    if let Some(explicit) = explicit {
        let candidate = PathBuf::from(explicit);
        return candidate.is_file().then_some(candidate);
    }
    if let Some(dir) = exe_dir {
        let candidate = dir.join(SETTINGS_PROGRAM);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    path.and_then(|paths| {
        std::env::split_paths(paths)
            .map(|dir| dir.join(SETTINGS_PROGRAM))
            .find(|candidate| candidate.is_file())
    })
}

/// Resolves the settings binary on this machine.
#[must_use]
pub fn settings_binary() -> Option<PathBuf> {
    let explicit = std::env::var_os(SETTINGS_ENV);
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(std::path::Path::to_path_buf));
    let path = std::env::var_os("PATH");
    resolve_settings_binary(explicit.as_deref(), exe_dir.as_deref(), path.as_deref())
}

/// Starts `delima-settings`, optionally opening a page.
///
/// Returns a short status line for the caller to show: success is silent,
/// failure explains itself without blocking the shell.
pub fn launch_settings(page: Option<&str>) -> Result<(), String> {
    let binary = settings_binary().ok_or_else(|| {
        "delima-settings was not found next to delima-shell or in PATH.".to_string()
    })?;
    let mut command = std::process::Command::new(binary);
    if let Some(page) = page {
        command.arg("--page").arg(page);
    }
    crate::layer_preload::sanitize_std_command(&mut command);
    command
        .spawn()
        .map(|mut child| {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        })
        .map_err(|error| format!("Could not start delima-settings: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    fn scratch(name: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!(
            "delima-settings-launch-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        base
    }

    #[test]
    fn explicit_override_wins_when_it_exists() {
        let dir = scratch("explicit");
        let binary = dir.join("delima-settings");
        std::fs::write(&binary, "").unwrap();
        let resolved = resolve_settings_binary(
            Some(binary.as_os_str()),
            None,
            Some(OsStr::new("/nonexistent")),
        );
        assert_eq!(resolved, Some(binary));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sibling_binary_is_preferred_over_path() {
        let exe_dir = scratch("sibling");
        let sibling = exe_dir.join(SETTINGS_PROGRAM);
        std::fs::write(&sibling, "").unwrap();
        let other = scratch("sibling-path");
        std::fs::write(other.join(SETTINGS_PROGRAM), "").unwrap();
        let resolved = resolve_settings_binary(None, Some(&exe_dir), Some(other.as_os_str()));
        assert_eq!(resolved, Some(sibling));
        let _ = std::fs::remove_dir_all(&exe_dir);
        let _ = std::fs::remove_dir_all(&other);
    }

    #[test]
    fn path_lookup_is_the_last_resort() {
        let empty = scratch("empty-exe-dir");
        let path_dir = scratch("path-dir");
        let expected = path_dir.join(SETTINGS_PROGRAM);
        std::fs::write(&expected, "").unwrap();
        let resolved = resolve_settings_binary(None, Some(&empty), Some(path_dir.as_os_str()));
        assert_eq!(resolved, Some(expected));
        let _ = std::fs::remove_dir_all(&empty);
        let _ = std::fs::remove_dir_all(&path_dir);
    }

    #[test]
    fn a_missing_binary_reports_a_hint_instead_of_panicking() {
        let empty = scratch("missing");
        let resolved = resolve_settings_binary(None, Some(&empty), Some(empty.as_os_str()));
        assert_eq!(resolved, None);
        let _ = std::fs::remove_dir_all(&empty);
    }
}
