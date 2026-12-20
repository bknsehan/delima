//! Bridge from the settings app to the external GTK theme sync.
//!
//! `tupai::ThemeManager` owns `appearance.conf`; every write it performs must
//! also refresh the GTK3/GTK4 files that non-Tupai applications read. The
//! sync itself guards against isolated runs (`DELIMA_APPEARANCE_FILE` without
//! an explicit `DELIMA_GTK_UNITY_CONFIG_HOME`), so tests never touch the real
//! `~/.config`.

use tupai::ThemeManager;

/// Pushes the manager's current appearance into the external GTK config.
pub fn sync_external_gtk(theme: &ThemeManager) {
    if let Err(error) = delima_gtk_unity::sync_from_appearance(&theme.appearance()) {
        eprintln!("delima-settings: could not sync external GTK themes: {error}");
    }
}

/// Syncs once, then follows every appearance and scheme change for the life of
/// the process.
pub fn follow_external_gtk(theme: &ThemeManager) {
    sync_external_gtk(theme);
    let on_appearance = theme.clone();
    theme.connect_appearance_changed(move || sync_external_gtk(&on_appearance));
    let on_scheme = theme.clone();
    theme.connect_scheme_changed(move |_| sync_external_gtk(&on_scheme));
}
