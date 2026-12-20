//! Audio adapter: reads the default sink and applies volume/mute changes.
//!
//! All parsing and command building is in [`delima_system::audio`]; this module
//! only decides *when* to talk to the host.

use std::cell::RefCell;
use std::rc::Rc;

use super::{LastValue, run_command, run_quiet};
use crate::quick_state::{AudioDeviceRow, QuickState};
use delima_system::audio;

/// Reads the host volume and pushes it into the shared state.
///
/// A host with no `wpctl`/`pactl`, or a mocked run, leaves the state alone: the
/// UI then keeps whatever value it already shows instead of pretending the
/// system answered.
pub fn refresh(quick: &QuickState) {
    let Some(command) = audio::read_volume_command() else {
        return;
    };
    let quick = quick.clone();
    run_command(&command, move |result| {
        let Ok(text) = result else {
            return;
        };
        let Some(volume) = audio::parse_wpctl_volume(&text) else {
            return;
        };
        // Adopt the host value without echoing it straight back as a write.
        quick.adopt_host_volume(f64::from(volume.percent()));
        quick.adopt_host_mute(volume.muted);
    });
}

/// Writes `percent` to the host when it differs from the last write.
pub fn set_volume(last: &LastValue<u8>, percent: u8) {
    if !last.take_change(percent) {
        return;
    }
    if let Some(command) = audio::set_volume_command(percent) {
        run_quiet(&command);
    }
}

/// Toggles the host mute state.
pub fn toggle_mute() {
    if let Some(command) = audio::toggle_mute_command() {
        run_quiet(&command);
    }
}

/// Toggles the default source (microphone) mute state.
pub fn toggle_source_mute() {
    if let Some(command) = audio::toggle_source_mute_command() {
        run_quiet(&command);
    }
}

/// Makes `id` the default sink.
pub fn set_default_sink(id: &str) {
    if let Some(command) = audio::set_default_sink_command(id) {
        run_quiet(&command);
    }
}

/// Makes `id` the default input source.
pub fn set_default_source(id: &str) {
    if let Some(command) = audio::set_default_source_command(id) {
        run_quiet(&command);
    }
}

/// Parses output sinks into tray rows plus the default index when known.
#[must_use]
pub fn parse_sink_rows(using_wpctl: bool, text: &str) -> (Vec<AudioDeviceRow>, Option<usize>) {
    if using_wpctl {
        let details = audio::parse_wpctl_status_device_details(text, "sinks");
        let default_idx = details.iter().position(|device| device.is_default);
        let rows = details
            .into_iter()
            .map(|device| AudioDeviceRow {
                id: device.id,
                name: device.name,
            })
            .collect();
        return (rows, default_idx);
    }
    let rows = audio::parse_pactl_devices(text)
        .into_iter()
        .map(|device| AudioDeviceRow {
            id: device.id,
            name: device.name,
        })
        .collect();
    (rows, None)
}

/// Parses input sources into tray rows plus the default index when known.
///
/// Filters out virtual `.monitor` loopbacks when real capture hardware exists.
#[must_use]
pub fn parse_source_rows(using_wpctl: bool, text: &str) -> (Vec<AudioDeviceRow>, Option<usize>) {
    let sources = if using_wpctl {
        audio::parse_wpctl_status_sources(text)
    } else {
        audio::parse_pactl_sources(text)
    };
    let has_hardware = sources.iter().any(audio::AudioSource::is_hardware);
    let filtered: Vec<audio::AudioSource> = if has_hardware {
        sources
            .into_iter()
            .filter(audio::AudioSource::is_hardware)
            .collect()
    } else {
        sources
    };
    let default_idx = filtered.iter().position(|source| source.is_default);
    let rows = filtered
        .into_iter()
        .map(|source| AudioDeviceRow {
            id: source.id,
            name: source.name,
        })
        .collect();
    (rows, default_idx)
}

/// Lists the host's sinks and input sources and pushes them into [`QuickState`].
///
/// `wpctl status` carries both `Sinks` and `Sources` with friendly descriptions
/// and default markers; `pactl` runs `list short sinks` and `list short sources`.
pub fn refresh_devices(quick: &QuickState) {
    let sinks_cmd = audio::list_sinks_command();
    let sources_cmd = audio::list_sources_command();
    if sinks_cmd.is_none() && sources_cmd.is_none() {
        return;
    }
    let using_wpctl = audio::tool() == Some(audio::AudioTool::Wpctl);
    if using_wpctl {
        let Some(command) = sinks_cmd.or(sources_cmd) else {
            return;
        };
        let quick = quick.clone();
        run_command(&command, move |result| {
            let Ok(text) = result else {
                return;
            };
            let (sinks, default_sink) = parse_sink_rows(true, &text);
            let (sources, default_source) = parse_source_rows(true, &text);
            if sinks.is_empty() && sources.is_empty() {
                return;
            }
            quick.set_audio_devices(sinks, sources);
            if let Some(idx) = default_sink {
                quick.set_audio_output(idx);
            }
            if let Some(idx) = default_source {
                quick.set_audio_input(idx);
            }
        });
        return;
    }

    let state: Rc<RefCell<(Vec<AudioDeviceRow>, Vec<AudioDeviceRow>)>> =
        Rc::new(RefCell::new((quick.audio_outputs(), quick.audio_inputs())));
    if let Some(command) = sinks_cmd {
        let quick = quick.clone();
        let state = state.clone();
        run_command(&command, move |result| {
            let Ok(text) = result else {
                return;
            };
            let (sinks, default_sink) = parse_sink_rows(false, &text);
            if sinks.is_empty() {
                return;
            }
            let sources = {
                let mut pair = state.borrow_mut();
                pair.0 = sinks.clone();
                pair.1.clone()
            };
            quick.set_audio_devices(sinks, sources);
            if let Some(idx) = default_sink {
                quick.set_audio_output(idx);
            }
        });
    }
    if let Some(command) = sources_cmd {
        let quick = quick.clone();
        run_command(&command, move |result| {
            let Ok(text) = result else {
                return;
            };
            let (sources, default_source) = parse_source_rows(false, &text);
            if sources.is_empty() {
                return;
            }
            let sinks = {
                let mut pair = state.borrow_mut();
                pair.1 = sources.clone();
                pair.0.clone()
            };
            quick.set_audio_devices(sinks, sources);
            if let Some(idx) = default_source {
                quick.set_audio_input(idx);
            }
        });
    }
}

/// Whether the host can report and change volume.
#[must_use]
pub fn available() -> bool {
    !super::mock_backends() && audio::available()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_volume_tracker_dedupes_repeated_slider_values() {
        let last = LastValue::new();
        assert!(last.take_change(40));
        assert!(!last.take_change(40));
        assert!(last.take_change(41));
    }

    #[test]
    fn a_mocked_run_never_reports_availability() {
        if super::super::mock_backends() {
            assert!(!available());
        }
    }

    #[test]
    fn wpctl_status_populates_both_sinks_and_real_input_sources() {
        let status = "\
Audio
 ├─ Sinks:
 │      42. Built-in Audio Analog Stereo [vol: 0.55]
 │  *   43. HDMI / DisplayPort [vol: 1.00]
 │
 ├─ Sources:
 │  *   50. Built-in Audio Microphone [vol: 0.80]
 │      51. Monitor of Built-in Audio Analog Stereo [vol: 1.00]
 │      52. USB Headset Mic [vol: 0.90]
";
        let (sinks, default_sink) = parse_sink_rows(true, status);
        assert_eq!(sinks.len(), 2);
        assert_eq!(default_sink, Some(1));
        assert_eq!(sinks[1].name, "HDMI / DisplayPort");

        let (sources, default_source) = parse_source_rows(true, status);
        assert_eq!(
            sources.len(),
            2,
            "monitor loopback is omitted when real mics exist"
        );
        assert_eq!(default_source, Some(0));
        assert_eq!(sources[0].id, "50");
        assert_eq!(sources[0].name, "Built-in Audio Microphone");
        assert_eq!(sources[1].name, "USB Headset Mic");
    }

    #[test]
    fn pactl_sources_omit_monitors_when_hardware_inputs_exist() {
        let pactl = "\
1\talsa_output.pci.analog-stereo.monitor\tPipeWire\ts32le\tIDLE
2\talsa_input.usb-Headset.mono-fallback\tPipeWire\ts16le\tRUNNING
";
        let (sources, default_source) = parse_source_rows(false, pactl);
        assert_eq!(default_source, None);
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].id, "2");
        assert_eq!(sources[0].name, "alsa_input.usb-Headset.mono-fallback");
    }
}
