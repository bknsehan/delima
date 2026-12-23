#!/usr/bin/env bash
# Run from the workspace root. Only synthetic silence is sent to the virtual sink.
set -euo pipefail
binary=$(cargo test --locked --offline -p delima-system --features native-audio \
    --lib --no-run --message-format=json | python -c '
import json, sys
for line in sys.stdin:
    item = json.loads(line)
    if item.get("executable") and item["target"]["name"] == "delima_system":
        print(item["executable"])')
test -x "$binary"
exec dbus-run-session -- bash -euo pipefail -s "$binary" <<'SESSION'
export GIO_USE_VFS=local
export XDG_RUNTIME_DIR=$(mktemp -d)
export PIPEWIRE_RUNTIME_DIR=$XDG_RUNTIME_DIR
export XDG_CONFIG_HOME=$XDG_RUNTIME_DIR/config XDG_STATE_HOME=$XDG_RUNTIME_DIR/state HOME=$XDG_RUNTIME_DIR
export PULSE_SERVER=unix:$XDG_RUNTIME_DIR/pulse/native
mkdir -p "$XDG_CONFIG_HOME/wireplumber/wireplumber.conf.d"
echo 'wireplumber.profiles = { main = { monitor.alsa = disabled monitor.bluez = disabled monitor.v4l2 = disabled monitor.libcamera = disabled } }' >"$XDG_CONFIG_HOME/wireplumber/wireplumber.conf.d/test.conf"
trap 'kill $(jobs -p) 2>/dev/null || true' EXIT
pipewire >"$HOME/pw.log" 2>&1 &
sleep .3
wireplumber >"$HOME/wp.log" 2>&1 &
pipewire-pulse >"$HOME/pulse.log" 2>&1 &
sleep .6
pactl load-module module-null-sink sink_name=Example
export DELIMA_AUDIO_FIXTURE=1
pw-cat -p --raw --target Example -P "application.name=MixerFixture" - </dev/zero &
pacat -n MixerFixture --playback --device=Example --raw /dev/zero &
sleep .4
pactl set-sink-volume Example 68%
sleep .3
pactl get-sink-volume Example | tee "$HOME/before"
timeout 8 "$1" --ignored playback::tests::live_fixture --nocapture
pactl list sink-inputs | grep -E 'Mute:|Volume: front'
pactl get-sink-volume Example | tee "$HOME/after"
cmp "$HOME/before" "$HOME/after"
SESSION
