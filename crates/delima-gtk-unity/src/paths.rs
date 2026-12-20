//! Config root resolution for the external GTK files.
//!
//! The real targets are `$XDG_CONFIG_HOME/gtk-4.0` and `gtk-3.0`. Tests and
//! verification point the whole tree at a temporary directory instead, so they
//! never touch the user's `~/.config`.

use std::ffi::OsStr;
use std::path::PathBuf;

/// Root of the GTK configuration tree.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Paths {
    config_home: PathBuf,
}

impl Paths {
    /// Uses `config_home` as the `$XDG_CONFIG_HOME` equivalent.
    #[must_use]
    pub fn at(config_home: impl Into<PathBuf>) -> Self {
        Self {
            config_home: config_home.into(),
        }
    }

    /// Resolves the real tree from the environment.
    ///
    /// `DELIMA_GTK_UNITY_CONFIG_HOME` wins so isolated test/verification runs
    /// can redirect the whole tree; then `XDG_CONFIG_HOME`, then
    /// `$HOME/.config`.
    #[must_use]
    pub fn detect() -> Option<Self> {
        Self::resolve(
            std::env::var_os("DELIMA_GTK_UNITY_CONFIG_HOME").as_deref(),
            std::env::var_os("XDG_CONFIG_HOME").as_deref(),
            std::env::var_os("HOME").as_deref(),
        )
    }

    /// Pure form of [`Paths::detect`], for tests.
    #[must_use]
    pub fn resolve(
        override_home: Option<&OsStr>,
        xdg_config_home: Option<&OsStr>,
        home: Option<&OsStr>,
    ) -> Option<Self> {
        let usable = |value: Option<&OsStr>| {
            let path = PathBuf::from(value?);
            (!path.as_os_str().is_empty()).then_some(path)
        };
        if let Some(path) = usable(override_home) {
            return Some(Self::at(path));
        }
        if let Some(path) = usable(xdg_config_home) {
            return Some(Self::at(path));
        }
        usable(home).map(|home| Self::at(home.join(".config")))
    }

    /// The `$XDG_CONFIG_HOME` equivalent.
    #[must_use]
    pub fn config_home(&self) -> &PathBuf {
        &self.config_home
    }

    /// `gtk-4.0/gtk.css`.
    #[must_use]
    pub fn gtk4_css(&self) -> PathBuf {
        self.config_home.join("gtk-4.0").join("gtk.css")
    }

    /// `gtk-3.0/gtk.css`.
    #[must_use]
    pub fn gtk3_css(&self) -> PathBuf {
        self.config_home.join("gtk-3.0").join("gtk.css")
    }

    /// `gtk-4.0/settings.ini`.
    #[must_use]
    pub fn gtk4_settings(&self) -> PathBuf {
        self.config_home.join("gtk-4.0").join("settings.ini")
    }

    /// `gtk-3.0/settings.ini`.
    #[must_use]
    pub fn gtk3_settings(&self) -> PathBuf {
        self.config_home.join("gtk-3.0").join("settings.ini")
    }
}

#[cfg(test)]
mod tests {
    use super::Paths;
    use std::ffi::OsStr;
    use std::path::PathBuf;

    #[test]
    fn override_wins_over_xdg_and_home() {
        let paths = Paths::resolve(
            Some(OsStr::new("/tmp/override")),
            Some(OsStr::new("/tmp/xdg")),
            Some(OsStr::new("/home/user")),
        )
        .expect("paths");
        assert_eq!(paths.config_home(), &PathBuf::from("/tmp/override"));
    }

    #[test]
    fn xdg_wins_over_home() {
        let paths = Paths::resolve(
            None,
            Some(OsStr::new("/tmp/xdg")),
            Some(OsStr::new("/home/user")),
        )
        .expect("paths");
        assert_eq!(paths.config_home(), &PathBuf::from("/tmp/xdg"));
    }

    #[test]
    fn home_falls_back_to_dot_config() {
        let paths = Paths::resolve(None, None, Some(OsStr::new("/home/user"))).expect("paths");
        assert_eq!(paths.config_home(), &PathBuf::from("/home/user/.config"));
    }

    #[test]
    fn empty_values_are_ignored() {
        let paths = Paths::resolve(
            Some(OsStr::new("")),
            Some(OsStr::new("")),
            Some(OsStr::new("/home/user")),
        )
        .expect("paths");
        assert_eq!(paths.config_home(), &PathBuf::from("/home/user/.config"));
        assert!(Paths::resolve(None, None, None).is_none());
    }

    #[test]
    fn targets_live_in_the_expected_subdirectories() {
        let paths = Paths::at("/tmp/config");
        assert_eq!(
            paths.gtk4_css(),
            PathBuf::from("/tmp/config/gtk-4.0/gtk.css")
        );
        assert_eq!(
            paths.gtk3_css(),
            PathBuf::from("/tmp/config/gtk-3.0/gtk.css")
        );
        assert_eq!(
            paths.gtk4_settings(),
            PathBuf::from("/tmp/config/gtk-4.0/settings.ini")
        );
        assert_eq!(
            paths.gtk3_settings(),
            PathBuf::from("/tmp/config/gtk-3.0/settings.ini")
        );
    }
}
