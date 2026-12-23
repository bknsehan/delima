//! Input routing and passive, session-local microphone processors.
use super::{InputCard, clear, label, run_capture, run_quiet};
use delima_system::{
    Command,
    microphone::{self, Capture, Effect, Input, VOICE_SOURCE},
    tool_available,
};
use gtk::{Box as GtkBox, Button, DropDown, Label, Orientation, glib, prelude::*};
use std::{cell::Cell, rc::Rc, time::Duration};

pub(super) fn attach(input: &InputCard) {
    let expander = gtk::Expander::new(Some("Advanced input · Voice filters and recording apps"));
    let body = GtkBox::new(Orientation::Vertical, 10);
    body.set_margin_top(10);
    expander.set_child(Some(&body));
    input.card.add(&expander);
    if !input.backend.live() || !tool_available("pactl") {
        body.append(&label(
            "Live input routing needs pactl and an active audio session.",
            None,
        ));
        return;
    }
    body.append(&label("Apps can share a microphone. Gain and mute above affect the default input. Each recording stream below can use its own input and mute.",Some("tupai-dim")));
    let filters = GtkBox::new(Orientation::Vertical, 6);
    let streams = GtkBox::new(Orientation::Vertical, 8);
    let status = label("", Some("tupai-caption"));
    body.append(&filters);
    body.append(&status);
    body.append(&label("Recording apps", Some("tupai-card-title")));
    body.append(&streams);

    // One poll only while expanded. Keep controls stable when data is unchanged.
    let generation = Rc::new(Cell::new(0u64));
    let input = input.clone();
    body.connect_map(move |body| {
        let token = generation.get().wrapping_add(1);
        generation.set(token);
        let generation = generation.clone();
        let body = body.downgrade();
        let (input, filters, streams, status) = (
            input.clone(),
            filters.clone(),
            streams.clone(),
            status.clone(),
        );
        glib::spawn_future_local(async move {
            let mut previous = None;
            while generation.get() == token && body.upgrade().is_some_and(|b| b.is_mapped()) {
                let result = snapshot().await;
                if generation.get() != token || !body.upgrade().is_some_and(|b| b.is_mapped()) {
                    break;
                }
                match result {
                    Ok(current) if previous.as_ref() != Some(&current) => {
                        let (sources, clients, default) = &current;
                        let busy =
                            sources
                                .iter()
                                .find(|s| s.name == VOICE_SOURCE)
                                .is_some_and(|s| {
                                    default == VOICE_SOURCE
                                        || clients.iter().any(|c| c.source == s.id)
                                });
                        if previous
                            .as_ref()
                            .is_none_or(|(s, _, d)| s != sources || d != default)
                        {
                            input.refresh();
                        }
                        // Preserve the selected preset while unrelated clients start or stop.
                        if sources.iter().any(|s| s.name == VOICE_SOURCE)
                            || previous
                                .as_ref()
                                .is_none_or(|(s, _, d)| s != sources || d != default)
                        {
                            render_filters(&filters, sources, default, busy, &status);
                        }
                        render_streams(&streams, sources, clients, &status);
                        previous = Some(current);
                    }
                    Err(message) => {
                        previous = None;
                        clear(&streams);
                        clear(&filters);
                        status.set_label(&message);
                    }
                    _ => {}
                }
                glib::timeout_future(Duration::from_secs(2)).await;
            }
        });
    });
}

async fn snapshot() -> Result<(Vec<Input>, Vec<Capture>, String), String> {
    let sources = run_capture(Command::new("pactl", ["list", "sources"])).await?;
    let clients = run_capture(Command::new("pactl", ["list", "source-outputs"])).await?;
    let default = run_capture(Command::new("pactl", ["get-default-source"])).await?;
    Ok((
        microphone::inputs(&sources),
        microphone::captures(&clients),
        default.trim().into(),
    ))
}

fn choose(sources: &[&Input], selected: &str) -> DropDown {
    let labels: Vec<_> = sources.iter().map(|s| s.description.as_str()).collect();
    let menu = DropDown::from_strings(&labels);
    menu.set_hexpand(true);
    menu.set_selected(sources.iter().position(|s| s.name == selected).unwrap_or(0) as u32);
    menu
}

fn execute(command: Option<Command>, status: &Label) {
    let Some(command) = command else {
        status.set_label("This input cannot be used for that change.");
        return;
    };
    let status = status.clone();
    glib::spawn_future_local(async move {
        match run_quiet(command).await {
            Ok(()) => status.set_label(""),
            Err(error) => status.set_label(&error),
        }
    });
}

fn render_streams(list: &GtkBox, sources: &[Input], clients: &[Capture], status: &Label) {
    clear(list);
    for client in clients {
        // Do not reroute desktop monitors or offer a microphone as desktop audio.
        let Some(current) = sources.iter().find(|s| s.id == client.source) else {
            continue;
        };
        let line = GtkBox::new(Orientation::Horizontal, 8);
        let name = label(
            &format!(
                "{} · #{}{}",
                client.app,
                client.id,
                if client.paused { " · paused" } else { "" }
            ),
            None,
        );
        name.set_hexpand(true);
        let mute = Button::with_label(if client.muted { "Unmute" } else { "Mute" });
        let status_mute = status.clone();
        let target = client.clone();
        mute.connect_clicked(move |_| {
            execute(microphone::mute(&target.id, !target.muted), &status_mute)
        });
        line.append(&name);
        line.append(&mute);
        list.append(&line);
        let options: Vec<_> = sources.iter().collect();
        let menu = choose(&options, &current.name);
        menu.update_property(&[gtk::accessible::Property::Label(&format!(
            "Input for {}",
            client.app
        ))]);
        let ids: Vec<_> = sources.iter().map(|s| s.id.clone()).collect();
        let stream = client.id.clone();
        let status = status.clone();
        let original = menu.selected();
        menu.connect_selected_notify(move |menu| {
            if !menu.is_sensitive() {
                return;
            }
            let Some(id) = ids.get(menu.selected() as usize) else {
                return;
            };
            let Some(command) = microphone::route(&stream, id) else {
                return;
            };
            menu.set_sensitive(false);
            let menu = menu.clone();
            let status = status.clone();
            glib::spawn_future_local(async move {
                if let Err(error) = run_quiet(command).await {
                    menu.set_selected(original);
                    status.set_label(&error);
                } else {
                    status.set_label("");
                }
                menu.set_sensitive(true);
            });
        });
        list.append(&menu);
    }
    if list.first_child().is_none() {
        list.append(&label(
            "No microphone streams reported by the audio server.",
            Some("tupai-caption"),
        ));
    }
}

fn render_filters(list: &GtkBox, sources: &[Input], default: &str, busy: bool, status: &Label) {
    clear(list);
    if let Some(active) = sources.iter().find(|s| s.name == VOICE_SOURCE) {
        list.append(&label(&active.description, Some("tupai-card-title")));
        let stop = Button::with_label("Stop voice filter");
        stop.set_sensitive(!busy);
        list.append(&label(if busy {
            "Switch the default input and any recording apps away from DELIMA Voice before stopping it."
        } else {
            "Select DELIMA Voice as the default input or choose it for an individual recording app."
        },Some("tupai-dim")));
        let status = status.clone();
        stop.connect_clicked(move |_| execute(microphone::stop(), &status));
        list.append(&stop);
        return;
    }
    if sources.is_empty()
        || !["pw-cli", "systemd-run", "systemctl"]
            .iter()
            .all(|p| tool_available(p))
    {
        list.append(&label(
            "Voice filters need a microphone, PipeWire and a systemd user session.",
            None,
        ));
        return;
    }
    list.append(&label("Create a virtual microphone for this session. The original input stays available. Choose DELIMA Voice in your app or as your default input.",Some("tupai-dim")));
    let options: Vec<_> = sources.iter().collect();
    let source = choose(&options, default);
    source.update_property(&[gtk::accessible::Property::Label("Voice filter input")]);
    list.append(&source);
    let mut effects = vec![Effect::Radio, Effect::Robot];
    if [
        "/usr/lib/ladspa",
        "/usr/lib64/ladspa",
        "/usr/local/lib/ladspa",
    ]
    .iter()
    .any(|p| {
        std::path::Path::new(p)
            .join("librnnoise_ladspa.so")
            .is_file()
    }) {
        effects.insert(0, Effect::Noise);
    } else {
        list.append(&label(
            "Install the RNNoise LADSPA plugin for noise suppression.",
            Some("tupai-caption"),
        ));
    }
    let labels: Vec<_> = effects.iter().map(|effect| effect.label()).collect();
    let effect = DropDown::from_strings(&labels);
    effect.update_property(&[gtk::accessible::Property::Label("Voice effect")]);
    let start = Button::with_label("Start voice filter");
    let names: Vec<_> = sources.iter().map(|s| s.name.clone()).collect();
    list.append(&effect);
    list.append(&start);
    let status = status.clone();
    start.connect_clicked(move |button| {
        let Some(name) = names.get(source.selected() as usize) else {
            return;
        };
        let Some(choice) = effects.get(effect.selected() as usize) else {
            return;
        };
        let Some(command) = choice.start(name) else {
            status.set_label("Choose another microphone for this filter.");
            return;
        };
        button.set_sensitive(false);
        let button = button.clone();
        let status = status.clone();
        status.set_label("Starting DELIMA Voice…");
        glib::spawn_future_local(async move {
            if let Err(error) = run_quiet(command).await {
                status.set_label(&error);
            } else {
                for _ in 0..12 {
                    glib::timeout_future(Duration::from_millis(200)).await;
                    if let Ok(text) = run_capture(Command::new("pactl", ["list", "sources"])).await
                        && microphone::inputs(&text)
                            .iter()
                            .any(|s| s.name == VOICE_SOURCE)
                    {
                        status.set_label("");
                        return;
                    }
                }
                if let Some(stop) = microphone::stop() {
                    let _ = run_quiet(stop).await;
                }
                status.set_label(
                    "The filtered input did not start. Check PipeWire and the selected plugin.",
                );
            }
            button.set_sensitive(true);
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gtk::test]
    fn two_clients_share_a_mic_with_independent_controls() {
        let list = GtkBox::new(Orientation::Vertical, 8);
        let status = Label::new(None);
        let sources = microphone::inputs(
            "Source #45\n Name: mic\n Description: USB\nSource #46\n Name: delima.voice\n Description: DELIMA Voice\nSource #47\n Name: game.monitor\n",
        );
        let clients = microphone::captures(
            "Source Output #7\n Source: 45\n application.name = \"Call\"\n Mute: no\nSource Output #8\n Source: 45\n application.name = \"Recorder\"\n Mute: yes\nSource Output #9\n Source: 47\n application.name = \"Desktop\"\n",
        );
        render_streams(&list, &sources, &clients, &status);
        let mut child = list.first_child();
        for action in ["Mute", "Unmute"] {
            let line = child.unwrap();
            let button = line.last_child().unwrap().downcast::<Button>().unwrap();
            assert_eq!(button.label().as_deref(), Some(action));
            let menu = line.next_sibling().unwrap().downcast::<DropDown>().unwrap();
            assert_eq!(menu.model().unwrap().n_items(), 2);
            assert_eq!(menu.selected(), 0);
            child = menu.next_sibling();
        }
        assert!(child.is_none());
        render_filters(&list, &sources, VOICE_SOURCE, true, &status);
        assert!(!list.last_child().unwrap().is_sensitive());
    }
}
