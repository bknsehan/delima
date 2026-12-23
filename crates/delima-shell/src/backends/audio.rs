//! Audio adapter: reads the default sink and applies volume/mute changes.
//!
//! All parsing and command building is in [`delima_system::audio`]; this module
//! only decides *when* to talk to the host.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use super::{Command, LastValue, run_command};
use crate::quick_state::{AudioDeviceRow, QuickState};
use delima_system::audio::{self, AppMixer, AudioTool};

thread_local! {
    /// Monotonic token for `pactl list sink-inputs` reads so a slow response
    /// cannot overwrite rows from a newer read.
    static APPS_REFRESH_SEQ: Cell<u64> = const { Cell::new(0) };
    /// Per-application serialized mute queue so rapid clicks never race
    /// unordered subprocesses.
    static APP_MUTE_QUEUE: RefCell<HashMap<String, AppMuteState>> = RefCell::new(HashMap::new());
}

#[derive(Default)]
struct AppMuteState {
    in_flight: bool,
    pending: Option<bool>,
}

/// Reads the default sink's volume and mute and adopts both into `quick`.
///
/// `wpctl get-volume` reports mute in the same line; `pactl get-sink-volume`
/// never does, so PulseAudio needs a second read. A failed read leaves the
/// last known value alone instead of inventing "unmuted".
pub fn refresh(quick: &QuickState, volume: &Rc<LastValue<u8>>, mute: &Rc<LastValue<bool>>) {
    match audio::tool() {
        Some(AudioTool::Wpctl) => {
            let Some(command) = audio::read_volume_command() else {
                return;
            };
            let quick = quick.clone();
            let volume = volume.clone();
            let mute = mute.clone();
            run_command(&command, move |result| {
                let Ok(text) = result else {
                    return;
                };
                let Some(state) = audio::parse_wpctl_volume(&text) else {
                    return;
                };
                adopt(&quick, &volume, &mute, state.percent(), state.muted);
            });
        }
        Some(AudioTool::Pactl) => {
            if let Some(command) = audio::read_volume_command() {
                let quick = quick.clone();
                let volume = volume.clone();
                run_command(&command, move |result| {
                    let Ok(text) = result else {
                        return;
                    };
                    let Some(state) = audio::parse_pactl_volume(&text) else {
                        return;
                    };
                    let percent = state.percent();
                    quick.adopt_host_volume(f64::from(percent));
                    volume.adopt(percent);
                });
            }
            if let Some(command) = audio::read_mute_command() {
                let quick = quick.clone();
                let mute = mute.clone();
                run_command(&command, move |result| {
                    let Ok(text) = result else {
                        return;
                    };
                    let Some(muted) = audio::parse_pactl_mute(&text) else {
                        return;
                    };
                    quick.adopt_host_mute(muted);
                    mute.adopt(muted);
                });
            }
        }
        None => {}
    }
}

/// Adopts one host reading and records it as the baseline for the next write.
fn adopt(
    quick: &QuickState,
    volume: &LastValue<u8>,
    mute: &LastValue<bool>,
    percent: u8,
    muted: bool,
) {
    quick.adopt_host_volume(f64::from(percent));
    quick.adopt_host_mute(muted);
    volume.adopt(percent);
    mute.adopt(muted);
}

/// Writes `percent` to the host when it differs from the last write.
///
/// This never touches mute: both backends keep the mute flag while a muted
/// sink changes level, and the UI mirrors that instead of unmuting by itself.
pub fn set_volume(
    quick: &QuickState,
    last: &Rc<LastValue<u8>>,
    mute: &Rc<LastValue<bool>>,
    percent: u8,
) {
    if !last.take_change(percent) {
        return;
    }
    let Some(command) = audio::set_volume_command(percent) else {
        return;
    };
    let quick = quick.clone();
    let last = last.clone();
    let mute = mute.clone();
    run_command(&command, move |result| {
        if let Err(message) = result {
            eprintln!("delima-shell: audio volume write failed: {message}");
            // The sink did not take the value; show what it actually has.
            refresh(&quick, &last, &mute);
        }
    });
}

/// Sets the default sink's mute state explicitly, then re-reads the host.
///
/// The follow-up read also covers a failed write: the UI snaps back to the
/// device's real state instead of keeping an optimistic value.
pub fn set_mute(
    quick: &QuickState,
    volume: &Rc<LastValue<u8>>,
    mute: &Rc<LastValue<bool>>,
    muted: bool,
) {
    if !mute.take_change(muted) {
        return;
    }
    let Some(command) = audio::set_mute_command(muted) else {
        return;
    };
    let quick = quick.clone();
    let volume = volume.clone();
    let mute = mute.clone();
    run_command(&command, move |result| {
        if let Err(message) = result {
            eprintln!("delima-shell: audio mute write failed: {message}");
        }
        refresh(&quick, &volume, &mute);
    });
}

/// Sets the default source (microphone) mute state explicitly.
///
/// The microphone is a separate sink from the output: this never touches the
/// speaker's mute flag, and the callback receives the host's real state so a
/// failed write cannot desynchronise the mic indicator.
pub fn set_source_mute(muted: bool, on_state: impl FnOnce(bool) + 'static) {
    let Some(command) = audio::set_source_mute_command(muted) else {
        return;
    };
    run_command(&command, move |result| {
        if let Err(message) = result {
            eprintln!("delima-shell: microphone mute write failed: {message}");
        }
        refresh_source_mute(on_state);
    });
}

/// Reads the default source's mute state.
pub fn refresh_source_mute(on_state: impl FnOnce(bool) + 'static) {
    match audio::tool() {
        Some(AudioTool::Wpctl) => {
            let Some(command) = audio::read_source_volume_command() else {
                return;
            };
            run_command(&command, move |result| {
                if let Ok(text) = result
                    && let Some(state) = audio::parse_wpctl_volume(&text)
                {
                    on_state(state.muted);
                }
            });
        }
        Some(AudioTool::Pactl) => {
            let Some(command) = audio::read_source_mute_command() else {
                return;
            };
            run_command(&command, move |result| {
                if let Ok(text) = result
                    && let Some(muted) = audio::parse_pactl_mute(&text)
                {
                    on_state(muted);
                }
            });
        }
        None => {}
    }
}

/// Makes `id` the default sink, then re-reads the device list and its state.
pub fn set_default_sink(
    quick: &QuickState,
    volume: &Rc<LastValue<u8>>,
    mute: &Rc<LastValue<bool>>,
    id: &str,
) {
    let Some(command) = audio::set_default_sink_command(id) else {
        return;
    };
    let quick = quick.clone();
    let volume = volume.clone();
    let mute = mute.clone();
    run_command(&command, move |result| {
        if let Err(message) = result {
            eprintln!("delima-shell: default output write failed: {message}");
        }
        refresh_devices(&quick);
        refresh(&quick, &volume, &mute);
    });
}

/// Makes `id` the default input source, then re-reads the device list.
pub fn set_default_source(quick: &QuickState, id: &str) {
    let Some(command) = audio::set_default_source_command(id) else {
        return;
    };
    let quick = quick.clone();
    run_command(&command, move |result| {
        if let Err(message) = result {
            eprintln!("delima-shell: default input write failed: {message}");
        }
        refresh_devices(&quick);
    });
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

/// Whether per-application playback rows can be listed and controlled.
#[must_use]
pub fn app_streams_available() -> bool {
    !super::mock_backends() && audio::app_streams_available()
}

pub fn cancel_apps_refresh() {
    APPS_REFRESH_SEQ.with(|seq| seq.set(seq.get().wrapping_add(1)));
}

/// Reads every playback stream and replaces the shared application mixer.
///
/// The read is the only truth: a stream that restarted has a new index and an
/// external mixer change shows up here, so the shell never keeps a stale level
/// of its own. An unchanged read keeps the current rows without a notification.
pub fn refresh_apps(quick: &QuickState) {
    let Some(command) = audio::list_app_streams_command() else {
        return;
    };
    let seq = APPS_REFRESH_SEQ.with(|cell| {
        let next = cell.get().wrapping_add(1);
        cell.set(next);
        next
    });
    let quick = quick.clone();
    run_command(&command, move |result| {
        let current = APPS_REFRESH_SEQ.with(Cell::get);
        if seq != current {
            return;
        }
        let Ok(text) = result else {
            return;
        };
        let mut mixer = AppMixer::new();
        mixer.replace_streams(&audio::parse_pactl_streams(&text));
        // Unconditional: `set_app_mixer` deduplicates, and a host that stopped
        // reporting streams must clear the old rows instead of leaving them
        // for applications that no longer play.
        quick.set_app_mixer(mixer);
    });
}

/// Rows the Audio page shows before its first live read.
///
/// Only a mocked run uses the sample applications; a live host (even without
/// `pactl`) never invents fake rows.
#[must_use]
pub fn app_rows(quick: &QuickState) -> Vec<delima_system::audio::AppVolume> {
    let rows = quick.apps();
    if !rows.is_empty() {
        return rows;
    }
    if super::mock_backends() {
        audio::mock_app_streams()
    } else {
        Vec::new()
    }
}

/// Applies a volume change to every stream of one application.
///
/// `ids` comes from the shared mixer at click time, so one app with three
/// streams receives three writes and a restarted stream is already covered by
/// the refreshed id list.
pub fn set_app_volume(
    quick: &QuickState,
    app_name: &str,
    percent: u8,
    on_done: impl FnOnce() + 'static,
) {
    let mixer = quick.app_mixer();
    let Some(row) = mixer.find_ignoring_case(app_name) else {
        on_done();
        return;
    };
    let percent = percent.min(audio::MAX_APP_PERCENT);
    let mut commands: Vec<Command> = Vec::new();
    for id in &row.stream_ids {
        if let Some(command) = audio::set_app_volume_command(id, percent) {
            commands.push(command);
        }
    }
    if commands.is_empty() {
        on_done();
        return;
    }
    // One shared completion slot: an app with several streams writes them
    // concurrently and reports done once, after the last write returns.
    let remaining = Rc::new(Cell::new(commands.len()));
    let done: Rc<RefCell<Option<Box<dyn FnOnce()>>>> =
        Rc::new(RefCell::new(Some(Box::new(on_done))));
    for command in commands {
        let remaining = remaining.clone();
        let done = done.clone();
        run_command(&command, move |result| {
            if let Err(message) = result {
                eprintln!("delima-shell: application volume write failed: {message}");
            }
            remaining.set(remaining.get().saturating_sub(1));
            if remaining.get() == 0
                && let Some(finish) = done.borrow_mut().take()
            {
                finish();
            }
        });
    }
}

/// Sets one application's mute state on every stream it owns.
///
/// Sends the desired `1`/`0` per stream instead of a toggle, matching the
/// master contract, so a stale row cannot invert the application's mute.
/// Writes for the same application are serialized (latest requested state
/// wins), and `on_done` runs after the final queued write finishes.
pub fn set_app_mute(
    quick: &QuickState,
    app_name: &str,
    muted: bool,
    on_done: impl FnOnce() + 'static,
) {
    let key = app_name.to_ascii_lowercase();
    let should_start = APP_MUTE_QUEUE.with(|queue| {
        let mut map = queue.borrow_mut();
        let entry = map.entry(key.clone()).or_default();
        if entry.in_flight {
            entry.pending = Some(muted);
            false
        } else {
            entry.in_flight = true;
            entry.pending = None;
            true
        }
    });
    if !should_start {
        return;
    }
    run_app_mute_step(quick.clone(), key, app_name.to_string(), muted, Rc::new(RefCell::new(Some(Box::new(on_done)))));
}

fn run_app_mute_step(
    quick: QuickState,
    key: String,
    app_name: String,
    muted: bool,
    on_done: Rc<RefCell<Option<Box<dyn FnOnce()>>>>,
) {
    let mixer = quick.app_mixer();
    let commands: Vec<Command> = mixer
        .find_ignoring_case(&app_name)
        .map(|row| {
            row.stream_ids
                .iter()
                .filter_map(|id| audio::set_app_mute_command(id, muted))
                .collect()
        })
        .unwrap_or_default();
    let finish = move || {
        let next = APP_MUTE_QUEUE.with(|queue| {
            let mut map = queue.borrow_mut();
            if let Some(entry) = map.get_mut(&key) {
                if let Some(pending) = entry.pending.take() {
                    return Some(pending);
                }
                map.remove(&key);
            }
            None
        });
        if let Some(next_muted) = next {
            run_app_mute_step(quick, key, app_name, next_muted, on_done);
        } else if let Some(done) = on_done.borrow_mut().take() {
            done();
        }
    };
    if commands.is_empty() {
        finish();
        return;
    }
    let remaining = Rc::new(Cell::new(commands.len()));
    let finish_slot: Rc<RefCell<Option<Box<dyn FnOnce()>>>> =
        Rc::new(RefCell::new(Some(Box::new(finish))));
    for command in commands {
        let remaining = remaining.clone();
        let finish_slot = finish_slot.clone();
        run_command(&command, move |result| {
            if let Err(message) = result {
                eprintln!("delima-shell: application mute write failed: {message}");
            }
            remaining.set(remaining.get().saturating_sub(1));
            if remaining.get() == 0
                && let Some(done) = finish_slot.borrow_mut().take()
            {
                done();
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_streams_are_never_reported_on_a_mocked_host() {
        if super::super::mock_backends() {
            assert!(!app_streams_available());
        }
    }

    #[test]
    fn app_rows_never_invent_mock_rows_on_a_live_host() {
        let quick = QuickState::new();
        let rows = app_rows(&quick);
        if super::super::mock_backends() {
            assert!(!rows.is_empty());
        } else {
            assert!(rows.is_empty());
        }
    }

    #[test]
    fn an_app_row_writes_every_own_stream_and_nothing_else() {
        let streams = [
            audio::AppStream {
                id: "11".to_string(),
                app_name: "Firefox".to_string(),
                media_name: "tab".to_string(),
                percent: 100,
                muted: false,
                corked: false,
            },
            audio::AppStream {
                id: "12".to_string(),
                app_name: "Firefox".to_string(),
                media_name: "tab".to_string(),
                percent: 100,
                muted: false,
                corked: false,
            },
            audio::AppStream {
                id: "13".to_string(),
                app_name: "Prism Player".to_string(),
                media_name: "track".to_string(),
                percent: 80,
                muted: false,
                corked: false,
            },
        ];
        let mixer = audio::group_streams(&streams);
        let firefox = mixer
            .iter()
            .find(|row| row.app_name == "Firefox")
            .expect("row");
        // Every stream of the app, and only those, receives the write.
        assert_eq!(firefox.stream_ids, ["11", "12"]);
        assert!(
            !firefox.stream_ids.contains(&"13".to_string()),
            "a write must never reach another application's stream"
        );
    }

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
