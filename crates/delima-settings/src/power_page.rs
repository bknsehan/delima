//! Power page: hardware-aware power management.
//!
//! The page is built from one sysfs probe: an AC-only desktop gets a source
//! line and the power-profile selector, a battery-equipped machine additionally
//! gets the live charge readout and the charge threshold control.

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use delima_settings::{POWER_SUPPLY_ROOT, PowerSupply, probe_power_supply, write_charge_threshold};
use delima_system::power;
use gtk::prelude::*;
use gtk::{
    Align, Box as GtkBox, Button, CheckButton, Image, Label, Orientation, ProgressBar, Scale,
};

use crate::ui::{card, heading, label, padded, row};

/// Charge thresholds the kernel accepts for a battery that is in use.
const THRESHOLD_MIN: f64 = 60.0;
/// Upper end of the supported threshold range.
const THRESHOLD_MAX: f64 = 100.0;
/// Threshold step.
const THRESHOLD_STEP: f64 = 5.0;
/// How often the profile card re-reads the daemon while visible.
const PROFILE_REFRESH_SECONDS: u32 = 3;

/// Power profiles exposed through `powerprofilesctl`.
const PROFILES: [(&str, &str, &str); 3] = [
    (
        "Power Saver",
        "power-saver",
        "power-profile-power-saver-symbolic",
    ),
    ("Balanced", "balanced", "power-profile-balanced-symbolic"),
    (
        "Performance",
        "performance",
        "power-profile-performance-symbolic",
    ),
];

const PROFILE_COUNT: usize = PROFILES.len();

/// Which known profiles the daemon offers and which one is active.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct ProfileSnapshot {
    available: [bool; PROFILE_COUNT],
    active: Option<usize>,
}

/// State shared by the profile card's widgets and callbacks.
struct ProfileUi {
    widget: GtkBox,
    radios: Vec<(&'static str, &'static str, CheckButton)>,
    /// `true` while the UI is being updated from daemon/probe state.
    syncing: Rc<Cell<bool>>,
    /// `true` while a list/get query is in flight.
    busy: Rc<Cell<bool>>,
    /// Number of in-flight `powerprofilesctl set` commands.
    pending: Rc<Cell<u32>>,
    /// Active known-profile index as last reported by the daemon.
    active: Cell<Option<usize>>,
    status: Label,
    action_status: Label,
    supply: PowerSupply,
}

/// Builds the Power page.
pub(crate) fn build() -> GtkBox {
    let page = padded();
    heading(
        &page,
        "Battery state and power profiles, read straight from the hardware this machine actually has.",
    );

    let supply = probe_power_supply(Path::new(POWER_SUPPLY_ROOT));
    page.append(source_card(&supply).widget());
    page.append(profile_card(&supply).widget());
    page
}

/// Power source card: AC-only desktops get no battery UI at all.
fn source_card(supply: &PowerSupply) -> tupai::TupaiCard {
    let card = card(
        "Power Source",
        Some("Detected from /sys/class/power_supply; peripheral batteries are ignored."),
    );
    let headline = label(&supply.headline(), Some("tupai-value"));
    card.add(&headline);

    let Some(battery) = supply.primary().cloned() else {
        card.add(&label(
            "No hardware battery on this machine: it draws AC power only, so there is no charge \
             level or charge threshold to show.",
            Some("tupai-caption"),
        ));
        return card;
    };

    let icon = Image::from_icon_name(battery_icon_name(battery.capacity, &battery.status));
    let bar = ProgressBar::new();
    bar.add_css_class("tupai-osd-bar");
    bar.set_fraction(f64::from(battery.capacity) / 100.0);
    let details = label(
        &format!("{} · {}", battery.name, battery.status),
        Some("tupai-caption"),
    );
    let readout = row(8);
    readout.append(&icon);
    readout.append(&headline);
    card.add(&readout);
    card.add(&bar);
    card.add(&details);

    let threshold = threshold_control(&battery);
    card.add(&threshold);

    // Live readout: a five-second refresh, only while a battery exists.
    {
        let headline = headline.clone();
        let bar = bar.clone();
        let details = details.clone();
        let icon = icon.clone();
        gtk::glib::timeout_add_seconds_local(5, move || {
            let refreshed = probe_power_supply(Path::new(POWER_SUPPLY_ROOT));
            if let Some(battery) = refreshed.primary() {
                headline.set_label(&refreshed.headline());
                bar.set_fraction(f64::from(battery.capacity) / 100.0);
                details.set_label(&format!("{} · {}", battery.name, battery.status));
                icon.set_icon_name(Some(battery_icon_name(battery.capacity, &battery.status)));
            }
            gtk::glib::ControlFlow::Continue
        });
    }
    card
}

/// Charge threshold slider, its apply button and the permission hint.
fn threshold_control(battery: &delima_settings::BatteryInfo) -> GtkBox {
    let container = GtkBox::new(Orientation::Vertical, 6);
    container.append(&label("Battery Charge Threshold", Some("tupai-caption")));

    let current = f64::from(battery.charge_limit.unwrap_or(100));
    let scale = Scale::with_range(
        Orientation::Horizontal,
        THRESHOLD_MIN,
        THRESHOLD_MAX,
        THRESHOLD_STEP,
    );
    scale.set_value(current.clamp(THRESHOLD_MIN, THRESHOLD_MAX));
    scale.set_draw_value(true);
    scale.set_value_pos(gtk::PositionType::Right);
    scale.set_hexpand(true);
    scale.add_mark(THRESHOLD_MIN, gtk::PositionType::Bottom, Some("60"));
    scale.add_mark(80.0, gtk::PositionType::Bottom, Some("80"));
    scale.add_mark(THRESHOLD_MAX, gtk::PositionType::Bottom, Some("100"));
    container.append(&scale);

    let hint = label("", Some("tupai-caption"));
    let actions = row(8);
    let apply = Button::with_label("Apply Threshold");
    apply.add_css_class(tupai::style::SECONDARY);
    actions.append(&apply);
    container.append(&actions);
    container.append(&hint);

    let Some(path) = battery.threshold_path.clone() else {
        scale.set_sensitive(false);
        apply.set_sensitive(false);
        hint.set_label(
            "This battery exposes no charge threshold attribute \
             (charge_control_end_threshold / charge_stop_threshold).",
        );
        return container;
    };
    if !battery.threshold_writable {
        hint.set_label(
            "Read-only for this user: writing the threshold needs root or a udev rule on the \
             sysfs attribute.",
        );
    }
    let write_path: Rc<PathBuf> = Rc::new(path);
    let pressed = Rc::new(Cell::new(false));
    {
        let hint = hint.clone();
        let pressed = pressed.clone();
        apply.connect_clicked(move |_| {
            let percent = scale.value().round().clamp(THRESHOLD_MIN, THRESHOLD_MAX) as u8;
            pressed.set(true);
            match write_charge_threshold(&write_path, percent) {
                Ok(()) => hint.set_label(&format!("Charge threshold set to {percent}%.")),
                Err(message) => hint.set_label(&message),
            }
            pressed.set(false);
        });
    }
    container
}

/// Power profile selector, backed by `powerprofilesctl` when it exists.
///
/// Applying a profile runs off the UI thread: `powerprofilesctl` talks to the
/// daemon over D-Bus and can take tens of milliseconds, which would stall the
/// window if it ran in the click handler.
fn profile_card(supply: &PowerSupply) -> tupai::TupaiCard {
    let card = card(
        "Power Mode",
        Some("Applied system-wide through powerprofilesctl when the daemon is installed."),
    );
    let radios: Vec<(&str, &str, CheckButton)> = PROFILES
        .iter()
        .map(|(title, profile, _)| (*title, *profile, CheckButton::with_label(title)))
        .collect();
    for (_, _, radio) in &radios[1..] {
        radio.set_group(Some(&radios[0].2));
    }
    let status = label("", Some("tupai-caption"));
    let action_status = label("", Some("tupai-caption"));
    for (_, _, radio) in &radios {
        radio.set_halign(Align::Start);
        // Profiles stay hidden until the daemon says they exist.
        radio.set_visible(false);
        radio.set_sensitive(false);
        card.add(radio);
    }
    card.add(&status);

    let actions = row(8);
    let refresh = Button::with_label("Refresh");
    refresh.add_css_class(tupai::style::SECONDARY);
    actions.append(&refresh);
    card.add(&actions);
    card.add(&action_status);

    let ui = Rc::new(ProfileUi {
        widget: card.widget().clone(),
        radios,
        syncing: Rc::new(Cell::new(false)),
        busy: Rc::new(Cell::new(false)),
        pending: Rc::new(Cell::new(0)),
        active: Cell::new(None),
        status,
        action_status,
        supply: supply.clone(),
    });

    for (title, profile, radio) in ui.radios.clone() {
        let weak = Rc::downgrade(&ui);
        radio.connect_toggled(move |radio| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if ui.syncing.get() || !radio.is_active() {
                return;
            }
            let Some(command) = power::set_profile_command(profile) else {
                ui.action_status.set_label(&format!(
                    "Could not switch to “{title}”: powerprofilesctl is unavailable."
                ));
                select_active(&ui, ui.active.get());
                return;
            };
            ui.pending.set(ui.pending.get().saturating_add(1));
            ui.action_status.set_label(&format!("Applying “{title}”…"));
            let ui = ui.clone();
            let title = title.to_string();
            gtk::glib::spawn_future_local(async move {
                let outcome = run_command_async(command).await;
                ui.pending.set(ui.pending.get().saturating_sub(1));
                match outcome {
                    Ok(()) => ui
                        .action_status
                        .set_label(&format!("Applied power profile “{title}”.")),
                    Err(message) => {
                        ui.action_status
                            .set_label(&format!("Could not switch to “{title}”: {message}"));
                        refresh_profiles(&ui);
                    }
                }
            });
        });
    }

    {
        let weak = Rc::downgrade(&ui);
        refresh.connect_clicked(move |_| {
            if let Some(ui) = weak.upgrade() {
                refresh_profiles(&ui);
            }
        });
    }
    {
        let weak = Rc::downgrade(&ui);
        card.widget().connect_map(move |_| {
            if let Some(ui) = weak.upgrade() {
                refresh_profiles(&ui);
            }
        });
    }
    // Lightweight polling while the card is visible keeps Shell Quick Panel
    // changes reflected without querying in the background.
    {
        let weak = Rc::downgrade(&ui);
        gtk::glib::timeout_add_seconds_local(PROFILE_REFRESH_SECONDS, move || {
            let Some(ui) = weak.upgrade() else {
                return gtk::glib::ControlFlow::Break;
            };
            if ui.widget.is_mapped() && ui.pending.get() == 0 {
                refresh_profiles(&ui);
            }
            gtk::glib::ControlFlow::Continue
        });
    }

    if supply.power_profiles && !mock_system() {
        refresh_profiles(&ui);
    } else {
        show_fallback(
            &ui,
            &ui.supply,
            "powerprofilesctl is not installed; profiles are unavailable",
        );
    }
    card
}

/// Queries the daemon for available and active profiles and syncs the radios.
fn refresh_profiles(ui: &Rc<ProfileUi>) {
    if ui.busy.get() || ui.pending.get() > 0 {
        return;
    }
    if mock_system() {
        show_fallback(
            ui,
            &ui.supply,
            "powerprofilesctl probing is disabled in mock mode",
        );
        return;
    }
    let Some(list_command) = power::list_profiles_command() else {
        show_fallback(
            ui,
            &ui.supply,
            "powerprofilesctl is not installed; profiles are unavailable",
        );
        return;
    };
    let Some(current_command) = power::current_profile_command() else {
        show_fallback(
            ui,
            &ui.supply,
            "powerprofilesctl could not query the active profile",
        );
        return;
    };
    ui.busy.set(true);
    let ui = ui.clone();
    gtk::glib::spawn_future_local(async move {
        let list_result = run_command_capture(list_command).await;
        let current_result = run_command_capture(current_command).await;
        ui.busy.set(false);
        if ui.pending.get() > 0 {
            return;
        }
        match list_result {
            Ok(list_text) => {
                let current = current_result
                    .ok()
                    .and_then(|text| power::parse_powerprofiles_current(&text));
                let snapshot = snapshot_from_daemon(&list_text, current.as_deref());
                if !snapshot.available.iter().any(|available| *available) {
                    let supply = fresh_supply(&ui.supply);
                    show_fallback(
                        &ui,
                        &supply,
                        "powerprofilesctl reported no usable power profiles",
                    );
                    return;
                }
                apply_snapshot(&ui, &snapshot);
                match snapshot.active {
                    Some(index) => ui.status.set_label(&format!(
                        "Active system power profile: {}.",
                        PROFILES[index].0
                    )),
                    None => ui
                        .status
                        .set_label("powerprofilesctl did not report an active power profile."),
                }
            }
            Err(message) => {
                let supply = fresh_supply(&ui.supply);
                show_fallback(
                    &ui,
                    &supply,
                    &format!("Could not read power profiles: {message}"),
                );
            }
        }
    });
}

/// Updates radio visibility and selection from a daemon snapshot under the guard.
fn apply_snapshot(ui: &ProfileUi, snapshot: &ProfileSnapshot) {
    with_sync_guard(&ui.syncing, || {
        for (index, (_, _, radio)) in ui.radios.iter().enumerate() {
            let available = snapshot.available[index];
            radio.set_visible(available);
            radio.set_sensitive(available);
            if available && snapshot.active == Some(index) {
                radio.set_active(true);
            }
        }
    });
    ui.active.set(snapshot.active);
}

/// Restores the last daemon-reported active radio without firing a set.
fn select_active(ui: &ProfileUi, active: Option<usize>) {
    let Some(index) = active else {
        return;
    };
    let Some((_, _, radio)) = ui.radios.get(index) else {
        return;
    };
    with_sync_guard(&ui.syncing, || {
        radio.set_active(true);
    });
}

/// Hides the profile choices and shows the sysfs/ACPI fallback readout.
fn show_fallback(ui: &ProfileUi, supply: &PowerSupply, reason: &str) {
    with_sync_guard(&ui.syncing, || {
        for (_, _, radio) in &ui.radios {
            radio.set_visible(false);
            radio.set_sensitive(false);
        }
    });
    ui.status
        .set_label(&format!("{reason}. {}", fallback_status(supply)));
}

/// Runs `update` while the toggled-handler guard is set, restoring its prior state.
fn with_sync_guard(guard: &Rc<Cell<bool>>, update: impl FnOnce()) {
    let previous = guard.replace(true);
    update();
    guard.set(previous);
}

/// Reads the active profile from a fresh probe when live, or the build snapshot.
fn fresh_supply(fallback: &PowerSupply) -> PowerSupply {
    if mock_system() {
        fallback.clone()
    } else {
        probe_power_supply(Path::new(POWER_SUPPLY_ROOT))
    }
}

/// Whether the host power state must not be queried or mutated.
fn mock_system() -> bool {
    delima_system::mock() || std::env::var("DELIMA_MOCK_SYSTEM").ok().as_deref() == Some("1")
}

/// Builds a profile snapshot from raw `powerprofilesctl list` and `get` output.
fn snapshot_from_daemon(list_output: &str, current_output: Option<&str>) -> ProfileSnapshot {
    let profiles = power::parse_powerprofiles(list_output);
    let current = current_output.and_then(power::parse_powerprofiles_current);
    snapshot_for(&profiles, current.as_deref())
}

/// Selects the available known profiles and the active one from parsed rows.
fn snapshot_for(profiles: &[power::PowerProfile], current: Option<&str>) -> ProfileSnapshot {
    let mut available = [false; PROFILE_COUNT];
    for (index, (_, mode, _)) in PROFILES.iter().enumerate() {
        available[index] = profiles.iter().any(|profile| profile.mode == *mode);
    }
    let index_for = |mode: &str| {
        PROFILES
            .iter()
            .position(|(_, known, _)| *known == mode.trim())
            .filter(|index| available[*index])
    };
    let active = current.and_then(index_for).or_else(|| {
        profiles
            .iter()
            .find(|profile| profile.active)
            .and_then(|profile| index_for(&profile.mode))
    });
    ProfileSnapshot { available, active }
}

/// Human-readable sysfs/ACPI status used when the profile daemon is unavailable.
fn fallback_status(supply: &PowerSupply) -> String {
    let state = match supply.primary() {
        Some(battery) => format!(
            "{} · {}% · {}",
            battery.name, battery.capacity, battery.status
        ),
        None if supply.mains => "AC power".to_string(),
        None => "no AC adapter or battery in sysfs".to_string(),
    };
    format!("ACPI/sysfs fallback: {state}.")
}

/// Runs `command` off the UI thread and resolves with its outcome.
///
/// GLib spawns the child and reports completion through the main loop, so the
/// window keeps painting while the daemon answers.
async fn run_command_async(command: delima_system::Command) -> Result<(), String> {
    run_command_capture(command).await.map(|_| ())
}

/// Runs `command` off the UI thread and resolves with its stdout.
async fn run_command_capture(command: delima_system::Command) -> Result<String, String> {
    use gtk::gio;

    let mut argv: Vec<std::ffi::OsString> = vec![command.program.into()];
    argv.extend(command.args.iter().cloned());
    let borrowed: Vec<&std::ffi::OsStr> = argv.iter().map(std::ffi::OsString::as_os_str).collect();
    let flags = gio::SubprocessFlags::STDOUT_PIPE | gio::SubprocessFlags::STDERR_PIPE;
    let label = command.display();
    let subprocess = gio::Subprocess::newv(&borrowed, flags)
        .map_err(|error| format!("could not run {label}: {error}"))?;
    let (stdout, stderr) = subprocess
        .communicate_utf8_future(None)
        .await
        .map_err(|error| format!("{label} failed: {error}"))?;
    if subprocess.exit_status() != 0 {
        let message = stderr
            .map(|text| text.trim().to_string())
            .filter(|text| !text.is_empty())
            .unwrap_or_else(|| format!("{label} exited with status {}", subprocess.exit_status()));
        return Err(message);
    }
    Ok(stdout.map(String::from).unwrap_or_default())
}

/// Battery icon for a charge level and kernel status.
fn battery_icon_name(capacity: u8, status: &str) -> &'static str {
    if status.eq_ignore_ascii_case("charging") {
        return "battery-good-charging-symbolic";
    }
    if status.eq_ignore_ascii_case("full") {
        return "battery-full-charged-symbolic";
    }
    match capacity {
        0..=15 => "battery-caution-symbolic",
        16..=40 => "battery-low-symbolic",
        41..=80 => "battery-good-symbolic",
        _ => "battery-full-symbolic",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn battery_icons_track_charge_and_status() {
        assert_eq!(
            battery_icon_name(12, "Discharging"),
            "battery-caution-symbolic"
        );
        assert_eq!(battery_icon_name(30, "Discharging"), "battery-low-symbolic");
        assert_eq!(
            battery_icon_name(60, "Discharging"),
            "battery-good-symbolic"
        );
        assert_eq!(
            battery_icon_name(95, "Discharging"),
            "battery-full-symbolic"
        );
        assert_eq!(
            battery_icon_name(20, "Charging"),
            "battery-good-charging-symbolic"
        );
        assert_eq!(
            battery_icon_name(100, "Full"),
            "battery-full-charged-symbolic"
        );
    }

    #[test]
    fn snapshot_uses_current_profile_over_stale_list_marker() {
        let list = "power-saver:\nbalanced:  [ active ]  [ 0.55 ]\nperformance:\n";
        let snapshot = snapshot_from_daemon(list, Some("performance\n"));
        assert_eq!(snapshot.available, [true, true, true]);
        assert_eq!(snapshot.active, Some(2));
    }

    #[test]
    fn snapshot_falls_back_to_the_list_active_marker() {
        let list = "power-saver:\nbalanced:  [ active ]\nperformance:\n";
        let snapshot = snapshot_from_daemon(list, Some("error: no daemon"));
        assert_eq!(snapshot.active, Some(1));

        let star = snapshot_from_daemon("* power-saver:\nbalanced:\n", None);
        assert_eq!(star.active, Some(0));
    }

    #[test]
    fn snapshot_hides_profiles_missing_from_the_daemon_list() {
        let snapshot =
            snapshot_from_daemon("power-saver:\nbalanced: [ active ]\n", Some("balanced"));
        assert_eq!(snapshot.available, [true, true, false]);
        assert_eq!(snapshot.active, Some(1));
    }

    #[test]
    fn snapshot_ignores_a_current_profile_that_is_not_available() {
        let snapshot =
            snapshot_from_daemon("power-saver:\nbalanced: [ active ]\n", Some("performance"));
        assert_eq!(snapshot.available, [true, true, false]);
        assert_eq!(snapshot.active, Some(1));
    }

    #[test]
    fn snapshot_rejects_empty_or_noisy_daemon_output() {
        assert_eq!(
            snapshot_from_daemon("not a profile header\n\n", Some("balanced")),
            ProfileSnapshot::default()
        );
        let snapshot = snapshot_from_daemon("balanced: [ active ]\n", Some("two words"));
        assert_eq!(snapshot.available, [false, true, false]);
        assert_eq!(snapshot.active, Some(1));

        let profiles = power::parse_powerprofiles("balanced: [ active ]\n");
        let snapshot = snapshot_for(&profiles, Some("  balanced  "));
        let visible: HashSet<&str> = PROFILES
            .iter()
            .zip(snapshot.available)
            .filter_map(|((_, mode, _), available)| available.then_some(*mode))
            .collect();
        assert_eq!(visible, HashSet::from(["balanced"]));
        assert_eq!(snapshot.active, Some(1));
    }

    #[test]
    fn sync_guard_is_set_while_updating_and_restored_afterwards() {
        let guard = Rc::new(Cell::new(false));
        with_sync_guard(&guard, || assert!(guard.get()));
        assert!(!guard.get());

        guard.set(true);
        with_sync_guard(&guard, || assert!(guard.get()));
        assert!(guard.get());
    }

    #[test]
    fn fallback_status_reports_sysfs_battery_or_ac_state() {
        let battery = PowerSupply {
            batteries: vec![delima_settings::BatteryInfo {
                name: "BAT0".to_string(),
                capacity: 78,
                status: "Discharging".to_string(),
                charge_limit: None,
                threshold_path: None,
                threshold_writable: false,
            }],
            mains: true,
            power_profiles: false,
        };
        let text = fallback_status(&battery);
        assert!(text.contains("ACPI/sysfs fallback"));
        assert!(text.contains("BAT0"));
        assert!(text.contains("78%"));
        assert!(text.contains("Discharging"));

        let ac = PowerSupply {
            mains: true,
            power_profiles: false,
            ..PowerSupply::default()
        };
        assert!(fallback_status(&ac).contains("AC power"));

        let none = PowerSupply::default();
        assert!(fallback_status(&none).contains("no AC adapter or battery"));
    }
}
