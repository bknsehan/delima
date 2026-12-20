//! Optional-page probes: Waydroid and the Wine/Proton (`delima-win`) stack.
//!
//! Each probe takes its search inputs explicitly so tests never depend on the
//! host, and honours a `DELIMA_PROBE_*` environment override (`1` forces the
//! feature on, `0` forces it off) for verification runs.

use std::path::{Path, PathBuf};

/// Directories searched in addition to `PATH`.
pub const SYSTEM_BIN_DIRS: [&str; 4] = ["/usr/bin", "/usr/local/bin", "/bin", "/opt/bin"];

/// Env override that forces Waydroid detection.
pub const WAYDROID_OVERRIDE: &str = "DELIMA_PROBE_WAYDROID";
/// Env override that forces Wine/Proton detection.
pub const WIN_OVERRIDE: &str = "DELIMA_PROBE_WIN";

/// Result of an optional-feature probe.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Probe {
    /// The feature is present; its page must be shown.
    Available,
    /// The feature is absent; its page must be hidden entirely.
    #[default]
    Missing,
}

impl Probe {
    /// Whether the feature is present.
    #[must_use]
    pub fn available(self) -> bool {
        matches!(self, Self::Available)
    }
}

impl From<bool> for Probe {
    fn from(present: bool) -> Self {
        if present {
            Self::Available
        } else {
            Self::Missing
        }
    }
}

/// Waydroid state, including whether it is currently running.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct WaydroidStatus {
    /// Whether the `waydroid` command exists at all.
    pub installed: bool,
    /// Resolved binary, when one was found.
    pub binary: Option<PathBuf>,
    /// Whether a session directory suggests it is running right now.
    pub running: bool,
}

/// Detected Wine/Proton runners.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct WinRunners {
    /// `wine` executables found on `PATH` or in system bin dirs.
    pub wine: Vec<PathBuf>,
    /// Proton/GE-Proton directories found under Steam or `/opt`.
    pub proton: Vec<PathBuf>,
}

impl WinRunners {
    /// Whether `.exe` click-to-run has anything to run with.
    #[must_use]
    pub fn available(&self) -> bool {
        !self.wine.is_empty() || !self.proton.is_empty()
    }

    /// Display names for the runner list, in a stable order.
    #[must_use]
    pub fn labels(&self) -> Vec<String> {
        let mut labels: Vec<String> = self
            .wine
            .iter()
            .filter_map(|path| path.file_name())
            .map(|name| format!("Wine · {}", name.to_string_lossy()))
            .collect();
        labels.extend(
            self.proton
                .iter()
                .filter_map(|path| path.file_name())
                .map(|name| format!("Proton · {}", name.to_string_lossy())),
        );
        labels
    }
}

/// Resolves an override value (`1`/`0`) from an explicit string.
fn override_from(value: Option<&str>) -> Option<bool> {
    match value.map(str::trim) {
        Some("1" | "true" | "yes" | "on") => Some(true),
        Some("0" | "false" | "no" | "off") => Some(false),
        _ => None,
    }
}

/// Finds `program` in `dirs`.
fn find_in(dirs: &[PathBuf], program: &str) -> Option<PathBuf> {
    dirs.iter()
        .map(|dir| dir.join(program))
        .find(|candidate| candidate.is_file())
}

/// Parses `PATH` into directories.
fn path_dirs(path_env: Option<&std::ffi::OsStr>) -> Vec<PathBuf> {
    path_env
        .map(|paths| std::env::split_paths(paths).collect())
        .unwrap_or_default()
}

/// Probes Waydroid with explicit inputs.
#[must_use]
pub fn probe_waydroid_in(dirs: &[PathBuf], override_value: Option<&str>) -> WaydroidStatus {
    if let Some(forced) = override_from(override_value) {
        return WaydroidStatus {
            installed: forced,
            binary: if forced {
                Some(PathBuf::from("waydroid"))
            } else {
                None
            },
            running: forced && waydroid_session_present(Path::new("/run/waydroid")),
        };
    }
    match find_in(dirs, "waydroid") {
        Some(binary) => WaydroidStatus {
            installed: true,
            binary: Some(binary),
            running: waydroid_session_present(Path::new("/run/waydroid")),
        },
        None => WaydroidStatus::default(),
    }
}

/// Probes Waydroid on this machine (`PATH`, system dirs, env override).
#[must_use]
pub fn probe_waydroid() -> WaydroidStatus {
    let mut dirs = path_dirs(std::env::var_os("PATH").as_deref());
    dirs.extend(SYSTEM_BIN_DIRS.iter().map(PathBuf::from));
    let override_value = std::env::var(WAYDROID_OVERRIDE).ok();
    probe_waydroid_in(&dirs, override_value.as_deref())
}

/// Whether a Waydroid session directory exists.
fn waydroid_session_present(run_dir: &Path) -> bool {
    run_dir.is_dir()
}

/// Probes Wine/Proton runners with explicit inputs.
///
/// `steam_dirs` are `compatibilitytools.d` roots; `extra_dirs` are the other
/// places Proton builds are commonly unpacked.
#[must_use]
pub fn probe_win_in(
    bin_dirs: &[PathBuf],
    steam_dirs: &[PathBuf],
    override_value: Option<&str>,
) -> WinRunners {
    if let Some(forced) = override_from(override_value) {
        return if forced {
            WinRunners {
                wine: vec![PathBuf::from("/usr/bin/wine")],
                proton: vec![PathBuf::from("GE-Proton")],
            }
        } else {
            WinRunners::default()
        };
    }
    let mut wine: Vec<PathBuf> = ["wine", "wine64"]
        .iter()
        .filter_map(|program| find_in(bin_dirs, program))
        .collect();
    wine.sort();
    wine.dedup();

    let mut proton = Vec::new();
    for root in steam_dirs {
        collect_proton_dirs(root, &mut proton);
    }
    proton.sort();
    proton.dedup();

    WinRunners { wine, proton }
}

/// Collects Proton directories below one `compatibilitytools.d` root.
fn collect_proton_dirs(root: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        if name.contains("proton") {
            out.push(path);
        }
    }
}

/// Probes Wine/Proton on this machine (`PATH`, Steam, `/opt`, env override).
#[must_use]
pub fn probe_win() -> WinRunners {
    let mut bin_dirs = path_dirs(std::env::var_os("PATH").as_deref());
    bin_dirs.extend(SYSTEM_BIN_DIRS.iter().map(PathBuf::from));

    let mut runner_dirs = vec![
        PathBuf::from("/usr/share/steam/steamapps/compatibilitytools.d"),
        PathBuf::from("/opt/proton"),
    ];
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        runner_dirs.extend([
            home.join(".steam/steam/steamapps/compatibilitytools.d"),
            home.join(".local/share/Steam/steamapps/compatibilitytools.d"),
            home.join(".local/share/Steam/steamapps/common"),
        ]);
    }

    probe_win_in(
        &bin_dirs,
        &runner_dirs,
        std::env::var(WIN_OVERRIDE).ok().as_deref(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!(
            "delima-settings-probe-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        base
    }

    #[test]
    fn waydroid_override_wins_over_the_filesystem() {
        let dir = scratch("waydroid-override");
        let status = probe_waydroid_in(std::slice::from_ref(&dir), Some("1"));
        assert!(status.installed);
        assert_eq!(status.binary.as_deref(), Some(Path::new("waydroid")));

        std::fs::write(dir.join("waydroid"), "").unwrap();
        let forced_off = probe_waydroid_in(std::slice::from_ref(&dir), Some("0"));
        assert!(!forced_off.installed);
        assert_eq!(forced_off.binary, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn waydroid_is_absent_without_the_binary() {
        let dir = scratch("waydroid-missing");
        let status = probe_waydroid_in(std::slice::from_ref(&dir), None);
        assert!(!status.installed);
        assert_eq!(Probe::from(status.installed), Probe::Missing);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn waydroid_is_found_in_a_search_directory() {
        let dir = scratch("waydroid-present");
        std::fs::write(dir.join("waydroid"), "#!/bin/sh\n").unwrap();
        let status = probe_waydroid_in(std::slice::from_ref(&dir), None);
        assert!(status.installed);
        assert_eq!(status.binary, Some(dir.join("waydroid")));
        assert_eq!(Probe::from(status.installed), Probe::Available);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wine_and_proton_are_both_detected() {
        let bin = scratch("win-bin");
        std::fs::write(bin.join("wine"), "").unwrap();
        let tools = scratch("win-tools");
        std::fs::create_dir_all(tools.join("GE-Proton9-20")).unwrap();
        std::fs::create_dir_all(tools.join("Other")).unwrap();

        let runners = probe_win_in(
            std::slice::from_ref(&bin),
            std::slice::from_ref(&tools),
            None,
        );
        assert!(runners.available());
        assert_eq!(runners.wine, vec![bin.join("wine")]);
        assert_eq!(runners.proton, vec![tools.join("GE-Proton9-20")]);
        let labels = runners.labels();
        assert_eq!(labels.len(), 2);
        assert!(labels[0].starts_with("Wine · "));
        assert!(labels[1].starts_with("Proton · GE-Proton9-20"));

        let _ = std::fs::remove_dir_all(&bin);
        let _ = std::fs::remove_dir_all(&tools);
    }

    #[test]
    fn win_override_controls_visibility_both_ways() {
        let empty: [PathBuf; 0] = [];
        let forced_on = probe_win_in(&empty, &empty, Some("1"));
        assert!(forced_on.available());
        let forced_off = probe_win_in(&empty, &empty, Some("0"));
        assert!(!forced_off.available());
        assert_eq!(Probe::from(forced_off.available()), Probe::Missing);
    }

    #[test]
    fn no_runner_means_no_page() {
        let empty = scratch("win-empty");
        let runners = probe_win_in(
            std::slice::from_ref(&empty),
            std::slice::from_ref(&empty),
            None,
        );
        assert!(!runners.available());
        assert!(runners.labels().is_empty());
        let _ = std::fs::remove_dir_all(&empty);
    }
}
