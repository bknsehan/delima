//! Power profiles, the sysfs battery probe and charge thresholds.

use std::path::{Path, PathBuf};

use crate::{Command, mock, tool_available};

/// Default sysfs root for power supplies.
pub const POWER_SUPPLY_ROOT: &str = "/sys/class/power_supply";

/// One power profile reported by `powerprofilesctl list`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PowerProfile {
    /// `powerprofilesctl` profile name (`power-saver`, `balanced`, ...).
    pub mode: String,
    /// Whether the daemon reports it active.
    pub active: bool,
}

/// One detected system battery.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BatteryInfo {
    /// Directory name in sysfs (`BAT0`, `BAT1`, ...).
    pub name: String,
    /// Charge level `0..=100`.
    pub capacity: u8,
    /// Kernel status (`Charging`, `Discharging`, `Full`, ...).
    pub status: String,
    /// Active charge-control threshold.
    pub charge_limit: Option<u8>,
    /// Path of the writable threshold attribute, when one exists.
    pub threshold_path: Option<PathBuf>,
    /// Whether the threshold attribute looks writable by this process.
    pub threshold_writable: bool,
}

impl BatteryInfo {
    /// Whether the battery is currently charging.
    #[must_use]
    pub fn charging(&self) -> bool {
        self.status.eq_ignore_ascii_case("charging")
    }
}

/// Result of probing one sysfs root.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PowerSupply {
    /// Detected system batteries, sorted by name.
    pub batteries: Vec<BatteryInfo>,
    /// Whether a mains/AC adapter entry exists.
    pub mains: bool,
    /// `powerprofilesctl` resolved on `PATH`.
    pub power_profiles: bool,
}

impl PowerSupply {
    /// `true` when the machine is a battery-equipped laptop or handheld.
    #[must_use]
    pub fn has_battery(&self) -> bool {
        !self.batteries.is_empty()
    }

    /// The first battery, which drives the headline readout.
    #[must_use]
    pub fn primary(&self) -> Option<&BatteryInfo> {
        self.batteries.first()
    }

    /// Headline describing the machine's power source.
    #[must_use]
    pub fn headline(&self) -> String {
        match self.primary() {
            Some(battery) => format!("Battery · {}% · {}", battery.capacity, battery.status),
            None if self.mains => "AC Power · Desktop".to_string(),
            None => "AC Power".to_string(),
        }
    }
}

/// Parses `powerprofilesctl list` output.
///
/// Each profile line is `balanced:` and the active one carries `[ active ]`
/// (older releases print `* balanced:`).
#[must_use]
pub fn parse_powerprofiles(text: &str) -> Vec<PowerProfile> {
    text.lines()
        .filter_map(|line| {
            let line = line.trim();
            let (marked, rest) = match line.strip_prefix('*') {
                Some(rest) => (true, rest.trim_start()),
                None => (false, line),
            };
            let (mode, detail) = rest.split_once(':')?;
            let mode = mode.trim();
            if mode.is_empty() || mode.contains(' ') {
                return None;
            }
            let detail = detail.to_ascii_lowercase();
            let active = marked || detail.contains("[ active ]") || detail.contains("active");
            Some(PowerProfile {
                mode: mode.to_string(),
                active,
            })
        })
        .collect()
}

/// Reads a `powerprofilesctl get` answer.
#[must_use]
pub fn parse_powerprofiles_current(text: &str) -> Option<String> {
    let value = text.trim();
    (!value.is_empty() && !value.contains(' ')).then(|| value.to_string())
}

/// Probes `/sys/class/power_supply`.
#[must_use]
pub fn probe_power_supply(root: &Path) -> PowerSupply {
    probe_power_supply_with(root, powerprofiles_available())
}

/// Probes an explicit sysfs root with an explicit `powerprofilesctl` answer.
///
/// The second parameter exists so tests never depend on the host's `PATH`.
#[must_use]
pub fn probe_power_supply_with(root: &Path, power_profiles: bool) -> PowerSupply {
    let mut supply = PowerSupply {
        batteries: Vec::new(),
        mains: false,
        power_profiles,
    };
    let Ok(entries) = std::fs::read_dir(root) else {
        return supply;
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .collect();
    paths.sort();

    for path in paths {
        let Ok(kind) = std::fs::read_to_string(path.join("type")) else {
            continue;
        };
        match kind.trim() {
            "Mains" | "USB" | "USB_C" => supply.mains = true,
            "Battery" => {
                // Peripheral batteries (mice, keyboards, controllers) must
                // never produce laptop battery UI.
                if std::fs::read_to_string(path.join("scope"))
                    .is_ok_and(|scope| scope.trim().eq_ignore_ascii_case("Device"))
                {
                    continue;
                }
                let Ok(capacity) = read_u8(&path.join("capacity")) else {
                    continue;
                };
                let (threshold_path, charge_limit) = read_threshold(&path);
                supply.batteries.push(BatteryInfo {
                    name: path
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                    capacity: capacity.min(100),
                    status: std::fs::read_to_string(path.join("status"))
                        .map(|text| text.trim().to_string())
                        .unwrap_or_else(|_| "Unknown".to_string()),
                    charge_limit,
                    threshold_writable: threshold_path.as_deref().is_some_and(is_writable),
                    threshold_path,
                });
            }
            _ => {}
        }
    }
    supply
}

/// Reads the first of the two threshold attribute spellings the kernel uses.
fn read_threshold(battery: &Path) -> (Option<PathBuf>, Option<u8>) {
    for attribute in ["charge_control_end_threshold", "charge_stop_threshold"] {
        let path = battery.join(attribute);
        if let Ok(limit) = read_u8(&path) {
            return (Some(path), Some(limit.min(100)));
        }
    }
    (None, None)
}

fn read_u8(path: &Path) -> Result<u8, std::io::Error> {
    std::fs::read_to_string(path)?
        .trim()
        .parse::<u8>()
        .map_err(std::io::Error::other)
}

/// Writes a charge threshold, returning a user-facing failure reason.
pub fn write_charge_threshold(path: &Path, percent: u8) -> Result<(), String> {
    std::fs::write(path, format!("{}\n", percent.clamp(60, 100))).map_err(|error| {
        match error.kind() {
            std::io::ErrorKind::PermissionDenied => {
                "Writing the charge threshold needs root or a udev rule for this attribute."
                    .to_string()
            }
            _ => format!("Could not write {}: {error}", path.display()),
        }
    })
}

/// Whether the process may write `path`.
fn is_writable(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|meta| !meta.permissions().readonly())
}

/// `powerprofilesctl` on `PATH`.
#[must_use]
pub fn powerprofiles_available() -> bool {
    tool_available("powerprofilesctl")
}

/// Command that lists the available profiles.
#[must_use]
pub fn list_profiles_command() -> Option<Command> {
    if mock() {
        return None;
    }
    powerprofiles_available().then(|| Command::new("powerprofilesctl", ["list"]))
}

/// Command that reads the active profile.
#[must_use]
pub fn current_profile_command() -> Option<Command> {
    if mock() {
        return None;
    }
    powerprofiles_available().then(|| Command::new("powerprofilesctl", ["get"]))
}

/// Command that applies `profile`.
#[must_use]
pub fn set_profile_command(profile: &str) -> Option<Command> {
    if mock() || profile.is_empty() {
        return None;
    }
    powerprofiles_available().then(|| Command::new("powerprofilesctl", ["set", profile]))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture(PathBuf);

    impl Fixture {
        fn new(name: &str) -> Self {
            let base =
                std::env::temp_dir().join(format!("delima-system-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&base);
            std::fs::create_dir_all(&base).unwrap();
            Self(base)
        }

        fn supply(&self, name: &str, files: &[(&str, &str)]) -> &Self {
            let dir = self.0.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            for (file, contents) in files {
                std::fs::write(dir.join(file), contents).unwrap();
            }
            self
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn powerprofiles_list_parses_active_marker() {
        let text = "power-saver:\nbalanced:  [ active ]  [ 0.55 ]\nperformance:\n";
        let rows = parse_powerprofiles(text);
        assert_eq!(rows.len(), 3);
        assert!(rows[1].active);
        assert!(!rows[0].active);
        assert_eq!(rows[2].mode, "performance");
    }

    #[test]
    fn powerprofiles_list_accepts_the_star_spelling() {
        let rows = parse_powerprofiles("* balanced:\npower-saver:\n");
        assert!(rows[0].active);
        assert_eq!(rows[0].mode, "balanced");
    }

    #[test]
    fn powerprofiles_current_rejects_noise() {
        assert_eq!(
            parse_powerprofiles_current("balanced\n"),
            Some("balanced".to_string())
        );
        assert_eq!(parse_powerprofiles_current("  "), None);
        assert_eq!(parse_powerprofiles_current("error: no daemon"), None);
    }

    #[test]
    fn ac_only_desktop_has_no_battery_and_no_threshold_ui() {
        let fixture = Fixture::new("ac-only");
        fixture.supply("AC", &[("type", "Mains\n")]);
        let supply = probe_power_supply_with(&fixture.0, true);
        assert!(!supply.has_battery());
        assert!(supply.mains);
        assert_eq!(supply.primary(), None);
        assert_eq!(supply.headline(), "AC Power · Desktop");
    }

    #[test]
    fn peripheral_batteries_do_not_count_as_system_batteries() {
        let fixture = Fixture::new("peripheral");
        fixture.supply("AC", &[("type", "Mains\n")]);
        fixture.supply(
            "hidpp_battery_0",
            &[
                ("type", "Battery\n"),
                ("scope", "Device\n"),
                ("capacity", "45\n"),
            ],
        );
        let supply = probe_power_supply_with(&fixture.0, false);
        assert!(!supply.has_battery());
        assert_eq!(supply.headline(), "AC Power · Desktop");
    }

    #[test]
    fn laptop_battery_reports_level_and_charge_threshold() {
        let fixture = Fixture::new("laptop");
        fixture.supply("AC", &[("type", "Mains\n")]);
        fixture.supply(
            "BAT0",
            &[
                ("type", "Battery\n"),
                ("scope", "System\n"),
                ("capacity", "78\n"),
                ("status", "Discharging\n"),
                ("charge_control_end_threshold", "80\n"),
            ],
        );
        let supply = probe_power_supply_with(&fixture.0, false);
        let battery = supply.primary().expect("battery");
        assert_eq!(battery.capacity, 78);
        assert_eq!(battery.status, "Discharging");
        assert_eq!(battery.charge_limit, Some(80));
        assert_eq!(
            battery.threshold_path.as_deref(),
            Some(
                fixture
                    .0
                    .join("BAT0/charge_control_end_threshold")
                    .as_path()
            )
        );
        assert!(!supply.headline().contains("Desktop"));
        assert!(supply.headline().contains("78%"));
    }

    #[test]
    fn falls_back_to_charge_stop_threshold_spelling() {
        let fixture = Fixture::new("stop-threshold");
        fixture.supply(
            "BAT1",
            &[
                ("type", "Battery\n"),
                ("capacity", "60\n"),
                ("status", "Charging\n"),
                ("charge_stop_threshold", "75\n"),
            ],
        );
        let battery = probe_power_supply_with(&fixture.0, false)
            .primary()
            .cloned()
            .expect("battery");
        assert_eq!(battery.charge_limit, Some(75));
        assert!(battery.charging());
        assert_eq!(
            battery.threshold_path.unwrap().file_name().unwrap(),
            "charge_stop_threshold"
        );
    }

    #[test]
    fn missing_root_is_a_clean_ac_only_result() {
        let supply = probe_power_supply_with(Path::new("/nonexistent/power_supply"), false);
        assert!(!supply.has_battery());
        assert!(!supply.mains);
        assert_eq!(supply.headline(), "AC Power");
    }

    #[test]
    fn threshold_write_clamps_to_the_supported_range() {
        let fixture = Fixture::new("write");
        fixture.supply("BAT0", &[("charge_control_end_threshold", "100\n")]);
        let path = fixture.0.join("BAT0/charge_control_end_threshold");
        assert_eq!(write_charge_threshold(&path, 20), Ok(()));
        assert_eq!(std::fs::read_to_string(&path).unwrap().trim(), "60");
        assert_eq!(write_charge_threshold(&path, 120), Ok(()));
        assert_eq!(std::fs::read_to_string(&path).unwrap().trim(), "100");
    }

    #[test]
    fn unwritable_threshold_reports_a_privilege_hint() {
        let fixture = Fixture::new("denied");
        let missing = fixture.0.join("BAT0/charge_control_end_threshold");
        let message = write_charge_threshold(&missing, 80).unwrap_err();
        assert!(message.contains("root") || message.contains("Could not write"));
    }

    #[test]
    fn set_profile_rejects_an_empty_name() {
        assert_eq!(set_profile_command(""), None);
    }
}
