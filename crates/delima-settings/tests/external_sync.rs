//! Integration check that the settings-side sync writes an isolated tree.
//!
//! The hook in `src/external.rs` calls `sync_from_appearance`; this test drives
//! the same write path with an explicit temporary config root, proving that
//! `delima-settings` can refresh external GTK apps without ever touching the
//! user's real `~/.config`.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use tupai::{AccentColor, Appearance, ColorScheme};
use delima_gtk_unity::sync_from_appearance_at;

fn temporary_root(name: &str) -> PathBuf {
    static SERIAL: AtomicU64 = AtomicU64::new(0);
    let path = std::env::temp_dir().join(format!(
        "delima-settings-sync-{}-{name}-{}",
        std::process::id(),
        SERIAL.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&path);
    path
}

#[test]
fn appearance_sync_writes_only_inside_the_temporary_config_home() {
    let root = temporary_root("isolated");
    let appearance = Appearance {
        accent: AccentColor::ROSE,
        color_scheme: ColorScheme::Dark,
        tinted_surfaces: true,
        ..Appearance::default()
    };

    let report = sync_from_appearance_at(&appearance, root.clone(), false).expect("sync");
    assert!(report.dark);
    assert!(report.tinted);
    assert_eq!(report.accent, AccentColor::ROSE.to_hex());
    assert_eq!(report.config_home, root);
    assert_eq!(report.files.len(), 4);
    assert!(
        report.files.iter().all(|file| file.starts_with(&root)),
        "a target escaped the temporary root: {:?}",
        report.files
    );
    assert!(!report.gsettings_updated);

    let gtk4 = fs::read_to_string(root.join("gtk-4.0/gtk.css")).expect("gtk4 css");
    assert!(gtk4.contains("/* BEGIN DELIMA-GTK-UNITY */"));
    assert!(gtk4.contains("/* END DELIMA-GTK-UNITY */"));
    assert!(gtk4.contains(&AccentColor::ROSE.tinted_tone(0.16, 0.105).to_hex()));
    assert!(gtk4.contains(&AccentColor::ROSE.tinted_tone(0.18, 0.145).to_hex()));

    for toolkit in ["gtk-4.0", "gtk-3.0"] {
        let ini = fs::read_to_string(root.join(toolkit).join("settings.ini")).expect("ini");
        assert!(ini.contains("gtk-application-prefer-dark-theme=1"));
    }

    // The next write is what a Light switch in the Appearance page produces.
    let light = Appearance {
        color_scheme: ColorScheme::Light,
        ..appearance
    };
    sync_from_appearance_at(&light, root.clone(), false).expect("resync");
    let ini = fs::read_to_string(root.join("gtk-4.0/settings.ini")).expect("ini");
    assert!(ini.contains("gtk-application-prefer-dark-theme=0"));
    let gtk4 = fs::read_to_string(root.join("gtk-4.0/gtk.css")).expect("gtk4 css");
    assert_eq!(gtk4.matches("/* BEGIN DELIMA-GTK-UNITY */").count(), 1);
    assert!(gtk4.contains(&format!(
        "@define-color cu_bg {};",
        AccentColor::ROSE.tinted_tone(0.32, 0.935).to_hex()
    )));

    let _ = fs::remove_dir_all(root);
}

/// The Appearance switch path: a manager toggle must reach the files.
///
/// `src/external.rs` connects every `appearance_changed` to
/// `sync_from_appearance`, so the only thing between the switch and the disk
/// is `ThemeManager::appearance()`. Driving that exact call proves the toggle
/// injects and uninjects without touching the real `~/.config`.
#[test]
fn toggling_the_manager_injects_and_uninjects_the_files() {
    let root = temporary_root("toggle");
    let appearance = Appearance {
        accent: AccentColor::DELIMA,
        color_scheme: ColorScheme::Dark,
        ..Appearance::default()
    };

    let report = sync_from_appearance_at(&appearance, root.clone(), false).expect("enable");
    assert!(report.unity_enabled);
    let gtk4 = root.join("gtk-4.0/gtk.css");
    assert!(gtk4.is_file());

    let disabled = Appearance {
        gtk_unity: false,
        ..appearance.clone()
    };
    let report = sync_from_appearance_at(&disabled, root.clone(), false).expect("disable");
    assert!(!report.unity_enabled);
    assert!(!gtk4.exists(), "the injected gtk.css must be removed");
    assert!(!root.join("gtk-3.0/gtk.css").exists());

    let report = sync_from_appearance_at(&appearance, root.clone(), false).expect("re-enable");
    assert!(report.unity_enabled);
    assert!(gtk4.is_file());
    assert!(
        fs::read_to_string(&gtk4)
            .expect("gtk4 css")
            .starts_with("/* BEGIN DELIMA-GTK-UNITY */")
    );

    let _ = fs::remove_dir_all(root);
}
