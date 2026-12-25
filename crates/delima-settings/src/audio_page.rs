//! Audio page: output and input devices, volume, mute and the output test.
//!
//! The application mixer subscribes to PipeWire while visible. Devices and
//! the Pulse fallback use asynchronous GLib subprocesses.

mod advanced;

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use delima_system::audio::{
    self, AppMixer, AudioSource, AudioTool, WpctlDeviceDetail, parse_default_name,
    parse_pactl_devices, parse_pactl_mute, parse_pactl_sources, parse_pactl_streams,
    parse_pactl_volume, parse_wpctl_status_device_details, parse_wpctl_status_sources,
    parse_wpctl_volume,
};
use gtk::prelude::*;
use gtk::{Align, Box as GtkBox, Button, Image, Orientation, Scale};
use tupai::{TupaiCard, TupaiSwitch, style};

use crate::ui::{card, heading, label, padded, row};

/// Output slider range: 100% is unity; 101..=150% requires warning confirmation.
const OUTPUT_MAX: f64 = 150.0;
/// Unity output ceiling before over-amplification warning is required.
const OUTPUT_SAFE_MAX: u8 = 100;
/// Microphone slider range capped at unity (`100%`).
///
/// Mirrors [`audio::MAX_SOURCE_PERCENT`], which a unit test pins, so the
/// slider and the clamp can never drift apart.
const INPUT_MAX: f64 = 100.0;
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
    advanced::attach(&input);
    // Native per-app mixing does not require either device command.
    let apps = ApplicationsCard::new(!delima_system::mock());
    page.append(banner(&backend).widget());
    page.append(output.card.widget());
    page.append(apps.card.widget());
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
        let apps = apps.clone();
        refresh.connect_clicked(move |_| {
            output.refresh();
            input.refresh();
            apps.refresh();
        });
    }
    page.append(&refresh);
    output.refresh();
    input.refresh();
    if !apps.live {
        apps.refresh();
    }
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
                "Neither wpctl nor pactl is installed, so the device controls show sample devices.",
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
    overamp: TupaiSwitch,
    status: gtk::Label,
    /// Set while a host read writes into the widgets, so the write-back
    /// handlers ignore the echo instead of sending it straight back.
    syncing: Rc<Cell<bool>>,
    /// Last percentage the user asked for; a host read only overrides it when
    /// it differs from what we already show.
    applied: Rc<Cell<Option<u8>>>,
    /// Whether the user acknowledged the over-amplification warning (>100%).
    overamp_confirmed: Rc<Cell<bool>>,
    /// Guard so a single prompt is shown at a time.
    overamp_dialog_open: Rc<Cell<bool>>,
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

        let volume = Scale::with_range(Orientation::Horizontal, 0.0, f64::from(OUTPUT_SAFE_MAX), VOLUME_STEP);
        volume.set_draw_value(true);
        volume.set_value_pos(gtk::PositionType::Right);
        volume.set_hexpand(true);
        volume.add_css_class("tupai-usage");
        volume.update_property(&[gtk::accessible::Property::Label("Output volume")]);
        card.add(&label("Output Volume", Some("tupai-caption")));
        card.add(&volume);

        let overamp_line = row(8);
        overamp_line.set_halign(Align::Fill);
        let overamp_title = label("Allow amplification above 100% (up to 150%)", None);
        overamp_title.set_wrap(false);
        overamp_title.set_hexpand(true);
        overamp_line.append(&overamp_title);
        let overamp = TupaiSwitch::new();
        overamp_line.append(overamp.widget());
        card.add(&overamp_line);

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
            overamp,
            status,
            syncing: Rc::new(Cell::new(false)),
            applied: Rc::new(Cell::new(None)),
            overamp_confirmed: Rc::new(Cell::new(false)),
            overamp_dialog_open: Rc::new(Cell::new(false)),
        };
        page.connect_volume();
        page.connect_overamp();
        page.connect_mute();
        page.connect_test(&test);
        if !page.backend.live() {
            // Nothing on this card can reach a host, so nothing on it accepts
            // input; the banner above the cards says why.
            page.volume.set_sensitive(false);
            page.overamp.widget().set_sensitive(false);
            page.mute.widget().set_sensitive(false);
            page.devices.set_sensitive(false);
            test.set_sensitive(false);
        }
        page
    }

    /// Switch controlling whether output volume may exceed 100%.
    fn connect_overamp(&self) {
        let page = self.clone();
        self.overamp.connect_toggled(move |enabled| {
            if page.syncing.get() || !page.backend.live() {
                return;
            }
            if !enabled {
                page.overamp_confirmed.set(false);
                page.volume.adjustment().set_upper(f64::from(OUTPUT_SAFE_MAX));
                if page.volume.value().round() as u8 > OUTPUT_SAFE_MAX {
                    page.volume.set_value(f64::from(OUTPUT_SAFE_MAX));
                }
                return;
            }
            if page.overamp_confirmed.get() {
                page.volume.adjustment().set_upper(OUTPUT_MAX);
                return;
            }
            page.syncing.set(true);
            page.overamp.set_active(false);
            page.syncing.set(false);
            if !page.overamp_dialog_open.replace(true) {
                page.prompt_overamp_warning();
            }
        });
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
            let ceiling = if page.overamp_confirmed.get() {
                OUTPUT_MAX
            } else {
                f64::from(OUTPUT_SAFE_MAX)
            };
            let percent = scale.value().round().clamp(0.0, ceiling) as u8;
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
            self.adopt_volume(volume.amplified_percent());
        }
        if let Some(muted) = muted {
            self.adopt_mute(muted);
        }
    }

    /// Asks the user to confirm enabling output amplification above 100%.
    fn prompt_overamp_warning(&self) {
        let parent = self
            .volume
            .root()
            .and_then(|root| root.downcast::<gtk::Window>().ok());
        let dialog = tupai::TupaiDialog::new(parent.as_ref(), "Enable Over-Amplification?", 420, 180);
        dialog.window().set_modal(true);
        let body = label(
            "Boosting output volume above 100% may distort audio or damage speakers and hearing. \
             Allow sliding output volume up to 150%?",
            None,
        );
        body.set_wrap(true);
        body.set_margin_start(16);
        body.set_margin_end(16);
        body.set_margin_top(14);
        body.set_margin_bottom(14);
        dialog.content().append(&body);

        let cancel = Button::with_label("Cancel");
        cancel.add_css_class(style::SECONDARY);
        let confirm = Button::with_label("Enable up to 150%");
        confirm.add_css_class(style::PRIMARY);

        {
            let dialog = dialog.clone();
            let open_flag = Rc::clone(&self.overamp_dialog_open);
            cancel.connect_clicked(move |_| {
                open_flag.set(false);
                dialog.close();
            });
        }
        {
            let dialog = dialog.clone();
            let open_flag = Rc::clone(&self.overamp_dialog_open);
            let confirmed = Rc::clone(&self.overamp_confirmed);
            let volume = self.volume.clone();
            let overamp = self.overamp.clone();
            let syncing = Rc::clone(&self.syncing);
            confirm.connect_clicked(move |_| {
                confirmed.set(true);
                open_flag.set(false);
                syncing.set(true);
                overamp.set_active(true);
                volume.adjustment().set_upper(OUTPUT_MAX);
                syncing.set(false);
                dialog.close();
            });
        }
        {
            let open_flag = Rc::clone(&self.overamp_dialog_open);
            dialog.window().connect_close_request(move |_| {
                open_flag.set(false);
                gtk::glib::Propagation::Proceed
            });
        }
        dialog.add_action(&cancel);
        dialog.add_action(&confirm);
        dialog.present();
    }

    /// Writes a host volume into the slider without echoing it back.
    fn adopt_volume(&self, percent: u8) {
        self.syncing.set(true);
        if percent > OUTPUT_SAFE_MAX {
            self.overamp_confirmed.set(true);
            self.overamp.set_active(true);
            self.volume.adjustment().set_upper(OUTPUT_MAX);
        }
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
        card.add(&label("Microphone Volume", Some("tupai-caption")));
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

#[derive(Default)]
struct AppMuteQueue {
    in_flight: bool,
    pending: Option<bool>,
}

/// Applications card: one volume and mute control per playing application.
///
/// This reads and writes the same `pactl` sink inputs the shell's Audio page
/// uses, so the settings window and the desktop surfaces always describe the
/// same playback. Master output volume stays separate and is never touched by
/// an application write.
#[derive(Clone)]
struct ApplicationsCard {
    card: TupaiCard,
    live: bool,
    list: GtkBox,
    status: gtk::Label,
    rows: Rc<RefCell<Vec<AppRow>>>,
    /// Per-application throttled volume writes so dragging one app never
    /// cancels another app's pending write.
    pending: Rc<RefCell<audio::VolumeWrites>>,
    /// Monotonic token for `pactl list sink-inputs` reads so a slow response
    /// cannot overwrite rows from a newer read.
    refresh_gen: Rc<Cell<u64>>,
    /// Per-application serialized mute queue so rapid clicks never race.
    mute_queue: Rc<RefCell<HashMap<String, AppMuteQueue>>>,
    playback: Rc<RefCell<Option<Rc<delima_system::playback::Playback>>>>,
    /// Timer used only when the native connection is unavailable.
    poll: Rc<RefCell<Option<gtk::glib::SourceId>>>,
}

/// One application's settings widgets.
struct AppRow {
    app_name: String,
    card: GtkBox,
    percent: gtk::Label,
    scale: Scale,
    mute_icon: Image,
    detail: gtk::Label,
    /// Stream indices the row writes to; replaced by every host read so a
    /// restarted stream is controlled under its new index.
    ids: Rc<RefCell<Vec<String>>>,
    muted: Rc<Cell<bool>>,
    /// Set while a host read writes into the widgets, so the write-back
    /// handlers ignore the echo instead of sending it straight back.
    syncing: Rc<Cell<bool>>,
    /// When the slider was last moved by a person.
    ///
    /// The card polls the host once a second; a poll can land mid-drag with the
    /// pre-write level, so for a short window after a real edit the row keeps
    /// the person's value instead of yanking the knob out from under it.
    edited: Rc<Cell<Option<std::time::Instant>>>,
}

impl AppRow {
    /// Builds one row and its write-back handlers.
    fn new(
        row: &delima_system::audio::AppVolume,
        list: &GtkBox,
        live: bool,
        on_volume: Rc<dyn Fn(&str, &[String], u8)>,
        on_mute: Rc<dyn Fn(&str, &[String], bool)>,
    ) -> Self {
        let card = GtkBox::new(Orientation::Vertical, 2);
        let title_line = crate::ui::row(6);
        title_line.set_halign(Align::Fill);
        let name = label(&row.app_name, None);
        name.set_hexpand(true);
        name.set_ellipsize(gtk::pango::EllipsizeMode::End);
        title_line.append(&name);
        let percent = label("", Some("tupai-caption"));
        title_line.append(&percent);

        let mute = Button::new();
        mute.add_css_class(style::SECONDARY);
        let mute_icon = Image::from_icon_name("audio-volume-high-symbolic");
        mute.set_child(Some(&mute_icon));
        title_line.append(&mute);

        let scale = Scale::with_range(
            Orientation::Horizontal,
            0.0,
            f64::from(audio::MAX_APP_PERCENT),
            VOLUME_STEP,
        );
        scale.set_hexpand(true);
        scale.set_draw_value(false);
        scale.update_property(&[gtk::accessible::Property::Label(&format!(
            "{} volume",
            row.app_name
        ))]);

        let detail = label("", Some("tupai-caption"));
        detail.set_ellipsize(gtk::pango::EllipsizeMode::End);

        card.append(&title_line);
        card.append(&scale);
        card.append(&detail);
        list.append(&card);

        let syncing = Rc::new(Cell::new(false));
        let muted = Rc::new(Cell::new(row.muted));
        let edited = Rc::new(Cell::new(None::<std::time::Instant>));
        let ids = Rc::new(RefCell::new(row.stream_ids.clone()));
        {
            let syncing = syncing.clone();
            let ids = ids.clone();
            let percent_label = percent.clone();
            let app_name = row.app_name.clone();
            let on_volume = on_volume.clone();
            let edited = edited.clone();
            scale.connect_value_changed(move |scale| {
                if syncing.get() || !live {
                    return;
                }
                let level = scale.value().round().clamp(0.0, 100.0) as u8;
                percent_label.set_label(&format!("{level}%"));
                edited.set(Some(std::time::Instant::now()));
                on_volume(&app_name, &ids.borrow(), level);
            });
        }
        {
            let syncing = syncing.clone();
            let ids = ids.clone();
            let mute_icon = mute_icon.clone();
            let on_mute = on_mute.clone();
            let app_name = row.app_name.clone();
            let muted = muted.clone();
            mute.connect_clicked(move |_| {
                if syncing.get() || !live {
                    return;
                }
                let next = !muted.get();
                muted.set(next);
                apply_mute_visual(&mute_icon, &app_name, next);
                on_mute(&app_name, &ids.borrow(), next);
            });
        }

        let this = Self {
            app_name: row.app_name.clone(),
            card,
            percent,
            scale,
            mute_icon,
            detail,
            ids,
            muted,
            syncing,
            edited,
        };
        this.update(row);
        this
    }

    /// Writes a host row into the widgets without echoing it back.
    fn update(&self, row: &delima_system::audio::AppVolume) {
        self.syncing.set(true);
        let recently_edited = self
            .edited
            .get()
            .is_some_and(|at| at.elapsed() < std::time::Duration::from_millis(600));
        // A native notification may be the final event. Only suppress stale
        // reads on the polling fallback, where another read is guaranteed.
        if !recently_edited || row.stream_ids.iter().any(|id| id.starts_with("pw:")) {
            self.percent.set_label(&format!("{}%", row.percent));
            if (self.scale.value() - f64::from(row.percent)).abs() >= 0.5 {
                self.scale.set_value(f64::from(row.percent));
            }
        }
        self.muted.set(row.muted);
        apply_mute_visual(&self.mute_icon, &row.app_name, row.muted);
        self.detail.set_label(&row.detail);
        self.detail.set_visible(!row.detail.is_empty());
        *self.ids.borrow_mut() = row.stream_ids.clone();
        self.syncing.set(false);
    }
}

impl ApplicationsCard {
    /// Mock runs keep the mixer read-only and never open PipeWire.
    fn new(live: bool) -> Self {
        let card = card(
            "Applications",
            Some(
                "Each percentage is relative to its output. At 100% the app follows the output volume. Muting the output silences every app on it.",
            ),
        );
        let list = GtkBox::new(Orientation::Vertical, 6);
        card.add(&list);
        let status = label("", Some("tupai-caption"));
        card.add(&status);

        let page = Self {
            card,
            live,
            list: list.clone(),
            status,
            rows: Rc::new(RefCell::new(Vec::new())),
            pending: Default::default(),
            refresh_gen: Rc::new(Cell::new(0)),
            mute_queue: Rc::new(RefCell::new(HashMap::new())),
            poll: Rc::new(RefCell::new(None)),
            playback: Default::default(),
        };
        page.connect_mixer();
        if !live {
            // Nothing here can reach a host, so nothing accepts input; the
            // banner above the cards says why.
            list.set_sensitive(false);
        }
        page
    }

    fn connect_mixer(&self) {
        let page = self.clone();
        self.list.connect_map(move |_| {
            if !page.live || page.playback.borrow().is_some() {
                return;
            }
            page.refresh_gen.set(page.refresh_gen.get().wrapping_add(1));
            let (client, updates) = delima_system::playback::Playback::connect();
            let client = Rc::new(client);
            let active = Rc::downgrade(&client);
            page.playback.replace(Some(client));
            let page = page.clone();
            gtk::glib::spawn_future_local(async move {
                while let Ok(streams) = updates.recv().await {
                    if active.upgrade().is_none() {
                        return;
                    }
                    page.render(&audio::group_streams(&streams));
                    page.status.set_label(if streams.is_empty() {
                        "No application is playing."
                    } else {
                        "Connected to PipeWire"
                    });
                }
                if active.upgrade().is_some() {
                    page.playback.borrow_mut().take();
                    page.start_fallback();
                }
            });
        });
        let page = self.clone();
        self.list.connect_unmap(move |_| {
            page.playback.borrow_mut().take();
            page.refresh_gen.set(page.refresh_gen.get().wrapping_add(1));
            if let Some(source) = page.poll.borrow_mut().take() {
                source.remove();
            }
        });
    }

    fn start_fallback(&self) {
        self.render(&[]);
        self.refresh();
        if audio::app_streams_available() {
            let page = self.clone();
            let source = gtk::glib::timeout_add_seconds_local(1, move || {
                page.refresh();
                gtk::glib::ControlFlow::Continue
            });
            self.poll.replace(Some(source));
        }
    }

    /// Re-reads every playback stream and reconciles the rows in place.
    fn refresh(&self) {
        if !self.live {
            self.render(&audio::mock_app_streams());
            self.status
                .set_label("Sample applications; no command is sent to the host.");
            return;
        }
        if self.playback.borrow().is_some() {
            return;
        }
        let Some(command) = audio::list_app_streams_command() else {
            self.status
                .set_label("Per-application volume is unavailable on this host.");
            return;
        };
        let seq = self.refresh_gen.get().wrapping_add(1);
        self.refresh_gen.set(seq);
        let page = self.clone();
        gtk::glib::spawn_future_local(async move {
            match run_capture(command).await {
                Ok(text) => {
                    if page.refresh_gen.get() != seq {
                        return;
                    }
                    let streams = parse_pactl_streams(&text);
                    let mut mixer = AppMixer::new();
                    mixer.replace_streams(&streams);
                    let rows = mixer.rows().to_vec();
                    page.render(&rows);
                    page.status.set_label(if rows.is_empty() {
                        "No application is playing."
                    } else {
                        "Read from the live audio session; an external mixer change is adopted."
                    });
                }
                Err(message) => {
                    if page.refresh_gen.get() != seq {
                        return;
                    }
                    page.status
                        .set_label(&format!("Could not list applications: {message}"));
                }
            }
        });
    }

    /// Reconciles rows by application name, keeping an active drag intact.
    fn render(&self, rows: &[delima_system::audio::AppVolume]) {
        let mut widgets = self.rows.borrow_mut();
        widgets.retain(|widget| {
            if rows
                .iter()
                .any(|row| row.app_name.eq_ignore_ascii_case(&widget.app_name))
            {
                return true;
            }
            self.list.remove(&widget.card);
            false
        });
        let on_volume = {
            let page = self.clone();
            Rc::new(move |app: &str, _ids: &[String], level: u8| {
                page.schedule_volume(app.to_string(), level);
            }) as Rc<dyn Fn(&str, &[String], u8)>
        };
        let on_mute = {
            let page = self.clone();
            Rc::new(move |app: &str, _ids: &[String], muted: bool| {
                page.schedule_mute(app.to_string(), muted);
            }) as Rc<dyn Fn(&str, &[String], bool)>
        };
        for row in rows {
            if let Some(widget) = widgets
                .iter_mut()
                .find(|widget| widget.app_name.eq_ignore_ascii_case(&row.app_name))
            {
                widget.update(row);
                continue;
            }
            widgets.push(AppRow::new(
                row,
                &self.list,
                self.live,
                on_volume.clone(),
                on_mute.clone(),
            ));
        }
        let mut previous: Option<gtk::Widget> = None;
        for widget in widgets.iter() {
            self.list
                .reorder_child_after(&widget.card, previous.as_ref());
            previous = Some(widget.card.clone().upcast());
        }
    }

    /// Current stream indices for `app_name`, read from the live row list.
    fn current_ids(&self, app_name: &str) -> Vec<String> {
        self.rows
            .borrow()
            .iter()
            .find(|widget| widget.app_name.eq_ignore_ascii_case(app_name))
            .map(|widget| widget.ids.borrow().clone())
            .unwrap_or_default()
    }

    /// Resolve live stream IDs for every write, including after a restart.
    fn schedule_volume(&self, app_name: String, level: u8) {
        if let Some(client) = self.playback.borrow().as_ref() {
            client.volume(&app_name, level);
            return;
        }
        let key = app_name.to_ascii_lowercase();
        if !self.pending.borrow_mut().submit(&key, level) {
            return;
        }
        let page = self.clone();
        gtk::glib::spawn_future_local(async move {
            loop {
                gtk::glib::timeout_future(audio::APP_WRITE_INTERVAL).await;
                let Some(level) = page.pending.borrow_mut().take(&key) else {
                    break;
                };
                if page.live {
                    set_streams_volume(&page.current_ids(&app_name), level).await;
                }
                if !page.pending.borrow_mut().pending(&key) {
                    page.refresh();
                    break;
                }
            }
        });
    }

    /// Serializes mute writes per application so rapid clicks always end on the
    /// latest requested state without racing subprocesses.
    fn schedule_mute(&self, app_name: String, muted: bool) {
        if let Some(client) = self.playback.borrow().as_ref() {
            client.mute(&app_name, muted);
            return;
        }
        let key = app_name.to_ascii_lowercase();
        let start = {
            let mut map = self.mute_queue.borrow_mut();
            let entry = map.entry(key.clone()).or_default();
            if entry.in_flight {
                entry.pending = Some(muted);
                false
            } else {
                entry.in_flight = true;
                entry.pending = None;
                true
            }
        };
        if !start {
            return;
        }
        let page = self.clone();
        gtk::glib::spawn_future_local(async move {
            let mut desired = muted;
            loop {
                let ids = page.current_ids(&app_name);
                if !ids.is_empty() {
                    set_streams_mute(&ids, desired).await;
                }
                let next = {
                    let mut map = page.mute_queue.borrow_mut();
                    if let Some(entry) = map.get_mut(&key) {
                        if let Some(queued) = entry.pending.take() {
                            Some(queued)
                        } else {
                            map.remove(&key);
                            None
                        }
                    } else {
                        None
                    }
                };
                match next {
                    Some(queued) => desired = queued,
                    None => break,
                }
            }
            page.refresh();
        });
    }
}

/// Applies `muted` to every stream index in `ids`.
async fn set_streams_mute(ids: &[String], muted: bool) {
    for id in ids {
        if let Some(command) = audio::set_app_mute_command(id, muted)
            && let Err(message) = run_quiet(command).await
        {
            eprintln!("delima-settings: application mute write failed: {message}");
        }
    }
}

/// Applies `percent` to every stream index in `ids`.
async fn set_streams_volume(ids: &[String], percent: u8) {
    for id in ids {
        if let Some(command) = audio::set_app_volume_command(id, percent)
            && let Err(message) = run_quiet(command).await
        {
            eprintln!("delima-settings: application volume write failed: {message}");
        }
    }
}

/// Updates a mute button's icon and accessible label for `muted`.
fn apply_mute_visual(icon: &Image, app_name: &str, muted: bool) {
    icon.set_icon_name(Some(if muted {
        "audio-volume-muted-symbolic"
    } else {
        "audio-volume-high-symbolic"
    }));
    if let Some(button) = icon.parent().and_then(|parent| parent.downcast::<Button>().ok()) {
        button.set_tooltip_text(Some(if muted {
            "Unmute this application"
        } else {
            "Mute this application"
        }));
        button.update_property(&[gtk::accessible::Property::Label(&format!(
            "Mute {app_name}"
        ))]);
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
    let launcher = gio::SubprocessLauncher::new(flags);
    launcher.setenv("LC_ALL", "C.UTF-8", true);
    let subprocess = launcher.spawn(&borrowed)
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
    let launcher = gio::SubprocessLauncher::new(flags);
    launcher.setenv("LC_ALL", "C.UTF-8", true);
    let subprocess = launcher.spawn(&borrowed)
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
        assert!(shown.iter().any(|text| text == "Microphone Volume"));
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

    #[gtk::test]
    fn the_applications_card_shows_one_row_per_app_and_a_multi_stream_app() {
        let card = ApplicationsCard::new(false);
        card.refresh();
        let shown = texts(card.card.widget().upcast_ref());
        assert!(
            shown.iter().any(|text| text.contains("Prism Player")),
            "first app missing: {shown:?}"
        );
        assert!(
            shown.iter().any(|text| text.contains("Orbit Radio")),
            "second app missing: {shown:?}"
        );
        assert!(
            shown.iter().any(|text| text.contains("2 streams")),
            "multi-stream app must say so: {shown:?}"
        );
        assert!(
            card.rows
                .borrow()
                .iter()
                .any(|row| row.app_name == "Orbit Radio" && row.ids.borrow().len() == 2),
            "the multi-stream row must write to both indices"
        );
        assert!(
            card.rows
                .borrow()
                .iter()
                .all(|row| !row.scale.is_sensitive()),
            "a fixture host is read-only"
        );
    }

    #[gtk::test]
    fn a_repeat_read_keeps_the_same_widgets_and_adopts_an_external_change() {
        let card = ApplicationsCard::new(false);
        card.refresh();
        let first: Vec<gtk::Widget> = card
            .rows
            .borrow()
            .iter()
            .map(|row| row.scale.clone().upcast())
            .collect();
        assert_eq!(first.len(), 2);
        // A second identical render must reuse the rows, so a host poll cannot
        // replace a slider under a drag.
        card.render(&audio::mock_app_streams());
        let second: Vec<gtk::Widget> = card
            .rows
            .borrow()
            .iter()
            .map(|row| row.scale.clone().upcast())
            .collect();
        assert_eq!(first, second, "rows must be reconciled, not rebuilt");
        // An external mixer changed Prism Player to 20%; the next render
        // shows the host value.
        let mut rows = audio::mock_app_streams();
        rows[0].percent = 20;
        card.render(&rows);
        let prism = card
            .rows
            .borrow()
            .iter()
            .find(|row| row.app_name == "Prism Player")
            .map(|row| row.scale.value());
        assert_eq!(prism, Some(20.0));
    }

    #[gtk::test]
    fn an_application_row_writes_only_its_own_streams() {
        let seen: Rc<RefCell<(Vec<String>, Vec<String>)>> = Rc::new(RefCell::new((
            Vec::new(),
            Vec::new(),
        )));
        let rows = audio::mock_app_streams();
        let orbit = rows
            .iter()
            .find(|row| row.app_name == "Orbit Radio")
            .expect("fixture row");
        let list = GtkBox::new(Orientation::Vertical, 0);
        let volume_seen = seen.clone();
        let mute_seen = seen.clone();
        let row = AppRow::new(
            orbit,
            &list,
            true,
            Rc::new(move |app: &str, ids: &[String], level: u8| {
                let mut seen = volume_seen.borrow_mut();
                seen.0.push(format!("{app} {level} {}", ids.join(",")));
            }),
            Rc::new(move |app: &str, ids: &[String], muted: bool| {
                let mut seen = mute_seen.borrow_mut();
                seen.1.push(format!("{app} {muted} {}", ids.join(",")));
            }),
        );
        // A host write must not look like a user edit...
        row.scale.set_value(30.0);
        assert_eq!(seen.borrow().0, ["Orbit Radio 30 901,902"]);
        // ...and the mute button writes both streams with the desired state.
        row.mute_icon
            .parent()
            .and_then(|parent| parent.downcast::<Button>().ok())
            .expect("mute button")
            .emit_clicked();
        assert_eq!(seen.borrow().1, ["Orbit Radio true 901,902"]);
    }

    #[gtk::test]
    fn scheduling_a_second_app_does_not_cancel_the_first() {
        let card = ApplicationsCard::new(false);
        card.refresh();
        card.schedule_volume("Prism Player".to_string(), 30);
        card.schedule_volume("Orbit Radio".to_string(), 60);
        assert_eq!(card.pending.borrow_mut().take("prism player"), Some(30));
        assert_eq!(card.pending.borrow_mut().take("orbit radio"), Some(60));
    }

    #[gtk::test]
    fn a_stopped_application_row_is_removed() {
        let card = ApplicationsCard::new(false);
        card.refresh();
        assert_eq!(card.rows.borrow().len(), 2);
        let only_orbit: Vec<_> = audio::mock_app_streams()
            .into_iter()
            .filter(|row| row.app_name == "Orbit Radio")
            .collect();
        card.render(&only_orbit);
        assert_eq!(card.rows.borrow().len(), 1);
        assert_eq!(card.rows.borrow()[0].app_name, "Orbit Radio");
        card.render(&[]);
        assert!(card.rows.borrow().is_empty());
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
        assert_eq!(INPUT_MAX, 100.0);
        assert_eq!(OUTPUT_MAX, f64::from(audio::MAX_SINK_PERCENT));
        assert_eq!(OUTPUT_MAX, 150.0);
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
