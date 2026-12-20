# Checking Waydroid frame pacing on Delima

Use the DRM session for this comparison. A nested window uses a different presentation loop. The commands below assume the Delima desktop package is installed and the current directory is the workspace containing Cargo.toml.

## Island controls

Fullscreen Waydroid starts with bottom-edge activation locked so dragging near the edge keeps the game visible. Press Super to show the island or F3 to toggle edge activation. The override lasts until you leave fullscreen Waydroid or switch away from its workspace. Returning locks the edge again. Other fullscreen applications keep their usual edge behavior and Super+I shortcut.

## Try the local compositor for one login

Save work and log out of the graphical session. Log in on a text console as your normal user and run the following from the workspace. The temporary directory puts only the rebuilt compositor ahead of the installed programs. A normal graphical login will still use the installed package.

```sh
(
    set -e
    cargo build --release --locked -p delima-compositor
    testbin=$(mktemp -d)
    trap 'rm -f "$testbin/delima-compositor" && rmdir "$testbin"' EXIT
    ln -s "$PWD/target/release/delima-compositor" "$testbin/delima-compositor"
    log=$(mktemp "$HOME/delima-game.XXXXXX")
    printf 'Frame log at %s\n' "$log"
    PATH="$testbin:$PATH" DELIMA_PERF_LOG="$log" delima-session --drm
)
```

Run the same Mobile Legends training sequence with the same resolution, graphics settings and FPS cap each time. Keep the compositor FPS overlay off because enabling it changes scanout eligibility. Wait for the keymapper notice to disappear after each switch. Compare 30 seconds each of a stationary view, moving the mouse without clicking, and repeated drags and taps. Repeat with F1 toggled off where the controls allow it. Record the in-game FPS separately. Use the same scene in the installed session and GNOME for comparison.

## Read the log

Each line covers roughly one second of activity across all outputs. Focus on continuous gameplay on one monitor. Idle periods, loading screens and other outputs can distort the numbers.

- `frames_queued` counts display submissions including `cursor_only`. Their difference counts submissions with scene damage, which can include shell changes. Neither count measures unique Android frames.
- `reticle_merged` counts scene submissions after arming the reticle timer. `scene_behind_cursor` counts cursor-only flips that retired with scene damage already waiting. Repeated increases during taps indicate contention for the next refresh.
- `keymap_visible` counts submissions with an expanded keymapper layer. Hidden mode should settle at zero after the three-second notice. The touch reticle is independent.
- `scanout_eligible` counts submissions where Delima allowed direct scanout. `direct_scanout` reports the last observed state. Buffer format, opacity and surface layout can still force composition.
- `max_render_ms` measures CPU wall time from scene construction through submission, including any blocking inside that work. It excludes earlier dispatch, input and capture work and asynchronous GPU completion. `max_vblank_ms` measures gaps between processed page-flip events. At 60 Hz a sustained animation should normally present about every 16.7 ms. Gaps near 33 ms suggest a skipped refresh during continuous motion.

If gaps persist with low render time, no cursor contention and the keymap hidden, compare Android frame timing against the display log before attributing the remaining drops to the compositor. The log alone cannot separate late client buffers from GPU or display delays.

## Compare recording and Discord

Keep the display refresh rate, window size and game settings fixed. Run the same
30-second training sequence with capture off, the shell recorder alone, Discord
screen sharing alone, then both together. Repeat with mouse, pen and physical
touch separately where available. Keep the same FPS and resolution across runs
for each capture tool. Repeat in fullscreen to isolate window composition.

Check the portal log during sharing, if the session sends it to journald.

```sh
journalctl --user -b --no-pager -g 'screencast started|native capture unavailable'
```

- `pipewire-dmabuf` renders to an exported buffer. `ext_dmabuf_frames` counts completed frames. `deferred_fences` counts waits handed to the event loop. `blocking_fences` counts inline waits for unfinished fences when registration or export was unavailable. Already finished frames need neither. These counters cover all ext-image-copy clients.
- `pipewire-memfd` and `legacy-chfr` use CPU readback. The recorder can feed DMA-BUF directly to GStreamer VA-API when capture and encoder probes succeed. Software preference, region capture, or an unsupported device or format use the CHFR and FFmpeg path. Use `DELIMA_RECORDER_TRANSPORT=chfr` to force that path. Check the recorder log or status for `backend=native-dmabuf` or `backend=chfr`. `readback_bytes` is an aggregate across capture consumers.
- `capture_ms` sums CPU service time per log interval. `max_capture_ms` is the longest service span. Compare these with `max_tick_ms` and `max_vblank_ms`. GPU work that finishes asynchronously can still compete with the game even when CPU times are short.
- `max_mapped_age_ms` and `max_physical_age_ms` measure the maximum age of timestamped input at compositor touch dispatch, in whole milliseconds. They include time spent waiting for the event loop and any synthetic motion coalescing. Zero timestamps are excluded. Check `touch_down_up`, `touch_motion_sent` and `physical_touch_events` for activity. `touch_motion_coalesced` counts deferred reports, some of which are later delivered.
- A rise in both input ages during capture suggests shared event-loop contention. If only mapped motion lags, inspect the per-slot 4 ms limiter and the drag path. If ages stay low but gameplay responds late, compare Android frame timing and display presentation. These measurements end before socket delivery, Android processing and display scanout.

## Capture pipeline

Compatible consumers on the same output can share a compositor capture render when size, scale, transform, and cursor settings match. Native DMA-BUF consumers copy the GPU texture into their buffers. CHFR and shared-memory consumers can share a CPU readback. A full RGBA readback carries about 498 MB/s at 1920×1080 and 60 fps.

Per-buffer damage tracking updates regions that changed since the buffer's last use. A new buffer or reset requires full damage. PipeWire publishes the captured damage as `SPA_META_VideoDamage`.

Set `DELIMA_PERF_LOG=<path>` to capture `shared_capture_renders`, `shared_capture_reuses`, `shared_capture_readbacks`, `capture_consumer_deliveries`, and `capture_consumer_skips`. Use the portal and recorder logs alongside those counters to confirm the backends that actually ran.
