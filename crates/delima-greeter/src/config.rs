//! Shared `greeter.conf` configuration for `delima-greeter` and `delima-settings`.
//!
//! Uses the same `key=value` style and atomic `.tmp` + rename write semantics as
//! `tupai::theme::Appearance`, while keeping login-screen preferences
//! independent (or synced on demand from the desktop theme).

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use gtk::gio::prelude::SettingsExt;
use tupai::{AccentColor, Appearance, ColorScheme, SurfaceMode};

/// Environment variable overriding the user `greeter.conf` path.
pub const CONFIG_ENV: &str = "DELIMA_GREETER_CONFIG";

/// System-wide greeter configuration path read by `greetd` sessions.
pub const SYSTEM_CONFIG_PATH: &str = "/etc/delima/greeter.conf";

/// System-wide desktop appearance fallback when `/etc/delima/greeter.conf` is absent.
pub const SYSTEM_APPEARANCE_PATH: &str = "/etc/delima/appearance.conf";

/// Prefix of the system-readable wallpaper staged for the greeter user.
pub const SYSTEM_WALLPAPER_PREFIX: &str = "/etc/delima/greeter-wallpaper";

/// Image extensions preserved when staging a wallpaper system-wide.
pub const SYSTEM_WALLPAPER_EXTENSIONS: [&str; 5] = ["jpg", "jpeg", "png", "webp", "avif"];

/// Configuration for `delima-greeter`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GreeterConfig {
    /// Light, dark, or system palette.
    pub color_scheme: ColorScheme,
    /// Chrome surface treatment (`transparent`, `solid`).
    pub surface_mode: SurfaceMode,
    /// Accent color (`#RRGGBB`).
    pub accent: AccentColor,
    /// Material-style tinted neutral surfaces derived from `accent`.
    pub tinted_surfaces: bool,
    /// Optional wallpaper path behind the login card.
    pub wallpaper: Option<PathBuf>,
    /// Optional dedicated lock-screen wallpaper path.
    pub lock_wallpaper: Option<PathBuf>,
    /// Whether the top bar clock uses 24-hour (`%H:%M`) formatting.
    pub clock_24h: bool,
    /// Preferred session `.desktop` filename or session display name.
    pub default_session: Option<String>,
    /// Pre-selected username.
    pub last_user: Option<String>,
}

impl Default for GreeterConfig {
    fn default() -> Self {
        Self {
            color_scheme: ColorScheme::Dark,
            surface_mode: SurfaceMode::Transparent,
            accent: AccentColor::DELIMA,
            tinted_surfaces: true,
            wallpaper: None,
            lock_wallpaper: None,
            clock_24h: false,
            default_session: None,
            last_user: None,
        }
    }
}

impl GreeterConfig {
    /// Parses `greeter.conf` key/value text, retaining defaults for missing or
    /// unrecognized entries.
    #[must_use]
    pub fn parse(text: &str) -> Self {
        let mut config = Self::default();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let value = value.trim();
            match key.trim() {
                "color_scheme" | "color-scheme" => {
                    if let Some(scheme) = ColorScheme::parse(value) {
                        config.color_scheme = scheme;
                    }
                }
                "surface_mode" | "surface-mode" => {
                    if let Some(mode) = SurfaceMode::parse(value) {
                        config.surface_mode = mode;
                    }
                }
                "accent" => {
                    if let Some(accent) = AccentColor::from_hex(value) {
                        config.accent = accent;
                    }
                }
                "tinted_surfaces" | "tinted-surfaces" => {
                    if let Some(enabled) = parse_bool(value) {
                        config.tinted_surfaces = enabled;
                    }
                }
                "wallpaper" => {
                    config.wallpaper = if value.is_empty() {
                        None
                    } else {
                        Some(PathBuf::from(value))
                    };
                }
                "lock_wallpaper" | "lock-wallpaper" => {
                    config.lock_wallpaper = if value.is_empty() {
                        None
                    } else {
                        Some(PathBuf::from(value))
                    };
                }
                "clock_24h" | "clock-24h" => {
                    if let Some(enabled) = parse_bool(value) {
                        config.clock_24h = enabled;
                    }
                }
                "default_session" | "default-session" => {
                    config.default_session = if value.is_empty() {
                        None
                    } else {
                        Some(value.to_string())
                    };
                }
                "last_user" | "last-user" => {
                    config.last_user = if value.is_empty() {
                        None
                    } else {
                        Some(value.to_string())
                    };
                }
                _ => {}
            }
        }
        config
    }

    /// Serializes this configuration into `greeter.conf` format.
    #[must_use]
    pub fn to_config(&self) -> String {
        format!(
            "color_scheme={}\nsurface_mode={}\naccent={}\ntinted_surfaces={}\nwallpaper={}\n\
             lock_wallpaper={}\nclock_24h={}\ndefault_session={}\nlast_user={}\n",
            self.color_scheme.as_str(),
            self.surface_mode.as_str(),
            self.accent.to_hex(),
            self.tinted_surfaces,
            self.wallpaper
                .as_deref()
                .map(|path| path.to_string_lossy().into_owned())
                .unwrap_or_default(),
            self.lock_wallpaper
                .as_deref()
                .map(|path| path.to_string_lossy().into_owned())
                .unwrap_or_default(),
            self.clock_24h,
            self.default_session.as_deref().unwrap_or_default(),
            self.last_user.as_deref().unwrap_or_default(),
        )
    }

    /// Copies desktop theme fields from a [`tupai::Appearance`] while keeping
    /// greeter-specific `default_session` and `last_user` intact.
    pub fn sync_from_appearance(&mut self, appearance: &Appearance) {
        self.color_scheme = appearance.color_scheme;
        self.surface_mode = appearance.surface_mode;
        self.accent = appearance.accent;
        self.tinted_surfaces = appearance.tinted_surfaces;
        self.wallpaper = appearance.wallpaper.clone();
        self.clock_24h = appearance.clock_24h;
    }

    /// Resolves the wallpaper the greeter can actually read.
    ///
    /// A configured wallpaper inside a private home directory is unreadable to
    /// the `greeter` user; in that case fall back to the first readable staged
    /// copy under `/etc/delima/greeter-wallpaper.<ext>`.
    #[must_use]
    pub fn effective_wallpaper(&self) -> Option<PathBuf> {
        resolve_wallpaper_with_fallbacks(
            self.wallpaper.as_deref(),
            None,
            &system_wallpaper_candidates(),
        )
    }

    /// Builds a [`tupai::Appearance`] configured to paint this greeter's
    /// Tupai palette.
    #[must_use]
    pub fn to_appearance(&self) -> Appearance {
        Appearance {
            accent: self.accent,
            surface_mode: self.surface_mode,
            color_scheme: self.color_scheme,
            tinted_surfaces: self.tinted_surfaces,
            wallpaper: self.wallpaper.clone(),
            clock_24h: self.clock_24h,
            ..Appearance::default()
        }
    }
}

/// Resolves an effective light/dark scheme for login and lock surfaces.
///
/// `ColorScheme::Light` and `ColorScheme::Dark` are returned unchanged.
/// `ColorScheme::System` honors an explicit `GTK_THEME` light/dark hint,
/// then an explicit `org.gnome.desktop.interface color-scheme` GSettings
/// value, and otherwise defaults to [`ColorScheme::Dark`] so login and lock
/// surfaces stay consistent even when the greeter user has no desktop schema.
#[must_use]
pub fn resolve_color_scheme(scheme: ColorScheme) -> ColorScheme {
    let gtk_theme = std::env::var("GTK_THEME").ok();
    let gsettings = gsettings_color_scheme();
    resolve_color_scheme_with(scheme, gtk_theme.as_deref(), gsettings)
}

fn resolve_color_scheme_with(
    scheme: ColorScheme,
    gtk_theme: Option<&str>,
    gsettings: Option<ColorScheme>,
) -> ColorScheme {
    match scheme {
        ColorScheme::Light | ColorScheme::Dark => scheme,
        ColorScheme::System => gtk_theme
            .and_then(parse_gtk_theme_scheme)
            .or(gsettings)
            .unwrap_or(ColorScheme::Dark),
    }
}

fn parse_gtk_theme_scheme(theme: &str) -> Option<ColorScheme> {
    let lower = theme.trim().to_ascii_lowercase();
    if lower.contains("light") {
        Some(ColorScheme::Light)
    } else if lower.contains("dark") {
        Some(ColorScheme::Dark)
    } else {
        None
    }
}

fn gsettings_color_scheme() -> Option<ColorScheme> {
    let schema =
        gtk::gio::SettingsSchemaSource::default()?.lookup("org.gnome.desktop.interface", true)?;
    if !schema.has_key("color-scheme") {
        return None;
    }
    let value = gtk::gio::Settings::new("org.gnome.desktop.interface").string("color-scheme");
    match value.as_str() {
        "prefer-dark" => Some(ColorScheme::Dark),
        "prefer-light" => Some(ColorScheme::Light),
        _ => None,
    }
}

fn parse_bool(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "on" | "yes" => Some(true),
        "false" | "0" | "off" | "no" => Some(false),
        _ => None,
    }
}

/// User-level `greeter.conf` path (`$DELIMA_GREETER_CONFIG`, or
/// `$XDG_CONFIG_HOME/delima/greeter.conf`, or `~/.config/delima/greeter.conf`).
#[must_use]
pub fn user_config_path() -> PathBuf {
    if let Some(path) = std::env::var_os(CONFIG_ENV)
        && !path.is_empty()
    {
        return PathBuf::from(path);
    }
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("delima").join("greeter.conf")
}

/// Resolves the config path to read at greeter startup:
/// `--config` -> `$DELIMA_GREETER_CONFIG` -> `$XDG_CONFIG_HOME/delima/greeter.conf`
/// -> `/etc/delima/greeter.conf` -> defaults (`None`).
#[must_use]
pub fn resolve_load_path(explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(path) = explicit {
        return Some(path.to_path_buf());
    }
    if let Some(path) = std::env::var_os(CONFIG_ENV)
        && !path.is_empty()
    {
        return Some(PathBuf::from(path));
    }
    let user = user_config_path();
    if user.is_file() {
        return Some(user);
    }
    let system = Path::new(SYSTEM_CONFIG_PATH);
    if system.is_file() {
        return Some(system.to_path_buf());
    }
    None
}

/// Loads `greeter.conf` from `path`, falling back to defaults if unreadable.
#[must_use]
pub fn load(path: &Path) -> GreeterConfig {
    fs::read_to_string(path)
        .map(|text| GreeterConfig::parse(&text))
        .unwrap_or_default()
}

/// Candidate system-readable staged wallpaper paths in fallback order.
#[must_use]
pub fn system_wallpaper_candidates() -> Vec<PathBuf> {
    SYSTEM_WALLPAPER_EXTENSIONS
        .iter()
        .map(|extension| PathBuf::from(format!("{SYSTEM_WALLPAPER_PREFIX}.{extension}")))
        .collect()
}

/// Maps a source wallpaper to `/etc/delima/greeter-wallpaper.<ext>`, preserving
/// one of the supported image extensions.
#[must_use]
pub fn system_wallpaper_path(source: &Path) -> Option<PathBuf> {
    let extension = source.extension()?.to_str()?.to_ascii_lowercase();
    SYSTEM_WALLPAPER_EXTENSIONS
        .iter()
        .any(|supported| *supported == extension)
        .then(|| PathBuf::from(format!("{SYSTEM_WALLPAPER_PREFIX}.{extension}")))
}

fn is_readable_wallpaper(path: &Path) -> bool {
    let Ok(metadata) = fs::metadata(path) else {
        return false;
    };
    metadata.is_file() && metadata.permissions().mode() & 0o444 != 0 && fs::File::open(path).is_ok()
}

/// Resolves the effective wallpaper for a login/lock surface:
/// a readable configured wallpaper wins; otherwise a readable staged
/// `/etc/delima/greeter-wallpaper.*` copy, then a readable desktop
/// `appearance.conf` wallpaper. `None` means the built-in gradient.
fn resolve_wallpaper_with_fallbacks(
    configured: Option<&Path>,
    appearance: Option<&Path>,
    candidates: &[PathBuf],
) -> Option<PathBuf> {
    if let Some(path) = configured
        && is_readable_wallpaper(path)
    {
        return Some(path.to_path_buf());
    }
    if let Some(path) = candidates
        .iter()
        .find(|candidate| is_readable_wallpaper(candidate))
    {
        return Some(path.clone());
    }
    if let Some(path) = appearance
        && is_readable_wallpaper(path)
    {
        return Some(path.to_path_buf());
    }
    None
}

fn appearance_wallpaper_at(path: &Path) -> Option<PathBuf> {
    let text = fs::read_to_string(path).ok()?;
    Appearance::parse(&text).wallpaper
}

/// Resolves the lock-screen wallpaper in priority order:
/// dedicated `lock_wallpaper`, desktop/appearance wallpaper, then the
/// greeter's staged wallpaper, else `None` (Tupai gradient).
#[must_use]
pub fn resolve_lock_wallpaper(
    lock_wallpaper: Option<&Path>,
    appearance_wallpaper: Option<&Path>,
    greeter_wallpaper: Option<&Path>,
    system_candidates: &[PathBuf],
) -> Option<PathBuf> {
    for candidate in [lock_wallpaper, appearance_wallpaper, greeter_wallpaper]
        .into_iter()
        .flatten()
    {
        if is_readable_wallpaper(candidate) {
            return Some(candidate.to_path_buf());
        }
    }
    if greeter_wallpaper.is_some() || appearance_wallpaper.is_some() {
        return system_candidates
            .iter()
            .find(|candidate| is_readable_wallpaper(candidate))
            .cloned();
    }
    None
}

/// Loads the lock-screen wallpaper for a user session from the effective
/// `greeter.conf` (`lock_wallpaper`) and the desktop `appearance.conf`.
#[must_use]
pub fn load_lock_wallpaper(explicit_config: Option<&Path>) -> Option<PathBuf> {
    let greeter = load_effective(explicit_config);
    let appearance = tupai::load_appearance(&tupai::appearance_path());
    resolve_lock_wallpaper(
        greeter.lock_wallpaper.as_deref(),
        appearance.wallpaper.as_deref(),
        greeter.wallpaper.as_deref(),
        &system_wallpaper_candidates(),
    )
}

/// Loads the effective `greeter.conf` following the documented lookup chain:
/// `--config` -> `$DELIMA_GREETER_CONFIG` -> user `greeter.conf` ->
/// `/etc/delima/greeter.conf` -> `/etc/delima/appearance.conf` -> defaults.
#[must_use]
pub fn load_effective(explicit: Option<&Path>) -> GreeterConfig {
    let env_override = std::env::var_os(CONFIG_ENV)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    let user = user_config_path();
    let candidates = system_wallpaper_candidates();
    let mut appearance_paths = vec![PathBuf::from(SYSTEM_APPEARANCE_PATH)];
    let user_appearance = tupai::appearance_path();
    if user_appearance != PathBuf::from(SYSTEM_APPEARANCE_PATH) {
        appearance_paths.push(user_appearance);
    }
    load_effective_from_with_sources(
        explicit,
        env_override.as_deref(),
        Some(user.as_path()),
        Path::new(SYSTEM_CONFIG_PATH),
        &appearance_paths,
        &candidates,
    )
}

#[cfg(test)]
fn load_effective_from_with_wallpapers(
    explicit: Option<&Path>,
    env_override: Option<&Path>,
    user_path: Option<&Path>,
    system_greeter: &Path,
    system_appearance: &Path,
    system_wallpapers: &[PathBuf],
) -> GreeterConfig {
    load_effective_from_with_sources(
        explicit,
        env_override,
        user_path,
        system_greeter,
        &[system_appearance.to_path_buf()],
        system_wallpapers,
    )
}

fn load_effective_from_with_sources(
    explicit: Option<&Path>,
    env_override: Option<&Path>,
    user_path: Option<&Path>,
    system_greeter: &Path,
    appearance_paths: &[PathBuf],
    system_wallpapers: &[PathBuf],
) -> GreeterConfig {
    let (config, configured_wallpaper) = if let Some(path) = explicit {
        let config = load(path);
        let configured = config.wallpaper.clone();
        (config, configured)
    } else if let Some(path) = env_override {
        let config = load(path);
        let configured = config.wallpaper.clone();
        (config, configured)
    } else if let Some(user) = user_path
        && let Ok(text) = fs::read_to_string(user)
    {
        let config = GreeterConfig::parse(&text);
        let configured = config.wallpaper.clone();
        (config, configured)
    } else if let Ok(text) = fs::read_to_string(system_greeter) {
        let config = GreeterConfig::parse(&text);
        let configured = config.wallpaper.clone();
        (config, configured)
    } else if let Some(text) = appearance_paths
        .iter()
        .find_map(|path| fs::read_to_string(path).ok())
    {
        let mut config = GreeterConfig::default();
        config.sync_from_appearance(&Appearance::parse(&text));
        // Wallpaper from appearance.conf is a fallback, so a staged
        // `/etc/delima/greeter-wallpaper.*` copy still takes precedence.
        (config, None)
    } else {
        (GreeterConfig::default(), None)
    };
    let appearance_wallpaper = appearance_paths
        .iter()
        .find_map(|path| appearance_wallpaper_at(path));
    let resolved = resolve_wallpaper_with_fallbacks(
        configured_wallpaper.as_deref(),
        appearance_wallpaper.as_deref(),
        system_wallpapers,
    );
    GreeterConfig {
        wallpaper: resolved,
        ..config
    }
}

/// Atomically writes `config` to `path` via a unique `.tmp` sibling and rename.
pub fn save_atomic(path: &Path, config: &GreeterConfig) -> std::io::Result<()> {
    static SERIAL: AtomicU64 = AtomicU64::new(0);
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let serial = SERIAL.fetch_add(1, Ordering::Relaxed);
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "greeter.conf".into());
    let temp = path.with_file_name(format!(".{name}.{}.{serial}.tmp", std::process::id()));
    {
        let mut file = fs::File::create(&temp)?;
        file.write_all(config.to_config().as_bytes())?;
        file.sync_all()?;
    }
    fs::rename(&temp, path)?;
    Ok(())
}

/// Change the shared primary without replacing an independent login override.
pub fn set_desktop_wallpaper(
    theme: &tupai::ThemeManager,
    path: Option<PathBuf>,
) -> Result<bool, String> {
    let previous = theme.wallpaper();
    theme.set_wallpaper(path.clone());
    update_greeter_wallpaper_at(
        &user_config_path(),
        previous.as_deref(),
        path.as_deref(),
        false,
    )
}

/// Returns false when the user has chosen a different login wallpaper.
pub fn update_greeter_wallpaper_at(
    config_path: &Path,
    previous_desktop: Option<&Path>,
    new_desktop: Option<&Path>,
    force: bool,
) -> Result<bool, String> {
    let mut config = load(config_path);
    if !force
        && config
            .wallpaper
            .as_deref()
            .is_some_and(|current| Some(current) != previous_desktop)
    {
        return Ok(false);
    }
    config.wallpaper = new_desktop.map(Path::to_path_buf);
    save_atomic(config_path, &config)
        .map_err(|error| format!("could not save {} ({error})", config_path.display()))?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch_path(name: &str) -> PathBuf {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        std::env::temp_dir().join(format!(
            "delima-greeter-config-{name}-{}-{unique}.conf",
            std::process::id()
        ))
    }

    #[test]
    fn roundtrip_and_sync_from_appearance() {
        let mut config = GreeterConfig {
            color_scheme: ColorScheme::Light,
            surface_mode: SurfaceMode::Transparent,
            accent: AccentColor::DELIMA,
            tinted_surfaces: true,
            wallpaper: Some(PathBuf::from("/usr/share/backgrounds/delima.png")),
            lock_wallpaper: Some(PathBuf::from("/usr/share/backgrounds/lock.png")),
            clock_24h: true,
            default_session: Some("delima.desktop".to_string()),
            last_user: Some("alice".to_string()),
        };

        let text = config.to_config();
        let parsed = GreeterConfig::parse(&text);
        assert_eq!(parsed, config);

        let appearance = Appearance {
            color_scheme: ColorScheme::Dark,
            surface_mode: SurfaceMode::Solid,
            accent: AccentColor::EMERALD,
            tinted_surfaces: false,
            wallpaper: None,
            clock_24h: false,
            ..Appearance::default()
        };
        config.sync_from_appearance(&appearance);
        assert_eq!(config.color_scheme, ColorScheme::Dark);
        assert_eq!(config.surface_mode, SurfaceMode::Solid);
        assert_eq!(config.accent, AccentColor::EMERALD);
        assert!(!config.tinted_surfaces);
        assert_eq!(config.wallpaper, None);
        assert_eq!(
            config.lock_wallpaper.as_deref(),
            Some(Path::new("/usr/share/backgrounds/lock.png"))
        );
        assert!(!config.clock_24h);
        // Session & user remain preserved across theme sync.
        assert_eq!(config.default_session.as_deref(), Some("delima.desktop"));
        assert_eq!(config.last_user.as_deref(), Some("alice"));
    }

    #[test]
    fn atomic_save_and_load_work() {
        let path = scratch_path("atomic");
        let config = GreeterConfig {
            color_scheme: ColorScheme::System,
            surface_mode: SurfaceMode::Transparent,
            accent: AccentColor::VIOLET,
            tinted_surfaces: true,
            wallpaper: Some(PathBuf::from("/tmp/wall.jpg")),
            lock_wallpaper: Some(PathBuf::from("/tmp/lock.jpg")),
            clock_24h: true,
            default_session: Some("DELIMA".to_string()),
            last_user: Some("bob".to_string()),
        };

        save_atomic(&path, &config).expect("save greeter.conf");
        let loaded = load(&path);
        assert_eq!(loaded, config);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn parse_handles_comments_and_unknown_keys() {
        let raw = "\
# comment
color-scheme = light
surface-mode = solid
accent = #10b981
unknown_key = ignored
wallpaper =
last_user =
";
        let parsed = GreeterConfig::parse(raw);
        assert_eq!(parsed.color_scheme, ColorScheme::Light);
        assert_eq!(parsed.surface_mode, SurfaceMode::Solid);
        assert_eq!(parsed.accent, AccentColor::EMERALD);
        assert_eq!(parsed.wallpaper, None);
        assert_eq!(parsed.lock_wallpaper, None);
        assert_eq!(parsed.last_user, None);
    }

    #[test]
    fn lock_wallpaper_priority_prefers_dedicated_then_desktop_then_system() {
        let dir = scratch_path("lock-wallpaper-priority");
        fs::create_dir_all(&dir).unwrap();
        let lock = dir.join("lock.png");
        let desktop = dir.join("desktop.png");
        let staged = dir.join("staged.png");
        for path in [&lock, &desktop, &staged] {
            fs::write(path, b"image").unwrap();
        }
        let missing = dir.join("missing.png");
        let candidates = vec![staged.clone()];

        assert_eq!(
            resolve_lock_wallpaper(Some(&lock), Some(&desktop), Some(&missing), &candidates),
            Some(lock.clone())
        );
        assert_eq!(
            resolve_lock_wallpaper(Some(&missing), Some(&desktop), Some(&missing), &candidates),
            Some(desktop.clone())
        );
        assert_eq!(
            resolve_lock_wallpaper(Some(&missing), None, Some(&missing), &candidates),
            Some(staged.clone())
        );
        assert_eq!(resolve_lock_wallpaper(None, None, None, &candidates), None);
        assert_eq!(
            GreeterConfig::parse("lock-wallpaper=/tmp/custom-lock.png").lock_wallpaper,
            Some(PathBuf::from("/tmp/custom-lock.png"))
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn default_uses_flagship_dark_delima_appearance() {
        let cfg = GreeterConfig::default();
        assert_eq!(cfg.color_scheme, ColorScheme::Dark);
        assert_eq!(cfg.surface_mode, SurfaceMode::Transparent);
        assert_eq!(cfg.accent, AccentColor::DELIMA);
        assert!(cfg.tinted_surfaces);
    }

    #[test]
    fn system_color_scheme_honors_explicit_hints_then_defaults_dark() {
        assert_eq!(
            resolve_color_scheme_with(
                ColorScheme::Light,
                Some("Adwaita:dark"),
                Some(ColorScheme::Dark)
            ),
            ColorScheme::Light
        );
        assert_eq!(
            resolve_color_scheme_with(
                ColorScheme::Dark,
                Some("Adwaita:light"),
                Some(ColorScheme::Light)
            ),
            ColorScheme::Dark
        );
        assert_eq!(
            resolve_color_scheme_with(
                ColorScheme::System,
                Some("Adwaita:light"),
                Some(ColorScheme::Dark)
            ),
            ColorScheme::Light
        );
        assert_eq!(
            resolve_color_scheme_with(
                ColorScheme::System,
                Some("Adwaita:dark"),
                Some(ColorScheme::Light)
            ),
            ColorScheme::Dark
        );
        assert_eq!(
            resolve_color_scheme_with(
                ColorScheme::System,
                Some("Adwaita"),
                Some(ColorScheme::Light)
            ),
            ColorScheme::Light
        );
        assert_eq!(
            resolve_color_scheme_with(ColorScheme::System, None, Some(ColorScheme::Light)),
            ColorScheme::Light
        );
        assert_eq!(
            resolve_color_scheme_with(ColorScheme::System, None, Some(ColorScheme::Dark)),
            ColorScheme::Dark
        );
        assert_eq!(
            resolve_color_scheme_with(ColorScheme::System, None, None),
            ColorScheme::Dark
        );
    }

    #[test]
    fn load_effective_falls_back_to_system_appearance_and_tolerates_missing_user_dir() {
        let dir = scratch_path("fallback-dir");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let missing_user = dir.join("unreadable-home").join("greeter.conf");
        let missing_sys_greeter = dir.join("etc-greeter.conf");
        let sys_appearance = dir.join("etc-appearance.conf");
        fs::write(
            &sys_appearance,
            "color_scheme=light\nsurface_mode=solid\naccent=#2f6bed\ntinted_surfaces=false\nclock_24h=true\n",
        )
        .unwrap();

        let loaded = load_effective_from_with_wallpapers(
            None,
            None,
            Some(&missing_user),
            &missing_sys_greeter,
            &sys_appearance,
            &[],
        );
        assert_eq!(loaded.color_scheme, ColorScheme::Light);
        assert_eq!(loaded.surface_mode, SurfaceMode::Solid);
        assert_eq!(loaded.accent, AccentColor::OCEAN);
        assert!(!loaded.tinted_surfaces);
        assert!(loaded.clock_24h);

        // Removing system appearance falls back to flagship GreeterConfig::default().
        fs::remove_file(&sys_appearance).unwrap();
        let fallback = load_effective_from_with_wallpapers(
            None,
            None,
            Some(&missing_user),
            &missing_sys_greeter,
            &sys_appearance,
            &[],
        );
        assert_eq!(fallback, GreeterConfig::default());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn system_wallpaper_paths_preserve_supported_extensions() {
        assert_eq!(
            system_wallpaper_path(Path::new("/home/alice/wall.JPG")),
            Some(PathBuf::from("/etc/delima/greeter-wallpaper.jpg"))
        );
        assert_eq!(
            system_wallpaper_path(Path::new("/home/alice/wall.jpeg")),
            Some(PathBuf::from("/etc/delima/greeter-wallpaper.jpeg"))
        );
        assert_eq!(
            system_wallpaper_path(Path::new("/home/alice/wall.png")),
            Some(PathBuf::from("/etc/delima/greeter-wallpaper.png"))
        );
        assert_eq!(
            system_wallpaper_path(Path::new("/home/alice/wall.webp")),
            Some(PathBuf::from("/etc/delima/greeter-wallpaper.webp"))
        );
        assert_eq!(
            system_wallpaper_path(Path::new("/home/alice/wall.avif")),
            Some(PathBuf::from("/etc/delima/greeter-wallpaper.avif"))
        );
        assert_eq!(
            system_wallpaper_path(Path::new("/home/alice/wall.bmp")),
            None
        );
        assert_eq!(system_wallpaper_path(Path::new("/home/alice/wall")), None);
    }

    #[test]
    fn missing_configured_wallpaper_falls_back_to_readable_system_copy() {
        let dir = scratch_path("wallpaper-fallback-dir");
        fs::create_dir_all(&dir).unwrap();
        let user = dir.join("greeter.conf");
        let missing_home_wallpaper = dir.join("missing-home-wallpaper.png");
        fs::write(
            &user,
            format!(
                "color_scheme=light\nwallpaper={}\n",
                missing_home_wallpaper.display()
            ),
        )
        .unwrap();
        let system_greeter = dir.join("etc-greeter.conf");
        let system_appearance = dir.join("etc-appearance.conf");
        let unreadable_candidate = dir.join("greeter-wallpaper.jpg");
        let readable_candidate = dir.join("greeter-wallpaper.png");
        fs::write(&readable_candidate, b"image-bytes").unwrap();

        let loaded = load_effective_from_with_wallpapers(
            None,
            None,
            Some(&user),
            &system_greeter,
            &system_appearance,
            &[unreadable_candidate, readable_candidate.clone()],
        );
        assert_eq!(loaded.wallpaper, Some(readable_candidate));
        assert_eq!(loaded.color_scheme, ColorScheme::Light);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn readable_configured_wallpaper_is_kept_and_none_falls_back_to_system_copy() {
        let dir = scratch_path("wallpaper-readable-dir");
        fs::create_dir_all(&dir).unwrap();
        let configured = dir.join("wallpaper.png");
        let system_candidate = dir.join("greeter-wallpaper.png");
        fs::write(&configured, b"configured").unwrap();
        fs::write(&system_candidate, b"system").unwrap();

        let user = dir.join("greeter.conf");
        fs::write(&user, format!("wallpaper={}\n", configured.display())).unwrap();
        let loaded = load_effective_from_with_wallpapers(
            None,
            None,
            Some(&user),
            &dir.join("missing-system.conf"),
            &dir.join("missing-appearance.conf"),
            std::slice::from_ref(&system_candidate),
        );
        assert_eq!(loaded.wallpaper, Some(configured));

        // Even an explicit empty wallpaper falls back to a readable staged
        // copy or shared desktop wallpaper so greetd and lock stay in sync.
        let gradient_user = dir.join("gradient.conf");
        fs::write(&gradient_user, "wallpaper=\ncolor_scheme=dark\n").unwrap();
        let gradient = load_effective_from_with_wallpapers(
            None,
            None,
            Some(&gradient_user),
            &dir.join("missing-system.conf"),
            &dir.join("missing-appearance.conf"),
            std::slice::from_ref(&system_candidate),
        );
        assert_eq!(gradient.wallpaper, Some(system_candidate.clone()));

        // Without any staged candidate and no readable appearance wallpaper,
        // the built-in gradient remains.
        let no_files = load_effective_from_with_wallpapers(
            None,
            None,
            Some(&gradient_user),
            &dir.join("missing-system.conf"),
            &dir.join("missing-appearance.conf"),
            &[],
        );
        assert_eq!(no_files.wallpaper, None);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_or_unreadable_config_falls_back_to_appearance_and_staged_wallpapers() {
        let dir = scratch_path("wallpaper-appearance-dir");
        fs::create_dir_all(&dir).unwrap();
        let user = dir.join("greeter.conf");
        let private_home_wallpaper = dir.join("private-home.png");
        fs::write(
            &user,
            format!(
                "color_scheme=light\nwallpaper={}\n",
                private_home_wallpaper.display()
            ),
        )
        .unwrap();

        let appearance_wallpaper = dir.join("desktop-wallpaper.png");
        fs::write(&appearance_wallpaper, b"appearance-image").unwrap();
        let appearance = dir.join("appearance.conf");
        fs::write(
            &appearance,
            format!(
                "color_scheme=dark\nwallpaper={}\n",
                appearance_wallpaper.display()
            ),
        )
        .unwrap();
        let missing_system_greeter = dir.join("missing-greeter.conf");

        // Missing/unreadable greeter wallpaper falls back to readable
        // appearance.conf wallpaper even when greeter.conf is absent.
        let from_appearance = load_effective_from_with_wallpapers(
            None,
            None,
            Some(&user),
            &missing_system_greeter,
            &appearance,
            &[],
        );
        assert_eq!(
            from_appearance.wallpaper,
            Some(appearance_wallpaper.clone())
        );

        // Missing system greeter/user config also uses appearance.conf.
        let missing_user = dir.join("missing-home").join("greeter.conf");
        let from_appearance_chain = load_effective_from_with_wallpapers(
            None,
            None,
            Some(&missing_user),
            &missing_system_greeter,
            &appearance,
            &[],
        );
        assert_eq!(
            from_appearance_chain.wallpaper,
            Some(appearance_wallpaper.clone())
        );

        // A readable staged greeter copy is preferred over appearance.conf.
        let staged = dir.join("greeter-wallpaper.png");
        fs::write(&staged, b"staged").unwrap();
        let preferred = load_effective_from_with_wallpapers(
            None,
            None,
            Some(&missing_user),
            &missing_system_greeter,
            &appearance,
            std::slice::from_ref(&staged),
        );
        assert_eq!(preferred.wallpaper, Some(staged));

        // An unreadable appearance wallpaper is skipped.
        fs::set_permissions(
            &appearance_wallpaper,
            std::fs::Permissions::from_mode(0o000),
        )
        .unwrap();
        let skipped = load_effective_from_with_wallpapers(
            None,
            None,
            Some(&missing_user),
            &missing_system_greeter,
            &appearance,
            &[],
        );
        assert_eq!(skipped.wallpaper, None);
        fs::set_permissions(
            &appearance_wallpaper,
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();

        let _ = fs::remove_dir_all(&dir);
    }
}
