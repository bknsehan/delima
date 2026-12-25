//! Wine, Proton and Winetricks probes and command builders for `delima-win`.
//!
//! Everything here is pure: probes take an explicit `PATH` and Proton root
//! list, parsers return plain data, and every mutation is a [`Command`] the
//! caller runs through its own event loop. Command builders honour
//! [`crate::mock`] and never report a command for a tool that is not installed.

use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use crate::session_lock::executable_on_path;
use crate::{Command, mock, tool_available};

/// Application data directory under `$XDG_DATA_HOME`.
pub const APP_DIR: &str = "delima-win";
/// Prefix registry directory inside the application data directory.
pub const PREFIXES_DIR: &str = "prefixes";
/// Settings file inside the application data directory.
pub const CONFIG_FILE: &str = "config.conf";

/// Steam and third-party launcher directories searched for Proton builds under
/// `$HOME`, followed by the system-wide Steam directory.
#[must_use]
pub fn default_proton_roots(home: Option<&Path>) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(home) = home {
        roots.push(home.join(".steam/root/compatibilitytools.d"));
        roots.push(home.join(".local/share/Steam/compatibilitytools.d"));
        roots.push(home.join(".local/share/delima-win/runners"));
        roots.push(home.join(".var/app/io.github.frostlinuxdev.Nadare/data/nadare/runners"));
        roots.push(home.join(".local/share/lutris/runners/proton"));
        roots.push(home.join(".config/heroic/tools/proton"));
    }
    roots.push(PathBuf::from("/usr/share/steam/compatibilitytools.d"));
    roots
}

/// One installed Proton build discovered in a `compatibilitytools.d` root.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProtonBuild {
    /// Directory name inside `compatibilitytools.d`.
    pub name: String,
    /// Build directory that contains the `proton` launcher script.
    pub path: PathBuf,
}

impl ProtonBuild {
    /// Path to the launcher script inside the build directory.
    #[must_use]
    pub fn launcher(&self) -> PathBuf {
        let lower = self.path.join("proton");
        if lower.is_file() {
            lower
        } else {
            self.path.join("Proton")
        }
    }
}

/// Environment probe result for the Windows compatibility stack.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct WinProbe {
    /// `wine` binary resolved on `PATH`.
    pub wine: Option<PathBuf>,
    /// `wine64` binary resolved on `PATH`.
    pub wine64: Option<PathBuf>,
    /// `winetricks` script resolved on `PATH`.
    pub winetricks: Option<PathBuf>,
    /// `protontricks` binary resolved on `PATH`.
    pub protontricks: Option<PathBuf>,
    /// `umu-run` launcher resolved on `PATH` (Steam Linux Runtime container for Proton).
    pub umu_run: Option<PathBuf>,
    /// Proton builds found in the searched compatibility-tools roots.
    pub proton_builds: Vec<ProtonBuild>,
}

impl WinProbe {
    /// Whether at least one Wine binary is installed.
    #[must_use]
    pub fn has_wine(&self) -> bool {
        self.wine.is_some() || self.wine64.is_some()
    }

    /// Whether any Proton build is installed.
    #[must_use]
    pub fn has_proton(&self) -> bool {
        !self.proton_builds.is_empty()
    }
}

fn find_on_path(name: &str, path: Option<&OsStr>) -> Option<PathBuf> {
    let path = path?;
    std::env::split_paths(path)
        .find(|dir| executable_on_path(name, Some(dir.as_os_str())))
        .map(|dir| dir.join(name))
}

fn proton_root_entries(root: &Path) -> Vec<ProtonBuild> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut builds: Vec<ProtonBuild> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let path = entry.path();
            let is_build = path.join("proton").is_file() || path.join("Proton").is_file();
            if !is_build {
                return None;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            Some(ProtonBuild { name, path })
        })
        .collect();
    builds.sort_by(|left, right| left.name.cmp(&right.name).then(left.path.cmp(&right.path)));
    builds
}

/// Probes `wine`, `wine64`, `winetricks`, `protontricks` on an explicit `PATH`
/// and Proton builds in the given `compatibilitytools.d` roots.
#[must_use]
pub fn probe_with(path: Option<&OsStr>, proton_roots: &[PathBuf]) -> WinProbe {
    let mut proton_builds = Vec::new();
    let mut seen_names = BTreeSet::new();
    for root in proton_roots {
        for build in proton_root_entries(root) {
            if seen_names.insert(build.name.clone()) {
                proton_builds.push(build);
            }
        }
    }
    WinProbe {
        wine: find_on_path("wine", path),
        wine64: find_on_path("wine64", path),
        winetricks: find_on_path("winetricks", path),
        protontricks: find_on_path("protontricks", path),
        umu_run: find_on_path("umu-run", path),
        proton_builds,
    }
}

/// Probes the host environment.
///
/// `$PATH` supplies the binaries and `$HOME` seeds the Proton roots from
/// [`default_proton_roots`].
#[must_use]
pub fn probe() -> WinProbe {
    let path = std::env::var_os("PATH");
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let roots = default_proton_roots(home.as_deref());
    probe_with(path.as_deref(), &roots)
}

/// Resolved paths for `delima-win` state under `$XDG_DATA_HOME/delima-win/`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WinPaths {
    /// Application data root (`.../delima-win`).
    pub root: PathBuf,
    /// Prefix registry directory (`.../delima-win/prefixes`).
    pub prefixes: PathBuf,
    /// Settings file (`.../delima-win/config.conf`).
    pub config: PathBuf,
}

/// Computes [`WinPaths`] from explicit XDG/HOME values.
///
/// A relative `$XDG_DATA_HOME` is ignored per the XDG base-directory spec; the
/// fallback is `$HOME/.local/share`. Returns `None` when neither yields an
/// absolute base.
#[must_use]
pub fn paths_with(xdg_data_home: Option<&Path>, home: Option<&Path>) -> Option<WinPaths> {
    let base = xdg_data_home
        .filter(|path| path.is_absolute())
        .map(Path::to_path_buf)
        .or_else(|| home.map(|home| home.join(".local/share")))?;
    let root = base.join(APP_DIR);
    Some(WinPaths {
        prefixes: root.join(PREFIXES_DIR),
        config: root.join(CONFIG_FILE),
        root,
    })
}

/// Computes [`WinPaths`] from the process environment.
#[must_use]
pub fn paths() -> Option<WinPaths> {
    let xdg = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from);
    let home = std::env::var_os("HOME").map(PathBuf::from);
    paths_with(xdg.as_deref(), home.as_deref())
}

/// Directory for one named Wine prefix inside `paths.prefixes`.
///
/// Rejects empty names, `.`/`..`, path separators and NUL so a registry entry
/// can never escape the prefixes directory.
#[must_use]
pub fn prefix_dir(paths: &WinPaths, name: &str) -> Option<PathBuf> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
    {
        return None;
    }
    Some(paths.prefixes.join(name))
}

/// Curated safe Winetricks/Protontricks verbs exposed by `delima-win`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WinetricksVerb {
    /// Vulkan-based Direct3D 9/10/11 translation layer.
    Dxvk,
    /// Vulkan-based Direct3D 12 translation layer.
    Vkd3d,
    /// Microsoft Visual C++ 2015-2022 runtime.
    Vcrun2022,
    /// .NET Framework 4.8 runtime.
    Dotnet48,
    /// Mono runtime for .NET applications.
    Mono,
    /// Microsoft core TrueType fonts.
    Corefonts,
    /// Direct3D shader compiler DLLs.
    D3dcompiler47,
}

impl WinetricksVerb {
    /// Every verb in the curated catalog.
    pub const ALL: [Self; 7] = [
        Self::Dxvk,
        Self::Vkd3d,
        Self::Vcrun2022,
        Self::Dotnet48,
        Self::Mono,
        Self::Corefonts,
        Self::D3dcompiler47,
    ];

    /// Canonical Winetricks verb identifier.
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::Dxvk => "dxvk",
            Self::Vkd3d => "vkd3d",
            Self::Vcrun2022 => "vcrun2022",
            Self::Dotnet48 => "dotnet48",
            Self::Mono => "mono",
            Self::Corefonts => "corefonts",
            Self::D3dcompiler47 => "d3dcompiler_47",
        }
    }

    /// Human-readable description shown in the manager UI.
    #[must_use]
    pub const fn description(self) -> &'static str {
        match self {
            Self::Dxvk => "Vulkan-based Direct3D 9/10/11 translation layer",
            Self::Vkd3d => "Vulkan-based Direct3D 12 translation layer",
            Self::Vcrun2022 => "Microsoft Visual C++ 2015-2022 runtime",
            Self::Dotnet48 => ".NET Framework 4.8 runtime",
            Self::Mono => "Mono runtime for .NET applications",
            Self::Corefonts => "Microsoft core TrueType fonts",
            Self::D3dcompiler47 => "Direct3D shader compiler DLLs",
        }
    }

    /// Parses a verb identifier case-insensitively.
    #[must_use]
    pub fn parse(id: &str) -> Option<Self> {
        let id = id.trim();
        Self::ALL
            .into_iter()
            .find(|verb| verb.id().eq_ignore_ascii_case(id))
    }
}

/// Curated safe verb catalog, in UI display order.
#[must_use]
pub fn verb_catalog() -> &'static [WinetricksVerb] {
    &WinetricksVerb::ALL
}

fn allowed(mocked: bool, available: bool) -> bool {
    !mocked && available
}

/// Builds `winetricks -q <verb>` from explicit availability flags.
#[must_use]
pub fn winetricks_command_with(
    verb: WinetricksVerb,
    mocked: bool,
    available: bool,
) -> Option<Command> {
    allowed(mocked, available)
        .then(|| Command::new("winetricks", ["-q", verb.id()]))
}

/// Builds `winetricks -q <verb>`, or `None` when mocked or not installed.
#[must_use]
pub fn winetricks_command(verb: WinetricksVerb) -> Option<Command> {
    winetricks_command_with(verb, mock(), tool_available("winetricks"))
}

/// Builds `env WINEPREFIX=<prefix> winetricks -q <verb>` from explicit flags.
#[must_use]
pub fn winetricks_prefix_command_with(
    prefix: &Path,
    verb: WinetricksVerb,
    mocked: bool,
    available: bool,
) -> Option<Command> {
    if !allowed(mocked, available) || prefix.as_os_str().is_empty() {
        return None;
    }
    let mut env_arg = OsString::from("WINEPREFIX=");
    env_arg.push(prefix.as_os_str());
    Some(Command::new(
        "env",
        vec![
            env_arg,
            OsString::from("winetricks"),
            OsString::from("-q"),
            OsString::from(verb.id()),
        ],
    ))
}

/// Builds `env WINEPREFIX=<prefix> winetricks -q <verb>`, or `None` when
/// mocked or `winetricks` is not installed.
#[must_use]
pub fn winetricks_prefix_command(prefix: &Path, verb: WinetricksVerb) -> Option<Command> {
    winetricks_prefix_command_with(prefix, verb, mock(), tool_available("winetricks"))
}

/// Builds `protontricks -q <app_id> <verb>` from explicit flags.
#[must_use]
pub fn protontricks_command_with(
    app_id: u32,
    verb: WinetricksVerb,
    mocked: bool,
    available: bool,
) -> Option<Command> {
    if !allowed(mocked, available) || app_id == 0 {
        return None;
    }
    Some(Command::new(
        "protontricks",
        vec![
            OsString::from("-q"),
            OsString::from(app_id.to_string()),
            OsString::from(verb.id()),
        ],
    ))
}

/// Builds `protontricks -q <app_id> <verb>`, or `None` when mocked or
/// `protontricks` is not installed.
#[must_use]
pub fn protontricks_command(app_id: u32, verb: WinetricksVerb) -> Option<Command> {
    protontricks_command_with(app_id, verb, mock(), tool_available("protontricks"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    struct Fixture(PathBuf);

    impl Fixture {
        fn new(name: &str) -> Self {
            let base = std::env::temp_dir()
                .join(format!("delima-win-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&base);
            std::fs::create_dir_all(&base).unwrap();
            Self(base)
        }

        fn dir(&self, relative: &str) -> PathBuf {
            let path = self.0.join(relative);
            std::fs::create_dir_all(&path).unwrap();
            path
        }

        fn executable(&self, directory: &Path, name: &str) -> PathBuf {
            let path = directory.join(name);
            std::fs::write(&path, "#!/bin/sh\n").unwrap();
            let mut perms = std::fs::metadata(&path).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&path, perms).unwrap();
            path
        }

        fn proton_build(&self, root: &Path, name: &str, launcher: &str) -> PathBuf {
            let build = root.join(name);
            std::fs::create_dir_all(&build).unwrap();
            std::fs::write(build.join(launcher), "#!/bin/sh\n").unwrap();
            build
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn probe_finds_binaries_and_proton_builds() {
        let fixture = Fixture::new("probe");
        let bin = fixture.dir("bin");
        fixture.executable(&bin, "wine");
        fixture.executable(&bin, "wine64");
        fixture.executable(&bin, "winetricks");
        fixture.executable(&bin, "protontricks");
        let path = std::env::join_paths([&bin]).unwrap();

        let root_a = fixture.dir("root-a");
        let root_b = fixture.dir("root-b");
        fixture.proton_build(&root_a, "Proton-Experimental", "proton");
        fixture.proton_build(&root_a, "GE-Proton9-20", "Proton");
        // A directory without a launcher and a plain file are not builds.
        fixture.dir("root-b/NotAProton");
        std::fs::write(root_b.join("README"), "notes").unwrap();
        // Duplicate name in a second root is reported once.
        fixture.proton_build(&root_b, "GE-Proton9-20", "proton");

        let probe = probe_with(Some(path.as_os_str()), &[root_a.clone(), root_b]);
        assert_eq!(probe.wine, Some(bin.join("wine")));
        assert_eq!(probe.wine64, Some(bin.join("wine64")));
        assert_eq!(probe.winetricks, Some(bin.join("winetricks")));
        assert_eq!(probe.protontricks, Some(bin.join("protontricks")));
        assert!(probe.has_wine());
        assert!(probe.has_proton());
        let names: Vec<&str> = probe
            .proton_builds
            .iter()
            .map(|build| build.name.as_str())
            .collect();
        assert_eq!(names, ["GE-Proton9-20", "Proton-Experimental"]);
        assert_eq!(
            probe.proton_builds[0].launcher(),
            root_a.join("GE-Proton9-20/Proton")
        );
        assert_eq!(
            probe.proton_builds[1].launcher(),
            root_a.join("Proton-Experimental/proton")
        );
    }

    #[test]
    fn probe_absent_tools_and_roots_are_empty() {
        let fixture = Fixture::new("absent");
        let empty = fixture.dir("empty-bin");
        let path = std::env::join_paths([&empty]).unwrap();
        let probe = probe_with(
            Some(path.as_os_str()),
            &[fixture.0.join("missing-root")],
        );
        assert_eq!(probe, WinProbe::default());
        assert!(!probe.has_wine());
        assert!(!probe.has_proton());

        let none = probe_with(None, &[]);
        assert_eq!(none, WinProbe::default());
    }

    #[test]
    fn default_proton_roots_cover_steam_locations() {
        let home = Path::new("/home/tester");
        let roots = default_proton_roots(Some(home));
        assert_eq!(
            roots,
            [
                home.join(".steam/root/compatibilitytools.d"),
                home.join(".local/share/Steam/compatibilitytools.d"),
                home.join(".local/share/delima-win/runners"),
                home.join(".var/app/io.github.frostlinuxdev.Nadare/data/nadare/runners"),
                home.join(".local/share/lutris/runners/proton"),
                home.join(".config/heroic/tools/proton"),
                PathBuf::from("/usr/share/steam/compatibilitytools.d"),
            ]
        );
        assert_eq!(
            default_proton_roots(None),
            [PathBuf::from("/usr/share/steam/compatibilitytools.d")]
        );
    }

    #[test]
    fn paths_follow_xdg_with_home_fallback() {
        let fixture = Fixture::new("paths");
        let xdg = fixture.dir("xdg-data");
        let home = fixture.dir("home");
        let paths = paths_with(Some(&xdg), Some(&home)).unwrap();
        assert_eq!(paths.root, xdg.join("delima-win"));
        assert_eq!(paths.prefixes, xdg.join("delima-win/prefixes"));
        assert_eq!(paths.config, xdg.join("delima-win/config.conf"));

        let relative = Path::new("relative/data");
        let fallback = paths_with(Some(relative), Some(&home)).unwrap();
        assert_eq!(
            fallback.root,
            home.join(".local/share/delima-win")
        );

        assert!(paths_with(None, None).is_none());

        // Paths helper output is usable as a temp directory layout.
        std::fs::create_dir_all(&paths.prefixes).unwrap();
        std::fs::write(&paths.config, "prefix = game\n").unwrap();
        assert!(paths.prefixes.is_dir());
        assert!(paths.config.is_file());
    }

    #[test]
    fn prefix_dir_rejects_escapes() {
        let fixture = Fixture::new("prefix");
        let paths = paths_with(None, Some(&fixture.0)).unwrap();
        assert_eq!(
            prefix_dir(&paths, "game1"),
            Some(paths.prefixes.join("game1"))
        );
        for invalid in ["", ".", "..", "a/b", "a\\b", "bad\0name"] {
            assert_eq!(prefix_dir(&paths, invalid), None, "{invalid:?}");
        }
    }

    #[test]
    fn catalog_contains_curated_verbs_with_descriptions() {
        let catalog = verb_catalog();
        assert_eq!(catalog.len(), WinetricksVerb::ALL.len());
        let ids: Vec<&str> = catalog.iter().map(|verb| verb.id()).collect();
        for required in [
            "dxvk",
            "vkd3d",
            "vcrun2022",
            "dotnet48",
            "mono",
            "corefonts",
            "d3dcompiler_47",
        ] {
            assert!(ids.contains(&required), "missing {required}");
        }
        for verb in catalog {
            assert!(!verb.description().is_empty(), "{} description", verb.id());
            assert_eq!(WinetricksVerb::parse(verb.id()), Some(*verb));
        }
        assert_eq!(WinetricksVerb::parse(" VCRUN2022 "), Some(WinetricksVerb::Vcrun2022));
        assert_eq!(WinetricksVerb::parse("not-a-verb"), None);
    }

    #[test]
    fn command_builders_respect_mock_and_availability() {
        let verb = WinetricksVerb::D3dcompiler47;
        assert!(winetricks_command_with(verb, true, true).is_none());
        assert!(winetricks_command_with(verb, false, false).is_none());
        let command = winetricks_command_with(verb, false, true).unwrap();
        assert_eq!(command.program, "winetricks");
        assert_eq!(command.display(), "winetricks -q d3dcompiler_47");

        let prefix = Path::new("/data/delima-win/prefixes/game");
        assert!(winetricks_prefix_command_with(prefix, verb, true, true).is_none());
        assert!(winetricks_prefix_command_with(prefix, verb, false, false).is_none());
        assert!(winetricks_prefix_command_with(Path::new(""), verb, false, true).is_none());
        let command = winetricks_prefix_command_with(prefix, verb, false, true).unwrap();
        assert_eq!(command.program, "env");
        assert_eq!(
            command.display(),
            "env WINEPREFIX=/data/delima-win/prefixes/game winetricks -q d3dcompiler_47"
        );

        assert!(protontricks_command_with(620, verb, true, true).is_none());
        assert!(protontricks_command_with(620, verb, false, false).is_none());
        assert!(protontricks_command_with(0, verb, false, true).is_none());
        let command = protontricks_command_with(620, verb, false, true).unwrap();
        assert_eq!(command.program, "protontricks");
        assert_eq!(command.display(), "protontricks -q 620 d3dcompiler_47");
    }

    #[test]
    fn public_builders_honour_host_mock_and_tool_probes() {
        if mock() {
            assert!(winetricks_command(WinetricksVerb::Dxvk).is_none());
            assert!(protontricks_command(620, WinetricksVerb::Dxvk).is_none());
        }
        assert_eq!(
            winetricks_command(WinetricksVerb::Dxvk).is_some(),
            !mock() && tool_available("winetricks")
        );
        assert_eq!(
            protontricks_command(620, WinetricksVerb::Vkd3d).is_some(),
            !mock() && tool_available("protontricks")
        );
    }
}
