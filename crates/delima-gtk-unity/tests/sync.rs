//! End-to-end file sync tests against a temporary config root.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use tupai::{AccentColor, Appearance, ColorScheme};
use delima_gtk_unity::css;
use delima_gtk_unity::{Paths, sync_from_appearance_at, sync_with_paths};

fn temporary_root(name: &str) -> PathBuf {
    static SERIAL: AtomicU64 = AtomicU64::new(0);
    let path = std::env::temp_dir().join(format!(
        "delima-gtk-unity-it-{}-{name}-{}",
        std::process::id(),
        SERIAL.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&path);
    path
}

#[test]
fn sync_from_appearance_at_writes_the_whole_tree() {
    let root = temporary_root("tree");
    let appearance = Appearance {
        accent: AccentColor::DELIMA,
        color_scheme: ColorScheme::Dark,
        tinted_surfaces: false,
        ..Appearance::default()
    };
    let report = sync_from_appearance_at(&appearance, root.clone(), false).expect("sync");
    assert!(report.dark);
    assert!(!report.tinted);
    assert_eq!(report.accent, AccentColor::DELIMA.to_hex());
    assert_eq!(report.config_home, root);
    assert_eq!(report.files.len(), 4);
    assert!(!report.gsettings_updated);

    let gtk4 = fs::read_to_string(root.join("gtk-4.0/gtk.css")).expect("gtk4 css");
    let gtk3 = fs::read_to_string(root.join("gtk-3.0/gtk.css")).expect("gtk3 css");
    assert_eq!(gtk4, gtk3, "both toolkits get the same block");
    assert!(gtk4.starts_with(css::BEGIN));
    assert!(gtk4.contains("@define-color cu_bg #19191c;"));
    assert!(gtk4.contains("@define-color accent_bg_color #e11d48;"));
    assert!(gtk4.contains("@define-color theme_selected_bg_color #e11d48;"));
    assert!(gtk4.contains("@define-color headerbar_bg_color #232327;"));

    for toolkit in ["gtk-4.0", "gtk-3.0"] {
        let ini = fs::read_to_string(root.join(toolkit).join("settings.ini")).expect("ini");
        assert!(ini.contains("gtk-application-prefer-dark-theme=1"));
        assert!(ini.contains("gtk-icon-theme-name=tupaicons"));
        assert!(ini.contains("gtk-font-name=Inter 10"));
    }
    let _ = fs::remove_dir_all(root);
}

#[test]
fn custom_font_and_icon_theme_sync_into_both_settings_ini_files() {
    let root = temporary_root("font-icon");
    let appearance = Appearance {
        ui_font_family: "Noto Sans".to_string(),
        ui_font_size: 13,
        icon_theme: "Papirus".to_string(),
        color_scheme: ColorScheme::Light,
        ..Appearance::default()
    };
    sync_from_appearance_at(&appearance, root.clone(), false).expect("sync");
    for toolkit in ["gtk-4.0", "gtk-3.0"] {
        let ini = fs::read_to_string(root.join(toolkit).join("settings.ini")).expect("ini");
        assert!(ini.contains("gtk-font-name=Noto Sans 13"), "{ini}");
        assert!(ini.contains("gtk-icon-theme-name=Papirus"), "{ini}");
        assert!(ini.contains("gtk-application-prefer-dark-theme=0"), "{ini}");
    }

    // A later appearance change rewrites the same keys in place.
    let updated = Appearance {
        ui_font_family: "Cantarell".to_string(),
        ui_font_size: 15,
        icon_theme: "delima-icons".to_string(),
        ..appearance
    };
    sync_from_appearance_at(&updated, root.clone(), false).expect("resync");
    for toolkit in ["gtk-4.0", "gtk-3.0"] {
        let ini = fs::read_to_string(root.join(toolkit).join("settings.ini")).expect("ini");
        assert!(ini.contains("gtk-font-name=Cantarell 15"), "{ini}");
        assert!(ini.contains("gtk-icon-theme-name=delima-icons"), "{ini}");
        assert_eq!(ini.matches("gtk-font-name").count(), 1, "{ini}");
        assert_eq!(ini.matches("gtk-icon-theme-name").count(), 1, "{ini}");
        assert!(!ini.contains("Noto Sans"), "{ini}");
        assert!(!ini.contains("Papirus"), "{ini}");
    }
    let _ = fs::remove_dir_all(root);
}

#[test]
fn user_css_outside_the_markers_survives_resyncs() {
    let root = temporary_root("markers");
    let paths = Paths::at(&root);
    fs::create_dir_all(root.join("gtk-4.0")).expect("mkdir");
    let prefix = "/* user theme */\n@define-color mine #123456;\n";
    let suffix = "\n/* user footer */\nwindow { opacity: 0.95; }\n";
    fs::write(paths.gtk4_css(), prefix).expect("seed");

    let mut appearance = Appearance {
        color_scheme: ColorScheme::Dark,
        ..Appearance::default()
    };
    sync_with_paths(&appearance, &paths, Some(true), false).expect("first");
    // A user adds their own rules after the managed block.
    let managed = fs::read_to_string(paths.gtk4_css()).expect("first read");
    fs::write(paths.gtk4_css(), format!("{managed}{suffix}")).expect("append");

    appearance.accent = AccentColor::EMERALD;
    sync_with_paths(&appearance, &paths, Some(true), false).expect("second");

    let written = fs::read_to_string(paths.gtk4_css()).expect("read");
    assert!(written.starts_with(prefix), "prefix rewritten: {written}");
    assert!(written.ends_with(suffix), "suffix rewritten: {written}");
    assert_eq!(written.matches(css::BEGIN).count(), 1);
    assert_eq!(written.matches(css::END).count(), 1);
    assert!(written.contains(&AccentColor::EMERALD.to_hex()));
    assert!(!written.contains(&AccentColor::OCEAN.to_hex()));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn disabling_strips_the_managed_block_and_keeps_user_css() {
    let root = temporary_root("disable");
    let paths = Paths::at(&root);
    fs::create_dir_all(root.join("gtk-4.0")).expect("mkdir");
    fs::create_dir_all(root.join("gtk-3.0")).expect("mkdir");
    fs::write(
        paths.gtk4_css(),
        "/* user css */\n@define-color mine #123456;\n",
    )
    .expect("seed css");

    let enabled = Appearance {
        color_scheme: ColorScheme::Dark,
        ..Appearance::default()
    };
    let report = sync_from_appearance_at(&enabled, root.clone(), false).expect("sync");
    assert!(report.unity_enabled);
    let written = fs::read_to_string(paths.gtk4_css()).expect("gtk4 css");
    assert!(written.starts_with("/* user css */"));
    assert!(written.contains(css::BEGIN));

    let disabled = Appearance {
        gtk_unity: false,
        ..enabled.clone()
    };
    let report = sync_from_appearance_at(&disabled, root.clone(), false).expect("disable");
    assert!(!report.unity_enabled);
    assert!(!report.gsettings_updated);

    // User CSS outside the markers survives; the block does not.
    let gtk4 = fs::read_to_string(paths.gtk4_css()).expect("gtk4 css");
    assert_eq!(gtk4, "/* user css */\n@define-color mine #123456;\n");
    // A gtk.css that held only the block is deleted, not left empty.
    assert!(
        !paths.gtk3_css().exists(),
        "an empty managed gtk.css must be removed"
    );

    // Re-enabling injects again, on top of the surviving user CSS.
    let report = sync_from_appearance_at(&enabled, root.clone(), false).expect("re-enable");
    assert!(report.unity_enabled);
    let gtk4 = fs::read_to_string(paths.gtk4_css()).expect("gtk4 css");
    assert!(gtk4.starts_with("/* user css */\n@define-color mine #123456;\n"));
    assert_eq!(gtk4.matches(css::BEGIN).count(), 1);
    assert!(paths.gtk3_css().exists());

    let _ = fs::remove_dir_all(root);
}

#[test]
fn disabling_an_already_clean_tree_is_a_no_op() {
    let root = temporary_root("disable-clean");
    let paths = Paths::at(&root);
    let disabled = Appearance {
        gtk_unity: false,
        ..Appearance::default()
    };
    let report = sync_from_appearance_at(&disabled, root.clone(), false).expect("disable");
    assert!(!report.unity_enabled);
    assert!(!paths.gtk4_css().exists());
    assert!(!paths.gtk3_css().exists());
    // Nothing of ours may push a dark preference while disabled.
    assert!(!paths.gtk4_settings().exists());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn unrelated_settings_ini_keys_survive_scheme_flips() {
    let root = temporary_root("ini");
    let paths = Paths::at(&root);
    fs::create_dir_all(root.join("gtk-3.0")).expect("mkdir");
    let original = "\
[Settings]
gtk-theme-name=Adwaita
gtk-icon-theme-name=Papirus
gtk-application-prefer-dark-theme=0

[Other]
keep=me
";
    fs::write(paths.gtk3_settings(), original).expect("seed");

    let dark = Appearance {
        color_scheme: ColorScheme::Dark,
        ..Appearance::default()
    };
    sync_with_paths(&dark, &paths, Some(true), false).expect("dark");
    let ini = fs::read_to_string(paths.gtk3_settings()).expect("ini");
    assert!(ini.contains("gtk-theme-name=Adwaita"));
    assert!(ini.contains("gtk-icon-theme-name=tupaicons"));
    assert!(ini.contains("gtk-font-name=Inter 10"));
    assert!(ini.contains("[Other]\nkeep=me"));
    assert!(ini.contains("gtk-application-prefer-dark-theme=1"));

    let light = Appearance {
        color_scheme: ColorScheme::Light,
        ..Appearance::default()
    };
    sync_with_paths(&light, &paths, Some(false), false).expect("light");
    let ini = fs::read_to_string(paths.gtk3_settings()).expect("ini");
    assert!(ini.contains("gtk-application-prefer-dark-theme=0"));
    assert!(ini.contains("gtk-theme-name=Adwaita"));
    assert!(ini.contains("gtk-font-name=Inter 10"));
    assert_eq!(ini.matches("gtk-application-prefer-dark-theme").count(), 1);
    assert_eq!(ini.matches("gtk-font-name").count(), 1);
    let _ = fs::remove_dir_all(root);
}

#[test]
fn system_scheme_with_explicit_override_stays_opaque_and_matches() {
    let root = temporary_root("system");
    let appearance = Appearance {
        accent: AccentColor::VIOLET,
        color_scheme: ColorScheme::System,
        tinted_surfaces: true,
        ..Appearance::default()
    };
    let report =
        sync_with_paths(&appearance, &Paths::at(&root), Some(false), false).expect("light system");
    assert!(!report.dark);
    let css = fs::read_to_string(root.join("gtk-4.0/gtk.css")).expect("css");
    assert!(css.contains(&AccentColor::VIOLET.tinted_tone(0.32, 0.935).to_hex()));
    // Every *palette* color stays opaque: external apps cannot draw DELIMA
    // glass. Shadows
    // and hover washes are the only alpha in the file.
    for line in css.lines().filter(|line| line.contains("@define-color")) {
        assert!(!line.contains("rgba("), "rgba color hole: {line}");
        assert!(!line.contains("alpha("), "alpha color hole: {line}");
    }
    let ini = fs::read_to_string(root.join("gtk-4.0/settings.ini")).expect("ini");
    assert!(ini.contains("gtk-application-prefer-dark-theme=0"));
    assert!(ini.contains("gtk-font-name=Inter 10"));
    assert!(ini.contains("gtk-icon-theme-name=tupaicons"));
    let _ = fs::remove_dir_all(root);
}
