//! Persistent Quick Settings state.
//!
//! One plain `key = value` file, `$XDG_CONFIG_HOME/delima/quick.conf`, written
//! atomically (sibling temp file + `sync_all` + rename) on every real toggle.
//! Unknown keys are ignored and a malformed file falls back to the same
//! defaults as [`QuickState::new`] so a bad write can never brick the shell.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::backends::runtime::Runtime;

use super::{OskGamepadButton, OskMouseButton, OskTabletButton, PowerMode, QuickState};

/// Resolves `quick.conf` from the environment values it depends on.
fn quick_path_from(
    override_path: Option<std::ffi::OsString>,
    config_home: Option<std::ffi::OsString>,
    home: Option<std::ffi::OsString>,
) -> PathBuf {
    if let Some(path) = override_path {
        return PathBuf::from(path);
    }
    config_home
        .map(PathBuf::from)
        .or_else(|| home.map(|home| PathBuf::from(home).join(".config")))
        .unwrap_or_else(|| PathBuf::from("."))
        .join("delima")
        .join("quick.conf")
}

/// The Quick Settings file: `DELIMA_QUICK_CONFIG` wins so tests (and a nested
/// session) can redirect persistence without touching the user's config.
#[must_use]
pub fn quick_config_path() -> PathBuf {
    quick_path_from(
        std::env::var_os("DELIMA_QUICK_CONFIG"),
        std::env::var_os("XDG_CONFIG_HOME"),
        std::env::var_os("HOME"),
    )
}

/// Every persisted Quick Settings field.
#[derive(Clone, Debug, PartialEq)]
pub struct PersistedQuick {
    pub dnd: bool,
    pub bt_powered: bool,
    pub night_light: bool,
    pub wifi: bool,
    pub power_mode: PowerMode,
    pub muted: bool,
    pub volume: f64,
    pub brightness: f64,
    pub audio_output: usize,
    pub audio_input: usize,
    /// Backend device ids for the selected output/input, so restore can call
    /// `set_default_sink`/`set_default_source` before the device list is read.
    pub audio_output_id: String,
    pub audio_input_id: String,
    /// On-screen keyboard explicit triggers; all off by default.
    pub osk_controller: bool,
    pub osk_controller_button: OskGamepadButton,
    pub osk_mouse: bool,
    pub osk_mouse_button: OskMouseButton,
    pub osk_tablet: bool,
    pub osk_tablet_button: OskTabletButton,
}

impl Default for PersistedQuick {
    fn default() -> Self {
        Self {
            dnd: false,
            bt_powered: false,
            night_light: false,
            wifi: true,
            power_mode: PowerMode::Balanced,
            muted: false,
            volume: 72.0,
            brightness: 85.0,
            audio_output: 0,
            audio_input: 0,
            audio_output_id: String::new(),
            audio_input_id: String::new(),
            osk_controller: false,
            osk_controller_button: OskGamepadButton::Select,
            osk_mouse: false,
            osk_mouse_button: OskMouseButton::Middle,
            osk_tablet: false,
            osk_tablet_button: OskTabletButton::Barrel1,
        }
    }
}

/// Captures the persisted slice of `quick`.
#[must_use]
pub fn snapshot(quick: &QuickState) -> PersistedQuick {
    PersistedQuick {
        dnd: quick.dnd(),
        bt_powered: quick.bt_powered(),
        night_light: quick.night_light(),
        wifi: quick.wifi(),
        power_mode: quick.power_mode(),
        muted: quick.is_muted(),
        volume: quick.volume(),
        brightness: quick.brightness(),
        audio_output: quick.audio_output(),
        audio_input: quick.audio_input(),
        audio_output_id: quick.audio_output_id(),
        audio_input_id: quick.audio_input_id(),
        osk_controller: quick.osk_controller(),
        osk_controller_button: quick.osk_controller_button(),
        osk_mouse: quick.osk_mouse(),
        osk_mouse_button: quick.osk_mouse_button(),
        osk_tablet: quick.osk_tablet(),
        osk_tablet_button: quick.osk_tablet_button(),
    }
}

fn power_mode_name(mode: PowerMode) -> &'static str {
    match mode {
        PowerMode::PowerSaver => "power-saver",
        PowerMode::Balanced => "balanced",
        PowerMode::Performance => "performance",
    }
}

fn parse_power_mode(value: &str) -> Option<PowerMode> {
    match value {
        "power-saver" | "power_saver" => Some(PowerMode::PowerSaver),
        "balanced" => Some(PowerMode::Balanced),
        "performance" => Some(PowerMode::Performance),
        _ => None,
    }
}

/// Serializes every persisted field as `key = value` lines.
#[must_use]
pub fn serialize(state: &PersistedQuick) -> String {
    let mut out = String::new();
    out.push_str(&format!("dnd = {}\n", state.dnd));
    out.push_str(&format!("bt_powered = {}\n", state.bt_powered));
    out.push_str(&format!("night_light = {}\n", state.night_light));
    out.push_str(&format!("wifi = {}\n", state.wifi));
    out.push_str(&format!("power_mode = {}\n", power_mode_name(state.power_mode)));
    out.push_str(&format!("muted = {}\n", state.muted));
    out.push_str(&format!("volume = {}\n", state.volume));
    out.push_str(&format!("brightness = {}\n", state.brightness));
    out.push_str(&format!("audio_output = {}\n", state.audio_output));
    out.push_str(&format!("audio_input = {}\n", state.audio_input));
    out.push_str(&format!("audio_output_id = {}\n", state.audio_output_id));
    out.push_str(&format!("audio_input_id = {}\n", state.audio_input_id));
    out.push_str(&format!("osk_controller = {}\n", state.osk_controller));
    out.push_str(&format!(
        "osk_controller_button = {}\n",
        state.osk_controller_button.as_str()
    ));
    out.push_str(&format!("osk_mouse = {}\n", state.osk_mouse));
    out.push_str(&format!(
        "osk_mouse_button = {}\n",
        state.osk_mouse_button.as_str()
    ));
    out.push_str(&format!("osk_tablet = {}\n", state.osk_tablet));
    out.push_str(&format!(
        "osk_tablet_button = {}\n",
        state.osk_tablet_button.as_str()
    ));
    out
}

fn parse_bool(value: &str) -> Result<bool, ()> {
    match value {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err(()),
    }
}

fn parse_unit_interval(value: &str) -> Result<f64, ()> {
    let parsed = value.parse::<f64>().map_err(|_| ())?;
    if !parsed.is_finite() || !(0.0..=100.0).contains(&parsed) {
        return Err(());
    }
    Ok(parsed)
}

/// Parses a `quick.conf` body. A malformed known value rejects the whole file
/// so the caller falls back to defaults instead of a half-restored state.
pub fn parse(text: &str) -> Result<PersistedQuick, ()> {
    let mut state = PersistedQuick::default();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            return Err(());
        };
        let key = key.trim();
        let value = value.trim();
        match key {
            "dnd" => state.dnd = parse_bool(value)?,
            "bt_powered" => state.bt_powered = parse_bool(value)?,
            "night_light" => state.night_light = parse_bool(value)?,
            "wifi" => state.wifi = parse_bool(value)?,
            "power_mode" => {
                state.power_mode = parse_power_mode(value).ok_or(())?;
            }
            "muted" => state.muted = parse_bool(value)?,
            "volume" => state.volume = parse_unit_interval(value)?,
            "brightness" => state.brightness = parse_unit_interval(value)?,
            "audio_output" => state.audio_output = value.parse::<usize>().map_err(|_| ())?,
            "audio_input" => state.audio_input = value.parse::<usize>().map_err(|_| ())?,
            "audio_output_id" => state.audio_output_id = value.to_string(),
            "audio_input_id" => state.audio_input_id = value.to_string(),
            "osk_controller" => state.osk_controller = parse_bool(value)?,
            // An unknown or malformed binding falls back to the default for
            // that binding alone instead of rejecting the whole file.
            "osk_controller_button" => {
                state.osk_controller_button =
                    OskGamepadButton::from_name(value).unwrap_or_default();
            }
            "osk_mouse" => state.osk_mouse = parse_bool(value)?,
            "osk_mouse_button" => {
                state.osk_mouse_button = OskMouseButton::from_name(value).unwrap_or_default();
            }
            "osk_tablet" => state.osk_tablet = parse_bool(value)?,
            "osk_tablet_button" => {
                state.osk_tablet_button = OskTabletButton::from_name(value).unwrap_or_default();
            }
            // Unknown keys are ignored for forward compatibility.
            _ => {}
        }
    }
    Ok(state)
}

/// Loads `path`; a missing, empty, or malformed file yields defaults.
#[must_use]
pub fn load(path: &Path) -> PersistedQuick {
    let Ok(text) = fs::read_to_string(path) else {
        return PersistedQuick::default();
    };
    parse(&text).unwrap_or_default()
}

/// Writes `quick.conf` atomically: a private sibling temp file is flushed to
/// disk and renamed over the target, so a crash never leaves a partial write.
pub fn save(path: &Path, state: &PersistedQuick) -> Result<(), String> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    static TEMP_SERIAL: AtomicU64 = AtomicU64::new(0);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("create {}: {error}", parent.display()))?;
        let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
    }
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "quick.conf".into());
    let serial = TEMP_SERIAL.fetch_add(1, Ordering::Relaxed);
    let temp = path.with_file_name(format!(".{name}.{}.{serial}.tmp", std::process::id()));
    let result = (|| -> std::io::Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)?;
        file.write_all(serialize(state).as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::set_permissions(&temp, fs::Permissions::from_mode(0o600))?;
        fs::rename(&temp, path)
    })();
    if let Err(error) = result {
        let _ = fs::remove_file(&temp);
        return Err(format!("write {}: {error}", path.display()));
    }
    Ok(())
}

/// Backend appliers the restore path must go through.
///
/// The live implementation binds to [`Runtime`]; unit tests substitute a fake
/// that can fail a call, proving a failed restore never claims success.
pub trait RestoreBackends {
    fn set_bluetooth_powered(&self, enabled: bool) -> Result<(), String>;
    fn set_wifi(&self, enabled: bool) -> Result<(), String>;
    fn set_power_mode(&self, mode: PowerMode) -> Result<(), String>;
    fn set_volume(&self, percent: u8) -> Result<(), String>;
    fn set_mute(&self, muted: bool) -> Result<(), String>;
    fn set_default_sink(&self, id: &str) -> Result<(), String>;
    fn set_default_source(&self, id: &str) -> Result<(), String>;
    fn set_brightness(&self, percent: f64) -> Result<(), String>;
}

/// Live appliers: every call goes through the same backend path a toggle uses.
pub struct RuntimeBackends<'a> {
    runtime: &'a Runtime,
}

impl<'a> RuntimeBackends<'a> {
    #[must_use]
    pub fn new(runtime: &'a Runtime) -> Self {
        Self { runtime }
    }
}

impl RestoreBackends for RuntimeBackends<'_> {
    fn set_bluetooth_powered(&self, enabled: bool) -> Result<(), String> {
        self.runtime.set_bluetooth_powered(enabled);
        Ok(())
    }

    fn set_wifi(&self, enabled: bool) -> Result<(), String> {
        self.runtime.set_wifi(enabled);
        Ok(())
    }

    fn set_power_mode(&self, mode: PowerMode) -> Result<(), String> {
        self.runtime.set_power_mode(mode);
        Ok(())
    }

    fn set_volume(&self, percent: u8) -> Result<(), String> {
        self.runtime.set_volume(percent);
        Ok(())
    }

    fn set_mute(&self, muted: bool) -> Result<(), String> {
        self.runtime.set_mute(muted);
        Ok(())
    }

    fn set_default_sink(&self, id: &str) -> Result<(), String> {
        self.runtime.set_default_sink(id);
        Ok(())
    }

    fn set_default_source(&self, id: &str) -> Result<(), String> {
        self.runtime.set_default_source(id);
        Ok(())
    }

    fn set_brightness(&self, percent: f64) -> Result<(), String> {
        self.runtime.set_brightness(percent);
        Ok(())
    }
}

fn log_failure(field: &str, error: &str) {
    eprintln!("delima-shell: quick settings restore ({field}) failed: {error}");
}

/// Applies persisted settings through the real backend appliers.
///
/// UI fields are only committed after the backend accepts the value; a failed
/// call is logged and the previous (real) UI value stays in place. Night light
/// has no backend, so its UI value is restored directly.
pub fn restore<B: RestoreBackends + ?Sized>(
    quick: &QuickState,
    backends: &B,
    saved: &PersistedQuick,
) {
    if let Err(error) = backends.set_bluetooth_powered(saved.bt_powered) {
        log_failure("bluetooth power", &error);
    }

    match backends.set_wifi(saved.wifi) {
        Ok(()) => quick.set_wifi(saved.wifi),
        Err(error) => log_failure("wi-fi radio", &error),
    }

    match backends.set_power_mode(saved.power_mode) {
        Ok(()) => quick.set_power_mode(saved.power_mode),
        Err(error) => log_failure("power mode", &error),
    }

    let volume_percent = saved.volume.round().clamp(0.0, 100.0) as u8;
    match backends.set_volume(volume_percent) {
        Ok(()) => {
            quick.set_volume(saved.volume);
        }
        Err(error) => log_failure("volume", &error),
    }

    match backends.set_mute(saved.muted) {
        Ok(()) => quick.set_muted(saved.muted),
        Err(error) => log_failure("mute", &error),
    }

    if saved.audio_output_id.is_empty() {
        if saved.audio_output != 0 {
            log_failure("default output", "saved index has no device id");
        }
    } else {
        match backends.set_default_sink(&saved.audio_output_id) {
            Ok(()) => quick.restore_audio_output(saved.audio_output, &saved.audio_output_id),
            Err(error) => log_failure("default output", &error),
        }
    }

    if saved.audio_input_id.is_empty() {
        if saved.audio_input != 0 {
            log_failure("default input", "saved index has no device id");
        }
    } else {
        match backends.set_default_source(&saved.audio_input_id) {
            Ok(()) => quick.restore_audio_input(saved.audio_input, &saved.audio_input_id),
            Err(error) => log_failure("default input", &error),
        }
    }

    if quick.brightness_available() {
        match backends.set_brightness(saved.brightness) {
            Ok(()) => quick.set_brightness(saved.brightness),
            Err(error) => log_failure("brightness", &error),
        }
    }

    // No backend exists for night light: persist and restore the UI value only.
    quick.set_dnd(saved.dnd);
    quick.set_night_light(saved.night_light);

    // On-screen keyboard triggers are shell-local UI settings with no backend.
    quick.set_osk_controller(saved.osk_controller);
    quick.set_osk_controller_button(saved.osk_controller_button);
    quick.set_osk_mouse(saved.osk_mouse);
    quick.set_osk_mouse_button(saved.osk_mouse_button);
    quick.set_osk_tablet(saved.osk_tablet);
    quick.set_osk_tablet_button(saved.osk_tablet_button);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::HashSet;

    use crate::quick_state::AudioDeviceRow;

    fn scratch(name: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!(
            "delima-quick-persist-{name}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        base
    }

    fn populated() -> (QuickState, PersistedQuick) {
        let quick = QuickState::new();
        quick.set_audio_devices(
            vec![
                AudioDeviceRow {
                    id: "sink-0".into(),
                    name: "Speakers".into(),
                },
                AudioDeviceRow {
                    id: "sink-1".into(),
                    name: "Headphones".into(),
                },
            ],
            vec![
                AudioDeviceRow {
                    id: "src-0".into(),
                    name: "Mic".into(),
                },
                AudioDeviceRow {
                    id: "src-1".into(),
                    name: "USB Mic".into(),
                },
            ],
        );
        quick.set_audio_output(1);
        quick.set_audio_input(1);
        quick.set_dnd(true);
        quick.set_night_light(true);
        quick.set_wifi(false);
        quick.set_power_mode(PowerMode::Performance);
        quick.set_muted(true);
        quick.set_volume(37.5);
        quick.set_brightness(64.0);
        quick.set_bluetooth_state(true, true, Vec::new());
        quick.set_osk_controller(true);
        quick.set_osk_controller_button(OskGamepadButton::Start);
        quick.set_osk_mouse(true);
        quick.set_osk_mouse_button(OskMouseButton::Right);
        quick.set_osk_tablet(true);
        quick.set_osk_tablet_button(OskTabletButton::Barrel2);
        let saved = snapshot(&quick);
        (quick, saved)
    }

    #[test]
    fn round_trips_every_persisted_field() {
        let dir = scratch("roundtrip");
        let path = dir.join("quick.conf");
        let (_, saved) = populated();
        assert!(saved.dnd && saved.night_light && saved.bt_powered);
        assert!(!saved.wifi && saved.muted);
        assert_eq!(saved.power_mode, PowerMode::Performance);
        assert_eq!(saved.volume, 37.5);
        assert_eq!(saved.brightness, 64.0);
        assert_eq!(saved.audio_output, 1);
        assert_eq!(saved.audio_input, 1);
        assert_eq!(saved.audio_output_id, "sink-1");
        assert_eq!(saved.audio_input_id, "src-1");
        assert!(saved.osk_controller);
        assert_eq!(saved.osk_controller_button, OskGamepadButton::Start);
        assert!(saved.osk_mouse);
        assert_eq!(saved.osk_mouse_button, OskMouseButton::Right);
        assert!(saved.osk_tablet);
        assert_eq!(saved.osk_tablet_button, OskTabletButton::Barrel2);

        save(&path, &saved).unwrap();
        assert_eq!(load(&path), saved);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_empty_and_malformed_files_fall_back_to_defaults() {
        let dir = scratch("malformed");
        let missing = dir.join("missing.conf");
        assert_eq!(load(&missing), PersistedQuick::default());

        let empty = dir.join("empty.conf");
        fs::write(&empty, "").unwrap();
        assert_eq!(load(&empty), PersistedQuick::default());

        let garbage = dir.join("garbage.conf");
        fs::write(&garbage, "not a key value line\n").unwrap();
        assert_eq!(load(&garbage), PersistedQuick::default());

        let bad_bool = dir.join("bad-bool.conf");
        fs::write(&bad_bool, "dnd = maybe\nwifi = false\n").unwrap();
        assert_eq!(load(&bad_bool), PersistedQuick::default());

        let unknown = dir.join("unknown.conf");
        fs::write(
            &unknown,
            "# comment\nfuture_key = whatever\ndnd = true\nvolume = 55\n",
        )
        .unwrap();
        let parsed = load(&unknown);
        assert!(parsed.dnd);
        assert_eq!(parsed.volume, 55.0);
        assert_eq!(parsed.wifi, true, "unmentioned fields keep defaults");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn osk_bindings_round_trip_through_serialize_and_parse() {
        let mut saved = PersistedQuick::default();
        saved.osk_controller = true;
        saved.osk_controller_button = OskGamepadButton::DPadLeft;
        saved.osk_mouse = true;
        saved.osk_mouse_button = OskMouseButton::Extra;
        saved.osk_tablet = true;
        saved.osk_tablet_button = OskTabletButton::Barrel2;
        let text = serialize(&saved);
        assert!(text.contains("osk_controller_button = dpad_left"));
        assert!(text.contains("osk_mouse_button = extra"));
        assert!(text.contains("osk_tablet_button = barrel2"));
        assert_eq!(parse(&text), Ok(saved));
    }

    #[test]
    fn invalid_or_unknown_osk_bindings_fall_back_to_defaults_without_panicking() {
        let parsed = parse(
            "osk_controller = true\n\
             osk_controller_button = not_a_button\n\
             osk_mouse = true\n\
             osk_mouse_button = 999\n\
             osk_tablet = true\n\
             osk_tablet_button = sideways\n",
        )
        .expect("an unknown binding must not reject the whole file");
        assert!(parsed.osk_controller);
        assert_eq!(parsed.osk_controller_button, OskGamepadButton::Select);
        assert!(parsed.osk_mouse);
        assert_eq!(parsed.osk_mouse_button, OskMouseButton::Middle);
        assert!(parsed.osk_tablet);
        assert_eq!(parsed.osk_tablet_button, OskTabletButton::Barrel1);
        assert_eq!(parsed.dnd, PersistedQuick::default().dnd);

        let unknown_key = parse(
            "osk_controller_button = whatever\n\
             osk_future_binding = none\n\
             debug = true\n",
        )
        .expect("unknown keys stay ignored");
        assert_eq!(unknown_key.osk_controller_button, OskGamepadButton::Select);
    }

    #[test]
    fn atomic_write_replaces_the_file_and_leaves_no_temp_file() {
        let dir = scratch("atomic");
        let path = dir.join("quick.conf");
        save(&path, &PersistedQuick::default()).unwrap();
        let mut changed = PersistedQuick::default();
        changed.dnd = true;
        save(&path, &changed).unwrap();
        assert!(load(&path).dnd);
        let names: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["quick.conf"], "no temp file survives the rename");
        let _ = fs::remove_dir_all(&dir);
    }

    #[derive(Default)]
    struct FakeBackends {
        calls: RefCell<Vec<String>>,
        failures: RefCell<HashSet<&'static str>>,
    }

    impl FakeBackends {
        fn fail(&self, field: &'static str) {
            self.failures.borrow_mut().insert(field);
        }

        fn record(&self, field: &'static str, value: String) -> Result<(), String> {
            self.calls.borrow_mut().push(format!("{field}={value}"));
            if self.failures.borrow().contains(field) {
                Err(format!("{field} refused"))
            } else {
                Ok(())
            }
        }

        fn calls(&self) -> Vec<String> {
            self.calls.borrow().clone()
        }
    }

    impl RestoreBackends for FakeBackends {
        fn set_bluetooth_powered(&self, enabled: bool) -> Result<(), String> {
            self.record("bt", enabled.to_string())
        }
        fn set_wifi(&self, enabled: bool) -> Result<(), String> {
            self.record("wifi", enabled.to_string())
        }
        fn set_power_mode(&self, mode: PowerMode) -> Result<(), String> {
            self.record("power", power_mode_name(mode).into())
        }
        fn set_volume(&self, percent: u8) -> Result<(), String> {
            self.record("volume", percent.to_string())
        }
        fn set_mute(&self, muted: bool) -> Result<(), String> {
            self.record("mute", muted.to_string())
        }
        fn set_default_sink(&self, id: &str) -> Result<(), String> {
            self.record("sink", id.into())
        }
        fn set_default_source(&self, id: &str) -> Result<(), String> {
            self.record("source", id.into())
        }
        fn set_brightness(&self, percent: f64) -> Result<(), String> {
            self.record("brightness", percent.to_string())
        }
    }

    #[test]
    fn restore_reapplies_every_field_to_the_backend() {
        let (_, saved) = populated();
        let quick = QuickState::new();
        let fake = FakeBackends::default();
        restore(&quick, &fake, &saved);

        let calls = fake.calls();
        for expected in [
            "bt=true",
            "wifi=false",
            "power=performance",
            "volume=38",
            "mute=true",
            "sink=sink-1",
            "source=src-1",
            "brightness=64",
        ] {
            assert!(calls.iter().any(|call| call == expected), "missing {expected}: {calls:?}");
        }
        assert!(quick.dnd());
        assert!(quick.night_light());
        assert!(!quick.wifi());
        assert_eq!(quick.power_mode(), PowerMode::Performance);
        assert!(quick.is_muted());
        assert_eq!(quick.volume(), 37.5);
        assert_eq!(quick.brightness(), 64.0);
        assert_eq!(quick.audio_output(), 1);
        assert_eq!(quick.audio_input(), 1);
        assert_eq!(quick.audio_output_id(), "sink-1");
        assert_eq!(quick.audio_input_id(), "src-1");
    }

    #[test]
    fn failed_backend_call_leaves_ui_showing_the_backend_state() {
        let (_, saved) = populated();
        // Seed the UI with the real backend state the failed restore must keep.
        let quick = QuickState::new();
        quick.set_audio_devices(
            vec![AudioDeviceRow {
                id: "real-sink".into(),
                name: "Real Output".into(),
            }],
            vec![AudioDeviceRow {
                id: "real-src".into(),
                name: "Real Mic".into(),
            }],
        );
        quick.set_audio_output(0);
        quick.set_audio_input(0);
        quick.set_wifi(true);
        quick.set_power_mode(PowerMode::Balanced);
        quick.set_muted(false);
        quick.set_volume(72.0);
        quick.set_brightness(85.0);
        quick.set_bluetooth_state(true, true, Vec::new());

        let fake = FakeBackends::default();
        for field in [
            "bt",
            "wifi",
            "power",
            "volume",
            "mute",
            "sink",
            "source",
            "brightness",
        ] {
            fake.fail(field);
        }
        restore(&quick, &fake, &saved);

        assert_eq!(fake.calls().len(), 8, "every applier was attempted");
        assert!(quick.bt_available());
        assert!(quick.bt_powered(), "Bluetooth stays at the adapter's real state");
        assert!(quick.wifi(), "Wi-Fi stays at the radio's real state");
        assert_eq!(quick.power_mode(), PowerMode::Balanced);
        assert!(!quick.is_muted());
        assert_eq!(quick.volume(), 72.0);
        assert_eq!(quick.brightness(), 85.0);
        assert_eq!(quick.audio_output(), 0);
        assert_eq!(quick.audio_output_id(), "real-sink");
        assert_eq!(quick.audio_input(), 0);
        assert_eq!(quick.audio_input_id(), "real-src");
        // UI-only fields have no backend to fail.
        assert!(quick.dnd());
        assert!(quick.night_light());
    }

    #[test]
    fn no_backlight_skips_brightness_restore() {
        let mut saved = PersistedQuick::default();
        saved.brightness = 90.0;
        let quick = QuickState::new();
        quick.set_brightness_available(false);
        quick.set_brightness(42.0);
        let fake = FakeBackends::default();
        restore(&quick, &fake, &saved);
        assert!(!fake.calls().iter().any(|call| call.starts_with("brightness=")));
        assert_eq!(quick.brightness(), 42.0);
        assert!(!quick.brightness_available());
    }

    #[test]
    fn every_toggle_persists_immediately() {
        let dir = scratch("toggles");
        let path = dir.join("quick.conf");
        let quick = QuickState::new();
        quick.set_audio_devices(
            vec![
                AudioDeviceRow {
                    id: "sink-0".into(),
                    name: "Speakers".into(),
                },
                AudioDeviceRow {
                    id: "sink-1".into(),
                    name: "Headphones".into(),
                },
            ],
            vec![
                AudioDeviceRow {
                    id: "src-0".into(),
                    name: "Mic".into(),
                },
                AudioDeviceRow {
                    id: "src-1".into(),
                    name: "USB Mic".into(),
                },
            ],
        );
        quick.enable_persistence(path.clone());

        quick.set_dnd(true);
        assert!(load(&path).dnd);
        quick.set_night_light(true);
        assert!(load(&path).night_light);
        quick.set_wifi(false);
        assert!(!load(&path).wifi);
        quick.set_power_mode(PowerMode::PowerSaver);
        assert_eq!(load(&path).power_mode, PowerMode::PowerSaver);
        quick.set_muted(true);
        assert!(load(&path).muted);
        quick.set_volume(33.0);
        assert_eq!(load(&path).volume, 33.0);
        quick.set_brightness(51.0);
        assert_eq!(load(&path).brightness, 51.0);
        quick.set_audio_output(1);
        assert_eq!(load(&path).audio_output, 1);
        assert_eq!(load(&path).audio_output_id, "sink-1");
        quick.set_audio_input(1);
        assert_eq!(load(&path).audio_input, 1);
        assert_eq!(load(&path).audio_input_id, "src-1");
        quick.set_bluetooth_state(true, true, Vec::new());
        assert!(load(&path).bt_powered);
        quick.set_bluetooth_powered(false);
        assert!(!load(&path).bt_powered);
        quick.set_osk_controller(true);
        assert!(load(&path).osk_controller);
        quick.set_osk_controller_button(OskGamepadButton::North);
        assert_eq!(load(&path).osk_controller_button, OskGamepadButton::North);
        quick.set_osk_mouse(true);
        assert!(load(&path).osk_mouse);
        quick.set_osk_mouse_button(OskMouseButton::Side);
        assert_eq!(load(&path).osk_mouse_button, OskMouseButton::Side);
        quick.set_osk_tablet(true);
        assert!(load(&path).osk_tablet);
        quick.set_osk_tablet_button(OskTabletButton::Barrel2);
        assert_eq!(load(&path).osk_tablet_button, OskTabletButton::Barrel2);
        let _ = fs::remove_dir_all(&dir);
    }
}
