//! Audio page: output and input devices, volume, mute and the output test.
//!
//! Every host read and write goes through [`delima_system::audio`]; this module
//! only decides when to run a command and how to show its result. Commands run
//! through GLib subprocesses on the main loop, so a slow or absent audio server
//! never freezes the window, and a mocked or tool-less host falls back to the
//! static fixtures instead of an empty page.

use std::cell::Cell;
use std::rc::Rc;

use delima_system::audio::{
    self, AudioSource, AudioTool, WpctlDeviceDetail, parse_default_name, parse_pactl_devices,
    parse_pactl_mute, parse_pactl_sources, parse_pactl_volume, parse_wpctl_status_device_details,
    parse_wpctl_status_sources, parse_wpctl_volume,
};
use gtk::prelude::*;
use gtk::{Align, Box as GtkBox, Button, Orientation, Scale};
use tupai::{TupaiCard, TupaiSwitch, style};

use crate::ui::{card, heading, label, padded, row};

/// Output slider range: unity is the top of the safe range for a speaker.
const OUTPUT_MAX: f64 = 100.0;
/// Microphone slider range: PipeWire allows boost above unity for a quiet mic.
///
/// Mirrors [`audio::MAX_SOURCE_PERCENT`], which a unit test pins, so the
/// slider and the clamp can never drift apart.
const INPUT_MAX: f64 = 150.0;
/// Slider step, so a key press moves one percent.
const VOLUME_STEP: f64 = 1.0;

/// Builds the Audio page.
pub(crate) fn build() -> GtkBox {
    let page = padded();
    heading(
        &page,
        "Output and input devices, volume, mute and a short test cue.",
    );

    let backend = Backend::detect();
    let output = OutputCard::new(&backend);
    let input = InputCard::new(&backend);
    page.append(banner(&backend).widget());
    page.append(output.card.widget());
    page.append(input.card.widget());

    let refresh = Button::with_label("Refresh");
    refresh.add_css_class(style::SECONDARY);
    refresh.set_halign(Align::Start);
    refresh.set_tooltip_text(Some(
        "Re-read devices, volume and mute from the audio server",
    ));
    {
        let output = output.clone();
        let input = input.clone();
        refresh.connect_clicked(move |_| {
            output.refresh();
            input.refresh();
        });
    }
    page.append(&refresh);
    output.refresh();
    input.refresh();
    page
}

/// What this host can actually do, decided once when the page is built.
#[derive(Clone, Debug, Eq, PartialEq)]
enum Backend {
    /// `wpctl` is installed and the host is not mocked.
    Live(AudioTool),
    /// Mocked, or neither `wpctl` nor `pactl` is installed.
    Fixture(&'static str),
}

impl Backend {
    /// Probes the host once.
    fn detect() -> Self {
        match audio::tool() {
            Some(tool) if !delima_system::mock() => Self::Live(tool),
            _ if delima_system::mock() => {
                Self::Fixture("Mocked run: no audio command is sent to the host.")
            }
            _ => Self::Fixture(
                "Neither wpctl nor pactl is installed, so this page shows sample devices.",
            ),
        }
    }

    /// Whether writes may reach the host.
    fn live(&self) -> bool {
        matches!(self, Self::Live(_))
    }

    /// Backend name for the banner.
    fn label(&self) -> &'static str {
        match self {
            Self::Live(AudioTool::Wpctl) => "PipeWire (wpctl)",
            Self::Live(AudioTool::Pactl) => "PulseAudio (pactl)",
            Self::Fixture(_) => "Sample data",
        }
    }

    /// Why the page is read-only, when it is.
    fn reason(&self) -> Option<&'static str> {
        match self {
            Self::Fixture(reason) => Some(reason),
            Self::Live(_) => None,
        }
    }
}

/// The quiet banner naming the backend, or the fallback reason.
///
/// Hidden while a live audio server is healthy so the real controls start at
/// the top; shown as a notice whenever the page is mocked or has no backend.
fn banner(backend: &Backend) -> TupaiCard {
    let card = card("Audio Backend", None);
    card.add(&label(
        &format!("Controlling audio through {}.", backend.label()),
        Some("tupai-caption"),
    ));
    if let Some(reason) = backend.reason() {
        card.add(&label(reason, Some("tupai-caption")));
    }
    card.widget().set_visible(!backend.live());
    card
}

/// Output card: default sink, volume, mute and the test cue.
#[derive(Clone)]
struct OutputCard {
    card: TupaiCard,
    backend: Backend,
    devices: GtkBox,
    volume: Scale,
    mute: TupaiSwitch,
    status: gtk::Label,
    /// Set while a host read writes into the widgets, so the write-back
    /// handlers ignore the echo instead of sending it straight back.
    syncing: Rc<Cell<bool>>,
    /// Last percentage the user asked for; a host read only overrides it when
    /// it differs from what we already show.
    applied: Rc<Cell<Option<u8>>>,
}

impl OutputCard {
    /// Builds the card for `backend`.
    fn new(backend: &Backend) -> Self {
        let card = card(
            "Output",
            Some("Default speaker or headphone device, its volume and its mute state."),
        );
        let devices = GtkBox::new(Orientation::Vertical, 4);
        card.add(&devices);

        let volume = Scale::with_range(Orientation::Horizontal, 0.0, OUTPUT_MAX, VOLUME_STEP);
        volume.set_draw_value(true);
        volume.set_value_pos(gtk::PositionType::Right);
        volume.set_hexpand(true);
        volume.add_css_class("tupai-usage");
        volume.update_property(&[gtk::accessible::Property::Label("Output volume")]);
        card.add(&label("Output Volume", Some("tupai-caption")));
        card.add(&volume);

        let mute_line = row(8);
        mute_line.set_halign(Align::Fill);
        let mute_title = label("Mute", None);
        mute_title.set_wrap(false);
        mute_title.set_hexpand(true);
        mute_line.append(&mute_title);
        let mute = TupaiSwitch::new();
        mute_line.append(mute.widget());
        card.add(&mute_line);

        let test_line = row(8);
        let test = Button::with_label("Test Output");
        test.add_css_class(style::SECONDARY);
        test.set_tooltip_text(Some("Play a short system cue on the default output device"));
        test_line.append(&test);
        card.add(&test_line);

        let status = label("", Some("tupai-caption"));
        card.add(&status);

        let page = Self {
            card,
            backend: backend.clone(),
            devices,
            volume,
            mute,
            status,
            syncing: Rc::new(Cell::new(false)),
            applied: Rc::new(Cell::new(None)),
        };
        page.connect_volume();
        page.connect_mute();
        page.connect_test(&test);
        if !page.backend.live() {
            // Nothing on this card can reach a host, so nothing on it accepts
            // input; the banner above the cards says why.
            page.volume.set_sensitive(false);
            page.mute.widget().set_sensitive(false);
            page.devices.set_sensitive(false);
            test.set_sensitive(false);
        }
        page
    }

    /// Slider → host, skipping the echo from a host read.
    fn connect_volume(&self) {
        let syncing = Rc::clone(&self.syncing);
        let applied = Rc::clone(&self.applied);
        let status = self.status.clone();
        let backend = self.backend.clone();
        let page = self.clone();
        let mute = self.mute.clone();
        self.volume.connect_value_changed(move |scale| {
            if syncing.get() || !backend.live() {
                return;
            }
            let percent = scale.value().round().clamp(0.0, OUTPUT_MAX) as u8;
            // A host read sets both the slider and `applied`; the echo it
            // raises is therefore a no-op instead of a write back.
            if applied.replace(Some(percent)) == Some(percent) {
                return;
            }
            match audio::set_volume_command(percent) {
                Some(command) => {
                    let status = status.clone();
                    let page = page.clone();
                    let mute = mute.clone();
                    let applied = applied.clone();
                    gtk::glib::spawn_future_local(async move {
                        match run_quiet(command).await {
                            Ok(()) => {
                                let suffix = if mute.is_active() {
                                    " (still muted)"
                                } else {
                                    ""
                                };
                                status.set_label(&format!(
                                    "Output volume set to {percent}%{suffix}."
                                ));
                                // Only the latest slider value may adopt a
                                // read; an earlier completion must not yank
                                // the slider back while a drag is in flight.
                                if applied.get() == Some(percent) {
                                    page.refresh_volume().await;
                                }
                            }
                            Err(message) => {
                                status.set_label(&format!("Could not set volume: {message}"));
                                page.refresh_volume().await;
                            }
                        }
                    });
                }
                None => status.set_label("The audio server is not reachable from this session."),
            }
        });
    }

    /// Switch → explicit host mute state, then a read-back.
    fn connect_mute(&self) {
        let syncing = Rc::clone(&self.syncing);
        let status = self.status.clone();
        let backend = self.backend.clone();
        let page = self.clone();
        self.mute.connect_toggled(move |muted| {
            if syncing.get() || !backend.live() {
                return;
            }
            let Some(command) = audio::set_mute_command(muted) else {
                status.set_label("Mute needs a running PipeWire or PulseAudio session.");
                return;
            };
            let status = status.clone();
            let page = page.clone();
            gtk::glib::spawn_future_local(async move {
                match run_quiet(command).await {
                    Ok(()) => status.set_label(if muted {
                        "Output muted."
                    } else {
                        "Output unmuted."
                    }),
                    Err(message) => status.set_label(&format!("Could not change mute: {message}")),
                }
                // The device is the only truth, including after a failure.
                page.refresh_volume().await;
            });
        });
    }

    /// Test button → short cue on the default sink.
    fn connect_test(&self, test: &Button) {
        let status = self.status.clone();
        let backend = self.backend.clone();
        test.connect_clicked(move |_| {
            if !backend.live() {
                status.set_label("The test cue needs a live audio session.");
                return;
            }
            let Some(command) = audio::test_audio_command() else {
                status.set_label(
                    "No cue file or player is installed, so there is nothing to play on this \
                     machine.",
                );
                return;
            };
            status.set_label("Playing a test cue on the default output…");
            let status = status.clone();
            gtk::glib::spawn_future_local(async move {
                match run_quiet(command).await {
                    Ok(()) => status.set_label("Test cue played on the default output."),
                    Err(message) => status.set_label(&format!("The test cue failed: {message}")),
                }
            });
        });
    }

    /// Re-reads the sinks, the default volume and the mute flag.
    ///
    /// The reads run as GLib subprocess futures, so building the page never
    /// waits on the audio server.
    fn refresh(&self) {
        let tool = match &self.backend {
            Backend::Fixture(_) => {
                self.render(&audio::mock_sink_details(), None);
                self.adopt_volume(audio::mock_volume().percent());
                self.adopt_mute(false);
                return;
            }
            Backend::Live(tool) => *tool,
        };
        // Both backends list sinks with the same command builder; the parser
        // below is what differs.
        let Some(command) = audio::list_sinks_command() else {
            self.status
                .set_label("The audio server did not answer; keeping the last readout.");
            return;
        };
        let page = self.clone();
        gtk::glib::spawn_future_local(async move {
            let text = match run_capture(command).await {
                Ok(text) => text,
                Err(message) => {
                    page.status
                        .set_label(&format!("Could not list outputs: {message}"));
                    return;
                }
            };
            match tool {
                AudioTool::Wpctl => {
                    page.render(&parse_wpctl_status_device_details(&text, "sinks"), None)
                }
                AudioTool::Pactl => {
                    let default = match audio::read_default_sink_command() {
                        Some(command) => run_capture(command)
                            .await
                            .ok()
                            .and_then(|text| parse_default_name(&text)),
                        None => None,
                    };
                    page.render(
                        &pactl_sink_details(&text, default.as_deref()),
                        default.as_deref(),
                    );
                }
            }
            page.refresh_volume().await;
        });
    }

    /// Replaces the device rows.
    fn render(&self, sinks: &[WpctlDeviceDetail], default_name: Option<&str>) {
        clear(&self.devices);
        if sinks.is_empty() {
            self.devices
                .append(&label("No output device reported.", Some("tupai-caption")));
            return;
        }
        let selected = sinks
            .iter()
            .position(|sink| default_name.map_or(sink.is_default, |name| sink.name == name));
        // A radio group, like the power-profile selector: the marker is the
        // widget's own dot, so the active row is visible without a `*` prefix
        // and a click is the obvious way to change the default.
        let radios: Vec<(String, String, gtk::CheckButton)> = sinks
            .iter()
            .map(|sink| {
                (
                    sink.id.clone(),
                    sink.name.clone(),
                    gtk::CheckButton::with_label(&sink.name),
                )
            })
            .collect();
        for (_, _, radio) in &radios[1..] {
            radio.set_group(Some(&radios[0].2));
        }
        let page = self.clone();
        for (index, (id, name, radio)) in radios.into_iter().enumerate() {
            radio.set_halign(Align::Start);
            radio.update_property(&[gtk::accessible::Property::Label(&format!(
                "Use {name} as the output device"
            ))]);
            radio.set_active(
                selected == Some(index) || (selected.is_none() && sinks[index].is_default),
            );
            let status = self.status.clone();
            let page = page.clone();
            radio.connect_toggled(move |radio| {
                if !radio.is_active() {
                    return;
                }
                let Some(command) = audio::set_default_sink_command(&id) else {
                    status.set_label("Changing the default output needs a live audio session.");
                    return;
                };
                let status = status.clone();
                let page = page.clone();
                let name = name.clone();
                gtk::glib::spawn_future_local(async move {
                    match run_quiet(command).await {
                        Ok(()) => {
                            status.set_label(&format!("Default output is now “{name}”."));
                            // Re-read instead of repainting the rows by hand:
                            // the host is the only truth about which sink is
                            // the default after a switch.
                            page.refresh();
                        }
                        Err(message) => {
                            status.set_label(&format!("Could not switch output: {message}"));
                            // A failed switch may still have moved the
                            // default; show the device the host actually uses.
                            page.refresh();
                        }
                    }
                });
            });
            self.devices.append(&radio);
        }
    }

    /// Reads the default sink volume and mute, then adopts them without a
    /// write-back.
    async fn refresh_volume(&self) {
        let Backend::Live(tool) = self.backend else {
            return;
        };
        let volume = match audio::read_volume_command() {
            Some(command) => run_capture(command).await.ok().and_then(|text| {
                if tool == AudioTool::Wpctl {
                    parse_wpctl_volume(&text)
                } else {
                    parse_pactl_volume(&text)
                }
            }),
            None => None,
        };
        let muted = match (tool, volume.as_ref()) {
            (AudioTool::Wpctl, Some(volume)) => Some(volume.muted),
            _ => match audio::read_mute_command() {
                Some(command) => run_capture(command)
                    .await
                    .ok()
                    .and_then(|text| parse_pactl_mute(&text)),
                None => None,
            },
        };
        if let Some(volume) = volume {
            self.adopt_volume(volume.percent());
        }
        if let Some(muted) = muted {
            self.adopt_mute(muted);
        }
    }

    /// Writes a host volume into the slider without echoing it back.
    fn adopt_volume(&self, percent: u8) {
        self.syncing.set(true);
        self.volume.set_value(f64::from(percent));
        self.applied.set(Some(percent));
        self.syncing.set(false);
    }

    /// Writes a host mute state into the switch without echoing it back.
    fn adopt_mute(&self, muted: bool) {
        self.syncing.set(true);
        self.mute.set_active(muted);
        self.syncing.set(false);
    }
}

/// Input card: microphone sources, gain and mute.
#[derive(Clone)]
struct InputCard {
    card: TupaiCard,
    backend: Backend,
    devices: GtkBox,
    volume: Scale,
    mute: TupaiSwitch,
    status: gtk::Label,
    syncing: Rc<Cell<bool>>,
    applied: Rc<Cell<Option<u8>>>,
}

impl InputCard {
    /// Builds the card for `backend`.
    fn new(backend: &Backend) -> Self {
        let card = card(
            "Input (Microphone)",
            Some(
                "Capture devices. `.monitor` rows are virtual loopbacks of an output device, not \
                 a microphone.",
            ),
        );
        let devices = GtkBox::new(Orientation::Vertical, 4);
        card.add(&devices);

        let volume = Scale::with_range(Orientation::Horizontal, 0.0, INPUT_MAX, VOLUME_STEP);
        volume.set_draw_value(true);
        volume.set_value_pos(gtk::PositionType::Right);
        volume.set_hexpand(true);
        volume.add_css_class("tupai-usage");
        volume.update_property(&[gtk::accessible::Property::Label("Microphone volume")]);
        card.add(&label("Mic Volume / Gain", Some("tupai-caption")));
        card.add(&volume);

        let mute_line = row(8);
        mute_line.set_halign(Align::Fill);
        let mute_title = label("Mic Mute", None);
        mute_title.set_wrap(false);
        mute_title.set_hexpand(true);
        mute_line.append(&mute_title);
        let mute = TupaiSwitch::new();
        mute_line.append(mute.widget());
        card.add(&mute_line);

        let status = label("", Some("tupai-caption"));
        card.add(&status);

        let page = Self {
            card,
            backend: backend.clone(),
            devices,
            volume,
            mute,
            status,
            syncing: Rc::new(Cell::new(false)),
            applied: Rc::new(Cell::new(None)),
        };
        page.connect_volume();
        page.connect_mute();
        if !page.backend.live() {
            page.volume.set_sensitive(false);
            page.mute.widget().set_sensitive(false);
            page.devices.set_sensitive(false);
        }
        page
    }

    /// Slider → host source volume.
    fn connect_volume(&self) {
        let syncing = Rc::clone(&self.syncing);
        let applied = Rc::clone(&self.applied);
        let status = self.status.clone();
        let backend = self.backend.clone();
        let page = self.clone();
        let mute = self.mute.clone();
        self.volume.connect_value_changed(move |scale| {
            if syncing.get() || !backend.live() {
                return;
            }
            let percent = scale.value().round().clamp(0.0, INPUT_MAX) as u8;
            if applied.replace(Some(percent)) == Some(percent) {
                return;
            }
            match audio::set_source_volume_command(percent) {
                Some(command) => {
                    let status = status.clone();
                    let page = page.clone();
                    let mute = mute.clone();
                    let applied = applied.clone();
                    gtk::glib::spawn_future_local(async move {
                        match run_quiet(command).await {
                            Ok(()) => {
                                let suffix = if mute.is_active() {
                                    " (still muted)"
                                } else {
                                    ""
                                };
                                status.set_label(&format!(
                                    "Microphone volume set to {percent}%{suffix}."
                                ));
                                if applied.get() == Some(percent) {
                                    page.refresh_volume().await;
                                }
                            }
                            Err(message) => {
                                status.set_label(&format!("Could not set mic volume: {message}"));
                                page.refresh_volume().await;
                            }
                        }
                    });
                }
                None => status.set_label("The audio server is not reachable from this session."),
            }
        });
    }

    /// Switch → explicit host source mute state, then a read-back.
    fn connect_mute(&self) {
        let syncing = Rc::clone(&self.syncing);
        let status = self.status.clone();
        let backend = self.backend.clone();
        let page = self.clone();
        self.mute.connect_toggled(move |muted| {
            if syncing.get() || !backend.live() {
                return;
            }
            let Some(command) = audio::set_source_mute_command(muted) else {
                status.set_label("Mic mute needs a running PipeWire or PulseAudio session.");
                return;
            };
            let status = status.clone();
            let page = page.clone();
            gtk::glib::spawn_future_local(async move {
                match run_quiet(command).await {
                    Ok(()) => status.set_label(if muted {
                        "Microphone muted."
                    } else {
                        "Microphone unmuted."
                    }),
                    Err(message) => {
                        status.set_label(&format!("Could not change mic mute: {message}"))
                    }
                }
                page.refresh_volume().await;
            });
        });
    }

    /// Re-reads the sources and the default source volume/mute.
    fn refresh(&self) {
        let tool = match &self.backend {
            Backend::Fixture(_) => {
                self.render(&audio::mock_source_details(), None);
                self.adopt_volume(audio::mock_input_volume().percent());
                self.adopt_mute(false);
                return;
            }
            Backend::Live(tool) => *tool,
        };
        let Some(command) = audio::list_sources_command() else {
            self.status
                .set_label("The audio server did not answer; keeping the last readout.");
            return;
        };
        let page = self.clone();
        gtk::glib::spawn_future_local(async move {
            let text = match run_capture(command).await {
                Ok(text) => text,
                Err(message) => {
                    page.status
                        .set_label(&format!("Could not list inputs: {message}"));
                    return;
                }
            };
            match tool {
                AudioTool::Wpctl => page.render(&parse_wpctl_status_sources(&text), None),
                AudioTool::Pactl => {
                    let default = match audio::read_default_source_command() {
                        Some(command) => run_capture(command)
                            .await
                            .ok()
                            .and_then(|text| parse_default_name(&text)),
                        None => None,
                    };
                    page.render(
                        &pactl_source_rows(&text, default.as_deref()),
                        default.as_deref(),
                    );
                }
            }
            page.refresh_volume().await;
        });
    }

    /// Replaces the source rows, labelling loopbacks honestly.
    fn render(&self, sources: &[AudioSource], default_name: Option<&str>) {
        clear(&self.devices);
        if sources.is_empty() {
            self.devices
                .append(&label("No input device reported.", Some("tupai-caption")));
            return;
        }
        // Real hardware first: a loopback is never the microphone a person
        // wants, so it sorts below every real input. The label carries the
        // honest tag, because a `.monitor` row looks like any other device.
        let mut ordered: Vec<(usize, &AudioSource)> = sources.iter().enumerate().collect();
        ordered.sort_by_key(|(_, source)| source.monitor);
        let selected = sources
            .iter()
            .position(|source| default_name.map_or(source.is_default, |name| source.name == name));
        let radios: Vec<(usize, String, String, gtk::CheckButton)> = ordered
            .into_iter()
            .map(|(index, source)| {
                let suffix = if source.monitor { " · loopback" } else { "" };
                (
                    index,
                    source.id.clone(),
                    source.name.clone(),
                    gtk::CheckButton::with_label(&format!("{}{suffix}", source.name)),
                )
            })
            .collect();
        for (_, _, _, radio) in &radios[1..] {
            radio.set_group(Some(&radios[0].3));
        }
        let page = self.clone();
        for (index, (source_index, id, name, radio)) in radios.into_iter().enumerate() {
            radio.set_halign(Align::Start);
            radio.update_property(&[gtk::accessible::Property::Label(&format!(
                "Use {name} as the input device"
            ))]);
            radio.set_active(
                selected == Some(source_index)
                    || (selected.is_none() && sources[source_index].is_default),
            );
            let status = self.status.clone();
            let page = page.clone();
            radio.connect_toggled(move |radio| {
                if !radio.is_active() {
                    return;
                }
                let Some(command) = audio::set_default_source_command(&id) else {
                    status.set_label("Changing the default input needs a live audio session.");
                    return;
                };
                let status = status.clone();
                let page = page.clone();
                let name = name.clone();
                gtk::glib::spawn_future_local(async move {
                    match run_quiet(command).await {
                        Ok(()) => {
                            status.set_label(&format!("Default input is now “{name}”."));
                            page.refresh();
                        }
                        Err(message) => {
                            status.set_label(&format!("Could not switch input: {message}"));
                            page.refresh();
                        }
                    }
                });
            });
            self.devices.append(&radio);
            let _ = index;
        }
    }

    /// Reads the default source volume and mute.
    async fn refresh_volume(&self) {
        let Backend::Live(tool) = self.backend else {
            return;
        };
        let volume = match audio::read_source_volume_command() {
            Some(command) => run_capture(command).await.ok().and_then(|text| {
                if tool == AudioTool::Wpctl {
                    parse_wpctl_volume(&text)
                } else {
                    parse_pactl_volume(&text)
                }
            }),
            None => None,
        };
        let muted = match (tool, volume.as_ref()) {
            (AudioTool::Wpctl, Some(volume)) => Some(volume.muted),
            _ => match audio::read_source_mute_command() {
                Some(command) => run_capture(command)
                    .await
                    .ok()
                    .and_then(|text| parse_pactl_mute(&text)),
                None => None,
            },
        };
        if let Some(volume) = volume {
            self.adopt_volume(volume.percent().min(audio::MAX_SOURCE_PERCENT));
        }
        if let Some(muted) = muted {
            self.adopt_mute(muted);
        }
    }

    /// Writes a host volume into the slider without echoing it back.
    fn adopt_volume(&self, percent: u8) {
        self.syncing.set(true);
        self.volume.set_value(f64::from(percent));
        self.applied.set(Some(percent));
        self.syncing.set(false);
    }

    /// Writes a host mute state into the switch without echoing it back.
    fn adopt_mute(&self, muted: bool) {
        self.syncing.set(true);
        self.mute.set_active(muted);
        self.syncing.set(false);
    }
}

/// Turns `pactl list short sinks` into the same rows `wpctl` produces.
fn pactl_sink_details(text: &str, default: Option<&str>) -> Vec<WpctlDeviceDetail> {
    parse_pactl_devices(text)
        .into_iter()
        .map(|device| WpctlDeviceDetail {
            is_default: default == Some(device.name.as_str()),
            id: device.id,
            name: device.name,
            volume: None,
        })
        .collect()
}

/// Turns `pactl list short sources` into tagged source rows.
fn pactl_source_rows(text: &str, default: Option<&str>) -> Vec<AudioSource> {
    parse_pactl_sources(text)
        .into_iter()
        .map(|source| AudioSource {
            is_default: default == Some(source.name.as_str()),
            ..source
        })
        .collect()
}

/// Removes every child of `container`.
fn clear(container: &GtkBox) {
    while let Some(child) = container.first_child() {
        container.remove(&child);
    }
}

/// Runs `command` and resolves with its stdout.
///
/// GLib spawns the child and reports completion through the main loop, so the
/// page paints while the audio server answers.
async fn run_capture(command: delima_system::Command) -> Result<String, String> {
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
        return Err(failure_text(
            &label,
            subprocess.exit_status(),
            stderr.as_deref(),
        ));
    }
    Ok(stdout.map(String::from).unwrap_or_default())
}

/// The text a failed audio command reports: its own stderr, or its exit code.
fn failure_text(label: &str, status: i32, stderr: Option<&str>) -> String {
    match stderr.map(str::trim).filter(|text| !text.is_empty()) {
        Some(message) => message.to_string(),
        None => format!("{label} exited with status {status}"),
    }
}

/// Runs `command` off the UI thread and resolves with its outcome.
///
/// GLib spawns the child and reports completion through the main loop, so the
/// window keeps painting while the audio server answers.
async fn run_quiet(command: delima_system::Command) -> Result<(), String> {
    use gtk::gio;

    let mut argv: Vec<std::ffi::OsString> = vec![command.program.into()];
    argv.extend(command.args.iter().cloned());
    let borrowed: Vec<&std::ffi::OsStr> = argv.iter().map(std::ffi::OsString::as_os_str).collect();
    let flags = gio::SubprocessFlags::STDOUT_PIPE | gio::SubprocessFlags::STDERR_PIPE;
    let label = command.display();
    let subprocess = gio::Subprocess::newv(&borrowed, flags)
        .map_err(|error| format!("could not run {label}: {error}"))?;
    let (_, stderr) = subprocess
        .communicate_utf8_future(None)
        .await
        .map_err(|error| format!("{label} failed: {error}"))?;
    if subprocess.exit_status() == 0 {
        return Ok(());
    }
    let message = stderr
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| format!("{label} exited with status {}", subprocess.exit_status()));
    Err(message)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every text a widget subtree shows, in tree order.
    fn texts(widget: &gtk::Widget) -> Vec<String> {
        let mut out = Vec::new();
        collect_texts(widget, &mut out);
        out
    }

    fn collect_texts(widget: &gtk::Widget, out: &mut Vec<String>) {
        if let Some(label) = widget.downcast_ref::<gtk::Label>() {
            out.push(label.label().to_string());
        }
        if let Some(button) = widget.downcast_ref::<Button>() {
            if let Some(text) = button.label() {
                out.push(text.to_string());
            }
        }
        let mut child = widget.first_child();
        while let Some(current) = child {
            collect_texts(&current, out);
            child = current.next_sibling();
        }
    }

    /// A fixture backend, so a test never depends on the host's audio server.
    fn fixture() -> Backend {
        Backend::Fixture("Mocked run: no audio command is sent to the host.")
    }

    #[gtk::test]
    fn the_fixture_page_renders_outputs_inputs_and_the_loopback_label() {
        let output = OutputCard::new(&fixture());
        let input = InputCard::new(&fixture());
        output.refresh();
        input.refresh();

        let shown = texts(output.card.widget().upcast_ref());
        assert!(
            shown
                .iter()
                .any(|text| text.contains("Built-in Audio Analog Stereo")),
            "output row missing: {shown:?}"
        );
        assert!(
            shown.iter().any(|text| text.contains("HDMI / DisplayPort")),
            "second output missing: {shown:?}"
        );
        assert!(shown.iter().any(|text| text == "Test Output"));
        // The active sink is the checked radio, and the volume came from the
        // fixture rather than from a host read.
        assert_eq!(output.volume.value(), 55.0);

        let shown = texts(input.card.widget().upcast_ref());
        assert!(
            shown
                .iter()
                .any(|text| text.contains("Built-in Audio Microphone")),
            "input row missing: {shown:?}"
        );
        assert!(
            shown.iter().any(|text| text.contains("loopback")),
            "the .monitor row must be labelled honestly: {shown:?}"
        );
        assert!(shown.iter().any(|text| text == "Mic Volume / Gain"));
        assert_eq!(input.volume.value(), 80.0);
        assert!(
            input.volume.is_sensitive() == false,
            "a fixture host is read-only"
        );
    }

    #[gtk::test]
    fn a_fixture_refresh_never_writes_back_to_the_slider() {
        // The echo guard: adopting a host value must not look like a user
        // edit, or the page would send a volume write for its own read.
        let output = OutputCard::new(&fixture());
        output.refresh();
        assert_eq!(output.applied.get(), Some(55));
        assert_eq!(output.volume.value(), 55.0);
        output.adopt_volume(20);
        assert_eq!(output.applied.get(), Some(20));
    }

    #[test]
    fn pactl_sinks_mark_the_reported_default() {
        let text = "1\talsa_output.pci-0000_00_1f.3.analog-stereo\tmodule-alsa-card\ts16le\tRUNNING\n\
                    2\talsa_output.pci-0000_01_00.1.hdmi-stereo\tmodule-alsa-card\ts16le\tSUSPENDED\n";
        let sinks = pactl_sink_details(text, Some("alsa_output.pci-0000_01_00.1.hdmi-stereo"));
        assert_eq!(sinks.len(), 2);
        assert!(!sinks[0].is_default);
        assert!(sinks[1].is_default);
        assert_eq!(sinks[1].id, "2");
    }

    #[test]
    fn pactl_sources_carry_the_loopback_flag_and_default() {
        let text = "50\talsa_input.pci-0000_00_1f.3.analog-stereo\tmodule-alsa-card\ts16le\tIDLE\n\
                    51\talsa_output.pci-0000_00_1f.3.analog-stereo.monitor\tmodule-alsa-card\ts16le\tIDLE\n";
        let sources = pactl_source_rows(text, Some("alsa_input.pci-0000_00_1f.3.analog-stereo"));
        assert_eq!(sources.len(), 2);
        assert!(sources[0].is_default);
        assert!(!sources[0].monitor);
        assert!(sources[1].monitor);
        assert!(!sources[1].is_default);
    }

    #[test]
    fn the_slider_range_matches_the_system_clamp() {
        assert_eq!(INPUT_MAX, f64::from(audio::MAX_SOURCE_PERCENT));
        assert_eq!(OUTPUT_MAX, 100.0);
    }

    #[test]
    fn the_backend_reports_a_reason_only_when_it_cannot_write() {
        let live = Backend::Live(AudioTool::Wpctl);
        assert!(live.live());
        assert_eq!(live.reason(), None);
        assert_eq!(live.label(), "PipeWire (wpctl)");
        let fixture = Backend::Fixture("mocked");
        assert!(!fixture.live());
        assert_eq!(fixture.reason(), Some("mocked"));
    }

    #[gtk::test]
    fn the_backend_banner_hides_when_live_and_shows_the_fallback_reason() {
        let live = banner(&Backend::Live(AudioTool::Wpctl));
        assert!(!live.widget().is_visible());

        let fallback = banner(&fixture());
        assert!(fallback.widget().is_visible());
        let shown = texts(fallback.widget().upcast_ref());
        assert!(
            shown.iter().any(|text| text.contains("Sample data")),
            "fallback banner missing backend label: {shown:?}"
        );
        assert!(
            shown
                .iter()
                .any(|text| text.contains("Mocked run: no audio command")),
            "fallback banner missing reason: {shown:?}"
        );
    }

    #[test]
    fn a_failure_reports_stderr_and_falls_back_to_the_exit_code() {
        assert_eq!(
            failure_text("wpctl status", 1, Some("  No such device \n")),
            "No such device"
        );
        assert_eq!(
            failure_text("wpctl status", 1, Some("   ")),
            "wpctl status exited with status 1"
        );
        assert_eq!(
            failure_text("wpctl status", 1, None),
            "wpctl status exited with status 1"
        );
    }
}
