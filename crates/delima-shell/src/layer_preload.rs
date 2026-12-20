//! Startup bootstrap for native `gtk4-layer-shell` mounting.
//!
//! `gtk4-layer-shell` installs a `libwayland-client` request shim by
//! interposing its own symbols, which only works when its library is loaded
//! *before* `libwayland-client`. When a program links them the other way round,
//! `gtk_layer_is_supported()` returns false even on a compositor that
//! advertises `zwlr_layer_shell_v1` — which looks exactly like "no layer-shell
//! support".
//!
//! Rather than depend on the user's link order, the shell re-executes itself
//! once with `LD_PRELOAD` pointing at the shim. Everything here is pure so the
//! decision is unit-testable without a display.

#![cfg_attr(not(feature = "layer-shell"), allow(dead_code))]

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

/// Shared-library name of the shim.
pub const SHIM_NAME: &str = "libgtk4-layer-shell.so.0";

/// Directories searched for the shim when the loader has no cached path.
pub const LIB_DIRS: [&str; 6] = [
    "/usr/lib",
    "/usr/lib64",
    "/usr/local/lib",
    "/lib",
    "/lib64",
    "/opt/lib",
];

/// Marker left in the environment after the re-exec, so a second attempt never
/// loops.
pub const PRELOADED_MARKER: &str = "DELIMA_LAYER_PRELOADED";

/// Renderer the bootstrap pins for a native mount.
///
/// Under GTK's default Vulkan renderer `gtk_layer_is_supported()` reports false
/// even when the compositor advertises `zwlr_layer_shell_v1`, which silently
/// demotes the shell to a floating preview window. The GL renderer reports it
/// correctly, and the shell's own surfaces are plain GL anyway.
pub const NATIVE_RENDERER: &str = "gl";

/// Removes every `libgtk4-layer-shell` entry from an `LD_PRELOAD` value.
///
/// Returns `None` when nothing remains (so the child must have `LD_PRELOAD`
/// unset) and `Some(cleaned)` otherwise. An unrelated value is returned
/// byte-for-byte unchanged so non-shim preloads keep working.
#[must_use]
pub fn strip_layer_preload(value: Option<&OsStr>) -> Option<OsString> {
    let value = value?;
    let text = value.to_string_lossy();
    let entries: Vec<&str> = text
        .split(|c: char| c == ':' || c.is_whitespace())
        .filter(|entry| !entry.is_empty())
        .collect();
    let kept: Vec<&str> = entries
        .iter()
        .copied()
        .filter(|entry| !entry.contains("libgtk4-layer-shell"))
        .collect();
    if kept.len() == entries.len() {
        return Some(value.to_os_string());
    }
    if kept.is_empty() {
        None
    } else {
        Some(OsString::from(kept.join(":")))
    }
}

/// Sanitized `LD_PRELOAD` value for a child process.
///
/// `None` means the variable must be removed from the child environment.
#[must_use]
pub fn child_preload() -> Option<OsString> {
    strip_layer_preload(std::env::var_os("LD_PRELOAD").as_deref())
}

/// Scrubs the layer-shell shim from a GIO subprocess launcher's environment.
pub fn sanitize_gio_launcher(launcher: &gtk::gio::SubprocessLauncher) {
    match child_preload() {
        Some(preload) => launcher.setenv("LD_PRELOAD", &preload, true),
        None => launcher.unsetenv("LD_PRELOAD"),
    }
}

/// Scrubs the layer-shell shim from a `std::process::Command`'s environment.
pub fn sanitize_std_command(command: &mut std::process::Command) {
    match child_preload() {
        Some(preload) => command.env("LD_PRELOAD", preload),
        None => command.env_remove("LD_PRELOAD"),
    };
}

/// Whether `preload` already names the shim.
#[must_use]
pub fn preload_contains_shim(preload: Option<&std::ffi::OsStr>) -> bool {
    preload.is_some_and(|value| {
        std::env::split_paths(value).any(|entry| {
            entry
                .file_name()
                .is_some_and(|name| name == SHIM_NAME || name == "libgtk4-layer-shell.so")
        })
    })
}

/// Finds the shim below one of `dirs`.
#[must_use]
pub fn find_shim(dirs: &[PathBuf]) -> Option<PathBuf> {
    dirs.iter()
        .map(|dir| dir.join(SHIM_NAME))
        .find(|candidate| candidate.is_file())
}

/// Whether this process should re-exec itself before initializing GTK.
///
/// True for a native mount that has not been bootstrapped yet and either has no
/// shim preloaded or would start on a renderer that hides the layer-shell
/// global. A machine without the shim simply falls back to preview mode, which
/// is what `shim: None` expresses.
#[must_use]
pub fn needs_preload(
    layer_shell: bool,
    preload: Option<&std::ffi::OsStr>,
    marker: Option<&std::ffi::OsStr>,
    shim: Option<&Path>,
) -> bool {
    layer_shell && marker.is_none() && shim.is_some() && !preload_contains_shim(preload)
}

/// Whether the bootstrap should also pin [`NATIVE_RENDERER`].
///
/// Only an unset or explicit Vulkan choice is replaced; a user who picked
/// `cairo` or `gl` keeps their renderer.
#[must_use]
pub fn needs_renderer_pin(renderer: Option<&std::ffi::OsStr>) -> bool {
    match renderer {
        None => true,
        Some(value) => value.eq_ignore_ascii_case("vulkan"),
    }
}

/// Re-executes this process with the shim preloaded.
///
/// `exec` replaces the image, so no second process survives and the exit status
/// still belongs to the shell. Returns only on failure.
pub fn re_exec(shim: &Path) -> std::io::Error {
    use std::os::unix::process::CommandExt;

    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(error) => return error,
    };
    let mut preload = OsString::from(shim.as_os_str());
    if let Some(existing) = std::env::var_os("LD_PRELOAD")
        && !existing.is_empty()
    {
        preload.push(":");
        preload.push(existing);
    }
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let mut command = std::process::Command::new(exe);
    command
        .args(args)
        .env("LD_PRELOAD", preload)
        .env(PRELOADED_MARKER, "1");
    if needs_renderer_pin(std::env::var_os("GSK_RENDERER").as_deref()) {
        command.env("GSK_RENDERER", NATIVE_RENDERER);
    }
    command.exec()
}

/// Re-executes the shell when a native mount needs the bootstrap.
///
/// The re-exec happens before GTK initializes, so both the shim order and the
/// renderer are in place for the one and only display connection.
pub fn ensure_preloaded(layer_shell: bool) {
    if !layer_shell {
        return;
    }
    let preload = std::env::var_os("LD_PRELOAD");
    let marker = std::env::var_os(PRELOADED_MARKER);
    let dirs: Vec<PathBuf> = LIB_DIRS.iter().map(PathBuf::from).collect();
    let shim = find_shim(&dirs);
    let needs_shim = needs_preload(
        layer_shell,
        preload.as_deref(),
        marker.as_deref(),
        shim.as_deref(),
    );
    let needs_renderer =
        marker.is_none() && needs_renderer_pin(std::env::var_os("GSK_RENDERER").as_deref());
    if !needs_shim && !needs_renderer {
        return;
    }
    // Without the shim installed the build cannot mount natively at all, so
    // there is nothing to gain from a re-exec for the renderer alone.
    let Some(shim) = shim else {
        return;
    };
    let error = re_exec(&shim);
    // `exec` only returns on failure; a compositor without layer-shell still
    // has the preview fallback, so this is a note, not a fatal error.
    eprintln!(
        "delima-shell: could not preload {} ({error}); trying without it",
        shim.display()
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    fn scratch(name: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!(
            "delima-layer-preload-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        base
    }

    #[test]
    fn detects_an_existing_preload_in_any_position() {
        let value = format!("/usr/lib/{SHIM_NAME}:/usr/lib/libfoo.so");
        assert!(preload_contains_shim(Some(OsStr::new(&value))));
        let value = format!("/usr/lib/libfoo.so:/usr/lib/{SHIM_NAME}");
        assert!(preload_contains_shim(Some(OsStr::new(&value))));
        assert!(!preload_contains_shim(Some(OsStr::new(
            "/usr/lib/libfoo.so"
        ))));
        assert!(!preload_contains_shim(None));
    }

    #[test]
    fn strip_layer_preload_removes_only_the_shim() {
        // Sole shim: nothing remains, so the child must unset LD_PRELOAD.
        assert_eq!(
            strip_layer_preload(Some(OsStr::new("/usr/lib/libgtk4-layer-shell.so"))),
            None
        );
        assert_eq!(
            strip_layer_preload(Some(OsStr::new(
                "/usr/lib/libfoo.so /usr/lib/libgtk4-layer-shell.so"
            ))),
            Some(OsString::from("/usr/lib/libfoo.so"))
        );
        assert_eq!(
            strip_layer_preload(Some(OsStr::new(
                "/usr/lib/libgtk4-layer-shell.so:/usr/lib/libfoo.so:/usr/lib/libbar.so"
            ))),
            Some(OsString::from("/usr/lib/libfoo.so:/usr/lib/libbar.so"))
        );
        // Unrelated preloads are preserved verbatim.
        assert_eq!(
            strip_layer_preload(Some(OsStr::new("/usr/lib/libfoo.so:/usr/lib/libbar.so"))),
            Some(OsString::from("/usr/lib/libfoo.so:/usr/lib/libbar.so"))
        );
        assert_eq!(strip_layer_preload(None), None);
    }

    #[test]
    fn finds_the_shim_in_a_search_directory() {
        let dir = scratch("find");
        std::fs::write(dir.join(SHIM_NAME), "").unwrap();
        assert_eq!(
            find_shim(std::slice::from_ref(&dir)),
            Some(dir.join(SHIM_NAME))
        );
        assert_eq!(find_shim(&[dir.join("nope")]), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn renderer_is_pinned_only_when_it_would_hide_the_global() {
        assert!(needs_renderer_pin(None));
        assert!(needs_renderer_pin(Some(OsStr::new("vulkan"))));
        assert!(needs_renderer_pin(Some(OsStr::new("Vulkan"))));
        assert!(!needs_renderer_pin(Some(OsStr::new("gl"))));
        assert!(!needs_renderer_pin(Some(OsStr::new("cairo"))));
    }

    #[test]
    fn preload_is_needed_only_once_for_a_layer_shell_mount() {
        let shim = PathBuf::from("/usr/lib").join(SHIM_NAME);
        // A preview mount never re-executes.
        assert!(!needs_preload(false, None, None, Some(&shim)));
        // First layer-shell start: preload.
        assert!(needs_preload(true, None, None, Some(&shim)));
        // An unrelated preload does not satisfy the shim requirement; the
        // marker is what proves the bootstrap already ran.
        assert!(needs_preload(
            true,
            Some(OsStr::new("/usr/lib/x.so")),
            None,
            Some(&shim)
        ));
        assert!(!needs_preload(
            true,
            Some(shim.as_os_str()),
            None,
            Some(&shim)
        ));
        assert!(!needs_preload(
            true,
            None,
            Some(OsStr::new("1")),
            Some(&shim)
        ));
        // No shim installed: nothing to preload, fall back cleanly.
        assert!(!needs_preload(true, None, None, None));
    }
}
