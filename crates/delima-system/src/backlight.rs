//! Backlight probing over sysfs and `brightnessctl`.
//!
//! A machine with no `/sys/class/backlight` entry (an AC-only desktop on an
//! external monitor) reports [`Backlight::absent`], so the shell hides the
//! Brightness slider instead of offering a control that cannot work.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::{Command, mock, tool_available};

/// Default sysfs root for backlight devices.
pub const BACKLIGHT_ROOT: &str = "/sys/class/backlight";

/// One usable backlight device.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Backlight {
    /// Device name, as passed to `brightnessctl --device`.
    pub device: String,
    /// Current raw brightness.
    pub brightness: u64,
    /// Highest raw brightness the device accepts.
    pub max_brightness: u64,
}

impl Backlight {
    /// A device whose brightness could not be read, treated as absent.
    #[must_use]
    pub fn absent() -> Self {
        Self {
            device: String::new(),
            brightness: 0,
            max_brightness: 0,
        }
    }

    /// Whether a real panel backlight was found.
    #[must_use]
    pub fn is_present(&self) -> bool {
        !self.device.is_empty() && self.max_brightness > 0
    }

    /// Current brightness as `0.0..=100.0`.
    #[must_use]
    pub fn percent(&self) -> f64 {
        if self.max_brightness == 0 {
            return 0.0;
        }
        (self.brightness as f64 / self.max_brightness as f64 * 100.0).clamp(0.0, 100.0)
    }

    /// Raw value for a `0.0..=100.0` percentage, clamped to the device range.
    #[must_use]
    pub fn raw_for_percent(&self, percent: f64) -> u64 {
        if self.max_brightness == 0 {
            return 0;
        }
        let raw = (percent.clamp(0.0, 100.0) / 100.0 * self.max_brightness as f64).round();
        (raw as u64).min(self.max_brightness)
    }
}

/// Parses a raw sysfs brightness value.
#[must_use]
pub fn parse_brightness(text: &str) -> Option<u64> {
    text.trim().parse().ok()
}

/// Parses `/sys/class/backlight/<device>/max_brightness`.
#[must_use]
pub fn parse_max_brightness(text: &str) -> Option<u64> {
    parse_brightness(text).filter(|max| *max > 0)
}

/// Reads one backlight device from an explicit sysfs root.
///
/// `name` is the entry under `root` (`intel_backlight`, `amdgpu_bl0`, ...).
#[must_use]
pub fn probe_device_at(root: &Path, name: &str) -> Option<Backlight> {
    let dir = root.join(name);
    let max_brightness =
        parse_max_brightness(&std::fs::read_to_string(dir.join("max_brightness")).ok()?)?;
    let brightness = parse_brightness(&std::fs::read_to_string(dir.join("brightness")).ok()?)?;
    Some(Backlight {
        device: name.to_string(),
        brightness: brightness.min(max_brightness),
        max_brightness,
    })
}

/// Lists the backlight device names under an explicit sysfs root.
#[must_use]
pub fn device_names_at(root: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .filter_map(Result::ok)
        .filter(|entry| entry.path().join("brightness").is_file())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect();
    names.sort();
    names
}

/// Probes the first usable device under an explicit sysfs root.
///
/// Firmware and platform devices (`acpi_video0`, `radeon_bl0`) are preferred
/// last: a raw GPU entry usually outranks them, so sorting by name would pick
/// the wrong panel on some laptops. Preference order is `intel_backlight`,
/// `amdgpu_bl*`, `nvidia*`, then anything else.
#[must_use]
pub fn probe_at(root: &Path) -> Backlight {
    let mut names = device_names_at(root);
    names.sort_by_key(|name| preference(name));
    names
        .iter()
        .find_map(|name| probe_device_at(root, name))
        .unwrap_or_else(Backlight::absent)
}

/// Probes the host's backlight.
#[must_use]
pub fn probe() -> Backlight {
    probe_at(Path::new(BACKLIGHT_ROOT))
}

/// Sort key: lower wins.
fn preference(name: &str) -> u8 {
    if name.starts_with("intel_backlight") {
        0
    } else if name.starts_with("amdgpu_bl") {
        1
    } else if name.starts_with("nvidia") {
        2
    } else if name.starts_with("acpi_video") || name.starts_with("radeon_bl") {
        4
    } else {
        3
    }
}

/// Whether `brightnessctl` is installed.
#[must_use]
pub fn brightnessctl_available() -> bool {
    tool_available("brightnessctl")
}

/// Whether brightness can actually be changed right now.
///
/// Mocks never claim control, so a harness run cannot dim the real panel.
#[must_use]
pub fn can_control() -> bool {
    !mock() && brightnessctl_available()
}

/// Command that reads the current brightness through `brightnessctl`.
#[must_use]
pub fn read_command(device: &str) -> Option<Command> {
    if mock() || device.is_empty() {
        return None;
    }
    brightnessctl_available().then(|| Command::new("brightnessctl", ["-d", device, "get"]))
}

/// Command that sets `device` to a raw value.
#[must_use]
pub fn set_command(device: &str, raw: u64) -> Option<Command> {
    if mock() || device.is_empty() {
        return None;
    }
    brightnessctl_available()
        .then(|| Command::new("brightnessctl", ["-d", device, "set", &raw.to_string()]))
}

/// The device paths under a sysfs root, for tests and diagnostics.
#[must_use]
pub fn device_paths_at(root: &Path) -> Vec<PathBuf> {
    device_names_at(root)
        .into_iter()
        .map(|name| root.join(name))
        .collect()
}

/// One external monitor whose brightness is controllable over DDC/CI.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExternalMonitorBrightness {
    /// 1-based display number reported by `ddcutil detect`.
    pub display_num: u32,
    /// I2C bus path such as `/dev/i2c-7`.
    pub bus: String,
    /// Monitor model or identification string.
    pub model: String,
    /// DRM connector name such as `HDMI-A-1`, when reported.
    pub connector: Option<String>,
    /// Current VCP 10 brightness value.
    pub current: u32,
    /// Maximum VCP 10 brightness value.
    pub max: u32,
}

impl ExternalMonitorBrightness {
    /// Whether a usable brightness range was reported.
    #[must_use]
    pub fn is_controllable(&self) -> bool {
        self.max > 0
    }

    /// Current brightness as `0.0..=100.0`.
    #[must_use]
    pub fn percent(&self) -> f64 {
        if self.max == 0 {
            return 0.0;
        }
        (f64::from(self.current.min(self.max)) / f64::from(self.max) * 100.0)
            .clamp(0.0, 100.0)
    }

    /// Raw VCP 10 value for a `0.0..=100.0` percentage.
    #[must_use]
    pub fn raw_for_percent(&self, percent: f64) -> u32 {
        if self.max == 0 {
            return 0;
        }
        let raw = (percent.clamp(0.0, 100.0) / 100.0 * f64::from(self.max)).round() as u32;
        raw.min(self.max)
    }
}

/// Timeout for a single `ddcutil` invocation in the live probe helper.
const DDCUTIL_TIMEOUT: Duration = Duration::from_secs(3);
/// Shorter timeout for per-display `getvcp` reads after detection.
const DDCUTIL_GETVCP_TIMEOUT: Duration = Duration::from_secs(2);

/// Whether `ddcutil` is installed.
#[must_use]
pub fn ddcutil_available() -> bool {
    tool_available("ddcutil")
}

/// Command that lists DDC/CI displays.
///
/// Returns `None` in mock mode or when `ddcutil` is absent, so no caller can
/// accidentally probe hardware that is not meant to be touched.
#[must_use]
pub fn detect_command() -> Option<Command> {
    (!mock() && ddcutil_available()).then(|| Command::new("ddcutil", ["detect", "--brief"]))
}

/// Command that reads VCP 10 brightness from one display.
#[must_use]
pub fn getvcp_command(display_num: u32) -> Option<Command> {
    if mock() || display_num == 0 || !ddcutil_available() {
        return None;
    }
    Some(Command::new(
        "ddcutil",
        [
            "--display".to_string(),
            display_num.to_string(),
            "getvcp".to_string(),
            "10".to_string(),
            "--brief".to_string(),
        ],
    ))
}

/// Command that sets VCP 10 brightness on one display.
///
/// Values are clamped to the VCP 10 `0..=100` brightness range.
#[must_use]
pub fn setvcp_command(display_num: u32, value: u32) -> Option<Command> {
    if mock() || display_num == 0 || !ddcutil_available() {
        return None;
    }
    let value = value.min(100);
    Some(Command::new(
        "ddcutil",
        [
            "--display".to_string(),
            display_num.to_string(),
            "setvcp".to_string(),
            "10".to_string(),
            value.to_string(),
        ],
    ))
}

/// Parses `ddcutil detect --brief` and the longer `ddcutil detect` output.
///
/// Both formats describe one display per `Display <n>` block. Brief output
/// carries `Monitor: MFG:MODEL (CONNECTOR)`; verbose output carries an EDID
/// `Model:` line instead. Unparseable or `Invalid display` blocks are ignored.
#[must_use]
pub fn parse_detect(output: &str) -> Vec<ExternalMonitorBrightness> {
    let mut monitors = Vec::new();
    let mut current: Option<ExternalMonitorBrightness> = None;

    for raw_line in output.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(display_num) = parse_display_header(line) {
            if let Some(monitor) = current.take() {
                monitors.push(monitor);
            }
            current = Some(ExternalMonitorBrightness {
                display_num,
                bus: String::new(),
                model: String::new(),
                connector: None,
                current: 0,
                max: 0,
            });
            continue;
        }
        let Some(monitor) = current.as_mut() else {
            continue;
        };
        if let Some(value) = field_value(line, "I2C bus:") {
            monitor.bus = value.trim().to_string();
        } else if let Some(value) = field_value(line, "DRM connector:") {
            if let Some(connector) = normalize_connector(value) {
                monitor.connector = Some(connector);
            }
        } else if let Some(value) = field_value(line, "Monitor:") {
            let (model, connector) = split_model_connector(value);
            if !model.is_empty() {
                monitor.model = model;
            }
            if monitor.connector.is_none() {
                monitor.connector = connector;
            }
        } else if let Some(value) = field_value(line, "Model:") {
            let (model, connector) = split_model_connector(value);
            if !model.is_empty() {
                monitor.model = model;
            }
            if monitor.connector.is_none() {
                monitor.connector = connector;
            }
        }
    }
    if let Some(monitor) = current {
        monitors.push(monitor);
    }
    monitors
}

/// Parses `ddcutil --display <n> getvcp 10 --brief` and verbose VCP output.
///
/// The brief line is `VCP 10 C <current> <max>`. Verbose output is
/// `VCP code 0x10 (Brightness): current value = <current>, max value = <max>`.
/// Returns `None` when no usable range is present; out-of-range current values
/// are clamped to the reported maximum.
#[must_use]
pub fn parse_getvcp(output: &str) -> Option<(u32, u32)> {
    for raw_line in output.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(parsed) = parse_getvcp_brief_line(line) {
            return Some(parsed);
        }
        if let Some(parsed) = parse_getvcp_verbose_line(line) {
            return Some(parsed);
        }
    }
    None
}

/// Live probe for external DDC/CI monitor brightness.
///
/// Returns an empty list in mock mode, when `ddcutil` is missing, when
/// `/dev/i2c-*` is inaccessible, or when the command fails/times out. Each
/// `ddcutil` call is bounded by a short timeout and never hangs the caller.
#[must_use]
pub fn probe_external() -> Vec<ExternalMonitorBrightness> {
    probe_external_with(|command, timeout| run_command_quiet(command, timeout))
}

/// Probe helper with an injectable command runner, used by tests and callers
/// that already own a process runner.
#[must_use]
pub fn probe_external_with(
    mut run: impl FnMut(&Command, Duration) -> Option<String>,
) -> Vec<ExternalMonitorBrightness> {
    if mock() {
        return Vec::new();
    }
    let Some(detect) = detect_command() else {
        return Vec::new();
    };
    let Some(detect_output) = run(&detect, DDCUTIL_TIMEOUT) else {
        return Vec::new();
    };
    let detected = parse_detect(&detect_output);
    read_detected_brightness(detected, |display_num| {
        let command = getvcp_command(display_num)?;
        let output = run(&command, DDCUTIL_GETVCP_TIMEOUT)?;
        parse_getvcp(&output)
    })
}

/// Attaches VCP 10 brightness readings to detected monitors, skipping any
/// display whose brightness could not be read.
fn read_detected_brightness(
    detected: Vec<ExternalMonitorBrightness>,
    mut read_brightness: impl FnMut(u32) -> Option<(u32, u32)>,
) -> Vec<ExternalMonitorBrightness> {
    let mut monitors = Vec::with_capacity(detected.len());
    for monitor in detected {
        if monitor.display_num == 0 {
            continue;
        }
        let Some((current, max)) = read_brightness(monitor.display_num) else {
            continue;
        };
        if max == 0 {
            continue;
        }
        monitors.push(ExternalMonitorBrightness {
            current: current.min(max),
            max,
            ..monitor
        });
    }
    monitors
}

/// Runs one command with a hard timeout, returning stdout only on success.
fn run_command_quiet(command: &Command, timeout: Duration) -> Option<String> {
    use std::io::Read;
    use std::process::{Command as ProcessCommand, Stdio};

    let mut child = ProcessCommand::new(command.program)
        .args(&command.args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let mut stdout = stdout;
        let _ = stdout.read_to_end(&mut bytes);
        bytes
    });
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let bytes = reader.join().ok()?;
                if !status.success() {
                    return None;
                }
                return Some(String::from_utf8_lossy(&bytes).into_owned());
            }
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = reader.join();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return None;
            }
        }
    }
}

/// Parses `Display <n>` heading lines, rejecting `Invalid display`.
fn parse_display_header(line: &str) -> Option<u32> {
    let mut words = line.split_whitespace();
    if !words.next()?.eq_ignore_ascii_case("display") {
        return None;
    }
    words.next()?.trim_end_matches(':').parse().ok()
}

/// Returns the text after `key` at the start of a trimmed line, ignoring case.
fn field_value<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let prefix = line.get(..key.len())?;
    prefix
        .eq_ignore_ascii_case(key)
        .then(|| &line[key.len()..])
}

/// Strips a `card<N>-` DRM prefix from a connector name.
fn normalize_connector(value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    let stripped = if let Some(rest) = value.strip_prefix("card") {
        match rest.find('-') {
            Some(index)
                if index > 0 && rest[..index].chars().all(|ch| ch.is_ascii_digit()) =>
            {
                &rest[index + 1..]
            }
            _ => value,
        }
    } else {
        value
    };
    let stripped = stripped.trim();
    (!stripped.is_empty()).then(|| stripped.to_string())
}

/// Splits `MFG:MODEL (DP-1)` into model and connector.
fn split_model_connector(value: &str) -> (String, Option<String>) {
    let value = value.trim();
    if value.ends_with(')')
        && let Some(open) = value.rfind('(')
    {
        let inner = value[open + 1..value.len() - 1].trim();
        let model = value[..open].trim();
        if !model.is_empty()
            && !inner.is_empty()
            && !inner.chars().any(char::is_whitespace)
            && let Some(connector) = normalize_connector(inner)
        {
            return (model.to_string(), Some(connector));
        }
    }
    (value.to_string(), None)
}

fn is_vcp_brightness_code(code: &str) -> bool {
    code.eq_ignore_ascii_case("10") || code.eq_ignore_ascii_case("0x10")
}

fn clamp_vcp(current: u32, max: u32) -> Option<(u32, u32)> {
    (max > 0).then(|| (current.min(max), max))
}

fn parse_getvcp_brief_line(line: &str) -> Option<(u32, u32)> {
    let mut tokens = line.split_whitespace();
    if !tokens.next()?.eq_ignore_ascii_case("VCP") {
        return None;
    }
    if !is_vcp_brightness_code(tokens.next()?) {
        return None;
    }
    let mut numbers = Vec::new();
    for token in tokens {
        if let Ok(value) = token.trim_end_matches(',').parse::<u32>() {
            numbers.push(value);
        }
    }
    if numbers.len() < 2 {
        return None;
    }
    let max = *numbers.last()?;
    let current = numbers[numbers.len() - 2];
    clamp_vcp(current, max)
}

fn parse_getvcp_verbose_line(line: &str) -> Option<(u32, u32)> {
    let lower = line.to_ascii_lowercase();
    if !lower.contains("vcp code") || !(lower.contains("0x10") || lower.contains("code 10")) {
        return None;
    }
    let current = number_after_key(line, "current value")?;
    let max = number_after_key(line, "max value")?;
    clamp_vcp(current, max)
}

fn number_after_key(line: &str, key: &str) -> Option<u32> {
    let lower = line.to_ascii_lowercase();
    let index = lower.find(key)?;
    let rest = &line[index + key.len()..];
    let equals = rest.find('=')?;
    let value = rest[equals + 1..].trim_start();
    let digits: String = value.chars().take_while(char::is_ascii_digit).collect();
    if digits.is_empty() {
        return None;
    }
    digits.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture(PathBuf);

    impl Fixture {
        fn new(name: &str) -> Self {
            let base = std::env::temp_dir()
                .join(format!("delima-backlight-{name}-{}", std::process::id()));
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
    fn absent_root_is_absent_not_a_fake_device() {
        let backlight = probe_at(Path::new("/nonexistent/backlight"));
        assert!(!backlight.is_present());
        assert_eq!(backlight, Backlight::absent());
        assert_eq!(backlight.percent(), 0.0);
        assert_eq!(backlight.raw_for_percent(50.0), 0);
    }

    #[test]
    fn ac_only_desktop_reports_no_backlight() {
        let fixture = Fixture::new("empty");
        assert!(device_names_at(&fixture.0).is_empty());
        assert!(!probe_at(&fixture.0).is_present());
    }

    #[test]
    fn device_percent_and_raw_round_trip() {
        let fixture = Fixture::new("laptop");
        fixture.device("intel_backlight", 400, 1000);
        let backlight = probe_at(&fixture.0);
        assert_eq!(backlight.device, "intel_backlight");
        assert!((backlight.percent() - 40.0).abs() < 0.01);
        assert_eq!(backlight.raw_for_percent(40.0), 400);
        assert_eq!(backlight.raw_for_percent(-5.0), 0);
        assert_eq!(backlight.raw_for_percent(500.0), 1000);
    }

    #[test]
    fn the_gpu_panel_outranks_firmware_and_raw_entries() {
        let fixture = Fixture::new("preference");
        fixture.device("acpi_video0", 10, 100);
        fixture.device("intel_backlight", 500, 1000);
        fixture.device("zzz_other", 1, 2);
        assert_eq!(probe_at(&fixture.0).device, "intel_backlight");
    }

    #[test]
    fn a_device_without_max_brightness_is_skipped() {
        let fixture = Fixture::new("half");
        let dir = fixture.0.join("broken");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("brightness"), "5\n").unwrap();
        assert!(!probe_at(&fixture.0).is_present());
    }

    #[test]
    fn parsers_reject_garbage() {
        assert_eq!(parse_brightness("65\n"), Some(65));
        assert_eq!(parse_brightness("n/a"), None);
        assert_eq!(parse_max_brightness("0"), None);
        assert_eq!(parse_max_brightness("-4"), None);
    }

    #[test]
    fn commands_need_a_device_name() {
        assert_eq!(set_command("", 100), None);
        assert_eq!(read_command(""), None);
    }

    #[test]
    fn parses_brief_ddcutil_detect_output() {
        let output = "\
Display 1
   I2C bus:  /dev/i2c-7
   DRM connector:           card0-HDMI-A-1
   Monitor:                 DEL:AE123 (HDMI-A-1)

Display 2
   I2C bus:  /dev/i2c-9
   DRM connector:           card0-DP-2
   Monitor:                 GBT:2702 (DP-2)
";
        let monitors = parse_detect(output);
        assert_eq!(monitors.len(), 2);
        assert_eq!(monitors[0].display_num, 1);
        assert_eq!(monitors[0].bus, "/dev/i2c-7");
        assert_eq!(monitors[0].model, "DEL:AE123");
        assert_eq!(monitors[0].connector.as_deref(), Some("HDMI-A-1"));
        assert_eq!(monitors[1].display_num, 2);
        assert_eq!(monitors[1].bus, "/dev/i2c-9");
        assert_eq!(monitors[1].model, "GBT:2702");
        assert_eq!(monitors[1].connector.as_deref(), Some("DP-2"));
    }

    #[test]
    fn parses_verbose_ddcutil_detect_and_ignores_invalid_blocks() {
        let output = "\
Invalid display
   I2C bus: /dev/i2c-3

Display 1
   I2C bus:  /dev/i2c-6
   DRM connector:           card1-DP-1
   EDID synopsis:
      Mfg id:               SAM - Samsung Electric Company
      Model:                S27R750Q
      Product code:         3344
   VCP version:         2.1
";
        let monitors = parse_detect(output);
        assert_eq!(monitors.len(), 1);
        assert_eq!(monitors[0].display_num, 1);
        assert_eq!(monitors[0].bus, "/dev/i2c-6");
        assert_eq!(monitors[0].model, "S27R750Q");
        assert_eq!(monitors[0].connector.as_deref(), Some("DP-1"));
    }

    #[test]
    fn parses_brief_and_verbose_getvcp_with_clamping() {
        assert_eq!(parse_getvcp("VCP 10 C 42 100\n"), Some((42, 100)));
        assert_eq!(
            parse_getvcp(
                "VCP code 0x10 (Brightness                    ): current value =    50, max value =   100"
            ),
            Some((50, 100))
        );
        assert_eq!(
            parse_getvcp("VCP code 0x10 (Brightness): current value = 140, max value = 100"),
            Some((100, 100))
        );
        assert_eq!(parse_getvcp("VCP 10 C 3 0"), None);
        assert_eq!(parse_getvcp("VCP 12 C 50 100"), None);
        assert_eq!(parse_getvcp("unparseable"), None);
    }

    #[test]
    fn external_monitor_percent_and_raw_are_clamped() {
        let monitor = ExternalMonitorBrightness {
            display_num: 1,
            bus: "/dev/i2c-7".into(),
            model: "DEL:AE123".into(),
            connector: Some("HDMI-A-1".into()),
            current: 25,
            max: 100,
        };
        assert!((monitor.percent() - 25.0).abs() < 0.01);
        assert_eq!(monitor.raw_for_percent(-10.0), 0);
        assert_eq!(monitor.raw_for_percent(50.0), 50);
        assert_eq!(monitor.raw_for_percent(500.0), 100);

        let over = ExternalMonitorBrightness {
            current: 250,
            max: 200,
            ..monitor
        };
        assert!((over.percent() - 100.0).abs() < 0.01);
    }

    #[test]
    fn probe_assembles_getvcp_values_into_detected_monitors() {
        let detected = parse_detect(
            "\
Display 1
   I2C bus:  /dev/i2c-7
   DRM connector:           card0-HDMI-A-1
   Monitor:                 DEL:AE123 (HDMI-A-1)
Display 2
   I2C bus:  /dev/i2c-9
   Monitor:                 GBT:2702
",
        );
        let monitors = read_detected_brightness(detected, |display_num| match display_num {
            1 => Some((60, 100)),
            2 => None,
            _ => None,
        });
        assert_eq!(monitors.len(), 1);
        assert_eq!(monitors[0].display_num, 1);
        assert_eq!(monitors[0].current, 60);
        assert_eq!(monitors[0].max, 100);
    }

    #[test]
    fn ddcutil_commands_respect_mock_and_tool_availability() {
        let available = !mock() && tool_available("ddcutil");
        assert_eq!(detect_command().is_some(), available);
        assert_eq!(getvcp_command(1).is_some(), available);
        assert_eq!(setvcp_command(1, 50).is_some(), available);
        assert_eq!(getvcp_command(0), None);
        assert_eq!(setvcp_command(0, 50), None);

        if let Some(command) = getvcp_command(1) {
            assert_eq!(command.display(), "ddcutil --display 1 getvcp 10 --brief");
        }
        if let Some(command) = setvcp_command(1, 250) {
            assert_eq!(command.display(), "ddcutil --display 1 setvcp 10 100");
        }
        if mock() {
            assert_eq!(detect_command(), None);
            assert!(probe_external().is_empty());
        }
    }

    #[test]
    fn live_probe_returns_empty_when_ddcutil_is_unavailable() {
        if !mock() && tool_available("ddcutil") {
            return;
        }
        assert!(probe_external().is_empty());
    }
}
