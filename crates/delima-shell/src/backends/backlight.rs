//! Backlight: sysfs probe plus debounced `brightnessctl` writes.
//!
//! An AC-only desktop on an external monitor has no `/sys/class/backlight`
//! entry, so [`State::probe`] reports absence and the UI hides the Brightness
//! slider (or labels it "External monitor") instead of offering a dead control.

use super::{Debouncer, LastValue, run_quiet};
use delima_system::backlight;
use std::time::Duration;

/// Debounce window for slider drags.
///
/// A drag emits a value per pixel; 90 ms is long enough that a drag becomes a
/// handful of writes and short enough to feel immediate.
const DEBOUNCE: Duration = Duration::from_millis(90);

/// What the UI knows about the panel backlight.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct State {
    /// The probed device, absent on desktops without a panel.
    pub device: backlight::Backlight,
    /// Whether writes actually reach the hardware.
    pub controllable: bool,
}

impl Default for State {
    fn default() -> Self {
        Self {
            device: backlight::Backlight::absent(),
            controllable: false,
        }
    }
}

impl State {
    /// Probes the host.
    #[must_use]
    pub fn probe() -> Self {
        Self::probe_at(
            std::path::Path::new(backlight::BACKLIGHT_ROOT),
            backlight::can_control(),
        )
    }

    /// Probes an explicit sysfs root with an explicit controllability answer.
    #[must_use]
    pub fn probe_at(root: &std::path::Path, controllable: bool) -> Self {
        let device = backlight::probe_at(root);
        Self {
            controllable: controllable && device.is_present(),
            device,
        }
    }

    /// Whether a real panel backlight exists.
    #[must_use]
    pub fn present(&self) -> bool {
        self.device.is_present()
    }

    /// Whether the slider should be interactive.
    #[must_use]
    pub fn adjustable(&self) -> bool {
        self.present() && self.controllable
    }

    /// Current brightness as `0.0..=100.0`.
    #[must_use]
    pub fn percent(&self) -> f64 {
        self.device.percent()
    }

    /// Caption shown when the slider is hidden or disabled.
    #[must_use]
    #[cfg(test)]
    pub fn caption(&self) -> &'static str {
        if !self.present() {
            "External monitor · no panel backlight"
        } else if !self.controllable {
            "Panel backlight needs brightnessctl"
        } else {
            ""
        }
    }
}

/// Debounced brightness writer bound to one device.
///
/// The probed device is carried whole, so a drag resolves percentages to raw
/// values without touching sysfs again.
pub struct Controller {
    device: backlight::Backlight,
    debouncer: Debouncer,
    last: LastValue<u64>,
}

impl Controller {
    /// Creates a writer for `state`, or `None` when nothing can be written.
    #[must_use]
    pub fn new(state: &State) -> Option<Self> {
        if !state.adjustable() {
            return None;
        }
        let last = LastValue::new();
        last.adopt(state.device.brightness);
        Some(Self {
            device: state.device.clone(),
            debouncer: Debouncer::new(DEBOUNCE),
            last,
        })
    }

    /// Schedules a write of `percent`, coalescing a drag into one command.
    pub fn set_percent(&self, percent: f64) {
        let raw = self.device.raw_for_percent(percent);
        if !self.last.take_change(raw) {
            return;
        }
        let device = self.device.device.clone();
        self.debouncer.call(move || {
            if let Some(command) = backlight::set_command(&device, raw) {
                run_quiet(&command);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    struct Fixture(PathBuf);

    impl Fixture {
        fn new(name: &str) -> Self {
            let base =
                std::env::temp_dir().join(format!("delima-shell-bl-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&base);
            std::fs::create_dir_all(&base).unwrap();
            Self(base)
        }

        fn device(&self, name: &str, brightness: u64, max: u64) -> &Self {
            let dir = self.0.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("brightness"), format!("{brightness}\n")).unwrap();
            std::fs::write(dir.join("max_brightness"), format!("{max}\n")).unwrap();
            self
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn an_ac_only_desktop_hides_the_slider_instead_of_faking_it() {
        let fixture = Fixture::new("ac-only");
        let state = State::probe_at(&fixture.0, true);
        assert!(!state.present());
        assert!(!state.adjustable());
        assert!(state.caption().contains("External monitor"));
        assert!(Controller::new(&state).is_none());
    }

    #[test]
    fn a_laptop_panel_is_present_and_adjustable() {
        let fixture = Fixture::new("laptop");
        fixture.device("intel_backlight", 300, 1000);
        let state = State::probe_at(&fixture.0, true);
        assert!(state.present());
        assert!(state.adjustable());
        assert!((state.percent() - 30.0).abs() < 0.01);
        assert_eq!(state.caption(), "");
        assert!(Controller::new(&state).is_some());
    }

    #[test]
    fn a_panel_without_brightnessctl_is_present_but_read_only() {
        let fixture = Fixture::new("readonly");
        fixture.device("intel_backlight", 300, 1000);
        let state = State::probe_at(&fixture.0, false);
        assert!(state.present());
        assert!(!state.adjustable());
        assert!(state.caption().contains("brightnessctl"));
        assert!(Controller::new(&state).is_none());
    }
}
