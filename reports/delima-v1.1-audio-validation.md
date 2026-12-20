# DELIMA v1.1 audio controls validation

Date: 2026-12-20 · Host: CachyOS (Arch-family), Wayland session, PipeWire `wpctl`
with `pactl` also installed. The shell prefers `wpctl` when both exist.

Scope: left-click/wheel behaviour on the Island and Panel speakers, explicit
output mute in the tray popover and Settings, separation of volume and mute
writes, mute read-back after changes or failures, rapid toggles, output-device
switching, and the separate microphone mute path.

No live volume/mute write was performed while validating; the host audio state
was only read. The XWayland decoration work and the existing updater, tray,
workspace and launcher edits are untouched by this change.

## Conclusion

The audio controls now have one explicit contract:

- A speaker left-click opens the Audio page on both the Panel and the
  fullscreen Island. It never mutes as a side effect.
- The wheel still steps volume on both surfaces.
- Mute is an explicit control (popover button, Settings switch) with its own
  command. Volume writes never carry a mute side effect.
- Mute writes send the desired state (`1`/`0`) instead of `toggle`, so a stale
  UI read cannot invert the host state.
- The default sink's volume/mute is read back after every mute write, after a
  failed volume write, after an output-device switch, and when the Audio page
  opens. A slider drag coalesces its read-back once it settles.
- The microphone has its own explicit source-mute command and indicator; it is
  never folded into the speaker state.

## Changed behaviour

| Surface | Before | After |
|---|---|---|
| Panel speaker click | Opened Audio (already correct) | Still opens Audio; tooltip reports mute/level |
| Island speaker click | Toggled mute and then wrote volume | Opens Audio; no state mutation |
| Island/Panel wheel | Stepped volume | Still steps volume; mute is preserved |
| Tray Audio mute button | `wpctl`/`pactl … toggle`, local state only | Explicit desired `1`/`0`, then host read-back |
| Settings output mute | `… toggle` | Explicit `1`/`0`, then volume/mute read-back |
| Settings mic mute | `… toggle` | Explicit source `1`/`0`, separate read-back |
| Volume while muted | `QuickState` auto-unmuted | Volume changes leave the mute flag alone |
| Mute feedback | Icon only in some surfaces | Icon, accent class, tooltip/label, and OSD text (`Muted · 55%`) |
| Failed audio write | Status text only | Status text plus a read of the actual default sink |

`QuickState::volume_percent()` now reports the sink level even while muted.
Previously it collapsed to `0`, which made a volume step on a muted sink write
`0%` back to the host.

## Verification by requirement

| Requirement | Evidence |
|---|---|
| Opening Audio never mutes | `island::tests::speaker_left_click_opens_audio_without_touching_mute`; Panel click callback test in `panel::tests::panel_speaker_reports_mute_and_unmute_on_the_same_button`; Audio page open runs read-only `refresh_audio()` |
| Wheel still controls volume | Existing Island/Panel scroll wiring kept; `quick_state::tests::volume_clamps_and_steps` |
| Volume changes preserve mute | `quick_state::tests::changing_volume_while_muted_keeps_the_mute_and_the_level`; `switching_output_devices_keeps_the_mute_and_level` |
| Explicit mute state | `audio::tests::mute_commands_carry_the_desired_state`; `source_commands_use_the_default_source_marker` |
| Volume and mute are separate writes | `backends::audio::set_volume` only builds a volume command; all `toggle` call sites removed; grep shows no `toggle_mute` use in shell/settings |
| Rapid toggles | `quick_state::tests::rapid_mute_toggles_end_on_the_requested_state`; `backends::tests::rapid_mute_toggles_are_not_deduped_into_one_write` |
| Switching output devices keeps mute | `quick_state::tests::switching_output_devices_keeps_the_mute_and_level`; shell `set_default_sink` re-reads devices plus sink state, Settings re-renders on success and failure |
| Clear muted/unmuted feedback | Panel tooltip/class test; Island icon/class/tooltip; popover `Muted 55%` label; OSD `Muted · 55%`; Settings switch/status |
| Microphone mute is distinct | Separate `set_source_mute_command`/`set_source_mute`, separate Settings input switch, separate hardware `MicMute` path |
| Refresh after failures | Shell volume/mute/default-sink failure paths call `refresh`; Settings volume/mute/device failure paths re-read |

## Focused tests run

All commands were run from the repository root with `--offline --locked`.

| Command | Result |
|---|---|
| `cargo test -p delima-system audio::tests` | 23 passed, 0 failed |
| `cargo test -p delima-shell quick_state` | 14 passed, 0 failed |
| `cargo test -p delima-shell backends::audio` | 4 passed, 0 failed |
| `cargo test -p delima-shell backends::tests` | 5 passed, 0 failed |
| `cargo test -p delima-shell backends::runtime` | 2 passed, 0 failed |
| `cargo test -p delima-shell island::tests::speaker_left_click` | 1 passed, 0 failed |
| `cargo test -p delima-shell panel::tests::panel_speaker` | 1 passed, 0 failed |
| `cargo test -p delima-settings audio_page` | 8 passed, 0 failed |
| `cargo test -p delima-shell --features layer-shell island::tests::speaker_left_click` | 1 passed, 0 failed |
| `cargo test -p delima-shell --features layer-shell panel::tests::panel_speaker` | 1 passed, 0 failed |

Total: 58 focused tests in the default feature set, plus 2 re-runs with the
packaging `layer-shell` feature. `cargo check -p delima-system -p delima-shell
-p delima-settings` also passes; remaining warnings are pre-existing
(`taskbar.rs` unused import, `desktop_apps::app_matches`, `edge_locked` outside
tests).

The same 58 tests were also run from a clean `git archive` export of this
audio-only commit, with the in-progress updater/tray/workspace/launcher and
XWayland edits absent. All passed, so the audio change can be reviewed and
tested on its own.

The GTK tests ran against the live Wayland display and passed. They do not
write to the audio server.

## Live read-only probe

```text
$ wpctl get-volume @DEFAULT_AUDIO_SINK@
Volume: 0.41

$ wpctl status        # Sinks section, default marker
 │  *   62. USB Audio Analog Stereo             [vol: 0.41]
```

`wpctl` is the selected backend on this host. The parser paths for `pactl`
(`get-sink-volume` plus the separate `get-sink-mute` read) remain unit-tested;
the host probe did not change any audio state.

## Binaries to rebuild for the combined test package

| Artifact | Why |
|---|---|
| `delima-shell` | Owns the Island/Panel/popover audio UI, `QuickState`, and the `wpctl`/`pactl` adapter. Rebuild with `--features layer-shell --bin delima-shell`, matching `packaging/arch/PKGBUILD`. |
| `delima-settings` | Owns the Settings Audio page and its explicit mute controls. Rebuild with `--bin delima-settings`. |

`delima-system` is a library linked into both; it has no separate shipped
binary. `delima-capture` belongs to the shell crate but does not use the audio
UI and does not need a functional rebuild. The packaging `check()` step should
re-run the shell tests with `--features layer-shell`, as recorded above.

## Limits

- No live `set-volume`/`set-mute` was issued, to avoid disturbing the user's
  session. Command construction, parsing, state transitions, and GTK control
  wiring are covered by the tests above; the live host supplied a read-only
  parser check.
- Cross-process live synchronisation while both Settings and the shell are open
  still relies on the read-back paths (page open, change completion, Refresh).
  There is no PipeWire/PulseAudio event subscription in this change.
- The XWayland decoration fix is deliberately outside this patch, so the audio
  change stays independently reviewable.
