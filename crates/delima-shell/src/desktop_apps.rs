//! `.desktop` entry discovery and parsing.
//!
//! The parser is deliberately small: it handles the keys the launcher needs
//! and the visibility rules that matter (`NoDisplay`, `Hidden`, `OnlyShowIn`,
//! `NotShowIn`, `TryExec`), and it is unit-tested against fixture text rather
//! than the host's application directory.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use delima_ipc::launch::{self, ClientEnvironment};

/// One launchable application.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DesktopApp {
    pub name: String,
    pub icon: String,
    pub exec: String,
    /// Stable identity used for deduplication: the desktop ID (file stem).
    pub id: String,
    /// Optional `StartupWMClass`/`WMClass` hint from the `.desktop` entry.
    pub wm_class: Option<String>,
}

/// A parsed `[Desktop Entry]` group.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DesktopEntry {
    pub name: Option<String>,
    pub generic_name: Option<String>,
    pub icon: Option<String>,
    pub exec: Option<String>,
    pub categories: Option<String>,
    pub wm_class: Option<String>,
    pub only_show_in: Option<String>,
    pub not_show_in: Option<String>,
    pub try_exec: Option<String>,
    pub no_display: bool,
    pub hidden: bool,
    pub terminal: bool,
}

impl DesktopEntry {
    /// Parses one `.desktop` file body.
    pub fn parse(text: &str) -> Option<Self> {
        let mut entry = DesktopEntry::default();
        let mut in_main_group = false;

        for raw in text.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if line.starts_with('[') {
                in_main_group = line == "[Desktop Entry]";
                continue;
            }
            if !in_main_group {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let value = value.trim();
            match key.trim() {
                "Name" => entry.name = Some(value.to_string()),
                "GenericName" => entry.generic_name = Some(value.to_string()),
                "Icon" => entry.icon = Some(value.to_string()),
                "Exec" => entry.exec = Some(value.to_string()),
                "Categories" => entry.categories = Some(value.to_string()),
                "StartupWMClass" | "WMClass" => entry.wm_class = Some(value.to_string()),
                "OnlyShowIn" => entry.only_show_in = Some(value.to_string()),
                "NotShowIn" => entry.not_show_in = Some(value.to_string()),
                "TryExec" => entry.try_exec = Some(value.to_string()),
                "NoDisplay" => entry.no_display = parse_bool(value),
                "Hidden" => entry.hidden = parse_bool(value),
                "Terminal" => entry.terminal = parse_bool(value),
                _ => {}
            }
        }

        if entry.name.is_some() && entry.exec.is_some() {
            Some(entry)
        } else {
            None
        }
    }

    /// Whether the entry should appear in a general-purpose launcher.
    ///
    /// `desktop` uses the `XDG_CURRENT_DESKTOP` format: a colon-separated
    /// token list such as `delima:GNOME`. `OnlyShowIn`/`NotShowIn` list names
    /// with semicolons, and the entry matches when any token is listed.
    pub fn is_launchable(&self, desktop: Option<&str>) -> bool {
        if self.no_display || self.hidden {
            return false;
        }
        if self
            .try_exec
            .as_deref()
            .is_some_and(|program| !executable_exists(program))
        {
            return false;
        }
        if let Some(desktop) = desktop {
            let desktops: Vec<&str> = desktop
                .split(':')
                .map(str::trim)
                .filter(|token| !token.is_empty())
                .collect();
            if let Some(only) = &self.only_show_in
                && !only
                    .split(';')
                    .filter(|item| !item.is_empty())
                    .any(|item| desktops.contains(&item))
            {
                return false;
            }
            if let Some(not) = &self.not_show_in
                && not
                    .split(';')
                    .filter(|item| !item.is_empty())
                    .any(|item| desktops.contains(&item))
            {
                return false;
            }
        }
        true
    }

    fn into_app(self, id: String) -> DesktopApp {
        DesktopApp {
            name: self.name.unwrap_or_default(),
            icon: self
                .icon
                .unwrap_or_else(|| "application-x-executable-symbolic".into()),
            exec: self.exec.unwrap_or_default(),
            id,
            wm_class: self.wm_class,
        }
    }
}

/// Neutral icon for a running window with no resolvable desktop entry.
///
/// Never use `application-x-executable-symbolic`: its Tupaicons glyph is a
/// `[ >_ ]` terminal box, so unknown GUI windows would look like terminals.
pub(crate) const FALLBACK_WINDOW_ICON: &str = "focus-windows-symbolic";

/// Lowercased ASCII alphanumerics used by the name/wm_class fallbacks.
fn normalized_identity(value: &str) -> String {
    value
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .map(|ch| ch.to_ascii_lowercase())
        .collect()
}

/// Normalized final dotted segment of an id, or the whole id when undotted.
fn normalized_segment(value: &str) -> String {
    normalized_identity(value.rsplit('.').next().unwrap_or(value))
}

/// Shared id equality with a guard against empty or single-character segments.
///
/// `delima_ipc::app_ids_match` intentionally treats punctuation/case as
/// equivalent for compositor launch-or-focus. Matching desktop entries needs
/// the same rule, but a one-character tail must never identify an app.
fn ids_match_nontrivial(left: &str, right: &str) -> bool {
    let left = left.trim();
    let right = right.trim();
    if left.is_empty() || right.is_empty() || !delima_ipc::app_ids_match(left, right) {
        return false;
    }
    let left_norm = normalized_identity(left);
    let right_norm = normalized_identity(right);
    if left_norm == right_norm {
        return right_norm.chars().count() >= 2;
    }
    let left_segment = normalized_segment(left);
    let right_segment = normalized_segment(right);
    left_segment == right_segment && right_segment.chars().count() >= 2
}

/// Priority of a desktop entry for a window app id; higher wins.
///
/// `Some(5)` exact id, `Some(4)` exact wm_class, `Some(3)` id through the
/// shared punctuation rule, `Some(2)` wm_class through it, `Some(1)` full
/// normalized app-name match.
fn match_rank(app: &DesktopApp, app_id: &str) -> Option<u8> {
    let app_id = app_id.trim();
    if app_id.is_empty() {
        return None;
    }
    if app.id.trim().eq_ignore_ascii_case(app_id) {
        return Some(5);
    }
    let wm_class = app
        .wm_class
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    if wm_class.is_some_and(|wm_class| wm_class.eq_ignore_ascii_case(app_id)) {
        return Some(4);
    }
    if ids_match_nontrivial(&app.id, app_id) {
        return Some(3);
    }
    if wm_class.is_some_and(|wm_class| ids_match_nontrivial(wm_class, app_id)) {
        return Some(2);
    }
    if normalized_name_matches(app, app_id) {
        return Some(1);
    }
    None
}

/// Full normalized app-name equality only; never a suffix wildcard.
///
/// Reverse-DNS app ids routinely carry the human app name in their final
/// dotted segment (`dev.delima.Terminal` with `Name=Terminal`), and desktop
/// names may spell out the internal `Delima` namespace. Comparing that whole
/// name keeps generic tails such as `launcher` from matching unrelated entries
/// like `An Anime Game Launcher`.
fn normalized_name_matches(app: &DesktopApp, app_id: &str) -> bool {
    let name = normalized_identity(&app.name);
    if name.is_empty() {
        return false;
    }
    if name == normalized_identity(app_id) {
        return true;
    }
    let tail = normalized_segment(app_id);
    if tail.is_empty() {
        return false;
    }
    if name == tail {
        return true;
    }
    // `Name=Delima Terminal` against `dev.delima.Terminal`: compare the name
    // with the internal namespace stripped, still as a whole token.
    name.strip_prefix("delima")
        .is_some_and(|rest| !rest.is_empty() && rest == tail)
}

/// Whether a desktop entry names the application behind a window app id.
#[must_use]
pub(crate) fn app_matches(app: &DesktopApp, app_id: &str) -> bool {
    match_rank(app, app_id).is_some()
}

/// Best installed desktop entry for a window's app id.
///
/// Exact ids win over exact wm_class, then punctuation/case-equivalent ids,
/// then wm_class equivalents, then exact normalized names. Ties keep the
/// earlier entry in the list so the result is deterministic.
#[must_use]
pub(crate) fn find_app<'a>(apps: &'a [DesktopApp], app_id: &str) -> Option<&'a DesktopApp> {
    let app_id = app_id.trim();
    if app_id.is_empty() {
        return None;
    }
    let mut best: Option<(u8, &'a DesktopApp)> = None;
    for app in apps {
        if let Some(rank) = match_rank(app, app_id)
            && best.is_none_or(|(best_rank, _)| rank > best_rank)
        {
            best = Some((rank, app));
        }
    }
    best.map(|(_, app)| app)
}

/// Resolved desktop identity for one running window.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct WindowApp {
    /// Desktop id when an entry matched, else the trimmed window app id.
    pub app_id: String,
    /// Human-readable display name.
    pub name: String,
    /// Icon name or absolute path, never the terminal-like fallback.
    pub icon: String,
    /// Whether an installed desktop entry matched.
    pub matched: bool,
}

/// Builds a window identity from an already-resolved entry or a neutral fallback.
#[must_use]
pub(crate) fn window_app_identity(app: Option<&DesktopApp>, app_id: &str) -> WindowApp {
    if let Some(app) = app {
        return WindowApp {
            app_id: app.id.clone(),
            name: app.name.clone(),
            icon: app.icon.clone(),
            matched: true,
        };
    }
    let app_id = app_id.trim();
    WindowApp {
        app_id: app_id.to_string(),
        name: display_name(app_id),
        icon: FALLBACK_WINDOW_ICON.to_string(),
        matched: false,
    }
}

/// Resolves one window's icon and display name against the installed apps.
///
/// Shared by the panel taskbar, Alt+Tab switcher, and Workspace Overview so
/// all three surfaces resolve the same entry and neutral fallback.
#[must_use]
pub(crate) fn resolve_window_app(apps: &[DesktopApp], app_id: &str) -> WindowApp {
    let app_id = app_id.trim();
    window_app_identity(find_app(apps, app_id), app_id)
}

/// Human-readable fallback for an app id with no desktop entry.
pub(crate) fn display_name(app_id: &str) -> String {
    let app_id = app_id.trim();
    // Split on every id separator, not just the dotted one: a binary-style id
    // (`delima-settings`) would otherwise surface as "Delima-settings".
    let tail = app_id
        .rsplit(['.', '-', '_'])
        .next()
        .filter(|tail| !tail.is_empty())
        .unwrap_or(app_id);
    // The desktop prefix is an internal namespace, not part of the app's name.
    // It appears lowercased in binary ids and CamelCase in reverse-DNS ones.
    let tail = tail
        .strip_prefix("delima")
        .or_else(|| tail.strip_prefix("Delima"))
        .filter(|rest| !rest.is_empty())
        .unwrap_or(tail);
    let mut chars = tail.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => "Application".to_string(),
    }
}

fn parse_bool(value: &str) -> bool {
    value.eq_ignore_ascii_case("true")
}

/// Expands `$PATH` lookup for `TryExec`.
fn executable_exists(program: &str) -> bool {
    if program.contains('/') {
        return Path::new(program).is_file();
    }
    std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).any(|dir| dir.join(program).is_file()))
        .unwrap_or(false)
}

/// Splits a desktop entry `Exec` into argv, dropping field codes.
///
/// The rule lives in [`delima_ipc::launch`] because the compositor's verify
/// harness steers clients with the same contract.
#[must_use]
pub fn exec_argv(exec: &str) -> Vec<String> {
    launch::exec_argv(exec)
}

/// Resolves the program `exec` names through `PATH` or as an absolute path.
#[must_use]
pub fn resolve_program(exec: &str) -> Option<PathBuf> {
    launch::resolve_program(exec)
}

/// Application directories, user first.
pub fn application_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(data_home) = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share")))
    {
        dirs.push(data_home.join("applications"));
    }
    if let Some(data_dirs) = std::env::var_os("XDG_DATA_DIRS") {
        for dir in std::env::split_paths(&data_dirs) {
            dirs.push(dir.join("applications"));
        }
    } else {
        dirs.push(PathBuf::from("/usr/local/share/applications"));
        dirs.push(PathBuf::from("/usr/share/applications"));
    }
    dirs
}

/// Loads launchable applications from the standard directories.
///
/// Deduplicates by desktop ID, preferring the user's copy, then sorts by name.
pub fn load_apps() -> Vec<DesktopApp> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut apps = Vec::new();
    // DELIMA's own identity is `delima`; the environment only adds tokens
    // (for example `delima:GNOME` in a nested session) and must never make
    // launcher contents depend on the host desktop when it is unset.
    let desktop = std::env::var("XDG_CURRENT_DESKTOP")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "delima".to_string());

    for dir in application_dirs() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut files: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "desktop"))
            .collect();
        files.sort();

        for path in files {
            let Some(id) = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .map(str::to_string)
            else {
                continue;
            };
            if !seen.insert(id.clone()) {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            let Some(entry) = DesktopEntry::parse(&text) else {
                continue;
            };
            if !entry.is_launchable(Some(&desktop)) {
                continue;
            }
            apps.push(entry.into_app(id));
        }
    }

    apps.sort_by_key(|a| a.name.to_lowercase());
    apps
}

/// Launches an `Exec` line inside the DELIMA session.
///
/// The child must not inherit the host desktop's display: `delima-shell` is
/// started from a terminal on the user's machine, so its own `DISPLAY` names
/// the *host* XWayland. A GTK3, Qt, Electron or SDL2 app that inherits it opens
/// on the host desktop instead of inside `delima-compositor`, which reads as a
/// launcher that does nothing. [`ClientEnvironment`] replaces the display with
/// the compositor's socket and pins each toolkit to Wayland.
///
/// `gio::SubprocessLauncher` is used rather than a shell: the argv is already
/// split, so no quoting layer can misparse an argument, and the launcher
/// exposes the per-variable unset GTK offers (`std::process::Command` cannot
/// remove a variable on edition 2024 without `unsafe`).
///
/// The process is spawned detached and reaped by a child watch, so no zombie is
/// left behind and a failing app cannot wedge the shell.
pub fn launch_exec(exec: &str) -> Result<(), String> {
    let argv = exec_argv(exec);
    let (program, arguments) = argv
        .split_first()
        .ok_or_else(|| "the Exec line names no program".to_string())?;
    let program = resolve_program(program)
        .ok_or_else(|| format!("`{program}` is not on PATH and is not an executable file"))?;

    let environment = ClientEnvironment::from_process();
    let launcher = gtk::gio::SubprocessLauncher::new(
        gtk::gio::SubprocessFlags::STDOUT_SILENCE | gtk::gio::SubprocessFlags::STDERR_SILENCE,
    );
    for variable in environment.variables_to_clear() {
        launcher.unsetenv(variable);
    }
    for (name, value) in environment.variables_to_set() {
        launcher.setenv(name, &value, true);
    }
    crate::layer_preload::sanitize_gio_launcher(&launcher);

    let mut argv: Vec<&std::ffi::OsStr> = Vec::with_capacity(arguments.len() + 1);
    argv.push(program.as_os_str());
    argv.extend(
        arguments
            .iter()
            .map(|arg| std::ffi::OsStr::new(arg.as_str())),
    );
    let process = launcher
        .spawn(&argv)
        .map_err(|error| format!("spawning {}: {error}", program.display()))?;

    // Detached: the shell never waits, but the exit is still reported through
    // the main loop, so a client that dies on startup leaves a clear trace
    // instead of vanishing.
    let name = program.display().to_string();
    process.wait_check_async(gtk::gio::Cancellable::NONE, move |result| {
        if let Err(error) = result {
            eprintln!("delima-shell: {name} exited: {error}");
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIREFOX: &str = "\
[Desktop Entry]
Type=Application
Name=Firefox
GenericName=Web Browser
Exec=firefox %u
Icon=firefox
Categories=Network;WebBrowser;
Terminal=false
";

    #[test]
    fn parses_basic_entry() {
        let entry = DesktopEntry::parse(FIREFOX).expect("parsed");
        assert_eq!(entry.name.as_deref(), Some("Firefox"));
        assert_eq!(entry.generic_name.as_deref(), Some("Web Browser"));
        assert_eq!(entry.exec.as_deref(), Some("firefox %u"));
        assert_eq!(entry.icon.as_deref(), Some("firefox"));
        assert!(entry.is_launchable(Some("delima")));
    }

    #[test]
    fn matches_reverse_dns_app_ids_via_wm_class_and_desktop_name() {
        let terminal = DesktopEntry::parse(
            "[Desktop Entry]\nName=Terminal\nExec=delima-terminal\nIcon=delima-terminal\nStartupWMClass=delima-terminal\n",
        )
        .expect("entry")
        .into_app("delima-terminal".to_string());
        assert_eq!(terminal.wm_class.as_deref(), Some("delima-terminal"));
        assert!(app_matches(&terminal, "dev.delima.Terminal"));

        // The `.desktop` Name fallback still matches when wm_class is absent.
        let by_name = DesktopApp {
            id: "delima-terminal".into(),
            name: "Terminal".into(),
            icon: "delima-terminal".into(),
            exec: "delima-terminal".into(),
            wm_class: None,
        };
        assert!(app_matches(&by_name, "dev.delima.Terminal"));
        assert!(!app_matches(&by_name, "dev.delima.Notes"));

        let full_name = DesktopApp {
            name: "Delima Terminal".into(),
            wm_class: None,
            ..by_name.clone()
        };
        assert!(app_matches(&full_name, "dev.delima.Terminal"));
    }

    #[test]
    fn find_app_ranks_exact_ids_over_loose_earlier_matches() {
        let apps = vec![
            DesktopApp {
                id: "an-anime-game-launcher".into(),
                name: "An Anime Game Launcher".into(),
                icon: "an-anime-game-launcher".into(),
                exec: "anime".into(),
                wm_class: None,
            },
            DesktopApp {
                id: "com.example.AppLauncher".into(),
                name: "App Launcher".into(),
                icon: "com-example-app-launcher".into(),
                exec: "app-launcher".into(),
                wm_class: None,
            },
        ];
        assert_eq!(
            find_app(&apps, "com.example.AppLauncher").map(|app| app.id.as_str()),
            Some("com.example.AppLauncher"),
            "an exact id match must beat an earlier entry"
        );
        assert!(
            !app_matches(&apps[0], "com.example.AppLauncher"),
            "`launcher` substrings must not match An Anime Game Launcher"
        );
        assert!(
            !app_matches(&apps[0], "launcher"),
            "a generic `launcher` app id must not match An Anime Game Launcher"
        );
        assert!(find_app(&apps, "launcher").is_none());
        assert!(find_app(&apps, "   ").is_none());
        assert!(find_app(&apps, "").is_none());
    }

    #[test]
    fn punctuation_matching_rejects_single_character_segments() {
        let short = DesktopApp {
            id: "io.delima.X".into(),
            name: "Ex".into(),
            icon: "x".into(),
            exec: "x".into(),
            wm_class: None,
        };
        assert!(
            !app_matches(&short, "x"),
            "a one-character tail must not identify an app"
        );
    }

    #[test]
    fn skips_hidden_and_nodisplay() {
        let hidden = DesktopEntry::parse("[Desktop Entry]\nName=H\nExec=h\nHidden=true\n").unwrap();
        assert!(!hidden.is_launchable(Some("delima")));

        let no_display =
            DesktopEntry::parse("[Desktop Entry]\nName=N\nExec=n\nNoDisplay=true\n").unwrap();
        assert!(!no_display.is_launchable(Some("delima")));
    }

    #[test]
    fn respects_desktop_filters() {
        let only =
            DesktopEntry::parse("[Desktop Entry]\nName=K\nExec=k\nOnlyShowIn=KDE;\n").unwrap();
        assert!(!only.is_launchable(Some("delima")));
        assert!(only.is_launchable(Some("KDE")));

        let not =
            DesktopEntry::parse("[Desktop Entry]\nName=K\nExec=k\nNotShowIn=delima;\n").unwrap();
        assert!(!not.is_launchable(Some("delima")));
        assert!(!not.is_launchable(Some("delima:GNOME")));
        assert!(not.is_launchable(Some("GNOME")));

        let delima =
            DesktopEntry::parse("[Desktop Entry]\nName=D\nExec=d\nOnlyShowIn=delima;\n").unwrap();
        assert!(delima.is_launchable(Some("delima")));
        assert!(delima.is_launchable(Some("host:delima")));
    }

    #[test]
    fn requires_name_and_exec() {
        assert!(DesktopEntry::parse("[Desktop Entry]\nName=NoExec\n").is_none());
        assert!(DesktopEntry::parse("[Desktop Entry]\nExec=no-name\n").is_none());
        assert!(DesktopEntry::parse("Comment=not a group\n").is_none());
    }

    #[test]
    fn ignores_other_groups() {
        let text = "\
[Desktop Action New]
Name=New Window
Exec=firefox --new-window
[Desktop Entry]
Name=Firefox
Exec=firefox %U
";
        let entry = DesktopEntry::parse(text).unwrap();
        assert_eq!(entry.name.as_deref(), Some("Firefox"));
        assert_eq!(entry.exec.as_deref(), Some("firefox %U"));
    }

    #[test]
    fn strips_field_codes() {
        assert_eq!(exec_argv("firefox %u"), vec!["firefox"]);
        assert_eq!(
            exec_argv("app --file=%f --flag %F"),
            vec!["app", "--file=", "--flag"]
        );
        assert_eq!(
            exec_argv("sh -c \"echo 100%%\""),
            vec!["sh", "-c", "\"echo", "100%\""]
        );
        assert!(exec_argv("%u %U").is_empty());
    }

    #[test]
    fn a_launch_points_the_child_at_the_delima_socket() {
        // The child must not inherit the host desktop's display, so every
        // variable the launcher clears or sets is pinned here.
        let environment = ClientEnvironment::for_socket("wayland-9");
        assert!(
            environment.variables_to_clear().contains(&"DISPLAY"),
            "the host X display must never reach a launched app"
        );
        let set = environment.variables_to_set();
        assert!(
            set.iter()
                .any(|(name, value)| *name == "WAYLAND_DISPLAY" && value == "wayland-9"),
            "the child must be pointed at the DELIMA socket"
        );
        assert!(
            set.iter().any(|(name, _)| *name == "GSK_RENDERER"),
            "GTK4 needs the GL renderer when dmabuf is unavailable"
        );
    }

    #[test]
    fn an_exec_with_only_field_codes_names_no_program() {
        // `launch_exec` must reject it rather than spawning nothing.
        assert!(exec_argv("%u %U").is_empty());
        assert!(launch_exec("%u").is_err());
        assert!(launch_exec("definitely-not-a-real-binary-xyz").is_err());
    }
}

/// Keep the complete desktop inventory available for taskbar identity matching.
pub fn launcher_apps(mut apps: Vec<DesktopApp>) -> Vec<DesktopApp> {
    use delima_system::waydroid::{WaydroidConfig, waydroid_config_path};
    let settings = waydroid_config_path()
        .and_then(|path| WaydroidConfig::load_from_path(&path).ok())
        .unwrap_or_default();
    apps.retain(|app| {
        visible_in_launcher(&app.id, &app.exec, settings.hide_android_apps_in_launcher)
    });
    apps
}

fn visible_in_launcher(id: &str, exec: &str, hide_android: bool) -> bool {
    if !hide_android {
        return true;
    }
    let args = exec_argv(exec);
    let invokes = |command: &str| {
        Path::new(command)
            .file_name()
            .is_some_and(|name| name == "waydroid")
    };
    if args
        .windows(2)
        .any(|w| invokes(&w[0]) && w[1] == "show-full-ui")
    {
        return true;
    }
    !id.to_ascii_lowercase().starts_with("waydroid.")
        && !args
            .windows(3)
            .any(|w| invokes(&w[0]) && w[1] == "app" && w[2] == "launch")
}

#[test]
fn waydroid_launcher_visibility() {
    let hide = delima_system::waydroid::WaydroidConfig::default().hide_android_apps_in_launcher;
    assert!(visible_in_launcher(
        "Waydroid",
        "waydroid show-full-ui",
        hide
    ));
    assert!(visible_in_launcher(
        "waydroid.main",
        "/usr/bin/waydroid show-full-ui",
        hide
    ));
    assert!(!visible_in_launcher("waydroid.com.game", "wrapper", hide));
    assert!(!visible_in_launcher(
        "game",
        "env X=1 /usr/bin/waydroid app launch com.game",
        hide
    ));
    assert!(visible_in_launcher(
        "waydroid.com.game",
        "waydroid app launch com.game",
        false
    ));
}
