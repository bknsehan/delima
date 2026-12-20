//! Writing the resolved palette into the external GTK configuration.
//!
//! Writes are atomic (`tmp` + `sync_all` + `rename`) and marker-bounded, so a
//! crash never leaves a half-written stylesheet and user CSS outside the
//! managed region is never rewritten. Files whose content did not change are
//! left alone: rewriting them would make every GTK app reload its theme for a
//! slider that only moved the glass translucency.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use gtk::gio;
use gtk::gio::prelude::SettingsExt;
use tupai::Appearance;

use crate::css;
use crate::palette::Palette;
use crate::paths::Paths;
use crate::settings_ini;

/// What one sync wrote.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SyncReport {
    /// Config root that received the files.
    pub config_home: PathBuf,
    /// Effective palette was dark.
    pub dark: bool,
    /// Surfaces borrowed the accent hue.
    pub tinted: bool,
    /// Accent in `#rrggbb` form.
    pub accent: String,
    /// Files written (or verified up to date).
    pub files: Vec<PathBuf>,
    /// `gsettings` accepted the color-scheme update.
    pub gsettings_updated: bool,
    /// External GTK theming was enabled by this sync.
    ///
    /// `false` means the managed block was stripped from `gtk-{3,4}.0/gtk.css`
    /// (and those files deleted when nothing else was in them), so external
    /// apps fall back to their own theme while DELIMA keeps Tupai.
    pub unity_enabled: bool,
}

/// Result of a sync driven by the real environment.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SyncOutcome {
    /// Files were written.
    Applied(SyncReport),
    /// A guard refused to touch the user's config.
    Skipped(&'static str),
}

/// Syncs the external GTK files for `appearance` using the real environment.
///
/// `DELIMA_APPEARANCE_FILE` means the caller is isolated (tests, verification);
/// without an explicit `DELIMA_GTK_UNITY_CONFIG_HOME` this refuses to write the
/// user's real `~/.config`, which would otherwise mix test state into the
/// desktop.
pub fn sync_from_appearance(appearance: &Appearance) -> io::Result<SyncOutcome> {
    let isolated = std::env::var_os("DELIMA_GTK_UNITY_CONFIG_HOME").is_some();
    if let Some(reason) = isolation_guard(
        std::env::var_os("DELIMA_APPEARANCE_FILE").is_some(),
        isolated,
    ) {
        return Ok(SyncOutcome::Skipped(reason));
    }
    let Some(paths) = Paths::detect() else {
        return Ok(SyncOutcome::Skipped("no XDG_CONFIG_HOME or HOME"));
    };
    let report = sync_with_paths(appearance, &paths, None, !isolated)?;
    Ok(SyncOutcome::Applied(report))
}

/// Whether an isolated appearance file must keep the sync away from the real
/// `$HOME/.config`.
fn isolation_guard(
    appearance_overridden: bool,
    config_home_overridden: bool,
) -> Option<&'static str> {
    (appearance_overridden && !config_home_overridden)
        .then_some("DELIMA_APPEARANCE_FILE is set without DELIMA_GTK_UNITY_CONFIG_HOME")
}

/// Syncs into an explicit config root.
///
/// Tests pass a temporary directory and `update_gsettings = false`, so they
/// never change the machine's GNOME preference.
pub fn sync_from_appearance_at(
    appearance: &Appearance,
    config_home: impl Into<PathBuf>,
    update_gsettings: bool,
) -> io::Result<SyncReport> {
    sync_with_paths(appearance, &Paths::at(config_home), None, update_gsettings)
}

/// Syncs into `paths`, with an optional explicit system preference.
pub fn sync_with_paths(
    appearance: &Appearance,
    paths: &Paths,
    system_dark: Option<bool>,
    update_gsettings: bool,
) -> io::Result<SyncReport> {
    let dark = system_dark.unwrap_or_else(|| crate::palette::resolve_dark(appearance));
    let palette = Palette::resolve_with_system(appearance, dark);

    let mut files = Vec::with_capacity(4);
    for path in [paths.gtk4_css(), paths.gtk3_css()] {
        if appearance.gtk_unity {
            write_css(&path, &css::block(&palette))?;
        } else {
            uninject_css(&path)?;
        }
        files.push(path);
    }

    // Dark-mode overrides belong to the injected theme. While it is off nothing
    // of ours may push one: `settings.ini` is not rewritten and the GNOME
    // `color-scheme` key is left to the user, so external apps keep exactly the
    // light/dark preference their own configuration chose.
    let font_name = appearance.gtk_font_name();
    let icon_theme = appearance.effective_icon_theme();
    let gsettings_updated = if appearance.gtk_unity {
        for path in [paths.gtk4_settings(), paths.gtk3_settings()] {
            write_settings(&path, dark, &font_name, &icon_theme)?;
            files.push(path);
        }
        update_gsettings && set_gnome_interface(dark, &font_name, &icon_theme)
    } else {
        false
    };
    Ok(SyncReport {
        config_home: paths.config_home().clone(),
        dark,
        tinted: palette.tinted,
        accent: palette.accent,
        files,
        gsettings_updated,
        unity_enabled: appearance.gtk_unity,
    })
}

/// Merges the managed block into an existing stylesheet and writes it.
pub fn write_css(path: &Path, block: &str) -> io::Result<()> {
    let existing = read_optional(path)?;
    let merged = css::merge(&existing, block);
    write_if_changed(path, &merged)
}

/// Removes the managed block from a stylesheet, deleting a file that held
/// nothing else.
///
/// A missing file is not an error: disabling an already-clean tree is a no-op.
pub fn uninject_css(path: &Path) -> io::Result<()> {
    let existing = read_optional(path)?;
    if !css::has_managed_block(&existing) {
        return Ok(());
    }
    let stripped = css::strip_managed_block(&existing);
    if stripped.trim().is_empty() {
        // An empty `gtk.css` is not the same as no file: GTK would still load
        // it, and a leftover 1-byte file reads as a broken theme to a user who
        // opens it. Remove it instead.
        return match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        };
    }
    write_if_changed(path, &stripped)
}

/// Updates the dark preference, icon theme and interface font in `settings.ini`.
pub fn write_settings(
    path: &Path,
    dark: bool,
    font_name: &str,
    icon_theme: &str,
) -> io::Result<()> {
    let existing = read_optional(path)?;
    let updated = settings_ini::set_preferences(&existing, dark, font_name, icon_theme);
    write_if_changed(path, &updated)
}

fn read_optional(path: &Path) -> io::Result<String> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(text),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        Err(error) => Err(error),
    }
}

fn write_if_changed(path: &Path, contents: &str) -> io::Result<()> {
    if fs::read_to_string(path).is_ok_and(|existing| existing == contents) {
        return Ok(());
    }
    write_atomic(path, contents)
}

/// Writes `contents` through a unique temporary sibling.
pub fn write_atomic(path: &Path, contents: &str) -> io::Result<()> {
    static SERIAL: AtomicU64 = AtomicU64::new(0);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "delima-gtk-unity".into());
    let temporary = path.with_file_name(format!(
        ".{name}.{}.{}.tmp",
        std::process::id(),
        SERIAL.fetch_add(1, Ordering::Relaxed)
    ));
    {
        let mut file = fs::File::create(&temporary)?;
        file.write_all(contents.as_bytes())?;
        file.sync_all()?;
    }
    if let Err(error) = fs::rename(&temporary, path) {
        let _ = fs::remove_file(&temporary);
        return Err(error);
    }
    // Best effort: make the rename itself durable.
    if let Some(parent) = path.parent()
        && let Ok(directory) = fs::File::open(parent)
    {
        let _ = directory.sync_all();
    }
    Ok(())
}

/// Asks GNOME for the matching color scheme, interface font and icon theme.
///
/// Missing schemas (headless containers) are not an error. Writes go through
/// GIO so sync never spawns a blocking `gsettings` subprocess.
fn set_gnome_interface(dark: bool, font_name: &str, icon_theme: &str) -> bool {
    let scheme = set_gsettings("color-scheme", if dark { "prefer-dark" } else { "default" });
    let font = set_gsettings("font-name", font_name);
    let icon = set_gsettings("icon-theme", icon_theme);
    gio::Settings::sync();
    scheme && font && icon
}

/// Writes one `org.gnome.desktop.interface` key through GIO.
fn set_gsettings(key: &str, value: &str) -> bool {
    let Some(source) = gio::SettingsSchemaSource::default() else {
        return false;
    };
    let Some(schema) = source.lookup("org.gnome.desktop.interface", true) else {
        return false;
    };
    if !schema.has_key(key) {
        return false;
    }
    let settings = gio::Settings::new("org.gnome.desktop.interface");
    settings.set_string(key, value).is_ok()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use tupai::{AccentColor, Appearance, ColorScheme};

    use super::{isolation_guard, sync_with_paths, write_atomic, write_css, write_settings};
    use crate::css;
    use crate::palette::Palette;
    use crate::paths::Paths;

    fn temporary_root(name: &str) -> PathBuf {
        static SERIAL: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "delima-gtk-unity-{}-{name}-{}",
            std::process::id(),
            SERIAL.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&path);
        path
    }

    #[test]
    fn an_isolated_appearance_file_never_reaches_the_real_config() {
        assert!(isolation_guard(true, false).is_some());
        assert!(isolation_guard(false, false).is_none());
        assert!(isolation_guard(false, true).is_none());
        assert!(isolation_guard(true, true).is_none());
    }

    #[test]
    fn atomic_write_creates_parents_and_leaves_no_temporary() {
        let root = temporary_root("atomic");
        let path = root.join("nested").join("file.css");
        write_atomic(&path, "hello\n").expect("write");
        assert_eq!(std::fs::read_to_string(&path).expect("read"), "hello\n");
        let leftovers: Vec<_> = std::fs::read_dir(path.parent().expect("parent"))
            .expect("list")
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "temporary files left behind");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn css_writes_preserve_user_css_and_settings_ini_keys() {
        let root = temporary_root("preserve");
        let paths = Paths::at(&root);
        std::fs::create_dir_all(root.join("gtk-4.0")).expect("mkdir");
        std::fs::write(
            paths.gtk4_css(),
            "/* user css */\n@define-color mine #123456;\n",
        )
        .expect("seed css");
        std::fs::write(
            paths.gtk4_settings(),
            "[Settings]\ngtk-theme-name=Adwaita\ngtk-application-prefer-dark-theme=0\n",
        )
        .expect("seed ini");

        let appearance = Appearance {
            color_scheme: ColorScheme::Dark,
            ..Appearance::default()
        };
        let block = css::block(&Palette::resolve_with_system(&appearance, true));
        write_css(&paths.gtk4_css(), &block).expect("css");
        write_settings(&paths.gtk4_settings(), true, "Inter 10", "tupaicons").expect("ini");

        let written = std::fs::read_to_string(paths.gtk4_css()).expect("css");
        assert!(written.starts_with("/* user css */\n@define-color mine #123456;\n"));
        assert!(written.contains(css::BEGIN));
        let ini = std::fs::read_to_string(paths.gtk4_settings()).expect("ini");
        assert!(ini.contains("gtk-theme-name=Adwaita"));
        assert!(ini.contains("gtk-application-prefer-dark-theme=1"));
        assert!(ini.contains("gtk-icon-theme-name=tupaicons"));
        assert!(ini.contains("gtk-font-name=Inter 10"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn sync_writes_all_four_targets_into_the_config_root() {
        let root = temporary_root("sync");
        let appearance = Appearance {
            accent: AccentColor::DELIMA,
            color_scheme: ColorScheme::Dark,
            tinted_surfaces: true,
            ..Appearance::default()
        };
        let report =
            sync_with_paths(&appearance, &Paths::at(&root), Some(true), false).expect("sync");
        assert!(report.dark);
        assert!(report.tinted);
        assert_eq!(report.accent, AccentColor::DELIMA.to_hex());
        assert_eq!(report.files.len(), 4);
        assert!(report.files.iter().all(|file| file.starts_with(&root)));
        assert!(!report.gsettings_updated);
        for path in [
            root.join("gtk-4.0/gtk.css"),
            root.join("gtk-3.0/gtk.css"),
            root.join("gtk-4.0/settings.ini"),
            root.join("gtk-3.0/settings.ini"),
        ] {
            assert!(path.is_file(), "missing {}", path.display());
        }
        let css = std::fs::read_to_string(root.join("gtk-3.0/gtk.css")).expect("css");
        assert!(css.contains(&AccentColor::DELIMA.tinted_tone(0.18, 0.145).to_hex()));
        let ini = std::fs::read_to_string(root.join("gtk-3.0/settings.ini")).expect("ini");
        assert!(ini.contains("gtk-application-prefer-dark-theme=1"));
        let expected_font = appearance.gtk_font_name();
        for tk in ["gtk-4.0", "gtk-3.0"] {
            let ini = std::fs::read_to_string(root.join(tk).join("settings.ini")).expect("ini");
            assert!(ini.contains(&format!(
                "{}={}",
                crate::settings_ini::FONT_KEY,
                expected_font
            )));
            assert!(ini.contains(&format!(
                "{}={}",
                crate::settings_ini::ICON_THEME_KEY,
                appearance.effective_icon_theme()
            )));
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_second_sync_flips_the_scheme_without_duplicating_markers() {
        let root = temporary_root("resync");
        let paths = Paths::at(&root);
        let dark = Appearance {
            color_scheme: ColorScheme::Dark,
            ..Appearance::default()
        };
        sync_with_paths(&dark, &paths, Some(true), false).expect("dark");
        let light = Appearance {
            color_scheme: ColorScheme::Light,
            ..Appearance::default()
        };
        sync_with_paths(&light, &paths, Some(false), false).expect("light");
        let css = std::fs::read_to_string(paths.gtk4_css()).expect("css");
        assert_eq!(css.matches(css::BEGIN).count(), 1);
        assert_eq!(css.matches(css::END).count(), 1);
        assert!(css.contains("@define-color cu_bg #f6f6f7;"));
        let ini = std::fs::read_to_string(paths.gtk4_settings()).expect("ini");
        assert!(ini.contains("gtk-application-prefer-dark-theme=0"));
        assert!(ini.contains("gtk-font-name=Inter 10"));
        let _ = std::fs::remove_dir_all(root);
    }
}
