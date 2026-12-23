//! Live capture streams and optional session-local PipeWire voice effects.
use crate::{Command, audio::is_monitor_source, mock};

pub const VOICE_SOURCE: &str = "delima.voice";
const UNIT: &str = "delima-voice.service";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Input {
    pub id: String,
    pub name: String,
    pub description: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Capture {
    pub id: String,
    pub source: String,
    pub app: String,
    pub muted: bool,
    pub paused: bool,
}

fn blocks<'a>(text: &'a str, header: &'a str) -> impl Iterator<Item = (&'a str, &'a str)> {
    text.split(header).skip(1).filter_map(|block| {
        let (id, body) = block.split_once('\n')?;
        id.trim().parse::<u32>().ok()?;
        Some((id.trim(), body))
    })
}

fn field<'a>(body: &'a str, key: &str) -> Option<&'a str> {
    body.lines().find_map(|line| {
        line.trim()
            .strip_prefix(key)
            .map(|s| s.trim().trim_matches('"'))
            .filter(|s| !s.is_empty())
    })
}

pub fn inputs(text: &str) -> Vec<Input> {
    blocks(text, "Source #")
        .filter_map(|(id, body)| {
            let name = field(body, "Name:")?;
            if is_monitor_source(name)
                || field(body, "Monitor of Sink:").is_some_and(|s| s != "n/a")
            {
                return None;
            }
            Some(Input {
                id: id.into(),
                name: name.into(),
                description: field(body, "Description:").unwrap_or(name).into(),
            })
        })
        .collect()
}

pub fn captures(text: &str) -> Vec<Capture> {
    blocks(text, "Source Output #")
        .filter_map(|(id, body)| {
            // Filter inputs and server loopbacks are plumbing, not call clients.
            if field(body, "node.name =") == Some("delima.voice.input")
                || field(body, "node.passive =") == Some("true")
            {
                return None;
            }
            Some(Capture {
                id: id.into(),
                source: field(body, "Source:")?.into(),
                app: field(body, "application.name =")
                    .or_else(|| field(body, "media.name ="))
                    .unwrap_or("Recording stream")
                    .into(),
                muted: field(body, "Mute:") == Some("yes"),
                paused: field(body, "Corked:") == Some("yes"),
            })
        })
        .collect()
}

pub fn mute(id: &str, muted: bool) -> Option<Command> {
    if mock() {
        return None;
    }
    id.parse::<u32>().ok()?;
    Some(Command::new(
        "pactl",
        ["set-source-output-mute", id, if muted { "1" } else { "0" }],
    ))
}

pub fn route(id: &str, source: &str) -> Option<Command> {
    if mock() {
        return None;
    }
    id.parse::<u32>().ok()?;
    source.parse::<u32>().ok()?;
    Some(Command::new("pactl", ["move-source-output", id, source]))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Effect {
    Noise,
    Radio,
    Robot,
}

impl Effect {
    pub fn label(self) -> &'static str {
        match self {
            Self::Noise => "Noise suppression",
            Self::Radio => "Radio voice",
            Self::Robot => "Robot voice",
        }
    }

    /// Passive mono processor pinned to a single source, never a system monitor.
    pub fn graph(self, source: &str) -> Option<String> {
        if source.is_empty()
            || source == VOICE_SOURCE
            || is_monitor_source(source)
            || !source
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_.:-".contains(&b))
        {
            return None;
        }
        let graph = match self {
            Self::Noise => {
                r#"nodes = [ { type = ladspa name = clean plugin = librnnoise_ladspa
                label = noise_suppressor_mono control = { "VAD Threshold (%)" = 50.0 } } ]"#
            }
            Self::Radio => {
                r#"nodes = [ { type = builtin name = radio label = bq_bandpass
                control = { Freq = 1200.0 Q = 0.8 } } ]"#
            }
            Self::Robot => {
                r#"nodes = [
                { type = builtin name = osc label = sine control = { Freq = 65.0 Ampl = 1.0 } }
                { type = builtin name = mod label = mult }
            ] links = [ { output = "osc:Out" input = "mod:In 2" } ]
            inputs = [ "mod:In 1" ] outputs = [ "mod:Out" ]"#
            }
        };
        let effect = self.label();
        Some(format!(
            r#"{{
            node.description = "DELIMA Voice · {effect}"
            media.name = "DELIMA Voice · {effect}"
            audio.rate = 48000 audio.channels = 1 audio.position = [ MONO ]
            filter.graph = {{ {graph} }}
            capture.props = {{
                node.name = delima.voice.input node.passive = true
                target.object = "{source}" node.dont-fallback = true
            }}
            playback.props = {{
                node.name = {VOICE_SOURCE} media.class = Audio/Source priority.session = 1
            }}
        }}"#
        ))
    }

    pub fn start(self, source: &str) -> Option<Command> {
        if mock() {
            return None;
        }
        let graph = self.graph(source)?;
        Some(Command::new(
            "systemd-run",
            [
                "--user",
                "--collect",
                "--quiet",
                "--expand-environment=no",
                "--unit",
                UNIT,
                "--property=PartOf=pipewire.service",
                "pw-cli",
                "-m",
                "load-module",
                "libpipewire-module-filter-chain",
                &graph,
            ],
        ))
    }
}

pub fn stop() -> Option<Command> {
    (!mock()).then(|| Command::new("systemctl", ["--user", "stop", UNIT]))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn separate_capture_clients_and_filter_plumbing() {
        let clients = captures(
            "Source Output #10\n Source: 64\n Mute: yes\n application.name = \"Call\"\nSource Output #11\n Source: 64\n application.name = \"Recorder\"\nSource Output #12\n Source: 64\n node.name = \"delima.voice.input\"",
        );
        assert_eq!(clients.len(), 2);
        assert!(clients[0].muted && !clients[1].muted);
        assert_eq!(clients[1].app, "Recorder");
        assert_eq!(clients[0].source, clients[1].source);
        assert!(route("bad", "64").is_none());
        assert!(mute("default", true).is_none());
    }
    #[test]
    fn monitors_and_feedback_are_excluded() {
        let devices = inputs(
            "Source #33\n Name: sink.monitor\nSource #34\n Name: alsa_input.test\n Description: USB microphone\n Monitor of Sink: n/a\n",
        );
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].description, "USB microphone");
        for effect in [Effect::Noise, Effect::Radio, Effect::Robot] {
            for name in ["", "out.monitor", VOICE_SOURCE, "abc\" }"] {
                assert!(effect.graph(name).is_none());
            }
            assert!(
                effect
                    .graph(&devices[0].name)
                    .unwrap()
                    .contains("node.passive = true")
            );
        }
    }
}
