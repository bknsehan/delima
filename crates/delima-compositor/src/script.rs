//! Scripted interactive verification.
//!
//! Runs inside the normal compositor loop, after a real client has mapped, and
//! drives pointer input through the same seat path as hardware. The point is to
//! exercise the code unit tests cannot: grabs, space placement, and the
//! commit-driven resize. Results are written to a report file.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay::utils::{Logical, Point};
use tracing::info;

use crate::input::{pointer_button, pointer_motion};
use crate::snapping::{Rect, SnapState};
use crate::state::State;

/// Test configuration.
pub struct Script {
    /// Client command to launch.
    pub client: String,
    /// Where to write the report.
    pub report: PathBuf,
}

impl Script {
    /// Registers the script with the running loop.
    pub fn install(
        &self,
        handle: &smithay::reexports::calloop::LoopHandle<'static, State>,
        socket_name: String,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let client = self.client.clone();
        let report_path = self.report.clone();
        let started = Instant::now();

        let timer = Timer::from_duration(Duration::from_millis(30));
        handle.insert_source(timer, move |_, _, state: &mut State| {
            step(state, &client, &report_path, &socket_name, started)
        })?;
        Ok(())
    }
}

/// One scripted step per tick.
fn step(
    state: &mut State,
    client: &str,
    report_path: &PathBuf,
    socket_name: &str,
    started: Instant,
) -> TimeoutAction {
    let elapsed = started.elapsed();

    if elapsed > Duration::from_millis(150) && !state.script_spawned() {
        state.mark_script_spawned();
        let mut command = std::process::Command::new("sh");
        command.arg("-c").arg(client);
        command.env("WAYLAND_DISPLAY", socket_name);
        command.env("DELIMA_COMPOSITOR", "1");
        for variable in [
            "GDK_BACKEND",
            "BROADWAY_DISPLAY",
            "WAYLAND_DISPLAY",
            "DISPLAY",
        ] {
            if variable == "WAYLAND_DISPLAY" {
                continue;
            }
            command.env_remove(variable);
        }
        command.env("WAYLAND_DISPLAY", socket_name);
        // Same renderer steering as `winit::spawn`: without a compositor-side
        // dmabuf global GTK's Vulkan path loses the surface and aborts, which
        // looks like a client hang in the report.
        if !crate::process::dmabuf_enabled() && std::env::var_os("GSK_RENDERER").is_none() {
            command.env("GSK_RENDERER", "gl");
        }
        let _ = command.spawn();
        info!("script: client spawned");
    }

    let Some(id) = state.focused() else {
        return next(elapsed);
    };
    let Some(window) = state.window(id).cloned() else {
        return next(elapsed);
    };
    fn geometry_of(state: &State, window: &smithay::desktop::Window) -> Option<Rect> {
        let loc = state.space().element_location(window)?;
        let bbox = window.bbox();
        Some(Rect::new(loc.x, loc.y, bbox.size.w, bbox.size.h))
    }
    let geometry = |state: &State| geometry_of(state, &window);

    match state.script_phase() {
        0 => {
            if let Some(rect) = geometry(state).filter(|rect| rect.width > 100) {
                // Orientation probe: where is the window in screen space?
                state.script_record(format!(
                    "orientation_probe loc=({},{}) size={}x{}",
                    rect.x, rect.y, rect.width, rect.height
                ));
                state.script_set_phase(1);
                state.script_record(format!(
                    "client_mapped=true\ninitial={}x{}@{},{}",
                    rect.width, rect.height, rect.x, rect.y
                ));
            }
        }
        1 => {
            if let Some(rect) = geometry(state) {
                // Click accuracy: the surface must be found at an off-centre
                // point and its local origin must match window + surface offset.
                let probe: Point<f64, Logical> =
                    Point::from((f64::from(rect.x) + 60.0, f64::from(rect.y) + 90.0));
                if let Some((_surface, origin)) = state.focus_target_under(probe) {
                    state.script_record(format!(
                        "hit_local={},{}",
                        probe.x - origin.x,
                        probe.y - origin.y
                    ));
                }
                let center: Point<f64, Logical> = Point::from((
                    f64::from(rect.x) + f64::from(rect.width) / 2.0,
                    f64::from(rect.y) + f64::from(rect.height) / 2.0,
                ));
                state.script_set_grab_point(center);
                state.script_set_initial_size((rect.width, rect.height));
                pointer_motion(state, center);
                // Install a real move grab through the same entry point the
                // Alt+drag shortcut uses.
                let installed = crate::input::start_move_grab(state, center, 0x110);
                state.script_record(format!("grab_installed={installed}"));
                state.script_set_phase(2);
                state.script_set_ticks(0);
            }
        }
        2 => {
            // Drag in fixed increments, recording x each time for monotonicity.
            let ticks = state.script_ticks();
            let Some(anchor) = state.script_grab_point() else {
                return next(elapsed);
            };
            let offset = f64::from(ticks + 1) * 40.0;
            pointer_motion(state, Point::from((anchor.x + offset, anchor.y)));
            if let Some(current) = geometry(state) {
                state.script_record(format!(
                    "step_x={} grabbed={} button={:?} loc={}x{}",
                    current.x,
                    state.grab_active(),
                    state.pressed_button(),
                    current.width,
                    current.height
                ));
            }
            state.script_set_ticks(ticks + 1);
            if ticks + 1 >= 10 {
                let moved = geometry(state).unwrap_or_default();
                state.script_record(format!(
                    "after_move={}x{}@{},{}",
                    moved.width, moved.height, moved.x, moved.y
                ));
                pointer_button(state, 0x110, false);
                state.script_set_phase(3);
            }
        }
        3 => {
            state.move_window(id, Point::from((120, 90)));
            if let Some(rect) = geometry(state) {
                state.script_record(format!("after_move_size={}x{}", rect.width, rect.height));
                let initial = state
                    .script_initial_size()
                    .unwrap_or((rect.width, rect.height));
                state.script_record(format!(
                    "size_unchanged_by_move={}",
                    (initial.0, initial.1) == (rect.width, rect.height)
                ));
                // Resize from the top-left corner: the origin must only shift
                // once the client commits, and this is where jitter appeared.
                // The buffer includes CSD shadows, so probe inward from the
                // center until a point hits the client's input region.
                let center: Point<f64, Logical> = Point::from((
                    f64::from(rect.x) + f64::from(rect.width) / 2.0,
                    f64::from(rect.y) + f64::from(rect.height) / 2.0,
                ));
                let mut corner = center;
                for step in 1..=40 {
                    let candidate: Point<f64, Logical> = Point::from((
                        center.x + (f64::from(rect.width) / 2.0 - f64::from(step) * 4.0),
                        center.y + (f64::from(rect.height) / 2.0 - f64::from(step) * 4.0),
                    ));
                    if state.surface_under(candidate).is_some() {
                        corner = candidate;
                    } else {
                        break;
                    }
                }
                let edges = crate::grabs::Edges {
                    right: true,
                    bottom: true,
                    ..crate::grabs::Edges::default()
                };
                // Real input presses the button first: the grab's release
                // handler matches on that press. Installing a grab with no
                // button down leaves it active forever, which silently
                // swallows every later click.
                pointer_button(state, 0x110, true);
                let installed = crate::input::start_resize_grab(state, corner, edges, 0x110);
                state.script_record(format!("resize_installed={installed}"));
                state.script_set_grab_point(corner);
                state.script_set_phase(5);
                state.script_set_ticks(0);
            }
        }
        5 => {
            // Grow toward the top-left in 12 px steps without releasing.
            let ticks = state.script_ticks();
            let Some(anchor) = state.script_grab_point() else {
                return next(elapsed);
            };
            let offset = f64::from(ticks + 1) * 12.0;
            pointer_motion(state, Point::from((anchor.x + offset, anchor.y + offset)));
            if let Some(current) = geometry(state) {
                let content = state
                    .window(id)
                    .map(|w| (w.geometry().size.w, w.geometry().size.h))
                    .unwrap_or_default();
                state.script_record(format!(
                    "resize_x={} resize_y={} content={}x{}",
                    current.x, current.y, content.0, content.1
                ));
            }
            state.script_set_ticks(ticks + 1);
            if ticks + 1 >= 8 {
                if let Some(after) = geometry(state) {
                    state.script_record(format!(
                        "after_resize={}x{}@{},{}",
                        after.width, after.height, after.x, after.y
                    ));
                }
                // Stress: repeated snaps across every state must never block.
                for (i, snap) in [
                    SnapState::Maximized,
                    SnapState::RightHalf,
                    SnapState::LeftHalf,
                    SnapState::Floating,
                ]
                .into_iter()
                .enumerate()
                {
                    state.snap_window(id, snap);
                    state.script_record(format!("stress_snap_{i}={:?}", snap));
                }
                state.snap_window(id, SnapState::Floating);
                state.script_record(format!(
                    "before_maximize_float={:?}",
                    geometry(state).map(|r| (r.x, r.y, r.width, r.height))
                ));
                // Maximize from the restored floating placement, which is the
                // real-world path (header button or Alt+Up on a floating window).
                // Exercise the exact handler paths the header maximize button
                // and Alt+Up/Down use, then verify a clean round trip.
                if let Some(toplevel) = state.toplevel(id).cloned() {
                    // Record the *content* size the compositor will configure
                    // back to, which is what the round trip must preserve.
                    let content = state
                        .window(id)
                        .map(|w| (w.geometry().size.w, w.geometry().size.h))
                        .unwrap_or_default();
                    state.script_set_initial_size(content);
                    state.script_set_saved_loc(
                        state
                            .space()
                            .element_location(&window)
                            .map_or((0, 0), |l| (l.x, l.y)),
                    );
                    state.handle_maximize_request(toplevel.clone());
                }
                // Release the resize button: leaving it down keeps the resize
                // grab installed, which would swallow every later click.
                pointer_button(state, 0x110, false);
                // Give the maximize configure a couple of ticks to commit.
                state.script_set_phase(9);
                state.script_set_ticks(0);
            }
        }
        9 => {
            let ticks = state.script_ticks();
            if ticks < 8 {
                state.script_set_ticks(ticks + 1);
                return next(elapsed);
            }
            if let Some(rect) = geometry(state) {
                let content = state
                    .window(id)
                    .map(|w| (w.geometry().size.w, w.geometry().size.h))
                    .unwrap_or_default();
                state.script_record(format!(
                    "after_maximize_buf={}x{} content={}x{} work={}x{}",
                    rect.width,
                    rect.height,
                    content.0,
                    content.1,
                    state.work_area().width,
                    state.work_area().height
                ));
            }
            if let Some(toplevel) = state.toplevel(id).cloned() {
                state.handle_unmaximize_request(toplevel);
            }
            state.script_set_phase(10);
            state.script_set_ticks(0);
        }
        12 => {
            // Real pointer click on the tupai header's theme toggle. This is
            // the reported hang: the compositor delivers the click, the client
            // reloads its stylesheet and republishes its glass regions.
            let ticks = state.script_ticks();
            if ticks < 10 {
                state.script_set_ticks(ticks + 1);
                return next(elapsed);
            }
            if ticks == 10 {
                // Bring the window fully on screen first: the snap phases
                // leave it wider than the output, and a click outside the
                // output can never reach the client.
                state.resize_window(id, 1000, 620);
                state.move_window(id, Point::from((120, 90)));
                state.script_set_ticks(ticks + 1);
                return next(elapsed);
            }
            if ticks < 40 {
                state.script_set_ticks(ticks + 1);
                return next(elapsed);
            }
            // Photograph the palette, then click the toggle. The two frames
            // are compared later, so a click that lands nowhere cannot pass.
            state.request_capture(std::path::PathBuf::from("/tmp/theme-before.ppm"));
            if let Some(rect) = geometry(state) {
                let content = state
                    .window(id)
                    .map(|w| (w.geometry().size.w, w.geometry().size.h))
                    .unwrap_or((rect.width, rect.height));
                let inset_x = (rect.width - content.0) / 2;
                let inset_y = (rect.height - content.1) / 2;
                // The toggle sits just left of the minimize/maximize/close
                // controls in the header's end slot.
                let button: Point<f64, Logical> = Point::from((
                    f64::from(rect.x + inset_x + content.0) - 127.0,
                    f64::from(rect.y + inset_y) + 22.0,
                ));
                state.script_record(format!("theme_click_at={},{}", button.x, button.y));
                pointer_motion(state, button);
                pointer_button(state, 0x110, true);
                pointer_button(state, 0x110, false);
            }
            state.script_set_phase(13);
            state.script_set_ticks(0);
        }
        13 => {
            let ticks = state.script_ticks();
            if ticks < 40 {
                state.script_set_ticks(ticks + 1);
                return next(elapsed);
            }
            state.script_record("theme_click_survived=true".to_string());
            state.request_capture(std::path::PathBuf::from("/tmp/theme-after.ppm"));
            state.script_set_phase(14);
            state.script_set_ticks(0);
        }
        14 => {
            let ticks = state.script_ticks();
            if ticks < 30 {
                state.script_set_ticks(ticks + 1);
                return next(elapsed);
            }
            // Wheel scroll over the content must reach the client.
            if let Some(rect) = geometry(state) {
                let point: Point<f64, Logical> = Point::from((
                    f64::from(rect.x) + f64::from(rect.width) / 2.0,
                    f64::from(rect.y) + f64::from(rect.height) / 2.0,
                ));
                pointer_motion(state, point);
                crate::input::pointer_axis(state, 0.0, -15.0);
                state.script_record("scroll_delivered=true".to_string());
            }
            // Prove the palette actually flipped. The toggle's direction
            // depends on the scheme the session started in (a light session
            // goes dark and vice versa), so the assertion is that the two
            // frames differ measurably — not that the second is brighter. A
            // click that "survived" but landed on nothing leaves them identical.
            let before = frame_luma("/tmp/theme-before.ppm");
            let after = frame_luma("/tmp/theme-after.ppm");
            match (before, after) {
                (Some(before), Some(after)) => state.script_record(format!(
                    "theme_luma before={before:.1} after={after:.1} switched={}",
                    (after - before).abs() > 8.0
                )),
                _ => state.script_record("theme_capture_missing=true".to_string()),
            }
            // Continue into the transient-dialog drag check rather than
            // exiting: a dialog must be draggable exactly like a window.
            state.script_set_phase(15);
            state.script_set_ticks(0);
        }
        10 => {
            let ticks = state.script_ticks();
            if ticks < 30 {
                state.script_set_ticks(ticks + 1);
                return next(elapsed);
            }
            if let Some(rect) = geometry(state) {
                let saved_size = state.script_initial_size().unwrap_or_default();
                let saved = state.script_saved_loc();
                state.script_record(format!(
                    "after_unmaximize={}x{}@{},{}",
                    rect.width, rect.height, rect.x, rect.y
                ));
                let content = state
                    .window(id)
                    .map(|w| (w.geometry().size.w, w.geometry().size.h))
                    .unwrap_or_default();
                state.script_record(format!(
                    "restored_size_matches={} saved={:?} content={:?} buf={:?}",
                    content == saved_size,
                    saved_size,
                    content,
                    (rect.width, rect.height)
                ));
                if let Some(saved) = saved {
                    state.script_record(format!(
                        "restored_loc_matches={} saved=({},{}) got=({},{})",
                        (rect.x, rect.y) == saved,
                        saved.0,
                        saved.1,
                        rect.x,
                        rect.y
                    ));
                }
            }
            state.script_set_phase(12);
        }
        15 => {
            // The newest toplevel is the transient Properties dialog that the
            // client opened over its parent. Dragging it by the header must
            // reposition it through the same `MoveGrab` a window uses.
            let ticks = state.script_ticks();
            if ticks < 10 {
                state.script_set_ticks(ticks + 1);
                return next(elapsed);
            }
            let dialog = state.newest_window_id().filter(|other| *other != id);
            let Some(dialog_id) = dialog else {
                state.script_record("dialog_drag=no_dialog".to_string());
                let contents = state.script_finish();
                let _ = std::fs::write(report_path, &contents);
                eprintln!(
                    "--- delima-compositor self-test ---\n{contents}----------------------------------"
                );
                std::process::exit(0);
            };
            state.script_set_dialog_id(Some(dialog_id));
            let dialog_window = state.window(dialog_id).cloned();
            let Some(dialog_rect) = dialog_window.as_ref().and_then(|w| geometry_of(state, w))
            else {
                state.script_record("dialog_drag=no_geometry".to_string());
                state.script_set_phase(17);
                return next(elapsed);
            };
            // The header band is the top 24px of the painted outline.
            let grab: Point<f64, Logical> = Point::from((
                f64::from(dialog_rect.x) + f64::from(dialog_rect.width) / 2.0,
                f64::from(dialog_rect.y) + 14.0,
            ));
            pointer_motion(state, grab);
            pointer_button(state, 0x110, true);
            let installed = crate::input::start_move_grab(state, grab, 0x110);
            state.script_record(format!(
                "dialog_drag_installed={installed} dialog={}x{}@{},{}",
                dialog_rect.width, dialog_rect.height, dialog_rect.x, dialog_rect.y
            ));
            state.script_set_grab_point(grab);
            state.script_set_initial_size((dialog_rect.x, dialog_rect.y));
            state.script_set_phase(16);
            state.script_set_ticks(0);
        }
        16 => {
            let ticks = state.script_ticks();
            let Some(anchor) = state.script_grab_point() else {
                return next(elapsed);
            };
            let offset = f64::from(ticks + 1) * 30.0;
            pointer_motion(
                state,
                Point::from((anchor.x + offset, anchor.y + offset / 2.0)),
            );
            let dialog_id = state.script_dialog_id();
            let current = dialog_id
                .and_then(|dialog_id| state.window(dialog_id).cloned())
                .and_then(|window| geometry_of(state, &window));
            if let Some(rect) = current {
                state.script_record(format!("dialog_step_x={}", rect.x));
            }
            state.script_set_ticks(ticks + 1);
            if ticks + 1 >= 6 {
                pointer_button(state, 0x110, false);
                let start = state.script_initial_size().unwrap_or_default();
                let end = current.map_or(start, |rect| (rect.x, rect.y));
                state.script_record(format!(
                    "dialog_drag_result moved={} start=({},{}) end=({},{}) grab_after={}",
                    end.0 != start.0,
                    start.0,
                    start.1,
                    end.0,
                    end.1,
                    state.grab_active()
                ));
                state.script_set_phase(18);
                state.script_set_ticks(0);
            }
        }
        18 => {
            // Client-initiated drag: a real press on the dialog header must
            // make the client send `xdg_toplevel.move`, which the compositor
            // answers with a `MoveGrab`. This is the path a user's mouse takes,
            // unlike the compositor-side grab above.
            let ticks = state.script_ticks();
            if ticks < 3 {
                state.script_set_ticks(ticks + 1);
                return next(elapsed);
            }
            let dialog_id = state.script_dialog_id();
            let rect = dialog_id
                .and_then(|dialog_id| state.window(dialog_id).cloned())
                .and_then(|window| geometry_of(state, &window));
            let Some(rect) = rect else {
                state.script_set_phase(20);
                return next(elapsed);
            };
            let header: Point<f64, Logical> = Point::from((
                f64::from(rect.x) + f64::from(rect.width) / 2.0,
                f64::from(rect.y) + 14.0,
            ));
            pointer_motion(state, header);
            pointer_button(state, 0x110, true);
            state.script_set_grab_point(header);
            state.script_set_saved_loc((rect.x, rect.y));
            state.script_set_phase(19);
            state.script_set_ticks(0);
        }
        19 => {
            let ticks = state.script_ticks();
            let Some(anchor) = state.script_grab_point() else {
                return next(elapsed);
            };
            // Let the client answer the press with `move`, then drag.
            if ticks < 3 {
                state.script_set_ticks(ticks + 1);
                return next(elapsed);
            }
            let offset = f64::from(ticks) * 25.0;
            pointer_motion(state, Point::from((anchor.x + offset, anchor.y)));
            let dialog_id = state.script_dialog_id();
            let current = dialog_id
                .and_then(|dialog_id| state.window(dialog_id).cloned())
                .and_then(|window| geometry_of(state, &window));
            if let Some(rect) = current {
                state.script_record(format!(
                    "client_drag_step_x={} grabbed={}",
                    rect.x,
                    state.grab_active()
                ));
            }
            state.script_set_ticks(ticks + 1);
            if ticks >= 8 {
                pointer_button(state, 0x110, false);
                let start = state.script_saved_loc().unwrap_or_default();
                let end = current.map_or(start, |rect| (rect.x, rect.y));
                state.script_record(format!(
                    "client_drag_result moved={} start=({},{}) end=({},{})",
                    end.0 != start.0,
                    start.0,
                    start.1,
                    end.0,
                    end.1
                ));
                state.script_set_phase(20);
            }
        }
        17 | 20 => {
            let contents = state.script_finish();
            let _ = std::fs::write(report_path, &contents);
            eprintln!(
                "--- delima-compositor self-test ---\n{contents}----------------------------------"
            );
            std::process::exit(0);
        }
        _ => {
            if let Some(rect) = geometry(state) {
                state.script_record(format!(
                    "after_snap={}x{}@{},{}",
                    rect.width, rect.height, rect.x, rect.y
                ));
            }
            let contents = state.script_finish();
            let _ = std::fs::write(report_path, &contents);
            eprintln!(
                "--- delima-compositor self-test ---\n{contents}----------------------------------"
            );
            std::process::exit(0);
        }
    }
    next(elapsed)
}

/// Mean luminance of a binary PPM, or `None` when it cannot be read.
///
/// Used by the scripted theme check: comparing the same region before and
/// after the click is what proves the palette changed.
fn frame_luma(path: &str) -> Option<f64> {
    let bytes = std::fs::read(path).ok()?;
    // Header: "P6 <w> <h> <max>\n"; skip the four whitespace-separated fields.
    let mut fields = 0;
    let mut index = 0;
    while fields < 4 && index < bytes.len() {
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        while index < bytes.len() && !bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        fields += 1;
    }
    let pixels = bytes.get(index + 1..)?;
    if pixels.len() < 3 {
        return None;
    }
    let total: f64 = pixels
        .as_chunks::<3>()
        .0
        .iter()
        .map(|[r, g, b]| 0.299 * f64::from(*r) + 0.587 * f64::from(*g) + 0.114 * f64::from(*b))
        .sum();
    let count = (pixels.len() / 3) as f64;
    (count > 0.0).then(|| total / count)
}

fn next(elapsed: Duration) -> TimeoutAction {
    // Give up rather than hang if the client never maps.
    if elapsed > Duration::from_secs(25) {
        eprintln!("--- delima-compositor self-test: TIMEOUT ---");
        std::process::exit(2);
    }
    TimeoutAction::ToDuration(Duration::from_millis(30))
}
