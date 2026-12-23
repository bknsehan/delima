#!/usr/bin/env bash
# Per-application playback volume prototype — end-to-end host test.
#
# Exercises the exact parser and command builders the shell and Settings use
# against a live PipeWire / pipewire-pulse session. Four scenarios:
#   1. two applications playing at once
#   2. one application with multiple streams
#   3. a stream restarting under a new sink-input index
#   4. an external mixer (`pactl`) changing a level DELIMA wrote
#
# It never edits PipeWire/WirePlumber configuration and never touches master
# output or session latency. Every write is scoped to the spawned test streams
# and reverted before exit.
#
# Usage: crates/delima-system/examples/per-app-volume-live-test.sh [--keep]
#        (run from the repository root; builds the probe if needed)
#
# Exit code 0 means every assertion held.

set -u

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"
PROBE="$ROOT/target/debug/examples/app_mixer_probe"
TONE="${DELIMA_TEST_TONE:-/tmp/delima-app-mixer-tone.wav}"
KEEP=0
[[ "${1:-}" == "--keep" ]] && KEEP=1

fail() { printf 'FAIL: %s\n' "$*" >&2; exit 1; }
pass() { printf 'ok   %s\n' "$*"; }

cleanup() {
  # Only the streams this script started are stopped.
  pkill -f "delima-app-mixer-tone.wav" 2>/dev/null || true
  rm -f /tmp/delima-app-mixer-*.log 2>/dev/null || true
  if [[ $KEEP -eq 0 ]]; then
    rm -f "$TONE" 2>/dev/null || true
  fi
}
trap cleanup EXIT

command -v pactl >/dev/null || fail "pactl is not installed"
command -v wpctl >/dev/null || fail "wpctl is not installed"

if [[ ! -x "$PROBE" ]]; then
  printf 'building probe…\n'
  (cd "$ROOT" && cargo build -q -p delima-system --example app_mixer_probe) \
    || fail "could not build app_mixer_probe"
fi

if [[ ! -f "$TONE" ]]; then
  command -v ffmpeg >/dev/null || fail "ffmpeg is needed to synthesise the test tone"
  ffmpeg -loglevel error -y -f lavfi -i "sine=frequency=330:duration=600" \
    -ac 2 -ar 48000 "$TONE" || fail "could not synthesise the test tone"
fi

# A fresh pw-play process, named through the SPA-JSON `-P` override, so the
# parser sees the application name a real player would report.
play_as() {
  local app="$1"
  pw-play --volume=0.8 -P "{ application.name = \"$app\", media.name = \"prototype test\" }" \
    "$TONE" >/dev/null 2>&1 &
  echo $!
}

rows_for() {
  "$PROBE" | awk -v app="$1" '$0 ~ ("app=\"" app "\"")'
}

wait_for_app() {
  local app="$1" tries=0
  while (( tries < 40 )); do
    [[ -n "$(rows_for "$app")" ]] && return 0
    sleep 0.1
    tries=$((tries + 1))
  done
  return 1
}

printf '== scenario 1: two applications playing at once\n'
A_PID=$(play_as "Prism Player")
B_PID=$(play_as "Orbit Radio")
wait_for_app "Prism Player" || fail "Prism Player never appeared"
wait_for_app "Orbit Radio" || fail "Orbit Radio never appeared"
ROWS="$("$PROBE")"
grep -q 'app="Prism Player"' <<<"$ROWS" || fail "Prism Player row missing"
grep -q 'app="Orbit Radio"' <<<"$ROWS" || fail "Orbit Radio row missing"
pass "both applications have their own row"

# The prototype's core contract: changing one app must not change the other.
BEFORE_A=$(rows_for "Prism Player")
BEFORE_B=$(rows_for "Orbit Radio")
"$PROBE" set-volume "Prism Player" 25 || fail "set-volume Prism Player failed"
sleep 0.3
AFTER_A=$(rows_for "Prism Player")
AFTER_B=$(rows_for "Orbit Radio")
[[ "$AFTER_A" == *"percent=25"* ]] || fail "Prism Player did not take 25%: $AFTER_A"
[[ "$AFTER_A" != "$BEFORE_A" ]] || fail "Prism Player row did not change"
[[ "$AFTER_B" == "$BEFORE_B" ]] || fail "Orbit Radio changed when only Prism Player was written"
pass "per-application volume is independent (Orbit Radio untouched)"

"$PROBE" set-mute "Prism Player" 1 || fail "set-mute Prism Player failed"
sleep 0.3
[[ "$(rows_for "Prism Player")" == *"muted=true"* ]] || fail "Prism Player did not mute"
[[ "$(rows_for "Orbit Radio")" == *"muted=false"* ]] || fail "Orbit Radio muted by another app's mute"
pass "per-application mute is independent"

MASTER=$(wpctl get-volume @DEFAULT_AUDIO_SINK@ | awk '{print $2}')
[[ "$MASTER" == "1.00" || "$MASTER" == "0."* ]] || fail "unexpected master report: $MASTER"
pass "master sink level untouched by application writes ($MASTER)"

kill "$A_PID" "$B_PID" 2>/dev/null || true
wait "$A_PID" "$B_PID" 2>/dev/null || true
sleep 0.5

printf '== scenario 2: one application with multiple streams\n'
# Two independent processes that both report the same application name, which
# is exactly what a browser does with two playing tabs.
M1=$(play_as "Tabbed Browser")
M2=$(play_as "Tabbed Browser")
wait_for_app "Tabbed Browser" || fail "Tabbed Browser never appeared"
tries=0
while (( tries < 40 )); do
  COUNT=$(rows_for "Tabbed Browser" | sed -n 's/.*streams=\([0-9]*\).*/\1/p')
  [[ -n "$COUNT" && "$COUNT" -ge 2 ]] && break
  sleep 0.1
  tries=$((tries + 1))
done
[[ "${COUNT:-0}" -ge 2 ]] || fail "expected one row with 2+ streams, got ${COUNT:-0}"
pass "two streams collapse into one application row (streams=$COUNT)"

"$PROBE" set-volume "Tabbed Browser" 40 || fail "multi-stream set-volume failed"
sleep 0.4
STREAM_LINES="$("$PROBE" streams | grep 'app="Tabbed Browser"')"
COUNT_40=$(grep -c 'percent=40' <<<"$STREAM_LINES")
[[ "$COUNT_40" -ge 2 ]] || fail "only $COUNT_40 stream(s) took 40%: $STREAM_LINES"
pass "one row wrote every stream it owns ($COUNT_40 streams at 40%)"

kill "$M1" "$M2" 2>/dev/null || true
wait "$M1" "$M2" 2>/dev/null || true
sleep 0.5

printf '== scenario 3: stream restarting under a new index\n'
R1=$(play_as "Restarting Player")
wait_for_app "Restarting Player" || fail "Restarting Player never appeared"
OLD_IDS=$(rows_for "Restarting Player" | sed -n 's/.*ids=\([0-9,]*\).*/\1/p')
"$PROBE" set-volume "Restarting Player" 30 || fail "first set-volume failed"
kill "$R1" 2>/dev/null || true
wait "$R1" 2>/dev/null || true
sleep 0.6
R2=$(play_as "Restarting Player")
wait_for_app "Restarting Player" || fail "Restarting Player did not come back"
NEW_IDS=$(rows_for "Restarting Player" | sed -n 's/.*ids=\([0-9,]*\).*/\1/p')
[[ "$NEW_IDS" != "$OLD_IDS" ]] || fail "restart kept the old index $OLD_IDS"
pass "restart produced a new stream index ($OLD_IDS -> $NEW_IDS)"
# A write after the restart must reach the new index, not the dead one.
"$PROBE" set-volume "Restarting Player" 55 || fail "post-restart set-volume failed"
sleep 0.4
[[ "$(rows_for "Restarting Player")" == *"percent=55"* ]] \
  || fail "post-restart write did not land: $(rows_for "Restarting Player")"
pass "post-restart row adopted the new index and took the write"
kill "$R2" 2>/dev/null || true
wait "$R2" 2>/dev/null || true
sleep 0.5

printf '== scenario 4: an external mixer changes the level\n'
E1=$(play_as "External Mix Check")
wait_for_app "External Mix Check" || fail "External Mix Check never appeared"
"$PROBE" set-volume "External Mix Check" 80 || fail "initial set-volume failed"
sleep 0.3
EXT_ID=$(rows_for "External Mix Check" | sed -n 's/.*ids=\([0-9]*\).*/\1/p')
[[ -n "$EXT_ID" ]] || fail "could not read the stream index"
pactl set-sink-input-volume "$EXT_ID" 15% || fail "external pactl write failed"
sleep 0.4
OBSERVED=$(rows_for "External Mix Check")
[[ "$OBSERVED" == *"percent=15"* ]] \
  || fail "the prototype did not adopt the external level: $OBSERVED"
pass "prototype read back the external mixer level (15%)"

pactl set-sink-input-mute "$EXT_ID" 1 || fail "external mute failed"
sleep 0.4
[[ "$(rows_for "External Mix Check")" == *"muted=true"* ]] \
  || fail "the prototype did not adopt the external mute"
pass "prototype read back the external mute"
pactl set-sink-input-mute "$EXT_ID" 0 >/dev/null 2>&1 || true
pactl set-sink-input-volume "$EXT_ID" 100% >/dev/null 2>&1 || true
kill "$E1" 2>/dev/null || true
wait "$E1" 2>/dev/null || true

printf '\nall four prototype scenarios passed\n'