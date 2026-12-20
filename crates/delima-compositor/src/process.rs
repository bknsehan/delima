//! Client spawning, shell launching and renderer capability probes.
//!
//! Both backends (`winit` and `kms`) start the same `delima-shell`, spawn the
//! same clients with the same environment fixes, and must agree on whether
//! `zwp_linux_dmabuf_v1` may be advertised. Keeping that here means the two
//! backends can never disagree about what a client is told.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;

use tracing::{info, warn};

/// Resolves `name` to an executable, preferring a sibling of this binary.
///
/// Running `target/release/delima-compositor` straight from a shell (or from
/// `~`) must still find `delima-shell` / `delima-terminal`, which were built
/// next to it: a `PATH`-only lookup fails even though the helpers exist. The
/// order is sibling of `current_exe()`, then `$PATH`, then the classic
/// `./target/{release,debug}` build-tree paths.
#[must_use]
pub fn resolve_program(name: &str) -> Option<PathBuf> {
    let exe = std::env::current_exe().ok();
    let paths = std::env::var_os("PATH");
    resolve_program_with(exe.as_deref(), name, paths.as_deref())
}

/// Testable form of [`resolve_program`]: the caller supplies the running
/// executable and `PATH` instead of reading the process environment.
fn resolve_program_with(exe: Option<&Path>, name: &str, paths: Option<&OsStr>) -> Option<PathBuf> {
    if let Some(directory) = exe.and_then(Path::parent) {
        let sibling = directory.join(name);
        if sibling.is_file() {
            return Some(sibling);
        }
    }
    if let Some(paths) = paths {
        if let Some(found) = std::env::split_paths(paths)
            .map(|directory| directory.join(name))
            .find(|candidate| candidate.is_file())
        {
            return Some(found);
        }
    }
    ["./target/release", "./target/debug"]
        .into_iter()
        .map(|directory| PathBuf::from(directory).join(name))
        .find(|candidate| candidate.is_file())
}

/// Quotes one argument for the `sh -c` command line [`spawn`] uses.
///
/// Sibling binaries live in the build tree, whose path may contain spaces.
fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// Launches `delima-shell` in native layer-shell mode when it is available.
pub fn launch_shell(socket_name: &str, wallpaper: Option<&std::path::Path>) {
    let Some(program) = resolve_program("delima-shell") else {
        warn!("delima-shell not found; --with-shell ignored");
        return;
    };
    info!(path = %program.display(), "launching delima-shell");
    let mut command = format!(
        "{} --layer-shell",
        shell_quote(&program.display().to_string())
    );
    if let Some(wallpaper) = wallpaper {
        // The path is kept exactly as given (relative paths stay relative to
        // the compositor's own working directory) and quoted so spaces
        // survive `sh -c`.
        command.push_str(" --wallpaper ");
        command.push_str(&shell_quote(&wallpaper.display().to_string()));
    }
    spawn(&command, socket_name);
}

/// Whether a `/proc` command line or `comm` belongs to a PolicyKit agent.
///
/// Linux truncates `comm` to 15 bytes, so the full argv match is authoritative
/// and the short `comm` prefixes only cover processes whose argv is unreadable.
fn process_looks_like_polkit_agent(comm: &str, cmdline: &[u8]) -> bool {
    let comm = comm.trim();
    if comm.starts_with("delima-polkit-") {
        return true;
    }
    let cmdline = String::from_utf8_lossy(cmdline);
    cmdline.split('\0').any(|argument| {
        let name = argument.rsplit('/').next().unwrap_or(argument);
        name == "delima-polkit-agent" || name == "delima-polkit-agent-supervisor"
    })
}

#[cfg(not(test))]
static POLKIT_AGENT_LAUNCHED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Whether another PolicyKit authentication agent is already running.
#[cfg(not(test))]
fn polkit_agent_running() -> bool {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return false;
    };
    let self_pid = std::process::id();
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        if pid == self_pid {
            continue;
        }
        let comm = std::fs::read_to_string(entry.path().join("comm")).unwrap_or_default();
        let cmdline = std::fs::read(entry.path().join("cmdline")).unwrap_or_default();
        if process_looks_like_polkit_agent(&comm, &cmdline) {
            return true;
        }
    }
    false
}

/// Launches `delima-polkit-agent` with the live Wayland socket environment.
///
/// Must run after the compositor has bound its Wayland socket: the agent is a
/// GTK application and exits immediately when no display is available. A
/// pre-existing agent (for example left over from another session) is reused
/// instead of spawning a duplicate.
pub fn launch_polkit_agent(socket_name: &str) {
    #[cfg(test)]
    {
        let _ = socket_name;
        TEST_LAUNCHES.with(|launches| launches.borrow_mut().push("delima-polkit-agent".to_owned()));
    }
    #[cfg(not(test))]
    {
        if POLKIT_AGENT_LAUNCHED.load(std::sync::atomic::Ordering::Acquire) {
            return;
        }
        if polkit_agent_running() {
            POLKIT_AGENT_LAUNCHED.store(true, std::sync::atomic::Ordering::Release);
            info!("delima-polkit-agent already running; not spawning a duplicate");
            return;
        }
        let Some(program) = resolve_program("delima-polkit-agent") else {
            warn!("delima-polkit-agent not found; privileged prompts are unavailable");
            return;
        };
        POLKIT_AGENT_LAUNCHED.store(true, std::sync::atomic::Ordering::Release);
        info!(path = %program.display(), "launching delima-polkit-agent");
        spawn(&shell_quote(&program.display().to_string()), socket_name);
    }
}

#[cfg(not(test))]
static XEMBED_SNI_LAUNCHED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Launches `delima-xembed-sni` once XWayland is ready.
///
/// The bridge claims the X11 system tray selection and exports every docked
/// legacy tray window as a StatusNotifierItem. It is a no-op in tests and when
/// the binary is not installed; a single instance per compositor is enough and
/// the bridge exits by itself when its X11 connection closes (XWayland exit).
#[cfg(not(test))]
pub fn launch_xembed_sni(socket_name: &str) {
    if x11_display().is_none() {
        warn!("delima-xembed-sni not started: XWayland display is not published");
        return;
    }
    if XEMBED_SNI_LAUNCHED.swap(true, std::sync::atomic::Ordering::AcqRel) {
        return;
    }
    let Some(program) = resolve_program("delima-xembed-sni") else {
        warn!("delima-xembed-sni not found; legacy X11 tray icons are unavailable");
        return;
    };
    info!(path = %program.display(), "launching delima-xembed-sni");
    spawn(&shell_quote(&program.display().to_string()), socket_name);
}

/// XWayland display number (`DISPLAY=:N`), or `-1` while unavailable.
static X11_DISPLAY: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

/// Publishes (or clears) the XWayland display number used by child processes.
pub fn set_x11_display(display: Option<u32>) {
    let value = display.map_or(-1, |number| number.min(i32::MAX as u32) as i32);
    X11_DISPLAY.store(value, std::sync::atomic::Ordering::Release);
}

/// Current XWayland display number, if XWayland is ready.
#[must_use]
pub fn x11_display() -> Option<u32> {
    let value = X11_DISPLAY.load(std::sync::atomic::Ordering::Acquire);
    (value >= 0).then_some(value as u32)
}

/// Environment variables every spawned child inherits.
///
/// Split out so tests can assert `DISPLAY` propagation without spawning.
fn child_env_vars(socket_name: &str, display: Option<u32>) -> Vec<(&'static str, String)> {
    let mut vars = vec![
        ("WAYLAND_DISPLAY", socket_name.to_owned()),
        ("DELIMA_COMPOSITOR", "1".to_owned()),
    ];
    if let Some(display) = display {
        vars.push(("DISPLAY", format!(":{display}")));
    }
    vars
}

/// Applies the compositor's child environment to `command`.
fn configure_child_env(
    command: &mut Command,
    socket_name: &str,
    display: Option<u32>,
    dmabuf: bool,
) {
    for (key, value) in child_env_vars(socket_name, display) {
        command.env(key, value);
    }
    // Toolkit overrides such as `GDK_BACKEND` belong to the compositor's own
    // host window (e.g. `broadway` while testing nested), so they are
    // stripped to keep clients on the fresh Wayland socket.
    for variable in ["GDK_BACKEND", "BROADWAY_DISPLAY"] {
        command.env_remove(variable);
    }
    if display.is_none() {
        command.env_remove("DISPLAY");
    }
    // Without a compositor-side dmabuf global, GTK's Vulkan path can fall over;
    // steer it to the GL renderer when the user has not chosen one.
    if !dmabuf && std::env::var_os("GSK_RENDERER").is_none() {
        command.env("GSK_RENDERER", "gl");
    }
}

/// Variables and values pushed to the D-Bus/systemd activation environment.
///
/// The portal frontend (`xdg-desktop-portal`) picks `delima.portal` from
/// `XDG_CURRENT_DESKTOP`, so leaving the desktop identity out makes it fall
/// back to the GTK portal (no ScreenCast interface). `lookup` is injectable so
/// tests can pin the defaults without touching the process environment.
fn activation_environment_variables_with(
    socket_name: &str,
    display: Option<u32>,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Vec<(&'static str, String)> {
    let value_or = |key: &str, default: &str| {
        lookup(key)
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| default.to_owned())
    };
    let mut vars = vec![
        ("WAYLAND_DISPLAY", socket_name.to_owned()),
        ("DELIMA_COMPOSITOR", "1".to_owned()),
        (
            "XDG_CURRENT_DESKTOP",
            value_or("XDG_CURRENT_DESKTOP", "delima"),
        ),
        (
            "XDG_SESSION_DESKTOP",
            value_or("XDG_SESSION_DESKTOP", "delima"),
        ),
        ("XDG_SESSION_TYPE", value_or("XDG_SESSION_TYPE", "wayland")),
    ];
    if let Some(display) = display {
        vars.push(("DISPLAY", format!(":{display}")));
    }
    vars
}

#[cfg(not(test))]
fn activation_environment_variables(
    socket_name: &str,
    display: Option<u32>,
) -> Vec<(&'static str, String)> {
    activation_environment_variables_with(socket_name, display, &|key| {
        std::env::var(key).ok()
    })
}

/// Best-effort activation-environment update for real desktop sessions.
///
/// Never runs in tests or when `DELIMA_NO_ACTIVATION_ENV` is set. The helpers
/// run in one ordered `sh -c` child: D-Bus/systemd learn the compositor env
/// first, then active portal units are restarted without blocking the
/// compositor. The shell is reaped on a detached thread so it cannot become a
/// zombie and cannot stall the event loop.
pub fn publish_activation_environment(socket_name: &str, display: Option<u32>) {
    #[cfg(test)]
    {
        let _ = (socket_name, display);
    }
    #[cfg(not(test))]
    {
        if std::env::var_os("DELIMA_NO_ACTIVATION_ENV").is_some() {
            return;
        }
        let vars = activation_environment_variables(socket_name, display);
        let variables: Vec<&str> = vars.iter().map(|(key, _)| *key).collect();
        let names = variables.join(" ");
        let script = format!(
            "if command -v dbus-update-activation-environment >/dev/null 2>&1; then \
                dbus-update-activation-environment --systemd {names} >/dev/null 2>&1 || true; \
             fi; \
             if command -v systemctl >/dev/null 2>&1; then \
                systemctl --user import-environment {names} >/dev/null 2>&1 || true; \
                systemctl --user --no-block try-restart xdg-desktop-portal.service xdg-desktop-portal-delima.service >/dev/null 2>&1 || true; \
             fi"
        );
        let mut command = Command::new("sh");
        command.arg("-c").arg(script);
        for (key, value) in &vars {
            command.env(key, value);
        }
        command
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        match command.spawn() {
            Ok(mut child) => {
                let _ = std::thread::Builder::new()
                    .name("delima-activation-env".to_owned())
                    .spawn(move || {
                        let _ = child.wait();
                    });
            }
            Err(error) => warn!(%error, "failed to publish activation environment"),
        }
    }
}

/// Spawns a command inheriting the compositor's Wayland environment.
///
/// Toolkit overrides such as `GDK_BACKEND` belong to the compositor's own host
/// window (e.g. `broadway` while testing nested), so they are stripped to keep
/// clients on the fresh Wayland socket.
pub fn spawn(command: &str, socket_name: &str) {
    spawn_with_exit(command, socket_name, None);
}

/// Spawns a command like [`spawn`], optionally stopping `on_exit` when the
/// child process terminates (used by greeter / single-client sessions).
pub fn spawn_with_exit(
    command: &str,
    socket_name: &str,
    on_exit: Option<smithay::reexports::calloop::LoopSignal>,
) {
    let mut child = Command::new("sh");
    child.arg("-c").arg(command);
    configure_child_env(&mut child, socket_name, x11_display(), dmabuf_enabled());
    match child.spawn() {
        Ok(mut child) => {
            let pid = child.id();
            info!(pid, command, "spawned client");
            // A helper that exists but cannot run (wrong architecture, not
            // executable, missing loader) makes `sh` exit within milliseconds.
            // Reaping it on a detached thread turns that into one clear log
            // line instead of a silent missing shell, and reaps every client.
            let label = command.to_owned();
            std::thread::spawn(move || {
                match child.wait() {
                    Ok(status) if status.success() => {
                        tracing::debug!(pid, command = %label, "client exited");
                    }
                    Ok(status) => {
                        warn!(pid, command = %label, %status, "client exited with an error");
                    }
                    Err(error) => {
                        warn!(pid, command = %label, %error, "failed to wait for client");
                    }
                }
                if let Some(signal) = on_exit {
                    signal.stop();
                }
            });
        }
        Err(error) => {
            warn!(%error, command, "failed to spawn client");
            if let Some(signal) = on_exit {
                signal.stop();
            }
        }
    }
}

/// Set at startup once the renderer's dmabuf capability is known.
static DMABUF_ENABLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether the compositor advertised `zwp_linux_dmabuf_v1`.
#[must_use]
pub fn dmabuf_enabled() -> bool {
    DMABUF_ENABLED.load(std::sync::atomic::Ordering::Relaxed)
}

/// Records whether the dmabuf global was advertised.
pub fn set_dmabuf_enabled(enabled: bool) {
    DMABUF_ENABLED.store(enabled, std::sync::atomic::Ordering::Relaxed);
}

/// Explicit environment overrides that force software rendering (or dmabuf off).
///
/// `DELIMA_DISABLE_DMABUF` is an escape hatch for stacks whose dmabuf support
/// is broken; the other two are the standard Mesa software switches.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct SoftwareEnv {
    disable_dmabuf: bool,
    libgl_always_software: bool,
    gallium_driver: Option<String>,
}

impl SoftwareEnv {
    /// Reads the software-rendering overrides from this process's environment.
    #[must_use]
    pub fn from_process() -> Self {
        Self {
            disable_dmabuf: env_flag("DELIMA_DISABLE_DMABUF"),
            libgl_always_software: env_flag("LIBGL_ALWAYS_SOFTWARE"),
            gallium_driver: std::env::var("GALLIUM_DRIVER")
                .ok()
                .map(|driver| driver.trim().to_owned()),
        }
    }

    /// Why dmabuf must be treated as software-backed, if the environment says so.
    #[must_use]
    pub fn reason(&self) -> Option<&'static str> {
        if self.disable_dmabuf {
            return Some("DELIMA_DISABLE_DMABUF");
        }
        if self.libgl_always_software {
            return Some("LIBGL_ALWAYS_SOFTWARE");
        }
        if self.gallium_driver.as_deref().is_some_and(|driver| {
            driver.eq_ignore_ascii_case("llvmpipe") || driver.eq_ignore_ascii_case("softpipe")
        }) {
            return Some("GALLIUM_DRIVER");
        }
        None
    }
}

fn env_flag(name: &str) -> bool {
    std::env::var(name).is_ok_and(|value| {
        let value = value.trim();
        value == "1" || value.eq_ignore_ascii_case("true")
    })
}

/// The software rasteriser actually loaded into this process, if any.
///
/// Deliberately ignores `libgallium`: modern Mesa ships one unified
/// `libgallium-*.so` plus `libdril_dri.so` for hardware drivers too, and the
/// per-driver names (`iris_dri`, `radeonsi_dri`, `libvulkan_*`) never appear
/// in `/proc/self/maps`. Only names unique to the software path count.
#[must_use]
pub fn maps_software_reason(maps: &str) -> Option<&'static str> {
    ["llvmpipe", "softpipe", "swrast"]
        .into_iter()
        .find(|marker| maps.contains(*marker))
}

// Records launches in unit tests instead of executing a helper binary.
#[cfg(test)]
thread_local! {
    static TEST_LAUNCHES: std::cell::RefCell<Vec<String>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Launches a named helper binary, preferring a sibling of the compositor.
///
/// Returns `false` when the helper cannot be resolved (the chord is then a
/// no-op instead of a panic). The program name is resolved exactly like
/// [`resolve_program`]: sibling, then `$PATH`, then `./target/...`.
pub fn spawn_program(name: &str) -> bool {
    let program = resolve_program(name);
    #[cfg(test)]
    {
        TEST_LAUNCHES.with(|launches| launches.borrow_mut().push(name.to_owned()));
        return program.is_some();
    }
    #[cfg(not(test))]
    {
        let Some(program) = program else {
            warn!(program = name, "helper not found; chord ignored");
            return false;
        };
        let socket = std::env::var("DELIMA_WAYLAND_DISPLAY").unwrap_or_default();
        info!(path = %program.display(), program = name, "launching helper");
        spawn(&shell_quote(&program.display().to_string()), &socket);
        true
    }
}

/// Launches `delima-files`.
pub fn spawn_files() {
    spawn_program("delima-files");
}

/// Launches `delima-settings`.
pub fn spawn_settings() {
    spawn_program("delima-settings");
}

/// Takes the helper launches recorded by the current test thread.
#[cfg(test)]
pub fn take_test_launches() -> Vec<String> {
    TEST_LAUNCHES.with(|launches| std::mem::take(&mut *launches.borrow_mut()))
}

/// Built-in terminals tried after the user's configuration, in order.
const FALLBACK_TERMINALS: [&str; 5] = [
    "delima-terminal",
    "foot",
    "alacritty",
    "kitty",
    "weston-terminal",
];

/// The `terminal=` value of a `default-apps.conf` file.
///
/// Blank lines and `#` comments are skipped, surrounding quotes are removed
/// and the last assignment wins.
#[must_use]
fn parse_default_apps_terminal(text: &str) -> Option<String> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| line.split_once('='))
        .filter(|(key, _)| key.trim() == "terminal")
        .map(|(_, value)| value.trim().trim_matches(['"', '\'']).trim().to_owned())
        .rfind(|value| !value.is_empty())
}

/// Entries of an `xdg-terminals.list` file, in preference order.
#[must_use]
fn parse_xdg_terminals_list(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(str::to_owned)
        .collect()
}

/// The program named by a desktop entry's `Exec=` line, without arguments or
/// `%` field codes.
#[must_use]
fn desktop_exec_program(desktop: &str) -> Option<String> {
    let mut in_entry = false;
    for line in desktop.lines().map(str::trim) {
        if line.starts_with('[') {
            in_entry = line == "[Desktop Entry]";
            continue;
        }
        if !in_entry {
            continue;
        }
        if let Some(exec) = line.strip_prefix("Exec=") {
            let first = exec.split_whitespace().next()?.trim_matches('"');
            return (!first.is_empty() && !first.starts_with('%')).then(|| first.to_owned());
        }
    }
    None
}

/// Whether `name` is a plain binary name or an absolute path, with nothing
/// the shell could interpret.
fn is_safe_program_token(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '+' | '/'))
        && (!name.contains('/') || name.starts_with('/'))
}

/// Resolves a configured terminal (`foo.desktop` id or binary name) to a
/// program name, reading desktop entries from `application_dirs`.
#[must_use]
fn terminal_program_name(entry: &str, application_dirs: &[PathBuf]) -> Option<String> {
    let entry = entry.trim();
    let program = if entry.ends_with(".desktop") {
        // Desktop ids never contain a path separator.
        if entry.contains('/') {
            return None;
        }
        application_dirs
            .iter()
            .find_map(|dir| std::fs::read_to_string(dir.join(entry)).ok())
            .and_then(|text| desktop_exec_program(&text))?
    } else {
        entry.to_owned()
    };
    is_safe_program_token(&program).then_some(program)
}

/// Terminal program names in the order they should be tried: the user's
/// `default-apps.conf`, `xdg-terminals.list`, `$TERMINAL`, then the built-in
/// fallbacks starting with `delima-terminal`.
#[must_use]
fn terminal_candidates(home: Option<&Path>, terminal_env: Option<&str>) -> Vec<String> {
    let config = home.map(|home| home.join(".config"));
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(home) = home {
        dirs.push(home.join(".local/share/applications"));
    }
    dirs.push("/usr/local/share/applications".into());
    dirs.push("/usr/share/applications".into());
    let read = |relative: &str| {
        config
            .as_ref()
            .and_then(|config| std::fs::read_to_string(config.join(relative)).ok())
    };
    let mut entries: Vec<String> = Vec::new();
    if let Some(text) = read("delima/default-apps.conf") {
        entries.extend(parse_default_apps_terminal(&text));
    }
    if let Some(text) = read("xdg-terminals.list") {
        entries.extend(parse_xdg_terminals_list(&text));
    }
    entries.extend(terminal_env.map(str::to_owned));
    let mut out: Vec<String> = Vec::new();
    let configured = entries
        .iter()
        .filter_map(|entry| terminal_program_name(entry, &dirs));
    for name in configured.chain(FALLBACK_TERMINALS.map(str::to_owned)) {
        if !out.contains(&name) {
            out.push(name);
        }
    }
    out
}

/// Resolves one terminal candidate: absolute paths must be files, names go
/// through [`resolve_program`].
#[cfg(not(test))]
fn resolve_terminal_program(candidate: &str) -> Option<PathBuf> {
    if candidate.starts_with('/') {
        let path = PathBuf::from(candidate);
        return path.is_file().then_some(path);
    }
    resolve_program(candidate)
}

/// Spawns a terminal, warning if none is installed.
pub fn spawn_terminal() {
    #[cfg(test)]
    {
        TEST_LAUNCHES.with(|launches| launches.borrow_mut().push("terminal".to_owned()));
        return;
    }
    #[cfg(not(test))]
    {
        let socket = std::env::var("DELIMA_WAYLAND_DISPLAY").unwrap_or_default();
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let terminal_env = std::env::var("TERMINAL").ok();
        for candidate in terminal_candidates(home.as_deref(), terminal_env.as_deref()) {
            if let Some(program) = resolve_terminal_program(&candidate) {
                info!(path = %program.display(), "spawning terminal");
                spawn(&shell_quote(&program.display().to_string()), &socket);
                return;
            }
        }
        warn!("no terminal found; Alt+Return / Super+Return / Super+T ignored");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(label: &str) -> PathBuf {
        let directory =
            std::env::temp_dir().join(format!("delima-resolve-{}-{label}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).expect("scratch directory");
        directory
    }

    /// A helper that was built next to the compositor must be found even when
    /// the process runs from another directory and `PATH` has a decoy: that is
    /// exactly the `target/release/delima-compositor` launch from `~`.
    #[test]
    fn a_sibling_binary_wins_over_path_and_cwd() {
        let release = scratch("release");
        let decoy = scratch("path");
        let sibling = release.join("delima-shell");
        std::fs::write(&sibling, b"#!/bin/sh\n").expect("fake helper");
        // The decoy has the same name but must never be chosen.
        std::fs::write(decoy.join("delima-shell"), b"#!/bin/sh\n").expect("decoy");

        let exe = release.join("delima-compositor");
        let path = std::env::join_paths([decoy.as_os_str()]).expect("path list");
        assert_eq!(
            resolve_program_with(Some(exe.as_path()), "delima-shell", Some(path.as_os_str())),
            Some(sibling),
            "the sibling of current_exe() is the first candidate"
        );

        let _ = std::fs::remove_dir_all(&release);
        let _ = std::fs::remove_dir_all(&decoy);
    }

    #[test]
    fn path_is_the_second_candidate_and_a_directory_is_not_a_binary() {
        let dir = scratch("path-only");
        let program = dir.join("delima-terminal");
        // A directory with the right name is not executable.
        std::fs::create_dir(dir.join("not-a-binary")).expect("decoy directory");
        std::fs::write(&program, b"#!/bin/sh\n").expect("fake helper");
        let path = std::env::join_paths([dir.as_os_str()]).expect("path list");

        assert_eq!(
            resolve_program_with(None, "delima-terminal", Some(path.as_os_str())),
            Some(program)
        );
        assert_eq!(
            resolve_program_with(None, "not-a-binary", Some(path.as_os_str())),
            None,
            "a directory is never a program"
        );
        assert_eq!(
            resolve_program_with(
                None,
                "definitely-not-a-delima-helper-xyz",
                Some(path.as_os_str())
            ),
            None
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Modern Mesa loads one unified `libgallium-*.so` and a shared
    /// `libdril_dri.so`; per-driver objects never appear in `/proc/self/maps`.
    /// None of that may be read as software rendering.
    #[test]
    fn helper_launchers_record_the_program_they_would_run() {
        take_test_launches();
        spawn_files();
        spawn_settings();
        assert_eq!(
            take_test_launches(),
            vec!["delima-files", "delima-settings"]
        );

        spawn_terminal();
        assert_eq!(take_test_launches(), vec!["terminal"]);

        // An arbitrary helper resolves through the same path; the recorded
        // name is what matters even when no build of it exists here.
        let _ = spawn_program("delima-terminal");
        assert_eq!(take_test_launches(), vec!["delima-terminal"]);
    }

    #[test]
    fn unified_gallium_is_not_software() {
        let maps = "\
7f00-7f01 r-xp 00000000 08:01 1234 /usr/lib/libgallium-26.3.2-arch3.1.so
7f01-7f02 r-xp 00000000 08:01 1235 /usr/lib/libdril_dri.so
7f02-7f03 r-xp 00000000 08:01 1236 /usr/lib/libEGL_mesa.so.0
7f03-7f04 r-xp 00000000 08:01 1237 /usr/lib/libvulkan.so.1
";
        assert_eq!(maps_software_reason(maps), None);
        let env = SoftwareEnv {
            gallium_driver: Some("radeonsi".to_owned()),
            ..SoftwareEnv::default()
        };
        assert_eq!(env.reason(), None);
    }

    #[test]
    fn software_markers_and_env_overrides_are_detected() {
        assert_eq!(
            maps_software_reason("... /usr/lib/dri/swrast_dri.so"),
            Some("swrast")
        );
        assert_eq!(
            maps_software_reason("... /usr/lib/dri/llvmpipe_dri.so"),
            Some("llvmpipe")
        );
        assert_eq!(
            maps_software_reason("... /usr/lib/libgallium.so ... softpipe"),
            Some("softpipe")
        );

        let forced = SoftwareEnv {
            libgl_always_software: true,
            ..SoftwareEnv::default()
        };
        assert_eq!(forced.reason(), Some("LIBGL_ALWAYS_SOFTWARE"));
        let gallium = SoftwareEnv {
            gallium_driver: Some("LLVMPIPE".to_owned()),
            ..SoftwareEnv::default()
        };
        assert_eq!(gallium.reason(), Some("GALLIUM_DRIVER"));
        let opt_out = SoftwareEnv {
            disable_dmabuf: true,
            ..SoftwareEnv::default()
        };
        assert_eq!(opt_out.reason(), Some("DELIMA_DISABLE_DMABUF"));
    }

    #[test]
    fn activation_environment_propagates_desktop_identity_to_portal_helpers() {
        let defaults = activation_environment_variables_with("wayland-7", Some(12), &|_| None);
        assert!(defaults.contains(&("WAYLAND_DISPLAY", "wayland-7".to_owned())));
        assert!(defaults.contains(&("DELIMA_COMPOSITOR", "1".to_owned())));
        assert!(defaults.contains(&("DISPLAY", ":12".to_owned())));
        assert!(defaults.contains(&("XDG_CURRENT_DESKTOP", "delima".to_owned())));
        assert!(defaults.contains(&("XDG_SESSION_DESKTOP", "delima".to_owned())));
        assert!(defaults.contains(&("XDG_SESSION_TYPE", "wayland".to_owned())));

        let explicit = activation_environment_variables_with("wayland-9", None, &|key| {
            Some(match key {
                "XDG_CURRENT_DESKTOP" => "delima:GNOME",
                "XDG_SESSION_DESKTOP" => "custom",
                "XDG_SESSION_TYPE" => "wayland",
                _ => "",
            }
            .to_owned())
        });
        assert!(explicit.contains(&("XDG_CURRENT_DESKTOP", "delima:GNOME".to_owned())));
        assert!(explicit.contains(&("XDG_SESSION_DESKTOP", "custom".to_owned())));
        assert!(explicit.contains(&("XDG_SESSION_TYPE", "wayland".to_owned())));
        assert!(!explicit.iter().any(|(key, _)| *key == "DISPLAY"));
    }

    #[test]
    fn polkit_agent_process_detection_handles_truncated_comm_and_supervisor_cmdlines() {
        assert!(process_looks_like_polkit_agent("delima-polkit-a", b""));
        assert!(process_looks_like_polkit_agent(
            "",
            b"/usr/bin/delima-polkit-agent\0--supervised-quit-file\0"
        ));
        assert!(process_looks_like_polkit_agent(
            "sh",
            b"/bin/sh\0-c\0script\0delima-polkit-agent-supervisor\0"
        ));
        assert!(!process_looks_like_polkit_agent(
            "",
            b"/usr/lib/polkit-gnome/polkit-gnome-authentication-agent-1\0"
        ));
        assert!(!process_looks_like_polkit_agent(
            "delima-compositor",
            b"/usr/bin/delima-compositor\0--with-shell\0"
        ));
        assert!(!process_looks_like_polkit_agent(
            "sh",
            b"/bin/sh\0-c\0echo delima-polkit-agent\0"
        ));
    }

    #[test]
    fn x11_display_propagates_to_child_environments() {
        let vars = child_env_vars("wayland-7", Some(12));
        assert!(vars.contains(&("WAYLAND_DISPLAY", "wayland-7".to_owned())));
        assert!(vars.contains(&("DISPLAY", ":12".to_owned())));
        assert!(vars.contains(&("DELIMA_COMPOSITOR", "1".to_owned())));

        let without_x11 = child_env_vars("wayland-7", None);
        assert!(!without_x11.iter().any(|(key, _)| *key == "DISPLAY"));

        set_x11_display(Some(9));
        assert_eq!(x11_display(), Some(9));
        set_x11_display(None);
        assert_eq!(x11_display(), None);
    }

    #[test]
    fn default_apps_terminal_is_parsed() {
        let conf = "# apps\nbrowser=firefox\n terminal = \"foot.desktop\" \n";
        assert_eq!(
            parse_default_apps_terminal(conf).as_deref(),
            Some("foot.desktop")
        );
        assert_eq!(parse_default_apps_terminal("terminal=\nbrowser=x"), None);
        assert_eq!(parse_default_apps_terminal("#terminal=kitty"), None);
    }

    #[test]
    fn xdg_terminals_list_skips_comments() {
        let list = "# prefs\n\nkitty.desktop\n  foot.desktop  \n";
        assert_eq!(
            parse_xdg_terminals_list(list),
            vec!["kitty.desktop", "foot.desktop"]
        );
    }

    #[test]
    fn desktop_exec_drops_arguments_and_field_codes() {
        let entry = "[Desktop Action x]\nExec=wrong\n[Desktop Entry]\nName=T\nExec=kitty --single-instance %U\n";
        assert_eq!(desktop_exec_program(entry).as_deref(), Some("kitty"));
        assert_eq!(desktop_exec_program("[Desktop Entry]\nExec=%U"), None);
    }

    #[test]
    fn unsafe_terminal_names_are_rejected() {
        let dirs: Vec<PathBuf> = Vec::new();
        assert_eq!(
            terminal_program_name("foot", &dirs).as_deref(),
            Some("foot")
        );
        assert_eq!(terminal_program_name("foo; rm -rf ~", &dirs), None);
        assert_eq!(terminal_program_name("../evil.desktop", &dirs), None);
        assert_eq!(terminal_program_name("rel/path", &dirs), None);
        assert_eq!(
            terminal_program_name("/usr/bin/foot", &dirs).as_deref(),
            Some("/usr/bin/foot")
        );
    }

    #[test]
    fn configured_terminals_precede_the_delima_fallback() {
        let home = scratch("terminals-home");
        let apps = home.join(".local/share/applications");
        std::fs::create_dir_all(&apps).expect("apps dir");
        std::fs::create_dir_all(home.join(".config/delima")).expect("config dir");
        std::fs::write(
            apps.join("wez.desktop"),
            "[Desktop Entry]\nExec=wezterm start\n",
        )
        .expect("desktop");
        std::fs::write(
            home.join(".config/delima/default-apps.conf"),
            "terminal=wez.desktop\n",
        )
        .expect("conf");
        std::fs::write(home.join(".config/xdg-terminals.list"), "# x\nkitty\n").expect("list");

        let candidates = terminal_candidates(Some(&home), Some("st"));
        assert_eq!(&candidates[..3], ["wezterm", "kitty", "st"]);
        assert_eq!(candidates[3], "delima-terminal");
        assert_eq!(candidates.iter().filter(|c| *c == "kitty").count(), 1);

        let none = terminal_candidates(Some(&scratch("terminals-empty")), None);
        assert_eq!(none[0], "delima-terminal");
        let _ = std::fs::remove_dir_all(&home);
    }
}
