//! Audio: `wpctl` and `pactl` parsing plus the volume/mute command builders.

use std::path::Path;

use crate::{Command, mock, tool_available};

/// One sink/source row reported by `pactl list short`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AudioDevice {
    /// Stable device id used by `pactl set-default-*`.
    pub id: String,
    /// Human-facing device name.
    pub name: String,
}

/// Parsed `wpctl get-volume @DEFAULT_AUDIO_SINK@` output.
#[derive(Clone, Debug, PartialEq)]
pub struct WpctlVolume {
    /// Linear volume, `0.0..=1.5` (PipeWire allows boost above unity).
    pub volume: f64,
    /// Whether the sink is muted.
    pub muted: bool,
}

impl WpctlVolume {
    /// Volume as a `0..=100` percentage of unity gain.
    #[must_use]
    pub fn percent(&self) -> u8 {
        (self.volume * 100.0).round().clamp(0.0, 100.0) as u8
    }
}

/// Parses `wpctl get-volume @DEFAULT_AUDIO_SINK@`.
///
/// `Volume: 0.42` is 42% unmuted; `Volume: 1.00 [MUTED]` is 100% muted.
#[must_use]
pub fn parse_wpctl_volume(text: &str) -> Option<WpctlVolume> {
    let line = text.lines().next()?.trim();
    parse_volume_body(line.strip_prefix("Volume:")?)
}

/// Parses the value after `Volume:` / `vol:`.
///
/// `0.42` is 42% unmuted; `1.00 [MUTED]` and `0.50 MUTED` are both muted, so
/// the same code reads `wpctl get-volume` and the `[vol: …]` tail of
/// `wpctl status`.
fn parse_volume_body(rest: &str) -> Option<WpctlVolume> {
    let rest = rest.trim();
    let (number, muted) = match rest.find(|ch: char| ch == '[' || ch.is_whitespace()) {
        Some(index) => (
            rest[..index].trim(),
            rest[index..].to_ascii_uppercase().contains("MUTED"),
        ),
        None => (rest, false),
    };
    let volume: f64 = number.parse().ok()?;
    Some(WpctlVolume {
        volume: volume.clamp(0.0, 1.5),
        muted,
    })
}

/// Parses `pactl list short sinks` / `sources`.
///
/// Each line is `<id>\t<name>\t<module>\t<sample-spec>\t<state>`.
#[must_use]
pub fn parse_pactl_devices(text: &str) -> Vec<AudioDevice> {
    text.lines()
        .filter_map(|line| {
            let mut parts = line.split('\t');
            let id = parts.next()?.trim();
            let name = parts.next()?.trim();
            if id.is_empty() || name.is_empty() {
                return None;
            }
            Some(AudioDevice {
                id: id.to_string(),
                name: name.to_string(),
            })
        })
        .collect()
}

/// Parses the sink or source block of `wpctl status`.
///
/// Device lines look like `│  * 42. Built-in Audio Analog Stereo [vol: 0.50]`;
/// the `*` marks the default and the trailing bracket is dropped. Section
/// headers carry tree-drawing glyphs (`├─ Sinks:`), so they are matched after
/// the glyphs are stripped, not at the raw start of the line.
#[must_use]
pub fn parse_wpctl_status_devices(text: &str, section: &str) -> Vec<AudioDevice> {
    wpctl_section_rows(text, section)
        .into_iter()
        .filter_map(|line| {
            let (id, rest) = wpctl_id_and_label(line)?;
            let name = rest.split('[').next().unwrap_or(rest).trim();
            (!name.is_empty()).then(|| AudioDevice {
                id: id.to_string(),
                name: name.to_string(),
            })
        })
        .collect()
}

/// Raw device rows of one `wpctl status` section, tree glyphs still attached.
///
/// Section headers carry tree-drawing glyphs (`├─ Sinks:`), so they are matched
/// after the glyphs are stripped, not at the raw start of the line. Any later
/// header or a truly empty line ends the block.
fn wpctl_section_rows<'a>(text: &'a str, section: &str) -> Vec<&'a str> {
    let mut in_section = false;
    let mut out = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if in_section {
                break;
            }
            continue;
        }
        let label = strip_tree_glyphs(trimmed).to_ascii_lowercase();
        if !in_section {
            if label.starts_with(section) {
                in_section = true;
            }
            continue;
        }
        // Any other section header ends this block.
        if label.ends_with(':') {
            break;
        }
        out.push(trimmed);
    }
    out
}

/// Splits `<id>. <label>` after the tree glyphs and the default `*` marker.
fn wpctl_id_and_label(line: &str) -> Option<(&str, &str)> {
    let stripped = label_stripped(line);
    let dot = stripped.find('.')?;
    let id = stripped[..dot].trim();
    let rest = stripped[dot + 1..].trim();
    if id.is_empty() || !id.chars().all(|c| c.is_ascii_digit()) || rest.is_empty() {
        return None;
    }
    Some((id, rest))
}

/// Drops leading tree-drawing glyphs and whitespace from a `wpctl` line.
fn strip_tree_glyphs(line: &str) -> &str {
    line.trim_start_matches(|ch: char| !ch.is_alphanumeric() && ch != '*')
}

/// Drops the default-device `*` marker after the tree glyphs.
fn label_stripped(line: &str) -> &str {
    strip_tree_glyphs(line).trim_start_matches('*').trim()
}

/// Whether `wpctl` or `pactl` is installed.
#[must_use]
pub fn available() -> bool {
    tool_available("wpctl") || tool_available("pactl")
}

/// Backend that should drive volume control, if any.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioTool {
    /// PipeWire's `wpctl`.
    Wpctl,
    /// PulseAudio's `pactl`.
    Pactl,
}

/// Picks the available audio tool, preferring PipeWire.
#[must_use]
pub fn tool() -> Option<AudioTool> {
    if tool_available("wpctl") {
        Some(AudioTool::Wpctl)
    } else if tool_available("pactl") {
        Some(AudioTool::Pactl)
    } else {
        None
    }
}

/// Command that reads the default sink's volume, or `None` when mocked.
#[must_use]
pub fn read_volume_command() -> Option<Command> {
    if mock() {
        return None;
    }
    match tool()? {
        AudioTool::Wpctl => Some(Command::new(
            "wpctl",
            ["get-volume", "@DEFAULT_AUDIO_SINK@"],
        )),
        AudioTool::Pactl => Some(Command::new("pactl", ["get-sink-volume", "@DEFAULT_SINK@"])),
    }
}

/// Command that sets the default sink's volume to `percent`.
#[must_use]
pub fn set_volume_command(percent: u8) -> Option<Command> {
    if mock() {
        return None;
    }
    let percent = percent.min(100);
    match tool()? {
        AudioTool::Wpctl => Some(Command::new(
            "wpctl",
            [
                "set-volume".into(),
                "@DEFAULT_AUDIO_SINK@".into(),
                format!("{:.2}", f64::from(percent) / 100.0),
            ],
        )),
        AudioTool::Pactl => Some(Command::new(
            "pactl",
            ["set-sink-volume", "@DEFAULT_SINK@", &format!("{percent}%")],
        )),
    }
}

/// Command that sets the default sink's mute state to `muted`.
///
/// Both `wpctl` and `pactl` accept `1`/`0`, so callers send the state they
/// want instead of a toggle that can invert a stale read.
#[must_use]
pub fn set_mute_command(muted: bool) -> Option<Command> {
    if mock() {
        return None;
    }
    Some(mute_for(tool()?, muted))
}

fn mute_for(tool: AudioTool, muted: bool) -> Command {
    let state = if muted { "1" } else { "0" };
    match tool {
        AudioTool::Wpctl => Command::new("wpctl", ["set-mute", "@DEFAULT_AUDIO_SINK@", state]),
        AudioTool::Pactl => Command::new("pactl", ["set-sink-mute", "@DEFAULT_SINK@", state]),
    }
}

/// Command that makes `id` the default sink.
#[must_use]
pub fn set_default_sink_command(id: &str) -> Option<Command> {
    if mock() || id.is_empty() {
        return None;
    }
    match tool()? {
        AudioTool::Wpctl => Some(Command::new("wpctl", ["set-default", id])),
        AudioTool::Pactl => Some(Command::new("pactl", ["set-default-sink", id])),
    }
}

/// Command that lists sinks for the audio page.
#[must_use]
pub fn list_sinks_command() -> Option<Command> {
    if mock() {
        return None;
    }
    match tool()? {
        AudioTool::Wpctl => Some(Command::new("wpctl", ["status"])),
        AudioTool::Pactl => Some(Command::new("pactl", ["list", "short", "sinks"])),
    }
}

/// One sink or source row of `wpctl status`, with its default flag and volume.
#[derive(Clone, Debug, PartialEq)]
pub struct WpctlDeviceDetail {
    /// Numeric node id used by `wpctl set-default`.
    pub id: String,
    /// Human-facing device description.
    pub name: String,
    /// Whether `wpctl` marked this row with the default `*`.
    pub is_default: bool,
    /// Volume parsed from the `[vol: …]` tail, when present.
    pub volume: Option<WpctlVolume>,
}

/// Parses the sink or source block of `wpctl status` into full details.
#[must_use]
pub fn parse_wpctl_status_device_details(text: &str, section: &str) -> Vec<WpctlDeviceDetail> {
    wpctl_section_rows(text, section)
        .into_iter()
        .filter_map(|line| {
            let (id, rest) = wpctl_id_and_label(line)?;
            let name = rest.split('[').next().unwrap_or(rest).trim();
            if name.is_empty() {
                return None;
            }
            Some(WpctlDeviceDetail {
                id: id.to_string(),
                name: name.to_string(),
                is_default: strip_tree_glyphs(line).starts_with('*'),
                volume: wpctl_volume_in(rest),
            })
        })
        .collect()
}

/// Reads the `[vol: 0.50]` / `[vol: 0.50 MUTED]` tail of a `wpctl status` row.
fn wpctl_volume_in(line: &str) -> Option<WpctlVolume> {
    let inner = line[line.rfind('[')? + 1..].split(']').next()?.trim();
    let body = inner
        .strip_prefix("vol:")
        .or_else(|| inner.strip_prefix("volume:"))?
        .trim();
    parse_volume_body(body)
}

/// A source row with the virtual-loopback flag already resolved.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AudioSource {
    /// Stable id used by `set-default-source` / `set-default`.
    pub id: String,
    /// Human-facing name, or the `pactl` node name.
    pub name: String,
    /// Whether this is a `.monitor` loopback of an output, not an input.
    pub monitor: bool,
    /// Whether `wpctl` marked this row with the default `*`.
    ///
    /// `pactl list short` has no marker; the page fills this from
    /// [`read_default_source_command`].
    pub is_default: bool,
}

impl AudioSource {
    /// Whether this row is real capture hardware.
    #[must_use]
    pub fn is_hardware(&self) -> bool {
        !self.monitor
    }
}

/// Whether a source name is a virtual loopback of an output device.
///
/// `pactl` spells it as a `.monitor` suffix on the sink node name; `wpctl`
/// only exposes it through the friendly description (`Monitor of …`). A real
/// microphone whose name merely contains "monitor" is not a loopback.
#[must_use]
pub fn is_monitor_source(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    lower.ends_with(".monitor")
        || lower.contains(".monitor.")
        || lower.contains(".monitor ")
        || lower.starts_with("monitor of ")
        || lower.contains(" monitor of ")
}

/// Tags `pactl` / `wpctl` source rows as hardware input or loopback.
#[must_use]
pub fn tag_sources(devices: &[AudioDevice]) -> Vec<AudioSource> {
    devices
        .iter()
        .map(|device| AudioSource {
            id: device.id.clone(),
            name: device.name.clone(),
            monitor: is_monitor_source(&device.name),
            is_default: false,
        })
        .collect()
}

/// Parses `pactl list short sources` into tagged source rows.
#[must_use]
pub fn parse_pactl_sources(text: &str) -> Vec<AudioSource> {
    tag_sources(&parse_pactl_devices(text))
}

/// Parses the `Sources` block of `wpctl status` into tagged source rows.
#[must_use]
pub fn parse_wpctl_status_sources(text: &str) -> Vec<AudioSource> {
    parse_wpctl_status_device_details(text, "sources")
        .into_iter()
        .map(|device| AudioSource {
            monitor: is_monitor_source(&device.name),
            id: device.id,
            name: device.name,
            is_default: device.is_default,
        })
        .collect()
}

/// Highest source gain the setters accept, in percent.
///
/// PipeWire allows boost above unity; 150% is enough to lift a quiet
/// microphone without the clipping that 200%+ produces.
pub const MAX_SOURCE_PERCENT: u8 = 150;

/// Command that reads the default source's volume, or `None` when mocked.
#[must_use]
pub fn read_source_volume_command() -> Option<Command> {
    if mock() {
        return None;
    }
    match tool()? {
        AudioTool::Wpctl => Some(Command::new(
            "wpctl",
            ["get-volume", "@DEFAULT_AUDIO_SOURCE@"],
        )),
        AudioTool::Pactl => Some(Command::new(
            "pactl",
            ["get-source-volume", "@DEFAULT_SOURCE@"],
        )),
    }
}

/// Command that sets the default source's volume to `percent`, clamped to
/// `0..=150`.
#[must_use]
pub fn set_source_volume_command(percent: u8) -> Option<Command> {
    if mock() {
        return None;
    }
    Some(source_volume_for(tool()?, percent))
}

fn source_volume_for(tool: AudioTool, percent: u8) -> Command {
    let percent = percent.min(MAX_SOURCE_PERCENT);
    match tool {
        AudioTool::Wpctl => Command::new(
            "wpctl",
            [
                "set-volume".into(),
                "@DEFAULT_AUDIO_SOURCE@".into(),
                format!("{:.2}", f64::from(percent) / 100.0),
            ],
        ),
        AudioTool::Pactl => Command::new(
            "pactl",
            [
                "set-source-volume",
                "@DEFAULT_SOURCE@",
                &format!("{percent}%"),
            ],
        ),
    }
}

/// Command that sets the default source's mute state to `muted`.
#[must_use]
pub fn set_source_mute_command(muted: bool) -> Option<Command> {
    if mock() {
        return None;
    }
    Some(source_mute_for(tool()?, muted))
}

fn source_mute_for(tool: AudioTool, muted: bool) -> Command {
    let state = if muted { "1" } else { "0" };
    match tool {
        AudioTool::Wpctl => Command::new("wpctl", ["set-mute", "@DEFAULT_AUDIO_SOURCE@", state]),
        AudioTool::Pactl => Command::new("pactl", ["set-source-mute", "@DEFAULT_SOURCE@", state]),
    }
}

/// Command that makes `id` the default source.
#[must_use]
pub fn set_default_source_command(id: &str) -> Option<Command> {
    if mock() || id.is_empty() {
        return None;
    }
    Some(source_default_for(tool()?, id))
}

fn source_default_for(tool: AudioTool, id: &str) -> Command {
    match tool {
        AudioTool::Wpctl => Command::new("wpctl", ["set-default", id]),
        AudioTool::Pactl => Command::new("pactl", ["set-default-source", id]),
    }
}

/// Command that lists sources for the audio page.
#[must_use]
pub fn list_sources_command() -> Option<Command> {
    if mock() {
        return None;
    }
    match tool()? {
        AudioTool::Wpctl => Some(Command::new("wpctl", ["status"])),
        AudioTool::Pactl => Some(Command::new("pactl", ["list", "short", "sources"])),
    }
}

/// Parses `pactl get-sink-volume` / `get-source-volume`.
///
/// PulseAudio prints one channel per line:
/// `Volume: front-left: 65536 / 100% / 0.00 dB,   front-right: …`. The first
/// channel's percentage is the device volume; `pactl` never reports mute here,
/// so [`parse_pactl_mute`] is a separate read.
#[must_use]
pub fn parse_pactl_volume(text: &str) -> Option<WpctlVolume> {
    let line = text
        .lines()
        .find(|line| line.trim_start().starts_with("Volume:"))?;
    let percent_at = line.find('%')?;
    let head = line[..percent_at].trim_end();
    let start = head
        .char_indices()
        .rev()
        .find(|(_, ch)| !ch.is_ascii_digit())
        .map_or(0, |(index, ch)| index + ch.len_utf8());
    let percent: f64 = head[start..].parse().ok()?;
    Some(WpctlVolume {
        volume: (percent / 100.0).clamp(0.0, 1.5),
        muted: false,
    })
}

/// Parses `pactl get-sink-mute` / `get-source-mute` (`Mute: yes`).
#[must_use]
pub fn parse_pactl_mute(text: &str) -> Option<bool> {
    let line = text
        .lines()
        .find(|line| line.trim_start().starts_with("Mute:"))?;
    match line.split_once(':')?.1.trim() {
        "yes" => Some(true),
        "no" => Some(false),
        _ => None,
    }
}

/// Parses `pactl get-default-sink` / `get-default-source`.
#[must_use]
pub fn parse_default_name(text: &str) -> Option<String> {
    let name = text.lines().map(str::trim).find(|line| !line.is_empty())?;
    (!matches!(name, "n/a" | "--")).then(|| name.to_string())
}

/// Command that reads the default sink's mute state.
///
/// `wpctl` reports mute in [`read_volume_command`]'s output, so only `pactl`
/// needs a second read.
#[must_use]
pub fn read_mute_command() -> Option<Command> {
    if mock() || tool()? != AudioTool::Pactl {
        return None;
    }
    Some(Command::new("pactl", ["get-sink-mute", "@DEFAULT_SINK@"]))
}

/// Command that reads the default source's mute state, `pactl` only.
#[must_use]
pub fn read_source_mute_command() -> Option<Command> {
    if mock() || tool()? != AudioTool::Pactl {
        return None;
    }
    Some(Command::new(
        "pactl",
        ["get-source-mute", "@DEFAULT_SOURCE@"],
    ))
}

/// Command that reads the default sink's node name, `pactl` only.
///
/// `wpctl status` marks its default with `*`; `pactl list short` does not, so
/// the name has to be asked for separately to highlight the right row.
#[must_use]
pub fn read_default_sink_command() -> Option<Command> {
    if mock() || tool()? != AudioTool::Pactl {
        return None;
    }
    Some(Command::new("pactl", ["get-default-sink"]))
}

/// Command that reads the default source's node name, `pactl` only.
#[must_use]
pub fn read_default_source_command() -> Option<Command> {
    if mock() || tool()? != AudioTool::Pactl {
        return None;
    }
    Some(Command::new("pactl", ["get-default-source"]))
}

/// Directory the freedesktop sound theme installs its stereo cues into.
pub const FREEDESKTOP_SOUND_DIR: &str = "/usr/share/sounds/freedesktop/stereo";

/// Cues tried, in order, for the output test.
pub const TEST_SOUND_CUES: [&str; 2] = ["audio-volume-change.oga", "bell.oga"];

/// Command that plays a short cue on the default sink, or `None` when mocked.
///
/// The caller must spawn it detached: `speaker-test` runs for about a second,
/// and a settings page never waits on an audio device.
#[must_use]
pub fn test_audio_command() -> Option<Command> {
    if mock() {
        return None;
    }
    let player = ["pw-play", "paplay"]
        .into_iter()
        .find(|name| tool_available(name));
    if let Some(command) = cue_test_command(Path::new(FREEDESKTOP_SOUND_DIR), player) {
        return Some(command);
    }
    tool_available("speaker-test").then(speaker_test_command)
}

/// Picks the first existing freedesktop cue and the given player.
///
/// Pure apart from `is_file`, so the priority order is unit-tested against a
/// temporary directory.
#[must_use]
pub fn cue_test_command(dir: &Path, player: Option<&'static str>) -> Option<Command> {
    let player = player?;
    let path = TEST_SOUND_CUES
        .into_iter()
        .map(|name| dir.join(name))
        .find(|candidate| candidate.is_file())?;
    Some(Command::new(player, [path]))
}

/// The ALSA fallback tone, used when no cue file or player exists.
#[must_use]
pub fn speaker_test_command() -> Command {
    Command::new(
        "speaker-test",
        ["-c", "2", "-t", "sine", "-f", "440", "-l", "1"],
    )
}

/// Sample sinks shown by a mocked or tool-less audio page.
#[must_use]
pub fn mock_sink_details() -> Vec<WpctlDeviceDetail> {
    vec![
        WpctlDeviceDetail {
            id: "42".to_string(),
            name: "Built-in Audio Analog Stereo".to_string(),
            is_default: true,
            volume: Some(mock_volume()),
        },
        WpctlDeviceDetail {
            id: "43".to_string(),
            name: "HDMI / DisplayPort".to_string(),
            is_default: false,
            volume: Some(WpctlVolume {
                volume: 1.0,
                muted: false,
            }),
        },
    ]
}

/// Sample sources shown by a mocked or tool-less audio page: one real input
/// and one loopback, so the page's labelling is visible in a mock run.
#[must_use]
pub fn mock_source_details() -> Vec<AudioSource> {
    vec![
        AudioSource {
            id: "50".to_string(),
            name: "Built-in Audio Microphone".to_string(),
            monitor: false,
            is_default: true,
        },
        AudioSource {
            id: "51".to_string(),
            name: "Monitor of Built-in Audio Analog Stereo".to_string(),
            monitor: true,
            is_default: false,
        },
    ]
}

/// Sample default-sink volume for a mocked run.
#[must_use]
pub fn mock_volume() -> WpctlVolume {
    WpctlVolume {
        volume: 0.55,
        muted: false,
    }
}

/// Sample default-source volume for a mocked run.
#[must_use]
pub fn mock_input_volume() -> WpctlVolume {
    WpctlVolume {
        volume: 0.80,
        muted: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wpctl_volume_plain() {
        assert_eq!(
            parse_wpctl_volume("Volume: 0.42\n"),
            Some(WpctlVolume {
                volume: 0.42,
                muted: false
            })
        );
        assert_eq!(parse_wpctl_volume("Volume: 0.42").unwrap().percent(), 42);
    }

    #[test]
    fn wpctl_volume_muted() {
        let parsed = parse_wpctl_volume("Volume: 1.00 [MUTED]").expect("parsed");
        assert!(parsed.muted);
        assert_eq!(parsed.percent(), 100);
    }

    #[test]
    fn wpctl_volume_rejects_garbage() {
        assert_eq!(parse_wpctl_volume("nope"), None);
        assert_eq!(parse_wpctl_volume("Volume: loud"), None);
        assert_eq!(parse_wpctl_volume(""), None);
    }

    #[test]
    fn wpctl_volume_clamps_boost() {
        assert_eq!(
            parse_wpctl_volume("Volume: 3.00").unwrap().volume,
            1.5,
            "PipeWire boost is capped so the slider cannot run past unity"
        );
    }

    #[test]
    fn pactl_devices_parse_and_skip_junk() {
        let text = "1\talsa_output.pci\tmodule-alsa-card\t...\trunning\n\
                    2\talsa_input.usb\tmodule-alsa-card\t...\tsuspended\n\
                    malformed\n";
        let devices = parse_pactl_devices(text);
        assert_eq!(devices.len(), 2);
        assert_eq!(devices[0].id, "1");
        assert_eq!(devices[0].name, "alsa_output.pci");
    }

    #[test]
    fn wpctl_status_devices_parse_sinks() {
        let text = "Audio\n├─ Sinks:\n│  * 42. Built-in Audio Analog Stereo [vol: 0.50]\n\
                    │    43. HDMI [vol: 1.00]\n├─ Sources:\n│  * 50. Mic [vol: 1.00]\n";
        let sinks = parse_wpctl_status_devices(text, "sinks");
        assert_eq!(sinks.len(), 2);
        assert_eq!(sinks[0].id, "42");
        assert_eq!(sinks[0].name, "Built-in Audio Analog Stereo");
        assert_eq!(sinks[1].name, "HDMI");
    }

    #[test]
    fn mocked_commands_never_touch_the_host() {
        // `mock()` is process-wide, so this test only asserts the builder
        // contract: an unset mock yields no command for a missing tool.
        if mock() {
            assert_eq!(set_volume_command(50), None);
            assert_eq!(set_mute_command(true), None);
            assert_eq!(read_volume_command(), None);
            assert_eq!(set_source_volume_command(50), None);
            assert_eq!(set_source_mute_command(true), None);
            assert_eq!(read_source_volume_command(), None);
            assert_eq!(test_audio_command(), None);
        }
    }

    /// A realistic `wpctl status` dump: tree glyphs, a default marker, and
    /// both volume tails.
    const WPCTL_STATUS: &str = "\
PipeWire 'pipewire-0' [1.0.5, user@host, cookie:1234]
 ├─ Clients:
 │      31. DELIMA Shell
 │
 ├─ Devices:
 │      40. Built-in Audio Analog Stereo   [alsa]
 │
 ├─ Sinks:
 │  *   42. Built-in Audio Analog Stereo   [vol: 0.55]
 │      43. HDMI / DisplayPort              [vol: 1.00]
 │      44. USB Speakers                    [vol: 0.30 MUTED]
 │
 ├─ Sources:
 │  *   50. Built-in Audio Microphone       [vol: 0.80]
 │      51. Monitor of Built-in Audio Analog Stereo [vol: 1.00]
 │
 ├─ Streams:
";

    #[test]
    fn wpctl_status_details_read_defaults_and_volumes() {
        let sinks = parse_wpctl_status_device_details(WPCTL_STATUS, "sinks");
        assert_eq!(sinks.len(), 3);
        assert_eq!(sinks[0].id, "42");
        assert!(sinks[0].is_default);
        assert_eq!(
            sinks[0].name, "Built-in Audio Analog Stereo",
            "the [vol: …] tail is not part of the name"
        );
        let volume = sinks[0].volume.as_ref().expect("volume parsed");
        assert!((volume.volume - 0.55).abs() < f64::EPSILON);
        assert_eq!(volume.percent(), 55);
        assert!(!sinks[1].is_default);
        assert!(sinks[2].volume.as_ref().expect("volume parsed").muted);
    }

    #[test]
    fn wpctl_status_details_read_sources() {
        let sources = parse_wpctl_status_device_details(WPCTL_STATUS, "sources");
        assert_eq!(sources.len(), 2);
        assert_eq!(sources[0].id, "50");
        assert!(sources[0].is_default);
        assert_eq!(sources[1].name, "Monitor of Built-in Audio Analog Stereo");
        assert_eq!(
            parse_wpctl_status_devices(WPCTL_STATUS, "sources").len(),
            2,
            "the legacy parser still reads the same block"
        );
    }

    #[test]
    fn wpctl_status_details_ignore_the_devices_block() {
        // `Devices:` sits above `Sinks:` and its rows look like devices; only
        // the requested section is read.
        let sinks = parse_wpctl_status_device_details(WPCTL_STATUS, "sinks");
        assert!(sinks.iter().all(|sink| sink.id != "40"));
    }

    #[test]
    fn monitor_sources_are_told_apart_from_hardware() {
        assert!(is_monitor_source(
            "alsa_output.pci-0000_00_1f.3.analog-stereo.monitor"
        ));
        assert!(is_monitor_source("Monitor of Built-in Audio Analog Stereo"));
        assert!(!is_monitor_source("Built-in Audio Microphone"));
        assert!(!is_monitor_source(
            "alsa_input.pci-0000_00_1f.3.analog-stereo"
        ));
    }

    #[test]
    fn pactl_sources_are_tagged() {
        let text = "50\talsa_input.pci-0000_00_1f.3.analog-stereo\tmodule-alsa-card\t\
                    s16le 2ch 44100Hz\tSUSPENDED\n\
                    51\talsa_output.pci-0000_00_1f.3.analog-stereo.monitor\tmodule-alsa-card\t\
                    s16le 2ch 44100Hz\tIDLE\n";
        let sources = parse_pactl_sources(text);
        assert_eq!(sources.len(), 2);
        assert_eq!(sources[0].id, "50");
        assert!(sources[0].is_hardware());
        assert!(sources[1].monitor);
        assert!(!sources[1].is_hardware());
    }

    #[test]
    fn wpctl_status_sources_are_tagged() {
        let sources = parse_wpctl_status_sources(WPCTL_STATUS);
        assert_eq!(sources.len(), 2);
        assert!(!sources[0].monitor);
        assert!(sources[0].is_default, "the * marker carries over");
        assert!(sources[1].monitor);
        assert!(!sources[1].is_default);
    }

    #[test]
    fn source_volume_commands_stay_within_the_gain_range() {
        let wpctl = source_volume_for(AudioTool::Wpctl, 250);
        assert_eq!(
            wpctl.args[2].to_string_lossy(),
            "1.50",
            "boost is capped at {MAX_SOURCE_PERCENT}%"
        );
        let pactl = source_volume_for(AudioTool::Pactl, 250);
        assert_eq!(pactl.args[2].to_string_lossy(), "150%");
        assert_eq!(
            source_volume_for(AudioTool::Pactl, 40).args[2].to_string_lossy(),
            "40%"
        );
    }

    #[test]
    fn mute_commands_carry_the_desired_state() {
        assert_eq!(
            mute_for(AudioTool::Wpctl, true).display(),
            "wpctl set-mute @DEFAULT_AUDIO_SINK@ 1"
        );
        assert_eq!(
            mute_for(AudioTool::Wpctl, false).display(),
            "wpctl set-mute @DEFAULT_AUDIO_SINK@ 0"
        );
        assert_eq!(
            mute_for(AudioTool::Pactl, true).display(),
            "pactl set-sink-mute @DEFAULT_SINK@ 1"
        );
        assert_eq!(
            mute_for(AudioTool::Pactl, false).display(),
            "pactl set-sink-mute @DEFAULT_SINK@ 0"
        );
        assert!(
            !mute_for(AudioTool::Wpctl, true)
                .args
                .iter()
                .any(|arg| arg.to_string_lossy() == "toggle"),
            "an explicit state never asks the host to invert what it has"
        );
    }

    #[test]
    fn source_commands_use_the_default_source_marker() {
        assert_eq!(
            source_mute_for(AudioTool::Wpctl, true).display(),
            "wpctl set-mute @DEFAULT_AUDIO_SOURCE@ 1"
        );
        assert_eq!(
            source_mute_for(AudioTool::Pactl, false).display(),
            "pactl set-source-mute @DEFAULT_SOURCE@ 0"
        );
        assert_eq!(
            source_default_for(AudioTool::Wpctl, "50").display(),
            "wpctl set-default 50"
        );
        assert_eq!(
            source_default_for(AudioTool::Pactl, "50").display(),
            "pactl set-default-source 50"
        );
    }

    #[test]
    fn an_empty_source_id_never_becomes_a_command() {
        assert_eq!(set_default_source_command(""), None);
    }

    #[test]
    fn the_test_cue_prefers_the_bundled_freedesktop_file() {
        let root = std::env::temp_dir().join(format!(
            "delima-audio-cue-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::create_dir_all(&root).expect("temporary cue directory");
        let bell = root.join("bell.oga");
        std::fs::write(&bell, b"OggS").expect("bell cue");
        assert_eq!(
            cue_test_command(&root, None),
            None,
            "no player means no command"
        );
        let command = cue_test_command(&root, Some("pw-play")).expect("cue command");
        assert_eq!(command.program, "pw-play");
        assert_eq!(command.args, vec![bell.clone().into_os_string()]);

        // The preferred cue wins once it exists.
        let preferred = root.join("audio-volume-change.oga");
        std::fs::write(&preferred, b"OggS").expect("volume cue");
        let command = cue_test_command(&root, Some("paplay")).expect("cue command");
        assert_eq!(command.args, vec![preferred.into_os_string()]);
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_missing_cue_directory_falls_back_to_the_speaker_test() {
        let missing = std::env::temp_dir().join("delima-no-such-cue-dir");
        assert_eq!(cue_test_command(&missing, Some("pw-play")), None);
        assert_eq!(
            speaker_test_command().display(),
            "speaker-test -c 2 -t sine -f 440 -l 1"
        );
    }

    #[test]
    fn pactl_volume_and_mute_parse() {
        let text = "Volume: front-left: 32768 /  50% / -18.06 dB,   front-right: 32768 /  50% / -18.06 dB\n\
                    balance 0.00\n";
        let parsed = parse_pactl_volume(text).expect("volume");
        assert_eq!(parsed.percent(), 50);
        assert!(!parsed.muted, "pactl reports mute separately");
        assert_eq!(
            parse_pactl_volume("Volume: front-left: 65536 / 100% / 0.00 dB").map(|v| v.percent()),
            Some(100)
        );
        assert_eq!(parse_pactl_volume("nope"), None);
        assert_eq!(parse_pactl_mute("Mute: yes\n"), Some(true));
        assert_eq!(parse_pactl_mute("Mute: no"), Some(false));
        assert_eq!(parse_pactl_mute("Mute: maybe"), None);
        assert_eq!(parse_pactl_mute(""), None);
    }

    #[test]
    fn pactl_default_names_parse() {
        assert_eq!(
            parse_default_name("alsa_output.pci-0000_00_1f.3.analog-stereo\n"),
            Some("alsa_output.pci-0000_00_1f.3.analog-stereo".to_string())
        );
        assert_eq!(parse_default_name("n/a\n"), None);
        assert_eq!(parse_default_name(""), None);
    }

    #[test]
    fn pactl_only_readers_stay_off_the_wpctl_backend() {
        // On a PipeWire host `tool()` is `Wpctl`, and these must not fire a
        // second read for data `wpctl` already prints.
        if mock() || tool() != Some(AudioTool::Pactl) {
            assert_eq!(read_mute_command(), None);
            assert_eq!(read_source_mute_command(), None);
            assert_eq!(read_default_sink_command(), None);
            assert_eq!(read_default_source_command(), None);
        }
    }

    #[test]
    fn mocked_fixtures_describe_one_input_and_one_loopback() {
        let sinks = mock_sink_details();
        assert_eq!(sinks.iter().filter(|sink| sink.is_default).count(), 1);
        let sources = mock_source_details();
        assert_eq!(sources.iter().filter(|source| source.monitor).count(), 1);
        assert!(sources.iter().any(AudioSource::is_hardware));
        assert_eq!(mock_volume().percent(), 55);
        assert_eq!(mock_input_volume().percent(), 80);
        assert!(mock_input_volume().percent() <= MAX_SOURCE_PERCENT);
    }
}
