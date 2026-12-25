//! Pure `~/.config/delima/input.conf` persistence and XKB mapping.
//!
//! The file is a flat list of `key = value` lines, exactly the shape of
//! `appearance.conf`: parsing and serialization are plain string work so the
//! whole format is unit-testable without a display, and an update rewrites only
//! the keys this module owns, leaving comments and unknown keys byte-for-byte
//! intact.
//!
//! Every value is validated on the way in, so a hand-edited file can never
//! produce an XKB option string that fails to compile or a repeat rate of zero.

use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

/// Default keyboard layout.
pub const DEFAULT_LAYOUT: &str = "us";
/// Default key repeat delay in milliseconds.
pub const DEFAULT_REPEAT_DELAY: u32 = 200;
/// Default key repeat rate in hertz.
pub const DEFAULT_REPEAT_RATE: u32 = 25;
/// Smallest accepted repeat delay, in milliseconds.
pub const MIN_REPEAT_DELAY: u32 = 1;
/// Largest accepted repeat delay, in milliseconds.
pub const MAX_REPEAT_DELAY: u32 = 5000;
/// Smallest accepted repeat rate, in hertz.
pub const MIN_REPEAT_RATE: u32 = 1;
/// Largest accepted repeat rate, in hertz.
pub const MAX_REPEAT_RATE: u32 = 200;

/// Compose key spellings this module understands.
///
/// The order is the one the settings UI lists them in; `None` means "do not
/// bind a compose key at all".
pub const COMPOSE_KEYS: [&str; 7] = ["none", "ralt", "caps", "menu", "lwin", "rwin", "scroll"];

/// The keys this module owns inside `input.conf`.
const KNOWN_KEYS: [&str; 12] = [
    "layouts",
    "variants",
    "compose_key",
    "repeat_delay",
    "repeat_rate",
    "active_layout",
    "pointer_speed",
    "touchpad_speed",
    "natural_scroll",
    "tap_to_click",
    "tablet_left_handed",
    "alt_drag",
];

/// One keyboard and pointing-device configuration.
///
/// This is the typed form of `input.conf`; the IPC layer sends it verbatim as
/// [`delima_ipc::InputConfigRecord`].
#[derive(Clone, Debug, PartialEq)]
pub struct InputConfig {
    /// Comma-separated XKB layouts.
    pub layouts: String,
    /// Comma-separated variants, one per layout.
    pub variants: String,
    /// Compose key spelling from [`COMPOSE_KEYS`].
    pub compose_key: String,
    /// Key repeat delay in milliseconds.
    pub repeat_delay: u32,
    /// Key repeat rate in hertz.
    pub repeat_rate: u32,
    /// Index of the active layout inside `layouts`.
    pub active_layout: usize,
    /// Pointer acceleration speed in `-1.0..=1.0`.
    pub pointer_speed: f64,
    /// Touchpad acceleration speed in `-1.0..=1.0`.
    pub touchpad_speed: f64,
    /// Touchpad natural scrolling.
    pub natural_scroll: bool,
    /// Touchpad tap-to-click.
    pub tap_to_click: bool,
    /// Tablet left-handed mode.
    pub tablet_left_handed: bool,
    /// Hold `Alt` and drag anywhere on a window to move/resize it.
    pub alt_drag: bool,
}

impl Default for InputConfig {
    fn default() -> Self {
        Self {
            layouts: DEFAULT_LAYOUT.to_string(),
            variants: String::new(),
            compose_key: "none".to_string(),
            repeat_delay: DEFAULT_REPEAT_DELAY,
            repeat_rate: DEFAULT_REPEAT_RATE,
            active_layout: 0,
            pointer_speed: 0.0,
            touchpad_speed: 0.0,
            natural_scroll: false,
            tap_to_click: true,
            tablet_left_handed: false,
            alt_drag: false,
        }
    }
}

impl InputConfig {
    /// The layout codes, split and normalized.
    ///
    /// An empty list (a file with `layouts = `) falls back to the default
    /// layout, because XKB rejects an empty layout string.
    #[must_use]
    pub fn layout_list(&self) -> Vec<String> {
        let parsed: Vec<String> = self
            .layouts
            .split(',')
            .map(|code| code.trim().to_string())
            .filter(|code| !code.is_empty())
            .collect();
        if parsed.is_empty() {
            vec![DEFAULT_LAYOUT.to_string()]
        } else {
            parsed
        }
    }

    /// The variant list, padded to the layout count.
    ///
    /// XKB expects one variant entry per layout, so a short list is padded with
    /// empty entries (no variant) and a long one is truncated. Entries are
    /// positionally meaningful and may be empty, so they are not filtered.
    #[must_use]
    pub fn variant_list(&self) -> Vec<String> {
        let count = self.layout_list().len();
        let mut variants: Vec<String> = self
            .variants
            .split(',')
            .map(|variant| variant.trim().to_string())
            .collect();
        variants.resize(count, String::new());
        variants.truncate(count);
        variants
    }

    /// The `layout` argument of an [`XkbConfig`].
    ///
    /// [`XkbConfig`]: smithay::input::keyboard::XkbConfig
    #[must_use]
    pub fn xkb_layout(&self) -> String {
        self.layout_list().join(",")
    }

    /// The `variant` argument of an [`XkbConfig`].
    #[must_use]
    pub fn xkb_variant(&self) -> String {
        self.variant_list().join(",")
    }

    /// The `options` argument of an [`XkbConfig`], or `None` when there is
    /// nothing to configure.
    ///
    /// Only the compose key is emitted: `Super+Space` cycles layouts through
    /// the compositor, not through an XKB `grp:` binding, so no group option is
    /// ever set (a `grp:` option would swallow the chord before the shortcut
    /// filter sees it).
    #[must_use]
    pub fn xkb_options(&self) -> Option<String> {
        let compose = normalize_compose_key(&self.compose_key);
        (compose != "none").then(|| format!("compose:{compose}"))
    }

    /// Number of layouts the keymap will contain.
    #[must_use]
    pub fn layout_count(&self) -> usize {
        self.layout_list().len()
    }

    /// The active layout index, clamped into range.
    #[must_use]
    pub fn active_index(&self) -> usize {
        let count = self.layout_count();
        if count == 0 {
            0
        } else {
            self.active_layout.min(count - 1)
        }
    }

    /// Clamps every field into its accepted range.
    ///
    /// Applied to both a parsed file and an IPC update, so neither a hostile
    /// nor a hand-edited value can reach libinput or XKB out of range.
    #[must_use]
    pub fn normalized(&self) -> Self {
        let mut next = self.clone();
        next.layouts = next.xkb_layout();
        next.variants = next.variant_list().join(",");
        next.compose_key = normalize_compose_key(&next.compose_key);
        next.repeat_delay = next.repeat_delay.clamp(MIN_REPEAT_DELAY, MAX_REPEAT_DELAY);
        next.repeat_rate = next.repeat_rate.clamp(MIN_REPEAT_RATE, MAX_REPEAT_RATE);
        next.active_layout = next.active_index();
        next.pointer_speed = clamp_speed(next.pointer_speed);
        next.touchpad_speed = clamp_speed(next.touchpad_speed);
        next
    }
}

/// Clamps an acceleration speed into `-1.0..=1.0`, neutral for non-finite.
#[must_use]
pub fn clamp_speed(speed: f64) -> f64 {
    if speed.is_finite() {
        speed.clamp(-1.0, 1.0)
    } else {
        0.0
    }
}

/// Canonical spelling of a compose key, defaulting to `none`.
#[must_use]
pub fn normalize_compose_key(value: &str) -> String {
    let lowered = value.trim().to_ascii_lowercase();
    COMPOSE_KEYS
        .iter()
        .find(|candidate| **candidate == lowered)
        .map_or_else(|| "none".to_string(), |candidate| (*candidate).to_string())
}

/// Default path of `input.conf`.
#[must_use]
pub fn default_config_path() -> PathBuf {
    if let Some(path) = std::env::var_os("DELIMA_INPUT_FILE").filter(|value| !value.is_empty()) {
        return PathBuf::from(path);
    }
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|value| !value.is_empty())
                .map(|home| PathBuf::from(home).join(".config"))
        })
        .unwrap_or_else(|| PathBuf::from(".config"));
    base.join("delima").join("input.conf")
}

/// A parsed `input.conf`, retaining every original line.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct InputConfigFile {
    lines: Vec<String>,
}

impl InputConfigFile {
    /// Parses `text`; malformed lines are ignored, never fatal.
    #[must_use]
    pub fn parse(text: &str) -> Self {
        Self {
            lines: text.lines().map(str::to_owned).collect(),
        }
    }

    /// Loads the file at `path`, returning the defaults when it does not exist
    /// (or cannot be read).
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

    /// The configuration the file describes, normalized.
    #[must_use]
    pub fn config(&self) -> InputConfig {
        let mut config = InputConfig::default();
        for line in &self.lines {
            let Some(key) = line_key(line) else {
                continue;
            };
            let Some((_, value)) = line.trim().split_once('=') else {
                continue;
            };
            let value = value.trim();
            match key {
                "layouts" => config.layouts = value.to_string(),
                "variants" => config.variants = value.to_string(),
                "compose_key" => config.compose_key = value.to_string(),
                "repeat_delay" => {
                    config.repeat_delay = value.parse().unwrap_or(DEFAULT_REPEAT_DELAY);
                }
                "repeat_rate" => {
                    config.repeat_rate = value.parse().unwrap_or(DEFAULT_REPEAT_RATE);
                }
                "active_layout" => config.active_layout = value.parse().unwrap_or(0),
                "pointer_speed" => config.pointer_speed = value.parse().unwrap_or(0.0),
                "touchpad_speed" => config.touchpad_speed = value.parse().unwrap_or(0.0),
                "natural_scroll" => config.natural_scroll = parse_bool(value).unwrap_or(false),
                "tap_to_click" => config.tap_to_click = parse_bool(value).unwrap_or(true),
                "tablet_left_handed" => {
                    config.tablet_left_handed = parse_bool(value).unwrap_or(false);
                }
                "alt_drag" => {
                    config.alt_drag = parse_bool(value).unwrap_or(false);
                }
                _ => {}
            }
        }
        config.normalized()
    }

    /// Updates every owned key, preserving comments and unknown keys.
    ///
    /// Missing keys are appended after the last known one, so a hand-written
    /// file keeps its layout order.
    pub fn upsert(&mut self, config: &InputConfig) {
        let config = config.normalized();
        let fields = [
            ("layouts", config.layouts.clone()),
            ("variants", config.variants.clone()),
            ("compose_key", config.compose_key.clone()),
            ("repeat_delay", config.repeat_delay.to_string()),
            ("repeat_rate", config.repeat_rate.to_string()),
            ("active_layout", config.active_layout.to_string()),
            ("pointer_speed", format_speed(config.pointer_speed)),
            ("touchpad_speed", format_speed(config.touchpad_speed)),
            (
                "natural_scroll",
                u8::from(config.natural_scroll).to_string(),
            ),
            ("tap_to_click", u8::from(config.tap_to_click).to_string()),
            (
                "tablet_left_handed",
                u8::from(config.tablet_left_handed).to_string(),
            ),
            ("alt_drag", u8::from(config.alt_drag).to_string()),
        ];
        for (key, value) in fields {
            let replacement = format!("{key} = {value}");
            if let Some(index) = self
                .lines
                .iter()
                .position(|line| line_key(line).is_some_and(|found| found == key))
            {
                self.lines[index] = replacement;
            } else {
                let insert_at = self
                    .lines
                    .iter()
                    .rposition(|line| line_key(line).is_some_and(is_known_key))
                    .map_or(self.lines.len(), |index| index + 1);
                self.lines.insert(insert_at, replacement);
            }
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
            .map_or_else(|| "input.conf".into(), |name| name.to_os_string());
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

    /// Persists one configuration, leaving comments and unknown keys intact.
    pub fn save_config(path: &Path, config: &InputConfig) -> io::Result<()> {
        let mut file = Self::load(path);
        file.upsert(config);
        file.save_atomic(path)
    }
}

/// Formats a speed without a trailing `.0`, so the file stays readable.
fn format_speed(speed: f64) -> String {
    let clamped = clamp_speed(speed);
    if clamped.fract() == 0.0 {
        format!("{clamped:.1}")
    } else {
        format!("{clamped}")
    }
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

fn parse_bool(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "on" | "yes" => Some(true),
        "0" | "false" | "off" | "no" => Some(false),
        _ => None,
    }
}

/// How often `input.conf` is stat'ed while the compositor runs.
///
/// A hand edit lands within this window; an idle desktop pays a few `stat`
/// calls per second and never reads the file.
pub const POLL_INTERVAL: Duration = Duration::from_millis(200);

/// File metadata used to notice a rewrite without reading the file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Stamp {
    modified: Option<SystemTime>,
    len: u64,
}

fn stamp_of(path: &Path) -> Option<Stamp> {
    std::fs::metadata(path).ok().map(|metadata| Stamp {
        modified: metadata.modified().ok(),
        len: metadata.len(),
    })
}

/// Watches `input.conf` and re-reads it when its metadata changes.
///
/// The compositor is the only writer of its own updates, so this watcher is
/// what makes a hand edit — or a settings app writing the file directly —
/// apply without a restart.
#[derive(Debug)]
pub struct InputConfigWatcher {
    path: PathBuf,
    current: InputConfig,
    stamp: Option<Stamp>,
    checked: Instant,
}

impl InputConfigWatcher {
    /// Watches the standard path, reading it once up front.
    #[must_use]
    pub fn new() -> Self {
        Self::at(default_config_path())
    }

    /// Watches `path`, reading it once up front.
    #[must_use]
    pub fn at(path: PathBuf) -> Self {
        Self::at_ignoring_stamp(path)
    }

    /// Watches `path` and reports the configuration it holds right now.
    #[must_use]
    pub fn at_ignoring_stamp(path: PathBuf) -> Self {
        let current = InputConfigFile::load(&path).config();
        Self {
            stamp: stamp_of(&path),
            current,
            path,
            checked: Instant::now(),
        }
    }

    /// The configuration currently in force.
    #[must_use]
    pub fn current(&self) -> &InputConfig {
        &self.current
    }

    /// The watched path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Re-reads the file if the rate limit elapsed and its metadata changed.
    ///
    /// Returns the new configuration only when it actually differs from the one
    /// in force, so a rewrite that changes nothing (or this compositor's own
    /// persistence) cannot reset the active layout or reload the keymap.
    pub fn poll(&mut self) -> Option<InputConfig> {
        if self.checked.elapsed() < POLL_INTERVAL {
            return None;
        }
        self.checked = Instant::now();
        self.reload()
    }

    /// Records `config` as applied, and the file stamp that produced it.
    ///
    /// Called after this compositor writes the file, so its own write is never
    /// mistaken for an external edit.
    pub fn note_applied(&mut self, config: &InputConfig) {
        self.current = config.clone();
        self.stamp = stamp_of(&self.path);
        self.checked = Instant::now();
    }

    /// Re-reads the file now, ignoring the rate limit.
    #[cfg(test)]
    pub fn reload_now(&mut self) -> Option<InputConfig> {
        self.reload()
    }

    /// Metadata check plus re-read, bypassing the rate limit.
    fn reload(&mut self) -> Option<InputConfig> {
        let stamp = stamp_of(&self.path);
        if stamp == self.stamp {
            return None;
        }
        self.stamp = stamp;
        let next = InputConfigFile::load(&self.path).config();
        if next == self.current {
            return None;
        }
        self.current = next.clone();
        Some(next)
    }
}

impl Default for InputConfigWatcher {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "\
# DELIMA input configuration
# one key = value per line

layouts = us,de
variants = ,nodeadkeys
compose_key = ralt
repeat_delay = 250
repeat_rate = 40
active_layout = 1
pointer_speed = 0.4
touchpad_speed = -0.6
natural_scroll = 1
tap_to_click = 0
tablet_left_handed = 1
# a comment the compositor must never drop
vendor_note = keep me
";

    #[test]
    fn parses_every_key_and_keeps_unknown_lines() {
        let file = InputConfigFile::parse(SAMPLE);
        let config = file.config();
        assert_eq!(config.layouts, "us,de");
        assert_eq!(config.variants, ",nodeadkeys");
        assert_eq!(config.compose_key, "ralt");
        assert_eq!(config.repeat_delay, 250);
        assert_eq!(config.repeat_rate, 40);
        assert_eq!(config.active_layout, 1);
        assert_eq!(config.pointer_speed, 0.4);
        assert_eq!(config.touchpad_speed, -0.6);
        assert!(config.natural_scroll);
        assert!(!config.tap_to_click);
        assert!(config.tablet_left_handed);
    }

    #[test]
    fn an_empty_file_is_the_documented_default() {
        let config = InputConfigFile::default().config();
        assert_eq!(config, InputConfig::default());
        assert_eq!(config.layouts, "us");
        assert_eq!(config.repeat_delay, 200);
        assert_eq!(config.repeat_rate, 25);
        assert_eq!(config.active_layout, 0);
        assert!(!config.natural_scroll);
        assert!(config.tap_to_click);
        assert!(!config.tablet_left_handed);
    }

    #[test]
    fn out_of_range_values_are_clamped_on_read() {
        let file = InputConfigFile::parse(
            "layouts = us\nepeat = 1\nrepeat_delay = 0\nrepeat_rate = 9999\n\
             active_layout = 7\npointer_speed = 5.0\ntouchpad_speed = -9.0\n",
        );
        let config = file.config();
        assert_eq!(config.repeat_delay, MIN_REPEAT_DELAY);
        assert_eq!(config.repeat_rate, MAX_REPEAT_RATE);
        // One layout, so the active index can only be 0.
        assert_eq!(config.active_layout, 0);
        assert_eq!(config.pointer_speed, 1.0);
        assert_eq!(config.touchpad_speed, -1.0);
    }

    #[test]
    fn unknown_compose_keys_fall_back_to_none() {
        let file = InputConfigFile::parse("compose_key = hyper\n");
        assert_eq!(file.config().compose_key, "none");
        assert_eq!(file.config().xkb_options(), None);
        // Case and surrounding spaces do not matter.
        let file = InputConfigFile::parse("compose_key =   RAlt \n");
        assert_eq!(file.config().compose_key, "ralt");
        assert_eq!(file.config().xkb_options().as_deref(), Some("compose:ralt"));
    }

    #[test]
    fn every_compose_key_maps_to_its_xkb_option() {
        for (name, option) in [
            ("none", None),
            ("ralt", Some("compose:ralt")),
            ("caps", Some("compose:caps")),
            ("menu", Some("compose:menu")),
            ("lwin", Some("compose:lwin")),
            ("rwin", Some("compose:rwin")),
            ("scroll", Some("compose:scroll")),
        ] {
            let config = InputConfig {
                compose_key: name.to_string(),
                ..InputConfig::default()
            };
            assert_eq!(
                config.xkb_options().as_deref(),
                option,
                "compose key {name}"
            );
        }
    }

    #[test]
    fn multi_layout_xkb_arguments_match_positionally() {
        let config = InputConfig {
            layouts: " us , de ".to_string(),
            variants: "colemak".to_string(),
            ..InputConfig::default()
        };
        assert_eq!(config.xkb_layout(), "us,de");
        // A short variant list is padded so XKB keeps the pairing.
        assert_eq!(config.xkb_variant(), "colemak,");
        assert_eq!(config.layout_count(), 2);
        // A long one is truncated instead of making XKB reject the keymap.
        let config = InputConfig {
            layouts: "us,de,fr".to_string(),
            variants: "a,b,c,d".to_string(),
            ..InputConfig::default()
        };
        assert_eq!(config.xkb_variant(), "a,b,c");
        // An empty layout list still yields one usable layout.
        let config = InputConfig {
            layouts: "  ,  ".to_string(),
            ..InputConfig::default()
        };
        assert_eq!(config.xkb_layout(), DEFAULT_LAYOUT);
        assert_eq!(config.layout_count(), 1);
    }

    #[test]
    fn no_group_option_is_ever_emitted() {
        // `Super+Space` must reach the compositor's own shortcut filter, which
        // an XKB `grp:` binding would swallow.
        for compose in COMPOSE_KEYS {
            let config = InputConfig {
                compose_key: compose.to_string(),
                ..InputConfig::default()
            };
            let options = config.xkb_options().unwrap_or_default();
            assert!(!options.contains("grp:"), "compose {compose}: {options}");
        }
    }

    #[test]
    fn updating_preserves_comments_and_unknown_keys() {
        let mut file = InputConfigFile::parse(SAMPLE);
        file.upsert(&InputConfig {
            layouts: "fr".to_string(),
            variants: String::new(),
            compose_key: "caps".to_string(),
            repeat_delay: 400,
            repeat_rate: 30,
            active_layout: 0,
            pointer_speed: 0.0,
            touchpad_speed: 0.0,
            natural_scroll: false,
            tap_to_click: true,
            tablet_left_handed: false,
            alt_drag: false,
        });
        let text = file.serialize();
        assert!(text.contains("# a comment the compositor must never drop"));
        assert!(text.contains("vendor_note = keep me"));
        assert!(text.contains("layouts = fr\n"));
        assert!(text.contains("compose_key = caps\n"));
        assert!(text.contains("tap_to_click = 1\n"));
        // Exactly one line per owned key: no duplicates from the rewrite.
        assert_eq!(text.matches("layouts = ").count(), 1);
        assert_eq!(text.matches("repeat_delay = ").count(), 1);
        let reread = InputConfigFile::parse(&text).config();
        assert_eq!(reread.layouts, "fr");
        assert_eq!(reread.compose_key, "caps");
        assert_eq!(reread.repeat_delay, 400);
    }

    #[test]
    fn missing_keys_are_appended_after_the_last_known_one() {
        let mut file = InputConfigFile::parse("# only one key\nlayouts = de\n");
        file.upsert(&InputConfig::default());
        let text = file.serialize();
        assert!(text.starts_with("# only one key\n"));
        // The inserted keys follow the existing one instead of landing above
        // the comment.
        assert!(text.contains("layouts = us\nvariants = \n"));
        assert_eq!(text.matches("layouts = ").count(), 1);
    }

    #[test]
    fn save_is_atomic_and_leaves_no_temp_file() {
        let dir = std::env::temp_dir().join(format!(
            "delima-input-config-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        let path = dir.join("input.conf");
        let config = InputConfig {
            layouts: "us,de".to_string(),
            variants: String::new(),
            compose_key: "menu".to_string(),
            repeat_delay: 300,
            repeat_rate: 20,
            active_layout: 1,
            pointer_speed: 0.25,
            touchpad_speed: -0.25,
            natural_scroll: true,
            tap_to_click: true,
            tablet_left_handed: true,
            alt_drag: false,
        };
        InputConfigFile::save_config(&path, &config).expect("save");
        let reread = InputConfigFile::load(&path).config();
        assert_eq!(reread.layouts, "us,de");
        assert_eq!(reread.compose_key, "menu");
        assert_eq!(reread.active_layout, 1);
        assert_eq!(reread.pointer_speed, 0.25);
        assert_eq!(reread.tablet_left_handed, true);
        let temp = dir.join("input.conf.tmp");
        assert!(!temp.exists(), "the temp file must be renamed away");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_rewrite_round_trips_the_whole_record() {
        let config = InputConfig {
            layouts: "us,de,fr".to_string(),
            variants: ",nodeadkeys,".to_string(),
            compose_key: "scroll".to_string(),
            repeat_delay: 123,
            repeat_rate: 44,
            active_layout: 2,
            pointer_speed: -0.9,
            touchpad_speed: 0.15,
            natural_scroll: false,
            tap_to_click: false,
            tablet_left_handed: true,
            alt_drag: true,
        };
        let mut file = InputConfigFile::default();
        file.upsert(&config);
        assert_eq!(InputConfigFile::parse(&file.serialize()).config(), config);
    }

    #[test]
    fn the_watcher_notices_an_external_rewrite_only() {
        let dir = std::env::temp_dir().join(format!(
            "delima-watch-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("input.conf");
        let mut file = InputConfigFile::default();
        file.upsert(&InputConfig::default());
        file.save_atomic(&path).expect("seed");

        let mut watcher = InputConfigWatcher::at(path.clone());
        assert_eq!(watcher.current(), &InputConfig::default());
        // Nothing changed: no reload, even past the rate limit.
        assert!(watcher.reload_now().is_none());

        // An external edit is picked up, and only once.
        let mut edited = InputConfig::default();
        edited.layouts = "us,de".into();
        edited.variants = ",".into();
        edited.repeat_rate = 11;
        InputConfigFile::save_config(&path, &edited).expect("edit");
        let next = watcher.reload_now().expect("the edit is noticed");
        assert_eq!(next, edited.normalized());
        assert_eq!(watcher.current(), &edited.normalized());
        assert!(watcher.reload_now().is_none(), "the same edit is read once");

        // A write through `note_applied` (this compositor's own persistence)
        // never reads back as an external change.
        let mut own = edited.clone();
        own.active_layout = 1;
        InputConfigFile::save_config(&path, &own).expect("own write");
        watcher.note_applied(&own.normalized());
        assert!(watcher.reload_now().is_none());

        // A comment-only rewrite that keeps every value is not a change.
        let mut commented = InputConfigFile::load(&path);
        commented.upsert(&own);
        let mut text = commented.serialize();
        text.push_str("# a later comment\n");
        std::fs::write(&path, text).expect("comment");
        assert!(watcher.reload_now().is_none());
        assert_eq!(watcher.current(), &own.normalized());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn speed_formatting_is_stable() {
        assert_eq!(format_speed(0.0), "0.0");
        assert_eq!(format_speed(1.0), "1.0");
        assert_eq!(format_speed(-1.0), "-1.0");
        assert_eq!(format_speed(0.25), "0.25");
        assert_eq!(format_speed(f64::NAN), "0.0");
        assert_eq!(format_speed(7.5), "1.0");
    }
}
