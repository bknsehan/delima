//! Event-driven PipeWire mixer for application playback only.
//! No device, monitor or capture node is ever bound for writing.

use crate::audio::{AppStream, MAX_APP_PERCENT};
use pipewire as pw;
use pw::{
    node::{Node, NodeListener, NodeState},
    spa::{
        self,
        param::ParamType,
        pod::{
            Object, Pod, Property, Value, ValueArray, deserialize::PodDeserializer,
            serialize::PodSerializer,
        },
    },
};
use std::{cell::RefCell, collections::BTreeMap, io::Cursor, rc::Rc};

/// Commands run on the same loop as registry updates, in submission order.
enum Action {
    Volume(String, u8),
    Mute(String, bool),
    Stop,
}

/// An active subscription. Dropping it releases the PipeWire connection.
pub struct Playback(pw::channel::Sender<Action>);

impl Playback {
    /// The receiver closes on connection loss so callers can fall back.
    pub fn connect() -> (Self, async_channel::Receiver<Vec<AppStream>>) {
        let (tx, rx) = pw::channel::channel();
        let (events, updates) = async_channel::bounded(1);
        std::thread::spawn(move || {
            if let Err(err) = monitor(rx, events) {
                eprintln!("PipeWire application mixer unavailable: {err}");
            }
        });
        (Self(tx), updates)
    }

    /// Set all streams of an application, relative to the output.
    pub fn volume(&self, name: &str, percent: u8) {
        let _ = self
            .0
            .send(Action::Volume(name.into(), percent.min(MAX_APP_PERCENT)));
    }

    /// Mute without losing the stream's volume.
    pub fn mute(&self, name: &str, muted: bool) {
        let _ = self.0.send(Action::Mute(name.into(), muted));
    }
}

impl Drop for Playback {
    fn drop(&mut self) {
        let _ = self.0.send(Action::Stop);
    }
}

struct Entry {
    _listener: NodeListener,
    node: Node,
    stream: AppStream,
    channels: usize,
}
type Nodes = Rc<RefCell<BTreeMap<u32, Entry>>>;
type Events = async_channel::Sender<Vec<AppStream>>;

fn publish(nodes: &Nodes, events: &Events) {
    // Coalesce a burst into the latest full snapshot while GTK is busy.
    let _ = events.force_send(
        nodes
            .borrow()
            .values()
            .filter(|e| e.channels > 0)
            .map(|e| e.stream.clone())
            .collect(),
    );
}

fn apply_props(entry: &mut Entry, pod: &Pod) {
    let Ok((_, Value::Object(obj))) = PodDeserializer::deserialize_from::<Value>(pod.as_bytes())
    else {
        return;
    };
    for prop in obj.properties {
        match (prop.key, prop.value) {
            (spa::sys::SPA_PROP_mute, Value::Bool(value)) => entry.stream.muted = value,
            (spa::sys::SPA_PROP_channelVolumes, Value::ValueArray(ValueArray::Float(values)))
                if !values.is_empty() =>
            {
                entry.channels = values.len();
                entry.stream.percent = percent(values[0]);
            }
            _ => {}
        }
    }
}

// PipeWire exposes linear gain. wpctl and the Pulse bridge use a cubic scale.
fn percent(gain: f32) -> u8 {
    (gain.max(0.).cbrt() * 100.)
        .round()
        .min(MAX_APP_PERCENT as f32) as u8
}
fn volume_property(level: u8, channels: usize) -> Property {
    let gain = (f32::from(level) / 100.).powi(3);
    Property::new(
        spa::sys::SPA_PROP_channelVolumes,
        Value::ValueArray(ValueArray::Float(vec![gain; channels])),
    )
}

fn write(node: &Node, property: Property) {
    let value = Value::Object(Object {
        type_: spa::sys::SPA_TYPE_OBJECT_Props,
        id: ParamType::Props.as_raw(),
        properties: vec![property],
    });
    if let Ok((bytes, _)) = PodSerializer::serialize(Cursor::new(Vec::new()), &value)
        && let Some(pod) = Pod::from_bytes(bytes.get_ref())
    {
        node.set_param(ParamType::Props, 0, pod);
    }
}

fn monitor(commands: pw::channel::Receiver<Action>, events: Events) -> Result<(), pw::Error> {
    pw::init();
    let main = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&main, None)?;
    let core = context.connect_rc(None)?;
    let registry = core.get_registry_rc()?;
    let nodes = Nodes::default();
    let quit = main.clone();
    let _core_listener = core
        .add_listener_local()
        .error(move |id, _, _, _| {
            if id == 0 {
                quit.quit();
            }
        })
        .register();
    let quit = main.clone();
    let live = nodes.clone();
    let _commands = commands.attach(main.loop_(), move |cmd| {
        if matches!(cmd, Action::Stop) {
            quit.quit();
            return;
        }
        for entry in live.borrow().values().filter(|e| e.channels > 0) {
            let app = entry.stream.app_name.trim();
            let prop = match &cmd {
                Action::Volume(name, v) if app.eq_ignore_ascii_case(name) => {
                    volume_property(*v, entry.channels)
                }
                Action::Mute(name, v) if app.eq_ignore_ascii_case(name) => {
                    Property::new(spa::sys::SPA_PROP_mute, Value::Bool(*v))
                }
                _ => continue,
            };
            write(&entry.node, prop);
        }
    });
    publish(&nodes, &events);
    let weak_registry = registry.downgrade();
    let live = nodes.clone();
    let updates = events.clone();
    let _listener = registry
        .add_listener_local()
        .global(move |obj| {
            if obj.type_ != pw::types::ObjectType::Node
                || obj.props.and_then(|p| p.get("media.class")) != Some("Stream/Output/Audio")
            {
                return;
            }
            let Some(registry) = weak_registry.upgrade() else {
                return;
            };
            let Ok(node) = registry.bind::<Node, _>(obj) else {
                return;
            };
            let id = obj.id;
            let info_nodes = Rc::downgrade(&live);
            let param_nodes = info_nodes.clone();
            let info_events = updates.clone();
            let param_events = updates.clone();
            let listener = node
                .add_listener_local()
                .info(move |info| {
                    let Some(nodes) = info_nodes.upgrade() else {
                        return;
                    };
                    if let Some(entry) = nodes.borrow_mut().get_mut(&id) {
                        entry.stream.corked = !matches!(info.state(), NodeState::Running);
                        if let Some(p) = info.props() {
                            if let Some(name) = p
                                .get("application.name")
                                .or_else(|| p.get("application.process.binary"))
                                .or_else(|| p.get("node.name"))
                            {
                                entry.stream.app_name = name.into();
                            }
                            if let Some(media) = p.get("media.name") {
                                entry.stream.media_name = media.into();
                            }
                        }
                    }
                    publish(&nodes, &info_events);
                })
                .param(move |_, kind, _, _, param| {
                    let (Some(nodes), Some(param)) = (param_nodes.upgrade(), param) else {
                        return;
                    };
                    if kind != ParamType::Props {
                        return;
                    }
                    if let Some(entry) = nodes.borrow_mut().get_mut(&id) {
                        apply_props(entry, param);
                    }
                    publish(&nodes, &param_events);
                })
                .register();
            node.subscribe_params(&[ParamType::Props]);
            live.borrow_mut().insert(
                id,
                Entry {
                    node,
                    _listener: listener,
                    channels: 0,
                    stream: AppStream {
                        id: format!("pw:{id}"),
                        app_name: format!("Stream {id}"),
                        media_name: String::new(),
                        percent: 100,
                        muted: false,
                        corked: true,
                    },
                },
            );
        })
        .global_remove(move |id| {
            if nodes.borrow_mut().remove(&id).is_some() {
                publish(&nodes, &events);
            }
        })
        .register();
    main.run();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn gain_roundtrips_and_preserves_channel_count() {
        for level in 0..=100 {
            let Value::ValueArray(ValueArray::Float(gains)) = volume_property(level, 6).value
            else {
                panic!()
            };
            assert_eq!(gains.len(), 6);
            assert!(gains.iter().all(|v| percent(*v) == level));
        }
        assert_eq!(percent(0.125), 50);
    }

    #[test]
    #[ignore = "requires two isolated MixerFixture streams"]
    fn live_fixture() {
        assert_eq!(std::env::var("DELIMA_AUDIO_FIXTURE").as_deref(), Ok("1"));
        let (client, updates) = Playback::connect();
        let wait = |level: Option<u8>, mute: Option<bool>| {
            loop {
                let streams = updates.recv_blocking().unwrap();

                if streams
                    .iter()
                    .filter(|s| {
                        s.app_name == "MixerFixture"
                            && level.is_none_or(|p| p == s.percent)
                            && mute.is_none_or(|v| v == s.muted)
                    })
                    .count()
                    == 2
                {
                    break;
                }
            }
        };
        wait(None, None);
        client.volume("MixerFixture", 43);
        wait(Some(43), None);
        client.mute("MixerFixture", true);
        wait(Some(43), Some(true));
        client.mute("MixerFixture", false);
        wait(Some(43), Some(false));
        drop(client);
        while updates.recv_blocking().is_ok() {}
    }
}
