//! Pure `~/.config/delima/monitors.conf` persistence.
//!
//! The file is a list of `[monitor <connector>]` sections with one
//! `key = value` line per setting. Parsing and serialization are plain string
//! work so the format can be unit-tested without a display, and updating an
//! entry rewrites only its known keys: comments, unknown keys and every other
//! section stay byte-for-byte intact.

use std::io;
use std::path::{Path, PathBuf};

/// Scale used when an entry does not name one.
pub const DEFAULT_SCALE_MILLI: u32 = 1000;
/// Smallest scale accepted from the file or the IPC seam.
pub const MIN_SCALE_MILLI: u32 = 250;
/// Largest scale accepted from the file or the IPC seam.
pub const MAX_SCALE_MILLI: u32 = 4000;

/// How Variable Refresh Rate (Adaptive Sync) is driven for an output.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum VrrPolicy {
    /// Enable while a clean fullscreen window is active and not tearing.
    #[default]
    Auto,
    /// Keep VRR enabled whenever the output supports it.
    On,
    /// Never enable VRR.
    Off,
}

impl VrrPolicy {
    /// Parses the `monitors.conf` spelling (`auto`, `on`, `off`).
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "on" | "1" | "true" => Some(Self::On),
            "off" | "0" | "false" => Some(Self::Off),
            _ => None,
        }
    }

    /// The canonical `monitors.conf` spelling.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::On => "on",
            Self::Off => "off",
        }
    }
}

/// One connector's persisted configuration.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MonitorEntry {
    /// Connector name, e.g. `HDMI-A-1`.
    pub connector: String,
    /// Whether the output should scan out.
    pub enabled: bool,
    /// Mode width in pixels.
    pub width: i32,
    /// Mode height in pixels.
    pub height: i32,
    /// Mode refresh in millihertz.
    pub refresh_mhz: i32,
    /// Scale in milli-units (1000 = 1.0x).
    pub scale_milli: u32,
    /// Logical x position in the global layout.
    pub x: i32,
    /// Logical y position in the global layout.
    pub y: i32,
    /// Variable Refresh Rate policy.
    pub vrr: VrrPolicy,
}

impl MonitorEntry {
    /// A 1.0x enabled entry for `connector`.
    #[must_use]
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn enabled(
        connector: impl Into<String>,
        width: i32,
        height: i32,
        refresh_mhz: i32,
    ) -> Self {
        Self {
            connector: connector.into(),
            enabled: true,
            width,
            height,
            refresh_mhz,
            scale_milli: DEFAULT_SCALE_MILLI,
            x: 0,
            y: 0,
            vrr: VrrPolicy::Auto,
        }
    }

    /// Scale factor with the accepted range applied.
    #[must_use]
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn scale_factor(&self) -> f64 {
        f64::from(self.scale_milli.clamp(MIN_SCALE_MILLI, MAX_SCALE_MILLI)) / 1000.0
    }
}

/// Logical size for a physical mode at `scale`.
#[must_use]
pub fn logical_size(width: i32, height: i32, scale: f64) -> (i32, i32) {
    let scale = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    (
        ((f64::from(width.max(1)) / scale).round() as i32).max(1),
        ((f64::from(height.max(1)) / scale).round() as i32).max(1),
    )
}

/// Default path of `monitors.conf`.
#[must_use]
pub fn default_config_path() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|value| !value.is_empty())
                .map(|home| PathBuf::from(home).join(".config"))
        })
        .unwrap_or_else(|| PathBuf::from(".config"));
    base.join("delima").join("monitors.conf")
}

/// The keys this module owns inside a `[monitor ...]` section.
const KNOWN_KEYS: [&str; 8] = [
    "enabled",
    "width",
    "height",
    "refresh_mhz",
    "scale_milli",
    "x",
    "y",
    "vrr",
];

/// The section header prefix.
const SECTION_PREFIX: &str = "[monitor ";

/// A parsed `monitors.conf`, retaining every original line.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MonitorConfigFile {
    lines: Vec<String>,
}

impl MonitorConfigFile {
    /// Parses `text`; malformed sections are ignored, never fatal.
    #[must_use]
    pub fn parse(text: &str) -> Self {
        Self {
            lines: text.lines().map(str::to_owned).collect(),
        }
    }

    /// Loads the file at `path`, returning an empty configuration when it does
    /// not exist (or cannot be read).
    #[must_use]
    pub fn load(path: &Path) -> Self {
        std::fs::read_to_string(path).map_or_else(|_| Self::default(), |text| Self::parse(&text))
    }

    /// Serializes the file, terminating every line with a newline.
    #[must_use]
    pub fn serialize(&self) -> String {
        let mut text = String::new();
        for line in &self.lines {
            text.push_str(line);
            text.push('\n');
        }
        text
    }

    /// Every parsed section, in file order.
    #[must_use]
    pub fn entries(&self) -> Vec<MonitorEntry> {
        let mut entries = Vec::new();
        for (connector, start, end) in self.sections() {
            entries.push(entry_from_lines(&connector, &self.lines[start + 1..end]));
        }
        entries
    }

    /// The entry for `connector`, if the file names it.
    #[must_use]
    pub fn get(&self, connector: &str) -> Option<MonitorEntry> {
        self.entries()
            .into_iter()
            .find(|entry| entry.connector == connector)
    }

    /// Updates `entry`, preserving comments and unknown keys.
    ///
    /// An existing section keeps every line this module does not own; a
    /// missing section is appended with all known keys.
    pub fn upsert(&mut self, entry: &MonitorEntry) {
        let fields = [
            ("enabled", u8::from(entry.enabled).to_string()),
            ("width", entry.width.to_string()),
            ("height", entry.height.to_string()),
            ("refresh_mhz", entry.refresh_mhz.to_string()),
            ("scale_milli", entry.scale_milli.to_string()),
            ("x", entry.x.to_string()),
            ("y", entry.y.to_string()),
            ("vrr", entry.vrr.as_str().to_string()),
        ];
        if let Some((_, start, end)) = self
            .sections()
            .into_iter()
            .find(|(connector, _, _)| connector == &entry.connector)
        {
            let mut body: Vec<String> = self.lines[start + 1..end].to_vec();
            for (key, value) in fields {
                let replacement = format!("{key} = {value}");
                if let Some(index) = body
                    .iter()
                    .position(|line| line_key(line).is_some_and(|found| found == key))
                {
                    body[index] = replacement;
                } else {
                    let insert_at = body
                        .iter()
                        .rposition(|line| line_key(line).is_some_and(|found| is_known_key(found)))
                        .map_or(0, |index| index + 1);
                    body.insert(insert_at, replacement);
                }
            }
            self.lines.splice(start + 1..end, body);
            return;
        }

        if self
            .lines
            .last()
            .is_some_and(|line| !line.trim().is_empty())
        {
            self.lines.push(String::new());
        }
        self.lines
            .push(format!("{SECTION_PREFIX}{}]", entry.connector));
        for (key, value) in fields {
            self.lines.push(format!("{key} = {value}"));
        }
    }

    /// Writes the file atomically: a sibling `.tmp` file is renamed over it.
    pub fn save_atomic(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let file_name = path
            .file_name()
            .map_or_else(|| "monitors.conf".into(), |name| name.to_os_string());
        let mut temp_name = file_name;
        temp_name.push(".tmp");
        let temp = path.with_file_name(temp_name);
        std::fs::write(&temp, self.serialize())?;
        match std::fs::rename(&temp, path) {
            Ok(()) => Ok(()),
            Err(error) => {
                let _ = std::fs::remove_file(&temp);
                Err(error)
            }
        }
    }

    /// Persists one entry, leaving the rest of the file untouched.
    pub fn save_entry(path: &Path, entry: &MonitorEntry) -> io::Result<()> {
        let mut file = Self::load(path);
        file.upsert(entry);
        file.save_atomic(path)
    }

    /// Section ranges as `(connector, header index, end index)`.
    fn sections(&self) -> Vec<(String, usize, usize)> {
        let mut sections = Vec::new();
        let mut index = 0;
        while index < self.lines.len() {
            let Some(connector) = section_connector(&self.lines[index]) else {
                index += 1;
                continue;
            };
            let start = index;
            index += 1;
            while index < self.lines.len() && section_connector(&self.lines[index]).is_none() {
                index += 1;
            }
            sections.push((connector, start, index));
        }
        sections
    }
}

/// Connector named by a section header line, if it is one.
fn section_connector(line: &str) -> Option<String> {
    let trimmed = line.trim();
    let name = trimmed.strip_prefix(SECTION_PREFIX)?.strip_suffix(']')?;
    let name = name.trim();
    (!name.is_empty()).then(|| name.to_owned())
}

/// The key of a `key = value` line, if it has one.
fn line_key(line: &str) -> Option<&str> {
    let trimmed = line.trim();
    if trimmed.starts_with('#') || trimmed.starts_with(';') || trimmed.starts_with('[') {
        return None;
    }
    let (key, _) = trimmed.split_once('=')?;
    let key = key.trim();
    (!key.is_empty()).then_some(key)
}

fn is_known_key(key: &str) -> bool {
    KNOWN_KEYS.contains(&key)
}

/// Builds an entry from a section body, defaulting missing keys.
fn entry_from_lines(connector: &str, lines: &[String]) -> MonitorEntry {
    let mut entry = MonitorEntry {
        connector: connector.to_owned(),
        enabled: true,
        width: 0,
        height: 0,
        refresh_mhz: 0,
        scale_milli: DEFAULT_SCALE_MILLI,
        x: 0,
        y: 0,
        vrr: VrrPolicy::Auto,
    };
    for line in lines {
        let Some(key) = line_key(line) else {
            continue;
        };
        let Some((_, value)) = line.trim().split_once('=') else {
            continue;
        };
        let value = value.trim();
        match key {
            "enabled" => entry.enabled = parse_bool(value).unwrap_or(true),
            "width" => entry.width = value.parse().unwrap_or(0),
            "height" => entry.height = value.parse().unwrap_or(0),
            "refresh_mhz" => entry.refresh_mhz = value.parse().unwrap_or(0),
            "scale_milli" => entry.scale_milli = value.parse().unwrap_or(DEFAULT_SCALE_MILLI),
            "x" => entry.x = value.parse().unwrap_or(0),
            "y" => entry.y = value.parse().unwrap_or(0),
            "vrr" => entry.vrr = VrrPolicy::parse(value).unwrap_or(VrrPolicy::Auto),
            _ => {}
        }
    }
    entry
}

fn parse_bool(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "on" | "yes" => Some(true),
        "0" | "false" | "off" | "no" => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "\
# DELIMA monitor layout
# one section per connector

[monitor DP-1]
enabled = 1
width = 2560
height = 1440
refresh_mhz = 143981
scale_milli = 1250
x = 0
y = 0
vrr = on
vendor_note = left of the desk

[monitor HDMI-A-1]
# plugged in later
enabled = 0
width = 1920
height = 1080
refresh_mhz = 60000
scale_milli = 1000
x = 2560
y = 0
";

    #[test]
    fn parses_every_section_and_keeps_unknown_keys() {
        let file = MonitorConfigFile::parse(SAMPLE);
        let entries = file.entries();
        assert_eq!(entries.len(), 2);
        assert_eq!(
            entries[0],
            MonitorEntry {
                connector: "DP-1".into(),
                enabled: true,
                width: 2560,
                height: 1440,
                refresh_mhz: 143_981,
                scale_milli: 1250,
                x: 0,
                y: 0,
                vrr: VrrPolicy::On,
            }
        );
        assert!(!entries[1].enabled);
        assert_eq!(entries[1].x, 2560);
        assert_eq!(file.get("HDMI-A-1").map(|entry| entry.width), Some(1920));
        assert_eq!(file.get("eDP-1"), None);
    }

    #[test]
    fn missing_keys_get_neutral_defaults() {
        let file = MonitorConfigFile::parse("[monitor WINIT-1]\nwidth = 1280\n");
        let entry = file.get("WINIT-1").expect("the section parses");
        assert!(entry.enabled);
        assert_eq!(entry.width, 1280);
        assert_eq!(entry.height, 0);
        assert_eq!(entry.scale_milli, DEFAULT_SCALE_MILLI);
        assert_eq!((entry.x, entry.y), (0, 0));
        assert_eq!(entry.vrr, VrrPolicy::Auto, "missing vrr defaults to auto");
    }

    #[test]
    fn updating_one_entry_preserves_comments_unknown_keys_and_other_sections() {
        let mut file = MonitorConfigFile::parse(SAMPLE);
        file.upsert(&MonitorEntry {
            connector: "DP-1".into(),
            enabled: false,
            width: 1920,
            height: 1080,
            refresh_mhz: 60_000,
            scale_milli: 2000,
            x: 0,
            y: 0,
            vrr: VrrPolicy::Off,
        });
        let text = file.serialize();
        assert!(text.contains("# DELIMA monitor layout"));
        assert!(text.contains("# one section per connector"));
        assert!(text.contains("vendor_note = left of the desk"));
        assert!(text.contains("# plugged in later"));
        assert!(text.contains("[monitor HDMI-A-1]"));
        assert!(text.contains("enabled = 0\nwidth = 1920\nheight = 1080"));
        assert!(text.contains("scale_milli = 2000"));
        assert!(text.contains("vrr = off"));
        // Exactly the keys we own changed; the other section did not move.
        let reparsed = MonitorConfigFile::parse(&text);
        assert_eq!(reparsed.get("DP-1").map(|entry| entry.width), Some(1920));
        assert_eq!(
            reparsed.get("DP-1").map(|entry| entry.vrr),
            Some(VrrPolicy::Off)
        );
        assert_eq!(
            reparsed.get("HDMI-A-1"),
            MonitorConfigFile::parse(SAMPLE).get("HDMI-A-1")
        );
    }

    #[test]
    fn a_missing_key_is_inserted_next_to_its_siblings() {
        let mut file = MonitorConfigFile::parse("[monitor DP-1]\nwidth = 2560\n# keep me\n");
        file.upsert(&MonitorEntry::enabled("DP-1", 2560, 1440, 60_000));
        let text = file.serialize();
        let height = text.find("height = 1440").expect("height written");
        let comment = text.find("# keep me").expect("comment kept");
        assert!(
            height < comment,
            "the new key joins the known block: {text}"
        );
        assert_eq!(file.get("DP-1").map(|entry| entry.height), Some(1440));
    }

    #[test]
    fn a_new_connector_is_appended_with_every_key() {
        let mut file = MonitorConfigFile::parse(SAMPLE);
        file.upsert(&MonitorEntry {
            connector: "eDP-1".into(),
            enabled: true,
            width: 1366,
            height: 768,
            refresh_mhz: 60_000,
            scale_milli: 1000,
            x: 0,
            y: 0,
            vrr: VrrPolicy::Auto,
        });
        let text = file.serialize();
        assert!(text.contains("[monitor eDP-1]"));
        for key in [
            "enabled",
            "width",
            "height",
            "refresh_mhz",
            "scale_milli",
            "x",
            "y",
            "vrr",
        ] {
            assert!(
                text.split("[monitor eDP-1]")
                    .nth(1)
                    .is_some_and(|section| section.contains(&format!("{key} = "))),
                "{key} missing from the new section"
            );
        }
        assert_eq!(file.get("eDP-1").map(|entry| entry.width), Some(1366));
    }

    #[test]
    fn empty_and_malformed_lines_are_ignored() {
        let file = MonitorConfigFile::parse(
            "\n# nothing here\nnot a section\n[monitor ]\n[monitor DP-1]\nwidth=1280\nheight = x\n",
        );
        let entries = file.entries();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].width, 1280);
        assert_eq!(entries[0].height, 0);
        assert_eq!(MonitorConfigFile::parse("").entries(), Vec::new());
    }

    #[test]
    fn saving_is_atomic_and_leaves_no_temporary_file() {
        let directory = std::env::temp_dir().join(format!(
            "delima-monitors-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        let path = directory.join("monitors.conf");
        let entry = MonitorEntry::enabled("DP-1", 2560, 1440, 143_981);
        MonitorConfigFile::save_entry(&path, &entry).expect("save");
        assert_eq!(MonitorConfigFile::load(&path).get("DP-1"), Some(entry));
        assert!(!path.with_file_name("monitors.conf.tmp").exists());

        // A second update keeps the first and rewrites only its own section.
        let second = MonitorEntry {
            connector: "HDMI-A-1".into(),
            enabled: false,
            width: 1920,
            height: 1080,
            refresh_mhz: 60_000,
            scale_milli: 1000,
            x: 2560,
            y: 0,
            vrr: VrrPolicy::Auto,
        };
        MonitorConfigFile::save_entry(&path, &second).expect("second save");
        let reloaded = MonitorConfigFile::load(&path);
        assert_eq!(reloaded.entries().len(), 2);
        assert_eq!(reloaded.get("DP-1").map(|entry| entry.width), Some(2560));
        assert_eq!(reloaded.get("HDMI-A-1"), Some(second));
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn scale_and_logical_size_clamp_to_the_supported_range() {
        let mut entry = MonitorEntry::enabled("DP-1", 1920, 1080, 60_000);
        entry.scale_milli = 1500;
        assert!((entry.scale_factor() - 1.5).abs() < f64::EPSILON);
        assert_eq!(
            logical_size(entry.width, entry.height, entry.scale_factor()),
            (1280, 720)
        );
        entry.scale_milli = 0;
        assert!((entry.scale_factor() - f64::from(MIN_SCALE_MILLI) / 1000.0).abs() < f64::EPSILON);
        entry.scale_milli = 10_000;
        assert!((entry.scale_factor() - f64::from(MAX_SCALE_MILLI) / 1000.0).abs() < f64::EPSILON);
        assert_eq!(logical_size(0, 0, 1.0), (1, 1));
        assert_eq!(logical_size(1920, 1080, 0.0), (1920, 1080));
    }

    #[test]
    fn vrr_policy_round_trips_through_monitors_conf() {
        for (text, policy) in [
            ("auto", VrrPolicy::Auto),
            ("on", VrrPolicy::On),
            ("off", VrrPolicy::Off),
            ("ON", VrrPolicy::On),
        ] {
            assert_eq!(VrrPolicy::parse(text), Some(policy));
            assert_eq!(VrrPolicy::parse(policy.as_str()), Some(policy));
        }
        assert_eq!(VrrPolicy::parse("maybe"), None);

        let file = MonitorConfigFile::parse("[monitor DP-1]\nvrr = off\nwidth = 1920\n");
        let entry = file.get("DP-1").expect("section parses");
        assert_eq!(entry.vrr, VrrPolicy::Off);
        let mut updated = MonitorConfigFile::parse("[monitor DP-1]\nvrr = off\n");
        updated.upsert(&entry);
        let reparsed = MonitorConfigFile::parse(&updated.serialize());
        assert_eq!(reparsed.get("DP-1").map(|e| e.vrr), Some(VrrPolicy::Off));
    }
}
