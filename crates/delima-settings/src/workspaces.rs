//! Navigation, accelerator editing and clipboard policies.
use crate::ui::{card, heading, key_value, label, padded, row};
use delima_ipc::{
    Command,
    prefs::{self, ACTIONS, Config},
};
use delima_settings::ipc::CompositorBridge;
use gtk::{Box as GtkBox, Button, Orientation, gdk, glib, prelude::*};
use std::{cell::Cell, rc::Rc};

pub fn toggle(text: &str, key: &'static str) -> gtk::CheckButton {
    let button = gtk::CheckButton::with_label(text);
    button.set_active(prefs::enabled(key));
    button.connect_toggled(move |b| {
        if let Err(e) = prefs::set(key, if b.is_active() { "true" } else { "false" }) {
            b.set_tooltip_text(Some(&e.to_string()));
        }
    });
    button
}
fn number(text: &str, key: &'static str, min: f64, max: f64, default: &str) -> GtkBox {
    let line = row(12);
    line.append(&label(text, None));
    let spin = gtk::SpinButton::with_range(min, max, 1.);
    spin.set_value(prefs::get(key, default).parse().unwrap_or(min));
    spin.connect_value_changed(move |s| {
        let _ = prefs::set(key, &s.value_as_int().to_string());
    });
    line.append(&spin);
    line
}
pub fn build() -> GtkBox {
    let page = padded();
    let c = card(
        "Workspace strip",
        Some(
            "The initial count applies at the next sign-in. You can add or remove workspaces in Overview.",
        ),
    );
    c.add(&number("Initial workspaces", "workspaces", 4., 9., "4"));
    c.add(&key_value("Middle click","Snap to the most visible workspace. A tie favors the focused window, then the lower number."));
    c.add(&key_value(
        "Scroll on indicator",
        "Step to the previous or next workspace",
    ));
    c.add(&key_value("Super + 1–9", "Switch workspace"));
    c.add(&key_value("Super + Shift + 1–9", "Move the focused window"));
    page.append(c.widget());
    page.append(workspace_launch_options().widget());
    page
}
fn workspaces_waydroid_caption(global: bool) -> &'static str {
    if global {
        "Keep Waydroid apps windowed"
    } else {
        "Launch Waydroid in a dedicated fullscreen workspace"
    }
}

pub(crate) fn save_workspace_toggle(path: &std::path::Path, enabled: bool) -> Result<delima_system::waydroid::WaydroidConfig, String> {
    use delima_system::waydroid::WaydroidConfig;
    let mut config = WaydroidConfig::load_from_path(path)?;
    config.auto_fullscreen_workspace = enabled;
    config.save_to_path(path)?;
    Ok(config)
}

fn workspace_launch_options() -> tupai::TupaiCard {
    use delima_system::waydroid::{WaydroidConfig, waydroid_config_path};
    let section = card("New application windows", Some("Use an empty workspace when available. Dialogs stay with their apps."));
    let global = toggle("Launch in dedicated empty fullscreen workspaces", "app_fullscreen_workspace");
    let waydroid = gtk::CheckButton::new();
    let status = label("", Some("tupai-caption"));
    let path = waydroid_config_path();
    let configured = path.as_deref().and_then(|path| WaydroidConfig::load_from_path(path).ok())
        .unwrap_or_default().auto_fullscreen_workspace;
    let enabled = Rc::new(Cell::new(configured));
    let updating = Rc::new(Cell::new(false));
    waydroid.set_label(Some(workspaces_waydroid_caption(global.is_active())));
    waydroid.set_active(global.is_active() != configured);
    waydroid.set_sensitive(path.is_some());
    {
        let waydroid = waydroid.downgrade();
        let enabled = enabled.clone();
        let updating = updating.clone();
        global.connect_toggled(move |button| {
            if let Some(waydroid) = waydroid.upgrade() {
                updating.set(true);
                waydroid.set_label(Some(workspaces_waydroid_caption(button.is_active())));
                waydroid.set_active(button.is_active() != enabled.get());
                updating.set(false);
            }
        });
    }
    let global_ref = global.downgrade();
    let status_ref = status.downgrade();
    waydroid.connect_toggled(move |button| {
        if updating.get() {
            return;
        }
        let (Some(path), Some(global), Some(status)) = (&path, global_ref.upgrade(), status_ref.upgrade()) else { return };
        let next = global.is_active() != button.is_active();
        match save_workspace_toggle(path, next) {
            Ok(_) => {
                enabled.set(next);
                status.set_label("");
            }
            Err(error) => {
                status.set_label(&error);
                updating.set(true);
                button.set_active(global.is_active() != enabled.get());
                updating.set(false);
            }
        }
    });
    section.add(&global);
    section.add(&waydroid);
    section.add(&status);
    section
}

pub fn privacy() -> GtkBox {
    let page = padded();
    let c = card(
        "Clipboard history",
        Some(
            "Only unpinned text counts toward the limit. Clearing history also removes pinned items and leaves the current clipboard intact.",
        ),
    );
    let enabled = gtk::CheckButton::with_label("Remember copied text");
    enabled.set_active(!prefs::enabled("clipboard_disabled"));
    enabled.connect_toggled(|b| {
        let _ = prefs::set(
            "clipboard_disabled",
            if b.is_active() { "false" } else { "true" },
        );
    });
    c.add(&enabled);
    c.add(&number("Unpinned items", "clipboard_limit", 1., 200., "25"));
    let clear = Button::with_label("Clear all history…");
    clear.connect_clicked(|b| {
        let Some(parent) = b.root().and_downcast::<gtk::Window>() else {
            return;
        };
        let dialog = gtk::AlertDialog::builder()
            .message("Clear clipboard history?")
            .detail("Pinned items will also be removed.")
            .buttons(["Cancel", "Clear history"])
            .cancel_button(0)
            .build();
        dialog.choose(Some(&parent), None::<&gtk::gio::Cancellable>, |answer| {
            if matches!(answer, Ok(1)) {
                let _ = prefs::set("clear_history", &glib::real_time().to_string());
            }
        });
    });
    c.add(&clear);
    page.append(c.widget());
    let screenshots = card("Screenshots", Some("When automatic copying is off, use Copy to Clipboard in the screenshot notification."));
    let copy = gtk::CheckButton::with_label("Copy screenshots to clipboard automatically");
    copy.set_active(prefs::get("screenshot_auto_copy", "true") == "true");
    copy.connect_toggled(|button| {
        if let Err(error) = prefs::set("screenshot_auto_copy", if button.is_active() { "true" } else { "false" }) {
            button.set_tooltip_text(Some(&error.to_string()));
        }
    });
    screenshots.add(&copy);
    page.append(screenshots.widget());
    page
}
fn collision(c: &Config, id: &str, keys: &str) -> Option<String> {
    for key in keys.split(',').filter(|k| !k.is_empty()) {
        if let Some(other) = c.action(key).filter(|other| *other != id) {
            return Some(format!(
                "{key} is assigned to {other}. Remove that binding first."
            ));
        }
    }
    None
}
fn save(id: &str, keys: &str) -> Result<(), String> {
    let mut c = Config::read("shortcuts.conf");
    if let Some(error) = collision(&c, id, keys) {
        return Err(error);
    }
    c.0.insert(id.into(), keys.into());
    c.save("shortcuts.conf").map_err(|e| e.to_string())
}
fn reserved(key: &str) -> bool {
    matches!(
        key,
        "Super+space" | "Alt+Tab" | "Alt+Shift+Tab" | "Alt+Shift+q" | "Ctrl+Alt+BackSpace"
    ) || key.ends_with("+Print")
        || key.contains("XF86")
        || key.starts_with("Ctrl+Alt+F")
        || key
            .strip_prefix("Super+")
            .is_some_and(|v| v.trim_start_matches("Shift+").parse::<u8>().is_ok())
}
pub fn shortcuts(bridge: &CompositorBridge) -> GtkBox {
    let page = padded();
    heading(
        &page,
        "Select a shortcut to replace it or use + to add another. Press Escape to cancel.",
    );
    let search = gtk::SearchEntry::new();
    search.set_placeholder_text(Some("Find an action or shortcut"));
    page.append(&search);
    let feedback = label("", Some("tupai-caption"));
    page.append(&feedback);
    let rows = Rc::new(
        ACTIONS
            .iter()
            .map(|&(id, name, default)| {
                let line = GtkBox::new(Orientation::Horizontal, 6);
                let title = label(name, None);
                title.set_hexpand(true);
                line.append(&title);
                let edit = Button::new();
                edit.set_tooltip_text(Some("Replace shortcut"));
                let add = Button::with_label("+");
                add.set_tooltip_text(Some("Add alternative"));
                let off = Button::with_label("Disable");
                let reset = Button::with_label("Reset");
                for button in [&edit, &add, &off, &reset] {
                    line.append(button);
                }
                (id, name, default, line, edit, add, off, reset)
            })
            .collect::<Vec<_>>(),
    );
    let c = card("Desktop shortcuts", None);
    let refresh = {
        let rows = Rc::downgrade(&rows);
        Rc::new(move || {
            let config = Config::read("shortcuts.conf");
            if let Some(rows) = rows.upgrade() {
                for (id, _, default, _, edit, ..) in rows.iter() {
                    let keys = config.value(id, default);
                    edit.set_label(if keys.is_empty() { "Disabled" } else { keys });
                }
            }
        })
    };
    let recording = Rc::new(Cell::new(None::<(&'static str, bool)>));
    for &(id, _, default, ref line, ref edit, ref add, ref off, ref reset) in rows.iter() {
        c.add(line);
        for (button, append) in [(edit, false), (add, true)] {
            let bridge = bridge.clone();
            let feedback = feedback.clone();
            let recording = recording.clone();
            button.connect_clicked(move |b| {
                b.grab_focus();
                recording.set(Some((id, append)));
                bridge.send(Command::RecordShortcut(true));
                feedback.set_label(&format!(
                    "Recording {id}… Press a combination within 15 seconds."
                ));
                let recording = recording.clone();
                let feedback = feedback.clone();
                glib::timeout_add_seconds_local_once(15, move || {
                    if recording.get() == Some((id, append)) {
                        recording.set(None);
                        feedback.set_label("Recording timed out.");
                    }
                });
            });
        }
        for (button, value) in [(off, ""), (reset, default)] {
            let feedback = feedback.clone();
            let refresh = refresh.clone();
            button.connect_clicked(move |_| {
                feedback.set_label(&save(id, value).err().unwrap_or_default());
                refresh();
            });
        }
    }
    refresh();
    page.append(c.widget());
    let reset = Button::with_label("Restore all shortcut defaults");
    {
        let refresh = refresh.clone();
        let feedback = feedback.clone();
        reset.connect_clicked(move |_| match Config::default().save("shortcuts.conf") {
            Ok(()) => {
                refresh();
                feedback.set_label("Defaults restored.")
            }
            Err(e) => feedback.set_label(&e.to_string()),
        });
    }
    page.append(&reset);
    let fixed = card(
        "Session controls",
        Some("These bindings stay available during shortcut editing."),
    );
    for (key, action) in [
        ("Super", "Launcher"),
        ("Alt+Tab / Alt+Shift+Tab", "Switch windows"),
        ("Super+Space", "Next keyboard layout"),
        ("Print / Super+Print", "Capture screen or region"),
        ("Ctrl+Alt+F1–F12", "Switch virtual terminal"),
        ("Ctrl+Alt+Backspace / Alt+Shift+Q", "Exit session"),
    ] {
        fixed.add(&key_value(key, action));
    }
    page.append(fixed.widget());
    search.connect_search_changed(move |entry| {
        let term = entry.text().to_lowercase();
        for (_, name, _, line, edit, ..) in rows.iter() {
            line.set_visible(
                name.to_lowercase().contains(&term)
                    || edit
                        .label()
                        .unwrap_or_default()
                        .to_lowercase()
                        .contains(&term),
            );
        }
    });
    let controller = gtk::EventControllerKey::new();
    controller.set_propagation_phase(gtk::PropagationPhase::Capture);
    {
        let bridge = bridge.clone();
        let recording = recording.clone();
        controller.connect_key_pressed(move |_, key, code, m| {
            let Some((id, append)) = recording.get() else {
                return glib::Propagation::Proceed;
            };
            let name = key.name().unwrap_or_default();
            if ["Shift_", "Control_", "Super_", "Alt_", "Meta_"]
                .iter()
                .any(|p| name.starts_with(p))
            {
                return glib::Propagation::Stop;
            }
            recording.set(None);
            bridge.send(Command::RecordShortcut(false));
            if key == gdk::Key::Escape {
                feedback.set_label("Cancelled");
                return glib::Propagation::Stop;
            }
            use gdk::ModifierType as M;
            let (logo, ctrl, alt, shift) = (
                m.intersects(M::SUPER_MASK | M::META_MASK),
                m.contains(M::CONTROL_MASK),
                m.contains(M::ALT_MASK),
                m.contains(M::SHIFT_MASK),
            );
            let base = gdk::Display::default()
                .and_then(|display| display.translate_key(code, M::empty(), 0))
                .map(|v| v.0)
                .unwrap_or(key);
            let key = prefs::chord(logo, ctrl, alt, shift, &base.name().unwrap_or_default());
            if !(logo || ctrl || alt) || reserved(&key) {
                feedback.set_label("Choose an available combination with Super, Ctrl or Alt.");
                return glib::Propagation::Stop;
            }
            let config = Config::read("shortcuts.conf");
            let default = ACTIONS.iter().find(|a| a.0 == id).unwrap().2;
            let old = config.value(id, default);
            let value = if append && !old.is_empty() {
                if old.split(',').any(|k| k.eq_ignore_ascii_case(&key)) {
                    old.to_owned()
                } else {
                    format!("{old},{key}")
                }
            } else {
                key
            };
            feedback.set_label(
                &save(id, &value)
                    .err()
                    .unwrap_or_else(|| format!("Saved {value}")),
            );
            refresh();
            glib::Propagation::Stop
        });
    }
    page.add_controller(controller);
    let bridge = bridge.clone();
    page.connect_unmap(move |_| {
        if recording.take().is_some() {
            bridge.send(Command::RecordShortcut(false));
        }
    });
    page
}
#[test]
fn prevent_collisions() {
    assert!(collision(&Config::default(), "terminal", "Super+e").is_some());
    assert!(reserved("Alt+Tab"));
    assert!(!reserved("Ctrl+Alt+t"));
}
