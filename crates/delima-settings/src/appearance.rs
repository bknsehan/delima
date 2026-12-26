//! Appearance & wallpaper page.

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use gtk::prelude::*;
use gtk::{
    Align, Box as GtkBox, Button, CheckButton, DrawingArea, DropDown, Entry, Label, Orientation,
    Scale,
};
use tupai::{
    AccentColor, ColorScheme, DEFAULT_ICON_THEME, DEFAULT_UI_FONT_FAMILY, IconBackground, IconStyle,
    PanelSize, SurfaceMode, ThemeManager, TupaiCard, TupaiColorWheelDialog, TupaiFileFilter, TupaiFilePicker,
    TupaiFilePickerMode, TupaiSwitch, WindowAnimation, style,
};

use delima_system::sound::{self, SoundEvent};

use delima_greeter::config::{
    GreeterConfig, SYSTEM_APPEARANCE_PATH, SYSTEM_CONFIG_PATH, set_desktop_wallpaper,
    system_wallpaper_candidates, system_wallpaper_path, update_greeter_wallpaper_at,
    user_config_path,
};
#[cfg(test)]
use delima_greeter::config::{load as load_greeter_config, save_atomic as save_greeter_config};
use delima_greeter::users::is_readable_file;
use delima_settings::dominant_vibrant_color;

use crate::ui::{card, heading, label, padded, row, wallpaper_summary};

/// Builds the Appearance page.
pub(crate) fn build(window: &tupai::TupaiWindow, theme: &ThemeManager) -> GtkBox {
    let page = padded();
    heading(&page, "Colors, fonts, icons, windows and desktop sounds.");
    // Top-to-bottom visual hierarchy: backdrop, palette/accent, glass, window
    // motion, then panel and sound chrome.

    page.append(palette_card(theme).widget());
    page.append(interface_font_card(theme).widget());
    page.append(icon_theme_card(theme).widget());
    page.append(icon_style_card(theme).widget());
    page.append(accent_card(window, theme).widget());
    page.append(surface_card(theme).widget());
    page.append(window_shape_card(theme).widget());
    page.append(window_animation_card(theme).widget());
    page.append(external_theme_card(theme).widget());
    page.append(panel_size_card(theme).widget());

    page.append(sound_card(theme).widget());
    page
}

/// External GTK Theme (`delima-gtk-unity`): style stock GTK apps or leave them
/// alone.
///
/// The switch only writes `appearance.conf`; `external.rs` watches the manager
/// and re-runs `sync_from_appearance`, which injects or strips
/// `gtk-{3,4}.0/gtk.css` in the same turn.
fn external_theme_card(theme: &ThemeManager) -> TupaiCard {
    let card = card(
        "Match GTK App Theme",
        Some(
            "Applies DELIMA's colors to GNOME and other GTK applications. \
             Turning this off restores their default theme while DELIMA apps keep \
             theirs; any custom CSS you added yourself is left untouched.",
        ),
    );
    let line = row(8);
    let title = label("Style External GTK Apps", None);
    title.set_wrap(false);
    title.set_hexpand(true);
    line.append(&title);
    let switch = TupaiSwitch::with_active(theme.gtk_unity());
    line.append(switch.widget());
    card.add(&line);

    let hint = label("", Some("tupai-caption"));
    card.add(&hint);
    hint.set_label(&external_theme_hint(theme.gtk_unity()));

    let syncing = Rc::new(Cell::new(false));
    {
        let theme = theme.clone();
        let hint = hint.clone();
        let syncing = syncing.clone();
        switch.connect_toggled(move |enabled| {
            if syncing.get() {
                return;
            }
            theme.set_gtk_unity(enabled);
            hint.set_label(&external_theme_hint(enabled));
        });
    }
    let watched = theme.clone();
    theme.connect_appearance_changed(move || {
        let enabled = watched.gtk_unity();
        hint.set_label(&external_theme_hint(enabled));
        if switch.is_active() == enabled {
            return;
        }
        syncing.set(true);
        switch.set_active(enabled);
        syncing.set(false);
    });
    card
}

/// One line naming what the external theme switch currently does.
fn external_theme_hint(enabled: bool) -> &'static str {
    if enabled {
        "On: GTK3, GTK4, and Libadwaita apps follow DELIMA's palette."
    } else {
        "Off: other GTK apps use their own default theme."
    }
}

/// Unified / Native plus the unified 1px hairline switch.
fn window_shape_card(theme: &ThemeManager) -> TupaiCard {
    let card = card(
        "Window Shape",
        Some(
            "How the compositor frames managed windows. Unified follows DELIMA's 8px \
             silhouette and optional 1px border; Native lets each app draw its own edges.",
        ),
    );
    // Only Unified and Native are offered; the legacy `sharp` spelling maps to
    // Unified on load.
    let shapes: Vec<_> = tupai::Appearance::window_shapes()
        .into_iter()
        .filter(|shape| !shape.as_str().eq_ignore_ascii_case("sharp"))
        .collect();
    let radios: Vec<(_, CheckButton)> = shapes
        .iter()
        .copied()
        .map(|shape| (shape, CheckButton::with_label(shape.label())))
        .collect();
    for (_, radio) in &radios[1..] {
        radio.set_group(Some(&radios[0].1));
    }
    for (shape, radio) in &radios {
        radio.set_halign(Align::Start);
        radio.set_active(theme.window_shape() == *shape);
        let theme = theme.clone();
        let shape = *shape;
        radio.connect_toggled(move |radio| {
            if radio.is_active() {
                theme.set_window_shape(shape);
            }
        });
        card.add(radio);
    }
    card.add(&label(
        &shapes
            .iter()
            .map(|shape| format!("{}: {}", shape.label(), shape.description()))
            .collect::<Vec<_>>()
            .join("  ·  "),
        Some("tupai-caption"),
    ));

    let border_row = row(8);
    border_row.set_halign(Align::Fill);
    let border_title = label("Unified 1px Border", None);
    border_title.set_wrap(false);
    border_title.set_hexpand(true);
    border_row.append(&border_title);
    let border_switch = TupaiSwitch::with_active(theme.window_border());
    border_row.append(border_switch.widget());
    card.add(&border_row);

    let border_switch_widget = border_switch.widget().clone();
    let initial = theme.window_shape();
    border_row.set_sensitive(!initial.is_native());
    border_switch_widget.set_sensitive(!initial.is_native());

    let syncing = Rc::new(Cell::new(false));
    {
        let theme = theme.clone();
        let syncing = syncing.clone();
        border_switch.connect_toggled(move |enabled| {
            if syncing.get() {
                return;
            }
            theme.set_window_border(enabled);
        });
    }

    let watched = theme.clone();
    let border_row_sync = border_row.clone();
    theme.connect_appearance_changed(move || {
        let shape = watched.window_shape();
        for (option, radio) in &radios {
            let active = shape == *option;
            if radio.is_active() != active {
                radio.set_active(active);
            }
        }
        let border = watched.window_border();
        if border_switch_widget.is_active() != border {
            syncing.set(true);
            border_switch_widget.set_active(border);
            syncing.set(false);
        }
        let sensitive = !shape.is_native();
        border_row_sync.set_sensitive(sensitive);
        border_switch_widget.set_sensitive(sensitive);
    });
    card
}

/// Smooth / Bouncy / Off, Reduce Motion, and Launch Placeholder toggles,
/// read live by `delima-compositor`.
fn window_animation_card(theme: &ThemeManager) -> TupaiCard {
    let card = card(
        "Window Animations",
        Some("How windows open, close and launch; the compositor picks changes up live."),
    );
    let radios: Vec<(WindowAnimation, CheckButton)> = WindowAnimation::ALL
        .iter()
        .map(|style| (*style, CheckButton::with_label(style.label())))
        .collect();
    for (_, radio) in &radios[1..] {
        radio.set_group(Some(&radios[0].1));
    }
    for (style, radio) in &radios {
        radio.set_halign(Align::Start);
        radio.set_active(theme.window_animation() == *style);
        let theme = theme.clone();
        let style = *style;
        radio.connect_toggled(move |radio| {
            if radio.is_active() {
                theme.set_window_animation(style);
            }
        });
        card.add(radio);
    }
    // The descriptions sit under the radios as one quiet line per style, so
    // the choice explains itself without a tooltip.
    card.add(&label(
        &WindowAnimation::ALL
            .iter()
            .map(|style| format!("{}: {}", style.label(), style.description()))
            .collect::<Vec<_>>()
            .join("  ·  "),
        Some("tupai-caption"),
    ));

    let syncing = Rc::new(Cell::new(false));

    let reduced_row = row(8);
    reduced_row.set_halign(Align::Fill);
    let reduced_title = label("Reduce Motion", None);
    reduced_title.set_wrap(false);
    reduced_title.set_hexpand(true);
    reduced_row.append(&reduced_title);
    let reduced_switch = TupaiSwitch::with_active(theme.reduced_motion());
    reduced_row.append(reduced_switch.widget());
    card.add(&reduced_row);
    card.add(&label(
        "Disable open/close and geometry transitions across the compositor.",
        Some("tupai-caption"),
    ));
    {
        let theme = theme.clone();
        let syncing = syncing.clone();
        reduced_switch.connect_toggled(move |active| {
            if syncing.get() {
                return;
            }
            theme.set_reduced_motion(active);
        });
    }

    let placeholder_row = row(8);
    placeholder_row.set_halign(Align::Fill);
    let placeholder_title = label("Window Launch Placeholders", None);
    placeholder_title.set_wrap(false);
    placeholder_title.set_hexpand(true);
    placeholder_row.append(&placeholder_title);
    let placeholder_switch = TupaiSwitch::with_active(theme.launch_placeholder());
    placeholder_row.append(placeholder_switch.widget());
    card.add(&placeholder_row);
    card.add(&label(
        "Show a placeholder card while an application is starting up.",
        Some("tupai-caption"),
    ));
    {
        let theme = theme.clone();
        let syncing = syncing.clone();
        placeholder_switch.connect_toggled(move |active| {
            if syncing.get() {
                return;
            }
            theme.set_launch_placeholder(active);
        });
    }

    let reduced_widget = reduced_switch.widget().clone();
    let placeholder_widget = placeholder_switch.widget().clone();
    let watched = theme.clone();
    theme.connect_appearance_changed(move || {
        for (style, radio) in &radios {
            radio.set_active(watched.window_animation() == *style);
        }
        let reduced = watched.reduced_motion();
        if reduced_widget.is_active() != reduced {
            syncing.set(true);
            reduced_widget.set_active(reduced);
            syncing.set(false);
        }
        let placeholder = watched.launch_placeholder();
        if placeholder_widget.is_active() != placeholder {
            syncing.set(true);
            placeholder_widget.set_active(placeholder);
            syncing.set(false);
        }
    });
    card
}

/// Desktop Sounds: the Sleepy Fox toggle and a test cue.
fn sound_card(theme: &ThemeManager) -> TupaiCard {
    let card = card(
        "Desktop Sounds (Sleepy Fox)",
        Some("Short cues for volume, notifications, the clipboard and session events."),
    );
    // Toggle and action share a row, but the label never wraps: a two-line
    // "Enable Sound Cues" beside the switch reads as two controls.
    let sounds = GtkBox::new(Orientation::Horizontal, 8);
    sounds.set_halign(Align::Fill);
    let title = label("Enable Sound Cues", None);
    title.set_wrap(false);
    title.set_hexpand(true);
    sounds.append(&title);
    let switch = TupaiSwitch::with_active(theme.sound_enabled());
    sounds.append(switch.widget());
    let test = Button::with_label("Test Sound");
    test.add_css_class(style::FLAT);
    test.set_tooltip_text(Some("Play the Sleepy Fox information cue"));
    sounds.append(&test);
    card.add(&sounds);

    let hint = label("", Some("tupai-caption"));
    card.add(&hint);
    hint.set_label(&sound_hint(theme));

    // The switch writes the shared file, so the shell silences itself on its
    // next cue instead of needing a restart.
    let syncing = Rc::new(Cell::new(false));
    {
        let theme = theme.clone();
        let hint = hint.clone();
        let syncing = syncing.clone();
        switch.connect_toggled(move |enabled| {
            if syncing.get() {
                return;
            }
            theme.set_sound_enabled(enabled);
            hint.set_label(&sound_hint(&theme));
        });
    }
    {
        let theme = theme.clone();
        let hint = hint.clone();
        test.connect_clicked(move |_| {
            // A cue is advisory: without a theme file or an audio backend the
            // button still answers, it just says so instead of staying silent.
            let enabled = theme.sound_enabled();
            let played =
                enabled && sound::play_event(&theme.sound_theme(), SoundEvent::DialogInformation);
            hint.set_label(test_sound_message(enabled, played));
        });
    }
    let watched = theme.clone();
    let hint_for_sync = hint.clone();
    theme.connect_appearance_changed(move || {
        if switch.is_active() != watched.sound_enabled() {
            syncing.set(true);
            switch.set_active(watched.sound_enabled());
            syncing.set(false);
        }
        hint_for_sync.set_label(&sound_hint(&watched));
    });
    card
}

/// Feedback for the Test Sound button.
///
/// Pure, so the three outcomes (silenced, played, no backend) are unit-tested
/// without an audio device.
fn test_sound_message(enabled: bool, played: bool) -> &'static str {
    match (enabled, played) {
        (false, _) => "Sound cues are off: enable them to hear the test cue.",
        (true, true) => "Played the information cue.",
        (true, false) => {
            "No audio backend or theme file found; nothing was played. \
             Install `pipewire-pulse`/`libcanberra` or the Sleepy Fox theme."
        }
    }
}

/// One line naming the active theme and whether it resolves on this machine.
///
/// The resolved path is deliberately not printed: it is a build-time detail,
/// and the dev checkout makes it very long.
fn sound_hint(theme: &ThemeManager) -> String {
    if !theme.sound_enabled() {
        return "Cues are off; the desktop stays silent.".to_string();
    }
    let theme_name = theme.sound_theme();
    match sound::resolve(&theme_name, SoundEvent::DialogInformation) {
        Some(_) => format!("Theme {theme_name} · ready"),
        None => format!("Theme {theme_name} · not installed on this machine"),
    }
}

/// Curated interface font families offered in the family dropdown.
const UI_FONT_PRESETS: [&str; 5] = [
    DEFAULT_UI_FONT_FAMILY,
    "Noto Sans",
    "Cantarell",
    "Adwaita Sans",
    "Sans",
];

/// Freedesktop icon theme candidates, in preference order.
const ICON_THEME_CANDIDATES: [&str; 4] = [
    DEFAULT_ICON_THEME,
    "Papirus",
    "Adwaita",
    "hicolor",
];

/// Interface font family and size, shared live with the shell via
/// `GtkSettings`.
///
/// The terminal keeps its own monospace setting; this only styles Tupai
/// chrome and the desktop shell. A family that is not installed is still
/// stored: Pango and GTK fall back gracefully.
fn interface_font_card(theme: &ThemeManager) -> TupaiCard {
    let card = card(
        "Interface Font",
        Some(
            "Font family and size for Tupai apps and the shell. Terminal keeps its own \
             monospace font; an uninstalled family falls back without error.",
        ),
    );

    let family_box = GtkBox::new(Orientation::Vertical, 4);
    family_box.append(&label("Font Family", Some("tupai-caption")));
    let family_row = row(8);
    family_row.set_halign(Align::Fill);
    let family_entry = Entry::new();
    family_entry.set_text(&theme.ui_font_family());
    family_entry.set_width_chars(18);
    family_entry.set_placeholder_text(Some(DEFAULT_UI_FONT_FAMILY));
    family_entry.set_hexpand(true);
    family_row.append(&family_entry);
    let preset_dropdown = DropDown::from_strings(&UI_FONT_PRESETS);
    preset_dropdown.set_halign(Align::End);
    let current_family = theme.ui_font_family();
    let initial_preset = UI_FONT_PRESETS
        .iter()
        .position(|preset| preset.eq_ignore_ascii_case(&current_family))
        .unwrap_or(0);
    preset_dropdown.set_selected(initial_preset as u32);
    family_row.append(&preset_dropdown);
    family_box.append(&family_row);
    card.add(&family_box);

    let (size_section, size_hint, size_slider) = slider_section(
        "Font Size",
        "Interface text size in points (8–18).",
        tupai::Appearance::UI_FONT_SIZE_MIN,
        tupai::Appearance::UI_FONT_SIZE_MAX,
        theme.ui_font_size(),
    );
    card.add(&size_section);
    size_hint.set_label(&font_size_hint(theme.ui_font_size()));

    let font_hint = label("", Some("tupai-caption"));
    font_hint.set_label(&ui_font_hint(theme));
    card.add(&font_hint);

    let syncing = Rc::new(Cell::new(false));
    {
        let theme = theme.clone();
        let syncing = syncing.clone();
        family_entry.connect_changed(move |entry| {
            if syncing.get() {
                return;
            }
            let text = entry.text();
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return;
            }
            if trimmed != theme.ui_font_family() {
                theme.set_ui_font_family(trimmed);
            }
        });
    }
    {
        let theme = theme.clone();
        let syncing = syncing.clone();
        let family_entry = family_entry.clone();
        preset_dropdown.connect_selected_notify(move |dropdown| {
            if syncing.get() {
                return;
            }
            let Some(family) = UI_FONT_PRESETS.get(dropdown.selected() as usize) else {
                return;
            };
            syncing.set(true);
            family_entry.set_text(family);
            syncing.set(false);
            theme.set_ui_font_family(family);
        });
    }
    {
        let theme = theme.clone();
        let size_hint = size_hint.clone();
        size_slider.connect_value_changed(move |scale| {
            let size = tupai::Appearance::clamp_ui_font_size(scale.value().round() as u8);
            theme.set_ui_font_size(size);
            size_hint.set_label(&font_size_hint(size));
        });
    }
    let watched = theme.clone();
    theme.connect_appearance_changed(move || {
        let family = watched.ui_font_family();
        if !family_entry.has_focus() && family_entry.text().trim() != family {
            syncing.set(true);
            family_entry.set_text(&family);
            syncing.set(false);
        }
        if let Some(index) = UI_FONT_PRESETS
            .iter()
            .position(|preset| preset.eq_ignore_ascii_case(&family))
            && preset_dropdown.selected() != index as u32
        {
            syncing.set(true);
            preset_dropdown.set_selected(index as u32);
            syncing.set(false);
        }
        let size = watched.ui_font_size();
        if size_slider.value().round() as u8 != size {
            size_slider.set_value(f64::from(size));
        }
        size_hint.set_label(&font_size_hint(size));
        font_hint.set_label(&ui_font_hint(&watched));
    });
    card
}

/// `10` renders as `10 pt`.
fn font_size_hint(size: u8) -> String {
    format!("{size} pt")
}

/// One-line summary of the active interface font.
fn ui_font_hint(theme: &ThemeManager) -> String {
    format!(
        "{} {} pt · terminal keeps its own monospace font.",
        theme.ui_font_family(),
        theme.ui_font_size()
    )
}

fn icon_style_card(theme: &ThemeManager) -> TupaiCard {
    let card = card(
        "Icon Style",
        Some("Adaptive highlights the panel, files and active controls. Accent also colors idle controls. Gradient colors the lines of Tupaicons app symbols."),
    );
    let styles = [
        IconStyle::Monochrome,
        IconStyle::Accent,
        IconStyle::Adaptive,
        IconStyle::Gradient,
    ];
    let dropdown = DropDown::from_strings(&["Monochrome", "Accent", "Adaptive", "Gradient"]);
    dropdown.set_halign(Align::Start);
    dropdown.update_property(&[gtk::accessible::Property::Label("Icon Style")]);
    let controls = row(12);
    controls.append(&dropdown);
    controls.append(&tupai::app_icons::image("delima-terminal", 32));
    let folder = gtk::Image::from_icon_name("folder-symbolic");
    folder.add_css_class("tupai-file-icon");
    folder.set_pixel_size(22);
    controls.append(&folder);
    let search = gtk::Image::from_icon_name("edit-find-symbolic");
    search.set_pixel_size(22);
    controls.append(&search);
    card.add(&controls);

    let backgrounds = [
        IconBackground::FollowStyle,
        IconBackground::Monochrome,
        IconBackground::Accent,
        IconBackground::Gradient,
    ];
    let background = DropDown::from_strings(&["Follow Icon Style", "Monochrome", "Accent", "Gradient"]);
    background.update_property(&[gtk::accessible::Property::Label("Icon Background")]);
    let background_row = row(12);
    background_row.append(&label("Icon Background", None));
    background_row.append(&background);
    card.add(&background_row);
    card.add(&label(
        "Applies to Tupaicons app icons. Colored backgrounds use a light or dark symbol for contrast.",
        Some("tupai-caption"),
    ));

    let setter = theme.clone();
    background.connect_selected_notify(move |dropdown| {
        if let Some(background) = backgrounds.get(dropdown.selected() as usize) {
            setter.set_icon_background(*background);
        }
    });
    let setter = theme.clone();
    dropdown.connect_selected_notify(move |dropdown| {
        if let Some(style) = styles.get(dropdown.selected() as usize) {
            setter.set_icon_style(*style);
        }
    });
    let watched = theme.clone();
    let sync = move || {
        if let Some(index) = styles.iter().position(|style| *style == watched.icon_style()) {
            dropdown.set_selected(index as u32);
        }
        if let Some(index) = backgrounds.iter().position(|value| *value == watched.icon_background()) {
            background.set_selected(index as u32);
        }
    };
    sync();
    theme.connect_appearance_changed(sync);
    card
}

/// Icon theme selector listing detected themes, with `tupaicons` default.
fn icon_theme_card(theme: &ThemeManager) -> TupaiCard {
    let card = card(
        "Icon Theme",
        Some(
            "Freedesktop icon theme used by Tupai apps and the shell; \
             Tupaicons is the DELIMA default and hicolor the standard fallback.",
        ),
    );
    let themes = detect_icon_themes(&theme.icon_theme());
    let labels: Vec<String> = themes
        .iter()
        .map(|name| {
            if name == DEFAULT_ICON_THEME {
                "Tupaicons (default)".to_string()
            } else {
                name.clone()
            }
        })
        .collect();
    let label_refs: Vec<&str> = labels.iter().map(String::as_str).collect();
    let dropdown = DropDown::from_strings(&label_refs);
    dropdown.set_halign(Align::Start);
    let current = theme.icon_theme();
    let selected = themes.iter().position(|name| *name == current).unwrap_or(0);
    dropdown.set_selected(selected as u32);
    card.add(&dropdown);

    let hint = label("", Some("tupai-caption"));
    hint.set_label(&icon_theme_hint(&theme.icon_theme()));
    card.add(&hint);

    let syncing = Rc::new(Cell::new(false));
    {
        let theme = theme.clone();
        let themes = themes.clone();
        let hint = hint.clone();
        let syncing = syncing.clone();
        dropdown.connect_selected_notify(move |dropdown| {
            if syncing.get() {
                return;
            }
            let Some(name) = themes.get(dropdown.selected() as usize) else {
                return;
            };
            if *name != theme.icon_theme() {
                theme.set_icon_theme(name);
            }
            hint.set_label(&icon_theme_hint(name));
        });
    }
    let watched = theme.clone();
    let themes_for_sync = themes;
    theme.connect_appearance_changed(move || {
        let name = watched.icon_theme();
        if let Some(index) = themes_for_sync.iter().position(|theme| *theme == name)
            && dropdown.selected() != index as u32
        {
            syncing.set(true);
            dropdown.set_selected(index as u32);
            syncing.set(false);
        }
        hint.set_label(&icon_theme_hint(&name));
    });
    card
}

/// One-line status for the active icon theme.
fn icon_theme_hint(name: &str) -> String {
    let installed = icon_theme_installed(name);
    let display = if name == DEFAULT_ICON_THEME {
        "Tupaicons"
    } else {
        name
    };
    if name == DEFAULT_ICON_THEME {
        if installed {
            format!("{display} (default) · installed")
        } else {
            format!("{display} (default) · bundled fallback")
        }
    } else if installed {
        format!("{display} · installed")
    } else {
        format!("{display} · not installed; GTK falls back to hicolor")
    }
}

/// Directories searched for Freedesktop icon themes.
fn icon_theme_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(data) = std::env::var_os("XDG_DATA_HOME") {
        roots.push(PathBuf::from(data).join("icons"));
    } else if let Some(home) = std::env::var_os("HOME") {
        roots.push(
            PathBuf::from(&home)
                .join(".local")
                .join("share")
                .join("icons"),
        );
    }
    if let Some(home) = std::env::var_os("HOME") {
        roots.push(PathBuf::from(home).join(".icons"));
    }
    roots.push(PathBuf::from("/usr/local/share/icons"));
    roots.push(PathBuf::from("/usr/share/icons"));
    // In a build tree the bundled themes live in `<repo>/assets/icons`.
    roots.push(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("assets")
            .join("icons"),
    );
    roots
}

/// Icon themes offered on this machine.
///
/// `tupaicons` is always listed first as the DELIMA default. Other curated
/// candidates appear when `index.theme` exists in one of the search roots; the
/// active theme is appended if it is a custom name not in the preset list.
fn detect_icon_themes(current: &str) -> Vec<String> {
    detect_icon_themes_in(&icon_theme_roots(), current)
}

fn detect_icon_themes_in(roots: &[PathBuf], current: &str) -> Vec<String> {
    let mut themes = vec![DEFAULT_ICON_THEME.to_string()];
    for candidate in ICON_THEME_CANDIDATES {
        if candidate == DEFAULT_ICON_THEME {
            continue;
        }
        if roots
            .iter()
            .any(|root| root.join(candidate).join("index.theme").is_file())
        {
            themes.push(candidate.to_string());
        }
    }
    let current = current.trim();
    if !current.is_empty() && !themes.iter().any(|theme| theme == current) {
        themes.push(current.to_string());
    }
    themes
}

/// Whether an icon theme's `index.theme` exists on disk.
fn icon_theme_installed(name: &str) -> bool {
    icon_theme_roots()
        .iter()
        .any(|root| root.join(name).join("index.theme").is_file())
}

/// Light / Dark / System radios, kept in step with every other app.
fn palette_card(theme: &ThemeManager) -> TupaiCard {
    let card = card(
        "Palette",
        Some("Applies to the whole desktop immediately."),
    );
    let light = CheckButton::with_label("Light");
    let dark = CheckButton::with_label("Dark");
    let system = CheckButton::with_label("System");
    dark.set_group(Some(&light));
    system.set_group(Some(&light));
    for radio in [&light, &dark, &system] {
        radio.set_halign(Align::Start);
        card.add(radio);
    }
    let sync = {
        let light = light.clone();
        let dark = dark.clone();
        let system = system.clone();
        move |scheme: ColorScheme| {
            light.set_active(scheme == ColorScheme::Light);
            dark.set_active(scheme == ColorScheme::Dark);
            system.set_active(scheme == ColorScheme::System);
        }
    };
    sync(theme.scheme());
    for (radio, scheme) in [
        (&light, ColorScheme::Light),
        (&dark, ColorScheme::Dark),
        (&system, ColorScheme::System),
    ] {
        let theme = theme.clone();
        radio.connect_toggled(move |radio| {
            if radio.is_active() {
                theme.set_scheme(scheme);
            }
        });
    }
    theme.connect_scheme_changed(sync);
    card
}

/// Transparent / Solid radios plus the Material tint switch.
fn surface_card(theme: &ThemeManager) -> TupaiCard {
    let card = card(
        "Surface Mode",
        Some(
            "Transparent keeps the chrome tinted by the desktop behind it; \
             Solid paints fully opaque chrome.",
        ),
    );
    let radios: Vec<(SurfaceMode, CheckButton)> = SurfaceMode::ALL
        .iter()
        .map(|mode| (*mode, CheckButton::with_label(mode.label())))
        .collect();
    for (_, radio) in &radios[1..] {
        radio.set_group(Some(&radios[0].1));
    }
    for (mode, radio) in &radios {
        radio.set_halign(Align::Start);
        radio.set_active(theme.surface_mode() == *mode);
        let theme = theme.clone();
        let mode = *mode;
        radio.connect_toggled(move |radio| {
            if radio.is_active() {
                theme.set_surface_mode(mode);
            }
        });
        card.add(radio);
    }

    let tinted = row(8);
    tinted.append(&label("Tinted Surfaces", None));
    let switch = TupaiSwitch::with_active(theme.tinted_surfaces());
    tinted.append(switch.widget());
    card.add(&tinted);

    // The second Solid tint source sits next to the one it competes with
    // instead of being buried on the Wallpaper page. It only means something
    // in Solid mode, so the row follows the mode radios like Glass Opacity
    // does. Enabling either switch clears the other in `ThemeManager`.
    let wallpaper_tint = row(8);
    wallpaper_tint.append(&label("Tint from Wallpaper", None));
    let wallpaper_switch = TupaiSwitch::with_active(theme.wallpaper_tint());
    wallpaper_tint.append(wallpaper_switch.widget());
    card.add(&wallpaper_tint);
    let wallpaper_hint = label(
        "Uses the wallpaper's ambient tone for solid chrome; turning it on \
         clears Tinted Surfaces, and Tinted Surfaces clears it.",
        Some("tupai-caption"),
    );
    card.add(&wallpaper_hint);

    // Surface Opacity only means something while the chrome is translucent.
    let (opacity_section, opacity_hint, opacity_slider) = slider_section(
        "Surface Opacity",
        "Controls how transparent translucent UI surfaces appear (no blur effect).",
        tupai::Appearance::GLASS_OPACITY_MIN,
        tupai::Appearance::GLASS_OPACITY_MAX,
        theme.glass_opacity(),
    );
    card.add(&opacity_section);

    {
        let theme = theme.clone();
        let opacity_hint = opacity_hint.clone();
        opacity_slider.connect_value_changed(move |scale| {
            let value = scale.value().round() as u8;
            theme.set_glass_opacity(value);
            opacity_hint.set_label(&percent_hint(value));
        });
    }
    opacity_hint.set_label(&percent_hint(theme.glass_opacity()));

    // Glass Opacity is Transparent-only, while the wallpaper tint is
    // Solid-only: each row appears beside the mode that reads it.
    let sync_visibility = {
        let opacity_section = opacity_section.clone();
        let wallpaper_tint = wallpaper_tint.clone();
        let wallpaper_hint = wallpaper_hint.clone();
        move |mode: SurfaceMode| {
            opacity_section.set_visible(mode.translucent());
            let solid = mode == SurfaceMode::Solid;
            wallpaper_tint.set_visible(solid);
            wallpaper_hint.set_visible(solid);
        }
    };
    sync_visibility(theme.surface_mode());
    for (mode, radio) in &radios {
        let sync_visibility = sync_visibility.clone();
        let mode = *mode;
        radio.connect_toggled(move |radio| {
            if radio.is_active() {
                sync_visibility(mode);
            }
        });
    }

    let syncing = Rc::new(Cell::new(false));
    {
        let theme = theme.clone();
        let syncing = syncing.clone();
        switch.connect_toggled(move |enabled| {
            if !syncing.get() {
                theme.set_tinted_surfaces(enabled);
            }
        });
    }
    {
        let theme = theme.clone();
        let syncing = syncing.clone();
        wallpaper_switch.connect_toggled(move |enabled| {
            if !syncing.get() {
                theme.set_wallpaper_tint(enabled);
            }
        });
    }
    let watched = theme.clone();
    let radios_for_sync = radios.clone();
    let sync_visibility = sync_visibility.clone();
    let opacity_slider = opacity_slider.clone();
    theme.connect_appearance_changed(move || {
        for (mode, radio) in &radios_for_sync {
            radio.set_active(watched.surface_mode() == *mode);
        }
        sync_visibility(watched.surface_mode());
        let opacity = watched.glass_opacity();
        if opacity_slider.value().round() as u8 != opacity {
            opacity_slider.set_value(f64::from(opacity));
        }
        // Both tint switches follow the shared file, including the clear that
        // `set_tinted_surfaces`/`set_wallpaper_tint` perform on the other one.
        for (widget, active) in [
            (&switch, watched.tinted_surfaces()),
            (&wallpaper_switch, watched.wallpaper_tint()),
        ] {
            if widget.is_active() != active {
                syncing.set(true);
                widget.set_active(active);
                syncing.set(false);
            }
        }
    });
    card
}

/// A labelled slider with a live value readout.
fn slider_section(
    title: &str,
    description: &str,
    min: u8,
    max: u8,
    value: u8,
) -> (GtkBox, Label, Scale) {
    let section = GtkBox::new(Orientation::Vertical, 4);
    let header = row(8);
    header.append(&label(title, None));
    let hint = label("", Some("tupai-caption"));
    header.append(&hint);
    section.append(&header);
    section.append(&label(description, Some("tupai-caption")));

    let slider = Scale::with_range(Orientation::Horizontal, f64::from(min), f64::from(max), 1.0);
    slider.set_value(f64::from(value));
    slider.set_hexpand(true);
    slider.set_draw_value(false);
    // Integer steps only: a half-pixel opacity is meaningless to the palette.
    slider.set_round_digits(0);
    section.append(&slider);
    (section, hint, slider)
}

/// `68` renders as `68%`.
fn percent_hint(percent: u8) -> String {
    format!("{percent}%")
}

/// Independent numeric controls for panel height, taskbar icon size and launcher scale.
fn panel_size_card(theme: &ThemeManager) -> TupaiCard {
    use tupai::Appearance;

    let card = card(
        "Panel & Launcher",
        Some(
            "Adjust panel height, taskbar icon size, and launcher scale directly. \
             Every change previews live and is persisted.",
        ),
    );

    let height = u8::try_from(theme.panel_height())
        .unwrap_or(Appearance::PANEL_HEIGHT_MIN)
        .clamp(Appearance::PANEL_HEIGHT_MIN, Appearance::PANEL_HEIGHT_MAX);
    let icon = theme
        .panel_icon_size()
        .clamp(1, i32::from(Appearance::max_panel_icon_for_height(height))) as u8;
    let numeric_row = |title: &str, description: &str, min: u8, max: u8, value: u8, unit: &str| {
        let section = GtkBox::new(Orientation::Vertical, 4);
        let line = row(10);
        line.set_halign(Align::Fill);
        let copy = GtkBox::new(Orientation::Vertical, 2);
        copy.set_hexpand(true);
        copy.append(&label(title, None));
        copy.append(&label(description, Some("tupai-caption")));
        line.append(&copy);

        let spin = gtk::SpinButton::with_range(f64::from(min), f64::from(max), 1.0);
        spin.set_numeric(true);
        spin.set_digits(0);
        spin.set_value(f64::from(value));
        spin.set_valign(Align::Center);
        spin.update_property(&[gtk::accessible::Property::Label(title)]);
        line.append(&spin);
        let unit_label = label(unit, Some("tupai-caption"));
        unit_label.set_valign(Align::Center);
        line.append(&unit_label);
        section.append(&line);
        (section, spin)
    };

    let (height_section, height_spin) = numeric_row(
        "Panel Height",
        "Logical pixels reserved at the bottom of every display (34–128 px).",
        Appearance::PANEL_HEIGHT_MIN,
        Appearance::PANEL_HEIGHT_MAX,
        height,
        "px",
    );
    card.add(&height_section);

    let (icon_section, icon_spin) = numeric_row(
        "Panel Icon Size",
        "Taskbar icon size in logical pixels (14–64 px); at least 8 px of bar stays above and below it.",
        Appearance::PANEL_ICON_SIZE_MIN,
        Appearance::max_panel_icon_for_height(height),
        icon,
        "px",
    );
    card.add(&icon_section);

    let (scale_section, scale_spin) = numeric_row(
        "Launcher Scale",
        "Start Sheet tiles and icons (80–250%). Scrolls when it reaches the display's work area.",
        Appearance::LAUNCHER_SCALE_MIN,
        Appearance::LAUNCHER_SCALE_MAX,
        theme.launcher_scale(),
        "%",
    );
    card.add(&scale_section);

    let reset = Button::with_label("Reset Panel & Launcher");
    reset.add_css_class(style::FLAT);
    reset.set_halign(Align::Start);
    reset.set_tooltip_text(Some(
        "Return to the Standard panel preset and the 100% launcher scale",
    ));
    card.add(&reset);

    let syncing = Rc::new(Cell::new(false));
    {
        let theme = theme.clone();
        let icon_spin = icon_spin.clone();
        let syncing = syncing.clone();
        height_spin.connect_value_changed(move |spin| {
            let value = spin.value().round() as u8;
            let value = value.clamp(
                Appearance::PANEL_HEIGHT_MIN,
                Appearance::PANEL_HEIGHT_MAX,
            );
            if syncing.get() {
                return;
            }
            theme.set_panel_height(Some(value));
            let ceiling = Appearance::max_panel_icon_for_height(value);
            icon_spin.adjustment().set_upper(f64::from(ceiling));
            let current = u8::try_from(theme.panel_icon_size()).unwrap_or(ceiling);
            if current > ceiling {
                theme.set_panel_icon_size(Some(ceiling));
            }
        });
    }
    {
        let theme = theme.clone();
        let syncing = syncing.clone();
        icon_spin.connect_value_changed(move |spin| {
            let value = spin.value().round() as u8;
            if !syncing.get() {
                theme.set_panel_icon_size(Some(value));
            }
        });
    }
    {
        let theme = theme.clone();
        let syncing = syncing.clone();
        scale_spin.connect_value_changed(move |spin| {
            let value = spin.value().round() as u8;
            if !syncing.get() {
                theme.set_launcher_scale(value);
            }
        });
    }
    {
        let theme = theme.clone();
        reset.connect_clicked(move |_| {
            theme.set_panel_size(PanelSize::Standard);
            theme.set_panel_height(None);
            theme.set_panel_icon_size(None);
            theme.set_launcher_scale(Appearance::DEFAULT_LAUNCHER_SCALE);
        });
    }

    // Another process (or the reset button) is the source of truth: pull every
    // control back without echoing the change as a fresh write.
    let watched = theme.clone();
    theme.connect_appearance_changed(move || {
        syncing.set(true);
        let height = u8::try_from(watched.panel_height())
            .unwrap_or(Appearance::PANEL_HEIGHT_MIN)
            .clamp(Appearance::PANEL_HEIGHT_MIN, Appearance::PANEL_HEIGHT_MAX);
        if height_spin.value().round() as u8 != height {
            height_spin.set_value(f64::from(height));
        }
        let ceiling = Appearance::max_panel_icon_for_height(height);
        icon_spin.adjustment().set_upper(f64::from(ceiling));
        let icon = watched.panel_icon_size().clamp(1, i32::from(ceiling)) as u8;
        if icon_spin.value().round() as u8 != icon {
            icon_spin.set_value(f64::from(icon));
        }
        let scale = watched.launcher_scale();
        if scale_spin.value().round() as u8 != scale {
            scale_spin.set_value(f64::from(scale));
        }
        syncing.set(false);
    });
    card
}

/// `38` renders as `38 px`.
fn px_hint(px: u8) -> String {
    format!("{px} px")
}

/// Accent presets, the unrestricted `#RRGGBB` field and the color wheel.
fn accent_card(window: &tupai::TupaiWindow, theme: &ThemeManager) -> TupaiCard {
    let card = card(
        "Primary Accent",
        Some("Any 24-bit color: pick a preset, open the wheel, or type a hex value."),
    );
    let swatches = GtkBox::new(Orientation::Horizontal, 6);
    for (name, color) in AccentColor::PRESETS {
        swatches.append(&accent_swatch(name, color, theme));
    }
    card.add(&swatches);

    let hex_row = row(8);
    let entry = Entry::new();
    entry.set_placeholder_text(Some("#RRGGBB"));
    entry.set_text(&theme.accent().to_hex());
    entry.set_width_chars(9);
    entry.set_max_width_chars(10);
    hex_row.append(&entry);

    // The wheel is the discoverable path: nobody should have to memorize a
    // hex code to pick an accent.
    let wheel_button = Button::with_label("Color Wheel…");
    wheel_button.add_css_class(style::FLAT);
    wheel_button.set_tooltip_text(Some("Pick an accent on a hue ring"));
    hex_row.append(&wheel_button);

    let summary = label("", Some("tupai-caption"));
    hex_row.append(&summary);
    card.add(&hex_row);

    {
        let theme = theme.clone();
        let window = window.clone();
        wheel_button.connect_clicked(move |_| {
            let dialog = TupaiColorWheelDialog::new(Some(window.window()), theme.accent());
            let theme = theme.clone();
            dialog.connect_applied(move |color| theme.set_accent(color));
            dialog.present();
        });
    }

    let syncing = Rc::new(Cell::new(false));
    {
        let theme = theme.clone();
        let syncing = syncing.clone();
        let entry = entry.clone();
        entry.connect_changed(move |entry| {
            if syncing.get() {
                return;
            }
            let text = entry.text();
            match AccentColor::from_hex(&text) {
                Some(color) => {
                    entry.remove_css_class("tupai-invalid");
                    theme.set_accent(color);
                }
                None if text.trim().is_empty() => entry.remove_css_class("tupai-invalid"),
                None => entry.add_css_class("tupai-invalid"),
            }
        });
    }
    let summary_text = |theme: &ThemeManager| {
        format!(
            "{} · {}",
            theme.surface_mode().label(),
            theme.accent().to_hex()
        )
    };
    summary.set_label(&summary_text(theme));
    let watched = theme.clone();
    theme.connect_appearance_changed(move || {
        syncing.set(true);
        let text = watched.accent().to_hex();
        if entry.text() != text {
            entry.set_text(&text);
        }
        entry.remove_css_class("tupai-invalid");
        summary.set_label(&summary_text(&watched));
        syncing.set(false);
    });
    card
}

/// Whether the login screen can already read/share `wallpaper`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum LoginWallpaperShareState {
    NoWallpaper,
    Missing(PathBuf),
    Shared(PathBuf),
    NeedsSync(PathBuf),
}

impl LoginWallpaperShareState {
    pub(crate) fn message(&self) -> String {
        match self {
            Self::NoWallpaper => {
                "Login Screen follows your desktop appearance wallpaper when one is staged."
                    .to_string()
            }
            Self::Missing(path) => format!(
                "The wallpaper file is missing on disk ({}), so it cannot be shared.",
                path.display()
            ),
            Self::Shared(path) => format!(
                "Login Screen already has a readable copy ({}) — it uses this wallpaper at boot.",
                path.display()
            ),
            Self::NeedsSync(path) => format!(
                "Login Screen cannot read {} yet. Click “Share Wallpaper with Login Screen” for a 1-click pkexec sync.",
                path.display()
            ),
        }
    }

    pub(crate) fn needs_sync(&self) -> bool {
        matches!(self, Self::NeedsSync(_))
    }
}

/// Pure login-screen wallpaper share status, used by the Appearance card and
/// unit tests with injected system paths.
#[must_use]
pub(crate) fn login_wallpaper_share_state(
    wallpaper: Option<&Path>,
    home: Option<&Path>,
    system_greeter_conf: &Path,
    system_appearance_conf: &Path,
    system_wallpapers: &[PathBuf],
) -> LoginWallpaperShareState {
    let Some(wallpaper) = wallpaper else {
        return LoginWallpaperShareState::NoWallpaper;
    };
    if !wallpaper.is_file() {
        return LoginWallpaperShareState::Missing(wallpaper.to_path_buf());
    }
    let configured = std::fs::read_to_string(system_greeter_conf)
        .ok()
        .and_then(|text| GreeterConfig::parse(&text).wallpaper)
        .filter(|path| is_readable_file(path));
    let appearance = std::fs::read_to_string(system_appearance_conf)
        .ok()
        .and_then(|text| tupai::Appearance::parse(&text).wallpaper)
        .filter(|path| is_readable_file(path));
    let staged_candidate = system_wallpapers
        .iter()
        .find(|candidate| is_readable_file(candidate))
        .cloned();
    let effective = configured.or(staged_candidate).or(appearance);
    let expected_name = system_wallpaper_path(wallpaper)
        .and_then(|path| path.file_name().map(std::ffi::OsString::from));
    let shared_effective = effective.filter(|effective| {
        let matches_staged_name = expected_name.as_deref() == effective.file_name()
            && system_wallpapers
                .iter()
                .any(|candidate| candidate == effective);
        effective == wallpaper || matches_staged_name
    });
    if let Some(effective) = shared_effective {
        return LoginWallpaperShareState::Shared(effective);
    }
    let _ = home;
    LoginWallpaperShareState::NeedsSync(wallpaper.to_path_buf())
}

fn set_user_greeter_wallpaper(new_desktop: Option<&Path>) -> Result<(), String> {
    update_greeter_wallpaper_at(&user_config_path(), None, new_desktop, true).map(|_| ())
}

fn user_home_path() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
}

fn slideshow_controls(card: &TupaiCard, theme: &ThemeManager, hint: &Label) {
    use tupai::WallpaperTransition;
    const SECONDS: [u32; 5] = [0, 300, 900, 1800, 3600];
    let list = GtkBox::new(Orientation::Vertical, 4);
    let scroll = gtk::ScrolledWindow::builder()
        .child(&list)
        .propagate_natural_height(true)
        .max_content_height(160)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .build();
    card.add(&scroll);
    let controls = row(8);
    let next = Button::with_label("Next Now");
    let interval = DropDown::from_strings(&["Off / Manual", "5 min", "15 min", "30 min", "1 hour"]);
    let effect = DropDown::from_strings(&["Off (Instant)", "Crossfade", "Slide Left", "Slide Up"]);
    interval.set_tooltip_text(Some("Change wallpaper automatically"));
    effect.set_tooltip_text(Some(
        "Transition between wallpapers when animations are enabled",
    ));
    let previous = Button::with_label("Previous");
    let manager = theme.clone();
    previous.connect_clicked(move |_| {
        let mut a = manager.appearance();
        a.wallpaper_playlist.reverse();
        if let Some(p) = a.next_wallpaper() {
            let _ = set_desktop_wallpaper(&manager, Some(p));
        }
    });
    controls.append(&previous);
    controls.append(&next);
    controls.append(&interval);
    controls.append(&effect);
    card.add(&controls);
    card.add(&crate::workspaces::toggle(
        "Shuffle automatic wallpaper changes",
        "shuffle",
    ));
    let refresh = {
        let theme = theme.clone();
        let hint = hint.clone();
        let interval = interval.clone();
        let effect = effect.clone();

        let next = next.clone();
        let displayed = std::cell::RefCell::new(None);
        move || {
            let items = theme.wallpaper_playlist();
            scroll.set_visible(!items.is_empty());
            next.set_sensitive(items.len() > 1);

            interval.set_selected(
                SECONDS
                    .iter()
                    .position(|s| *s == theme.wallpaper_interval_secs())
                    .map_or(gtk::INVALID_LIST_POSITION, |i| i as u32),
            );
            effect.set_selected(theme.wallpaper_transition() as u32);
            let active = theme.wallpaper();
            if displayed
                .borrow()
                .as_ref()
                .is_some_and(|(paths, current)| paths == &items && current == &active)
            {
                return;
            }
            displayed.replace(Some((items.clone(), active.clone())));
            while let Some(child) = list.first_child() {
                list.remove(&child);
            }
            for (index, path) in items.iter().enumerate() {
                let line = GtkBox::new(Orientation::Horizontal, 6);
                let thumb = gtk::Picture::new();
                thumb.set_content_fit(gtk::ContentFit::Cover);
                thumb.set_size_request(82, 48);
                let apply = Button::new();
                apply.set_child(Some(&thumb));
                apply.set_tooltip_text(Some("Use this wallpaper"));
                line.append(&apply);
                let manager = theme.clone();
                let selected = path.clone();
                apply.connect_clicked(move |_| {
                    if selected.is_file() {
                        let _ = set_desktop_wallpaper(&manager, Some(selected.clone()));
                    }
                });
                let source = gtk::DragSource::new();
                source.set_actions(gtk::gdk::DragAction::MOVE);
                source.connect_prepare(move |_, _, _| {
                    Some(gtk::gdk::ContentProvider::for_value(
                        &(index as u32).to_value(),
                    ))
                });
                line.add_controller(source);
                let target = gtk::DropTarget::new(u32::static_type(), gtk::gdk::DragAction::MOVE);
                let manager = theme.clone();
                target.connect_drop(move |_, value, _, _| {
                    let Ok(src) = value.get::<u32>() else {
                        return false;
                    };
                    let mut items = manager.wallpaper_playlist();
                    let src = src as usize;
                    if src >= items.len() || index >= items.len() {
                        return false;
                    }
                    let p = items.remove(src);
                    items.insert(index, p);
                    manager.set_wallpaper_playlist(items);
                    true
                });
                line.add_controller(target);
                let file = path.clone();
                let weak = thumb.downgrade();
                let adjustment = scroll.vadjustment();
                let adj = adjustment.clone();
                let load = Rc::new(move || {
                    let Some(pic) = weak.upgrade() else { return };
                    if pic.paintable().is_some() || !pic.is_mapped() {
                        return;
                    }
                    let Some(ancestor) = pic.ancestor(gtk::Viewport::static_type()) else {
                        return;
                    };
                    if let Some(bounds) = pic.compute_bounds(&ancestor)
                        && (bounds.y() > adj.page_size() as f32 + 80. || bounds.y() < -130.)
                    {
                        return;
                    }
                    if let Ok(buf) =
                        gtk::gdk::gdk_pixbuf::Pixbuf::from_file_at_scale(&file, 164, 96, true)
                    {
                        let texture = gtk::gdk::MemoryTexture::new(
                            buf.width(),
                            buf.height(),
                            if buf.has_alpha() {
                                gtk::gdk::MemoryFormat::R8g8b8a8
                            } else {
                                gtk::gdk::MemoryFormat::R8g8b8
                            },
                            &buf.read_pixel_bytes(),
                            buf.rowstride() as usize,
                        );
                        pic.set_paintable(Some(&texture));
                    }
                });
                let check = load.clone();
                thumb.connect_map(move |_| {
                    let check = check.clone();
                    gtk::glib::idle_add_local_once(move || check());
                });
                let id = adjustment.connect_value_changed(move |_| load());
                let weak = adjustment.downgrade();
                thumb.add_weak_ref_notify_local(move || {
                    if let Some(a) = weak.upgrade() {
                        a.disconnect(id)
                    }
                });
                let name = label(
                    &path.file_name().unwrap_or_default().to_string_lossy(),
                    None,
                );
                name.set_hexpand(true);
                name.set_xalign(0.);
                name.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
                name.set_tooltip_text(Some(&path.display().to_string()));
                if active.as_ref() == Some(path) {
                    name.add_css_class("heading");
                    line.append(&label("●", None));
                }
                line.append(&name);
                for (title, delta, enabled) in [
                    ("↑", -1, index > 0),
                    ("↓", 1, index + 1 < items.len()),
                    ("Remove", 0, true),
                ] {
                    let button = Button::with_label(title);
                    button.set_sensitive(enabled);
                    let theme = theme.clone();
                    let hint = hint.clone();
                    button.connect_clicked(move |_| {
                        let mut items = theme.wallpaper_playlist();
                        if delta == 0 {
                            let removed = items.remove(index);
                            let replace = theme.wallpaper().as_ref() == Some(&removed);
                            let new = items
                                .iter()
                                .cycle()
                                .skip(index)
                                .take(items.len())
                                .find(|p| p.is_file())
                                .cloned();
                            theme.set_wallpaper_playlist(items);
                            if replace && let Err(error) = set_desktop_wallpaper(&theme, new) {
                                hint.set_label(&error);
                            }
                        } else {
                            items.swap(index, index.saturating_add_signed(delta));
                            theme.set_wallpaper_playlist(items);
                        }
                    });
                    line.append(&button);
                }
                list.append(&line);
            }
        }
    };
    refresh();
    theme.connect_appearance_changed(refresh);

    let manager = theme.clone();
    interval.connect_selected_notify(move |dropdown| {
        if let Some(seconds) = SECONDS.get(dropdown.selected() as usize) {
            manager.set_wallpaper_interval_secs(*seconds);
        }
    });
    let manager = theme.clone();
    effect.connect_selected_notify(move |dropdown| {
        if let Some(value) = WallpaperTransition::ALL.get(dropdown.selected() as usize) {
            manager.set_wallpaper_transition(*value);
        }
    });
    let manager = theme.clone();
    let hint = hint.clone();
    next.connect_clicked(move |_| {
        if let Some(path) = manager.appearance().next_wallpaper() {
            if let Err(error) = set_desktop_wallpaper(&manager, Some(path)) {
                hint.set_label(&error);
            }
        } else {
            hint.set_label("No other wallpaper is available on disk.");
        }
    });
}

/// Wallpaper picker plus the auto-accent extractor.
fn wallpaper_card(window: &tupai::TupaiWindow, theme: &ThemeManager) -> TupaiCard {
    let card = card(
        "Wallpaper",
        Some("The desktop backdrop; the shell repaints it live when this changes."),
    );
    let path_label = label("", Some("tupai-caption"));
    card.add(&path_label);
    let share_status = label("", Some("tupai-caption"));
    card.add(&share_status);

    let refresh_share: Rc<dyn Fn()> = {
        let theme = theme.clone();
        let share_status = share_status.clone();
        Rc::new(move || {
            let state = login_wallpaper_share_state(
                theme.wallpaper().as_deref(),
                user_home_path().as_deref(),
                Path::new(SYSTEM_CONFIG_PATH),
                Path::new(SYSTEM_APPEARANCE_PATH),
                &system_wallpaper_candidates(),
            );
            share_status.set_label(&state.message());
            if state.needs_sync() {
                share_status.add_css_class("tupai-inline-warning");
            } else {
                share_status.remove_css_class("tupai-inline-warning");
            }
        })
    };
    refresh_share();

    let refresh_label: Rc<dyn Fn()> = {
        let theme = theme.clone();
        let path_label = path_label.clone();
        let refresh_share = refresh_share.clone();
        Rc::new(move || {
            let wallpaper = theme.wallpaper();
            path_label.set_label(&wallpaper_summary(&theme));
            if wallpaper.as_deref().is_some_and(|path| !path.is_file()) {
                path_label.remove_css_class("tupai-caption");
                path_label.add_css_class("tupai-inline-warning");
                path_label.set_tooltip_text(Some("The saved wallpaper file is missing on disk."));
            } else {
                path_label.remove_css_class("tupai-inline-warning");
                path_label.add_css_class("tupai-caption");
                path_label.set_tooltip_text(None);
            }
            refresh_share();
        })
    };
    refresh_label();
    {
        let refresh_label = refresh_label.clone();
        theme.connect_changed(move |_| refresh_label());
    }
    {
        let refresh_label = refresh_label.clone();
        theme.connect_appearance_changed(move || refresh_label());
    }

    let actions = row(8);
    let choose = Button::with_label("Choose Image…");
    choose.add_css_class(style::SECONDARY);
    let auto = Button::with_label("Accent from Wallpaper");
    auto.add_css_class(style::FLAT);
    let clear = Button::with_label("Use Built-in Gradient");
    clear.add_css_class(style::FLAT);
    let add = Button::with_label("Add Wallpapers…");
    add.add_css_class(style::SECONDARY);
    actions.append(&choose);
    actions.append(&add);
    let folder = Button::with_label("Add folder…");
    actions.append(&folder);
    {
        let window = window.clone();
        let manager = theme.clone();
        folder.connect_clicked(move |_| {
            let picker =
                TupaiFilePicker::new(Some(window.window()), TupaiFilePickerMode::OpenFolders);
            let manager = manager.clone();
            picker.connect_accept(move |paths| {
                let Some(dir) = paths.first() else { return };
                let mut images: Vec<_> = std::fs::read_dir(dir)
                    .into_iter()
                    .flatten()
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| {
                        p.is_file()
                            && p.extension().is_some_and(|e| {
                                matches!(
                                    e.to_string_lossy().to_lowercase().as_str(),
                                    "jpg" | "jpeg" | "webp" | "png" | "avif"
                                )
                            })
                    })
                    .collect();
                images.sort();
                let mut items = manager.wallpaper_playlist();
                for p in images {
                    if !items.contains(&p) {
                        items.push(p);
                    }
                }
                let first = items.first().cloned();
                manager.set_wallpaper_playlist(items);
                if manager.wallpaper().is_none() && first.is_some() {
                    let _ = set_desktop_wallpaper(&manager, first);
                }
            });
            picker.present();
        });
    }
    card.add(&actions);
    let single = row(8);
    single.append(&auto);
    single.append(&clear);
    card.add(&single);

    let hint = label("", Some("tupai-caption"));
    card.add(&hint);

    let share_actions = row(8);
    let share = Button::with_label("Share Wallpaper with Login Screen");
    share.add_css_class(style::SECONDARY);
    share_actions.append(&share);
    card.add(&share_actions);

    slideshow_controls(&card, theme, &hint);

    // The picker writes the path into the shared appearance file, so the shell
    // repaints through its own monitor event.
    for (choose, multiple) in [(choose, false), (add, true)] {
        let theme = theme.clone();
        let window = window.clone();
        let refresh_label = refresh_label.clone();
        let hint = hint.clone();
        choose.connect_clicked(move |_| {
            let picker =
                TupaiFilePicker::new(Some(window.window()), TupaiFilePickerMode::OpenFiles);
            picker.set_select_multiple(multiple);
            picker.set_title(if multiple { "Add wallpapers" } else { "Choose a wallpaper" });
            picker.set_filters(&[TupaiFileFilter {
                label: "Images".to_string(),
                patterns: ["*.png", "*.jpg", "*.jpeg", "*.webp", "*.avif"]
                    .into_iter()
                    .map(str::to_string)
                    .collect(),
            }]);
            if let Some(parent) = theme.wallpaper().as_deref().and_then(Path::parent) {
                picker.set_initial_folder(parent);
            }
            let theme = theme.clone();
            let refresh_label = refresh_label.clone();
            let hint = hint.clone();
            picker.connect_accept(move |paths| {
                let Some(first) = paths.first().cloned() else { return };
                let active = if multiple {
                    let mut items = theme.wallpaper_playlist();
                    if items.is_empty() {
                        items.extend(theme.wallpaper().filter(|p| p.is_file()));
                    }
                    for path in paths {
                        if !items.contains(&path) {
                            items.push(path);
                        }
                    }
                    let active = theme.wallpaper()
                        .filter(|path| items.contains(path) && path.is_file())
                        .unwrap_or(first);
                    theme.set_wallpaper_playlist(items);
                    active
                } else {
                    theme.set_wallpaper_playlist(Vec::new());
                    first
                };
                match set_desktop_wallpaper(&theme, Some(active)) {
                    Ok(true) => hint.set_label(
                        "Saved desktop wallpaper and synced your user login-screen wallpaper.",
                    ),
                    Ok(false) => hint.set_label(
                        "Saved desktop wallpaper (your login screen keeps its separate wallpaper override).",
                    ),
                    Err(error) => hint.set_label(&format!(
                        "Saved desktop wallpaper; could not sync login screen config: {error}"
                    )),
                }
                refresh_label();
            });
            picker.present();
        });
    }
    {
        let theme = theme.clone();
        let refresh_label = refresh_label.clone();
        let hint = hint.clone();
        clear.connect_clicked(move |_| {
            theme.set_wallpaper_playlist(Vec::new());
            match set_desktop_wallpaper(&theme,None) {
                Ok(true) => hint.set_label(
                    "Cleared desktop wallpaper and synced your user login-screen wallpaper.",
                ),
                Ok(false) => hint.set_label(
                    "Cleared desktop wallpaper (your login screen keeps its separate wallpaper override).",
                ),
                Err(error) => hint.set_label(&format!(
                    "Cleared desktop wallpaper; could not sync login screen config: {error}"
                )),
            }
            refresh_label();
        });
    }
    {
        let theme = theme.clone();
        let share_status = share_status.clone();
        let refresh_share = refresh_share.clone();
        let share_weak = share.downgrade();
        share.connect_clicked(move |_| {
            let wallpaper = theme.wallpaper();
            if let Err(error) = set_user_greeter_wallpaper(wallpaper.as_deref()) {
                share_status.set_label(&format!(
                    "Could not sync your user login-screen config: {error}"
                ));
                return;
            }
            refresh_share();
            if delima_system::mock() {
                share_status.set_label(
                    "Mock mode: synced user greeter.conf; skipped pkexec system staging.",
                );
                return;
            }
            let Some(button) = share_weak.upgrade() else {
                return;
            };
            crate::greeter_page::apply_to_system_login_screen(
                &user_config_path(),
                &button,
                &share_status,
                &refresh_share,
            );
        });
    }
    {
        let theme = theme.clone();
        let hint = hint.clone();
        auto.connect_clicked(move |_| match theme.wallpaper() {
            None => hint.set_label("Pick a wallpaper first: the built-in gradient has no accent."),
            Some(path) => match accent_from_wallpaper(&path) {
                Ok(Some(accent)) => {
                    theme.set_accent(accent);
                    hint.set_label(&format!("Applied wallpaper accent {}.", accent.to_hex()));
                }
                Ok(None) => hint.set_label(
                    "That wallpaper has no vivid color to lift; the accent was left unchanged.",
                ),
                Err(error) => hint.set_label(&format!("Could not read the wallpaper: {error}")),
            },
        });
    }
    card
}

/// Extracts the dominant vibrant color of an image on disk.
///
/// The texture is downloaded as tightly packed RGBA8: `download_bytes` reports
/// a stride that may include row padding, so the rows are repacked first.
pub(crate) fn accent_from_wallpaper(path: &Path) -> Result<Option<AccentColor>, String> {
    let texture = gtk::gdk::Texture::from_file(&gtk::gio::File::for_path(path))
        .map_err(|error| error.to_string())?;
    let width = u32::try_from(texture.width()).unwrap_or(0);
    let height = u32::try_from(texture.height()).unwrap_or(0);
    if width == 0 || height == 0 {
        return Ok(None);
    }
    let mut downloader = gtk::gdk::TextureDownloader::new(&texture);
    downloader.set_format(gtk::gdk::MemoryFormat::R8g8b8a8);
    let (bytes, stride) = downloader.download_bytes();
    let packed = pack_rgba(bytes.as_ref(), width as usize, height as usize, stride);
    Ok(dominant_vibrant_color(width, height, &packed))
}

/// Drops the row padding `download_bytes` may add between scanlines.
fn pack_rgba(data: &[u8], width: usize, height: usize, stride: usize) -> Vec<u8> {
    let row_bytes = width * 4;
    if stride == row_bytes {
        return data.to_vec();
    }
    let mut packed = Vec::with_capacity(row_bytes * height);
    for row in 0..height {
        let start = row * stride;
        if start + row_bytes > data.len() {
            break;
        }
        packed.extend_from_slice(&data[start..start + row_bytes]);
    }
    packed
}

/// A clickable circular accent swatch.
fn accent_swatch(name: &'static str, color: AccentColor, theme: &ThemeManager) -> DrawingArea {
    let area = DrawingArea::new();
    area.set_content_width(26);
    area.set_content_height(26);
    area.set_tooltip_text(Some(&format!("{name} · {}", color.to_hex())));
    area.set_cursor_from_name(Some("pointer"));
    area.update_property(&[gtk::accessible::Property::Label(&format!("Accent {name}"))]);
    let (r, g, b) = (
        f64::from(color.r) / 255.0,
        f64::from(color.g) / 255.0,
        f64::from(color.b) / 255.0,
    );
    area.set_draw_func(move |_, cr, width, height| {
        let (width, height) = (f64::from(width), f64::from(height));
        let radius = (width.min(height) / 2.0 - 2.0).max(1.0);
        cr.set_source_rgb(r, g, b);
        cr.arc(
            width / 2.0,
            height / 2.0,
            radius,
            0.0,
            std::f64::consts::TAU,
        );
        let _ = cr.fill();
    });
    let click = gtk::GestureClick::new();
    let manager = theme.clone();
    click.connect_released(move |_, _, _, _| manager.set_accent(color));
    area.add_controller(click);
    area
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    #[gtk::test]
    fn wallpaper_and_shortcut_pages_render_in_compact_viewport() {
        let isolated = IsolatedTheme::new("preview");
        let Some(theme) = isolated.manager() else {
            return;
        };
        let app = gtk::Application::builder()
            .application_id("io.delima.SettingsPreviewTest")
            .build();
        let _ = app.register(gtk::gio::Cancellable::NONE);
        let win = tupai::TupaiWindow::new(&app, "Settings preview");
        let path = isolated.path.with_extension("png");
        let picture = gtk::gdk::gdk_pixbuf::Pixbuf::new(
            gtk::gdk::gdk_pixbuf::Colorspace::Rgb,
            false,
            8,
            240,
            120,
        )
        .unwrap();
        picture.fill(0x247aaaff);
        picture.savev(&path, "png", &[]).unwrap();
        theme.set_wallpaper(Some(path.clone()));
        theme.set_wallpaper_playlist(vec![path.clone()]);
        let bridge = delima_settings::ipc::CompositorBridge::connect_to(
            isolated.path.with_extension("socket"),
        );
        for (name, page) in [
            ("wallpaper", wallpapers(&win, &theme)),
            ("shortcuts", crate::workspaces::shortcuts(&bridge)),
            ("desktop", desktop(&win, &theme)),
            ("privacy", crate::workspaces::privacy()),
        ] {
            let window = gtk::Window::builder()
                .default_width(590)
                .default_height(590)
                .child(&crate::scrolled(&page))
                .build();
            window.present();
            let ctx = gtk::glib::MainContext::default();
            let mut rendered = false;
            for _ in 0..80 {
                while ctx.pending() {
                    ctx.iteration(false);
                }
                if window.width() > 0 && page.is_mapped() {
                    let snapshot = gtk::Snapshot::new();
                    let paintable = gtk::WidgetPaintable::new(Some(&window));
                    paintable.snapshot(&snapshot, window.width() as f64, window.height() as f64);
                    if let Some(node) = snapshot.to_node() {
                        if let Some(dir) = std::env::var_os("DELIMA_TEST_PREVIEW_DIR") {
                            let renderer = gtk::gsk::CairoRenderer::new();
                            renderer.realize(None).unwrap();
                            let texture = renderer.render_texture(&node, None);
                            renderer.unrealize();
                            texture
                                .save_to_png(PathBuf::from(dir).join(format!("{name}.png")))
                                .unwrap();
                        }
                        rendered = true;
                        break;
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            if window.is_mapped() {
                assert!(rendered, "{name}");
            }
            window.close();
        }
        std::fs::remove_file(path).unwrap();
    }

    /// A private appearance file, removed on drop.
    struct IsolatedTheme {
        path: PathBuf,
    }

    impl IsolatedTheme {
        fn new(name: &str) -> Self {
            let unique = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_nanos())
                .unwrap_or_default();
            let path = std::env::temp_dir().join(format!(
                "delima-settings-appearance-{name}-{}-{unique}.conf",
                std::process::id()
            ));
            let _ = std::fs::remove_file(&path);
            Self { path }
        }

        /// Installs the manager, or skips when there is no display.
        fn manager(&self) -> Option<ThemeManager> {
            gtk::init().ok()?;
            gtk::gdk::Display::default()?;
            Some(ThemeManager::install_with_path(self.path.clone()))
        }
    }

    impl Drop for IsolatedTheme {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    /// Every check button in a card, in append order.
    fn check_buttons(card: &TupaiCard) -> Vec<CheckButton> {
        let mut found = Vec::new();
        collect_checks(card.widget().upcast_ref(), &mut found);
        found
    }

    fn collect_checks(widget: &gtk::Widget, found: &mut Vec<CheckButton>) {
        if let Some(button) = widget.downcast_ref::<CheckButton>() {
            found.push(button.clone());
        }
        let mut child = widget.first_child();
        while let Some(current) = child {
            collect_checks(&current, found);
            child = current.next_sibling();
        }
    }

    /// The first `Button` with a text label in a card.
    fn first_button(card: &TupaiCard) -> Option<Button> {
        fn walk(widget: &gtk::Widget) -> Option<Button> {
            if let Some(button) = widget.downcast_ref::<Button>()
                && button.label().is_some()
            {
                return Some(button.clone());
            }
            let mut child = widget.first_child();
            while let Some(current) = child {
                if let Some(found) = walk(&current) {
                    return Some(found);
                }
                child = current.next_sibling();
            }
            None
        }
        walk(card.widget().upcast_ref())
    }

    /// The card's first `tupai-caption` label.
    fn first_caption(card: &TupaiCard) -> Option<Label> {
        fn walk(widget: &gtk::Widget) -> Option<Label> {
            if let Some(label) = widget.downcast_ref::<Label>()
                && label.has_css_class("tupai-caption")
            {
                return Some(label.clone());
            }
            let mut child = widget.first_child();
            while let Some(current) = child {
                if let Some(found) = walk(&current) {
                    return Some(found);
                }
                child = current.next_sibling();
            }
            None
        }
        walk(card.widget().upcast_ref())
    }

    /// Every `TupaiSwitch`'s underlying switch in a card, in append order.
    ///
    /// The raw widget is returned rather than a wrapper: a fresh
    /// `TupaiSwitch` would own a different `gtk::Switch`, so asserting on it
    /// would prove nothing about the one the card built.
    fn switches_in(card: &TupaiCard) -> Vec<gtk::Switch> {
        fn walk(widget: &gtk::Widget, found: &mut Vec<gtk::Switch>) {
            if let Some(switch) = widget.downcast_ref::<gtk::Switch>() {
                found.push(switch.clone());
            }
            let mut child = widget.first_child();
            while let Some(current) = child {
                walk(&current, found);
                child = current.next_sibling();
            }
        }
        let mut found = Vec::new();
        walk(card.widget().upcast_ref(), &mut found);
        found
    }

    /// The first `TupaiSwitch`'s underlying switch in a card.
    fn tupai_switch(card: &TupaiCard) -> Option<gtk::Switch> {
        switches_in(card).into_iter().next()
    }

    fn entry_in(card: &TupaiCard) -> Option<Entry> {
        fn walk(widget: &gtk::Widget) -> Option<Entry> {
            if let Some(entry) = widget.downcast_ref::<Entry>() {
                return Some(entry.clone());
            }
            let mut child = widget.first_child();
            while let Some(current) = child {
                if let Some(found) = walk(&current) {
                    return Some(found);
                }
                child = current.next_sibling();
            }
            None
        }
        walk(card.widget().upcast_ref())
    }

    fn scale_in(card: &TupaiCard) -> Option<Scale> {
        fn walk(widget: &gtk::Widget) -> Option<Scale> {
            if let Some(scale) = widget.downcast_ref::<Scale>() {
                return Some(scale.clone());
            }
            let mut child = widget.first_child();
            while let Some(current) = child {
                if let Some(found) = walk(&current) {
                    return Some(found);
                }
                child = current.next_sibling();
            }
            None
        }
        walk(card.widget().upcast_ref())
    }

    /// Every slider in a card, in append order.
    fn scales_in(card: &TupaiCard) -> Vec<Scale> {
        fn walk(widget: &gtk::Widget, found: &mut Vec<Scale>) {
            if let Some(scale) = widget.downcast_ref::<Scale>() {
                found.push(scale.clone());
            }
            let mut child = widget.first_child();
            while let Some(current) = child {
                walk(&current, found);
                child = current.next_sibling();
            }
        }
        let mut found = Vec::new();
        walk(card.widget().upcast_ref(), &mut found);
        found
    }

    /// Every button in a card, in append order (preset radios included).
    fn buttons_in(card: &TupaiCard) -> Vec<Button> {
        fn walk(widget: &gtk::Widget, found: &mut Vec<Button>) {
            if let Some(button) = widget.downcast_ref::<Button>() {
                found.push(button.clone());
            }
            let mut child = widget.first_child();
            while let Some(current) = child {
                walk(&current, found);
                child = current.next_sibling();
            }
        }
        let mut found = Vec::new();
        walk(card.widget().upcast_ref(), &mut found);
        found
    }

    fn dropdowns_in(card: &TupaiCard) -> Vec<DropDown> {
        fn walk(widget: &gtk::Widget, found: &mut Vec<DropDown>) {
            if let Some(dropdown) = widget.downcast_ref::<DropDown>() {
                found.push(dropdown.clone());
            }
            let mut child = widget.first_child();
            while let Some(current) = child {
                walk(&current, found);
                child = current.next_sibling();
            }
        }
        let mut found = Vec::new();
        walk(card.widget().upcast_ref(), &mut found);
        found
    }

    fn dropdown_items(dropdown: &DropDown) -> Vec<String> {
        let Some(model) = dropdown.model() else {
            return Vec::new();
        };
        let Some(list) = model.downcast_ref::<gtk::StringList>() else {
            return Vec::new();
        };
        (0..list.n_items())
            .filter_map(|index| list.string(index).map(|item| item.to_string()))
            .collect()
    }

    #[test]
    fn icon_theme_detection_prefers_default_and_lists_installed_candidates() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default();
        let root = std::env::temp_dir().join(format!(
            "delima-settings-icon-themes-{}-{unique}",
            std::process::id()
        ));
        for theme in ["Papirus", "Adwaita"] {
            std::fs::create_dir_all(root.join(theme)).expect("mkdir");
            std::fs::write(root.join(theme).join("index.theme"), "[Icon Theme]\n").expect("theme");
        }
        let roots = vec![root.clone()];
        assert_eq!(
            detect_icon_themes_in(&roots, DEFAULT_ICON_THEME),
            vec!["tupaicons", "Papirus", "Adwaita"]
        );
        // A custom active theme is appended once, never duplicated.
        assert_eq!(
            detect_icon_themes_in(&roots, "Custom Theme"),
            vec!["tupaicons", "Papirus", "Adwaita", "Custom Theme"]
        );
        assert_eq!(
            detect_icon_themes_in(&roots, "Adwaita"),
            vec!["tupaicons", "Papirus", "Adwaita"]
        );
        // With no installed themes the default remains selectable.
        assert_eq!(
            detect_icon_themes_in(&[], DEFAULT_ICON_THEME),
            vec!["tupaicons"]
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[gtk::test]
    fn the_interface_font_card_binds_family_and_size() {
        let isolated = IsolatedTheme::new("ui-font");
        let Some(theme) = isolated.manager() else {
            eprintln!("no display; skipping the interface font card test");
            return;
        };
        let card = interface_font_card(&theme);
        let entry = entry_in(&card).expect("the card has a family entry");
        let slider = scale_in(&card).expect("the card has a size slider");
        let dropdowns = dropdowns_in(&card);
        assert_eq!(dropdowns.len(), 1, "the card has one preset dropdown");
        assert_eq!(entry.text(), "Inter");
        assert_eq!(slider.value().round() as u8, 10);
        assert_eq!(dropdowns[0].selected(), 0, "Inter preset is selected");

        // Typing a custom family writes through and persists.
        entry.set_text("Noto Sans");
        assert_eq!(theme.ui_font_family(), "Noto Sans");
        assert_eq!(
            tupai::load_appearance(theme.appearance_path()).ui_font_family,
            "Noto Sans"
        );
        assert_eq!(dropdowns[0].selected(), 1, "preset dropdown follows entry");

        // Moving the slider writes through and persists.
        slider.set_value(14.0);
        assert_eq!(theme.ui_font_size(), 14);
        let saved = tupai::load_appearance(theme.appearance_path());
        assert_eq!(saved.ui_font_size, 14);
        assert_eq!(saved.ui_font_family, "Noto Sans");

        // External changes move both controls.
        theme.set_ui_font_family("Cantarell");
        theme.set_ui_font_size(12);
        assert_eq!(entry.text(), "Cantarell");
        assert_eq!(slider.value().round() as u8, 12);
        assert_eq!(dropdowns[0].selected(), 2, "Cantarell preset index");

        // Selecting a preset writes the family and updates the entry.
        dropdowns[0].set_selected(1);
        assert_eq!(theme.ui_font_family(), "Noto Sans");
        assert_eq!(entry.text(), "Noto Sans");

        // Sizes outside the range clamp through the manager.
        theme.set_ui_font_size(99);
        assert_eq!(theme.ui_font_size(), tupai::Appearance::UI_FONT_SIZE_MAX);
        assert_eq!(
            slider.value().round() as u8,
            tupai::Appearance::UI_FONT_SIZE_MAX
        );
    }

    #[gtk::test]
    fn icon_style_follows_shared_preferences() {
        let isolated = IsolatedTheme::new("icon-style");
        let Some(theme) = isolated.manager() else { return };
        let dropdowns = dropdowns_in(&icon_style_card(&theme));
        let [dropdown, background] = dropdowns.as_slice() else {
            panic!("expected icon style and background selectors");
        };
        assert_eq!(dropdown.selected(), 2);
        assert_eq!(background.selected(), 0);
        dropdown.set_selected(1);
        assert_eq!(
            tupai::load_appearance(theme.appearance_path()).icon_style,
            IconStyle::Accent
        );
        dropdown.set_selected(3);
        assert_eq!(
            tupai::load_appearance(theme.appearance_path()).icon_style,
            IconStyle::Gradient
        );
        theme.set_icon_style(IconStyle::Monochrome);
        assert_eq!(dropdown.selected(), 0);
        background.set_selected(3);
        let saved = tupai::load_appearance(theme.appearance_path());
        assert_eq!(saved.icon_background, IconBackground::Gradient);
        assert_eq!(saved.icon_style, IconStyle::Monochrome);
        theme.set_icon_background(IconBackground::Accent);
        assert_eq!(background.selected(), 2);
    }

    #[gtk::test]
    fn the_icon_theme_card_defaults_to_tupaicons_and_binds_both_ways() {
        let isolated = IsolatedTheme::new("icon-theme");
        tupai::save_appearance(
            &isolated.path,
            tupai::Appearance {
                icon_theme: "Papirus".to_string(),
                ..tupai::Appearance::default()
            },
        )
        .expect("seed appearance");
        let Some(theme) = isolated.manager() else {
            eprintln!("no display; skipping the icon theme card test");
            return;
        };
        assert_eq!(theme.icon_theme(), "Papirus");
        let card = icon_theme_card(&theme);
        let dropdowns = dropdowns_in(&card);
        assert_eq!(dropdowns.len(), 1, "the card has one theme selector");
        let labels = dropdown_items(&dropdowns[0]);
        assert!(
            labels
                .first()
                .is_some_and(|label| label.contains("Tupaicons") && label.contains("default")),
            "Tupaicons must lead the list: {labels:?}"
        );
        let alt_index = labels
            .iter()
            .position(|label| label == "Papirus")
            .expect("the custom active theme is listed");
        assert_eq!(dropdowns[0].selected(), alt_index as u32);

        // Selecting the default writes through and persists.
        dropdowns[0].set_selected(0);
        assert_eq!(theme.icon_theme(), "tupaicons");
        assert_eq!(
            tupai::load_appearance(theme.appearance_path()).icon_theme,
            "tupaicons"
        );

        // An external change moves the selector back.
        theme.set_icon_theme("Papirus");
        assert_eq!(dropdowns[0].selected(), alt_index as u32);
        let hint = first_caption(&card).expect("the card has a status hint");
        assert!(hint.text().contains("Papirus"), "{}", hint.text());
    }

    #[gtk::test]
    fn the_animation_card_reflects_and_writes_the_shared_state() {
        let isolated = IsolatedTheme::new("animation");
        let Some(theme) = isolated.manager() else {
            eprintln!("no display; skipping the animation card test");
            return;
        };
        let card = window_animation_card(&theme);
        let radios = check_buttons(&card);
        assert_eq!(radios.len(), 3, "Smooth, Bouncy and Off");
        let labels: Vec<String> = radios
            .iter()
            .map(|radio| radio.label().unwrap_or_default().to_string())
            .collect();
        assert_eq!(labels, vec!["Smooth", "Bouncy", "Off"]);
        // The card opens on the file's value.
        assert!(radios[0].is_active());
        assert_eq!(theme.window_animation(), WindowAnimation::Smooth);

        // Clicking a radio writes the shared file.
        radios[1].set_active(true);
        assert_eq!(theme.window_animation(), WindowAnimation::Bouncy);

        // And a change from another process moves the selection back.
        theme.set_window_animation(WindowAnimation::Off);
        assert!(radios[2].is_active(), "the card did not follow the file");
        assert!(!radios[1].is_active());
    }

    #[gtk::test]
    fn the_window_shape_card_binds_both_ways_and_dims_the_border_switch() {
        let isolated = IsolatedTheme::new("window-shape");
        let Some(theme) = isolated.manager() else {
            eprintln!("no display; skipping the window shape card test");
            return;
        };
        let card = window_shape_card(&theme);
        let radios = check_buttons(&card);
        assert_eq!(radios.len(), 2, "Unified and Native");
        let labels: Vec<String> = radios
            .iter()
            .map(|radio| radio.label().unwrap_or_default().to_string())
            .collect();
        assert_eq!(labels, vec!["Unified", "Native"]);
        assert!(radios[0].is_active());
        assert_eq!(theme.window_shape().as_str(), "unified");

        let switch = tupai_switch(&card).expect("the card has a border switch");
        assert!(switch.is_active(), "the unified border defaults on");
        assert!(switch.is_sensitive());
        assert!(theme.window_border());

        // Native leaves edges to the app and dims the hairline switch.
        radios[1].set_active(true);
        assert!(theme.window_shape().is_native());
        assert!(!switch.is_sensitive(), "border is meaningless under Native");

        // Unified re-enables it and writes the shared file.
        radios[0].set_active(true);
        assert_eq!(theme.window_shape().as_str(), "unified");
        assert!(switch.is_sensitive());
        assert_eq!(
            tupai::load_appearance(&theme.appearance_path())
                .window_shape
                .as_str(),
            "unified"
        );

        // The border switch writes through and follows external changes.
        switch.set_active(false);
        assert!(!theme.window_border());
        assert!(
            !tupai::load_appearance(&theme.appearance_path()).window_border,
            "the switch did not persist window_border=false"
        );
        theme.set_window_border(true);
        assert!(switch.is_active(), "the switch did not follow the file");

        // A change from another process moves the radio too.
        let native = tupai::Appearance::window_shapes()
            .into_iter()
            .find(|shape| shape.is_native())
            .expect("Native option");
        theme.set_window_shape(native);
        assert!(radios[1].is_active());
        assert!(!switch.is_sensitive());
    }

    #[gtk::test]
    fn the_sound_card_toggle_binds_both_ways() {
        let isolated = IsolatedTheme::new("sound");
        let Some(theme) = isolated.manager() else {
            eprintln!("no display; skipping the sound card test");
            return;
        };
        let card = sound_card(&theme);
        let switch = tupai_switch(&card).expect("the card has a toggle");
        assert!(switch.is_active(), "sound is on by default");
        assert!(theme.sound_enabled());

        // The switch writes through to the shared file.
        switch.set_active(false);
        assert!(!theme.sound_enabled());

        // A change from another process flips the switch back.
        theme.set_sound_enabled(true);
        assert!(switch.is_active(), "the toggle did not follow the file");
    }

    #[gtk::test]
    fn the_external_theme_switch_binds_both_ways() {
        let isolated = IsolatedTheme::new("gtk-unity");
        let Some(theme) = isolated.manager() else {
            eprintln!("no display; skipping the external theme card test");
            return;
        };
        let card = external_theme_card(&theme);
        let switch = tupai_switch(&card).expect("the card has a toggle");
        assert!(switch.is_active(), "the external theme is on by default");
        assert!(theme.gtk_unity());
        let hint = first_caption(&card).expect("the card has a hint line");
        assert!(hint.text().contains("GTK3, GTK4, and Libadwaita"), "{}", hint.text());

        // Turning it off writes through to the shared file, which is what
        // `external.rs` reacts to by stripping the injected blocks.
        switch.set_active(false);
        assert!(!theme.gtk_unity());
        assert!(
            !tupai::load_appearance(&theme.appearance_path()).gtk_unity,
            "the switch did not persist gtk_unity=false"
        );
        let hint = first_caption(&card).expect("the card has a hint line");
        assert!(hint.text().contains("default theme"), "{}", hint.text());

        // A change from another process (the CLI, a second settings window)
        // flips the switch back.
        theme.set_gtk_unity(true);
        assert!(switch.is_active(), "the toggle did not follow the file");
        assert!(tupai::load_appearance(&theme.appearance_path()).gtk_unity);
    }

    #[gtk::test]
    fn the_test_sound_button_feedback_follows_the_toggle() {
        let isolated = IsolatedTheme::new("test-sound");
        let Some(theme) = isolated.manager() else {
            eprintln!("no display; skipping the test-sound button test");
            return;
        };
        let card = sound_card(&theme);
        let button = first_button(&card).expect("the card has a Test Sound button");
        assert_eq!(button.label().as_deref(), Some("Test Sound"));
        let switch = tupai_switch(&card).expect("the card has a toggle");

        // Cues off: a click must only explain itself, never spawn a player.
        // The test stays on this side of the switch on purpose: enabling it
        // would ask a real audio backend to render a cue, which a test must
        // never do. The three outcomes are covered by
        // `test_sound_feedback_covers_every_outcome`.
        switch.set_active(false);
        assert!(!theme.sound_enabled());
        button.emit_clicked();
        let hint = first_caption(&card).expect("the card has a hint line");
        assert!(
            hint.text().contains("off"),
            "the hint must say why nothing played: {}",
            hint.text()
        );
    }

    #[test]
    fn test_sound_feedback_covers_every_outcome() {
        assert!(test_sound_message(false, false).contains("off"));
        // A silenced desktop says so even when a player could have run.
        assert!(test_sound_message(false, true).contains("off"));
        assert!(test_sound_message(true, true).contains("Played"));
        let missing = test_sound_message(true, false);
        assert!(missing.contains("nothing was played"), "{missing}");
        assert!(missing.contains("backend"), "{missing}");
    }

    #[test]
    fn packing_drops_scanline_padding() {
        // Two 2px rows with a 12-byte stride: four bytes of padding each.
        let mut data = Vec::new();
        for row in 0..2u8 {
            for column in 0..2u8 {
                data.extend_from_slice(&[row, column, 7, 255]);
            }
            data.extend_from_slice(&[0, 0, 0, 0]);
        }
        let packed = pack_rgba(&data, 2, 2, 12);
        assert_eq!(packed.len(), 16);
        assert_eq!(&packed[0..4], &[0, 0, 7, 255]);
        assert_eq!(&packed[8..12], &[1, 0, 7, 255]);
    }

    #[test]
    fn tight_stride_is_copied_verbatim() {
        let data = vec![1, 2, 3, 255, 4, 5, 6, 255];
        assert_eq!(pack_rgba(&data, 2, 1, 8), data);
    }

    #[test]
    fn truncated_download_stops_at_the_last_full_row() {
        let data = vec![9; 8];
        assert_eq!(pack_rgba(&data, 2, 2, 8).len(), 8);
    }

    #[gtk::test]
    fn wallpaper_card_follows_live_changes_and_persists_across_managers() {
        let isolated = IsolatedTheme::new("wallpaper-card");
        let Some(theme) = isolated.manager() else {
            eprintln!("no display; skipping the wallpaper card test");
            return;
        };
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default();
        let image = std::env::temp_dir().join(format!(
            "delima-settings-wallpaper-card-{}-{unique}.png",
            std::process::id()
        ));
        std::fs::write(&image, b"image-bytes").unwrap();

        let app = gtk::Application::builder()
            .application_id("io.delima.DelimaSettingsWallpaperTest")
            .build();
        let _ = app.register(gtk::gio::Cancellable::NONE);
        let window = tupai::TupaiWindow::new(&app, "Settings Test");
        let card = wallpaper_card(&window, &theme);
        let path_label = first_caption(&card).expect("wallpaper caption");
        assert_eq!(path_label.text(), "Built-in gradient");

        theme.set_wallpaper(Some(image.clone()));
        assert_eq!(path_label.text(), image.display().to_string());
        assert!(!path_label.has_css_class("tupai-inline-warning"));

        let fresh = ThemeManager::install_with_path(theme.appearance_path().to_path_buf());
        assert_eq!(
            fresh.wallpaper(),
            Some(image.clone()),
            "a fresh manager must read the saved wallpaper back"
        );

        let missing = std::env::temp_dir().join(format!(
            "delima-settings-wallpaper-missing-{}-{unique}.png",
            std::process::id()
        ));
        theme.set_wallpaper(Some(missing.clone()));
        assert!(
            path_label.text().contains("missing"),
            "missing wallpaper must warn, got {}",
            path_label.text()
        );
        assert!(path_label.text().contains(&missing.display().to_string()));
        assert!(path_label.has_css_class("tupai-inline-warning"));

        window.window().close();
        let _ = std::fs::remove_file(&image);
    }

    #[gtk::test]
    fn the_surface_card_keeps_the_two_solid_tints_exclusive() {
        let isolated = IsolatedTheme::new("surface-mode");
        let Some(theme) = isolated.manager() else {
            eprintln!("no display; skipping the surface card test");
            return;
        };
        theme.set_surface_mode(SurfaceMode::Solid);
        let card = surface_card(&theme);

        let radios = check_buttons(&card);
        assert_eq!(radios.len(), 2, "Transparent and Solid");
        let labels: Vec<String> = radios
            .iter()
            .map(|radio| radio.label().unwrap_or_default().to_string())
            .collect();
        assert_eq!(labels, vec!["Transparent", "Solid"]);
        assert!(radios[1].is_active(), "Solid is the seeded mode");

        let switches = switches_in(&card);
        assert_eq!(switches.len(), 2, "Tinted Surfaces and the wallpaper tint");
        let tinted = &switches[0];
        let wallpaper = &switches[1];
        let wallpaper_row = wallpaper.parent().expect("the switch sits in a row");
        assert!(
            wallpaper_row.is_visible(),
            "the wallpaper tint is a Solid control"
        );
        // Solid starts clean: neither tint source is on by default.
        assert!(!tinted.is_active());
        assert!(!wallpaper.is_active());
        assert!(!theme.wallpaper_tint());

        // The wallpaper tint is opt-in and persists.
        wallpaper.set_active(true);
        assert!(theme.wallpaper_tint());
        assert!(
            tupai::load_appearance(theme.appearance_path()).wallpaper_tint,
            "the switch did not persist wallpaper_tint=true"
        );

        // Enabling the accent tint clears the wallpaper tint instead of
        // leaving two Solid tint sources racing in the palette.
        tinted.set_active(true);
        assert!(theme.tinted_surfaces());
        assert!(!theme.wallpaper_tint());
        assert!(
            !wallpaper.is_active(),
            "the wallpaper switch must follow the cleared tint"
        );
        let saved = tupai::load_appearance(theme.appearance_path());
        assert!(saved.tinted_surfaces && !saved.wallpaper_tint, "{saved:?}");

        // And the reverse holds too.
        wallpaper.set_active(true);
        assert!(theme.wallpaper_tint());
        assert!(!theme.tinted_surfaces());
        assert!(!tinted.is_active(), "the accent switch must follow");

        // The wallpaper row only appears in Solid mode.
        radios[0].set_active(true);
        assert_eq!(theme.surface_mode(), SurfaceMode::Transparent);
        assert!(
            !wallpaper_row.is_visible(),
            "Transparent chrome must not offer a Solid tint"
        );
        radios[1].set_active(true);
        assert!(wallpaper_row.is_visible());
    }

    fn spinbuttons_in(card: &TupaiCard) -> Vec<gtk::SpinButton> {
        let mut out = Vec::new();
        fn visit(widget: &gtk::Widget, out: &mut Vec<gtk::SpinButton>) {
            if let Ok(spin) = widget.clone().downcast::<gtk::SpinButton>() {
                out.push(spin);
                return;
            }
            let mut child = widget.first_child();
            while let Some(node) = child {
                visit(&node, out);
                child = node.next_sibling();
            }
        }
        visit(card.widget().upcast_ref(), &mut out);
        out
    }

    #[gtk::test]
    fn panel_sizing_card_previews_live_and_resets() {
        let isolated = IsolatedTheme::new("panel-sizing");
        let Some(theme) = isolated.manager() else {
            return;
        };
        theme.set_panel_size(PanelSize::Large);
        let card = panel_size_card(&theme);
        let spins = spinbuttons_in(&card);
        assert_eq!(
            spins.len(),
            3,
            "height, icon size and launcher scale are independent numeric controls"
        );
        let (height, icon, launcher) = (&spins[0], &spins[1], &spins[2]);
        assert_eq!(height.value().round() as u8, 46);
        assert_eq!(icon.value().round() as u8, 26);
        assert_eq!(launcher.value().round() as u8, 100);

        // Numeric inputs allow live preview including larger monitor values.
        height.set_value(84.0);
        assert_eq!(theme.panel_height(), 84);
        icon.set_value(48.0);
        assert_eq!(theme.panel_icon_size(), 48);
        launcher.set_value(180.0);
        assert_eq!(theme.launcher_scale(), 180);
        let saved = tupai::load_appearance(theme.appearance_path());
        assert_eq!(saved.panel_height, Some(84));
        assert_eq!(saved.panel_icon_size, Some(48));
        assert_eq!(saved.launcher_scale, 180);

        // A preset stays authoritative and the controls follow it.
        theme.set_panel_size(PanelSize::Compact);
        assert_eq!(theme.panel_height(), 34);
        assert_eq!(theme.panel_icon_size(), 20);
        assert_eq!(height.value().round() as u8, 34);
        assert_eq!(icon.value().round() as u8, 20);

        // Reset restores the shipped appearance in one click.
        launcher.set_value(125.0);
        height.set_value(52.0);
        icon.set_value(30.0);
        let reset = buttons_in(&card)
            .into_iter()
            .find(|button| button.label().as_deref() == Some("Reset Panel & Launcher"))
            .expect("reset button");
        reset.emit_clicked();
        assert_eq!(theme.panel_size(), PanelSize::Standard);
        assert_eq!(theme.panel_height(), 38);
        assert_eq!(theme.panel_icon_size(), 22);
        assert_eq!(theme.launcher_scale(), 100);
        assert_eq!(height.value().round() as u8, 38);
        assert_eq!(icon.value().round() as u8, 22);
        assert_eq!(launcher.value().round() as u8, 100);
    }

    fn scratch_share_dir(name: &str) -> PathBuf {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default();
        let dir = std::env::temp_dir().join(format!(
            "delima-settings-share-{name}-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn login_wallpaper_share_state_detects_staged_and_appearance_copies() {
        let dir = scratch_share_dir("state");
        let wallpaper = dir.join("desktop.png");
        std::fs::write(&wallpaper, b"wallpaper").unwrap();
        let system_greeter = dir.join("etc-greeter.conf");
        let system_appearance = dir.join("etc-appearance.conf");
        let staged = dir.join("greeter-wallpaper.png");

        assert_eq!(
            login_wallpaper_share_state(None, Some(&dir), &system_greeter, &system_appearance, &[]),
            LoginWallpaperShareState::NoWallpaper
        );
        assert_eq!(
            login_wallpaper_share_state(
                Some(&wallpaper),
                Some(&dir),
                &system_greeter,
                &system_appearance,
                &[]
            ),
            LoginWallpaperShareState::NeedsSync(wallpaper.clone())
        );

        // System greeter.conf referencing the desktop path makes it shared.
        std::fs::write(
            &system_greeter,
            format!("wallpaper={}\n", wallpaper.display()),
        )
        .unwrap();
        assert_eq!(
            login_wallpaper_share_state(
                Some(&wallpaper),
                Some(&dir),
                &system_greeter,
                &system_appearance,
                &[]
            ),
            LoginWallpaperShareState::Shared(wallpaper.clone())
        );
        std::fs::remove_file(&system_greeter).unwrap();

        // Shared desktop appearance.conf wallpaper is also detected.
        std::fs::write(
            &system_appearance,
            format!("wallpaper={}\n", wallpaper.display()),
        )
        .unwrap();
        assert_eq!(
            login_wallpaper_share_state(
                Some(&wallpaper),
                Some(&dir),
                &system_greeter,
                &system_appearance,
                &[]
            ),
            LoginWallpaperShareState::Shared(wallpaper.clone())
        );
        std::fs::remove_file(&system_appearance).unwrap();

        // A staged /etc/delima/greeter-wallpaper.<ext> copy counts as shared.
        std::fs::write(&staged, b"staged").unwrap();
        assert_eq!(
            login_wallpaper_share_state(
                Some(&wallpaper),
                Some(&dir),
                &system_greeter,
                &system_appearance,
                std::slice::from_ref(&staged)
            ),
            LoginWallpaperShareState::Shared(staged.clone())
        );

        // A conflicting readable greeter wallpaper marks the desktop one as
        // needing sync, and a missing file is reported explicitly.
        let other = dir.join("other.png");
        std::fs::write(&other, b"other").unwrap();
        std::fs::write(&system_greeter, format!("wallpaper={}\n", other.display())).unwrap();
        assert_eq!(
            login_wallpaper_share_state(
                Some(&wallpaper),
                Some(&dir),
                &system_greeter,
                &system_appearance,
                std::slice::from_ref(&staged)
            ),
            LoginWallpaperShareState::NeedsSync(wallpaper.clone())
        );
        let missing = dir.join("missing.png");
        assert_eq!(
            login_wallpaper_share_state(
                Some(&missing),
                Some(&dir),
                &system_greeter,
                &system_appearance,
                &[]
            ),
            LoginWallpaperShareState::Missing(missing)
        );
        assert!(LoginWallpaperShareState::NeedsSync(wallpaper).needs_sync());
        assert!(
            LoginWallpaperShareState::NeedsSync(PathBuf::from("/tmp/x"))
                .message()
                .contains("Share Wallpaper with Login Screen")
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn greeter_wallpaper_sync_respects_override_and_force() {
        let dir = scratch_share_dir("sync");
        let config_path = dir.join(".config/delima/greeter.conf");
        let desktop = dir.join("desktop.png");
        let desktop_two = dir.join("desktop-two.png");
        let custom = dir.join("login-custom.png");

        assert!(update_greeter_wallpaper_at(&config_path, None, Some(&desktop), false).unwrap());
        assert_eq!(
            load_greeter_config(&config_path).wallpaper,
            Some(desktop.clone())
        );

        // Syncing from the previous desktop wallpaper updates the user config.
        assert!(
            update_greeter_wallpaper_at(&config_path, Some(&desktop), Some(&desktop_two), false)
                .unwrap()
        );
        assert_eq!(
            load_greeter_config(&config_path).wallpaper,
            Some(desktop_two.clone())
        );

        // A separate login-screen override is preserved unless forced.
        let mut config = load_greeter_config(&config_path);
        config.wallpaper = Some(custom.clone());
        save_greeter_config(&config_path, &config).unwrap();
        assert!(
            !update_greeter_wallpaper_at(&config_path, Some(&desktop_two), Some(&desktop), false)
                .unwrap()
        );
        assert_eq!(
            load_greeter_config(&config_path).wallpaper,
            Some(custom.clone())
        );

        // The explicit "Share Wallpaper with Login Screen" action forces it.
        assert!(update_greeter_wallpaper_at(&config_path, None, Some(&desktop), true).unwrap());
        assert_eq!(load_greeter_config(&config_path).wallpaper, Some(desktop));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
pub(crate) fn desktop(window: &tupai::TupaiWindow, theme: &ThemeManager) -> GtkBox {
    let page = padded();
    let c = card("Desktop & clock", None);
    let icons = CheckButton::with_label("Show desktop icons");
    icons.set_active(theme.desktop_icons_enabled());
    let manager = theme.clone();
    icons.connect_toggled(move |b| manager.set_desktop_icons_enabled(b.is_active()));
    c.add(&icons);
    c.add(&crate::workspaces::toggle(
        "Show seconds on the panel",
        "seconds",
    ));
    let reduce = CheckButton::with_label("Reduce motion by turning off window animations");
    reduce.set_active(theme.window_animation() == WindowAnimation::Off);
    let manager = theme.clone();
    let previous = Cell::new(if theme.window_animation() == WindowAnimation::Off {
        WindowAnimation::Smooth
    } else {
        theme.window_animation()
    });
    reduce.connect_toggled(move |b| {
        if b.is_active() {
            if manager.window_animation() != WindowAnimation::Off {
                previous.set(manager.window_animation());
            }
            manager.set_window_animation(WindowAnimation::Off);
        } else if manager.window_animation() == WindowAnimation::Off {
            manager.set_window_animation(previous.get());
        }
    });
    let button = reduce.clone();
    let watched = theme.clone();
    theme.connect_appearance_changed(move || {
        button.set_active(watched.window_animation() == WindowAnimation::Off)
    });
    c.add(&reduce);
    page.append(c.widget());
    let c = card(
        "Screenshots",
        Some("Choose where new screenshots are saved."),
    );
    let selected = delima_ipc::prefs::get("screenshots", "");
    let path = label(
        if selected.is_empty() {
            "Pictures/Screenshots"
        } else {
            &selected
        },
        Some("tupai-caption"),
    );
    c.add(&path);
    let actions = row(8);
    let select = Button::with_label("Choose folder…");
    let reset = Button::with_label("Use default");
    actions.append(&select);
    actions.append(&reset);
    c.add(&actions);
    let window = window.clone();
    let status = path.clone();
    select.connect_clicked(move |_| {
        let picker = TupaiFilePicker::new(Some(window.window()), TupaiFilePickerMode::OpenFolders);
        let status = status.clone();
        picker.connect_accept(move |paths| {
            if let Some(p) = paths.first() {
                let text = p.to_string_lossy();
                if let Err(e) = delima_ipc::prefs::set("screenshots", &text) {
                    status.set_label(&e.to_string())
                } else {
                    status.set_label(&text)
                }
            }
        });
        picker.present();
    });
    reset.connect_clicked(move |_| {
        if delima_ipc::prefs::set("screenshots", "").is_ok() {
            path.set_label("Pictures/Screenshots");
        }
    });
    page.append(c.widget());
    page
}

pub(crate) fn wallpapers(window: &tupai::TupaiWindow, theme: &ThemeManager) -> GtkBox {
    use delima_ipc::prefs;
    let page = padded();
    let c = card("Display preview", None);
    let monitors = gtk::prelude::WidgetExt::display(window.window()).monitors();
    let outputs: Vec<_> = monitors.iter::<gtk::gdk::Monitor>().flatten().collect();
    let names: Vec<_> = outputs
        .iter()
        .enumerate()
        .map(|(i, m)| format!("Display {} · {}", i + 1, m.connector().unwrap_or_default()))
        .collect();
    let selector = DropDown::from_strings(&names.iter().map(String::as_str).collect::<Vec<_>>());
    let canvas = gtk::AspectFrame::new(0.5, 0.5, 16. / 9., false);
    canvas.set_height_request(210);
    canvas.set_hexpand(true);
    c.add(&canvas);
    let info = label("", Some("tupai-caption"));
    c.add(&info);
    let modes = ["Fill", "Fit", "Stretch", "Center", "Tile"];
    let placement = DropDown::from_strings(&modes);
    placement.set_selected(
        modes
            .iter()
            .position(|m| *m == prefs::get("placement", "Fill"))
            .unwrap_or(0) as u32,
    );
    let line = row(12);
    line.append(&selector);
    line.append(&label("Placement", None));
    line.append(&placement);
    c.add(&line);
    let output_key = {
        let selector = selector.clone();
        let outputs = outputs.clone();
        move || {
            outputs
                .get(selector.selected() as usize)
                .and_then(|m| m.connector())
                .map(|s| format!("output.{s}"))
        }
    };
    let refresh = {
        let output_key = output_key.clone();
        let selector = selector.clone();
        let theme = theme.clone();
        let info = info.clone();
        Rc::new(move || {
            let Some(m) = outputs.get(selector.selected() as usize) else {
                return;
            };
            let (w, h) = (
                m.geometry().width() * m.scale_factor(),
                m.geometry().height() * m.scale_factor(),
            );
            if w <= 0 || h <= 0 {
                return;
            }
            canvas.set_ratio(w as f32 / h as f32);
            let custom = output_key()
                .map(|key| PathBuf::from(prefs::get(&key, "")))
                .filter(|p| p.is_file());
            let scope = if custom.is_some() {
                "Display override"
            } else {
                "Shared wallpaper"
            };
            let path = custom.or_else(|| theme.wallpaper());
            let image = path
                .as_ref()
                .and_then(|p| gtk::gdk::gdk_pixbuf::Pixbuf::file_info(p));
            let detail = match image {
                Some((_, iw, ih)) => format!("Image {iw} × {ih}"),
                None if path.is_some() => "Image unavailable".into(),
                _ => "Built-in gradient".into(),
            };
            info.set_label(&format!("{w} × {h}   ·   {detail}   ·   {scope}"));
            if let Some(p) = path {
                let area = delima_greeter::wallpaper::backdrop(
                    &p,
                    &prefs::get("placement", "Fill"),
                    (w, h),
                    true,
                );
                canvas.set_child(Some(&area));
            } else {
                let area = DrawingArea::new();
                area.set_draw_func(|_, cr, w, h| {
                    let g = gtk::cairo::LinearGradient::new(0., 0., w as f64, h as f64);
                    g.add_color_stop_rgb(0., 0.12, 0.17, 0.25);
                    g.add_color_stop_rgb(1., 0.45, 0.18, 0.31);
                    let _ = cr.set_source(&g);
                    let _ = cr.paint();
                });
                canvas.set_child(Some(&area));
            }
        })
    };
    refresh();
    {
        let refresh = refresh.clone();
        theme.connect_appearance_changed(move || refresh());
    }
    {
        let refresh = refresh.clone();
        selector.connect_selected_notify(move |_| refresh());
    }
    {
        let refresh = refresh.clone();
        placement.connect_selected_notify(move |d| {
            if let Some(mode) = modes.get(d.selected() as usize) {
                let _ = prefs::set("placement", mode);
                refresh();
            }
        });
    }
    if names.len() > 1
        || names.iter().any(|name| {
            !prefs::get(
                &format!("output.{}", name.split(" · ").last().unwrap_or_default()),
                "",
            )
            .is_empty()
        })
    {
        let line = row(8);
        let choose = Button::with_label("Set for this display…");
        let clear = Button::with_label("Follow shared wallpaper");
        line.append(&choose);
        line.append(&clear);
        c.add(&line);
        let window = window.clone();
        let key = output_key.clone();
        let update = refresh.clone();
        choose.connect_clicked(move |_| {
            let Some(key) = key() else { return };
            let picker =
                TupaiFilePicker::new(Some(window.window()), TupaiFilePickerMode::OpenFiles);
            let update = update.clone();
            picker.connect_accept(move |paths| {
                if let Some(p) = paths.first() {
                    if gtk::gdk::gdk_pixbuf::Pixbuf::file_info(p).is_some() {
                        let _ = prefs::set(&key, &p.to_string_lossy());
                        update();
                    }
                }
            });
            picker.present();
        });
        clear.connect_clicked(move |_| {
            if let Some(key) = output_key() {
                let _ = prefs::set(&key, "");
                refresh();
            }
        });
    }
    page.append(c.widget());
    page.append(wallpaper_card(window, theme).widget());
    page
}
