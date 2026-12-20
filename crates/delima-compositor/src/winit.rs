//! Nested winit backend: host window, socket and presentation.
//!
//! Everything about *what* a frame contains lives in [`crate::scene`], and every
//! input action lives in [`crate::input`]; this module only translates host
//! events into those shared calls and presents the result through
//! `SwapBuffersWithDamageKHR`.
//!
//! Rendering is damage-driven through [`OutputDamageTracker`]: frames are only
//! submitted when something changed, so an idle desktop costs no GPU time.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use smithay::backend::input::TouchEvent;
use smithay::backend::input::{
    AbsolutePositionEvent, Axis, ButtonState, Event, InputEvent, KeyboardKeyEvent,
    PointerAxisEvent, PointerButtonEvent,
};
use smithay::backend::renderer::damage::OutputDamageTracker;
use smithay::backend::renderer::gles::GlesRenderer;
use smithay::backend::renderer::{Frame, Renderer};
use smithay::backend::winit as winit_backend;
use smithay::backend::winit::{WinitEvent, WinitInput};
use smithay::output::{Mode, PhysicalProperties, Scale, Subpixel};
use smithay::reexports::calloop::EventLoop;
use smithay::reexports::wayland_server::Display;
use smithay::utils::{Logical, Physical, Point, Rectangle, SERIAL_COUNTER, Size, Transform};
use smithay::wayland::socket::ListeningSocketSource;
use tracing::{info, warn};
use winit::dpi::LogicalSize;
use winit::window::{Window as WinitWindow, WindowAttributes};

use crate::snapping::Rect;
use crate::state::{ClientState, State};

/// Startup configuration.
pub struct Config {
    /// Commands to spawn once the socket is bound.
    pub spawn: Vec<String>,
    /// Launch `delima-shell --layer-shell` alongside the compositor.
    pub with_shell: bool,
    /// Wallpaper image forwarded to `delima-shell`.
    pub wallpaper: Option<PathBuf>,
    /// Requested socket name.
    pub socket: Option<PathBuf>,
    /// Scripted interactive verification, when requested.
    pub script: Option<crate::script::Script>,
    /// Phase 3.3 verification, when requested.
    pub verify: Option<crate::verify::Verify>,
    /// Capture one composited frame to this path, then exit.
    pub capture: Option<PathBuf>,
    /// Disable XWayland (`--no-xwayland`).
    pub no_xwayland: bool,
    /// Stop the compositor when a `--spawn` client terminates.
    pub exit_with_spawn: bool,
}

pub fn run(mut config: Config) -> Result<(), Box<dyn std::error::Error>> {
    let mut display: Display<State> = Display::new()?;

    let output = smithay::output::Output::new(
        "delima-nested".to_string(),
        PhysicalProperties {
            size: (0, 0).into(),
            subpixel: Subpixel::Unknown,
            make: "DELIMA".into(),
            model: "Nested".into(),
        },
    );
    let mode = Mode {
        size: (1920, 1080).into(),
        refresh: 60_000,
    };
    output.change_current_state(
        Some(mode),
        // GLES2 framebuffers are Y-inverted relative to Wayland coordinates.
        // Rendering with Flipped180 (as anvil's winit backend does) keeps
        // windows right-side-up; positions stay in logical space.
        Some(Transform::Flipped180),
        Some(Scale::Integer(1)),
        Some((0, 0).into()),
    );
    output.set_preferred(mode);
    output.create_global::<State>(&display.handle());

    let mut state = State::new(&display.handle(), output.clone());
    state.space_mut().map_output(&output, (0, 0));
    // Force the output-manager global to be initialized eagerly.
    let _ = state.output_manager_state();

    // Wayland socket: `wayland-N` in the runtime dir.
    let socket = match config.socket.as_ref().and_then(|p| p.to_str()) {
        Some(name) => ListeningSocketSource::with_name(name)?,
        None => ListeningSocketSource::new_auto()?,
    };
    let socket_name = socket.socket_name().to_string_lossy().into_owned();
    // NOTE: never overwrite our own `WAYLAND_DISPLAY`. The nested winit window
    // must attach to the *host* compositor; clients are pointed at our socket
    // explicitly when spawned.
    // SAFETY: single-threaded; only read later by this process.
    unsafe {
        std::env::set_var("DELIMA_WAYLAND_DISPLAY", &socket_name);
    }
    info!(socket = %socket_name, "Wayland socket bound");

    let mut event_loop: EventLoop<State> = EventLoop::try_new()?;
    let loop_handle = event_loop.handle();
    // Selection captures read their socket through the loop, not inline.
    state.install_clipboard_loop(loop_handle.clone());
    loop_handle.insert_source(socket, |stream, _, state: &mut State| {
        // The accepted stream inherits blocking mode, and every wayland send
        // goes out through it. `flush_clients` runs on this one thread, so a
        // client that stops reading (a busy GTK main loop, a paused process)
        // would fill its socket buffer and block the entire compositor inside
        // `writev` — freezing the desktop with no frame ever logged, because
        // the stall check is only reached after the flush returns. Wayland
        // itself is designed for non-blocking transports: the backend keeps
        // unsent bytes queued and reports `WouldBlock`, so nothing is lost.
        if let Err(error) = stream.set_nonblocking(true) {
            warn!(%error, "cannot make the client socket non-blocking");
            return;
        }
        match state
            .display_handle()
            .insert_client(stream, Arc::new(ClientState::default()))
        {
            Ok(_) => info!("client accepted"),
            Err(error) => warn!(%error, "failed to accept client"),
        }
    })?;

    // The host compositor shows this window in its own task switcher. A
    // default-attributes window carries no app id, so GNOME listed it as the
    // uninformative "Unknown" and its "not responding" dialog had no name to
    // show. Build the window explicitly: title for the task switcher, and a
    // Wayland app id/instance so the host can group it with its desktop entry.
    let mut attributes = base_attributes();
    attributes = wayland_name(attributes);
    let (mut backend, winit_loop) =
        winit_backend::init_from_attributes::<GlesRenderer>(attributes)?;

    // Advertise zwp_linux_dmabuf_v1 only when this renderer can actually sample
    // client dmabufs. Software GL (llvmpipe) advertises the formats but faults
    // inside libgallium when drawing a hardware-allocated buffer.
    let (dmabuf_supported, render_node, gpu_node, modifier_count) = {
        use smithay::backend::egl::EGLDevice;
        use smithay::backend::renderer::ImportDma;
        let renderer = backend.renderer();
        let formats: Vec<_> = renderer.dmabuf_formats().into_iter().collect();
        let texture_formats = renderer
            .egl_context()
            .display()
            .dmabuf_texture_formats()
            .clone()
            .into_iter()
            .count();
        let renderable = renderer
            .egl_context()
            .display()
            .dmabuf_render_formats()
            .clone()
            .into_iter()
            .count();
        // The EGL device knows whether it is the software device: Mesa sets
        // `EGL_MESA_device_software` on llvmpipe/softpipe only. The previous
        // `/proc/self/maps` heuristic looked for per-driver objects that
        // modern Mesa (one `libgallium-*.so` plus `libdril_dri.so`) and the
        // NVIDIA stack never load, so it misreported hardware as software.
        let software_env = crate::process::SoftwareEnv::from_process();
        let env_reason = software_env.reason();
        let mut render_node = String::new();
        let mut gpu_node = String::new();
        let egl_software = match EGLDevice::device_for_display(renderer.egl_context().display()) {
            Ok(device) => {
                let software = device.is_software();
                if let Ok(path) = device.render_device_path() {
                    render_node = path.display().to_string();
                }
                if let Ok(path) = device.drm_device_path() {
                    gpu_node = path.display().to_string();
                }
                info!(
                    software,
                    render_node = %render_node,
                    drm_node = %gpu_node,
                    "EGL device"
                );
                software
            }
            Err(error) => {
                // No EGL device query (some non-Mesa stacks). Only an
                // explicit software marker is trusted here: `libgallium`
                // alone says nothing about the driver behind it.
                warn!(%error, "EGL device query failed; using software markers");
                let maps = std::fs::read_to_string("/proc/self/maps").unwrap_or_default();
                match crate::process::maps_software_reason(&maps) {
                    Some(marker) => {
                        info!(marker, "software renderer marker in process maps");
                        true
                    }
                    None => false,
                }
            }
        };
        if let Some(reason) = env_reason {
            info!(reason, "software rendering forced by environment");
        }
        let software = egl_software || env_reason.is_some();
        let supported = !formats.is_empty() && texture_formats > 0 && renderable > 0 && !software;
        info!(
            formats = formats.len(),
            texture_formats, renderable, supported, software, "dmabuf capability"
        );
        let modifier_count = formats
            .iter()
            .map(|format| format.modifier)
            .collect::<std::collections::HashSet<_>>()
            .len();
        if supported {
            state.init_dmabuf_global(formats);
        } else {
            warn!("dmabuf disabled: renderer cannot sample client dmabufs");
        }
        crate::process::set_dmabuf_enabled(supported);
        (supported, render_node, gpu_node, modifier_count)
    };

    state.set_hardware_caps(crate::ipc::HardwareCapsRecord {
        backend: "winit".into(),
        gpu_node,
        render_node,
        // The nested backend has no planes, CRTC or scanout path of its own.
        atomic: false,
        hardware_cursor: false,
        direct_scanout: false,
        dmabuf: dmabuf_supported,
        overlay_planes: 0,
        cursor_planes: 0,
        modifiers: modifier_count as u32,
    });

    let size = backend.window_size();
    info!(width = size.w, height = size.h, "host window size");
    update_output_mode(&state, size);
    state.reconcile_output_work_area(size.w, size.h);
    publish_winit_monitor(&mut state, size);
    crate::xwayland::init(
        &mut state,
        loop_handle.clone(),
        config.no_xwayland,
        &socket_name,
    );

    let start = Instant::now();

    let exit_signal = event_loop.get_signal();
    for command in &config.spawn {
        crate::process::spawn_with_exit(
            command,
            &socket_name,
            config.exit_with_spawn.then(|| exit_signal.clone()),
        );
    }

    // IPC seam: the shell connects here to control workspaces and to ask
    // the compositor to open its drawer.
    let ipc_server = match crate::ipc::Server::bind(&crate::ipc::default_socket_path()) {
        Ok(server) => {
            info!(path = %server.path().display(), "IPC socket bound");
            Some(server)
        }
        Err(error) => {
            warn!(%error, "failed to bind IPC socket");
            None
        }
    };

    // Wake the loop when the shell connects or sends a command.
    if let Some(server) = ipc_server.as_ref() {
        match server.try_clone_fd() {
            Ok(fd) => {
                loop_handle.insert_source(
                    smithay::reexports::calloop::generic::Generic::new(
                        fd,
                        smithay::reexports::calloop::Interest::READ,
                        smithay::reexports::calloop::Mode::Level,
                    ),
                    |_, _, _state: &mut State| {
                        Ok(smithay::reexports::calloop::PostAction::Continue)
                    },
                )?;
            }
            Err(error) => warn!(%error, "failed to register IPC listener"),
        }
    }

    let capture_path = crate::capture_stream::default_socket_path();
    match state.bind_capture_stream(&capture_path) {
        Ok(()) => {
            info!(path = %capture_path.display(), "capture stream socket bound");
            if let Some(fd) = state.capture_stream_fd() {
                if let Err(error) = loop_handle.insert_source(
                    smithay::reexports::calloop::generic::Generic::new(
                        fd,
                        smithay::reexports::calloop::Interest::READ,
                        smithay::reexports::calloop::Mode::Level,
                    ),
                    |_, _, _state: &mut State| {
                        Ok(smithay::reexports::calloop::PostAction::Continue)
                    },
                ) {
                    warn!(%error, "failed to register capture stream listener");
                }
            }
        }
        Err(error) => {
            warn!(%error, path = %capture_path.display(), "failed to bind capture stream socket")
        }
    }

    crate::process::publish_activation_environment(&socket_name, None);
    if config.with_shell {
        if config.verify.is_some() {
            // The verification clicks launcher chrome by name; the shell
            // publishes the rectangles after each paint. Set before the shell
            // starts so it inherits the path.
            // SAFETY: single-threaded; only the spawned child reads it.
            unsafe {
                std::env::set_var(crate::verify::PROBE_ENV, crate::verify::PROBE_PATH);
            }
        }
        crate::process::launch_shell(&socket_name, config.wallpaper.as_deref());
        crate::process::launch_polkit_agent(&socket_name);
    }

    let script = config.script.take();

    // Event driven: the Wayland backend's poll fd wakes the loop exactly when a
    // client has requests, so an idle desktop performs no periodic wakeups.
    let display_fd = display
        .backend()
        .poll_fd()
        .try_clone_to_owned()
        .map_err(|error| format!("failed to duplicate the Wayland poll fd: {error}"))?;
    loop_handle.insert_source(
        smithay::reexports::calloop::generic::Generic::new(
            display_fd,
            smithay::reexports::calloop::Interest::READ,
            smithay::reexports::calloop::Mode::Level,
        ),
        |_, _, _state: &mut State| Ok(smithay::reexports::calloop::PostAction::Continue),
    )?;

    let redraw_gate = std::rc::Rc::new(RedrawGate::new());
    let redraw_for_winit = redraw_gate.clone();

    loop_handle.insert_source(winit_loop, move |event, _, state: &mut State| match event {
        WinitEvent::Resized { size, .. } => {
            update_output_mode(state, size);
            // Layer surfaces are laid out against the output size, so a resize
            // must re-arrange them or they keep the old (stale) geometry. The
            // helper also keeps a mounted panel's exclusive zone, so a resize
            // never leaves windows extending behind it.
            state.reconcile_output_work_area(size.w, size.h);
            publish_winit_monitor(state, size);
            state.broadcast_monitors();
            // The first real window size fixes the output; while no input
            // has moved the pointer, park the initial cursor at center.
            state.recenter_initial_pointer();
            redraw_for_winit.mark_dirty();
        }
        WinitEvent::Input(event) => {
            handle_input(state, event);
            redraw_for_winit.mark_dirty();
        }
        WinitEvent::Redraw => {
            redraw_for_winit.on_host_redraw();
        }
        WinitEvent::Focus(focused) => {
            crate::input::handle_host_focus(state, focused);
            redraw_for_winit.mark_dirty();
        }
        WinitEvent::CloseRequested => {
            state.cleanup_thumbnails();
            state.cleanup_capture_stream();
            std::process::exit(0);
        }
    })?;

    if let Ok(report) = std::env::var("DELIMA_INPUT_PROBE") {
        crate::input_probe::InputProbe {
            report: PathBuf::from(report),
        }
        .install(&loop_handle)?;
    }
    if let Some(script) = script {
        script.install(&loop_handle, socket_name.clone())?;
    }
    if let Some(verify) = config.verify.take() {
        verify.install(&loop_handle, socket_name.clone())?;
    }

    // Capture waits for the scene to settle: clients need a few frames to map
    // before the first frame is composed.
    let mut capture = config.capture.take();
    // `--capture` exits after writing its frame; a capture requested by the
    // `--verify` script keeps the compositor running for the next phase.
    let mut capture_exits = capture.is_some();
    let capture_delay = std::env::var("DELIMA_CAPTURE_DELAY_MS")
        .ok()
        .and_then(|value| value.parse().ok())
        .map_or(Duration::from_millis(1500), Duration::from_millis);
    let mut damage_tracker = OutputDamageTracker::from_output(state.output());
    let mut tracker_size = size;
    let mut lock_generation = state.session_lock_generation();
    let mut host_cursor_visible = true;
    // The nested backend presents synchronously on `submit()`, so presentation
    // feedback answers immediately with `CLOCK_MONOTONIC` and the mode refresh.
    let mut presentation_seq: u64 = 0;

    // Shared with the bare-metal backend: the frame shader and the window
    // texture caches live in one place so both draw identical windows.
    let mut scene = crate::scene::Scene::new(backend.renderer());

    let anim_loop_handle = loop_handle.clone();
    let anim_timer_armed = std::rc::Rc::new(std::cell::Cell::new(false));
    // One-shot wakeup used only while a frame callback is still outstanding.
    let wakeup_handle = loop_handle.clone();
    let frame_wakeup_armed = std::rc::Rc::new(std::cell::Cell::new(false));
    let touch_motion_wakeup_armed = std::rc::Rc::new(std::cell::Cell::new(false));
    let capture_timer_handle = loop_handle.clone();
    let capture_timer_armed = std::rc::Rc::new(std::cell::Cell::new(false));

    // Kick off the initial host redraw once winit is configured.
    if redraw_gate.take_redraw_request() {
        backend.window().request_redraw();
    }

    event_loop.run(None, &mut state, move |state| {
        // A dispatch that takes long enough to notice is a stall the host sees
        // as an unresponsive window. Surface it with the frame timing so a
        // regression is diagnosable instead of looking like a client hang.
        let dispatch_started = Instant::now();
        state.tick_camera_animation(Instant::now());
        state.tick_window_animations(Instant::now());
        // Buffered synthetic touch motion (4 ms per-slot cap) is written
        // before the frame that follows; camera/window animation ticks above
        // are the only work that precedes it.
        if let Some(deadline) = state.flush_pending_touch_motion(Instant::now()) {
            schedule_touch_motion_wake(
                &wakeup_handle,
                &touch_motion_wakeup_armed,
                deadline,
            );
        }
        if state.is_camera_animating() || state.is_window_animating() {
            redraw_gate.mark_dirty();
        }
        // 1. Flush client traffic first so buffers are ready to render.
        if matches!(display.dispatch_clients(state), Ok(count) if count > 0) {
            redraw_gate.mark_dirty();
        }
        let _ = display.flush_clients();

        // Service the shell IPC seam (accept, poll, broadcast).
        if let Some(server) = ipc_server.as_ref() {
            let clients = server.accept();
            if !clients.is_empty() {
                state.add_ipc_clients(clients);
                redraw_gate.mark_dirty();
            }
        }
        for command in state.poll_ipc() {
            state.broadcast(&command);
            redraw_gate.mark_dirty();
        }
        while let Some(entry) = state.take_monitor_apply() {
            apply_winit_monitor(state, &entry);
            redraw_gate.mark_dirty();
        }
        // The taskbar snapshot is only sent when the desktop actually changed,
        // so an idle session performs no IPC writes at all.
        if state.ipc_dirty() {
            redraw_gate.mark_dirty();
            state.broadcast_state();
        }
        state.tick_session_lock();
        let generation = state.session_lock_generation();
        if generation != lock_generation {
            lock_generation = generation;
            // Lock transitions replace the entire scene; reset damage history
            // so no desktop pixel can survive behind the fallback.
            damage_tracker = OutputDamageTracker::from_output(state.output());
            redraw_gate.mark_dirty();
        }
        if state.take_needs_redraw() {
            redraw_gate.mark_dirty();
        }

        // Import pending dmabufs independently of host `Redraw` throttling
        // so clients committing dmabufs are never stalled when occluded.
        let pending_dmabufs = state.take_pending_dmabufs();
        if !pending_dmabufs.is_empty() {
            use smithay::backend::renderer::ImportDma;
            let renderer = backend.renderer();
            for (dmabuf, notifier) in pending_dmabufs {
                match renderer.import_dmabuf(&dmabuf, None) {
                    Ok(_) => {
                        let _ = notifier.successful::<State>();
                    }
                    Err(error) => {
                        warn!(%error, "dmabuf import failed");
                        notifier.failed();
                    }
                }
            }
            redraw_gate.mark_dirty();
        }

        // Keep the host cursor in sync with what the compositor wants to show.
        // The accent touch reticle is drawn by the compositor scene, so the
        // host cursor is hidden only while that reticle is active; normal
        // cursor rendering continues during session lock.
        let reticle_active = state.keymapper_touch_reticle().is_some();
        let visible = !reticle_active;
        if host_cursor_visible != visible {
            backend.window().set_cursor_visible(visible);
            host_cursor_visible = visible;
        }
        if visible
            && let Some(icon) = state.desired_cursor()
        {
            backend.window().set_cursor(icon);
        }

        let size = backend.window_size();
        if size.w <= 0 || size.h <= 0 {
            // Even with nothing to draw, reply to clients so a configure
            // queued during input is never left waiting (that is the freeze).
            crate::scene::deliver_frame_callbacks(state, start.elapsed());
            let _ = display.flush_clients();
            return;
        }
        // Refresh the SSD titlebar cache before anything reads it. Only bars
        // whose title, focus, width, snap or hover state changed rasterize.
        state.refresh_ssd();
        // The refresh may have polled overlay.conf or rasterized a new FPS
        // label; consume its redraw flag before the host frame decision.
        if state.take_needs_redraw() {
            redraw_gate.mark_dirty();
        }
        // On-demand workspace thumbnails. Only a shell request (the overview
        // opening) reaches this path; an idle desktop captures nothing.
        // Readback leaves Mesa on `EGL_NO_SURFACE`; the host window surface is
        // re-bound by `backend.bind()` below before `submit()`, so the swap
        // still targets the real framebuffer.
        {
            let frame_program = scene.frame_program().cloned();
            let renderer = backend.renderer();
            crate::scene::capture_thumbnails(state, renderer, frame_program.as_ref());
            if state.keymapper_pixel_sampling_pending() {
                let scale = state.output().current_scale().fractional_scale();
                crate::scene::service_keymapper_pixel_samples(
                    state,
                    renderer,
                    &mut scene,
                    (0, 0).into(),
                    Size::from((size.w, size.h)),
                    scale,
                );
            }
            crate::scene::capture_pending_screenshot(
                state,
                renderer,
                &mut scene,
                (0, 0).into(),
                Size::from((size.w, size.h)),
            );
            let mut pipeline = std::mem::take(&mut state.capture_pipeline);
            pipeline.begin_tick(state);
            let _ = crate::screencopy::service_pending(
                state,
                renderer,
                &mut scene,
                &mut pipeline,
            );
            let _ = crate::capture_stream::tick(state, renderer, &mut scene, &mut pipeline);
            let _ = crate::image_copy_capture::service_pending(
                state,
                renderer,
                &mut scene,
                &mut pipeline,
            );
            let pipeline_tick = pipeline.finish_tick();
            state.capture_pipeline = pipeline;
            if let Some(delay) = pipeline_tick.next_wake {
                crate::capture_stream::arm_wakeup(state, delay);
            }
            // Refresh the frame kept for each live window's close animation.
            // Only windows whose pixels changed since the last capture are
            // rendered, and only at most once per `CLOSE_CACHE_INTERVAL`, so an
            // idle desktop costs nothing here.
            crate::scene::capture_close_cache(state, renderer, frame_program.as_ref());
            // Freeze any window that closed since the last frame, before its
            // buffers are released, so the close animation has pixels to show.
            crate::scene::capture_closing_snapshots(state, renderer, frame_program.as_ref());
        }
        if size != tracker_size {
            tracker_size = size;
            damage_tracker = OutputDamageTracker::from_output(state.output());
            redraw_gate.mark_dirty();
        }

        let windows = state.visible_window_stack();

        // 3. Draw. `--capture` waits for the scene to settle: clients need a
        //    few frames to map first. The delay is overridable.
        if capture.is_none()
            && let Some(path) = state.take_capture_request()
        {
            capture = Some(path);
            capture_exits = false;
            redraw_gate.mark_dirty();
        }
        // A request-driven capture may legitimately have no windows on screen
        // (the verification hides them to photograph the bare backdrop), while
        // `--capture` waits for a client to map first.
        // A closing window is gone from the space but still on screen as a
        // shrinking snapshot, so it must not make the capture wait forever.
        let capture_due = capture.is_some()
            && start.elapsed() > capture_delay
            && (!windows.is_empty() || !capture_exits || state.is_window_animating());
        if capture_due {
            redraw_gate.mark_dirty();
        } else if capture.is_some() && !capture_timer_armed.get() {
            let wait = capture_delay
                .saturating_sub(start.elapsed())
                .max(Duration::from_millis(16));
            capture_timer_armed.set(true);
            let armed = capture_timer_armed.clone();
            let _ = capture_timer_handle.insert_source(
                smithay::reexports::calloop::timer::Timer::from_duration(wait),
                move |_, _, state: &mut State| {
                    armed.set(false);
                    state.mark_needs_redraw();
                    smithay::reexports::calloop::timer::TimeoutAction::Drop
                },
            );
        }

        // Only bind/submit the host window surface when winit delivered
        // `WinitEvent::Redraw`; calling `backend.submit()` back-to-back before
        // the host releases the previous frame callback blocks Mesa inside
        // `SwapBuffersWithDamageKHR` (`wl_display_dispatch_queue`).
        let present_due = redraw_gate.take_host_ready();
        let mut submitted_damage = None;
        let mut frame_lock_transition: Option<u64> = None;
        let mut exit_after_capture = false;
        let mut offscreen_target: Option<smithay::backend::renderer::gles::GlesTexture> = None;
        let mut frame_presentation: Option<smithay::desktop::utils::OutputPresentationFeedback> = None;
        if present_due || capture_due {
            'draw: {
                let (renderer, mut framebuffer) = if present_due {
                    match backend.bind() {
                        Ok(parts) => parts,
                        Err(error) => {
                            warn!(%error, "failed to bind renderer");
                            break 'draw;
                        }
                    }
                } else {
                    use smithay::backend::renderer::{Bind, Offscreen};
                    let renderer = backend.renderer();
                    let buffer_size = Size::<i32, smithay::utils::Buffer>::from((size.w, size.h));
                    let target = match renderer
                        .create_buffer(smithay::backend::allocator::Fourcc::Argb8888, buffer_size)
                    {
                        Ok(target) => target,
                        Err(error) => {
                            warn!(%error, "failed to allocate offscreen capture buffer");
                            break 'draw;
                        }
                    };
                    let target_ref = offscreen_target.insert(target);
                    match renderer.bind(target_ref) {
                        Ok(framebuffer) => (renderer, framebuffer),
                        Err(error) => {
                            warn!(%error, "failed to bind offscreen capture buffer");
                            break 'draw;
                        }
                    }
                };

                let physical_size: Size<i32, Physical> = Size::from((size.w, size.h));
                if present_due {
                    frame_lock_transition = state.session_lock_pending_transition(state.output());
                }

                if capture.is_some() {
                    // A capture needs a frame even when nothing was damaged, so
                    // it draws the whole scene instead of a damage-tracked one.
                    // It uses the same element list as the real paths, so a
                    // captured frame is exactly what the desktop shows.
                    let mut elements = scene.scene_elements(state, renderer, physical_size);
                    let reticles =
                        winit_reticle_elements(state, renderer, &mut scene, physical_size);
                    if !reticles.is_empty() {
                        elements.splice(0..0, reticles);
                    }
                    let full = Rectangle::from_size(physical_size);
                    if let Ok(mut frame) = Renderer::render(
                        renderer,
                        &mut framebuffer,
                        physical_size,
                        Transform::Flipped180,
                    ) {
                        let _ = frame.clear(crate::scene::BACKDROP, &[full]);
                        let _ = smithay::backend::renderer::utils::draw_render_elements(
                            &mut frame,
                            1.0,
                            &elements,
                            &[full],
                        );
                        submitted_damage = Some(vec![full]);
                        let _ = frame.finish();
                    }
                } else {
                    // Build the scene ourselves instead of using
                    // `Space::render_elements_for_output`.
                    //
                    // That helper positions a layer surface at `surface.bbox().loc`
                    // plus the output origin, which is `(0, 0)` for every surface:
                    // the layer map's own geometry (what `layer_target_under` hit
                    // tests against) is ignored. The bottom panel is anchored to
                    // the bottom edge, so it was drawn at `y = 0` while clicks went
                    // to `y = 666`. Positioning from `layer_geometry_of` makes the
                    // render agree with hit testing for every layer.
                    let mut elements = scene.scene_elements(state, renderer, physical_size);
                    let reticles =
                        winit_reticle_elements(state, renderer, &mut scene, physical_size);
                    if !reticles.is_empty() {
                        elements.splice(0..0, reticles);
                    }
                    if let Some((damage, states)) = crate::scene::render_damaged_with_states(
                        &mut damage_tracker,
                        renderer,
                        &mut framebuffer,
                        &elements,
                    ) {
                        submitted_damage = Some(damage);
                        frame_presentation = Some(
                            state.take_presentation_feedback(state.output(), &states),
                        );
                    }
                }

                if capture_due && let Some(path) = capture.take() {
                    crate::scene::write_capture(
                        renderer,
                        &framebuffer,
                        Size::from((size.w, size.h)),
                        &path,
                    );
                    // `map_texture` inside `read_framebuffer` switches EGL to
                    // `EGL_NO_SURFACE`; restore the window surface before
                    // `backend.submit()` calls `eglSwapBuffersWithDamageKHR`.
                    if present_due
                        && let Ok(frame) = Renderer::render(
                            renderer,
                            &mut framebuffer,
                            physical_size,
                            Transform::Flipped180,
                        )
                    {
                        let _ = frame.finish();
                    }
                    exit_after_capture = capture_exits;
                }
            }
        }
        drop(offscreen_target);

        if exit_after_capture {
            state.cleanup_thumbnails();
            state.cleanup_capture_stream();
            std::process::exit(0);
        }

        // Present first, then answer frame callbacks: a callback tells the
        // client its frame reached the host, and it must never be sent for a
        // frame that is still queued behind the swap.
        //
        // `take_host_ready` no longer clears `dirty` on its own. A frame that
        // was consumed but could not be drawn or submitted (bind/render error,
        // or no damage at all) keeps the gate dirty, so the request below arms
        // another host redraw instead of sleeping forever on a stale frame.
        let mut frame_complete = false;
        if present_due {
            match submitted_damage.as_deref() {
                Some(damage) if !damage.is_empty() => {
                    // `submit()` is the only unbounded FFI call in this
                    // loop: it reaches `eglSwapBuffersWithDamageKHR`. Smithay
                    // initialises the winit surface with `vsync: false`
                    // (`eglSwapInterval(0)`), so the swap does not wait for a
                    // host frame callback and this normally returns at once.
                    // It can still block if the host stops releasing buffers
                    // while paused or occluded, which would stall this thread
                    // and with it the reply to the host's `xdg_wm_base.ping`.
                    // Measure it so such a stall is named instead of being
                    // mistaken for a client hang.
                    let swap_started = Instant::now();
                    let swapped = backend.submit(Some(damage));
                    let swap = swap_started.elapsed();
                    if swap > Duration::from_millis(250) {
                        warn!(ms = swap.as_millis(), "host swap stalled");
                    }
                    if let Err(error) = swapped {
                        warn!(%error, "failed to submit frame");
                        redraw_gate.mark_dirty();
                    } else {
                        // The nested host has no VRR/direct-scanout path; every
                        // submitted frame is a composed presentation.
                        state.record_presented_frame(
                            Instant::now(),
                            crate::fps_overlay::PresentationMode::Composited,
                        );
                        if let Some(transition) = frame_lock_transition {
                            let output = state.output().clone();
                            state.lock_confirm_output(&output, transition);
                        }
                        frame_complete = true;
                    }
                }
                // Nothing damaged: the host frame did all it could; the
                // compositor must not spin for a pixel-identical frame.
                Some(_) => frame_complete = true,
                // The draw block bailed out before producing a frame.
                None => redraw_gate.mark_dirty(),
            }
        }
        if frame_complete {
            redraw_gate.frame_presented();
        }
        // Present the feedback for the frame that just reached the host.
        if let Some(feedback) = frame_presentation {
            let mode = state
                .output()
                .current_mode()
                .unwrap_or(smithay::output::Mode {
                    size: (1920, 1080).into(),
                    refresh: 60_000,
                });
            presentation_seq = presentation_seq.wrapping_add(1);
            let time = smithay::utils::Clock::<smithay::utils::Monotonic>::new().now();
            let interval = Duration::from_nanos(
                1_000_000_000_000u64 / u64::from(mode.refresh.max(1) as u32),
            );
            let mut feedback = feedback;
            feedback.presented(
                time,
                smithay::wayland::presentation::Refresh::fixed(interval),
                presentation_seq,
                smithay::reexports::wayland_protocols::wp::presentation_time::server::wp_presentation_feedback::Kind::Vsync,
            );
        }

        crate::scene::deliver_frame_callbacks(state, start.elapsed());
        let _ = display.flush_clients();
        // A client can queue a callback during the flush above (its commit is
        // processed by the next dispatch). Re-iterate once, on a short timer,
        // so that callback is answered even if the commit itself produced no
        // damage the backend would wake for. The timer exists only while a
        // callback is actually outstanding, so an idle desktop still sleeps.
        if crate::state::has_pending_frame_callbacks(state) && !frame_wakeup_armed.get() {
            frame_wakeup_armed.set(true);
            let armed = frame_wakeup_armed.clone();
            let _ = wakeup_handle.insert_source(
                smithay::reexports::calloop::timer::Timer::from_duration(Duration::from_millis(2)),
                move |_, _, _state: &mut State| {
                    armed.set(false);
                    smithay::reexports::calloop::timer::TimeoutAction::Drop
                },
            );
        }

        // Arm a 16ms frame timer strictly while a snap or window animation
        // runs; once settled, the timer drops so an idle desktop performs zero
        // polling and zero wakeups.
        if (state.is_camera_animating() || state.is_window_animating()) && !anim_timer_armed.get() {
            anim_timer_armed.set(true);
            let armed = anim_timer_armed.clone();
            let _ = anim_loop_handle.insert_source(
                smithay::reexports::calloop::timer::Timer::from_duration(Duration::from_millis(16)),
                move |_, _, state: &mut State| {
                    let now = Instant::now();
                    state.tick_camera_animation(now);
                    state.tick_window_animations(now);
                    if state.is_camera_animating() || state.is_window_animating() {
                        smithay::reexports::calloop::timer::TimeoutAction::ToDuration(
                            Duration::from_millis(16),
                        )
                    } else {
                        armed.set(false);
                        smithay::reexports::calloop::timer::TimeoutAction::Drop
                    }
                },
            );
        }
        if state.is_camera_animating() || state.is_window_animating() {
            redraw_gate.mark_dirty();
        }
        if redraw_gate.take_redraw_request() {
            backend.window().request_redraw();
        }
        let dispatch = dispatch_started.elapsed();
        if dispatch > Duration::from_millis(250) {
            warn!(
                ms = dispatch.as_millis(),
                windows = windows.len(),
                "slow frame: dispatch stalled"
            );
        }
    })?;

    Ok(())
}

/// Host redraw gate preventing back-to-back `SwapBuffersWithDamageKHR` calls
/// before `winit` receives the previous frame's Wayland callback.
struct RedrawGate {
    host_ready: std::cell::Cell<bool>,
    dirty: std::cell::Cell<bool>,
    requested: std::cell::Cell<bool>,
}

impl RedrawGate {
    fn new() -> Self {
        Self {
            host_ready: std::cell::Cell::new(false),
            dirty: std::cell::Cell::new(true),
            requested: std::cell::Cell::new(false),
        }
    }

    fn on_host_redraw(&self) {
        self.host_ready.set(true);
        self.requested.set(false);
    }

    fn mark_dirty(&self) {
        self.dirty.set(true);
    }

    fn take_host_ready(&self) -> bool {
        self.host_ready.replace(false)
    }

    /// Marks the frame as presented and clears its pending damage.
    ///
    /// Called only after `backend.submit()` succeeded (or when the frame
    /// genuinely had no damage): clearing `dirty` while the frame was merely
    /// consumed would leave the loop with no pending redraw to request.
    fn frame_presented(&self) {
        self.dirty.set(false);
        // A presented frame answers the outstanding request, whether it was
        // drawn through the host path or an offscreen capture. Nothing else
        // clears this flag, so a dropped host `Redraw` would otherwise wedge
        // `take_redraw_request` and stop the window ever updating again.
        self.requested.set(false);
    }

    fn take_redraw_request(&self) -> bool {
        if self.dirty.get() && !self.host_ready.get() && !self.requested.get() {
            self.requested.set(true);
            true
        } else {
            false
        }
    }
}

/// Arms a one-shot wakeup for the latest buffered synthetic touch motion.
fn schedule_touch_motion_wake(
    handle: &smithay::reexports::calloop::LoopHandle<'static, State>,
    armed: &std::rc::Rc<std::cell::Cell<bool>>,
    deadline: Instant,
) {
    if armed.replace(true) {
        return;
    }
    let flag = armed.clone();
    let inserted = handle.insert_source(
        smithay::reexports::calloop::timer::Timer::from_deadline(deadline),
        move |_, _, _state: &mut State| {
            flag.set(false);
            smithay::reexports::calloop::timer::TimeoutAction::Drop
        },
    );
    if inserted.is_err() {
        armed.set(false);
    }
}

/// Publishes one truthful `WINIT-1` monitor record for the nested window.
fn publish_winit_monitor(state: &mut State, size: Size<i32, Physical>) {
    let mode = state.output().current_mode().unwrap_or(Mode {
        size,
        refresh: 60_000,
    });
    let scale = state.output().current_scale().fractional_scale();
    let width = mode.size.w.max(0) as u32;
    let height = mode.size.h.max(0) as u32;
    let refresh_mhz = mode.refresh.max(0) as u32;
    state.sync_xwayland_outputs();
    state.set_monitors(vec![crate::ipc::MonitorRecord {
        connector: "WINIT-1".into(),
        make_model: "DELIMA Nested".into(),
        enabled: true,
        width,
        height,
        refresh_mhz,
        scale_milli: (scale * 1000.0).round().max(0.0) as u32,
        x: 0,
        y: 0,
        physical_mm: (0, 0),
        modes: vec![crate::ipc::MonitorMode {
            width,
            height,
            refresh_mhz,
            preferred: true,
        }],
    }]);
}

/// Applies an `ApplyMonitor` request as far as a nested window allows.
///
/// The host owns the window size, so a mode or enabled change is a graceful
/// no-op; the request is still persisted so the intent survives into a DRM
/// session, and the record stays truthful about what is on screen.
fn apply_winit_monitor(state: &mut State, entry: &crate::monitors::MonitorEntry) {
    let current = state
        .output()
        .current_mode()
        .map_or((1280, 800), |mode| (mode.size.w, mode.size.h));
    if !entry.enabled {
        info!(
            connector = %entry.connector,
            "nested output cannot be disabled; keeping WINIT-1 enabled"
        );
    }
    if (entry.width, entry.height) != current {
        info!(
            connector = %entry.connector,
            requested = %format!("{}x{}", entry.width, entry.height),
            current = %format!("{}x{}", current.0, current.1),
            "nested window size is owned by the host; ignoring the mode"
        );
    }
    if entry.scale_milli != crate::monitors::DEFAULT_SCALE_MILLI {
        info!(
            connector = %entry.connector,
            scale_milli = entry.scale_milli,
            "nested backend keeps a 1.0x host scale"
        );
    }
    let path = crate::monitors::default_config_path();
    if let Err(error) = crate::monitors::MonitorConfigFile::save_entry(&path, entry) {
        warn!(%error, path = %path.display(), "failed to save monitors.conf");
    }
    let size = Size::<i32, Physical>::from(current);
    publish_winit_monitor(state, size);
    state.broadcast_monitors();
}

/// Publishes the nested window size to clients.
fn update_output_mode(state: &State, size: Size<i32, Physical>) {
    let mode = Mode {
        size,
        refresh: 60_000,
    };
    // Re-assert the transform on every resize for the same GLES2 reason as at
    // startup; changing only the mode would leave the output inconsistent.
    state.output().change_current_state(
        Some(mode),
        Some(Transform::Flipped180),
        None,
        Some((0, 0).into()),
    );
}

/// Dispatches a winit input event to the seat.
fn handle_input(state: &mut State, event: InputEvent<WinitInput>) {
    match event {
        InputEvent::Keyboard { event } => {
            let Some(keyboard) = state.seat().get_keyboard() else {
                return;
            };
            let key_state = event.state();
            let _ = keyboard.input::<(), _>(
                state,
                event.key_code(),
                key_state,
                SERIAL_COUNTER.next_serial(),
                event.time() as u32,
                |data, modifiers, keysym| {
                    crate::input::shortcut(data, modifiers, keysym, key_state)
                },
            );
        }
        InputEvent::PointerMotionAbsolute { event } => {
            let mode = state
                .output()
                .current_mode()
                .map_or_else(|| Size::from((1920, 1080)), |mode| mode.size);
            let logical: Size<i32, Logical> = (mode.w, mode.h).into();
            let location = event.position_transformed(logical);
            let location = Point::from((location.x, location.y));
            // Nested winit reports absolute host-window coordinates; the
            // logical delta between successive raw positions is the motion
            // relative listeners (and locked-pointer games) consume.
            let delta = state.track_raw_pointer_motion(location);
            let relative = smithay::input::pointer::RelativeMotionEvent {
                delta,
                delta_unaccel: delta,
                utime: event.time(),
            };
            crate::input::pointer_motion_with_relative(state, location, Some(relative));

            // Keep keyboard focus following the window under the pointer only
            // on click; motion alone must not steal focus.
        }
        InputEvent::PointerAxis { event } => {
            // Wheel ticks report only `amount_v120`; touchpads report only
            // `amount`. Both are forwarded so either device scrolls, and the
            // continuous axes stay zero when the backend has nothing to say
            // (an axis with no value is not sent at all).
            let horizontal = event.amount(Axis::Horizontal).unwrap_or(0.0);
            let vertical = event.amount(Axis::Vertical).unwrap_or(0.0);
            let discrete = event.amount_v120(Axis::Horizontal).is_some()
                || event.amount_v120(Axis::Vertical).is_some();
            let v120 = discrete.then(|| {
                (
                    event
                        .amount_v120(Axis::Horizontal)
                        .map_or(0, |value| value.round() as i32),
                    event
                        .amount_v120(Axis::Vertical)
                        .map_or(0, |value| value.round() as i32),
                )
            });
            // A wheel tick carries no continuous amount; without this the
            // client would receive a v120-only frame, which GTK4 ignores for
            // scrolling, so give it the matching 15-unit step.
            let (horizontal, vertical) = if discrete && horizontal == 0.0 && vertical == 0.0 {
                v120.map_or((horizontal, vertical), |(h, v)| {
                    (f64::from(h) / 8.0, f64::from(v) / 8.0)
                })
            } else {
                (horizontal, vertical)
            };
            crate::input::dispatch_pointer_axis(
                state,
                horizontal,
                vertical,
                discrete,
                v120,
                Some(event.source()),
                (
                    event.relative_direction(Axis::Horizontal),
                    event.relative_direction(Axis::Vertical),
                ),
                event.time() as u32,
            );
        }
        InputEvent::PointerButton { event } => {
            // Only an explicit Alt+drag starts a compositor grab; a plain click
            // belongs to the client (buttons, lists, switches). The shared
            // handler also owns SSD press/release consumption and timestamps.
            crate::input::pointer_button_event(
                state,
                event.button_code(),
                event.state() == ButtonState::Pressed,
                event.time() as u32,
                true,
            );
        }
        InputEvent::TouchDown { event } => {
            let location = touch_position(state, &event);
            crate::input::touch_down(state, event.slot(), location, event.time() as u32);
        }
        InputEvent::TouchMotion { event } => {
            let location = touch_position(state, &event);
            crate::input::touch_motion(state, event.slot(), location, event.time() as u32);
        }
        InputEvent::TouchUp { event } => {
            crate::input::touch_up(state, event.slot(), event.time() as u32);
        }
        InputEvent::TouchCancel { .. } => crate::input::touch_cancel(state),
        // The winit backend emits no touch frames, so each event is its own.
        InputEvent::TouchFrame { .. } => crate::input::touch_frame(state),
        _ => {}
    }
}

/// Compositor-drawn accent reticle elements for the nested scene.
///
/// Normal system/client cursors remain host-drawn; only the stealth touch
/// reticle is rendered into the scene while it is active.
fn winit_reticle_elements(
    state: &State,
    renderer: &mut GlesRenderer,
    scene: &mut crate::scene::Scene,
    size: Size<i32, Physical>,
) -> Vec<crate::scene::UiElement> {
    let Some(reticle) = state.keymapper_touch_reticle() else {
        return Vec::new();
    };
    let pointer = state.pointer_location() - state.output().current_location().to_f64();
    let scale = state.output().current_scale().fractional_scale();
    if !crate::kms::cursor_pointer_inside(pointer, size, scale) {
        return Vec::new();
    }
    crate::kms::cursor_elements(
        renderer,
        state.cursor_status(),
        pointer,
        scale,
        &mut scene.capture_cursor_cache,
        Some(reticle),
    )
}

/// Maps a nested touch event onto the global logical desktop.
fn touch_position(
    state: &State,
    event: &impl smithay::backend::input::AbsolutePositionEvent<WinitInput>,
) -> Point<f64, Logical> {
    let mode = state
        .output()
        .current_mode()
        .map_or_else(|| Size::from((1920, 1080)), |mode| mode.size);
    let logical: Size<i32, Logical> = (mode.w, mode.h).into();
    let location = event.position_transformed(logical);
    Point::from((location.x, location.y))
}

/// Attributes for the nested host window.
///
/// `smithay::backend::winit::init` hard-codes the title "Smithay" and passes no
/// app id, which is why GNOME listed the compositor as "Unknown" and its
/// "not responding" dialog had no name to show.
fn base_attributes() -> WindowAttributes {
    WinitWindow::default_attributes()
        .with_inner_size(LogicalSize::new(1280.0, 800.0))
        .with_title("DELIMA Compositor")
        .with_visible(true)
}

/// Sets the Wayland app id/instance so the host can group the window with its
/// desktop entry and name it in dialogs. X11 has no equivalent, so the
/// attribute is a no-op there.
#[cfg(all(unix, not(target_arch = "wasm32")))]
fn wayland_name(attributes: WindowAttributes) -> WindowAttributes {
    use winit::platform::wayland::WindowAttributesExtWayland as _;
    attributes.with_name("delima-compositor", "delima-compositor")
}

#[cfg(not(all(unix, not(target_arch = "wasm32"))))]
fn wayland_name(attributes: WindowAttributes) -> WindowAttributes {
    attributes
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::{
        BTN_LEFT, BTN_RIGHT, pointer_axis, pointer_button, pointer_motion,
        release_stale_pointer_state,
    };
    use crate::scene::{
        THUMB_MAX_H, THUMB_MAX_W, rectangles_overlap, thumbnail_fit, thumbnail_scale,
    };
    use smithay::backend::input::KeyState;
    use smithay::input::keyboard::FilterResult;
    use smithay::output::{Mode, Output, PhysicalProperties, Subpixel};
    use smithay::reexports::wayland_server::Display;

    fn test_state() -> (Display<State>, State) {
        let display: Display<State> = Display::new().expect("wayland display");
        let output = Output::new(
            "delima-test".to_string(),
            PhysicalProperties {
                size: (0, 0).into(),
                subpixel: Subpixel::Unknown,
                make: "DELIMA".into(),
                model: "Test".into(),
            },
        );
        output.change_current_state(
            Some(Mode {
                size: (1920, 1080).into(),
                refresh: 60_000,
            }),
            None,
            None,
            None,
        );
        let state = State::new_for_tests(&display.handle(), output);
        (display, state)
    }

    #[test]
    fn overlap_detection_matches_edge_cases() {
        // Touching edges do not overlap: a window flush against another has
        // nothing behind it to sample.
        assert!(!rectangles_overlap(
            Rect::new(0, 0, 100, 100),
            Rect::new(100, 0, 100, 100)
        ));
        assert!(!rectangles_overlap(
            Rect::new(0, 0, 100, 100),
            Rect::new(0, 100, 100, 100)
        ));
        // A single shared pixel does.
        assert!(rectangles_overlap(
            Rect::new(0, 0, 100, 100),
            Rect::new(99, 99, 100, 100)
        ));
        // Full containment in both directions.
        assert!(rectangles_overlap(
            Rect::new(0, 0, 200, 200),
            Rect::new(50, 50, 10, 10)
        ));
        assert!(rectangles_overlap(
            Rect::new(50, 50, 10, 10),
            Rect::new(0, 0, 200, 200)
        ));
    }

    #[test]
    fn focus_loss_clears_pressed_button_grab_and_pointer_focus() {
        let (_display, mut state) = test_state();
        state.set_pressed_button(BTN_LEFT, true);
        assert_eq!(state.pressed_button(), Some(BTN_LEFT));

        crate::input::handle_host_focus(&mut state, false);

        assert_eq!(state.pressed_button(), None);
        assert!(!state.grab_active());
        assert!(state.pointer_focus().is_none());
    }

    #[test]
    fn stale_press_recovery_clears_previous_button_and_grab() {
        let (_display, mut state) = test_state();
        state.set_pressed_button(BTN_LEFT, true);
        release_stale_pointer_state(&mut state, 10);

        assert_eq!(state.pressed_button(), None);
        assert!(!state.grab_active());

        // Subsequent press/release cycle leaves clean pointer state.
        pointer_button(&mut state, BTN_RIGHT, true);
        assert_eq!(state.pressed_button(), Some(BTN_RIGHT));
        pointer_button(&mut state, BTN_RIGHT, false);
        assert_eq!(state.pressed_button(), None);
    }

    #[test]
    fn plain_scroll_over_empty_desktop_pans_and_ctrl_scroll_snaps() {
        let (_display, mut state) = test_state();
        assert_eq!(state.camera_x(), 0.0);

        // Plain scroll over empty desktop (no surface under pointer) free-scrolls.
        pointer_motion(&mut state, Point::from((500.0, 500.0)));
        pointer_axis(&mut state, 0.0, 15.0);
        // The notch queues an eased 120px glide instead of jumping 180px.
        assert!(state.is_camera_animating());
        assert_eq!(state.camera_x(), 0.0);
        state.tick_camera_animation(Instant::now() + Duration::from_millis(16));
        assert!(state.camera_x() > 0.0 && state.camera_x() < 120.0);
        state.finish_camera_animation();
        assert!((state.camera_x() - 120.0).abs() < 0.5);
        assert!(!state.is_camera_animating());

        // Ctrl+Scroll over empty desktop snaps per workspace.
        let keyboard = state.seat().get_keyboard().expect("keyboard");
        let ctrl_kc = smithay::input::keyboard::Keycode::from(37u32); // evdev KEY_LEFTCTRL (29) + 8
        let _ = keyboard.input::<(), _>(
            &mut state,
            ctrl_kc,
            KeyState::Pressed,
            SERIAL_COUNTER.next_serial(),
            0,
            |_, _, _| FilterResult::Forward,
        );
        assert!(keyboard.modifier_state().ctrl);

        pointer_axis(&mut state, 0.0, 15.0);
        assert_eq!(state.active_workspace(), 2);
        state.finish_camera_animation();
        assert!((state.camera_x() - 1920.0).abs() < 1.0);
    }

    #[test]
    fn focus_loss_clears_stale_modifiers_and_super_tap() {
        let (_display, mut state) = test_state();
        let keyboard = state.seat().get_keyboard().expect("keyboard");
        let alt_kc = smithay::input::keyboard::Keycode::from(64u32); // evdev KEY_LEFTALT (56) + 8
        let _ = keyboard.input::<(), _>(
            &mut state,
            alt_kc,
            KeyState::Pressed,
            SERIAL_COUNTER.next_serial(),
            0,
            |_, _, _| FilterResult::Forward,
        );
        assert!(keyboard.modifier_state().alt);
        state.arm_super_tap();

        crate::input::handle_host_focus(&mut state, false);

        assert!(!keyboard.modifier_state().alt);
        assert!(!keyboard.modifier_state().logo);
        assert!(!state.take_super_tap());
    }

    /// Injects one key event through the same filter the backends install.
    ///
    /// A chord needs its modifiers *held*, so press and release are separate:
    /// injecting a modifier as a tap would leave `modifiers` clear for the next
    /// key.
    fn key_event(state: &mut State, keycode: u32, key_state: KeyState) {
        let Some(keyboard) = state.seat().get_keyboard() else {
            panic!("seat has no keyboard");
        };
        let _ = keyboard.input::<(), _>(
            state,
            keycode.into(),
            key_state,
            SERIAL_COUNTER.next_serial(),
            0,
            |data, modifiers, keysym| crate::input::shortcut(data, modifiers, keysym, key_state),
        );
    }

    /// `Ctrl+Alt+Backspace` is the one chord that must always work: with a
    /// wedge on the TTY there is no window to click and no other way out.
    #[test]
    fn ctrl_alt_backspace_requests_exit() {
        let (_display, mut state) = test_state();
        // evdev codes + 8, as `libinput` and winit both report them.
        let ctrl = 29 + 8;
        let alt = 56 + 8;
        let backspace = 14 + 8;

        key_event(&mut state, ctrl, KeyState::Pressed);
        key_event(&mut state, alt, KeyState::Pressed);
        assert!(!state.exit_requested(), "modifiers alone are not a chord");
        key_event(&mut state, backspace, KeyState::Pressed);
        assert!(state.exit_requested(), "the panic chord releases the VT");
    }

    /// `Alt+Shift+Q` is the second exit spelling; plain `Alt+Q` keeps closing
    /// the focused window.
    #[test]
    fn alt_shift_q_requests_exit_but_alt_q_does_not() {
        let (_display, mut state) = test_state();
        let alt = 56 + 8;
        let shift = 42 + 8;
        let q = 16 + 8;

        key_event(&mut state, alt, KeyState::Pressed);
        key_event(&mut state, q, KeyState::Pressed);
        assert!(
            !state.exit_requested(),
            "Alt+Q closes a window, not the session"
        );

        key_event(&mut state, shift, KeyState::Pressed);
        key_event(&mut state, q, KeyState::Pressed);
        assert!(state.exit_requested(), "Alt+Shift+Q is the exit chord");
    }

    /// Bare metal draws its own cursor: without a redraw on motion the KMS
    /// cursor element keeps the position it had when the first frame was
    /// queued, and an unchanged position must not start an idle render loop.
    #[test]
    fn pointer_location_marks_redraw_only_when_it_moves() {
        let (_display, mut state) = test_state();
        let first = Point::from((120.0, 80.0));
        state.set_pointer_location(first);
        assert!(state.take_needs_redraw(), "a move needs a cursor update");

        state.set_pointer_location(first);
        assert!(
            !state.take_needs_redraw(),
            "a resting device must not re-render an identical scene"
        );

        state.set_pointer_location(Point::from((121.0, 80.0)));
        assert!(state.take_needs_redraw(), "any real delta redraws");
    }

    #[test]
    fn clear_pointer_grab_resets_pressed_button_and_focus() {
        let (_display, mut state) = test_state();
        state.set_pressed_button(BTN_LEFT, true);
        state.clear_pointer_grab_and_sync(true);

        assert_eq!(state.pressed_button(), None);
        assert!(!state.grab_active());
        assert!(state.pointer_focus().is_none());
    }

    #[test]
    fn thumbnails_fit_the_aspect_budget() {
        // Wide windows hit the width cap, tall ones the height cap, and the
        // aspect ratio is preserved in both directions.
        let (wide_w, wide_h) = thumbnail_fit(1600, 900);
        assert_eq!((wide_w, wide_h), (420, 236));
        let (tall_w, tall_h) = thumbnail_fit(900, 1600);
        assert_eq!((tall_w, tall_h), (146, 260));
        let (square_w, square_h) = thumbnail_fit(500, 500);
        assert_eq!((square_w, square_h), (260, 260));
        // A 16:9 window fits the whole enlarged cell budget without touching a
        // full-size desktop texture.
        let (hd_w, hd_h) = thumbnail_fit(1920, 1080);
        assert_eq!((hd_w, hd_h), (420, 236));
        assert!(hd_w <= THUMB_MAX_W && hd_h <= THUMB_MAX_H);
        // Never zero: a degenerate window still needs a readable texture.
        assert_eq!(thumbnail_fit(0, 900), (1, 1));
        assert_eq!(thumbnail_fit(-10, -10), (1, 1));
        for (w, h) in [(1600, 900), (900, 1600), (500, 500), (1920, 1080)] {
            let (tw, th) = thumbnail_fit(w, h);
            assert!((1..=THUMB_MAX_W).contains(&tw));
            assert!((1..=THUMB_MAX_H).contains(&th));
            let expected = f64::from(w) / f64::from(h);
            let actual = f64::from(tw) / f64::from(th);
            assert!(
                (expected - actual).abs() < 0.02,
                "{w}x{h} fitted to {tw}x{th} must keep its aspect ratio"
            );
        }
    }

    /// A full 1020x620 window (including its right/bottom chrome) must map
    /// inside the fitted texture. Under Smithay 0.7 the element geometry uses
    /// the `draw_render_elements` scale, so passing 1.0 there would draw an
    /// unscaled 1020x620 corner into the 420x255 target.
    #[test]
    fn full_window_scales_inside_its_thumbnail_without_cropping() {
        let logical = Size::<i32, Logical>::from((1020, 620));
        let (width, height) = thumbnail_fit(logical.w, logical.h);
        assert_eq!((width, height), (420, 255));
        let scale = thumbnail_scale(logical, width, height);
        let mapped = logical.to_f64().to_physical(scale);
        assert!(
            (mapped.w - f64::from(width)).abs() < 0.01,
            "the right edge must land on the target edge, got {}",
            mapped.w
        );
        assert!(
            (mapped.h - f64::from(height)).abs() < 0.01,
            "the bottom edge must land on the target edge, got {}",
            mapped.h
        );
        assert!(mapped.w <= f64::from(THUMB_MAX_W));
        assert!(mapped.h <= f64::from(THUMB_MAX_H));
    }

    #[test]
    fn camera_pos_round_trips_and_wraps() {
        let (_display, mut state) = test_state();
        assert_eq!(state.camera_permille(), 0);
        state.set_camera_permille(2400);
        assert_eq!(state.camera_x(), 4608.0);
        assert_eq!(state.camera_permille(), 2400);
        assert_eq!(state.active_workspace(), 3);
        // Values at or past the ring seam wrap to the start.
        state.set_camera_permille(4000);
        assert_eq!(state.camera_permille(), 0);
        state.set_camera_permille(9400);
        assert_eq!(state.camera_permille(), 1400);
        assert_eq!(state.active_workspace(), 2);
    }

    /// `delima-shell` and `delima-settings` connect at the same time. Both
    /// must receive the answer to their own request and the compositor must
    /// keep serving the other connection.
    #[test]
    fn concurrent_ipc_clients_all_receive_monitor_and_state_answers() {
        let (_display, mut state) = test_state();
        state.set_monitors(vec![crate::ipc::MonitorRecord {
            connector: "WINIT-1".into(),
            make_model: "DELIMA Nested".into(),
            enabled: true,
            width: 1280,
            height: 800,
            refresh_mhz: 60_000,
            scale_milli: 1000,
            x: 0,
            y: 0,
            physical_mm: (0, 0),
            modes: vec![crate::ipc::MonitorMode {
                width: 1280,
                height: 800,
                refresh_mhz: 60_000,
                preferred: true,
            }],
        }]);
        state.set_hardware_caps(crate::ipc::HardwareCapsRecord {
            backend: "winit".into(),
            gpu_node: String::new(),
            render_node: String::new(),
            atomic: false,
            hardware_cursor: false,
            direct_scanout: false,
            dmabuf: true,
            overlay_planes: 0,
            cursor_planes: 0,
            modifiers: 2,
        });

        let path = std::env::temp_dir().join(format!(
            "delima-ipc-test-{}-{:?}.sock",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        let server = crate::ipc::Server::bind(&path).expect("IPC server");
        let mut shell = crate::ipc::Connection::connect(&path).expect("shell connection");
        let mut settings = crate::ipc::Connection::connect(&path).expect("settings connection");

        let deadline = Instant::now() + Duration::from_secs(2);
        let mut clients = Vec::new();
        while clients.len() < 2 && Instant::now() < deadline {
            clients.extend(server.accept());
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(clients.len(), 2, "both clients accepted");
        state.add_ipc_clients(clients);

        shell.send(&crate::ipc::Command::RequestMonitors);
        let mut shell_commands = Vec::new();
        let mut settings_commands = Vec::new();
        while Instant::now() < deadline
            && !shell_commands
                .iter()
                .any(|command| matches!(command, crate::ipc::Command::MonitorsEnd { .. }))
        {
            for command in state.poll_ipc() {
                state.broadcast(&command);
            }
            shell_commands.extend(shell.poll());
            settings_commands.extend(settings.poll());
            std::thread::sleep(Duration::from_millis(1));
        }
        for commands in [&shell_commands, &settings_commands] {
            assert!(
                commands
                    .iter()
                    .any(|command| matches!(command, crate::ipc::Command::Monitor(_))),
                "every connected client receives the monitor snapshot: {commands:?}"
            );
            assert!(
                commands
                    .iter()
                    .any(|command| matches!(command, crate::ipc::Command::HardwareCaps(_))),
                "the capability record travels with the snapshot"
            );
        }

        // The second client asks for the full state; both see the answer.
        settings.send(&crate::ipc::Command::RequestState);
        let mut shell_state = false;
        let mut settings_state = false;
        while Instant::now() < deadline && !(shell_state && settings_state) {
            for command in state.poll_ipc() {
                state.broadcast(&command);
            }
            if state.ipc_dirty() {
                state.broadcast_state();
            }
            for command in shell.poll() {
                shell_state |= matches!(command, crate::ipc::Command::State { .. });
            }
            for command in settings.poll() {
                settings_state |= matches!(command, crate::ipc::Command::State { .. });
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(shell_state && settings_state, "both clients get the state");
        drop(server);
        let _ = std::fs::remove_file(&path);
    }

    /// The four input commands over a real socket, end to end.
    ///
    /// `delima-settings` asks for the configuration, applies a modified copy,
    /// and asks the compositor to cycle the layout; the shell observes the
    /// resulting `KeyboardLayout` broadcast. Everything here is the real wire
    /// format, so a drifted encoder cannot pass.
    #[test]
    fn input_config_and_layout_commands_round_trip_over_the_socket() {
        let (_display, mut state) = test_state();
        let path = std::env::temp_dir().join(format!(
            "delima-input-ipc-{}-{:?}.sock",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        // Keep the compositor away from the developer's real `input.conf`.
        let config_path = path.with_extension("conf");
        state.retarget_input_file(config_path.clone());

        let server = crate::ipc::Server::bind(&path).expect("IPC server");
        let mut shell = crate::ipc::Connection::connect(&path).expect("shell connection");
        let mut settings = crate::ipc::Connection::connect(&path).expect("settings connection");
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut clients = Vec::new();
        while clients.len() < 2 && Instant::now() < deadline {
            clients.extend(server.accept());
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(clients.len(), 2, "both clients accepted");
        state.add_ipc_clients(clients);

        // 1. RequestInputConfig answers with the configuration in force.
        settings.send(&crate::ipc::Command::RequestInputConfig);
        let mut answered = None;
        while Instant::now() < deadline && answered.is_none() {
            for command in state.poll_ipc() {
                state.broadcast(&command);
            }
            for command in settings.poll() {
                if let crate::ipc::Command::InputConfig(record) = command {
                    answered = Some(record);
                }
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        let mut record = answered.expect("the configuration is answered");
        assert_eq!(record.layouts, "us");

        // 2. ApplyInputConfig persists and applies immediately.
        record.layouts = "us,de".into();
        record.variants = ",".into();
        record.repeat_delay = 400;
        record.repeat_rate = 33;
        record.compose_key = "ralt".into();
        record.natural_scroll = true;
        settings.send(&crate::ipc::Command::ApplyInputConfig(record.clone()));
        while Instant::now() < deadline && state.keyboard_layout_count() < 2 {
            for command in state.poll_ipc() {
                state.broadcast(&command);
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(state.keyboard_layout_count(), 2, "the keymap was rebuilt");
        assert_eq!(state.input_config().repeat_delay, 400);
        assert_eq!(state.input_config().compose_key, "ralt");
        assert_eq!(
            crate::input_config::InputConfigFile::load(&config_path).config(),
            state.input_config().clone(),
            "the record reached the file"
        );

        // 3. SwitchKeyboardLayout cycles and both clients see the broadcast.
        settings.send(&crate::ipc::Command::SwitchKeyboardLayout);
        let mut shell_layout = None;
        let mut settings_layout = None;
        while Instant::now() < deadline && (shell_layout.is_none() || settings_layout.is_none()) {
            for command in state.poll_ipc() {
                state.broadcast(&command);
            }
            for command in shell.poll() {
                if let crate::ipc::Command::KeyboardLayout { active, code, .. } = command {
                    shell_layout = Some((active, code));
                }
            }
            for command in settings.poll() {
                if let crate::ipc::Command::KeyboardLayout { active, code, .. } = command {
                    settings_layout = Some((active, code));
                }
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(
            shell_layout,
            Some((1, "de".to_string())),
            "the shell is told about the switch"
        );
        assert_eq!(shell_layout, settings_layout, "every client agrees");

        // 4. RequestState carries the layout too, so a fresh shell knows it.
        shell.send(&crate::ipc::Command::RequestState);
        let mut snapshot_layout = None;
        while Instant::now() < deadline && snapshot_layout.is_none() {
            for command in state.poll_ipc() {
                state.broadcast(&command);
            }
            if state.ipc_dirty() {
                state.broadcast_state();
            }
            for command in shell.poll() {
                if let crate::ipc::Command::KeyboardLayout { active, .. } = command {
                    snapshot_layout = Some(active);
                }
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(snapshot_layout, Some(1), "the snapshot carries the layout");

        drop(server);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&config_path);
    }

    #[test]
    fn host_window_carries_a_name_for_the_host_compositor() {
        let attributes = base_attributes();
        // Without an explicit title the host task switcher and its
        // "not responding" dialog had nothing to show but "Unknown".
        assert_eq!(attributes.title, "DELIMA Compositor");
        assert!(attributes.visible);
        let size = attributes.inner_size.expect("an explicit initial size");
        let logical = size.to_logical::<f64>(1.0);
        assert!(logical.width > 0.0 && logical.height > 0.0);
    }
}
