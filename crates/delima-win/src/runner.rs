//! Runner detection, prefix/profile persistence, launch command building and
//! desktop launcher shortcut generation for `delima-win`.
//!
//! All command construction and persistence helpers are pure: they take
//! explicit paths and flags so tests never touch the host's real prefixes,
//! configuration or Wine installation. Live process spawning is gated behind
//! [`delima_system::mock`].

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use delima_system::win::{self, ProtonBuild, WinPaths, WinProbe};
use delima_system::{Command, mock};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Runner id for the `wine` launcher.
pub const RUNNER_WINE: &str = "wine";
/// Runner id for the `wine64` launcher.
pub const RUNNER_WINE64: &str = "wine64";
/// Prefix for Proton build runner ids (`proton:<build>`).
pub const RUNNER_PROTON_PREFIX: &str = "proton:";

/// The kind of runner selected for an application.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunnerKind {
    /// 32/64-bit `wine` launcher.
    Wine,
    /// 64-bit `wine64` launcher.
    Wine64,
    /// A Proton build discovered in `compatibilitytools.d`.
    Proton {
        /// Build directory.
        path: PathBuf,
        /// Launcher script inside the build directory.
        launcher: PathBuf,
    },
}

/// One detected runner exposed to the UI and persisted profiles.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunnerOption {
    /// Stable id stored in profiles (`wine`, `wine64`, `proton:<name>`).
    pub id: String,
    /// Human-readable label shown in the runner picker.
    pub label: String,
    /// Resolved runner details.
    pub kind: RunnerKind,
}

/// Detects every available runner from `probe`, in preference order.
///
/// `wine` comes first, then `wine64`, then Proton builds in name order.
#[must_use]
pub fn detected_runners(probe: &WinProbe) -> Vec<RunnerOption> {
    let mut runners = Vec::new();
    if probe.wine.is_some() {
        runners.push(RunnerOption {
            id: RUNNER_WINE.to_string(),
            label: "Wine".to_string(),
            kind: RunnerKind::Wine,
        });
    }
    if probe.wine64.is_some() {
        runners.push(RunnerOption {
            id: RUNNER_WINE64.to_string(),
            label: "Wine64".to_string(),
            kind: RunnerKind::Wine64,
        });
    }
    for build in &probe.proton_builds {
        runners.push(RunnerOption {
            id: format!("{RUNNER_PROTON_PREFIX}{}", build.name),
            label: format!("Proton: {}", build.name),
            kind: RunnerKind::Proton {
                path: build.path.clone(),
                launcher: build.launcher(),
            },
        });
    }
    runners
}

/// Resolves one runner id against the current probe.
#[must_use]
pub fn resolve_runner(probe: &WinProbe, id: &str) -> Option<RunnerOption> {
    if id == RUNNER_WINE {
        return probe.wine.as_ref().map(|_| RunnerOption {
            id: RUNNER_WINE.to_string(),
            label: "Wine".to_string(),
            kind: RunnerKind::Wine,
        });
    }
    if id == RUNNER_WINE64 {
        return probe.wine64.as_ref().map(|_| RunnerOption {
            id: RUNNER_WINE64.to_string(),
            label: "Wine64".to_string(),
            kind: RunnerKind::Wine64,
        });
    }
    let name = id.strip_prefix(RUNNER_PROTON_PREFIX)?;
    let build: &ProtonBuild = probe
        .proton_builds
        .iter()
        .find(|build| build.name == name)?;
    Some(RunnerOption {
        id: format!("{RUNNER_PROTON_PREFIX}{}", build.name),
        label: format!("Proton: {}", build.name),
        kind: RunnerKind::Proton {
            path: build.path.clone(),
            launcher: build.launcher(),
        },
    })
}

/// First detected runner id, or `None` when neither Wine nor Proton is installed.
#[must_use]
pub fn default_runner_id(probe: &WinProbe) -> Option<String> {
    detected_runners(probe).into_iter().next().map(|runner| runner.id)
}

/// Preferred global default runner from `config` when installed, otherwise
/// falls back to [`default_runner_id`].
#[must_use]
pub fn default_runner_id_for(probe: &WinProbe, config: &WinConfig) -> Option<String> {
    if let Some(saved) = config.default_runner.as_deref()
        && resolve_runner(probe, saved).is_some()
    {
        return Some(saved.to_string());
    }
    default_runner_id(probe)
}

/// Validates a named prefix using the same rules as
/// [`delima_system::win::prefix_dir`].
#[must_use]
pub fn valid_prefix_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains('\0')
        && !name.contains('\n')
        && !name.contains('\r')
}

/// Turns a name or path into a lowercase filename-safe slug.
#[must_use]
pub fn slugify(value: &str) -> String {
    let mut slug = String::new();
    let mut pending_dash = false;
    for ch in value.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            pending_dash = false;
        } else if !slug.is_empty() && !pending_dash {
            slug.push('-');
            pending_dash = true;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    if slug.len() > 48 {
        slug.truncate(48);
        while slug.ends_with('-') {
            slug.pop();
        }
    }
    if slug.is_empty() {
        "app".to_string()
    } else {
        slug
    }
}

/// Clients whose direct launch has been verified with Proton and umu.
pub fn known_game_name(path: &Path) -> Option<&'static str> {
    let exe = path.file_name()?;
    if exe.eq_ignore_ascii_case("GenshinImpact.exe") {
        Some("Genshin Impact")
    } else if exe.eq_ignore_ascii_case("SilverPalaceClient.exe") {
        Some("Silver Palace")
    } else {
        None
    }
}

/// Prefer a configured Proton build, then DWProton for verified clients.
/// Ordinary apps and existing profiles keep their own runner choices.
pub fn suggested_runner(path: &Path, probe: &WinProbe, config: &WinConfig) -> Option<String> {
    let default = default_runner_id_for(probe, config);
    if known_game_name(path).is_none()
        || default
            .as_deref()
            .is_some_and(|id| id.starts_with(RUNNER_PROTON_PREFIX))
    {
        return default;
    }
    probe
        .proton_builds
        .iter()
        .find(|build| build.name.starts_with("dwproton-"))
        .or_else(|| probe.proton_builds.first())
        .map(|build| format!("{RUNNER_PROTON_PREFIX}{}", build.name))
        .or(default)
}

/// Per-user handoff executable installed by the external shim project.
pub fn silver_palace_shim(paths: &WinPaths) -> PathBuf {
    paths.root.join("shims/silver-palace/sp-handoff.exe")
}

/// Reject missing or unsupported targets before saving or spawning.
pub fn validate_target(path: &Path) -> Result<(), String> {
    if !is_supported_windows_app(path) || !path.is_file() {
        return Err(format!(
            "Choose an existing .exe or .msi file. Check the drive and path: {}",
            path.display()
        ));
    }
    Ok(())
}

/// Suggested default prefix name for an application path.
#[must_use]
pub fn suggested_prefix(path: &Path) -> String {
    let stem = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("app");
    let slug = slugify(stem);
    if valid_prefix_name(&slug) {
        slug
    } else {
        "app".to_string()
    }
}

/// Human-readable application name derived from a path.
#[must_use]
pub fn app_name(path: &Path) -> String {
    if let Some(name) = known_game_name(path) {
        return name.to_string();
    }
    let name = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .or_else(|| path.file_name().and_then(|name| name.to_str()))
        .unwrap_or("Windows App")
        .trim();
    if name.is_empty() {
        "Windows App".to_string()
    } else {
        name.to_string()
    }
}

/// Lowercase extension of `path`, when present.
#[must_use]
pub fn extension_of(path: &Path) -> Option<String> {
    path.extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase)
        .filter(|extension| !extension.is_empty())
}

/// Whether `path` ends in `.exe` (case-insensitive).
#[must_use]
pub fn is_exe_path(path: &Path) -> bool {
    extension_of(path).as_deref() == Some("exe")
}

/// Whether `path` ends in `.msi` (case-insensitive).
#[must_use]
pub fn is_msi_path(path: &Path) -> bool {
    extension_of(path).as_deref() == Some("msi")
}

/// Whether `path` is a supported Windows application (`exe` or `msi`).
#[must_use]
pub fn is_supported_windows_app(path: &Path) -> bool {
    is_exe_path(path) || is_msi_path(path)
}

/// Makes a path absolute and resolves symlinks when the file exists.
#[must_use]
pub fn normalize_app_path(path: &Path) -> PathBuf {
    if let Ok(canonical) = fs::canonicalize(path) {
        return canonical;
    }
    if path.is_absolute() {
        return path.to_path_buf();
    }
    std::env::current_dir()
        .map(|cwd| cwd.join(path))
        .unwrap_or_else(|_| path.to_path_buf())
}

/// Optional environment toggles stored in a launch profile.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LaunchToggles {
    /// `WINEESYNC=1`.
    pub wineesync: bool,
    /// `WINEFSYNC=1`.
    pub winefsync: bool,
    /// `PROTON_USE_WINED3D=1`.
    pub proton_use_wined3d: bool,
    /// `PROTON_ENABLE_NVAPI=1`.
    pub proton_enable_nvapi: bool,
    /// `PROTON_USE_WOW64=1`.
    pub proton_use_wow64: bool,
}

/// One toggle's persisted key, environment variable and UI label.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ToggleSpec {
    /// Profile/config key.
    pub key: &'static str,
    /// Environment variable emitted with value `1`.
    pub env: &'static str,
    /// Human-readable checkbox label.
    pub label: &'static str,
}

/// All supported toggle specs in UI order.
pub const TOGGLE_SPECS: [ToggleSpec; 5] = [
    ToggleSpec {
        key: "wineesync",
        env: "WINEESYNC",
        label: "WINEESYNC (esync)",
    },
    ToggleSpec {
        key: "winefsync",
        env: "WINEFSYNC",
        label: "WINEFSYNC (fsync)",
    },
    ToggleSpec {
        key: "proton_use_wined3d",
        env: "PROTON_USE_WINED3D",
        label: "PROTON_USE_WINED3D",
    },
    ToggleSpec {
        key: "proton_enable_nvapi",
        env: "PROTON_ENABLE_NVAPI",
        label: "PROTON_ENABLE_NVAPI",
    },
    ToggleSpec {
        key: "proton_use_wow64",
        env: "PROTON_USE_WOW64",
        label: "PROTON_USE_WOW64",
    },
];

impl LaunchToggles {
    /// Toggle keys in display order.
    pub const KEYS: [&'static str; 5] = [
        "wineesync",
        "winefsync",
        "proton_use_wined3d",
        "proton_enable_nvapi",
        "proton_use_wow64",
    ];

    /// Whether `key` is enabled; unknown keys return `false`.
    #[must_use]
    pub fn get(&self, key: &str) -> bool {
        match key {
            "wineesync" => self.wineesync,
            "winefsync" => self.winefsync,
            "proton_use_wined3d" => self.proton_use_wined3d,
            "proton_enable_nvapi" => self.proton_enable_nvapi,
            "proton_use_wow64" => self.proton_use_wow64,
            _ => false,
        }
    }

    /// Enables or disables `key`; unknown keys are ignored.
    pub fn set(&mut self, key: &str, enabled: bool) {
        match key {
            "wineesync" => self.wineesync = enabled,
            "winefsync" => self.winefsync = enabled,
            "proton_use_wined3d" => self.proton_use_wined3d = enabled,
            "proton_enable_nvapi" => self.proton_enable_nvapi = enabled,
            "proton_use_wow64" => self.proton_use_wow64 = enabled,
            _ => {}
        }
    }

    /// Enabled toggle keys in display order.
    #[must_use]
    pub fn enabled_keys(&self) -> Vec<&'static str> {
        Self::KEYS
            .into_iter()
            .filter(|key| self.get(key))
            .collect()
    }

    /// Comma-separated list of enabled keys, for persistence.
    #[must_use]
    pub fn flags(&self) -> String {
        self.enabled_keys().join(",")
    }

    /// Parses the persisted comma-separated flag list.
    #[must_use]
    pub fn parse_flags(flags: &str) -> Self {
        let mut toggles = Self::default();
        for token in flags.split([',', ' ']).map(str::trim).filter(|token| !token.is_empty()) {
            let (key, enabled) = match token.split_once('=') {
                Some((key, value)) => (
                    key.trim(),
                    !matches!(
                        value.trim().to_ascii_lowercase().as_str(),
                        "0" | "false" | "off" | "no"
                    ),
                ),
                None => (token, true),
            };
            toggles.set(key, enabled);
        }
        toggles
    }

    /// Environment assignments emitted for enabled toggles.
    #[must_use]
    pub fn env_vars(&self) -> Vec<(&'static str, &'static str)> {
        TOGGLE_SPECS
            .iter()
            .filter(|spec| self.get(spec.key))
            .map(|spec| (spec.env, "1"))
            .collect()
    }
}

/// Per-application launch profile persisted in `config.conf`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LaunchProfile {
    /// Absolute path to the `.exe` or `.msi` application.
    pub app_path: PathBuf,
    /// Display name used in the UI and `.desktop` shortcut.
    pub name: String,
    /// Runner id (`wine`, `wine64`, `proton:<build>`).
    pub runner: String,
    /// Named isolated prefix.
    pub prefix: String,
    /// Optional WINEESYNC/PROTON_* toggles.
    pub toggles: LaunchToggles,
    /// Extra arguments passed to the application.
    pub args: Vec<String>,
    /// Custom `KEY=VALUE` environment overrides (e.g. `WINEDLLOVERRIDES`).
    pub custom_env: Vec<(String, String)>,
    /// Optional extracted or user-chosen icon path (`.png`, `.ico`, `.svg`).
    pub icon_path: Option<PathBuf>,
    /// Whether this profile is categorized as a game (`Categories=Game;`).
    pub is_game: bool,
    /// Use `umu-run` (Steam Linux Runtime container) when launching with Proton.
    pub use_umu: bool,
    /// Optional explicit `GAMEID` override for `umu-run` (empty = auto-detect).
    pub umu_game_id: String,
    /// When true, allow `umu-run` to check for runtime updates at launch; when
    /// false, pass `UMU_RUNTIME_UPDATE=0` for faster offline/instant startup.
    pub umu_runtime_update: bool,
    /// Optional `STORE` value for `umu-run` (e.g. `none`, `egs`, `gog`).
    pub store: String,
}

impl LaunchProfile {
    /// Builds a profile with default toggles and no extra arguments.
    #[must_use]
    pub fn new(path: &Path, runner: impl Into<String>, prefix: impl Into<String>) -> Self {
        let path = normalize_app_path(path);
        Self {
            name: app_name(&path),
            app_path: path,
            runner: runner.into(),
            prefix: prefix.into(),
            toggles: LaunchToggles::default(),
            args: Vec::new(),
            custom_env: Vec::new(),
            icon_path: None,
            is_game: false,
            use_umu: true,
            umu_game_id: String::new(),
            umu_runtime_update: false,
            store: String::new(),
        }
    }
}

/// Validates an environment variable key name.
fn valid_env_key(key: &str) -> bool {
    let mut chars = key.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

/// Parses `KEY=VALUE` entries separated by newlines or semicolons.
pub fn parse_env_vars(input: &str) -> Result<Vec<(String, String)>, String> {
    let mut vars = Vec::new();
    for raw in input.split(['\n', ';']) {
        let entry = raw.trim();
        if entry.is_empty() || entry.starts_with('#') {
            continue;
        }
        let Some((key, value)) = entry.split_once('=') else {
            return Err(format!("Invalid environment entry \"{entry}\" (expected KEY=VALUE)."));
        };
        let key = key.trim();
        if !valid_env_key(key) {
            return Err(format!("Invalid environment variable name \"{key}\"."));
        }
        vars.push((key.to_string(), value.trim().to_string()));
    }
    Ok(vars)
}

/// Formats custom environment entries for the UI form.
#[must_use]
pub fn format_env_vars(vars: &[(String, String)]) -> String {
    vars.iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("; ")
}

/// Parses a shell-style argument string supporting single and double quotes.
pub fn parse_arguments(input: &str) -> Result<Vec<String>, String> {
    let mut arguments = Vec::new();
    let mut current = String::new();
    let mut started = false;
    let mut quote: Option<char> = None;
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        match quote {
            Some(active) => {
                if ch == active {
                    quote = None;
                } else if ch == '\\' && active == '"' {
                    if let Some(next) = chars.next() {
                        current.push(next);
                    } else {
                        current.push('\\');
                    }
                } else {
                    current.push(ch);
                }
            }
            None => {
                if ch == '\'' || ch == '"' {
                    quote = Some(ch);
                    started = true;
                } else if ch == '\\' {
                    if let Some(next) = chars.next() {
                        current.push(next);
                        started = true;
                    }
                } else if ch.is_whitespace() {
                    if started {
                        arguments.push(std::mem::take(&mut current));
                        started = false;
                    }
                } else {
                    current.push(ch);
                    started = true;
                }
            }
        }
    }
    if quote.is_some() {
        return Err("Unclosed quote in arguments".to_string());
    }
    if started {
        arguments.push(current);
    }
    Ok(arguments)
}

/// Formats arguments so they round-trip through [`parse_arguments`].
#[must_use]
pub fn format_arguments(arguments: &[String]) -> String {
    arguments
        .iter()
        .map(|argument| {
            if argument.is_empty() {
                "\"\"".to_string()
            } else if argument
                .chars()
                .all(|ch| !ch.is_whitespace() && ch != '"' && ch != '\'' && ch != '\\')
            {
                argument.clone()
            } else {
                let mut out = String::from("\"");
                for ch in argument.chars() {
                    if ch == '"' || ch == '\\' {
                        out.push('\\');
                    }
                    out.push(ch);
                }
                out.push('"');
                out
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Persistent profiles and global runner preference keyed by normalized path.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WinConfig {
    /// Optional global default runner (`wine`, `wine64`, `proton:<build>`),
    /// shared with `delima-settings` via the `default_runner=` key.
    pub default_runner: Option<String>,
    /// Saved launch profiles.
    pub profiles: BTreeMap<PathBuf, LaunchProfile>,
}

fn hex_encode(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(output, "{byte:02x}");
    }
    output
}

fn hex_decode(input: &str) -> Option<Vec<u8>> {
    if input.len() % 2 != 0 {
        return None;
    }
    let mut output = Vec::with_capacity(input.len() / 2);
    for chunk in input.as_bytes().chunks(2) {
        let text = std::str::from_utf8(chunk).ok()?;
        output.push(u8::from_str_radix(text, 16).ok()?);
    }
    Some(output)
}

fn encode_text(text: &str) -> String {
    hex_encode(text.as_bytes())
}

fn decode_text(encoded: &str) -> Option<String> {
    let bytes = hex_decode(encoded)?;
    String::from_utf8(bytes).ok()
}

/// Serializes profiles into a stable line-oriented config file.
#[must_use]
pub fn serialize_config(config: &WinConfig) -> String {
    let mut text = String::from("# delima-win profiles v1\n");
    if let Some(default_runner) = config
        .default_runner
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        text.push_str("default_runner=");
        text.push_str(default_runner);
        text.push('\n');
    }
    for profile in config.profiles.values() {
        let args = profile.args.join("\u{1f}");
        let custom_env = profile
            .custom_env
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("\u{1f}");
        let icon = profile
            .icon_path
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        text.push_str("profile=");
        text.push_str(&encode_text(&profile.app_path.to_string_lossy()));
        text.push('|');
        text.push_str(&encode_text(&profile.name));
        text.push('|');
        text.push_str(&encode_text(&profile.runner));
        text.push('|');
        text.push_str(&encode_text(&profile.prefix));
        text.push('|');
        text.push_str(&profile.toggles.flags());
        text.push('|');
        text.push_str(&encode_text(&args));
        text.push('|');
        text.push_str(&encode_text(&custom_env));
        text.push('|');
        text.push_str(&encode_text(&icon));
        text.push('|');
        text.push(if profile.is_game { '1' } else { '0' });
        text.push('|');
        text.push(if profile.use_umu { '1' } else { '0' });
        text.push('|');
        text.push_str(&encode_text(profile.umu_game_id.trim()));
        text.push('|');
        text.push(if profile.umu_runtime_update { '1' } else { '0' });
        text.push('|');
        text.push_str(&encode_text(profile.store.trim()));
        text.push('\n');
    }
    text
}

/// Parses a config file, skipping malformed records or invalid prefixes.
#[must_use]
pub fn parse_config(text: &str) -> WinConfig {
    let mut config = WinConfig::default();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(default_runner) = trimmed.strip_prefix("default_runner=") {
            let value = default_runner.trim();
            if !value.is_empty() {
                config.default_runner = Some(value.to_string());
            }
            continue;
        }
        let Some(rest) = trimmed.strip_prefix("profile=") else {
            continue;
        };
        let parts: Vec<&str> = rest.split('|').collect();
        if parts.len() < 6 {
            continue;
        }
        let Some(path_text) = decode_text(parts[0]) else {
            continue;
        };
        if path_text.is_empty() {
            continue;
        }
        let path = PathBuf::from(path_text);
        let name = decode_text(parts[1])
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| app_name(&path));
        let Some(runner) = decode_text(parts[2]).filter(|runner| !runner.is_empty()) else {
            continue;
        };
        let Some(prefix) = decode_text(parts[3]).filter(|prefix| valid_prefix_name(prefix)) else {
            continue;
        };
        let toggles = LaunchToggles::parse_flags(parts[4]);
        let Some(args_text) = decode_text(parts[5]) else {
            continue;
        };
        let args = if args_text.is_empty() {
            Vec::new()
        } else {
            args_text
                .split('\u{1f}')
                .map(ToString::to_string)
                .collect()
        };
        let custom_env = parts
            .get(6)
            .and_then(|encoded| decode_text(encoded))
            .filter(|text| !text.is_empty())
            .map(|text| {
                text.split('\u{1f}')
                    .filter_map(|entry| {
                        let (k, v) = entry.split_once('=')?;
                        valid_env_key(k).then(|| (k.to_string(), v.to_string()))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let icon_path = parts
            .get(7)
            .and_then(|encoded| decode_text(encoded))
            .filter(|text| !text.is_empty())
            .map(PathBuf::from);
        let is_game = parts.get(8).is_some_and(|flag| *flag == "1");
        let use_umu = parts.get(9).is_none_or(|flag| *flag != "0");
        let umu_game_id = parts
            .get(10)
            .and_then(|encoded| decode_text(encoded))
            .unwrap_or_default();
        let umu_runtime_update = parts.get(11).is_some_and(|flag| *flag == "1");
        let store = parts
            .get(12)
            .and_then(|encoded| decode_text(encoded))
            .unwrap_or_default();
        let profile = LaunchProfile {
            app_path: path.clone(),
            name,
            runner,
            prefix,
            toggles,
            args,
            custom_env,
            icon_path,
            is_game,
            use_umu,
            umu_game_id,
            umu_runtime_update,
            store,
        };
        config.profiles.insert(path, profile);
    }
    config
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("Could not create {}: {error}", parent.display()))?;
    }
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("file");
    let unique = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_file_name(format!(
        ".{file_name}.tmp-{}-{unique}",
        std::process::id()
    ));
    if let Err(error) = fs::write(&tmp, bytes) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("Could not write {}: {error}", tmp.display()));
    }
    if let Err(error) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("Could not replace {}: {error}", path.display()));
    }
    Ok(())
}

/// Loads profiles from `path`; a missing or malformed file yields defaults.
#[must_use]
pub fn load_config(path: &Path) -> WinConfig {
    let Ok(text) = fs::read_to_string(path) else {
        return WinConfig::default();
    };
    parse_config(&text)
}

/// Saves profiles atomically to `path`.
pub fn save_config(path: &Path, config: &WinConfig) -> Result<(), String> {
    atomic_write(path, serialize_config(config).as_bytes())
}

impl WinConfig {
    /// Looks up the saved profile for `path`.
    #[must_use]
    pub fn profile(&self, path: &Path) -> Option<&LaunchProfile> {
        self.profiles.get(&normalize_app_path(path))
    }

    /// Inserts or replaces a profile, normalizing its application path.
    pub fn upsert(&mut self, mut profile: LaunchProfile) {
        profile.app_path = normalize_app_path(&profile.app_path);
        if profile.name.trim().is_empty() {
            profile.name = app_name(&profile.app_path);
        }
        self.profiles.insert(profile.app_path.clone(), profile);
    }

    /// Removes a profile by application path.
    pub fn remove(&mut self, path: &Path) -> bool {
        self.profiles.remove(&normalize_app_path(path)).is_some()
    }
}

/// Lists existing named prefix directories under `paths.prefixes`.
#[must_use]
pub fn list_prefixes(paths: &WinPaths) -> Vec<String> {
    let Ok(entries) = fs::read_dir(&paths.prefixes) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .filter_map(Result::ok)
        .filter(|entry| entry.path().is_dir())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| valid_prefix_name(name))
        .collect();
    names.sort();
    names.dedup();
    names
}

/// Combines directories on disk with prefixes referenced by saved profiles.
#[must_use]
pub fn known_prefixes(paths: &WinPaths, config: &WinConfig) -> Vec<String> {
    let mut names: BTreeSet<String> = list_prefixes(paths).into_iter().collect();
    for profile in config.profiles.values() {
        if valid_prefix_name(&profile.prefix) {
            names.insert(profile.prefix.clone());
        }
    }
    names.into_iter().collect()
}

/// Creates the named isolated prefix directory when needed.
pub fn ensure_prefix(paths: &WinPaths, name: &str) -> Result<PathBuf, String> {
    let dir = win::prefix_dir(paths, name)
        .ok_or_else(|| format!("Invalid prefix name \"{name}\"."))?;
    fs::create_dir_all(&dir)
        .map_err(|error| format!("Could not create prefix {}: {error}", dir.display()))?;
    Ok(dir)
}

/// Effective `WINEPREFIX` directory for `prefix`.
///
/// Proton prefixes nest the real Windows tree under `<prefix>/pfx`, so
/// `winetricks` must target that subdirectory instead of creating a parallel
/// empty Wine prefix at `<prefix>`.
#[must_use]
pub fn effective_wineprefix(paths: &WinPaths, prefix: &str) -> Option<PathBuf> {
    let dir = win::prefix_dir(paths, prefix)?;
    let pfx = dir.join("pfx");
    if pfx.is_dir() {
        Some(pfx)
    } else {
        Some(dir)
    }
}

/// Resolves the Wine/Proton `dosdevices` directory for `prefix`.
///
/// Prefers `<prefix>/pfx/dosdevices` for Proton prefixes when present, falling
/// back to `<prefix>/dosdevices` for standard Wine prefixes.
#[must_use]
pub fn dosdevices_dir(paths: &WinPaths, prefix: &str) -> Option<PathBuf> {
    let dir = win::prefix_dir(paths, prefix)?;
    let pfx_dos = dir.join("pfx/dosdevices");
    if pfx_dos.is_dir() || dir.join("pfx").is_dir() {
        Some(pfx_dos)
    } else {
        Some(dir.join("dosdevices"))
    }
}

/// Reserved Windows drive letters that must not be overwritten or removed.
#[must_use]
pub fn is_reserved_drive(letter: char) -> bool {
    matches!(letter.to_ascii_lowercase(), 'c' | 'z')
}

/// Lists mapped drive symlinks (`A:`..=`Z:`) inside `prefix`'s `dosdevices`.
#[must_use]
pub fn list_drive_mappings(paths: &WinPaths, prefix: &str) -> Vec<(char, PathBuf)> {
    let Some(dos) = dosdevices_dir(paths, prefix) else {
        return Vec::new();
    };
    let Ok(entries) = fs::read_dir(dos) else {
        return Vec::new();
    };
    let mut drives = Vec::new();
    for entry in entries.filter_map(Result::ok) {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let bytes = name.as_bytes();
        if bytes.len() != 2 || bytes[1] != b':' || !bytes[0].is_ascii_alphabetic() {
            continue;
        }
        if let Ok(target) = fs::read_link(entry.path()) {
            drives.push(((bytes[0] as char).to_ascii_uppercase(), target));
        }
    }
    drives.sort_by_key(|(letter, _)| *letter);
    drives
}

/// Picks the first unused drive letter in `'D'..='Y'`.
#[must_use]
pub fn next_free_drive_letter(existing: &[(char, PathBuf)]) -> Option<char> {
    ('D'..='Y').find(|candidate| !existing.iter().any(|(letter, _)| *letter == *candidate))
}

/// Creates or replaces a `dosdevices/<letter>:` symlink pointing at `target`.
///
/// Refuses reserved letters (`C:`, `Z:`), non-directory targets, and
/// non-symlink collisions.
pub fn set_drive_mapping(
    paths: &WinPaths,
    prefix: &str,
    letter: char,
    target: &Path,
) -> Result<PathBuf, String> {
    if !letter.is_ascii_alphabetic() {
        return Err(format!("Invalid drive letter \"{letter}\"."));
    }
    if is_reserved_drive(letter) {
        return Err(format!(
            "Drive {}: is managed by Wine/Proton and cannot be replaced.",
            letter.to_ascii_uppercase()
        ));
    }
    if !target.is_dir() {
        return Err(format!("Target path is not a directory: {}", target.display()));
    }
    let dos = dosdevices_dir(paths, prefix)
        .ok_or_else(|| format!("Invalid prefix name \"{prefix}\"."))?;
    fs::create_dir_all(&dos)
        .map_err(|error| format!("Could not create {}: {error}", dos.display()))?;
    let link = dos.join(format!("{}:", letter.to_ascii_lowercase()));
    if let Ok(meta) = fs::symlink_metadata(&link) {
        if !meta.file_type().is_symlink() {
            return Err(format!(
                "Refusing to replace non-symlink entry: {}",
                link.display()
            ));
        }
        fs::remove_file(&link)
            .map_err(|error| format!("Could not replace {}: {error}", link.display()))?;
    }
    std::os::unix::fs::symlink(target, &link)
        .map_err(|error| format!("Could not map {}: to {}: {error}", letter.to_ascii_uppercase(), target.display()))?;
    Ok(link)
}

/// Removes a custom `dosdevices/<letter>:` symlink without touching its target.
pub fn remove_drive_mapping(
    paths: &WinPaths,
    prefix: &str,
    letter: char,
) -> Result<bool, String> {
    if !letter.is_ascii_alphabetic() || is_reserved_drive(letter) {
        return Err(format!(
            "Drive {}: cannot be removed.",
            letter.to_ascii_uppercase()
        ));
    }
    let dos = dosdevices_dir(paths, prefix)
        .ok_or_else(|| format!("Invalid prefix name \"{prefix}\"."))?;
    let link = dos.join(format!("{}:", letter.to_ascii_lowercase()));
    let Ok(meta) = fs::symlink_metadata(&link) else {
        return Ok(false);
    };
    if !meta.file_type().is_symlink() {
        return Err(format!(
            "Refusing to remove non-symlink entry: {}",
            link.display()
        ));
    }
    fs::remove_file(&link)
        .map_err(|error| format!("Could not remove {}: {error}", link.display()))?;
    Ok(true)
}

/// Discovers mounted Linux directories under `/mnt`, `/run/media/$USER`, and
/// `/media/$USER` for quick one-click drive mapping.
#[must_use]
pub fn detected_mount_paths() -> Vec<PathBuf> {
    let mut roots = vec![PathBuf::from("/mnt")];
    if let Some(user) = std::env::var_os("USER").filter(|u| !u.is_empty()) {
        roots.push(PathBuf::from("/run/media").join(&user));
        roots.push(PathBuf::from("/media").join(&user));
    }
    let mut found = Vec::new();
    for root in roots {
        let Ok(entries) = fs::read_dir(root) else {
            continue;
        };
        for entry in entries.filter_map(Result::ok) {
            let path = entry.path();
            if path.is_dir() {
                found.push(path);
            }
        }
    }
    found.sort();
    found.dedup();
    found
}

/// Whether any saved profile other than `excluding` uses `prefix`.
#[must_use]
pub fn is_prefix_shared(config: &WinConfig, prefix: &str, excluding: &Path) -> bool {
    let target = normalize_app_path(excluding);
    config
        .profiles
        .values()
        .any(|profile| profile.prefix == prefix && normalize_app_path(&profile.app_path) != target)
}

/// Deletes a named isolated prefix directory strictly under `paths.prefixes`.
///
/// Returns `Ok(false)` if the directory does not exist.
pub fn remove_prefix(paths: &WinPaths, name: &str) -> Result<bool, String> {
    let dir = win::prefix_dir(paths, name)
        .ok_or_else(|| format!("Invalid prefix name \"{name}\"."))?;
    if !dir.exists() {
        return Ok(false);
    }
    let canon_root = fs::canonicalize(&paths.prefixes)
        .map_err(|error| format!("Could not inspect {}: {error}", paths.prefixes.display()))?;
    let canon_dir = fs::canonicalize(&dir)
        .map_err(|error| format!("Could not inspect {}: {error}", dir.display()))?;
    if canon_dir.parent() != Some(canon_root.as_path()) || !canon_dir.is_dir() {
        return Err(format!(
            "Refusing to remove prefix outside {}: {}",
            paths.prefixes.display(),
            dir.display()
        ));
    }
    fs::remove_dir_all(&canon_dir)
        .map_err(|error| format!("Could not remove prefix {}: {error}", canon_dir.display()))?;
    Ok(true)
}

fn env_assignment(key: &str, value: impl AsRef<OsStr>) -> OsString {
    let mut out = OsString::from(key);
    out.push("=");
    out.push(value.as_ref());
    out
}

/// Infers the `umu-run` `GAMEID` from known game executables so ProtonFixes
/// (such as Genshin Impact's `UMU_USE_STEAM=1` requirement) activate
/// automatically without manual environment variables.
#[must_use]
pub fn infer_umu_game_id(app_path: &Path) -> &'static str {
    let exe = app_path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    let exe_lower = exe.to_ascii_lowercase();
    if exe_lower == "launcher.exe" {
        let in_hoyoplay = app_path
            .components()
            .any(|part| part.as_os_str().eq_ignore_ascii_case("HoYoPlay"));
        if in_hoyoplay {
            return "umu-zenlesszonezero";
        }
        let in_gryphlink = app_path
            .components()
            .any(|part| part.as_os_str().eq_ignore_ascii_case("GRYPHLINK"));
        if in_gryphlink {
            return "umu-endfield";
        }
    }
    match exe_lower.as_str() {
        "genshinimpact.exe" => "umu-genshin",
        "zenlesszonezero.exe" | "bh3.exe" | "petitplanet.exe" => "umu-zenlesszonezero",
        "endfield.exe" => "umu-endfield",
        "nikke_launcher.exe" => "umu-nikke",
        _ => "umu-default",
    }
}

fn has_env_key(vars: &[(String, String)], key: &str) -> bool {
    vars.iter().any(|(existing, _)| existing == key)
}

/// Resolves `STEAM_COMPAT_CLIENT_INSTALL_PATH` for Proton launches.
///
/// Prefers an existing Steam installation (`~/.steam/steam` or
/// `~/.local/share/Steam`) and falls back to a dedicated `proton-client`
/// directory under `paths.root` so Proton never fails when Steam is absent.
#[must_use]
pub fn resolve_steam_client_path(paths: &WinPaths, home: Option<&Path>) -> PathBuf {
    if let Some(home) = home {
        let dot_steam = home.join(".steam/steam");
        if dot_steam.is_dir() {
            return dot_steam;
        }
        let local_steam = home.join(".local/share/Steam");
        if local_steam.is_dir() {
            return local_steam;
        }
    }
    paths.root.join("proton-client")
}

/// Builds the `env ...` command that launches `profile`.
///
/// Wine runs `.exe` directly and routes `.msi` through `msiexec /i`. Proton
/// runs through `umu-run` (Steam Linux Runtime container) when installed, or
/// directly through `<proton> waitforexitandrun` with `STEAM_COMPAT_DATA_PATH`,
/// `STEAM_COMPAT_CLIENT_INSTALL_PATH`, and `STEAM_COMPAT_APP_ID=0` /
/// `SteamAppId=0` so game launchers and ProtonFixes initialize properly.
pub fn build_launch_command(
    profile: &LaunchProfile,
    probe: &WinProbe,
    paths: &WinPaths,
    home: Option<&Path>,
) -> Result<Command, String> {
    launch_command(profile, probe, paths, home, false)
}

// Route the client through its handoff helper. Keep the original
// executable for working directory, shortcut identity, arguments and game ID.
fn silver_palace_target(
    profile: &LaunchProfile,
    paths: &WinPaths,
    prefix: &Path,
    direct_proton: bool,
    prepare: bool,
) -> Result<Option<(PathBuf, OsString)>, String> {
    let shim = silver_palace_shim(paths);
    let Some(name) = profile.app_path.file_name() else {
        return Ok(None);
    };
    if !name.eq_ignore_ascii_case("SilverPalaceClient.exe") {
        return Ok(None);
    }
    if !shim.is_file() {
        return Err(format!(
            "Silver Palace needs the handoff helper at {}. Install the shim or select the official launcher.",
            shim.display()
        ));
    }
    let folder = profile
        .app_path
        .parent()
        .filter(|p| p.is_absolute())
        .ok_or_else(|| "Silver Palace requires an absolute installation path.".to_string())?;
    // umu creates pfx -> . on first launch. Standalone Proton uses a real pfx.
    let inner = prefix.join("pfx");
    let dos = if direct_proton || inner.is_dir() {
        inner.join("dosdevices")
    } else {
        prefix.join("dosdevices")
    };
    let target = fs::canonicalize(folder).map_err(|e| format!("Silver Palace: {e}"))?;
    let drive = |letter: char| dos.join(format!("{letter}:"));
    let mut letters = 'd'..='y';
    let existing = letters
        .clone()
        .find(|&c| fs::canonicalize(drive(c)).is_ok_and(|path| path == target));
    let letter = existing
        .or_else(|| {
            letters.find(|&c| {
                fs::symlink_metadata(drive(c))
                    .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
            })
        })
        .ok_or_else(|| "No free Wine drive for Silver Palace.".to_string())?;
    if prepare && existing.is_none() {
        fs::create_dir_all(&dos)
            .and_then(|()| std::os::unix::fs::symlink(&target, drive(letter)))
            .map_err(|e| format!("Could not map Silver Palace drive {letter}: {e}"))?;
    }
    let mut game = OsString::from(format!("{}:\\", letter.to_ascii_uppercase()));
    game.push(name);
    Ok(Some((shim, game)))
}

fn launch_command(
    profile: &LaunchProfile,
    probe: &WinProbe,
    paths: &WinPaths,
    home: Option<&Path>,
    prepare: bool,
) -> Result<Command, String> {
    let prefix = win::prefix_dir(paths, &profile.prefix)
        .ok_or_else(|| format!("Invalid prefix name \"{}\".", profile.prefix))?;
    let runner = resolve_runner(probe, &profile.runner)
        .ok_or_else(|| format!("Runner \"{}\" is not installed.", profile.runner))?;
    if prepare {
        validate_target(&profile.app_path)?;
    }
    let direct_proton = matches!(runner.kind, RunnerKind::Proton { .. })
        && !(profile.use_umu && probe.umu_run.is_some());
    let handoff = silver_palace_target(profile, paths, &prefix, direct_proton, prepare)?;
    let mut args: Vec<OsString> = Vec::new();
    match runner.kind {
        RunnerKind::Wine | RunnerKind::Wine64 => {
            let binary = match runner.kind {
                RunnerKind::Wine => probe
                    .wine
                    .clone()
                    .ok_or_else(|| "Wine is not installed.".to_string())?,
                RunnerKind::Wine64 => probe
                    .wine64
                    .clone()
                    .ok_or_else(|| "Wine64 is not installed.".to_string())?,
                RunnerKind::Proton { .. } => unreachable!(),
            };
            args.push(env_assignment("WINEPREFIX", &prefix));
            for (key, value) in profile.toggles.env_vars() {
                args.push(OsString::from(format!("{key}={value}")));
            }
            for (key, value) in &profile.custom_env {
                args.push(OsString::from(format!("{key}={value}")));
            }
            args.push(binary.into_os_string());
        }
        RunnerKind::Proton { launcher, .. } => {
            let client_path = resolve_steam_client_path(paths, home);
            args.push(env_assignment("STEAM_COMPAT_DATA_PATH", &prefix));
            args.push(env_assignment(
                "STEAM_COMPAT_CLIENT_INSTALL_PATH",
                &client_path,
            ));
            if !has_env_key(&profile.custom_env, "PROTON_VERB") {
                args.push(OsString::from("PROTON_VERB=waitforexitandrun"));
            }
            if let Some(umu_run) = probe.umu_run.as_ref().filter(|_| profile.use_umu) {
                // `umu-run` treats `WINEPREFIX` directly as `STEAM_COMPAT_DATA_PATH`
                // and manages the inner `pfx` directory itself.
                args.push(env_assignment("WINEPREFIX", &prefix));
                if let Some(proton_dir) = launcher.parent() {
                    args.push(env_assignment("PROTONPATH", proton_dir));
                }
                if !has_env_key(&profile.custom_env, "GAMEID") {
                    let game_id = if profile.umu_game_id.trim().is_empty() {
                        infer_umu_game_id(&profile.app_path)
                    } else {
                        profile.umu_game_id.trim()
                    };
                    args.push(OsString::from(format!("GAMEID={game_id}")));
                }
                if !profile.umu_runtime_update && !has_env_key(&profile.custom_env, "UMU_RUNTIME_UPDATE") {
                    args.push(OsString::from("UMU_RUNTIME_UPDATE=0"));
                }
                if !profile.store.trim().is_empty() && !has_env_key(&profile.custom_env, "STORE") {
                    args.push(OsString::from(format!("STORE={}", profile.store.trim())));
                }
                for (key, value) in profile.toggles.env_vars() {
                    args.push(OsString::from(format!("{key}={value}")));
                }
                for (key, value) in &profile.custom_env {
                    args.push(OsString::from(format!("{key}={value}")));
                }
                args.push(umu_run.clone().into_os_string());
            } else {
                if !has_env_key(&profile.custom_env, "STEAM_COMPAT_APP_ID") {
                    args.push(OsString::from("STEAM_COMPAT_APP_ID=0"));
                }
                if !has_env_key(&profile.custom_env, "SteamAppId") {
                    args.push(OsString::from("SteamAppId=0"));
                }
                for (key, value) in profile.toggles.env_vars() {
                    args.push(OsString::from(format!("{key}={value}")));
                }
                for (key, value) in &profile.custom_env {
                    args.push(OsString::from(format!("{key}={value}")));
                }
                args.push(launcher.into_os_string());
                args.push(OsString::from("waitforexitandrun"));
            }
        }
    }
    if let Some((shim, game)) = handoff {
        args.push(shim.into_os_string());
        args.push(game);
    } else {
        if is_msi_path(&profile.app_path) {
            args.push(OsString::from("msiexec"));
            args.push(OsString::from("/i"));
        }
        args.push(profile.app_path.clone().into_os_string());
    }
    for argument in &profile.args {
        args.push(OsString::from(argument));
    }
    Ok(Command::new("env", args))
}

/// Result of a launch request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LaunchOutcome {
    /// The runner process was spawned.
    Launched {
        /// Command line that was executed.
        command: String,
    },
    /// `delima_system::mock()` (or an injected mock) suppressed the spawn.
    Mocked {
        /// Command line that would have been executed.
        command: String,
    },
}

/// Directory storing per-app launch logs (`$XDG_DATA_HOME/delima-win/logs`).
#[must_use]
pub fn logs_dir(paths: &WinPaths) -> PathBuf {
    paths.root.join("logs")
}

/// Log file path for a profile's stdout/stderr output.
#[must_use]
pub fn launch_log_path(paths: &WinPaths, profile: &LaunchProfile) -> PathBuf {
    let source = if profile.name.trim().is_empty() {
        app_name(&profile.app_path)
    } else {
        profile.name.clone()
    };
    logs_dir(paths).join(format!("{}.log", slugify(&source)))
}

/// Spawns `profile` unless mocked, setting working directory to the executable's
/// parent directory and logging stdout/stderr to [`launch_log_path`].
///
/// The live spawn is always gated behind [`delima_system::mock`] as well as the
/// explicit `mocked` flag, so tests and self-test runs never start real Wine or
/// Proton processes.
pub fn launch_profile(
    profile: &LaunchProfile,
    probe: &WinProbe,
    paths: &WinPaths,
    home: Option<&Path>,
    mocked: bool,
) -> Result<LaunchOutcome, String> {
    launch_profile_monitored(profile, probe, paths, home, mocked, |_, _| {})
}

/// Spawns `profile` detached using `std::process::Command`, without requiring
/// a GTK/GApplication main loop.
///
/// Used by `delima-win`'s direct shortcut path so clicking a game launcher
/// starts the game immediately without opening the Windows Apps manager window.
pub fn spawn_profile_detached(
    profile: &LaunchProfile,
    probe: &WinProbe,
    paths: &WinPaths,
    home: Option<&Path>,
) -> Result<PathBuf, String> {
    let command = launch_command(profile, probe, paths, home, true)?;
    if let Some(prefix) = win::prefix_dir(paths, &profile.prefix) {
        let _ = fs::create_dir_all(&prefix);
    }
    let _ = fs::create_dir_all(resolve_steam_client_path(paths, home));
    let log_path = launch_log_path(paths, profile);
    let _ = fs::create_dir_all(logs_dir(paths));
    let mut process = std::process::Command::new(&command.program);
    process.args(&command.args);
    if let Some(parent) = profile.app_path.parent().filter(|p| p.is_dir()) {
        process.current_dir(parent);
    }
    if let Ok(file) = fs::File::create(&log_path) {
        if let Ok(err_file) = file.try_clone() {
            process.stderr(std::process::Stdio::from(err_file));
        }
        process.stdout(std::process::Stdio::from(file));
    } else {
        process.stdout(std::process::Stdio::null());
        process.stderr(std::process::Stdio::null());
    }
    process.stdin(std::process::Stdio::null());
    process
        .spawn()
        .map_err(|error| format!("Could not launch {}: {error}", command.display()))?;
    Ok(log_path)
}

/// Same as [`launch_profile`], calling `on_exit(status, log_path)` asynchronously
/// when the spawned process terminates.
pub fn launch_profile_monitored<F>(
    profile: &LaunchProfile,
    probe: &WinProbe,
    paths: &WinPaths,
    home: Option<&Path>,
    mocked: bool,
    on_exit: F,
) -> Result<LaunchOutcome, String>
where
    F: FnOnce(i32, PathBuf) + 'static,
{
    let mocked = mocked || mock();
    let command = launch_command(profile, probe, paths, home, !mocked)?;
    let label = command.display();
    if mocked {
        return Ok(LaunchOutcome::Mocked { command: label });
    }
    if let Some(prefix) = win::prefix_dir(paths, &profile.prefix) {
        let _ = fs::create_dir_all(&prefix);
    }
    let _ = fs::create_dir_all(resolve_steam_client_path(paths, home));
    let log_path = launch_log_path(paths, profile);
    let _ = fs::create_dir_all(logs_dir(paths));
    let launcher = gtk::gio::SubprocessLauncher::new(gtk::gio::SubprocessFlags::STDERR_MERGE);
    if let Some(parent) = profile.app_path.parent().filter(|p| p.is_dir()) {
        launcher.set_cwd(parent);
    }
    launcher.set_stdout_file_path(Some(&log_path));
    let mut argv: Vec<OsString> = vec![OsString::from(command.program)];
    argv.extend(command.args.iter().cloned());
    let borrowed: Vec<&OsStr> = argv.iter().map(OsString::as_os_str).collect();
    let subprocess = launcher
        .spawn(&borrowed)
        .map_err(|error| format!("Could not launch {label}: {error}"))?;
    let wait_process = subprocess.clone();
    subprocess.wait_async(gtk::gio::Cancellable::NONE, move |result| {
        if result.is_ok() {
            on_exit(wait_process.exit_status(), log_path);
        }
    });
    Ok(LaunchOutcome::Launched { command: label })
}

fn desktop_text(value: &str) -> String {
    let mut out = String::new();
    for ch in value.chars() {
        match ch {
            '\n' | '\r' => out.push(' '),
            '\\' => out.push_str("\\\\"),
            _ => out.push(ch),
        }
    }
    out
}

fn desktop_exec_quote(value: &str) -> String {
    let plain = !value.is_empty()
        && value.chars().all(|ch| {
            ch.is_ascii_alphanumeric() || matches!(ch, '/' | '.' | '_' | '-' | '+' | ':' | '=')
        });
    if plain {
        return value.to_string();
    }
    let mut out = String::from("\"");
    for ch in value.chars() {
        match ch {
            '"' | '`' | '$' | '\\' => {
                out.push('\\');
                out.push(ch);
            }
            '%' => out.push_str("%%"),
            _ => out.push(ch),
        }
    }
    out.push('"');
    out
}

/// `.desktop` shortcut filename for a profile's slug.
#[must_use]
pub fn desktop_shortcut_file_name(profile: &LaunchProfile) -> String {
    let slug_source = if profile.name.trim().is_empty() {
        app_name(&profile.app_path)
    } else {
        profile.name.clone()
    };
    format!("delima-win-{}.desktop", slugify(&slug_source))
}

/// Destination path of a profile's launcher shortcut under `home`.
#[must_use]
pub fn desktop_shortcut_path(home: &Path, profile: &LaunchProfile) -> PathBuf {
    home.join(".local/share/applications")
        .join(desktop_shortcut_file_name(profile))
}

/// Builds the `.desktop` entry for a saved profile.
#[must_use]
pub fn desktop_shortcut_contents(profile: &LaunchProfile) -> String {
    let name = if profile.name.trim().is_empty() {
        app_name(&profile.app_path)
    } else {
        profile.name.clone()
    };
    // Resolve through the same installation that created the shortcut.
    // The saved profile remains authoritative after a runner/prefix change.
    let binary = std::env::current_exe()
        .ok()
        .filter(|path| path.file_name() == Some(OsStr::new("delima-win")))
        .unwrap_or_else(|| PathBuf::from("delima-win"));
    let exec = format!(
        "{} {}",
        desktop_exec_quote(&binary.to_string_lossy()),
        desktop_exec_quote(&profile.app_path.to_string_lossy())
    );
    let icon = profile
        .icon_path
        .as_ref()
        .map(|path| desktop_text(&path.to_string_lossy()))
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "delima-win".to_string());
    let categories = if profile.is_game {
        "Game;"
    } else {
        "System;Utility;"
    };
    format!(
        "[Desktop Entry]\n\
Type=Application\n\
Version=1.0\n\
Name={}\n\
Comment=Launch {} with DELIMA Windows Apps\n\
Exec={}\n\
Icon={}\n\
Terminal=false\n\
Categories={}\n\
StartupNotify=true\n",
        desktop_text(&name),
        desktop_text(&name),
        desktop_text(&exec),
        icon,
        categories
    )
}

/// Directory storing icons extracted from Windows executables.
#[must_use]
pub fn icons_dir(paths: &WinPaths) -> PathBuf {
    paths.root.join("icons")
}

/// Writes `.local/share/applications/delima-win-<slug>.desktop` for `profile`.
pub fn write_desktop_shortcut(home: &Path, profile: &LaunchProfile) -> Result<PathBuf, String> {
    let path = desktop_shortcut_path(home, profile);
    atomic_write(&path, desktop_shortcut_contents(profile).as_bytes())?;
    Ok(path)
}

/// Extracts an icon from `profile.app_path` when `profile.icon_path` is unset,
/// then writes the `.desktop` shortcut referencing it.
pub fn write_desktop_shortcut_with_icon(
    home: &Path,
    paths: &WinPaths,
    profile: &mut LaunchProfile,
) -> Result<PathBuf, String> {
    if profile.icon_path.as_ref().is_none_or(|path| !path.is_file()) {
        let slug = slugify(if profile.name.trim().is_empty() {
            "app"
        } else {
            &profile.name
        });
        profile.icon_path = crate::icon::extract_exe_icon(
            &profile.app_path,
            &icons_dir(paths),
            &slug,
        );
    }
    write_desktop_shortcut(home, profile)
}

/// Save edits and keep the launcher in sync. Retain the previous shortcut
/// until both the new entry and the updated profile have been written.
pub fn save_profile(
    home: &Path,
    paths: &WinPaths,
    config: &mut WinConfig,
    previous: Option<&LaunchProfile>,
    mut profile: LaunchProfile,
    create_shortcut: bool,
) -> Result<LaunchProfile, String> {
    validate_target(&profile.app_path)?;
    let old = previous.map(|p| &p.app_path);
    if old != Some(&profile.app_path) && config.profile(&profile.app_path).is_some() {
        return Err("Another profile already uses that executable path.".into());
    }
    let destination = desktop_shortcut_path(home, &profile);
    let existing = previous
        .map(|p| desktop_shortcut_path(home, p))
        .filter(|p| p.is_file());
    let write = create_shortcut || existing.is_some();
    if (write || destination.exists())
        && config
            .profiles
            .values()
            .any(|p| Some(&p.app_path) != old && desktop_shortcut_path(home, p) == destination)
    {
        return Err(
            "Another profile uses this launcher name. Choose a different application name.".into(),
        );
    }
    let mut backup = None;
    if write {
        if destination.exists() {
            if existing.as_ref() != Some(&destination) {
                return Err(format!(
                    "Shortcut already exists: {}. Choose a different name.",
                    destination.display()
                ));
            }
            backup = Some(fs::read(&destination).map_err(|e| e.to_string())?);
        }
        if let Some(old) = previous
            && old.app_path != profile.app_path
            && old.icon_path == profile.icon_path
            && profile
                .icon_path
                .as_ref()
                .is_some_and(|p| p.starts_with(icons_dir(paths)))
        {
            profile.icon_path = None;
        }
        write_desktop_shortcut_with_icon(home, paths, &mut profile)?;
    }
    let mut next = config.clone();
    if let Some(path) = old {
        next.profiles.remove(path);
    }
    next.upsert(profile.clone());
    if let Err(error) = save_config(&paths.config, &next) {
        if let Some(bytes) = backup {
            atomic_write(&destination, &bytes)?;
        } else if write {
            remove_desktop_shortcut(home, &profile)?;
        }
        return Err(error);
    }
    *config = next;
    if let Some(path) = existing.filter(|path| *path != destination) {
        fs::remove_file(&path)
            .map_err(|e| format!("Profile saved. Could not remove {}: {e}", path.display()))?;
    }
    Ok(profile)
}

/// Removes the `.desktop` shortcut for `profile` if present.
pub fn remove_desktop_shortcut(home: &Path, profile: &LaunchProfile) -> Result<bool, String> {
    let path = desktop_shortcut_path(home, profile);
    if !path.exists() {
        return Ok(false);
    }
    fs::remove_file(&path)
        .map_err(|error| format!("Could not remove {}: {error}", path.display()))?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct Fixture {
        root: PathBuf,
    }

    impl Fixture {
        fn new(name: &str) -> Self {
            let unique = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0);
            let root = std::env::temp_dir().join(format!(
                "delima-win-runner-{name}-{}-{unique}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(&root).expect("fixture root");
            Self { root }
        }

        fn paths(&self) -> WinPaths {
            let root = self.root.join("data/delima-win");
            WinPaths {
                prefixes: root.join("prefixes"),
                config: root.join("config.conf"),
                root,
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn probe_with_wine_and_proton() -> WinProbe {
        WinProbe {
            wine: Some(PathBuf::from("/usr/bin/wine")),
            wine64: Some(PathBuf::from("/usr/bin/wine64")),
            winetricks: Some(PathBuf::from("/usr/bin/winetricks")),
            protontricks: None,
            umu_run: None,
            proton_builds: vec![ProtonBuild {
                name: "GE-Proton9-20".to_string(),
                path: PathBuf::from("/opt/proton/GE-Proton9-20"),
            }],
        }
    }

    #[test]
    fn silver_palace_handoff_preserves_args_and_existing_drives() {
        let fixture = Fixture::new("silver");
        let paths = fixture.paths();
        let mut probe = probe_with_wine_and_proton();
        probe.umu_run = Some("/usr/bin/umu-run".into());
        let folder = fixture.root.join("Silver Palace");
        fs::create_dir_all(&folder).unwrap();
        let game = folder.join("SilverPalaceClient.exe");
        fs::write(&game, []).unwrap();
        let mut profile = LaunchProfile::new(&game, "proton:GE-Proton9-20", "silver");
        let error = build_launch_command(&profile, &probe, &paths, None).unwrap_err();
        assert!(error.contains("sp-handoff.exe"));

        let shim = paths.root.join("shims/silver-palace/sp-handoff.exe");
        fs::create_dir_all(shim.parent().unwrap()).unwrap();
        fs::write(&shim, []).unwrap();
        profile.args.push("-windowed".into());
        let dos = paths.prefixes.join("silver/dosdevices");
        let preview = build_launch_command(&profile, &probe, &paths, None).unwrap();
        assert!(!dos.exists());
        assert!(preview.args.ends_with(&[
            shim.clone().into_os_string(),
            OsString::from(r"D:\SilverPalaceClient.exe"),
            OsString::from("-windowed"),
        ]));

        fs::create_dir_all(&dos).unwrap();
        std::os::unix::fs::symlink("missing", dos.join("d:")).unwrap();
        let command = launch_command(&profile, &probe, &paths, None, true).unwrap();
        assert_eq!(fs::read_link(dos.join("d:")).unwrap(), Path::new("missing"));
        assert_eq!(fs::read_link(dos.join("e:")).unwrap(), folder);
        assert!(
            command
                .args
                .contains(&OsString::from(r"E:\SilverPalaceClient.exe"))
        );
        fs::remove_file(dos.join("d:")).unwrap();
        let next = launch_command(&profile, &probe, &paths, None, true).unwrap();
        assert_eq!(command.args, next.args);

        profile.use_umu = false;
        profile.prefix = "standalone".into();
        launch_command(&profile, &probe, &paths, None, true).unwrap();
        assert_eq!(
            fs::read_link(paths.prefixes.join("standalone/pfx/dosdevices/d:")).unwrap(),
            folder
        );
        profile.app_path = folder.join("Launcher.exe");
        fs::write(&profile.app_path, []).unwrap();
        let other = build_launch_command(&profile, &probe, &paths, None).unwrap();
        assert!(!other.args.contains(&shim.into_os_string()));
    }

    #[test]
    fn detects_and_resolves_wine_and_proton_runners() {
        let probe = probe_with_wine_and_proton();
        let runners = detected_runners(&probe);
        let ids: Vec<&str> = runners.iter().map(|runner| runner.id.as_str()).collect();
        assert_eq!(ids, ["wine", "wine64", "proton:GE-Proton9-20"]);
        assert_eq!(default_runner_id(&probe).as_deref(), Some("wine"));
        assert!(matches!(
            resolve_runner(&probe, "wine").unwrap().kind,
            RunnerKind::Wine
        ));
        let proton = resolve_runner(&probe, "proton:GE-Proton9-20").unwrap();
        assert_eq!(proton.label, "Proton: GE-Proton9-20");
        assert!(matches!(
            proton.kind,
            RunnerKind::Proton { launcher, .. } if launcher == PathBuf::from("/opt/proton/GE-Proton9-20/Proton")
        ));
        assert!(resolve_runner(&probe, "proton:missing").is_none());
        assert!(default_runner_id(&WinProbe::default()).is_none());
    }

    #[test]
    fn profile_config_round_trips_and_ignores_invalid_records() {
        let fixture = Fixture::new("config");
        let paths = fixture.paths();
        let app = fixture.root.join("My Game.exe");
        let mut profile = LaunchProfile::new(&app, "proton:GE-Proton9-20", "games");
        profile.name = "My Game".to_string();
        profile.toggles.wineesync = true;
        profile.toggles.proton_enable_nvapi = true;
        profile.args = vec!["--fullscreen".to_string(), "hello world".to_string()];
        let mut config = WinConfig::default();
        config.upsert(profile.clone());
        save_config(&paths.config, &config).unwrap();

        let loaded = load_config(&paths.config);
        assert_eq!(loaded.profile(&app), Some(&profile));
        assert_eq!(loaded, config);

        // Malformed / invalid-prefix lines are ignored, valid ones still load.
        let malformed = "# comment\nprofile=bad\nprofile=zz|zm9v|cnVubmVy|Li4=|wineesync|\n";
        assert_eq!(parse_config(malformed), WinConfig::default());

        assert!(config.remove(&app));
        assert!(config.profiles.is_empty());
        assert_eq!(load_config(&paths.config).profiles.len(), 1);
        save_config(&paths.config, &config).unwrap();
        assert!(load_config(&paths.config).profiles.is_empty());
        // Atomic saves leave no temporary siblings behind.
        let leftovers: Vec<_> = fs::read_dir(paths.config.parent().unwrap())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty());
    }

    #[test]
    fn builds_wine_and_proton_launch_commands() {
        let fixture = Fixture::new("commands");
        let paths = fixture.paths();
        let probe = probe_with_wine_and_proton();
        let app = fixture.root.join("game.exe");
        fs::write(&app, b"MZ").unwrap();
        let home = Path::new("/home/tester");

        let mut wine_profile = LaunchProfile::new(&app, "wine", "play");
        wine_profile.toggles.wineesync = true;
        wine_profile.args = vec!["-windowed".to_string()];
        let command = build_launch_command(&wine_profile, &probe, &paths, Some(home)).unwrap();
        assert_eq!(command.program, "env");
        let display = command.display();
        assert!(display.contains(&format!("WINEPREFIX={}", paths.prefixes.join("play").display())));
        assert!(display.contains("WINEESYNC=1"));
        assert!(display.contains("/usr/bin/wine"));
        assert!(display.contains(&app.to_string_lossy().to_string()));
        assert!(display.contains("-windowed"));

        // Property toggles emit PROTON_* environment variables.
        let mut msi = LaunchProfile::new(&fixture.root.join("setup.msi"), "wine", "setup");
        msi.toggles.winefsync = true;
        let msi_command = build_launch_command(&msi, &probe, &paths, Some(home)).unwrap();
        let msi_display = msi_command.display();
        assert!(msi_display.contains("WINEFSYNC=1"));
        assert!(msi_display.contains("msiexec /i"));
        assert!(msi_display.contains("setup.msi"));

        let mut proton_profile =
            LaunchProfile::new(&app, "proton:GE-Proton9-20", "steamified");
        proton_profile.toggles.proton_enable_nvapi = true;
        let proton_command =
            build_launch_command(&proton_profile, &probe, &paths, Some(home)).unwrap();
        let proton_display = proton_command.display();
        assert!(proton_display.contains(&format!(
            "STEAM_COMPAT_DATA_PATH={}",
            paths.prefixes.join("steamified").display()
        )));
        assert!(proton_display.contains(&format!(
            "STEAM_COMPAT_CLIENT_INSTALL_PATH={}",
            paths.root.join("proton-client").display()
        )));
        assert!(proton_display.contains("STEAM_COMPAT_APP_ID=0"));
        assert!(proton_display.contains("SteamAppId=0"));
        assert!(proton_display.contains("PROTON_VERB=waitforexitandrun"));
        assert!(proton_display.contains("PROTON_ENABLE_NVAPI=1"));
        assert!(proton_display.contains("/opt/proton/GE-Proton9-20/Proton waitforexitandrun"));
        assert!(proton_display.contains(&app.to_string_lossy().to_string()));

        // When umu-run is installed, Proton launches route through the Steam Linux Runtime container.
        let mut umu_probe = probe_with_wine_and_proton();
        umu_probe.umu_run = Some(PathBuf::from("/usr/bin/umu-run"));
        let umu_command =
            build_launch_command(&proton_profile, &umu_probe, &paths, Some(home)).unwrap();
        let umu_display = umu_command.display();
        assert!(umu_display.contains(&format!(
            "WINEPREFIX={}",
            paths.prefixes.join("steamified").display()
        )));
        assert!(!umu_display.contains("steamified/pfx"));
        assert!(umu_display.contains("PROTONPATH=/opt/proton/GE-Proton9-20"));
        assert!(umu_display.contains("GAMEID=umu-default"));
        assert!(umu_display.contains("/usr/bin/umu-run"));
        assert!(umu_display.contains(&app.to_string_lossy().to_string()));

        // Known game executables automatically select the right umu GAMEID so
        // ProtonFixes (e.g. Genshin Impact's UMU_USE_STEAM=1) fire automatically.
        let genshin = LaunchProfile::new(
            Path::new("/mnt/extra/Games/Genshin Impact game/GenshinImpact.exe"),
            "proton:GE-Proton9-20",
            "genshin",
        );
        let genshin_cmd = build_launch_command(&genshin, &umu_probe, &paths, Some(home)).unwrap();
        assert!(genshin_cmd.display().contains("GAMEID=umu-genshin"));
        assert_eq!(infer_umu_game_id(Path::new("/x/ZenlessZoneZero.exe")), "umu-zenlesszonezero");
        assert_eq!(infer_umu_game_id(Path::new("/x/HoYoPlay/launcher.exe")), "umu-zenlesszonezero");
        assert_eq!(infer_umu_game_id(Path::new("/x/Endfield.exe")), "umu-endfield");
        assert_eq!(infer_umu_game_id(Path::new("/x/GRYPHLINK/Launcher.exe")), "umu-endfield");
        assert_eq!(infer_umu_game_id(Path::new("/x/nikke_launcher.exe")), "umu-nikke");

        // Disabling use_umu routes Proton directly without umu-run.
        let mut no_umu = proton_profile.clone();
        no_umu.use_umu = false;
        let direct_cmd = build_launch_command(&no_umu, &umu_probe, &paths, Some(home)).unwrap();
        assert!(!direct_cmd.display().contains("umu-run"));
        assert!(direct_cmd.display().contains("waitforexitandrun"));

        // Custom GAMEID, STORE, and UMU_RUNTIME_UPDATE=0 are emitted when configured.
        let mut custom_umu = proton_profile.clone();
        custom_umu.umu_game_id = "umu-12345".to_string();
        custom_umu.store = "egs".to_string();
        custom_umu.umu_runtime_update = false;
        let custom_display = build_launch_command(&custom_umu, &umu_probe, &paths, Some(home))
            .unwrap()
            .display();
        assert!(custom_display.contains("GAMEID=umu-12345"));
        assert!(custom_display.contains("STORE=egs"));
        assert!(custom_display.contains("UMU_RUNTIME_UPDATE=0"));

        let missing_runner = LaunchProfile::new(&app, "wine", "play");
        let mut missing_probe = probe_with_wine_and_proton();
        missing_probe.wine = None;
        assert!(build_launch_command(&missing_runner, &missing_probe, &paths, Some(home)).is_err());
        let bad_prefix = LaunchProfile::new(&app, "wine", "../escape");
        assert!(build_launch_command(&bad_prefix, &probe, &paths, Some(home)).is_err());
    }

    #[test]
    fn mocked_launch_never_spawns_the_runner_binary() {
        let fixture = Fixture::new("mock-launch");
        let paths = fixture.paths();
        let app = fixture.root.join("game.exe");
        fs::write(&app, b"MZ").unwrap();
        let probe = WinProbe {
            wine: Some(PathBuf::from("/definitely/not/installed/wine")),
            ..WinProbe::default()
        };
        let profile = LaunchProfile::new(&app, "wine", "mock");
        let outcome = launch_profile(&profile, &probe, &paths, None, true).unwrap();
        let LaunchOutcome::Mocked { command } = outcome else {
            panic!("mocked launch must not spawn a process");
        };
        assert!(command.contains("/definitely/not/installed/wine"));
        assert!(command.contains("WINEPREFIX="));
    }

    #[test]
    fn shortcut_save_rejects_collisions_and_rolls_back_failed_rename() {
        let fixture = Fixture::new("shortcut-rollback");
        let paths = fixture.paths();
        let home = &fixture.root;
        let mut config = WinConfig::default();
        let game = home.join("GenshinImpact.exe");
        let mut profile = LaunchProfile::new(&game, "wine", "one");
        assert!(save_profile(home, &paths, &mut config, None, profile.clone(), true).is_err());
        fs::write(&game, []).unwrap();
        profile = save_profile(home, &paths, &mut config, None, profile, true).unwrap();
        let old_path = desktop_shortcut_path(home, &profile);
        let original = fs::read(&old_path).unwrap();
        let mut duplicate = profile.clone();
        duplicate.app_path = home.join("game2.exe");
        fs::write(&duplicate.app_path, []).unwrap();
        assert!(save_profile(home, &paths, &mut config, None, duplicate, true).is_err());
        let mut renamed = profile.clone();
        renamed.name = "Renamed".into();
        let new_path = desktop_shortcut_path(home, &renamed);
        let mut bad = fixture.paths();
        bad.config = fixture.root.clone();
        assert!(
            save_profile(
                home,
                &bad,
                &mut config,
                Some(&profile),
                renamed.clone(),
                true
            )
            .is_err()
        );
        assert_eq!(fs::read(&old_path).unwrap(), original);
        assert!(!new_path.exists());
        assert_eq!(config.profile(&game), Some(&profile));
        save_profile(home, &paths, &mut config, Some(&profile), renamed, false).unwrap();
        assert!(new_path.is_file());
        assert!(!old_path.exists());
    }

    #[test]
    fn desktop_shortcut_generation_quotes_paths_and_uses_slug() {
        let fixture = Fixture::new("shortcut");
        let home = fixture.root.join("home");
        let app = fixture.root.join("My Game!.exe");
        let mut profile = LaunchProfile::new(&app, "proton:GE-Proton9-20", "games");
        profile.name = "My Game!".to_string();
        let path = desktop_shortcut_path(&home, &profile);
        assert_eq!(
            path,
            home.join(".local/share/applications/delima-win-my-game.desktop")
        );
        let contents = desktop_shortcut_contents(&profile);
        for needle in [
            "[Desktop Entry]",
            "Type=Application",
            "Name=My Game!",
            "Icon=delima-win",
            "Terminal=false",
            "Categories=System;Utility;",
            "Exec=delima-win ",
        ] {
            assert!(contents.contains(needle), "missing {needle:?} in:\n{contents}");
        }
        assert!(contents.contains("My Game!.exe"));
        let written = write_desktop_shortcut(&home, &profile).unwrap();
        assert_eq!(written, path);
        assert_eq!(fs::read_to_string(&path).unwrap(), contents);

        // Spaces force Exec quoting.
        let spaced = LaunchProfile::new(&fixture.root.join("My Game.exe"), "wine", "my prefix");
        let spaced_exec = desktop_shortcut_contents(&spaced);
        assert!(!spaced_exec.contains("--prefix"));
        assert!(spaced_exec.contains("\"/"));
    }

    #[test]
    fn arguments_round_trip_quotes_and_reject_unclosed_quotes() {
        let parsed = parse_arguments("--fullscreen \"hello world\" 'x y' escaped\\ space").unwrap();
        assert_eq!(
            parsed,
            vec![
                "--fullscreen".to_string(),
                "hello world".to_string(),
                "x y".to_string(),
                "escaped space".to_string(),
            ]
        );
        let formatted = format_arguments(&parsed);
        assert_eq!(parse_arguments(&formatted).unwrap(), parsed);
        assert!(parse_arguments("\"unterminated").is_err());
    }

    #[test]
    fn prefix_names_are_validated_created_and_listed() {
        let fixture = Fixture::new("prefixes");
        let paths = fixture.paths();
        for invalid in ["", ".", "..", "a/b", "a\\b", "bad\0name", "line\nbreak"] {
            assert!(!valid_prefix_name(invalid), "{invalid:?}");
        }
        let created = ensure_prefix(&paths, "game").unwrap();
        assert_eq!(created, paths.prefixes.join("game"));
        assert!(created.is_dir());
        assert_eq!(list_prefixes(&paths), vec!["game".to_string()]);
        let mut config = WinConfig::default();
        let app = fixture.root.join("other.exe");
        let mut profile = LaunchProfile::new(&app, "wine", "work");
        profile.prefix = "work".to_string();
        config.upsert(profile);
        assert_eq!(
            known_prefixes(&paths, &config),
            vec!["game".to_string(), "work".to_string()]
        );
        assert!(ensure_prefix(&paths, "../escape").is_err());
    }

    #[test]
    fn slug_and_app_name_handle_odd_names() {
        assert_eq!(slugify("My Game! 2026"), "my-game-2026");
        assert_eq!(slugify("!!!"), "app");
        assert_eq!(app_name(Path::new("/tmp/Hello.exe")), "Hello");
        assert_eq!(suggested_prefix(Path::new("/tmp/Win App.exe")), "win-app");
        assert!(is_exe_path(Path::new("/tmp/A.EXE")));
        assert!(is_msi_path(Path::new("/tmp/A.msi")));
        assert!(is_supported_windows_app(Path::new("/tmp/A.Msi")));
        assert!(!is_supported_windows_app(Path::new("/tmp/A.zip")));
    }

    #[test]
    fn custom_env_icon_game_and_default_runner_round_trip() {
        let mut config = WinConfig {
            default_runner: Some("proton:GE-Proton10-4".into()),
            profiles: BTreeMap::new(),
        };
        let app = PathBuf::from("/games/silver/SilverPalace.exe");
        let mut profile = LaunchProfile::new(&app, "proton:GE-Proton10-4", "silver");
        profile.name = "Silver Palace".into();
        profile.custom_env = parse_env_vars("WINEDLLOVERRIDES=dinput8=n,b; PROTON_LOG=1").unwrap();
        profile.icon_path = Some(PathBuf::from("/home/u/.local/share/delima-win/icons/silver.png"));
        profile.is_game = true;
        config.upsert(profile.clone());

        let parsed = parse_config(&serialize_config(&config));
        assert_eq!(parsed.default_runner.as_deref(), Some("proton:GE-Proton10-4"));
        let loaded = parsed.profile(&app).expect("profile round-trip");
        assert_eq!(loaded, &profile);

        let desktop = desktop_shortcut_contents(loaded);
        assert!(desktop.contains("Icon=/home/u/.local/share/delima-win/icons/silver.png"));
        assert!(desktop.contains("Categories=Game;"));
        assert_eq!(
            format_env_vars(&loaded.custom_env),
            "WINEDLLOVERRIDES=dinput8=n,b; PROTON_LOG=1"
        );
        assert!(parse_env_vars("BAD_ENTRY").is_err());
        assert!(parse_env_vars("1BAD=value").is_err());
    }

    #[test]
    fn drive_mappings_work_for_proton_and_protect_reserved_letters() {
        let fixture = Fixture::new("drives");
        let paths = fixture.paths();
        let target = fixture.root.join("second-drive");
        fs::create_dir_all(&target).unwrap();
        let prefix_dir = ensure_prefix(&paths, "sp").unwrap();
        fs::create_dir_all(prefix_dir.join("pfx/dosdevices")).unwrap();
        let dos = dosdevices_dir(&paths, "sp").unwrap();
        assert_eq!(dos, prefix_dir.join("pfx/dosdevices"));
        assert_eq!(effective_wineprefix(&paths, "sp").unwrap(), prefix_dir.join("pfx"));
        let wine_dir = ensure_prefix(&paths, "plain-wine").unwrap();
        assert_eq!(effective_wineprefix(&paths, "plain-wine").unwrap(), wine_dir);

        assert!(set_drive_mapping(&paths, "sp", 'C', &target).is_err());
        assert!(set_drive_mapping(&paths, "sp", 'z', &target).is_err());
        assert!(remove_drive_mapping(&paths, "sp", 'c').is_err());
        assert!(set_drive_mapping(&paths, "sp", 'D', &fixture.root.join("missing")).is_err());

        set_drive_mapping(&paths, "sp", 'D', &target).unwrap();
        let list = list_drive_mappings(&paths, "sp");
        assert_eq!(list, vec![('D', target.clone())]);
        assert_eq!(next_free_drive_letter(&list), Some('E'));

        assert!(remove_drive_mapping(&paths, "sp", 'D').unwrap());
        assert!(list_drive_mappings(&paths, "sp").is_empty());
        assert!(target.is_dir(), "removing mapping must never delete target");
        assert!(!remove_drive_mapping(&paths, "sp", 'D').unwrap());
    }

    #[test]
    fn prefix_removal_checks_sharing_and_bounds() {
        let fixture = Fixture::new("rm-prefix");
        let paths = fixture.paths();
        let a = fixture.root.join("a.exe");
        let b = fixture.root.join("b.exe");
        let mut config = WinConfig::default();
        config.upsert(LaunchProfile::new(&a, "wine", "shared"));
        config.upsert(LaunchProfile::new(&b, "wine", "shared"));
        assert!(is_prefix_shared(&config, "shared", &a));
        config.remove(&b);
        assert!(!is_prefix_shared(&config, "shared", &a));

        let dir = ensure_prefix(&paths, "shared").unwrap();
        assert!(dir.is_dir());
        assert!(remove_prefix(&paths, "../escape").is_err());
        assert!(remove_prefix(&paths, "shared").unwrap());
        assert!(!dir.exists());
        assert!(!remove_prefix(&paths, "shared").unwrap());
    }

    #[test]
    fn legacy_six_field_config_line_still_parses() {
        let path = encode_text("/tmp/old.exe");
        let name = encode_text("Old App");
        let runner = encode_text("wine");
        let prefix = encode_text("old");
        let args = encode_text("");
        let text = format!("profile={path}|{name}|{runner}|{prefix}||{args}\n");
        let parsed = parse_config(&text);
        let profile = parsed.profile(Path::new("/tmp/old.exe")).expect("legacy profile");
        assert_eq!(profile.name, "Old App");
        assert!(profile.custom_env.is_empty());
        assert_eq!(profile.icon_path, None);
        assert!(!profile.is_game);
    }
}
