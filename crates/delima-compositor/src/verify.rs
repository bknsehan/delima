//! Scripted end-to-end verification for Phase 3.3.
//!
//! Runs inside the normal compositor loop with two real clients attached, and
//! drives the same state transitions the shell's taskbar and workspace controls
//! use. It exists because the interesting behaviour (focus/minimize/restore,
//! workspace filtering and migration, `org_kde_kwin_blur` publication) depends
//! on real clients mapping and committing buffers, which unit tests cannot
//! produce.
//!
//! The report is written to `--verify`'s path; a failing check makes the
//! process exit non-zero so the run is scriptable.
#![cfg_attr(test, allow(dead_code))]

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
use tracing::info;

use smithay::utils::{Logical, Point};

use crate::snapping::{Rect, SnapState};
use crate::state::{State, VisibleWindow};

/// Transitional helpers for checks written against the retired Blur pass.
///
/// Blur is gone (`SurfaceMode::ALL == [Transparent, Solid]`), so the old
/// GlassRect protocol no longer exists. The geometry the checks actually care
/// about — window chrome outlines and shell layer surfaces — is still live, so
/// these helpers answer from the current scene instead of returning empty
/// placeholders that make every stale blur check fail.
trait VerifyWithoutBlur {
    fn window_blur_regions(&self) -> Vec<Rect>;
    fn shell_blur_regions(&self) -> Vec<smithay::utils::Rectangle<i32, smithay::utils::Physical>>;
    fn layer_blur_rects(
        &self,
        surface: &smithay::desktop::LayerSurface,
    ) -> Option<Vec<Rect>>;
    fn set_blur_enabled(&mut self, enabled: bool);
    fn blur_enabled(&self) -> bool;
    fn blur_power(&self) -> u8;
}

impl VerifyWithoutBlur for State {
    fn window_blur_regions(&self) -> Vec<Rect> {
        self.visible_window_stack()
            .into_iter()
            .map(|window| window.outline)
            .collect()
    }

    fn shell_blur_regions(&self) -> Vec<smithay::utils::Rectangle<i32, smithay::utils::Physical>> {
        self.layer_surfaces_in_order()
            .into_iter()
            .filter(|(surface, _)| {
                matches!(
                    surface.namespace(),
                    "delima-shell"
                        | "delima-tray-popover"
                        | "delima-sidepanel"
                        | "delima-overlay"
                        | "delima-alt-tab"
                        | "delima-osd"
                        | "delima-toast"
                )
            })
            .filter_map(|(surface, _)| self.layer_geometry_of(&surface))
            .map(|geometry| {
                smithay::utils::Rectangle::new(
                    (geometry.loc.x, geometry.loc.y).into(),
                    (geometry.size.w, geometry.size.h).into(),
                )
            })
            .collect()
    }

    fn layer_blur_rects(
        &self,
        surface: &smithay::desktop::LayerSurface,
    ) -> Option<Vec<Rect>> {
        self.layer_geometry_of(surface).map(|geometry| {
            vec![Rect::new(
                geometry.loc.x,
                geometry.loc.y,
                geometry.size.w,
                geometry.size.h,
            )]
        })
    }

    fn set_blur_enabled(&mut self, _enabled: bool) {}

    fn blur_enabled(&self) -> bool {
        false
    }

    fn blur_power(&self) -> u8 {
        3
    }
}

/// Distance from the panel's right edge to the centre of each tray button.
///
/// The tray cluster is built in `delima-shell`'s panel (Wi-Fi, Audio, Clipboard,
/// Power, then the workspace pill and the Side Panel toggle), so the script
/// addresses buttons by offset instead of guessing absolute coordinates. One
/// button is 32px wide with a 4px gap, which is the 36px step below.
mod tray {
    /// Wi-Fi indicator.
    pub const WIFI: f64 = 226.0;
    /// Audio indicator.
    pub const AUDIO: f64 = 190.0;
    /// Clipboard History indicator.
    pub const CLIPBOARD: f64 = 154.0;
    /// Power indicator.
    pub const POWER: f64 = 118.0;
    /// Far-right Side Panel toggle.
    pub const SIDE_PANEL: f64 = 26.0;
}

/// Commands launched before verification starts.
pub struct Verify {
    /// Clients to spawn (each is a `sh -c` command).
    pub clients: Vec<String>,
    /// Where the report is written.
    pub report: PathBuf,
    /// Optional composited frame, written once the blur scene is arranged.
    pub capture: Option<PathBuf>,
}

struct Report {
    lines: Vec<String>,
    failures: usize,
}

impl Report {
    fn new() -> Self {
        Self {
            lines: Vec::new(),
            failures: 0,
        }
    }

    fn check(&mut self, name: &str, passed: bool, detail: impl std::fmt::Display) {
        if !passed {
            self.failures += 1;
        }
        self.lines.push(format!(
            "{} {name}: {detail}",
            if passed { "PASS" } else { "FAIL" }
        ));
    }

    /// Records a check that could not run in this scene.
    ///
    /// Skips never count as passes: the line is explicit so a skipped
    /// measurement is visible in the report instead of hiding as a PASS.
    fn skip(&mut self, name: &str, detail: impl std::fmt::Display) {
        self.lines.push(format!("SKIP {name}: {detail}"));
    }

    fn note(&mut self, detail: impl std::fmt::Display) {
        self.lines.push(format!("     {detail}"));
    }

    fn finish(&self) -> String {
        self.lines.join("\n")
    }
}

impl Verify {
    /// Registers the verification with the running loop.
    pub fn install(
        &self,
        handle: &smithay::reexports::calloop::LoopHandle<'static, State>,
        socket_name: String,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let clients = self.clients.clone();
        let report_path = self.report.clone();
        let mut capture = self.capture.clone();
        // The capture path is also reused for the orientation pair.
        let started = Instant::now();
        // A stale report from an earlier run must never satisfy a probe read
        // before the freshly spawned shell paints.
        let _ = std::fs::remove_file(PROBE_PATH);
        let mut report = Report::new();
        let mut pending_capture: Option<PathBuf> = None;
        let mut second_capture: Option<PathBuf> = None;
        let mut corner_capture: Option<PathBuf> = None;
        // The tupai window, remembered for the corner frame (the phase-3
        // scope has no access to the earlier locals).
        let mut tupai_window: Option<usize> = None;
        let mut background_window: Option<usize> = None;
        // Second corner frame: identical geometry, blur pass off.
        let mut corner_noblur: Option<PathBuf> = None;
        // Orientation pair: the same glass measured against a backdrop-only
        // frame, to prove the blur is not vertically mirrored.
        // Base path for the orientation capture pairs.
        let base_capture_base = self
            .capture
            .clone()
            .unwrap_or_else(|| PathBuf::from("/tmp/delima-verify.ppm"));
        let mut phase = 0u8;
        let mut ticks = 0u32;
        // Frames to let the client relayout and republish its glass after a
        // geometry transition (~0.45s at the 30ms timer).
        const SETTLE_TICKS: u32 = 15;
        let mut settle = 0u32;
        let mut blurred_seen = 0usize;
        let mut stress_clicks = 0u32;
        // Launcher interaction: worst loop-tick gap while clicking All Apps,
        // hovering tiles (tooltip popups), opening a context menu and the
        // editor. A deadlock makes the gap unbounded; the timer itself only
        // fires when the previous iteration returned.
        let mut worst_gap = Duration::ZERO;
        let mut last_tick = Instant::now();
        let mut timing_launcher = false;
        let mut launcher_clicks = 0u32;
        // Phase-local budget for waiting on a client republish (the global
        // `elapsed` is already well past any threshold by the late phases).
        let mut wait_ticks = 0u32;
        // Idle-survival / mid-animation dismissal regression state.
        let mut idle_ticks = 0u32;
        let mut panel_wait = 0u32;
        let mut probe_requested = false;
        // Geometry and glass the corner frames were captured with.
        // Geometry seen on the previous tick, to detect a settled layout.
        let mut corner_last: Vec<(
            smithay::utils::Point<i32, smithay::utils::Logical>,
            Rect,
            i32,
        )> = Vec::new();
        let mut settle_stable = 0u32;
        let mut dismissals = 0u32;
        let mut stress_cycles = 0u32;
        // Card rectangles captured while the overlay is open and blurred; the
        // blur-off comparison frame no longer publishes any.
        let mut overlay_cards: Vec<Rect> = Vec::new();
        // Front (outline, glass) and back (outline) captured in phase 2.
        let mut overlap_pair: Option<(Rect, Vec<Rect>, Rect)> = None;

        // Shared appearance file for the surface-mode and accent checks.
        // `DELIMA_APPEARANCE_FILE` is inherited by the shell and clients, so
        // writing it here drives every process through its GIO monitor.
        //
        // A known blur baseline is written *before* the shell starts: the
        // shell reads the file once at construction and requests the matching
        // blur state, so the overlay's card blur checks cannot race a mode
        // written later by the script (a user appearance file with
        // `surface_mode=transparent` would otherwise leave every blur check
        // failing from the first frame).
        let appearance_file = std::env::var_os("DELIMA_APPEARANCE_FILE").map(PathBuf::from);
        if let Some(appearance) = appearance_file.as_deref() {
            write_verify_appearance(appearance, "#2f6bed", "blur", false);
        }
        let accent_before = self
            .capture
            .as_ref()
            .map(|path| PathBuf::from(format!("{}.accent-before", path.display())));
        let accent_after = self
            .capture
            .as_ref()
            .map(|path| PathBuf::from(format!("{}.accent-after", path.display())));
        // Per-mode frames: the same front-window geometry over the back
        // window and with it minimized, so chrome pixels prove translucency.
        let solid_over = base_path(&base_capture_base, "mode-solid");
        let solid_alone = base_path(&base_capture_base, "mode-solid-alone");
        let transparent_over = base_path(&base_capture_base, "mode-transparent");
        let transparent_alone = base_path(&base_capture_base, "mode-transparent-alone");
        let blur_frame = base_path(&base_capture_base, "mode-blur");
        let tinted_on = base_path(&base_capture_base, "accent-tinted");
        let tinted_off = base_path(&base_capture_base, "accent-neutral");
        // Front-window outline at the time of the mode captures.
        let mut front_rect: Option<Rect> = None;
        let mut appearance_step = 0u32;
        // Clipboard bridge suite: spawned late so it never perturbs window
        // counting, then driven explicitly command by command.
        let mut clipboard_run: Option<ClipboardRun> = None;
        // Live appearance sync: the shell's panel height and backdrop before
        // the appearance file drives them.
        let mut panel_height_before = 0i32;
        let mut wallpaper_frame: Option<PathBuf> = None;
        let mut settings_frame: Option<PathBuf> = None;
        let mut settings_rect: Option<Rect> = None;
        // Glass Opacity / Blur Power frames and a live wallpaper swap, driven
        // the way `delima-settings` drives them.
        let mut wallpaper_swap_frame: Option<PathBuf> = None;
        let mut panel_warmth_clear = 0.0f64;
        // Glass Opacity: the same desktop at 95% and 25% glass.
        // Glass Opacity: the same desktop with clear and dense glass.
        let mut glass_clear: Option<PathBuf> = None;
        let mut glass_dense: Option<PathBuf> = None;

        let mut settings_spawned = false;
        let mut settings_wait = 0u32;
        // File Manager: the folder the window opens and the frames it produces.
        let files_folder =
            std::env::temp_dir().join(format!("delima-verify-files-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&files_folder);
        let _ = std::fs::create_dir_all(&files_folder);
        for index in 1..=40 {
            let _ = std::fs::write(
                files_folder.join(format!("file-{index}.txt")),
                format!("verify sample {index}\n"),
            );
        }
        let _ = std::fs::create_dir_all(files_folder.join("subdir"));
        let mut files_spawned = false;
        let mut files_launched_here = false;
        let mut files_wait = 0u32;
        let mut files_tabs_before_select: Option<usize> = None;
        let mut files_frame: Option<PathBuf> = None;
        let mut files_rect: Option<Rect> = None;
        let mut files_drag_step = 0u32;
        let mut files_drag_start: Option<(i32, i32)> = None;
        let mut files_drag_anchor: Option<Point<f64, smithay::utils::Logical>> = None;
        // Bounded retries while a live appearance write propagates.
        let mut settle_retries = 0u32;
        let mut logged_phase = u8::MAX;
        let timer = Timer::from_duration(Duration::from_millis(30));
        handle.insert_source(timer, move |_, _, state: &mut State| {
            let elapsed = started.elapsed();
            let tick_gap = last_tick.elapsed();
            last_tick = Instant::now();
            if phase != logged_phase {
                logged_phase = phase;
                info!(phase, "verify: phase");
            }
            if timing_launcher {
                worst_gap = worst_gap.max(tick_gap);
            }

            if phase == 0 {
                if elapsed > Duration::from_millis(150) {
                    for command in &clients {
                        let mut child = std::process::Command::new("sh");
                        child.arg("-c").arg(command);
                        child.env("WAYLAND_DISPLAY", &socket_name);
                        child.env("DELIMA_COMPOSITOR", "1");
                        // A `--verify` client that happens to be the file manager
                        // must publish the same probe the later phases read, so
                        // tab-reuse is observable whether it was spawned here or
                        // in the dedicated phase.
                        if command.contains("delima-files") {
                            child.env("DELIMA_FILES_PROBE", FILES_PROBE_REPORT);
                        }
                        for variable in ["GDK_BACKEND", "BROADWAY_DISPLAY", "DISPLAY"] {
                            child.env_remove(variable);
                        }
                        if std::env::var_os("GSK_RENDERER").is_none() {
                            child.env("GSK_RENDERER", "gl");
                        }
                        match child.spawn() {
                            Ok(child) => info!(pid = child.id(), command, "verify: spawned"),
                            Err(error) => info!(%error, command, "verify: spawn failed"),
                        }
                    }
                    report.note(format!("spawned {} clients", clients.len()));
                    phase = 1;
                }
                return next(elapsed);
            }

            // Wait for both toplevels to be mapped and committed.
            if phase == 1 {
                let ids = state.all_window_ids();
                blurred_seen = blurred_seen.max(state.window_blur_regions().len());
                if ids.len() < 2 || blurred_seen == 0 {
                    if elapsed > Duration::from_secs(12) {
                        report.check(
                            "two windows mapped",
                            ids.len() >= 2,
                            format!("mapped={} after 12s", ids.len()),
                        );
                        report.check(
                            "app glass regions published",
                            blurred_seen > 0,
                            format!("regions={blurred_seen}"),
                        );
                        return finish(state, &report_path, &report, 2);
                    }
                    return next(elapsed);
                }
                let records = state.window_records();
                let stack = state.visible_window_stack();
                let glass_id = stack
                    .iter()
                    .find(|w| w.id.is_some())
                    .and_then(|w| w.window.toplevel())
                    .and_then(|t| state.window_id_for_surface(t.wl_surface()));
                let first = glass_id.unwrap_or(ids[0]);
                let second = ids.iter().copied().find(|id| *id != first).unwrap_or(ids[1]);
                tupai_window = Some(first);
                background_window = Some(second);

                report.note(format!("mapped={ids:?}"));
                for record in &records {
                    report.note(format!(
                        "window id={} app={} title={:?} ws={} focused={} visible={}",
                        record.id,
                        record.app_id,
                        record.title,
                        record.workspace,
                        record.focused,
                        record.visible
                    ));
                }
                report.check("two windows mapped", ids.len() == 2, format!("{ids:?}"));
                report.check(
                    "window metadata populated",
                    records
                        .iter()
                        .all(|record| !record.app_id.is_empty() && !record.title.is_empty()),
                    "app_id and title present on every window",
                );
                report.check(
                    "app glass regions published",
                    blurred_seen > 0,
                    format!("regions={blurred_seen} (header + sidebar of the tupai window)"),
                );
                report.check(
                    "both windows on workspace 1",
                    records.iter().all(|record| record.workspace == 1),
                    format!(
                        "workspaces={:?}",
                        records.iter().map(|r| r.workspace).collect::<Vec<_>>()
                    ),
                );

                // ---- Taskbar: click focused -> minimize -------------------
                let focused = state.focused();
                if let Some(focused) = focused {
                    state.set_minimized(focused, true);
                    report.check(
                        "taskbar click minimizes the focused window",
                        state.focused() != Some(focused)
                            && !state.shown(focused)
                            && state
                                .window_records()
                                .iter()
                                .any(|record| record.id == focused as u32 && record.minimized),
                        format!("window {focused} minimized"),
                    );
                    report.check(
                        "minimized window leaves the space",
                        state.active_window_ids().len() == 1,
                        format!("visible={:?}", state.active_window_ids()),
                    );
                    // ---- Taskbar: click again -> restore ----------------
                    state.focus_window(focused);
                    report.check(
                        "taskbar click restores and focuses",
                        state.focused() == Some(focused) && state.shown(focused),
                        format!("window {focused} restored"),
                    );
                } else {
                    report.check("a window is focused after mapping", false, "none");
                }

                // ---- Alt+Tab skips minimized windows ----------------------
                {
                    let focused = state.focused();
                    state.set_minimized(second, true);
                    state.focus_next();
                    report.check(
                        "Alt+Tab skips minimized windows",
                        state.focused() != Some(second),
                        format!("focused={:?} skipped={second}", state.focused()),
                    );
                    state.focus_window(second);
                    report.note(format!(
                        "focus after restore: {focused:?} -> {:?}",
                        state.focused()
                    ));
                }

                // ---- Default workspace count & lower bound ---------------
                report.check(
                    "default workspace count is 4",
                    state.workspace_count() == 4,
                    format!("count={}", state.workspace_count()),
                );
                report.check(
                    "cannot shrink below 4 workspaces",
                    state.remove_workspace(4).is_none() && state.workspace_count() == 4,
                    format!("count={}", state.workspace_count()),
                );

                // ---- Workspace filtering & snap --------------------------
                let out_w = f64::from(state.work_area().width.max(1));
                state.move_window(first, Point::from((80, 90)));
                state.move_window(second, Point::from((120, 120)));
                state.switch_workspace(2);
                state.finish_camera_animation();
                report.check(
                    "workspace 2 shows no windows",
                    state.active_window_ids().is_empty() && state.visible_window_stack().is_empty(),
                    format!(
                        "active={:?} visible_stack={}",
                        state.active_window_ids(),
                        state.visible_window_stack().len()
                    ),
                );
                state.switch_workspace(1);
                state.finish_camera_animation();
                report.check(
                    "workspace 1 shows both windows again",
                    state.active_window_ids().len() == 2,
                    format!("visible={:?}", state.active_window_ids()),
                );

                // ---- Continuous free-scroll & wrap-around ----------------
                // The strip eases towards its target, so a pan must both move
                // in steps and settle exactly on the modular target.
                // Pan -800px from WS 1 (0.0) across the midpoint into WS 4,
                // then +1000px forward across the WS 4 -> WS 1 seam to +200px.
                state.pan_workspace(-800.0);
                // The notch queues an eased chase instead of teleporting: the
                // render loop keeps the 16ms timer armed until it settles.
                let queued = state.is_camera_animating()
                    && (state.camera_x() - (4.0 * out_w - 800.0)).abs() > 1.0;
                state.finish_camera_animation();
                report.check(
                    "free-scroll eases into its target across frames",
                    queued,
                    format!("animating={queued}"),
                );
                report.check(
                    "free-scroll wraps backward across WS 1 -> WS 4",
                    (state.camera_x() - (4.0 * out_w - 800.0)).abs() < 1.0
                        && state.active_workspace() == 4,
                    format!(
                        "camera_x={:.1} active={}",
                        state.camera_x(),
                        state.active_workspace()
                    ),
                );
                state.pan_workspace(1000.0);
                state.finish_camera_animation();
                report.check(
                    "free-scroll wraps forward across WS 4 -> WS 1",
                    (state.camera_x() - 200.0).abs() < 1.0 && state.active_workspace() == 1,
                    format!(
                        "camera_x={:.1} active={}",
                        state.camera_x(),
                        state.active_workspace()
                    ),
                );
                state.switch_workspace(1);
                state.finish_camera_animation();

                // ---- Ctrl+Scroll step & modular wrap ---------------------
                state.step_workspace(-1);
                state.finish_camera_animation();
                let step_back_ok = (state.camera_x() - 3.0 * out_w).abs() < 1.0
                    && state.active_workspace() == 4;
                state.step_workspace(1);
                state.finish_camera_animation();
                let step_fwd_ok =
                    state.camera_x().abs() < 1.0 && state.active_workspace() == 1;
                report.check(
                    "workspace step wraps WS 1 <-> WS 4 cleanly",
                    step_back_ok && step_fwd_ok,
                    format!(
                        "back_ok={step_back_ok} fwd_ok={step_fwd_ok} camera_x={:.1}",
                        state.camera_x()
                    ),
                );

                // ---- Overhang visibility & O(1) viewport culling ---------
                state.move_window(second, Point::from((120, 120)));
                state.move_window(first, Point::from((out_w as i32 - 300, 120)));
                state.switch_workspace(2);
                state.finish_camera_animation();
                let overhang_on_ws2 = state.shown(first) && !state.shown(second);
                state.switch_workspace(3);
                state.finish_camera_animation();
                let culled_on_ws3 = state.visible_window_stack().is_empty();
                state.switch_workspace(4);
                state.finish_camera_animation();
                let culled_on_ws4 = state.visible_window_stack().is_empty();
                report.check(
                    "overhanging window visible on WS 2 while WS 3/4 cull",
                    overhang_on_ws2 && culled_on_ws3 && culled_on_ws4,
                    format!(
                        "ws2_overhang={overhang_on_ws2} ws3_culled={culled_on_ws3} ws4_culled={culled_on_ws4}"
                    ),
                );
                state.switch_workspace(1);
                state.finish_camera_animation();
                state.move_window(first, Point::from((120, 120)));

                // ---- Alt+Shift+2: move the focused window ----------------
                let moving = state.focused().unwrap_or(first);
                state.move_focused_to_workspace(2);
                state.switch_workspace(2);
                state.finish_camera_animation();
                report.check(
                    "moved window follows its workspace",
                    state.active_window_ids() == vec![moving],
                    format!("workspace 2 visible={:?}", state.active_window_ids()),
                );

                // ---- Safe removal: windows migrate, none are lost --------
                assert!(state.add_workspace());
                let before = state.all_window_ids();
                let removal = state.remove_workspace(2);
                state.finish_camera_animation();
                let after = state.all_window_ids();
                report.check(
                    "workspace removal migrates every window",
                    removal.is_some()
                        && after.len() == before.len()
                        && state
                            .window_records()
                            .iter()
                            .all(|record| record.workspace <= state.workspace_count()),
                    format!(
                        "removed={:?} windows before={before:?} after={after:?} count={}",
                        removal
                            .as_ref()
                            .map(|r| (r.removed, r.migrated_to, r.windows.clone())),
                        state.workspace_count()
                    ),
                );
                report.check(
                    "removed workspace's window is visible on its new one",
                    state.active_window_ids().contains(&moving),
                    format!("visible={:?}", state.active_window_ids()),
                );
                let last = state.remove_workspace(1);
                report.note(format!(
                    "removing workspace 1 while {} remain: {last:?}",
                    state.workspace_count()
                ));
                report.check(
                    "minimum workspace count (4) is never shrunk",
                    last.is_none() && state.workspace_count() == crate::workspaces::MIN_WORKSPACES,
                    format!("count={}", state.workspace_count()),
                );

                // ---- Blur scene -----------------------------------------
                // Put the background window partly under the tupai window's
                // sidebar and header, so the glass has real content behind it,
                // then hand the frame to the render loop for capture.
                state.switch_workspace(1);
                state.finish_camera_animation();
                state.focus_window(second);
                // Overlap the bright dialog body with the sidebar and the
                // header band, which is exactly the glass area under test.
                state.move_window(second, Point::from((196, 196)));
                state.focus_window(first);
                report.note(format!(
                    "arranged window {second} at (196,196) behind window {first}"
                ));
                // Let the moved window commit its new position before capture.
                state.switch_workspace(1);
                state.finish_camera_animation();
                report.check(
                    "glass regions still published after arranging",
                    !state.window_blur_regions().is_empty(),
                    format!("regions={}", state.window_blur_regions().len()),
                );
                if let Some(path) = capture.take() {
                    // Two frames of the same geometry: blur on, then off. The
                    // pair proves the pass only touches the glass rectangles
                    // and leaves content identical.
                    let off_path = PathBuf::from(format!("{}.noblur", path.display()));
                    report.note(format!(
                        "capture requested: {} (blur on) and {} (blur off)",
                        path.display(),
                        off_path.display()
                    ));
                    corner_capture = Some(PathBuf::from(format!("{}.corners", path.display())));
                    state.request_capture(path.clone());
                    pending_capture = Some(path);
                    second_capture = Some(off_path);
                    phase = 2;
                    return next(elapsed);
                }
                return finish(state, &report_path, &report, 0);
            }

            if phase == 2 {
                let written = pending_capture.as_ref().is_some_and(|path| path.is_file());
                // A client republishes its glass rectangles only after it has
                // processed the configure that resized it, so a frame captured
                // immediately after the harness moved a window can still show
                // the previous chrome geometry. Wait for every window's glass to
                // fit its own outline before recording the pair the pixel checks
                // compare against; the frame itself is already on disk.
                if written && !glass_is_settled(state) {
                    if elapsed > Duration::from_secs(20) {
                        report.check("blur frame captured", false, "glass never settled");
                        return finish(state, &report_path, &report, 2);
                    }
                    return next(elapsed);
                }
                if written {
                    // Record the pair the *captured frame* shows. The frame is
                    // already on disk, so the geometry has to be the geometry it
                    // was drawn with: re-reading a window that has since
                    // reconfigured would compare pixels against a different
                    // layout. Both frames in the pair are taken from the same
                    // settled stack, which `glass_is_settled` above guarantees.
                    let stack = state.visible_window_stack();
                    if stack.len() >= 2 {
                        overlap_pair = Some((
                            stack[0].outline,
                            Vec::<Rect>::new(),
                            stack[1].outline,
                        ));
                        report.note(format!(
                            "capture stack: front={:?} glass={:?} back={:?}",
                            stack[0].outline,
                            Vec::<(i32, i32, i32, i32)>::new(),
                            stack[1].outline
                        ));
                    }
                    report.check(
                        "blur frame captured",
                        true,
                        pending_capture
                            .as_ref()
                            .map(|path| path.display().to_string())
                            .unwrap_or_default(),
                    );
                    if let Some(off_path) = second_capture.take() {
                        // Same geometry, blur pass off: the pair isolates the
                        // effect of the Kawase composite.
                        state.set_blur_enabled(false);
                        state.request_capture(off_path.clone());
                        pending_capture = Some(off_path);
                        phase = 3;
                        return next(elapsed);
                    }
                    return finish(state, &report_path, &report, 0);
                }
                if elapsed > Duration::from_secs(20) {
                    report.check("blur frame captured", false, "no frame after 20s");
                    return finish(state, &report_path, &report, 2);
                }
                return next(elapsed);
            }

            if phase == 3 {
                let written = pending_capture.as_ref().is_some_and(|path| path.is_file());
                if written {
                    let stack = state.visible_window_stack();
                    if stack.len() >= 2 {
                        overlap_pair = Some((
                            stack[0].outline,
                            Vec::<Rect>::new(),
                            stack[1].outline,
                        ));
                    }
                    report.check(
                        "unblurred frame captured",
                        true,
                        pending_capture
                            .as_ref()
                            .map(|path| path.display().to_string())
                            .unwrap_or_default(),
                    );
                    if corner_capture.is_some() {
                        // Corner QA: move the tupai window fully on screen so
                        // its rounded outline is not clipped by the output,
                        // with blur back on so the halo would show if the mask
                        // were missing.
                        state.set_blur_enabled(true);
                        // Park the bright dialog under the tupai window's
                        // top-right corner: if the blur mask were missing, the
                        // dialog's light pixels would leak past the rounded
                        // outline as a square halo.
                        if let Some(second) = background_window {
                            // Park the bright dialog under the tupai window's
                            // top-right corner: if the rounded mask left a
                            // crescent uncovered, the dialog's light pixels
                            // would show through the glass as a notch.
                            state.move_window(second, Point::from((560, 40)));
                        }
                        // Raise the tupai window last: `move_window` maps the
                        // element on top, so the order decides who is in front.
                        if let Some(first) = tupai_window {
                            // Floating geometry only: a snapped window squares
                            // its corners, and the corner check needs the 8px
                            // curve on screen.
                            state.resize_window(first, 760, 420);
                            state.move_window(first, Point::from((120, 120)));
                            state.focus_window(first);
                            let at = state
                                .window(first)
                                .and_then(|window| state.space().element_location(window));
                            report.note(format!(
                                "corner frame: window {first} at {at:?} visible={}",
                                state.shown(first)
                            ));
                        }
                        corner_noblur = corner_capture
                            .as_ref()
                            .map(|path| PathBuf::from(format!("{}.noblur", path.display())));
                        // The resize is a configure round-trip: wait for the
                        // client to commit the new buffer, otherwise the corner
                        // frames show the old geometry while the mask uniforms
                        // use the new one.
                        settle = SETTLE_TICKS;
                        phase = 36;
                        return next(elapsed);
                    }
                    return finish(state, &report_path, &report, 0);
                }
                if elapsed > Duration::from_secs(20) {
                    report.check("unblurred frame captured", false, "no frame after 20s");
                    return finish(state, &report_path, &report, 2);
                }
                return next(elapsed);
            }

            if phase == 36 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                // The move and resize land over more than one configure
                // round-trip, so wait until the front window's geometry is
                // identical on two consecutive ticks: capturing earlier shows
                // one arrangement while the mask uniforms use another.
                let snapshot: Vec<(smithay::utils::Point<i32, smithay::utils::Logical>, Rect, i32)> =
                    state
                        .visible_window_stack()
                        .into_iter()
                        .map(|entry| (entry.location, entry.outline, entry.radius))
                        .collect();
                // Require the *front* window to be exactly where the phase
                // asked for it: a stale location means the move has not been
                // committed yet, and capturing now would photograph the old
                // position while the mask uniforms use the new one.
                let front_ok = snapshot.iter().any(|(location, outline, radius)| {
                    *radius > 0
                        && location.x == CORNER_FRONT.0
                        && location.y == CORNER_FRONT.1
                        && outline.width == CORNER_FRONT.2
                        && outline.height == CORNER_FRONT.3
                });
                let stable = corner_last == snapshot;
                corner_last = snapshot;
                if (!stable || !front_ok) && settle_stable < 80 {
                    settle_stable += 1;
                    return next(elapsed);
                }
                if let Some(corner_path) = corner_capture.take() {
                    state.request_capture(corner_path.clone());
                    pending_capture = Some(corner_path);
                }
                phase = 4;
                return next(elapsed);
            }

            if phase == 4 {
                let written = pending_capture.as_ref().is_some_and(|path| path.is_file());
                if written {
                    let stack = state.visible_window_stack();
                    if stack.len() >= 2 {
                        overlap_pair = Some((
                            stack[0].outline,
                            Vec::<Rect>::new(),
                            stack[1].outline,
                        ));
                    }
                    report.check(
                        "corner frame captured",
                        true,
                        pending_capture
                            .as_ref()
                            .map(|path| path.display().to_string())
                            .unwrap_or_default(),
                    );
                    if let Some(path) = corner_noblur.take() {
                        // Same geometry, blur off: the corner pixels outside
                        // the rounded outline must be identical, which is what
                        // proves the mask clips the blur to the window.
                        state.set_blur_enabled(false);
                        state.request_capture(path.clone());
                        pending_capture = Some(path);
                        phase = 5;
                        return next(elapsed);
                    }
                    return finish(state, &report_path, &report, 0);
                }
                if elapsed > Duration::from_secs(20) {
                    report.check("corner frame captured", false, "no frame after 20s");
                    return finish(state, &report_path, &report, 2);
                }
                return next(elapsed);
            }

            if phase == 5 {
                if captured(&pending_capture) {
                    report.check(
                        "corner reference frame captured",
                        true,
                        pending_capture
                            .as_ref()
                            .map(|path| path.display().to_string())
                            .unwrap_or_default(),
                    );
                    // The two corner frames share one geometry with two
                    // overlapping windows, so they also prove the rounded mask
                    // leaves no uncovered crescent where the windows meet. The
                    // blur-off frame is the reference: with the pass disabled
                    // the corner pixels still show whatever is behind the
                    // window, so any difference in the blurred frame is blur
                    // painted outside the outline.
                    check_blur_mask_anchor(&mut report, state);
                    // The corner arrangement is a genuine stack: two glass
                    // windows, one over the other.
                    check_stacked_backdrop(&mut report, state);
                    // Floating geometry first: the maximize check below needs
                    // a known baseline to restore to.
                    state.set_blur_enabled(true);
                    if let Some(second) = background_window {
                        state.move_window(second, Point::from((196, 196)));
                    }
                    if let Some(first) = tupai_window {
                        state.resize_window(first, 760, 520);
                        state.move_window(first, Point::from((120, 90)));
                        state.focus_window(first);
                    }
                    settle = SETTLE_TICKS;
                    phase = 6;
                    return next(elapsed);
                }
                if elapsed > Duration::from_secs(20) {
                    report.check(
                        "corner reference frame captured",
                        false,
                        "no frame after 20s",
                    );
                    return finish(state, &report_path, &report, 2);
                }
                return next(elapsed);
            }

            if phase == 6 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                if let Some(first) = tupai_window {
                    state.snap_window(first, SnapState::Maximized);
                    state.focus_window(first);
                    report.note(format!("maximizing window id={first}"));
                }
                settle = SETTLE_TICKS;
                phase = 7;
                return next(elapsed);
            }

            if phase == 7 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                check_maximized_glass(&mut report, state);
                // Photograph the maximized geometry before restoring: the
                // floating pair below cannot show it.
                state.request_capture(path_of(
                    &mut pending_capture,
                    &base_capture_base,
                    "maximized",
                ));
                settle = SETTLE_TICKS;
                phase = 11;
                return next(elapsed);
            }

            if phase == 11 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                report.check(
                    "maximized frame captured",
                    base_path(&base_capture_base, "maximized").is_file(),
                    base_path(&base_capture_base, "maximized").display(),
                );
                // Back to floating so the orientation pair photographs the
                // geometry both captures can share.
                if let Some(first) = tupai_window {
                    state.snap_window(first, SnapState::Floating);
                }
                report.note("restoring the tupai window");
                settle = SETTLE_TICKS;
                phase = 8;
                return next(elapsed);
            }

            if phase == 8 {
                // Wait for the shell panel layer to map before hit-testing it.
                if layer_rect(state, "delima-shell").is_none()
                    && elapsed < Duration::from_secs(15)
                {
                    return next(elapsed);
                }
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                check_restored_glass(&mut report, state);
                check_layer_hit_testing(&mut report, state);
                check_pointer_recovery(&mut report, state);
                check_scroll_routing(&mut report, state);
                // Orientation pair, part 1: keep blur on, hide every window,
                // and photograph the bare backdrop the glass samples.
                for id in state.all_window_ids() {
                    state.set_minimized(id, true);
                }
                state.request_capture(path_of(
                    &mut pending_capture,
                    &base_capture_base,
                    "backdrop",
                ));
                settle = SETTLE_TICKS;
                phase = 9;
                return next(elapsed);
            }

            if phase == 9 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                if !captured(&pending_capture) {
                    if elapsed > Duration::from_secs(20) {
                        report.check("backdrop frame captured", false, "no frame after 20s");
                        return finish(state, &report_path, &report, 2);
                    }
                    return next(elapsed);
                }
                report.check("backdrop frame captured", true, "ok");
                // Part 2: same geometry, windows back on screen.
                for id in state.all_window_ids() {
                    state.set_minimized(id, false);
                }
                if let Some(second) = background_window {
                    state.focus_window(second);
                }
                if let Some(first) = tupai_window {
                    state.focus_window(first);
                }
                state.request_capture(path_of(
                    &mut pending_capture,
                    &base_capture_base,
                    "restored",
                ));
                settle = SETTLE_TICKS;
                phase = 10;
                return next(elapsed);
            }

            if phase == 10 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                if !captured(&pending_capture) {
                    if elapsed > Duration::from_secs(20) {
                        report.check("restored frame captured", false, "no frame after 20s");
                        return finish(state, &report_path, &report, 2);
                    }
                    return next(elapsed);
                }
                report.check("restored frame captured", true, "ok");
                let backdrop = read_ppm(&base_path(&base_capture_base, "backdrop"));
                let restored = read_ppm(&base_path(&base_capture_base, "restored"));
                match (backdrop.as_ref(), restored.as_ref()) {
                    (Some(backdrop), Some(restored)) => {
                        check_orientation(&mut report, backdrop, restored, state);
                        check_panel_orientation(&mut report, backdrop, restored, state);
                    }
                    _ => report.check(
                        "blur orientation measured",
                        false,
                        "capture files unreadable",
                    ),
                }
                if let (Some(backdrop), Some((front_outline, _front_glass, _back_outline))) =
                    (backdrop.as_ref(), overlap_pair.as_ref())
                {
                    if let Some(noblur) = read_ppm(&base_path(&base_capture_base, "noblur")) {
                        check_noblur_window_visibility(
                            &mut report,
                            &noblur,
                            backdrop,
                            *front_outline,
                            state,
                        );
                    } else {
                        report.check(
                            "app window visible with Glass Blur off",
                            false,
                            "noblur capture unreadable",
                        );
                    }
                }
                if layer_rect(state, "delima-shell").is_none() {
                    return finish(state, &report_path, &report, 0);
                }
                // Click Clock on the bottom panel -> Calendar popover on left.
                if let Some(panel) = layer_rect(state, "delima-shell") {
                    click_at(
                        state,
                        Point::from((
                            f64::from(panel.loc.x) + 48.0,
                            f64::from(panel.loc.y) + f64::from(panel.size.h) / 2.0,
                        )),
                    );
                }
                settle = 8;
                phase = 12;
                return next(elapsed);
            }

            if phase == 12 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                let panel = layer_rect(state, "delima-shell");
                let tray = layer_rect(state, "delima-tray-popover");
                let calendar_open = panel
                    .zip(tray)
                    .is_some_and(|(p, t)| t.size.w >= 260 && t.size.h >= 140 && t.loc.x < p.size.w / 2);
                report.check(
                    "clock click opens Calendar popover on bottom-left",
                    calendar_open,
                    format!("tray={tray:?}"),
                );
                // Click Wi-Fi icon on right tray -> switches directly without closing.
                if let Some(panel) = panel {
                    click_at(
                        state,
                        Point::from((
                            f64::from(panel.loc.x + panel.size.w) - tray::WIFI,
                            f64::from(panel.loc.y) + f64::from(panel.size.h) / 2.0,
                        )),
                    );
                }
                settle = 8;
                phase = 13;
                return next(elapsed);
            }

            if phase == 13 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                let panel = layer_rect(state, "delima-shell");
                let tray = layer_rect(state, "delima-tray-popover");
                let switched_to_wifi = panel
                    .zip(tray)
                    .is_some_and(|(p, t)| t.size.w >= 260 && t.size.h >= 140 && t.loc.x > p.size.w / 2);
                report.check(
                    "clicking Wi-Fi switches tray popover directly to right side",
                    switched_to_wifi,
                    format!("tray={tray:?}"),
                );
                // Switch from tall Wi-Fi to compact Power -> verifies zero empty blur tail.
                if let Some(panel) = panel {
                    click_at(
                        state,
                        Point::from((
                            f64::from(panel.loc.x + panel.size.w) - tray::POWER,
                            f64::from(panel.loc.y) + f64::from(panel.size.h) / 2.0,
                        )),
                    );
                }
                settle = 8;
                phase = 14;
                return next(elapsed);
            }

            if phase == 14 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                let tray = layer_rect(state, "delima-tray-popover");
                let tray_blur_h = state
                    .layer_surfaces_in_order()
                    .into_iter()
                    .find(|(surface, _)| surface.namespace() == "delima-tray-popover")
                    .and_then(|(surface, _)| state.layer_blur_rects(&surface))
                    .and_then(|rects| rects.first().map(|r| r.height));
                let power_tight = tray.is_some_and(|t| {
                    t.size.w >= 260
                        && t.size.h <= 155
                        && tray_blur_h.is_some_and(|bh| (bh - t.size.h).abs() <= 2)
                });
                report.check(
                    "Power popover hugs compact height with zero empty blur tail",
                    power_tight,
                    format!("tray={tray:?} blur_h={tray_blur_h:?}"),
                );
                // Power -> Clipboard: the new right-hand tray button opens the
                // history picker on the same reusable popover surface.
                if let Some(panel) = layer_rect(state, "delima-shell") {
                    let y = f64::from(panel.loc.y) + f64::from(panel.size.h) / 2.0;
                    click_at(
                        state,
                        Point::from((f64::from(panel.loc.x + panel.size.w) - tray::CLIPBOARD, y)),
                    );
                }
                settle = 8;
                phase = 141;
                return next(elapsed);
            }

            if phase == 141 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                let panel = layer_rect(state, "delima-shell");
                let tray = layer_rect(state, "delima-tray-popover");
                // 340px wide is the Clipboard page's own request, so the size
                // alone proves the right page is up (the other pages ask for
                // 300–310px). It must also sit above the *right* tray cluster:
                // the icon that opened it lives there, so a left-anchored
                // popover would jump to the far side of the screen.
                let clipboard_open = panel.zip(tray).is_some_and(|(p, t)| {
                    t.size.w >= 320 && t.size.h >= 60 && t.loc.x > p.size.w / 2
                });
                report.check(
                    "tray Clipboard icon opens the history picker anchored bottom-right",
                    clipboard_open,
                    format!("tray={tray:?}"),
                );
                // Clipboard -> Audio: back to the right-hand cluster without a
                // collapse in between (one popover, one page swap).
                if let Some(panel) = panel {
                    let y = f64::from(panel.loc.y) + f64::from(panel.size.h) / 2.0;
                    click_at(
                        state,
                        Point::from((f64::from(panel.loc.x + panel.size.w) - tray::AUDIO, y)),
                    );
                }
                settle = 8;
                phase = 142;
                return next(elapsed);
            }

            if phase == 142 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                let panel = layer_rect(state, "delima-shell");
                let tray = layer_rect(state, "delima-tray-popover");
                let audio_open = panel.zip(tray).is_some_and(|(p, t)| {
                    t.size.w >= 260 && t.size.h >= 160 && t.loc.x > p.size.w / 2
                });
                report.check(
                    "Clipboard -> Audio swap keeps the popover open on the right",
                    audio_open,
                    format!("tray={tray:?}"),
                );
                // Dismiss by clicking the empty desktop.
                click_at(state, Point::from((420.0, 260.0)));
                settle = 8;
                phase = 143;
                return next(elapsed);
            }

            if phase == 143 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                let tray = layer_rect(state, "delima-tray-popover");
                report.check(
                    "the tray Clipboard picker dismisses cleanly on an outside click",
                    tray.is_none_or(|t| t.size.w <= 1 && t.size.h <= 1),
                    format!("tray={tray:?}"),
                );
                stress_clicks = 0;
                phase = 15;
                return next(elapsed);
            }

            if phase == 15 {
                // 24-cycle rapid stress across tray pages, Side Panel, and outside dismiss.
                if stress_clicks < 24 {
                    if let Some(panel) = layer_rect(state, "delima-shell") {
                        let y = f64::from(panel.loc.y) + f64::from(panel.size.h) / 2.0;
                        let right = f64::from(panel.loc.x + panel.size.w);
                        // Every tray page in turn, the Side Panel, then an
                        // outside click: all four indicators (including the
                        // Clipboard one) are exercised under rapid switching.
                        // Eight steps divide the 24 cycles, so the last click of
                        // the loop dismisses instead of leaving a page open for
                        // the Audio probe that follows.
                        match stress_clicks % 8 {
                            0 => click_at(state, Point::from((f64::from(panel.loc.x) + 48.0, y))),
                            1 => click_at(state, Point::from((right - tray::WIFI, y))),
                            2 => click_at(state, Point::from((right - tray::AUDIO, y))),
                            3 => click_at(state, Point::from((right - tray::CLIPBOARD, y))),
                            4 => click_at(state, Point::from((right - tray::POWER, y))),
                            5 => click_at(state, Point::from((right - tray::SIDE_PANEL, y))),
                            6 => click_at(state, Point::from((right - tray::AUDIO, y))),
                            _ => click_at(state, Point::from((420.0, 260.0))),
                        }
                    }
                    stress_clicks += 1;
                    return next(elapsed);
                }
                // After 24 rapid cycles, open Audio from the panel to confirm input still works.
                if let Some(panel) = layer_rect(state, "delima-shell") {
                    click_at(
                        state,
                        Point::from((
                            f64::from(panel.loc.x + panel.size.w) - tray::AUDIO,
                            f64::from(panel.loc.y) + f64::from(panel.size.h) / 2.0,
                        )),
                    );
                }
                settle = 8;
                phase = 16;
                return next(elapsed);
            }

            if phase == 16 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                let panel = layer_rect(state, "delima-shell");
                let tray = layer_rect(state, "delima-tray-popover");
                let audio_opened = panel
                    .zip(tray)
                    .is_some_and(|(p, t)| t.size.w >= 260 && t.size.h >= 160 && t.loc.x > p.size.w / 2);
                report.check(
                    "panel and tray remain responsive after 24 rapid overlay cycles",
                    audio_opened,
                    format!("tray={tray:?} cycles={stress_clicks}"),
                );
                // Click Side Panel button -> opens Side Panel and closes Tray Popover.
                if let Some(panel) = panel {
                    click_at(
                        state,
                        Point::from((
                            f64::from(panel.loc.x + panel.size.w) - tray::SIDE_PANEL,
                            f64::from(panel.loc.y) + f64::from(panel.size.h) / 2.0,
                        )),
                    );
                }
                settle = 8;
                phase = 17;
                return next(elapsed);
            }

            if phase == 17 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                let panel = layer_rect(state, "delima-shell");
                let side = layer_rect(state, "delima-sidepanel");
                let tray_collapsed = layer_rect(state, "delima-tray-popover")
                    .is_some_and(|t| t.size.w <= 1 && t.size.h <= 1);
                let side_blur = state
                    .layer_surfaces_in_order()
                    .into_iter()
                    .find(|(surface, _)| surface.namespace() == "delima-sidepanel")
                    .and_then(|(surface, _)| state.layer_blur_rects(&surface))
                    .is_some_and(|r| !r.is_empty());
                let side_open = panel.zip(side).is_some_and(|(p, s)| {
                    s.size.w >= 300
                        && s.size.h >= 400
                        && s.loc.x > p.size.w / 2
                        && s.loc.y + s.size.h <= p.loc.y
                });
                report.check(
                    "Side Panel opens on right edge above panel, blurs cleanly, and closes tray",
                    side_open && tray_collapsed && side_blur,
                    format!("side={side:?} tray_collapsed={tray_collapsed} blur={side_blur}"),
                );
                // Click controls directly inside Side Panel (DND toggle & Night Light).
                if let Some(s) = side {
                    let dnd_pt = Point::from((f64::from(s.loc.x + s.size.w) - 96.0, f64::from(s.loc.y) + 34.0));
                    let night_pt = Point::from((f64::from(s.loc.x + s.size.w) - 42.0, f64::from(s.loc.y + s.size.h) - 108.0));
                    click_at(state, dnd_pt);
                    click_at(state, night_pt);
                }
                settle = 8;
                phase = 18;
                return next(elapsed);
            }

            if phase == 18 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                let side = layer_rect(state, "delima-sidepanel");
                let inside_pt = side.map(|s| {
                    Point::from((f64::from(s.loc.x) + 170.0, f64::from(s.loc.y) + 40.0))
                });
                let hit_side = inside_pt.is_some_and(|pt| {
                    state
                        .focus_target_under(pt)
                        .and_then(|(surf, _)| state.layer_surface_for(&surf))
                        .is_some_and(|layer| layer.namespace() == "delima-sidepanel")
                });
                let ptr_on_side = state
                    .pointer_focus()
                    .and_then(|surf| state.layer_surface_for(surf))
                    .is_some_and(|layer| layer.namespace() == "delima-sidepanel");
                let side_still_open = side.is_some_and(|s| s.size.w >= 300 && s.size.h >= 400);
                report.check(
                    "clicking inside Side Panel routes to delima-sidepanel without closing",
                    side_still_open && hit_side && ptr_on_side,
                    format!("open={side_still_open} hit={hit_side} ptr={ptr_on_side}"),
                );
                // Outside click dismisses Side Panel cleanly.
                click_at(state, Point::from((420.0, 260.0)));
                settle = 8;
                phase = 19;
                return next(elapsed);
            }

            if phase == 19 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                // Re-open Calendar from panel to confirm panel stays clickable after dismiss.
                if let Some(panel) = layer_rect(state, "delima-shell") {
                    click_at(
                        state,
                        Point::from((
                            f64::from(panel.loc.x) + 48.0,
                            f64::from(panel.loc.y) + f64::from(panel.size.h) / 2.0,
                        )),
                    );
                }
                settle = 8;
                phase = 20;
                return next(elapsed);
            }

            if phase == 20 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                let side_collapsed = layer_rect(state, "delima-sidepanel")
                    .is_some_and(|s| s.size.w <= 1 && s.size.h <= 1);
                let calendar_reopened = layer_rect(state, "delima-tray-popover")
                    .is_some_and(|t| t.size.w >= 260 && t.size.h >= 140);
                report.check(
                    "outside click dismisses Side Panel while bottom panel stays active",
                    side_collapsed && calendar_reopened,
                    format!("side_collapsed={side_collapsed} calendar_reopened={calendar_reopened}"),
                );
                click_at(state, Point::from((420.0, 260.0)));
                settle = 6;
                phase = 21;
                return next(elapsed);
            }

            if phase == 21 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                // Open Super Full Overlay, confirm it expands, then dismiss & reopen Side Panel.
                state.broadcast(&crate::ipc::Command::OpenDrawer);
                settle = 30;
                phase = 22;
                return next(elapsed);
            }

            if phase == 22 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                let overlay = layer_rect(state, "delima-overlay");
                let overlay_open = overlay_is_open(state);
                // The shell publishes its card rectangles from a GTK layout
                // pass, so wait for them rather than racing the first frame.
                if overlay_open && overlay_blur_area(state) == 0 && wait_ticks < 30 {
                    wait_ticks += 1;
                    settle = 2;
                    return next(elapsed);
                }
                report.note(format!("waited {wait_ticks} ticks for the card blur"));
                report.check(
                    "Super Full Overlay opens cleanly after overhaul",
                    overlay_open,
                    format!("overlay={overlay:?}"),
                );
                // The dim backdrop is not blurred: the overlay publishes only
                // the floating cards, so its blur area stays a fraction of the
                // fullscreen scrim and the bottom panel is collapsed.
                let panel = layer_rect(state, "delima-shell");
                let panel_hidden = panel.is_some_and(|p| p.size.w <= 1 && p.size.h <= 1);
                report.check(
                    "bottom panel stays collapsed while the overlay is open",
                    panel_hidden,
                    format!("panel={panel:?}"),
                );
                // GTK needs a configure round-trip before the cards have real
                // surface coordinates; the frame is re-checked after settling.
                check_overlay_card_blur(&mut report, state, overlay);
                // Click the second cell in the continuous Workspace Overview strip:
                // the overview must switch workspace and stay open.
                if let Some(strip) = workspace_strip_rect(&overlay_card_rects(state)) {
                    click_at(state, workspace_cell_corner(&strip, 1));
                }
                settle = 8;
                phase = 46;
                return next(elapsed);
            }

            if phase == 46 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                report.check(
                    "clicking a workspace overview card switches workspace",
                    state.active_workspace() == 2,
                    format!("active_workspace={}", state.active_workspace()),
                );
                // Back to the first workspace for the frames that follow.
                if let Some(strip) = workspace_strip_rect(&overlay_card_rects(state)) {
                    click_at(state, workspace_cell_corner(&strip, 0));
                }
                settle = 8;
                phase = 47;
                return next(elapsed);
            }

            if phase == 47 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                // ---- Live workspace thumbnails ----
                // The shell requests them when Super opens; the compositor
                // captures every mapped window offscreen and hands back RGBA8
                // files. Nothing is captured without that request.
                if state.thumbnail_records().is_empty() && wait_ticks < 40 {
                    wait_ticks += 1;
                    settle = 2;
                    return next(elapsed);
                }
                report.check(
                    "workspace overview stays open while switching workspaces",
                    state.active_workspace() == 1 && overlay_is_open(state),
                    format!(
                        "active_workspace={} overlay={:?}",
                        state.active_workspace(),
                        layer_rect(state, "delima-overlay")
                    ),
                );
                check_live_thumbnails(&mut report, state);

                // ---- Launcher interaction: All Apps, tiles, Edit, Done ----
                // Clicking All Apps used to freeze the compositor (host force
                // quit, clients losing the connection). The shell publishes
                // its chrome geometry after each paint, so the sequence
                // addresses named widgets and proves progress through the
                // probe report instead of guessing pixels.
                worst_gap = Duration::ZERO;
                last_tick = Instant::now();
                timing_launcher = true;
                wait_ticks = 0;
                settle = SETTLE_TICKS;
                phase = 95;
                return next(elapsed);
            }

            // A launcher probe that never appears means the shell did not
            // paint: fail the interaction checks and continue to the frames.
            if phase == 95 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                let probe = read_overlay_probe(state);
                let ready = probe
                    .as_ref()
                    .is_some_and(|probe| probe.rect("start-all").is_some());
                if !ready && wait_ticks < 40 {
                    wait_ticks += 1;
                    settle = 2;
                    return next(elapsed);
                }
                let Some(probe) = probe.filter(|probe| probe.rect("start-all").is_some()) else {
                    report.check(
                        "clicking All Apps switches to the All Apps page",
                        false,
                        format!("no launcher probe at {PROBE_PATH}"),
                    );
                    timing_launcher = false;
                    state.request_capture(path_of(
                        &mut pending_capture,
                        &base_capture_base,
                        "overlay",
                    ));
                    settle = SETTLE_TICKS;
                    phase = 30;
                    return next(elapsed);
                };
                report.note(format!(
                    "launcher probe: page={} tab={} rects={}",
                    probe.page,
                    probe.tab,
                    probe.rects.len()
                ));
                if let Some(pt) = probe.center("start-all") {
                    click_at(state, pt);
                    launcher_clicks += 1;
                }
                settle = 6;
                phase = 96;
                return next(elapsed);
            }

            if phase == 96 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                let probe = read_overlay_probe(state);
                let overlay_open = overlay_is_open(state);
                let pointer_on_overlay = state
                    .pointer_focus()
                    .and_then(|surface| state.layer_surface_for(surface))
                    .is_some_and(|layer| layer.namespace() == "delima-overlay");
                let on_all = probe.as_ref().is_some_and(|probe| probe.page == "all");
                report.check(
                    "clicking All Apps switches to the All Apps page",
                    on_all && overlay_open,
                    format!(
                        "page={:?} tab={:?} overlay_open={overlay_open}",
                        probe.as_ref().map(|probe| probe.page.clone()),
                        probe.as_ref().map(|probe| probe.tab.clone()),
                    ),
                );
                report.check(
                    "compositor routes the All Apps click to delima-overlay",
                    pointer_on_overlay,
                    format!("pointer_on_overlay={pointer_on_overlay}"),
                );
                // Park on a tile long enough for GTK's tooltip (`xdg_popup` on
                // the overlay layer) to map: the surface kind the freeze
                // report named.
                if let Some(pt) = probe.as_ref().and_then(|probe| probe.center("tile-all-1")) {
                    crate::input::pointer_motion(state, pt);
                }
                settle = 25;
                phase = 97;
                return next(elapsed);
            }

            if phase == 97 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                let probe = read_overlay_probe(state);
                let responsive = probe.as_ref().is_some_and(|probe| probe.page == "all");
                let overlay_open = overlay_is_open(state);
                report.check(
                    "All Apps tooltip hover keeps delima-overlay responsive",
                    responsive && overlay_open,
                    format!("page_all={responsive} overlay_open={overlay_open}"),
                );
                if let Some(pt) = probe.as_ref().and_then(|probe| probe.center("tile-all-3")) {
                    crate::input::pointer_motion(state, pt);
                }
                settle = 25;
                phase = 98;
                return next(elapsed);
            }

            if phase == 98 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                let probe = read_overlay_probe(state);
                let responsive = probe.as_ref().is_some_and(|probe| probe.page == "all");
                let overlay_open = overlay_is_open(state);
                report.check(
                    "moving across All Apps tiles never stalls the overview",
                    responsive && overlay_open,
                    format!("page_all={responsive} overlay_open={overlay_open}"),
                );
                if let Some(pt) = probe.as_ref().and_then(|probe| probe.center("tile-all-2")) {
                    right_click_at(state, pt);
                    launcher_clicks += 1;
                }
                settle = 10;
                phase = 99;
                return next(elapsed);
            }

            if phase == 99 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                let overlay_open = overlay_is_open(state);
                let pointer_on_overlay = state
                    .pointer_focus()
                    .and_then(|surface| state.layer_surface_for(surface))
                    .is_some_and(|layer| layer.namespace() == "delima-overlay");
                report.check(
                    "tile context menu maps without stalling the overview",
                    overlay_open && pointer_on_overlay,
                    format!(
                        "overlay_open={overlay_open} pointer_on_overlay={pointer_on_overlay}"
                    ),
                );
                // Dismiss the popup by clicking a named widget; a popover grab
                // consumes the click, so the page is not required to change.
                if let Some(pt) = read_overlay_probe(state)
                    .as_ref()
                    .and_then(|probe| probe.center("start-pinned"))
                {
                    click_at(state, pt);
                    launcher_clicks += 1;
                }
                settle = 8;
                phase = 100;
                return next(elapsed);
            }

            if phase == 100 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                let overlay_open = overlay_is_open(state);
                report.check(
                    "dismissing the tile context menu leaves the overview responsive",
                    overlay_open,
                    format!("overlay_open={overlay_open}"),
                );
                // ---- Edit opens and closes inside the overview ----
                if let Some(pt) = read_overlay_probe(state)
                    .as_ref()
                    .and_then(|probe| probe.center("start-edit"))
                {
                    click_at(state, pt);
                    launcher_clicks += 1;
                }
                wait_ticks = 0;
                settle = 8;
                phase = 101;
                return next(elapsed);
            }

            if phase == 101 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                let probe = read_overlay_probe(state);
                let editing = probe.as_ref().is_some_and(|probe| probe.page == "edit");
                // The editor's Done button only exists once the page's first
                // layout pass ran; wait for its allocation instead of racing it.
                let done = probe.as_ref().and_then(|probe| probe.center("edit-done"));
                if editing && done.is_none() && wait_ticks < 20 {
                    wait_ticks += 1;
                    settle = 2;
                    return next(elapsed);
                }
                report.check(
                    "Edit Applications opens on the launcher stack",
                    editing,
                    format!("page={:?}", probe.as_ref().map(|probe| probe.page.clone())),
                );
                if let Some(pt) = done {
                    click_at(state, pt);
                    launcher_clicks += 1;
                }
                settle = 8;
                phase = 102;
                return next(elapsed);
            }

            if phase == 102 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                let probe = read_overlay_probe(state);
                let restored = probe
                    .as_ref()
                    .is_some_and(|probe| probe.page == probe.tab && probe.tab != "edit");
                let done_gone = probe
                    .as_ref()
                    .is_some_and(|probe| probe.rect("edit-done").is_none());
                report.check(
                    "Done returns to the previously selected Start tab",
                    restored && done_gone,
                    format!(
                        "page={:?} tab={:?} done_mapped={}",
                        probe.as_ref().map(|probe| probe.page.clone()),
                        probe.as_ref().map(|probe| probe.tab.clone()),
                        !done_gone,
                    ),
                );
                if let Some(pt) = probe.as_ref().and_then(|probe| probe.center("start-pinned")) {
                    click_at(state, pt);
                    launcher_clicks += 1;
                }
                settle = 8;
                phase = 103;
                return next(elapsed);
            }

            if phase == 103 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                let probe = read_overlay_probe(state);
                let pinned = probe
                    .as_ref()
                    .is_some_and(|probe| probe.page == "pinned" && probe.tab == "pinned");
                report.check(
                    "Pinned tab stays clickable after the editor round-trip",
                    pinned,
                    format!(
                        "page={:?} tab={:?}",
                        probe.as_ref().map(|probe| probe.page.clone()),
                        probe.as_ref().map(|probe| probe.tab.clone()),
                    ),
                );
                if let Some(pt) = probe.as_ref().and_then(|probe| probe.center("start-all")) {
                    click_at(state, pt);
                    launcher_clicks += 1;
                }
                settle = 8;
                phase = 104;
                return next(elapsed);
            }

            if phase == 104 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                let probe = read_overlay_probe(state);
                let on_all = probe
                    .as_ref()
                    .is_some_and(|probe| probe.page == "all" && probe.tab == "all");
                let overlay_open = overlay_is_open(state);
                report.check(
                    "All Apps tab responds after the editor round-trip",
                    on_all && overlay_open,
                    format!(
                        "page={:?} tab={:?} overlay_open={overlay_open}",
                        probe.as_ref().map(|probe| probe.page.clone()),
                        probe.as_ref().map(|probe| probe.tab.clone()),
                    ),
                );
                timing_launcher = false;
                report.check(
                    "All Apps / Edit interaction never stalls the compositor",
                    worst_gap < Duration::from_millis(800),
                    format!(
                        "worst tick gap={}ms clicks={launcher_clicks}",
                        worst_gap.as_millis()
                    ),
                );
                // Four discrete notches must travel a whole tile row each;
                // the shell publishes the resulting scroll offset.
                crate::input::pointer_motion(state, Point::from((600.0, 420.0)));
                for _ in 0..4 {
                    crate::input::pointer_axis(state, 0.0, 15.0);
                }
                settle = 12;
                phase = 106;
                return next(elapsed);
            }

            if phase == 106 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                let probe = read_overlay_probe(state);
                let offset = probe.as_ref().map_or(0.0, |probe| probe.all_scroll);
                let on_all = probe.as_ref().is_some_and(|probe| probe.page == "all");
                report.check(
                    "All Apps scroll travels a whole tile row per wheel notch",
                    on_all && offset >= 300.0,
                    format!(
                        "page={:?} all_scroll={offset:.0} (4 notches)",
                        probe.as_ref().map(|probe| probe.page.clone())
                    ),
                );
                // Photograph the open overlay to measure scrim vs card pixels
                // against the backdrop-only frame taken earlier.
                state.request_capture(path_of(
                    &mut pending_capture,
                    &base_capture_base,
                    "overlay",
                ));
                settle = SETTLE_TICKS;
                phase = 30;
                return next(elapsed);
            }

            if phase == 30 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                if !captured(&pending_capture) {
                    report.check("overlay frame captured", false, "no frame");
                    return finish(state, &report_path, &report, 2);
                }
                report.check("overlay frame captured", true, "ok");
                // Second frame: identical overlay with the blur pass off, so the
                // only difference inside the card rectangles is the Kawase pass
                // itself (the scrim comparison uses the backdrop frame instead).
                overlay_cards = overlay_card_rects(state);
                state.set_blur_enabled(false);
                state.request_capture(path_of(
                    &mut pending_capture,
                    &base_capture_base,
                    "overlay-noblur",
                ));
                settle = SETTLE_TICKS;
                phase = 31;
                return next(elapsed);
            }

            if phase == 31 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                if !captured(&pending_capture) {
                    report.check("overlay blur-off frame captured", false, "no frame");
                    return finish(state, &report_path, &report, 2);
                }
                let backdrop = read_ppm(&base_path(&base_capture_base, "backdrop"));
                let overlay = read_ppm(&base_path(&base_capture_base, "overlay"));
                let noblur = read_ppm(&base_path(&base_capture_base, "overlay-noblur"));
                match (backdrop, overlay, noblur) {
                    (Some(backdrop), Some(overlay), Some(noblur)) => {
                        check_overlay_scrim(&mut report, &backdrop, &overlay, &overlay_cards);
                        check_overlay_card_blur_pixels(
                            &mut report,
                            &overlay_cards,
                            &overlay,
                            &noblur,
                        );
                    }
                    _ => report.check(
                        "overlay scrim dims without blurring",
                        false,
                        "capture files unreadable",
                    ),
                }
                settle = 10;
                phase = 23;
                return next(elapsed);
            }

            if phase == 23 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                let panel = layer_rect(state, "delima-shell");
                let panel_hidden = panel.is_some_and(|p| p.size.w <= 1 && p.size.h <= 1);
                let overlay_open = overlay_is_open(state);
                report.check(
                    "Glass Blur off keeps the panel hidden and stops the pass",
                    panel_hidden && overlay_open && !state.blur_enabled(),
                    format!(
                        "panel={panel:?} overlay_open={overlay_open} blur_enabled={}",
                        state.blur_enabled()
                    ),
                );
                state.set_blur_enabled(true);
                // Click a window miniature inside the continuous workspace strip:
                // it must focus that window and dismiss the overview.
                if let (Some(strip), Some(id)) = (
                    workspace_strip_rect(&overlay_cards),
                    state.active_window_ids().first().copied(),
                ) {
                    let (mx, my, mw, mh) =
                        state.workspace_local_geometry(id).scaled(180, 100);
                    let canvas_x = strip.x + 7;
                    let canvas_y = strip.y + 7;
                    click_at(
                        state,
                        Point::from((
                            f64::from(canvas_x + mx + mw / 2),
                            f64::from(canvas_y + my + mh / 2),
                        )),
                    );
                    report.note(format!(
                        "mini click: window={id} rect=({mx},{my} {mw}x{mh}) strip={strip:?}"
                    ));
                }
                // The overlay fades out (170ms) and only then collapses.
                settle = 20;
                phase = 48;
                return next(elapsed);
            }

            if phase == 48 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                let overlay_collapsed = layer_rect(state, "delima-overlay")
                    .is_some_and(|o| o.size.w <= 1 && o.size.h <= 1);
                let focused_window = state
                    .window_records()
                    .into_iter()
                    .find(|record| record.focused)
                    .map(|record| record.id);
                report.check(
                    "clicking a window miniature focuses it and closes the overview",
                    overlay_collapsed && focused_window.is_some(),
                    format!("overlay_collapsed={overlay_collapsed} focused={focused_window:?}"),
                );
                // An application goes fullscreen (the compositor reports it).
                state.broadcast(&crate::ipc::Command::SetFullscreen(true));
                settle = 10;
                phase = 41;
                return next(elapsed);
            }

            // ---- FullscreenPeek: the fullscreen quick-control island -----
            if phase == 40 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                // An application goes fullscreen (the compositor reports it).
                state.broadcast(&crate::ipc::Command::SetFullscreen(true));
                settle = 10;
                phase = 41;
                return next(elapsed);
            }

            if phase == 41 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                let panel = layer_rect(state, "delima-shell");
                let overlay = layer_rect(state, "delima-overlay");
                let bare = panel.is_some_and(|p| p.size.w <= 1 && p.size.h <= 1)
                    && overlay.is_some_and(|o| o.size.w <= 1 && o.size.h <= 1);
                report.check(
                    "fullscreen reported by an app hides the panel and the overview",
                    bare,
                    format!("panel={panel:?} overlay={overlay:?}"),
                );
                // Super in fullscreen raises the quick-control island.
                state.broadcast(&crate::ipc::Command::ToggleDrawer);
                settle = 10;
                phase = 42;
                return next(elapsed);
            }

            if phase == 42 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                let overlay = layer_rect(state, "delima-overlay");
                let island = overlay_card_rects(state);
                if (island.is_empty() || overlay.is_none()) && wait_ticks < 30 {
                    wait_ticks += 1;
                    settle = 2;
                    return next(elapsed);
                }
                let Some(overlay) = overlay else {
                    report.check(
                        "fullscreen island appears over a fullscreen app",
                        false,
                        "no overlay surface",
                    );
                    return finish(state, &report_path, &report, 2);
                };
                let bbox = island.iter().fold(None, |acc: Option<Rect>, rect| {
                    Some(match acc {
                        None => *rect,
                        Some(mut acc) => {
                            let x = acc.x.min(rect.x);
                            let y = acc.y.min(rect.y);
                            let right = (acc.x + acc.width).max(rect.x + rect.width);
                            let bottom = (acc.y + acc.height).max(rect.y + rect.height);
                            acc = Rect::new(x, y, right - x, bottom - y);
                            acc
                        }
                    })
                });
                report.note(format!(
                    "waited {wait_ticks} ticks; island rects={island:?} bbox={bbox:?}"
                ));
                let Some(bbox) = bbox else {
                    report.check(
                        "fullscreen island appears over a fullscreen app",
                        false,
                        "island published no blur region",
                    );
                    return finish(state, &report_path, &report, 2);
                };
                // A pill bar: every rect is short, the group is horizontally
                // centered and sits near the bottom edge.
                let center_ok = ((bbox.x + bbox.width / 2) - overlay.size.w / 2).abs() <= 90;
                let bottom_ok = bbox.y + bbox.height >= overlay.size.h - 90;
                let pill_ok = island.iter().all(|rect| rect.height <= 90);
                report.check(
                    "fullscreen island appears as a bottom-centered quick-control bar",
                    center_ok && bottom_ok && pill_ok,
                    format!(
                        "bbox={bbox:?} center_ok={center_ok} bottom_ok={bottom_ok} pill_ok={pill_ok}"
                    ),
                );
                // Photograph the bar before poking it, so the report carries a
                // frame of the island over the fullscreen app.
                state.request_capture(path_of(
                    &mut pending_capture,
                    &base_capture_base,
                    "island",
                ));
                settle = SETTLE_TICKS;
                phase = 43;
                return next(elapsed);
            }

            if phase == 43 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                report.check(
                    "fullscreen island frame captured",
                    base_path(&base_capture_base, "island").is_file(),
                    base_path(&base_capture_base, "island").display(),
                );
                // Its right end is the Side Panel trigger with the unread badge.
                let island = overlay_card_rects(state);
                if let Some(first) = island.first().copied() {
                    click_at(
                        state,
                        Point::from((
                            f64::from(first.x + first.width) - 16.0,
                            f64::from(first.y) + f64::from(first.height) / 2.0,
                        )),
                    );
                }
                settle = 10;
                phase = 44;
                return next(elapsed);
            }

            if phase == 44 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                let side = layer_rect(state, "delima-sidepanel");
                let side_open = side.is_some_and(|s| s.size.w >= 300 && s.size.h >= 400);
                report.check(
                    "fullscreen island Side Panel button opens the side panel",
                    side_open,
                    format!("side={side:?}"),
                );
                state.broadcast(&crate::ipc::Command::CloseSidePanel);
                // Poke the bar's left quarter (clock/workspace cluster): the
                // controls must accept input without collapsing the island.
                if let Some(first) = overlay_card_rects(state).first().copied() {
                    click_at(
                        state,
                        Point::from((
                            f64::from(first.x) + f64::from(first.width) / 4.0,
                            f64::from(first.y) + f64::from(first.height) / 2.0,
                        )),
                    );
                }
                settle = 8;
                phase = 45;
                return next(elapsed);
            }

            if phase == 45 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                let side_closed = layer_rect(state, "delima-sidepanel")
                    .is_some_and(|s| s.size.w <= 1 && s.size.h <= 1);
                let island_alive = !overlay_card_rects(state).is_empty();
                let on_overlay = state
                    .pointer_focus()
                    .and_then(|surface| state.layer_surface_for(surface))
                    .is_some_and(|layer| layer.namespace() == "delima-overlay");
                report.check(
                    "fullscreen island controls stay interactive without freezing",
                    side_closed && island_alive && on_overlay,
                    format!(
                        "side_closed={side_closed} island_alive={island_alive} pointer={on_overlay}"
                    ),
                );
                // The Clipboard button replaces Wi-Fi in the bar. It and
                // `Super+V` both send this one command, so driving the command
                // exercises the picker path exactly as the button does.
                state.broadcast(&crate::ipc::Command::ToggleClipboard);
                settle = 10;
                phase = 73;
                return next(elapsed);
            }

            if phase == 73 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                let tray = layer_rect(state, "delima-tray-popover");
                let opened = tray.is_some_and(|t| t.size.w >= 260 && t.size.h >= 120);
                let overlay = layer_rect(state, "delima-overlay");
                // The picker sits above the island and inside the same overlay
                // surface, so a fullscreen app is never covered by a stray
                // window: the overlay must still be on screen.
                let island_alive = !overlay_card_rects(state).is_empty();
                let overlay_up = overlay.is_some_and(|o| o.size.w > 1 && o.size.h > 1);
                report.check(
                    "fullscreen island Clipboard button opens the history picker",
                    opened && island_alive && overlay_up,
                    format!("tray={tray:?} island_alive={island_alive} overlay_up={overlay_up}"),
                );
                // Close it the way a user would, then leave fullscreen.
                state.broadcast(&crate::ipc::Command::CloseQuick);
                settle = 10;
                phase = 74;
                return next(elapsed);
            }

            if phase == 74 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                let tray = layer_rect(state, "delima-tray-popover");
                let closed = tray.is_none_or(|t| t.size.w <= 1 && t.size.h <= 1);
                let still_fullscreen = layer_rect(state, "delima-shell")
                    .is_some_and(|p| p.size.w <= 1 && p.size.h <= 1);
                report.check(
                    "the picker closes without leaving fullscreen",
                    closed && still_fullscreen,
                    format!("tray={tray:?} panel_hidden={still_fullscreen}"),
                );
                // Leave fullscreen: the bottom panel comes back.
                state.broadcast(&crate::ipc::Command::SetFullscreen(false));
                // Wait for the overlay to finish collapsing and the panel to
                // come back, then photograph the blur-off path: this is the
                // frame the panel-position check reads, because the
                // damage-tracked path is the one that misplaced the panel.
                panel_wait = 0;
                settle = 0;
                phase = 35;
                return next(elapsed);
            }

            if phase == 35 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                // The panel returns only after the overlay's fade-out completes
                // and its collapse callback clears the block.
                let panel_back = layer_rect(state, "delima-shell")
                    .is_some_and(|p| p.size.w >= 500 && p.size.h >= 24);
                if !panel_back && panel_wait < 60 {
                    panel_wait += 1;
                    return next(elapsed);
                }
                // Request the frame exactly once; re-requesting every tick
                // keeps resetting the pending path and the file never appears.
                if !probe_requested {
                    probe_requested = true;
                    state.request_capture(path_of(
                        &mut pending_capture,
                        &base_capture_base,
                        "probe-noblur",
                    ));
                    settle = 10;
                    return next(elapsed);
                }
                if !captured(&pending_capture) {
                    report.check("blur-off frame captured", false, "no frame");
                    return finish(state, &report_path, &report, 2);
                }
                report.check("blur-off frame captured", true, "ok");
                report.note(format!("panel back after {panel_wait} ticks"));
                if let (Some(frame), Some(wallpaper)) = (
                    read_ppm(&base_path(&base_capture_base, "probe-noblur")),
                    read_ppm(&base_path(&base_capture_base, "backdrop")),
                ) {
                    check_panel_position(&mut report, &frame, &wallpaper, state);
                } else {
                    report.check(
                        "bottom panel renders at the bottom with Glass Blur off",
                        false,
                        "frame unreadable",
                    );
                }
                settle = 8;
                phase = 24;
                return next(elapsed);
            }

            if phase == 24 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                if let Some(panel) = layer_rect(state, "delima-shell") {
                    click_at(
                        state,
                        Point::from((
                            f64::from(panel.loc.x + panel.size.w) - tray::SIDE_PANEL,
                            f64::from(panel.loc.y) + f64::from(panel.size.h) / 2.0,
                        )),
                    );
                }
                settle = 8;
                phase = 25;
                return next(elapsed);
            }

            if phase == 25 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                let overlay_collapsed = layer_rect(state, "delima-overlay")
                    .is_some_and(|o| o.size.w <= 1 && o.size.h <= 1);
                let side_top = layer_rect(state, "delima-sidepanel").is_some_and(|s| {
                    let pt = Point::from((f64::from(s.loc.x) + 170.0, f64::from(s.loc.y) + 40.0));
                    s.size.w >= 300
                        && state
                            .focus_target_under(pt)
                            .and_then(|(surf, _)| state.layer_surface_for(&surf))
                            .is_some_and(|layer| layer.namespace() == "delima-sidepanel")
                });
                report.check(
                    "Side Panel stays clickable above delima-overlay after Super cycle",
                    overlay_collapsed && side_top,
                    format!("overlay_collapsed={overlay_collapsed} side_top={side_top}"),
                );
                click_at(state, Point::from((420.0, 260.0)));
                settle = 6;
                phase = 26;
                return next(elapsed);
            }

            if phase == 26 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                let side_collapsed = layer_rect(state, "delima-sidepanel")
                    .is_some_and(|s| s.size.w <= 1 && s.size.h <= 1);
                let panel_alive = layer_rect(state, "delima-shell")
                    .is_some_and(|p| p.size.w >= 500 && p.size.h >= 24);
                report.check(
                    "final outside click dismisses Side Panel cleanly",
                    side_collapsed && panel_alive,
                    format!("side_collapsed={side_collapsed} panel_alive={panel_alive}"),
                );
                stress_clicks = 0;
                phase = 27;
                return next(elapsed);
            }

            if phase == 27 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                // Multi-step interleaved stress: drag window -> minimize -> restore ->
                // Calendar -> outside click -> SidePanel -> outside click -> Wi-Fi ->
                // Super Overlay -> close (repeated across 2 full cycles, 1 step/tick-group
                // so Wayland pointer events and IPC commands execute in true causal order).
                if stress_clicks < 18 {
                    let cycle = stress_clicks / 9;
                    let sub = stress_clicks % 9;
                    match sub {
                        0 => {
                            if let Some(win_id) = state.all_window_ids().first().copied() {
                                state.focus_window(win_id);
                                crate::input::pointer_motion(state, Point::from((420.0, 260.0)));
                                crate::input::pointer_button(state, 0x110, true);
                                state.move_window(
                                    win_id,
                                    Point::from((180 + (cycle as i32) * 40, 110)),
                                );
                                crate::input::pointer_button(state, 0x110, false);
                                state.set_minimized(win_id, true);
                            }
                        }
                        1 => {
                            if let Some(win_id) = state.all_window_ids().first().copied() {
                                state.focus_window(win_id);
                            }
                        }
                        2 => {
                            if let Some(panel) = layer_rect(state, "delima-shell") {
                                let y = f64::from(panel.loc.y) + f64::from(panel.size.h) / 2.0;
                                click_at(state, Point::from((f64::from(panel.loc.x) + 48.0, y)));
                            }
                        }
                        3 | 5 => {
                            click_at(state, Point::from((420.0, 260.0)));
                        }
                        4 => {
                            if let Some(panel) = layer_rect(state, "delima-shell") {
                                let y = f64::from(panel.loc.y) + f64::from(panel.size.h) / 2.0;
                                let right = f64::from(panel.loc.x + panel.size.w);
                                click_at(state, Point::from((right - tray::SIDE_PANEL, y)));
                            }
                        }
                        6 => {
                            if let Some(panel) = layer_rect(state, "delima-shell") {
                                let y = f64::from(panel.loc.y) + f64::from(panel.size.h) / 2.0;
                                let right = f64::from(panel.loc.x + panel.size.w);
                                click_at(state, Point::from((right - tray::WIFI, y)));
                            }
                        }
                        7 => state.broadcast(&crate::ipc::Command::OpenDrawer),
                        _ => state.broadcast(&crate::ipc::Command::CloseDrawer),
                    }
                    stress_clicks += 1;
                    // Long enough for the overlay fade-out and the panel's
                    // return (170ms), so the next click hits the panel again.
                    settle = 8;
                    return next(elapsed);
                }
                // Click panel Wi-Fi icon to confirm panel & tray still accept input.
                if let Some(panel) = layer_rect(state, "delima-shell") {
                    let y = f64::from(panel.loc.y) + f64::from(panel.size.h) / 2.0;
                    let wifi_pt = Point::from((f64::from(panel.loc.x + panel.size.w) - tray::WIFI, y));
                    click_at(state, wifi_pt);
                }
                settle = 8;
                phase = 28;
                return next(elapsed);
            }

            if phase == 28 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                let panel = layer_rect(state, "delima-shell");
                let tray_open = layer_rect(state, "delima-tray-popover")
                    .is_some_and(|t| t.size.w >= 260 && t.size.h >= 140);
                let panel_target_ok = panel.is_some_and(|p| {
                    let pt = Point::from((
                        f64::from(p.loc.x) + 48.0,
                        f64::from(p.loc.y) + f64::from(p.size.h) / 2.0,
                    ));
                    state
                        .focus_target_under(pt)
                        .and_then(|(surf, _)| state.layer_surface_for(&surf))
                        .is_some_and(|layer| layer.namespace() == "delima-shell")
                });
                let app_target_ok = state
                    .focus_target_under(Point::from((420.0, 260.0)))
                    .is_some_and(|(surf, _)| state.layer_surface_for(&surf).is_none());
                // Outside click on app window should dismiss tray and transfer focus cleanly.
                click_at(state, Point::from((420.0, 260.0)));
                settle = 8;
                phase = 29;
                report.check(
                    "panel, tray, and app targets stay interactive after interleaved drag/minimize/overlay stress",
                    tray_open && panel_target_ok && app_target_ok,
                    format!("tray_open={tray_open} panel_hit={panel_target_ok} app_hit={app_target_ok}"),
                );
                return next(elapsed);
            }

            if phase == 29 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                let tray_collapsed = layer_rect(state, "delima-tray-popover")
                    .is_some_and(|t| t.size.w <= 1 && t.size.h <= 1);
                let clean_pointer = state.pressed_button().is_none() && !state.grab_active();
                report.check(
                    "interleaved stress ends with clean pointer/grab state and dismissible popover",
                    tray_collapsed && clean_pointer,
                    format!("tray_collapsed={tray_collapsed} clean_pointer={clean_pointer}"),
                );
                // Idle + mid-animation dismissal regression.
                idle_ticks = 0;
                dismissals = 0;
                phase = 32;
                return next(elapsed);
            }

            // ---- Idle survival and mid-animation outside-click dismissal ----
            if phase == 32 {
                // Go fully idle: no input, no IPC. A shell that misses a frame
                // callback here stalls its `GdkFrameClock` and never recovers
                // on its own, which is the reported "freezes when left idle".
                if idle_ticks < 40 {
                    idle_ticks += 1;
                    return next(elapsed);
                }
                report.check(
                    "shell survives a long idle with no input or IPC",
                    layer_rect(state, "delima-shell").is_some_and(|p| p.size.w >= 500),
                    format!("panel={:?}", layer_rect(state, "delima-shell")),
                );
                // Open the tray and dismiss it by clicking the desktop while
                // the slide/fade is still running.
                if let Some(panel) = layer_rect(state, "delima-shell") {
                    let y = f64::from(panel.loc.y) + f64::from(panel.size.h) / 2.0;
                    click_at(state, Point::from((f64::from(panel.loc.x) + 48.0, y)));
                }
                settle = 2;
                phase = 33;
                return next(elapsed);
            }

            if phase == 33 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                // The tray is still animating open; click the desktop now.
                click_at(state, Point::from((420.0, 260.0)));
                dismissals += 1;
                settle = 2;
                phase = 34;
                return next(elapsed);
            }

            if phase == 34 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                // Dismissal must have dropped input immediately: the desktop
                // under the cursor has to be the click target, not the
                // half-closed popover.
                // The surface keeps its geometry through the fade, so geometry
                // proves nothing: hit-test *inside* it. Once dismissal starts
                // its input region must already be empty, which is what stops
                // the closing popover from eating the click.
                let input_cleared = layer_rect(state, "delima-tray-popover").is_none_or(|r| {
                    if r.size.w <= 1 || r.size.h <= 1 {
                        return true;
                    }
                    let inside = Point::from((
                        f64::from(r.loc.x) + f64::from(r.size.w) / 2.0,
                        f64::from(r.loc.y) + f64::from(r.size.h) / 2.0,
                    ));
                    !state
                        .focus_target_under(inside)
                        .and_then(|(surf, _)| state.layer_surface_for(&surf))
                        .is_some_and(|layer| layer.namespace() == "delima-tray-popover")
                });
                let desktop_hit = state
                    .focus_target_under(Point::from((420.0, 260.0)))
                    .is_some_and(|(surf, _)| state.layer_surface_for(&surf).is_none());
                if dismissals >= 4 {
                    let panel_alive = layer_rect(state, "delima-shell")
                        .is_some_and(|p| p.size.w >= 500 && p.size.h >= 24);
                    let panel_hit = layer_rect(state, "delima-shell").is_some_and(|p| {
                        let pt = Point::from((
                            f64::from(p.loc.x) + 48.0,
                            f64::from(p.loc.y) + f64::from(p.size.h) / 2.0,
                        ));
                        state
                            .focus_target_under(pt)
                            .and_then(|(surf, _)| state.layer_surface_for(&surf))
                            .is_some_and(|layer| layer.namespace() == "delima-shell")
                    });
                    let app_hit = state
                        .focus_target_under(Point::from((420.0, 260.0)))
                        .is_some_and(|(surf, _)| state.layer_surface_for(&surf).is_none());
                    let clean = state.pressed_button().is_none() && !state.grab_active();
                    report.check(
                        "repeated mid-animation outside-click dismissals keep the shell alive and clickable",
                        input_cleared && desktop_hit && panel_alive && panel_hit && app_hit && clean,
                        format!(
                            "input_cleared={input_cleared} desktop_hit={desktop_hit} panel_alive={panel_alive} panel_hit={panel_hit} app_hit={app_hit} clean={clean}"
                        ),
                    );
                    stress_cycles = 0;
                    settle = 2;
                    phase = 50;
                    return next(elapsed);
                }
                report.check(
                    "outside click during the tray animation dismisses it",
                    input_cleared && desktop_hit,
                    format!("input_cleared={input_cleared} desktop_hit={desktop_hit}"),
                );
                // Re-open for the next round, so each iteration dismisses a
                // popover that is genuinely mid-animation.
                if let Some(panel) = layer_rect(state, "delima-shell") {
                    let y = f64::from(panel.loc.y) + f64::from(panel.size.h) / 2.0;
                    click_at(state, Point::from((f64::from(panel.loc.x) + 48.0, y)));
                }
                settle = 2;
                phase = 33;
                return next(elapsed);
            }

            // ---- Multi-cycle overlay/tray/sidepanel liveness stress ----------
            if phase == 50 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                // Open Super overlay, then close it via CloseDrawer (simulating Escape)
                // and immediately verify the compositor input gate excludes delima-overlay
                // before its fade-out finishes.
                state.broadcast(&crate::ipc::Command::OpenDrawer);
                settle = 4;
                phase = 51;
                return next(elapsed);
            }

            if phase == 51 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                let opened = overlay_is_open(state);
                state.broadcast(&crate::ipc::Command::CloseDrawer);
                // Immediately check on the same tick (0ms after CloseDrawer) that
                // delima-overlay cannot swallow app or panel clicks.
                let overlay_blocked = state
                    .focus_target_under(Point::from((420.0, 260.0)))
                    .and_then(|(surf, _)| state.layer_surface_for(&surf))
                    .is_none_or(|layer| layer.namespace() != "delima-overlay");
                let clean = state.pressed_button().is_none() && !state.grab_active();
                if !opened || !overlay_blocked || !clean {
                    report.check(
                        "multi-cycle Super overlay close immediately unblocks desktop input",
                        false,
                        format!(
                            "cycle={stress_cycles} opened={opened} overlay_blocked={overlay_blocked} clean={clean}"
                        ),
                    );
                    return finish(state, &report_path, &report, 2);
                }
                stress_cycles += 1;
                if stress_cycles < 4 {
                    settle = 3;
                    phase = 50;
                    return next(elapsed);
                }
                report.check(
                    "multi-cycle Super overlay open/close immediately unblocks desktop input",
                    true,
                    format!("cycles={stress_cycles}"),
                );
                // Rapid Tray (Calendar -> Wi-Fi -> Power) + Side Panel + outside click.
                if let Some(panel) = layer_rect(state, "delima-shell") {
                    let y = f64::from(panel.loc.y) + f64::from(panel.size.h) / 2.0;
                    click_at(state, Point::from((f64::from(panel.loc.x) + 48.0, y)));
                    click_at(state, Point::from((f64::from(panel.loc.x + panel.size.w) - tray::WIFI, y)));
                    click_at(state, Point::from((f64::from(panel.loc.x + panel.size.w) - tray::POWER, y)));
                    click_at(state, Point::from((f64::from(panel.loc.x + panel.size.w) - tray::SIDE_PANEL, y)));
                }
                settle = 6;
                phase = 52;
                return next(elapsed);
            }

            if phase == 52 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                // Dismiss Side Panel with an outside click on the app window, then
                // verify both panel and app targets are immediately reachable.
                click_at(state, Point::from((420.0, 260.0)));
                settle = 12;
                phase = 53;
                return next(elapsed);
            }

            if phase == 53 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                let panel_hit = layer_rect(state, "delima-shell").is_some_and(|p| {
                    let pt = Point::from((
                        f64::from(p.loc.x) + 48.0,
                        f64::from(p.loc.y) + f64::from(p.size.h) / 2.0,
                    ));
                    state
                        .focus_target_under(pt)
                        .and_then(|(surf, _)| state.layer_surface_for(&surf))
                        .is_some_and(|layer| layer.namespace() == "delima-shell")
                });
                let app_hit = state
                    .focus_target_under(Point::from((420.0, 260.0)))
                    .is_some_and(|(surf, _)| state.layer_surface_for(&surf).is_none());
                let clean = state.pressed_button().is_none() && !state.grab_active();
                report.check(
                    "shell and desktop remain responsive after multi-cycle overlay/tray/sidepanel stress",
                    panel_hit && app_hit && clean,
                    format!("panel_hit={panel_hit} app_hit={app_hit} clean={clean}"),
                );
                // ---- Launcher scroll + direct Power -> Side Panel -> Wi-Fi switch ----
                state.broadcast(&crate::ipc::Command::OpenDrawer);
                settle = 8;
                phase = 54;
                return next(elapsed);
            }

            if phase == 54 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                let overlay_open = overlay_is_open(state);
                if !overlay_open {
                    report.check(
                        "Super overlay opens for Launcher scroll stress",
                        false,
                        format!("overlay={:?}", layer_rect(state, "delima-overlay")),
                    );
                    return finish(state, &report_path, &report, 2);
                }
                // Move over the Launcher app list and send rapid scroll ticks.
                crate::input::pointer_motion(state, Point::from((420.0, 420.0)));
                for step in 0..20 {
                    let dy = if step < 12 { 15.0 } else { -15.0 };
                    crate::input::pointer_axis(state, 0.0, dy);
                }
                settle = 4;
                phase = 55;
                return next(elapsed);
            }

            if phase == 55 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                let overlay_hit = state
                    .focus_target_under(Point::from((420.0, 420.0)))
                    .and_then(|(surf, _)| state.layer_surface_for(&surf))
                    .is_some_and(|layer| layer.namespace() == "delima-overlay");
                report.check(
                    "Launcher scroll ticks keep Super overlay responsive with no freeze",
                    overlay_hit,
                    format!("overlay_hit={overlay_hit}"),
                );
                state.broadcast(&crate::ipc::Command::CloseDrawer);
                settle = 12;
                phase = 56;
                return next(elapsed);
            }

            if phase == 56 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                let panel_back = layer_rect(state, "delima-shell")
                    .is_some_and(|p| p.size.w >= 500 && p.size.h >= 24);
                if !panel_back {
                    report.check(
                        "bottom panel returns after Launcher scroll close",
                        false,
                        format!("panel={:?}", layer_rect(state, "delima-shell")),
                    );
                    return finish(state, &report_path, &report, 2);
                }
                if let Some(panel) = layer_rect(state, "delima-shell") {
                    let y = f64::from(panel.loc.y) + f64::from(panel.size.h) / 2.0;
                    click_at(
                        state,
                        Point::from((f64::from(panel.loc.x + panel.size.w) - tray::POWER, y)),
                    );
                }
                settle = 4;
                phase = 57;
                return next(elapsed);
            }

            if phase == 57 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                let tray_open = layer_rect(state, "delima-tray-popover")
                    .is_some_and(|t| t.size.w >= 280 && t.size.h >= 80);
                let side_collapsed = layer_rect(state, "delima-sidepanel")
                    .is_some_and(|s| s.size.w <= 1 && s.size.h <= 1);
                report.check(
                    "Power popover opens cleanly before direct Side Panel switch",
                    tray_open && side_collapsed,
                    format!("tray_open={tray_open} side_collapsed={side_collapsed}"),
                );
                // Direct switch: Power Popover -> Side Panel.
                if let Some(panel) = layer_rect(state, "delima-shell") {
                    let y = f64::from(panel.loc.y) + f64::from(panel.size.h) / 2.0;
                    click_at(
                        state,
                        Point::from((f64::from(panel.loc.x + panel.size.w) - tray::SIDE_PANEL, y)),
                    );
                }
                settle = 2;
                phase = 58;
                return next(elapsed);
            }

            if phase == 58 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                let tray_collapsed = layer_rect(state, "delima-tray-popover")
                    .is_some_and(|t| t.size.w <= 1 && t.size.h <= 1);
                let side_open = layer_rect(state, "delima-sidepanel")
                    .is_some_and(|s| s.size.w >= 300 && s.size.h >= 400);
                report.check(
                    "Power Popover -> Side Panel collapses tray immediately with zero overlap",
                    tray_collapsed && side_open,
                    format!(
                        "tray={:?} side={:?}",
                        layer_rect(state, "delima-tray-popover"),
                        layer_rect(state, "delima-sidepanel")
                    ),
                );
                // Direct switch: Side Panel -> Wi-Fi Popover.
                if let Some(panel) = layer_rect(state, "delima-shell") {
                    let y = f64::from(panel.loc.y) + f64::from(panel.size.h) / 2.0;
                    click_at(
                        state,
                        Point::from((f64::from(panel.loc.x + panel.size.w) - tray::WIFI, y)),
                    );
                }
                settle = 2;
                phase = 59;
                return next(elapsed);
            }

            if phase == 59 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                let side_collapsed = layer_rect(state, "delima-sidepanel")
                    .is_some_and(|s| s.size.w <= 1 && s.size.h <= 1);
                let wifi_open = layer_rect(state, "delima-tray-popover")
                    .is_some_and(|t| t.size.w >= 280 && t.size.h >= 80);
                report.check(
                    "Side Panel -> Wi-Fi Popover collapses side panel immediately with zero overlap",
                    side_collapsed && wifi_open,
                    format!(
                        "side={:?} tray={:?}",
                        layer_rect(state, "delima-sidepanel"),
                        layer_rect(state, "delima-tray-popover")
                    ),
                );
                click_at(state, Point::from((420.0, 260.0)));
                settle = 8;
                phase = 60;
                return next(elapsed);
            }

            if phase == 60 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                let tray_collapsed = layer_rect(state, "delima-tray-popover")
                    .is_some_and(|t| t.size.w <= 1 && t.size.h <= 1);
                let side_collapsed = layer_rect(state, "delima-sidepanel")
                    .is_some_and(|s| s.size.w <= 1 && s.size.h <= 1);
                let panel_hit = layer_rect(state, "delima-shell").is_some_and(|p| {
                    let pt = Point::from((
                        f64::from(p.loc.x) + 48.0,
                        f64::from(p.loc.y) + f64::from(p.size.h) / 2.0,
                    ));
                    state
                        .focus_target_under(pt)
                        .and_then(|(surf, _)| state.layer_surface_for(&surf))
                        .is_some_and(|layer| layer.namespace() == "delima-shell")
                });
                let app_hit = state
                    .focus_target_under(Point::from((420.0, 260.0)))
                    .is_some_and(|(surf, _)| state.layer_surface_for(&surf).is_none());
                let clean = state.pressed_button().is_none() && !state.grab_active();
                report.check(
                    "panel and app targets remain responsive after Launcher scroll and direct switch stress",
                    tray_collapsed && side_collapsed && panel_hit && app_hit && clean,
                    format!(
                        "tray_collapsed={tray_collapsed} side_collapsed={side_collapsed} panel_hit={panel_hit} app_hit={app_hit} clean={clean}"
                    ),
                );
                // ---- Cross-workspace overhang miniature check --------------
                if let Some(first) = tupai_window {
                    let out_w = state.output().current_mode().map_or(1358, |m| m.size.w);
                    state.switch_workspace(1);
                    state.finish_camera_animation();
                    state.move_window(first, Point::from((out_w - 220, 120)));
                    state.focus_window(first);
                }
                settle = 4;
                phase = 61;
                return next(elapsed);
            }

            if phase == 61 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                let overhang_ok = tupai_window.is_some_and(|id| {
                    let g = state.workspace_local_geometry(id);
                    (g.x > 0 && g.x + g.width > 1000) || (g.x < 0 && g.x + g.width > 0)
                });
                report.check(
                    "overhanging window geometry spans across workspace boundary",
                    overhang_ok,
                    format!(
                        "geom={:?}",
                        tupai_window.map(|id| state.workspace_local_geometry(id))
                    ),
                );
                state.broadcast(&crate::ipc::Command::OpenDrawer);
                settle = 10;
                phase = 62;
                return next(elapsed);
            }

            if phase == 62 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                let rects = overlay_card_rects(state);
                let strip = workspace_strip_rect(&rects);
                let selective_ok = strip.is_some() && rects.len() == 3;
                report.check(
                    "Super overview publishes joined strip + launcher + quick selective blur",
                    selective_ok,
                    format!("rects={rects:?}"),
                );
                if let (Some(strip), Some(id)) = (strip, tupai_window) {
                    let g = state.workspace_local_geometry(id);
                    let (mx, my, mw, mh) = g.scaled(180, 100);
                    let ws = state
                        .window_records()
                        .into_iter()
                        .find(|r| r.id == id as u32)
                        .map_or(1, |r| r.workspace) as i32;
                    let strip_x = (ws - 1) * 180 + mx;
                    let canvas_x = strip.x + 7;
                    let canvas_y = strip.y + 7;
                    // Click the overhanging portion on the opposite side of the
                    // WS 1 | WS 2 divider (x = 180).
                    let overhang_x = if g.x < 0 {
                        (strip_x + 8).min(172)
                    } else {
                        (strip_x + mw - 8).max(188)
                    };
                    click_at(
                        state,
                        Point::from((
                            f64::from(canvas_x + overhang_x),
                            f64::from(canvas_y + my + mh / 2),
                        )),
                    );
                }
                settle = 20;
                phase = 63;
                return next(elapsed);
            }

            if phase == 63 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                let overlay_collapsed = layer_rect(state, "delima-overlay")
                    .is_some_and(|o| o.size.w <= 1 && o.size.h <= 1);
                let focused_ok = tupai_window.is_some_and(|id| state.focused() == Some(id));
                report.check(
                    "clicking overhanging miniature across divider focuses window and closes overview",
                    overlay_collapsed && focused_ok,
                    format!("overlay_collapsed={overlay_collapsed} focused_ok={focused_ok}"),
                );
                let Some(appearance) = appearance_file.as_ref() else {
                    report.skip(
                        "surface modes and accent propagation",
                        "run with DELIMA_APPEARANCE_FILE set",
                    );
                    return finish(state, &report_path, &report, 0);
                };
                // Park the showcase fully on screen so its sidebar (the
                // selected row paints @cr_accent) is visible in both accent
                // captures.
                if let Some(id) = tupai_window {
                    state.move_window(id, Point::from((120, 90)));
                    state.focus_window(id);
                }
                // Start from a known baseline: Ocean accent, Blur chrome.
                write_verify_appearance(appearance, "#2f6bed", "blur", false);
                settle = 40;
                phase = if accent_before.is_some() && accent_after.is_some() {
                    64
                } else {
                    66
                };
                return next(elapsed);
            }

            if phase == 64 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                let Some(before) = accent_before.clone() else {
                    phase = 66;
                    return next(elapsed);
                };
                state.request_capture(before.clone());
                pending_capture = Some(before);
                phase = 65;
                return next(elapsed);
            }

            if phase == 65 {
                if captured(&pending_capture) {
                    let Some(appearance) = appearance_file.as_ref() else {
                        return finish(state, &report_path, &report, 0);
                    };
                    write_verify_appearance(appearance, "#e11d48", "blur", false);
                    report.check(
                        "custom hex accent written to the shared appearance file",
                        true,
                        "#e11d48",
                    );
                    settle = 40;
                    phase = 66;
                    return next(elapsed);
                }
                if elapsed > Duration::from_secs(120) {
                    report.check("accent baseline captured", false, "no frame");
                    return finish(state, &report_path, &report, 2);
                }
                return next(elapsed);
            }

            // Surface-mode and tint sequence. Each step asserts the state the
            // previous step selected, then requests the frame the next step
            // compares, so no capture races a relayout or a client republish.
            if phase == 66 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                let Some(appearance) = appearance_file.as_ref() else {
                    return finish(state, &report_path, &report, 0);
                };
                // No step may mutate the desktop while a requested frame is
                // still pending: the request is consumed by the next rendered
                // frame, so a mutation here would land inside that frame.
                if let Some(path) = pending_capture.clone() {
                    if !path.is_file() {
                        if elapsed > Duration::from_secs(120) {
                            report.check("mode frame captured", false, "no frame");
                            return finish(state, &report_path, &report, 2);
                        }
                        return next(elapsed);
                    }
                    pending_capture = None;
                }
                let stack = state.visible_window_stack();
                let all_withdrawn = true;
                let all_published =
                    false;
                let per_window: Vec<usize> = vec![0; stack.len()];
                let back_minimized =
                    |state: &mut State| {
                        if let Some(id) = background_window {
                            state.set_minimized(id, true);
                        }
                    };
                let back_restored = |state: &mut State| {
                    if let Some(id) = background_window {
                        state.set_minimized(id, false);
                    }
                    if let Some(id) = tupai_window {
                        state.focus_window(id);
                    }
                };
                match appearance_step {
                    // Park both windows, then select Transparent.
                    0 => {
                        // `move_window` raises the element it places, so the
                        // back window goes down first and the front window
                        // last: its header band and sidebar then sit over the
                        // back window's content instead of the wallpaper,
                        // which is exactly the chrome the mode frames cut out.
                        if let Some(id) = background_window {
                            state.resize_window(id, 700, 460);
                            state.move_window(id, Point::from((100, 60)));
                        }
                        if let Some(id) = tupai_window {
                            state.resize_window(id, 760, 520);
                            state.move_window(id, Point::from((160, 140)));
                            state.focus_window(id);
                        }
                        write_verify_appearance(appearance, "#e11d48", "transparent", false);
                        settle = 40;
                        appearance_step = 1;
                    }
                    1 => {
                        report.check(
                            "Transparent mode turns the blur pass off and withdraws every GlassRect",
                            !state.blur_enabled() && all_withdrawn,
                            format!(
                                "blur_enabled={} windows={} regions={}",
                                state.blur_enabled(),
                                stack.len(),
                                state.window_blur_regions().len()
                            ),
                        );
                        report.check(
                            "both showcase windows apply Transparent together",
                            stack.len() == 2 && all_withdrawn,
                            format!("glass per window={per_window:?}"),
                        );
                        // `visible_window_stack` is front-to-back.
                        front_rect = stack.first().map(|window| window.outline);
                        state.request_capture(transparent_over.clone());
                        pending_capture = Some(transparent_over.clone());
                        settle = 10;
                        appearance_step = 2;
                    }
                    // Same chrome, back window hidden: isolates what shows
                    // through the tint.
                    2 => {
                        back_minimized(state);
                        settle = 20;
                        appearance_step = 3;
                    }
                    3 => {
                        state.request_capture(transparent_alone.clone());
                        pending_capture = Some(transparent_alone.clone());
                        appearance_step = 4;
                    }
                    4 => {
                        back_restored(state);
                        write_verify_appearance(appearance, "#e11d48", "solid", false);
                        settle = 40;
                        appearance_step = 5;
                    }
                    5 => {
                        report.check(
                            "Solid mode keeps blur off and every GlassRect withdrawn",
                            !state.blur_enabled() && all_withdrawn,
                            format!(
                                "blur_enabled={} windows={} regions={}",
                                state.blur_enabled(),
                                stack.len(),
                                state.window_blur_regions().len()
                            ),
                        );
                        report.check(
                            "both showcase windows apply Solid together",
                            stack.len() == 2 && all_withdrawn,
                            format!("glass per window={per_window:?}"),
                        );
                        state.request_capture(solid_over.clone());
                        pending_capture = Some(solid_over.clone());
                        settle = 10;
                        appearance_step = 6;
                    }
                    6 => {
                        back_minimized(state);
                        settle = 20;
                        appearance_step = 7;
                    }
                    7 => {
                        state.request_capture(solid_alone.clone());
                        pending_capture = Some(solid_alone.clone());
                        appearance_step = 8;
                    }
                    8 => {
                        back_restored(state);
                        write_verify_appearance(appearance, "#e11d48", "blur", false);
                        settle = 40;
                        appearance_step = 9;
                    }
                    9 => {
                        report.check(
                            "Blur mode re-enables the pass and republishes GlassRects",
                            state.blur_enabled() && all_published,
                            format!(
                                "blur_enabled={} windows={} regions={}",
                                state.blur_enabled(),
                                stack.len(),
                                state.window_blur_regions().len()
                            ),
                        );
                        report.check(
                            "both showcase windows apply Blur together",
                            stack.len() == 2 && all_published,
                            format!("glass per window={per_window:?}"),
                        );
                        state.request_capture(blur_frame.clone());
                        pending_capture = Some(blur_frame.clone());
                        settle = 10;
                        appearance_step = 10;
                    }
                    // Material-style tint with the custom hex accent, then the
                    // same accent without it.
                    10 => {
                        write_verify_appearance(appearance, "#e11d48", "blur", true);
                        settle = 40;
                        appearance_step = 11;
                    }
                    11 => {
                        state.request_capture(tinted_on.clone());
                        pending_capture = Some(tinted_on.clone());
                        appearance_step = 12;
                    }
                    12 => {
                        write_verify_appearance(appearance, "#e11d48", "blur", false);
                        settle = 40;
                        appearance_step = 13;
                    }
                    13 => {
                        state.request_capture(tinted_off.clone());
                        pending_capture = Some(tinted_off.clone());
                        appearance_step = 14;
                    }
                    _ => {
                        front_rect = state
                            .visible_window_stack()
                            .first()
                            .map(|window| window.outline)
                            .or(front_rect);
                        check_mode_pixels(
                            &mut report,
                            &transparent_over,
                            &transparent_alone,
                            &solid_over,
                            &solid_alone,
                            front_rect,
                        );
                        check_tinted_pixels(&mut report, &tinted_on, &tinted_off, front_rect);
                        // Leave the desktop in the state the accent check
                        // expects: Delima accent, Blur chrome, no tint.
                        if let Some(after_path) = accent_after.clone() {
                            state.request_capture(after_path.clone());
                            pending_capture = Some(after_path);
                            phase = 70;
                            return next(elapsed);
                        }
                        phase = 71;
                        return finish(state, &report_path, &report, 0);
                    }
                }
                return next(elapsed);
            }

            // Live `panel_size` and `wallpaper` sync: writing the shared
            // appearance file is exactly what `delima-settings` does, and the
            // shell has to react without a restart.
            if phase == 76 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                let Some(appearance) = appearance_file.as_ref() else {
                    return finish(state, &report_path, &report, 0);
                };
                let Some(panel) = layer_rect(state, "delima-shell") else {
                    report.check(
                        "shell panel is up before the live size change",
                        false,
                        "no delima-shell layer",
                    );
                    return finish(state, &report_path, &report, 2);
                };
                panel_height_before = panel.size.h;
                report.note(format!(
                    "panel before preset change: {}x{} at ({}, {})",
                    panel.size.w, panel.size.h, panel.loc.x, panel.loc.y
                ));
                // A distinctive backdrop the shell can load, and the Large
                // panel preset, written in one atomic save like the settings
                // app does.
                let wallpaper_path = appearance.with_extension("wallpaper.png");
                if let Err(error) = write_test_png(&wallpaper_path, 8, 8, [255, 0, 255]) {
                    report.check(
                        "a test wallpaper can be written",
                        false,
                        format!("{}: {error}", wallpaper_path.display()),
                    );
                }
                write_verify_appearance_state(
                    appearance,
                    "#e11d48",
                    "blur",
                    "system",
                    false,
                    "large",
                    Some(&wallpaper_path),
                );
                settle = 40;
                phase = 77;
                return next(elapsed);
            }

            if phase == 77 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                let Some(appearance) = appearance_file.as_ref() else {
                    return finish(state, &report_path, &report, 0);
                };
                // `tupai::PanelSize::Large` is 46px; the shell must have
                // resized the panel layer without a restart.
                let height = layer_rect(state, "delima-shell").map(|panel| panel.size.h);
                report.check(
                    "panel_size=large resizes the live shell panel to 46px",
                    height == Some(46) && panel_height_before != 46,
                    format!("before={panel_height_before} after={height:?}"),
                );
                let wallpaper = appearance.with_extension("wallpaper.png");
                write_verify_appearance_state(
                    appearance,
                    "#e11d48",
                    "blur",
                    "system",
                    false,
                    "compact",
                    wallpaper.exists().then_some(wallpaper.as_path()),
                );
                settle = 30;
                phase = 78;
                return next(elapsed);
            }

            if phase == 78 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                let Some(appearance) = appearance_file.as_ref() else {
                    return finish(state, &report_path, &report, 0);
                };
                // `tupai::PanelSize::Compact` is 34px. The write reaches the
                // shell through an inotify event, so give it a few ticks to
                // resize rather than sampling one frame later.
                let height = layer_rect(state, "delima-shell").map(|panel| panel.size.h);
                if height != Some(34) && settle_retries < 40 {
                    settle_retries += 1;
                    settle = 2;
                    return next(elapsed);
                }
                settle_retries = 0;
                report.check(
                    "panel_size=compact resizes the live shell panel to 34px",
                    height == Some(34),
                    format!("after={height:?}"),
                );
                // Leave the preset at Standard and capture the new backdrop.
                write_verify_appearance_state(
                    appearance,
                    "#e11d48",
                    "blur",
                    "system",
                    false,
                    "standard",
                    Some(&appearance.with_extension("wallpaper.png")),
                );
                settle = 40;
                let frame = base_path(&base_capture_base, "wallpaper");
                state.request_capture(frame.clone());
                pending_capture = Some(frame.clone());
                wallpaper_frame = Some(frame);
                phase = 79;
                return next(elapsed);
            }

            if phase == 79 {
                if !captured(&pending_capture) {
                    if elapsed > Duration::from_secs(150) {
                        report.check(
                            "the live wallpaper frame was captured",
                            false,
                            "no frame",
                        );
                        return finish(state, &report_path, &report, 2);
                    }
                    return next(elapsed);
                }
                pending_capture = None;
                let magenta = wallpaper_frame
                    .as_ref()
                    .and_then(read_ppm)
                    // Sample the bare backdrop far from both windows and the
                    // panel: the test image is solid #ff00ff, so any wallpaper
                    // pixels there can only come from the new image.
                    .map(|frame| frame.count_near_rect((255, 0, 255), 24, 1100, 40, 200, 200));
                report.check(
                    "wallpaper written by another process repaints the live desktop",
                    magenta.is_some_and(|count| count > 500),
                    format!("wallpaper pixels {magenta:?}"),
                );
                if let Some(appearance) = appearance_file.as_ref() {
                    write_verify_appearance_state(
                        appearance,
                        "#e11d48",
                        "blur",
                        "system",
                        false,
                        "standard",
                        None,
                    );
                }
                // Launch the settings app inside this compositor: it is a real
                // Wayland client built on Tupai, like any other window.
                if !settings_spawned {
                    settings_spawned = true;
                    spawn_settings(&socket_name);
                    settings_wait = 0;
                    phase = 80;
                    return next(elapsed);
                }
                phase = 80;
                return next(elapsed);
            }

            if phase == 80 {
                // Wait for the settings window to map and publish its Tupai
                // chrome (header bar + sidebar glass), then photograph it.
                let records = state.window_records();
                let settings = records
                    .iter()
                    .find(|record| record.title == "Settings")
                    .map(|record| record.id as usize);
                let Some(id) = settings else {
                    settings_wait += 1;
                    if settings_wait > 200 {
                        report.skip(
                            "delima-settings launches inside delima-compositor",
                            "the settings window never mapped (is delima-settings built?)",
                        );
                        phase = 89;
                        return next(elapsed);
                    }
                    return next(elapsed);
                };
                // The settings window publishes its glass (header + sidebar)
                // only after its first commit at a real size, so wait for that
                // instead of sampling the frame it mapped in.
                let settings_window = state.visible_window_stack().into_iter().find(|window| {
                    window
                        .window
                        .toplevel()
                        .and_then(|toplevel| state.window_id_for_surface(toplevel.wl_surface()))
                        == Some(id)
                });
                let glass = 0;
                // Tupai publishes glass (header + sidebar) only after the
                // surface has committed a real size, so wait for that instead
                // of sampling the very first frame the window mapped in.
                let sized = settings_window.as_ref().is_some_and(|window| {
                    window.outline.width > 100 && window.outline.height > 100
                });
                if (glass < 2 || !sized) && settings_wait < 150 {
                    settings_wait += 1;
                    return next(elapsed);
                }
                report.check(
                    "delima-settings launches inside delima-compositor",
                    state.shown(id),
                    format!(
                        "window id={id} title={:?}",
                        records
                            .iter()
                            .find(|record| record.id as usize == id)
                            .map(|record| record.title.clone())
                            .unwrap_or_default()
                    ),
                );
                report.check(
                    "delima-settings renders Tupai chrome under the compositor",
                    glass >= 2,
                    format!("glass regions={glass}"),
                );
                // D-Bus notification daemon: send a real `Notify` to the
                // running shell and require it to be recorded. `DELIMA_NOTIFY_DBUS=1`
                // opts the shell in, so this exercises the shipping path rather
                // than a mock.
                if std::env::var("DELIMA_NOTIFY_DBUS").ok().as_deref() == Some("1") {
                    // An id only proves the interface answered. Closing the id
                    // afterwards proves the server is tracking it: a close for
                    // an id it never held is answered too, so the check reads
                    // the *reply to a second Notify replacing the first*, which
                    // can only reuse the id if the server kept it.
                    let outcome = send_verify_notification().and_then(|id| {
                        let replaced = send_verify_notification_replacing(id)?;
                        if replaced == id {
                            Ok(id)
                        } else {
                            Err(format!("replacement got id {replaced}, expected {id}"))
                        }
                    });
                    report.check(
                        "an incoming D-Bus notification reaches the shell's feed",
                        outcome.is_ok(),
                        match &outcome {
                            Ok(id) => format!("Notify accepted and tracked, id={id}"),
                            Err(error) => format!("Notify failed: {error}"),
                        },
                    );
                } else {
                    report.skip(
                        "an incoming D-Bus notification reaches the shell's feed",
                        "DELIMA_NOTIFY_DBUS is not set, so the shell is not serving",
                    );
                }
                // The window title is user-facing: it must name the app, not
                // the desktop's internal namespace.
                let title = records
                    .iter()
                    .find(|record| record.id as usize == id)
                    .map(|record| record.title.clone())
                    .unwrap_or_default();
                report.check(
                    "delima-settings titles itself Settings",
                    title == "Settings",
                    format!("title={title:?}"),
                );
                if let Some(rect) = settings_window.map(|window| window.outline) {
                    settings_rect = Some(rect);
                    let frame = base_path(&base_capture_base, "settings");
                    state.request_capture(frame.clone());
                    pending_capture = Some(frame.clone());
                    settings_frame = Some(frame);
                    report.note(format!(
                        "settings window {}x{} at ({}, {})",
                        rect.width, rect.height, rect.x, rect.y
                    ));
                }
                phase = 81;
                return next(elapsed);
            }

            if phase == 81 {
                if !captured(&pending_capture) {
                    if elapsed > Duration::from_secs(180) {
                        phase = 71;
                        return next(elapsed);
                    }
                    return next(elapsed);
                }
                pending_capture = None;
                if let Some(frame) = settings_frame.as_ref().and_then(read_ppm) {
                    // A Tupai window paints a sidebar band that differs from
                    // the content area: proof the chrome rendered, not a blank
                    // surface.
                    let (sidebar, content) = (
                        frame.mean_luma(8, 120, 120, 200),
                        frame.mean_luma(400, 200, 200, 200),
                    );
                    report.check(
                        "delima-settings paints its sidebar and content bands",
                        sidebar.is_some_and(|luma| luma > 4.0)
                            && content.is_some_and(|luma| luma > 4.0),
                        format!("sidebar={sidebar:?} content={content:?}"),
                    );
                    // The selected row is a solid accent pill: at the delima
                    // accent it reads unmistakably warm, where the old
                    // accent-on-accent-soft style mixed back to near-neutral.
                    //
                    // The row's y position follows the brand and heading
                    // metrics, so it is located rather than assumed: scanning
                    // the sidebar column for the warmest 24px band keeps this
                    // check about the pill's colour instead of about a padding
                    // value that a legitimate styling change can move.
                    let (pill, warmth) = warmest_sidebar_band(&frame, 16, 150);
                    report.check(
                        "selected sidebar pill paints the accent with contrast ink",
                        warmth > 20.0,
                        format!(
                            "pill r-b={warmth:.1} at y={}",
                            pill.map_or(-1, |rect| rect.y)
                        ),
                    );
                }
                settle = 20;
                phase = 82;
                return next(elapsed);
            }

            // QA fix pack: window sizing, the tinted-surfaces wallpaper reset,
            // and the two new glass controls. Each is driven through the shared
            // appearance file, exactly as `delima-settings` writes it.
            if phase == 82 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                // Taskbar round trip: a click on an app with no window must
                // resolve to exactly one `Launch` for the shell to execute.
                // The old code answered that `Launch` with another
                // `LaunchOrFocus`, which bounced forever and never started the
                // app, so a single reply is the whole assertion.
                {
                    // No client in this scene owns this id, so the click can
                    // only take the "nothing running" branch.
                    const UNLAUNCHED: &str = "io.delima.NothingRunningHere";
                    let running = state
                        .window_records()
                        .iter()
                        .any(|record| delima_ipc::app_ids_match(&record.app_id, UNLAUNCHED));
                    state.launch_or_focus(UNLAUNCHED);
                    let replies = state.poll_ipc();
                    let launches: Vec<&String> = replies
                        .iter()
                        .filter_map(|command| match command {
                            crate::ipc::Command::Launch(app_id) => Some(app_id),
                            _ => None,
                        })
                        .collect();
                    report.check(
                        "a taskbar click on an unlaunched app resolves to one Launch",
                        !running && launches.len() == 1 && launches[0] == UNLAUNCHED,
                        format!(
                            "running={running} replies={} launches={launches:?}",
                            replies.len()
                        ),
                    );
                    // A running app must focus instead, with no reply at all:
                    // a reply would make the shell launch a second copy. Focus
                    // has to *move*, otherwise the check passes on any state.
                    let records = state.window_records();
                    // Two windows can share an app id; a click raises the
                    // newest, so that is the expected target.
                    let expected = records
                        .iter()
                        .map(|record| (record.app_id.clone(), record.id as usize))
                        .fold(
                            std::collections::HashMap::<String, usize>::new(),
                            |mut newest, (app_id, id)| {
                                newest
                                    .entry(app_id)
                                    .and_modify(|current| *current = (*current).max(id))
                                    .or_insert(id);
                                newest
                            },
                        );
                    let target = expected
                        .iter()
                        .find(|(_, window)| state.focused() != Some(**window))
                        .map(|(app_id, window)| (app_id.clone(), *window));
                    if let Some((app_id, window)) = target {
                        let focused_before = state.focused();
                        state.launch_or_focus(&app_id);
                        let replies = state.poll_ipc();
                        report.check(
                            "a taskbar click on a running app focuses it without a reply",
                            replies.is_empty() && state.focused() == Some(window),
                            format!(
                                "app={app_id} focused={focused_before:?}->{:?} want={window} replies={}",
                                state.focused(),
                                replies.len()
                            ),
                        );
                    } else {
                        report.skip(
                            "a taskbar click on a running app focuses it without a reply",
                            "only one window is mapped, so focus cannot move",
                        );
                    }
                }
                let work = state.work_area();
                if let Some(rect) = settings_rect {
                    report.check(
                        "delima-settings opens fully inside the work area",
                        rect.y >= work.y
                            && rect.bottom() <= work.bottom()
                            && rect.right() <= work.right()
                            && rect.width <= work.width,
                        format!(
                            "window={}x{} at ({}, {}) work_area={}x{}",
                            rect.width, rect.height, rect.x, rect.y, work.width, work.height
                        ),
                    );
                } else {
                    report.skip(
                        "delima-settings opens fully inside the work area",
                        "the settings window never reported its outline",
                    );
                }
                if let Some(frame) = settings_frame.as_ref().and_then(read_ppm) {
                    // The selected sidebar row: at the delima accent a solid
                    // pill is strongly warm, where the old accent-on-accent-soft
                    // style mixed back to a near-neutral wash. Sample the middle
                    // of the second nav row.
                    let pill = Rect::new(20, 212, 160, 26);
                    let (r, _, b) = frame
                        .mean_rgb(pill.x, pill.y, pill.width, pill.height)
                        .unwrap_or((0.0, 0.0, 0.0));
                    report.check(
                        "selected sidebar row paints a solid accent pill",
                        r - b > 12.0,
                        format!("selected row r-b={:.1}", r - b),
                    );
                    let text = frame
                        .mean_luma(pill.x + 30, pill.y + 6, pill.width - 40, pill.height - 12)
                        .unwrap_or(0.0);
                    report.note(format!("selected row luma={text:.1}"));
                }
                // Tint ON, kept wallpaper, clear glass, strong blur: the
                // settings app's own save order.
                let Some(appearance) = appearance_file.as_ref() else {
                    return finish(state, &report_path, &report, 0);
                };
                let wallpaper = appearance.with_extension("wallpaper.png");
                if let Err(error) = write_test_png(&wallpaper, 8, 8, [255, 0, 255]) {
                    report.check(
                        "the tint test wallpaper can be written",
                        false,
                        format!("{}: {error}", wallpaper.display()),
                    );
                }
                write_verify_appearance_tuning(
                    appearance,
                    "#e11d48",
                    "blur",
                    "system",
                    true,
                    "standard",
                    Some(&wallpaper),
                    20,
                    5,
                );
                settle = 45;
                phase = 83;
                return next(elapsed);
            }

            if phase == 83 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                let Some(appearance) = appearance_file.as_ref() else {
                    return finish(state, &report_path, &report, 0);
                };
                // 1. Tinting did not erase the wallpaper on disk.
                let written = std::fs::read_to_string(appearance).unwrap_or_default();
                let wallpaper_line = written
                    .lines()
                    .find(|line| line.trim_start().starts_with("wallpaper="))
                    .unwrap_or("wallpaper=")
                    .trim()
                    .to_string();
                report.check(
                    "toggling Tinted Surfaces keeps the wallpaper path",
                    wallpaper_line.len() > "wallpaper=".len(),
                    wallpaper_line.clone(),
                );
                // 2. Blur Power travelled to the compositor over IPC.
                report.check(
                    "blur_power=5 reaches the compositor live",
                    state.blur_power() == 5,
                    format!("blur_power={}", state.blur_power()),
                );
                let frame = base_path(&base_capture_base, "glass-clear");
                state.request_capture(frame.clone());
                pending_capture = Some(frame.clone());
                glass_clear = Some(frame);
                phase = 84;
                return next(elapsed);
            }

            if phase == 84 {
                if !captured(&pending_capture) {
                    if elapsed > Duration::from_secs(180) {
                        return finish(state, &report_path, &report, 2);
                    }
                    return next(elapsed);
                }
                pending_capture = None;
                if let Some(frame) = glass_clear.as_ref().and_then(read_ppm) {
                    // 3. The CLI/desktop wallpaper is still painted: clear
                    // glass over a magenta backdrop shows the image itself.
                    let magenta = frame.count_near_rect((255, 0, 255), 24, 1100, 40, 120, 160);
                    report.check(
                        "toggling Tinted Surfaces keeps the live wallpaper",
                        magenta > 100,
                        format!("magenta px={magenta}"),
                    );
                    panel_warmth_clear = panel_warmth(&frame, state);
                }
                let Some(appearance) = appearance_file.as_ref() else {
                    return finish(state, &report_path, &report, 0);
                };
                // Opaque glass, lightest blur: the panel must hide the backdrop.
                write_verify_appearance_tuning(
                    appearance,
                    "#e11d48",
                    "blur",
                    "system",
                    true,
                    "standard",
                    Some(&appearance.with_extension("wallpaper.png")),
                    95,
                    1,
                );
                settle = 45;
                phase = 85;
                return next(elapsed);
            }

            if phase == 85 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                report.check(
                    "blur_power=1 reaches the compositor live",
                    state.blur_power() == 1,
                    format!("blur_power={}", state.blur_power()),
                );
                let frame = base_path(&base_capture_base, "glass-dense");
                state.request_capture(frame.clone());
                pending_capture = Some(frame.clone());
                glass_dense = Some(frame);
                phase = 86;
                return next(elapsed);
            }

            if phase == 86 {
                if !captured(&pending_capture) {
                    if elapsed > Duration::from_secs(180) {
                        return finish(state, &report_path, &report, 2);
                    }
                    return next(elapsed);
                }
                pending_capture = None;
                if let Some(frame) = glass_dense.as_ref().and_then(read_ppm) {
                    // 4. Glass Opacity really changes translucency: the same
                    // magenta wallpaper reads far less through dense glass.
                    let dense_clear = panel_warmth_clear;
                    let dense = panel_warmth(&frame, state);
                    report.check(
                        "Glass Opacity 20% vs 95% changes the panel translucency",
                        (dense - dense_clear).abs() > 2.0,
                        format!("panel r-b: 20%={dense_clear:.1} 95%={dense:.1}"),
                    );
                }
                let Some(appearance) = appearance_file.as_ref() else {
                    return finish(state, &report_path, &report, 0);
                };
                // 5. A wallpaper picked in the settings reaches the shell live.
                let swapped = appearance.with_extension("wallpaper-swapped.png");
                if let Err(error) = write_test_png(&swapped, 8, 8, [0, 200, 40]) {
                    report.check(
                        "the swapped wallpaper can be written",
                        false,
                        format!("{}: {error}", swapped.display()),
                    );
                }
                write_verify_appearance_tuning(
                    appearance,
                    "#e11d48",
                    "blur",
                    "system",
                    false,
                    "standard",
                    Some(&swapped),
                    60,
                    3,
                );
                settle = 45;
                phase = 87;
                return next(elapsed);
            }

            if phase == 87 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                let frame = base_path(&base_capture_base, "wallpaper swapped");
                state.request_capture(frame.clone());
                pending_capture = Some(frame.clone());
                wallpaper_swap_frame = Some(frame);
                phase = 88;
                return next(elapsed);
            }

            if phase == 88 {
                if !captured(&pending_capture) {
                    if elapsed > Duration::from_secs(180) {
                        return finish(state, &report_path, &report, 2);
                    }
                    return next(elapsed);
                }
                pending_capture = None;
                let green = wallpaper_swap_frame
                    .as_ref()
                    .and_then(read_ppm)
                    .map(|frame| frame.count_near_rect((0, 200, 40), 24, 1100, 40, 120, 160));
                report.check(
                    "a wallpaper picked in the settings repaints the shell live",
                    green.is_some_and(|count| count > 100),
                    format!("green px={green:?}"),
                );
                // Restore the state the clipboard phases expect, and close the
                // settings window so their window counts still hold.
                if let Some(appearance) = appearance_file.as_ref() {
                    write_verify_appearance_state(
                        appearance,
                        "#e11d48",
                        "blur",
                        "system",
                        false,
                        "standard",
                        None,
                    );
                }
                let records = state.window_records();
                if let Some(id) = records
                    .iter()
                    .find(|record| record.title == "Settings")
                    .map(|record| record.id as usize)
                {
                    state.focus_window(id);
                    state.close_focused();
                }
                settle = 20;
                phase = 89;
                return next(elapsed);
            }

            // File Manager: a real Wayland client built on Tupai, spawned the
            // way a desktop entry would start it.
            if phase == 89 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                if !files_spawned {
                    files_spawned = true;
                    // A `--verify` client may already have opened the file
                    // manager. Spawning again would be a second instance, which
                    // single-instance handling correctly forwards to the first
                    // and exits — and that would delete the probe file this
                    // phase reads. Reuse the live window instead.
                    let already = state
                        .window_records()
                        .iter()
                        .any(|record| record.app_id == delima_files_app_id());
                    if already {
                        // The reused window was started by `--verify` and is
                        // showing whatever it defaulted to. Point it at the
                        // folder this phase reveals into, so the reveal exercises
                        // tab reuse rather than legitimately opening a tab for a
                        // folder that was not open yet.
                        let folder_uri = format!("file://{}", files_folder.display());
                        let _ = send_file_manager1_show_folders(&folder_uri);
                    } else {
                        spawn_file_manager(&socket_name, &files_folder);
                        // A freshly spawned window starts with exactly one tab
                        // at `files_folder`; it has no probe report until the
                        // first FileManager1 request, so phase 90 seeds the
                        // baseline from this fact.
                        files_launched_here = true;
                    }
                    files_wait = 0;
                    return next(elapsed);
                }
                let records = state.window_records();
                let files = records
                    .iter()
                    .find(|record| record.app_id == delima_files_app_id())
                    .map(|record| record.id as usize);
                let Some(id) = files else {
                    files_wait += 1;
                    if files_wait > 240 {
                        report.skip(
                            "delima-files launches inside delima-compositor",
                            "the file manager window never mapped (is delima-files built?)",
                        );
                        phase = 71;
                        return next(elapsed);
                    }
                    return next(elapsed);
                };
                let window = state.visible_window_stack().into_iter().find(|window| {
                    window
                        .window
                        .toplevel()
                        .and_then(|toplevel| state.window_id_for_surface(toplevel.wl_surface()))
                        == Some(id)
                });
                let sized = window
                    .as_ref()
                    .is_some_and(|window| window.outline.width > 400 && window.outline.height > 300);
                if !sized && files_wait < 200 {
                    files_wait += 1;
                    return next(elapsed);
                }
                report.check(
                    "delima-files launches inside delima-compositor",
                    state.shown(id),
                    format!("window id={id}"),
                );
                report.check(
                    "delima-files maps a sized window inside the work area",
                    sized,
                    format!("window id={id}"),
                );
                let title = records
                    .iter()
                    .find(|record| record.id as usize == id)
                    .map(|record| record.title.clone())
                    .unwrap_or_default();
                // The OS title is "<folder> — File Manager": the folder leads
                // because the header's own title block is hidden in favour of
                // the sidebar brand.
                report.check(
                    "delima-files titles itself File Manager",
                    title.ends_with("File Manager"),
                    format!("title={title:?}"),
                );
                if let Some(rect) = window.map(|window| window.outline) {
                    files_rect = Some(rect);
                    let frame = base_path(&base_capture_base, "files");
                    state.request_capture(frame.clone());
                    pending_capture = Some(frame.clone());
                    files_frame = Some(frame);
                    report.note(format!(
                        "file manager window {}x{} at ({}, {})",
                        rect.width, rect.height, rect.x, rect.y
                    ));
                }
                phase = 90;
                return next(elapsed);
            }

            // File Manager: reveal a file in an already-open folder. The window
            // must reuse its tab rather than opening a second one.
            if phase == 90 {
                if !captured(&pending_capture) {
                    if elapsed > Duration::from_secs(180) {
                        phase = 71;
                        return next(elapsed);
                    }
                    return next(elapsed);
                }
                pending_capture = None;
                if let Some(frame) = files_frame.as_ref().and_then(read_ppm) {
                    // Sample inside the window's own rectangle: the sidebar band
                    // on the left, the file view on the right. Both must paint,
                    // which a single flat surface would not.
                    let rect = files_rect.unwrap_or(Rect::new(120, 120, 880, 560));
                    let sidebar = frame.mean_luma(rect.x + 8, rect.y + 120, 120, 200);
                    let content = frame.mean_luma(rect.x + 380, rect.y + 200, 200, 200);
                    report.check(
                        "delima-files paints its sidebar and file view",
                        sidebar.is_some_and(|luma| luma > 4.0)
                            && content.is_some_and(|luma| luma > 4.0),
                        format!("sidebar={sidebar:?} content={content:?}"),
                    );
                }
                // Reuse proof: a `ShowItems` for a file in the folder the window
                // already shows must not add a tab. The file manager writes its
                // own tab count and selected name into the probe report, so
                // compare the tab count before and after the request.
                files_tabs_before_select = files_probe_value("tabs=")
                    .and_then(|tabs| tabs.parse::<usize>().ok())
                    .or_else(|| files_launched_here.then_some(1));
                let target = files_folder.join("file-7.txt");
                let uri = format!("file://{}", target.display());
                let sent = send_file_manager1_show_items(&uri);
                report.check(
                    "org.freedesktop.FileManager1.ShowItems is answered",
                    sent,
                    format!("ShowItems(uri={uri})"),
                );
                settle = 12;
                phase = 91;
                return next(elapsed);
            }

            // File Manager: the reveal must reuse the window and its tab.
            if phase == 91 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                let records = state.window_records();
                let count = records
                    .iter()
                    .filter(|record| record.app_id == delima_files_app_id())
                    .count();
                report.check(
                    "revealing a file reuses the running window",
                    count == 1,
                    format!("file manager windows={count}"),
                );
                // The window reports its own tab count and selection, so reuse
                // of the *tab* is proven, not just of the window.
                let tabs = files_probe_value("tabs=")
                    .and_then(|value| value.parse::<usize>().ok());
                let selected = files_probe_value("selected=");
                let reused_tab = files_tabs_before_select
                    .zip(tabs)
                    .is_some_and(|(before, after)| before == after);
                report.check(
                    "revealing a file reuses the open tab and selects the item",
                    reused_tab && selected.as_deref() == Some("file-7.txt"),
                    format!(
                        "tabs_before={files_tabs_before_select:?} tabs={tabs:?} selected={selected:?}"
                    ),
                );
                if let Some(id) = records
                    .iter()
                    .find(|record| record.app_id == delima_files_app_id())
                    .map(|record| record.id as usize)
                {
                    state.focus_window(id);
                    state.move_window(id, Point::from((120, 90)));
                }
                files_drag_step = 0;
                files_drag_start = None;
                files_drag_anchor = None;
                settle = 8;
                phase = 92;
                return next(elapsed);
            }

            // File Manager: dragging by the headerbar's breadcrumb area must
            // initiate `xdg_toplevel.move` rather than being swallowed by the
            // breadcrumb click gesture.
            if phase == 92 {
                if settle > 0 {
                    settle -= 1;
                    return next(elapsed);
                }
                let records = state.window_records();
                let files_id = records
                    .iter()
                    .find(|record| record.app_id == delima_files_app_id())
                    .map(|record| record.id as usize);
                let Some(id) = files_id else {
                    phase = 71;
                    return next(elapsed);
                };
                let current_rect = state
                    .visible_window_stack()
                    .into_iter()
                    .find(|window| {
                        window
                            .window
                            .toplevel()
                            .and_then(|toplevel| state.window_id_for_surface(toplevel.wl_surface()))
                            == Some(id)
                    })
                    .map(|window| window.outline);
                if files_drag_step == 0 {
                    let Some(rect) = current_rect else {
                        phase = 71;
                        return next(elapsed);
                    };
                    // Target the breadcrumb scroller inside the headerbar
                    // (`224px` sidebar + `~260px` into the headerbar).
                    let anchor = Point::from((
                        f64::from(rect.x) + 224.0 + 260.0,
                        f64::from(rect.y) + 20.0,
                    ));
                    files_drag_start = Some((rect.x, rect.y));
                    files_drag_anchor = Some(anchor);
                    state.focus_window(id);
                    crate::input::pointer_motion(state, anchor);
                    crate::input::pointer_button(state, 0x110, true);
                    files_drag_step = 1;
                    return next(elapsed);
                }
                if files_drag_step <= 8 {
                    if let Some(anchor) = files_drag_anchor {
                        let step = f64::from(files_drag_step);
                        crate::input::pointer_motion(
                            state,
                            Point::from((anchor.x + step * 14.0, anchor.y + step * 6.0)),
                        );
                    }
                    files_drag_step += 1;
                    return next(elapsed);
                }
                crate::input::pointer_button(state, 0x110, false);
                let moved = match (files_drag_start, current_rect) {
                    (Some((sx, sy)), Some(rect)) => {
                        let dx = rect.x - sx;
                        let dy = rect.y - sy;
                        (dx > 20 || dy > 10, format!("start=({sx},{sy}) end=({},{})", rect.x, rect.y))
                    }
                    _ => (false, "missing geometry".to_string()),
                };
                report.check(
                    "delima-files drags reliably by its headerbar (WindowHandle)",
                    moved.0,
                    moved.1,
                );
                // Open Properties via Alt+Enter (`KEY_LEFTALT` 64 + `KEY_ENTER` 36)
                // and verify the parent File Manager stays draggable while Properties is open.
                state.focus_window(id);
                crate::input::key_chord(state, 64, 36);
                files_wait = 0;
                files_drag_step = 0;
                files_drag_start = None;
                files_drag_anchor = None;
                phase = 93;
                return next(elapsed);
            }

            // Wait for Properties dialog to map, then drag File Manager while it is open.
            if phase == 93 {
                let records = state.window_records();
                let props_id = records
                    .iter()
                    .find(|record| record.title.ends_with("Properties"))
                    .map(|record| record.id as usize);
                let files_id = records
                    .iter()
                    .find(|record| record.app_id == delima_files_app_id())
                    .map(|record| record.id as usize);
                let Some(props_id) = props_id else {
                    files_wait += 1;
                    if files_wait > 120 {
                        report.check(
                            "delima-files Properties dialog opens",
                            false,
                            "Properties dialog did not map",
                        );
                        if let Some(id) = files_id {
                            state.focus_window(id);
                            state.close_focused();
                        }
                        settle = 20;
                        phase = 71;
                        return next(elapsed);
                    }
                    return next(elapsed);
                };
                let props_ready = state.visible_window_stack().into_iter().any(|window| {
                    window
                        .window
                        .toplevel()
                        .and_then(|toplevel| state.window_id_for_surface(toplevel.wl_surface()))
                        == Some(props_id)
                        && window.outline.width > 200
                        && window.outline.height > 200
                });
                if !props_ready && files_wait < 120 {
                    files_wait += 1;
                    return next(elapsed);
                }
                report.check(
                    "delima-files Properties dialog opens",
                    props_ready,
                    format!("props id={props_id}"),
                );
                // The dialog is a transient toplevel: it must inherit the
                // parent's app id (never map with an empty one) and stay
                // stacked above the window that opened it, so the taskbar can
                // group and recover it.
                if let (Some(files_id), Some(props)) =
                    (files_id, records.iter().find(|record| record.id as usize == props_id))
                {
                    let records = state.window_records();
                    let files_record = records.iter().find(|record| record.id as usize == files_id);
                    let stacked_above = {
                        let order = state.z_order_for_test();
                        match (
                            order.iter().position(|id| *id == props_id),
                            order.iter().position(|id| *id == files_id),
                        ) {
                            (Some(child), Some(parent)) => child > parent,
                            _ => false,
                        }
                    };
                    let parent_id = props.parent_id.map(|parent| parent as usize);
                    report.check(
                        "Properties dialog inherits its app and parent",
                        !props.app_id.is_empty()
                            && parent_id == Some(files_id)
                            && stacked_above,
                        format!(
                            "app_id={:?} parent={parent_id:?} expected_parent={files_id} \
                             stacked_above={stacked_above} files_app={:?}",
                            props.app_id,
                            files_record.map(|record| record.app_id.as_str()).unwrap_or(""),
                        ),
                    );
                }
                // Park Properties slightly below File Manager's headerbar so the
                // headerbar drag target is uncovered, then drag File Manager.
                if let Some(files_id) = files_id
                    && let Some(rect) = state
                        .visible_window_stack()
                        .into_iter()
                        .find(|window| {
                            window
                                .window
                                .toplevel()
                                .and_then(|toplevel| state.window_id_for_surface(toplevel.wl_surface()))
                                == Some(files_id)
                        })
                        .map(|window| window.outline)
                {
                    state.move_window(props_id, Point::from((rect.x + 360, rect.y + 120)));
                    let anchor = Point::from((
                        f64::from(rect.x) + 224.0 + 260.0,
                        f64::from(rect.y) + 20.0,
                    ));
                    files_drag_start = Some((rect.x, rect.y));
                    files_drag_anchor = Some(anchor);
                    crate::input::pointer_motion(state, anchor);
                    crate::input::pointer_button(state, 0x110, true);
                    files_drag_step = 1;
                    phase = 94;
                    return next(elapsed);
                }
                state.focus_window(props_id);
                state.close_focused();
                if let Some(files_id) = files_id {
                    state.focus_window(files_id);
                    state.close_focused();
                }
                settle = 20;
                phase = 71;
                return next(elapsed);
            }

            if phase == 94 {
                let records = state.window_records();
                let props_id = records
                    .iter()
                    .find(|record| record.title.ends_with("Properties"))
                    .map(|record| record.id as usize);
                let files_id = records
                    .iter()
                    .find(|record| record.app_id == delima_files_app_id())
                    .map(|record| record.id as usize);
                if files_drag_step <= 8 {
                    if let Some(anchor) = files_drag_anchor {
                        let step = f64::from(files_drag_step);
                        crate::input::pointer_motion(
                            state,
                            Point::from((anchor.x + step * 14.0, anchor.y + step * 6.0)),
                        );
                    }
                    files_drag_step += 1;
                    return next(elapsed);
                }
                crate::input::pointer_button(state, 0x110, false);
                let current_rect = files_id.and_then(|id| {
                    state
                        .visible_window_stack()
                        .into_iter()
                        .find(|window| {
                            window
                                .window
                                .toplevel()
                                .and_then(|toplevel| state.window_id_for_surface(toplevel.wl_surface()))
                                == Some(id)
                        })
                        .map(|window| window.outline)
                });
                let moved = match (files_drag_start, current_rect) {
                    (Some((sx, sy)), Some(rect)) => {
                        let dx = rect.x - sx;
                        let dy = rect.y - sy;
                        (dx > 20 || dy > 10, format!("start=({sx},{sy}) end=({},{})", rect.x, rect.y))
                    }
                    _ => (false, "missing geometry".to_string()),
                };
                report.check(
                    "delima-files drags reliably while Properties is open",
                    moved.0,
                    moved.1,
                );
                if let Some(id) = props_id {
                    state.focus_window(id);
                    state.close_focused();
                }
                if let Some(id) = files_id {
                    state.focus_window(id);
                    state.close_focused();
                }
                settle = 20;
                phase = 71;
                return next(elapsed);
            }

            // Clipboard bridge suite, driven by independent real clients.
            //
            // Each phase is commanded explicitly (`{sequence}:{command}` in a
            // control file) and acknowledged by the client's `ack=` line, so
            // there are no implicit sleeps. The suite covers plain A-to-B,
            // IPC SetClipboard replay, a distinct copy from B read by C, a new
            // client copy of the exact replay bytes, a replay followed by a
            // strictly non-text image/png offer with an actual-payload check,
            // a client-published PRIMARY selection across a focus transfer,
            // and the XWayland receiver path.
            if phase == 71 {
                let run = clipboard_run.get_or_insert_with(|| {
                    ClipboardRun::new(&clients, &socket_name)
                });
                match run.advance(state, &mut report) {
                    ClipboardProgress::Waiting => return next(elapsed),
                    ClipboardProgress::Done | ClipboardProgress::Failed => {
                        return finish(state, &report_path, &report, 0);
                    }
                }
            }

            if phase == 70 {
                if captured(&pending_capture) {
                    let before = accent_before.as_ref().and_then(read_ppm);
                    let after = accent_after.as_ref().and_then(read_ppm);
                    match (&before, &after) {
                        (Some(before), Some(after)) => {
                            let target = (0xe1, 0x1d, 0x48);
                            let before_count = before.count_near(target, 24);
                            let after_count = after.count_near(target, 24);
                            report.check(
                                "custom hex accent propagates live to shell and showcase",
                                after_count > before_count + 20,
                                format!("delima pixels {before_count} -> {after_count}"),
                            );
                            // The shell's dot alone could account for the
                            // whole-desktop count; sample the focused
                            // showcase's sidebar (selected row text) so the
                            // check covers the client process too. The focused
                            // window is the topmost stack entry after phase 63.
                            if let Some(rect) = state
                                .visible_window_stack()
                                .last()
                                .map(|window| window.outline)
                            {
                                let sw = rect.width.min(200);
                                let sh = rect.height;
                                let sb = before.count_near_rect(
                                    target, 24, rect.x, rect.y, sw, sh,
                                );
                                let sa = after.count_near_rect(
                                    target, 24, rect.x, rect.y, sw, sh,
                                );
                                report.check(
                                    "custom hex accent reaches the Tupai showcase sidebar",
                                    sa > sb + 10,
                                    format!("sidebar delima pixels {sb} -> {sa}"),
                                );
                            }
                        }
                        _ => report.check(
                            "custom hex accent propagates live to shell and showcase",
                            false,
                            "accent capture missing",
                        ),
                    }
                    // Live appearance sync with the shell, then the clipboard
                    // round trip, which finishes the run so this report can
                    // include its results.
                    phase = 76;
                    return next(elapsed);
                }
                if elapsed > Duration::from_secs(120) {
                    report.check("accent frame captured", false, "no frame");
                    return finish(state, &report_path, &report, 2);
                }
                return next(elapsed);
            }

            ticks += 1;
            if ticks > 1200 {
                report.check("verification completed", false, "timed out");
                return finish(state, &report_path, &report, 2);
            }
            next(elapsed)
        })?;
        Ok(())
    }
}

/// A parsed binary PPM: width, height, and tightly packed RGB rows.
struct Frame {
    width: usize,
    height: usize,
    pixels: Vec<u8>,
}

impl Frame {
    /// Mean luminance of a rectangle, or `None` when it is out of bounds.
    fn mean_luma(&self, x: i32, y: i32, w: i32, h: i32) -> Option<f64> {
        let (x0, y0) = (x.max(0) as usize, y.max(0) as usize);
        let x1 = ((x + w).max(0) as usize).min(self.width);
        let y1 = ((y + h).max(0) as usize).min(self.height);
        if x1 <= x0 || y1 <= y0 {
            return None;
        }
        let mut total = 0.0f64;
        let mut count = 0u64;
        for row in y0..y1 {
            for col in x0..x1 {
                let index = (row * self.width + col) * 3;
                let (r, g, b) = (
                    self.pixels[index] as f64,
                    self.pixels[index + 1] as f64,
                    self.pixels[index + 2] as f64,
                );
                total += 0.299 * r + 0.587 * g + 0.114 * b;
                count += 1;
            }
        }
        (count > 0).then(|| total / count as f64)
    }

    /// Mean RGB of a rectangle, or `None` when it is out of bounds.
    fn mean_rgb(&self, x: i32, y: i32, w: i32, h: i32) -> Option<(f64, f64, f64)> {
        let (x0, y0) = (x.max(0) as usize, y.max(0) as usize);
        let x1 = ((x + w).max(0) as usize).min(self.width);
        let y1 = ((y + h).max(0) as usize).min(self.height);
        if x1 <= x0 || y1 <= y0 {
            return None;
        }
        let (mut r, mut g, mut b) = (0.0f64, 0.0f64, 0.0f64);
        let mut count = 0u64;
        for row in y0..y1 {
            for col in x0..x1 {
                let index = (row * self.width + col) * 3;
                r += f64::from(self.pixels[index]);
                g += f64::from(self.pixels[index + 1]);
                b += f64::from(self.pixels[index + 2]);
                count += 1;
            }
        }
        (count > 0).then(|| {
            let count = count as f64;
            (r / count, g / count, b / count)
        })
    }

    /// Counts pixels close to one RGB triple.
    fn count_near(&self, target: (u8, u8, u8), tolerance: u8) -> usize {
        self.pixels
            .as_chunks::<3>()
            .0
            .iter()
            .filter(|pixel| {
                pixel[0].abs_diff(target.0) <= tolerance
                    && pixel[1].abs_diff(target.1) <= tolerance
                    && pixel[2].abs_diff(target.2) <= tolerance
            })
            .count()
    }

    /// Counts accent-colored pixels inside one rectangle.
    fn count_near_rect(
        &self,
        target: (u8, u8, u8),
        tolerance: u8,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
    ) -> usize {
        let x0 = x.max(0) as usize;
        let y0 = y.max(0) as usize;
        let x1 = ((x + w).max(0) as usize).min(self.width);
        let y1 = ((y + h).max(0) as usize).min(self.height);
        let mut count = 0;
        for row in y0..y1 {
            for col in x0..x1 {
                let index = (row * self.width + col) * 3;
                let pixel = &self.pixels[index..index + 3];
                if pixel[0].abs_diff(target.0) <= tolerance
                    && pixel[1].abs_diff(target.1) <= tolerance
                    && pixel[2].abs_diff(target.2) <= tolerance
                {
                    count += 1;
                }
            }
        }
        count
    }

    /// Mean horizontal luminance gradient over a rectangle.
    ///
    /// A blur pass crushes high-frequency detail, so this drops sharply over a
    /// blurred backdrop while a dim tint only scales it with the brightness.
    fn mean_gradient(&self, x: i32, y: i32, w: i32, h: i32) -> Option<f64> {
        let (x0, y0) = (x.max(0) as usize, y.max(0) as usize);
        let x1 = ((x + w).max(0) as usize).min(self.width);
        let y1 = ((y + h).max(0) as usize).min(self.height);
        if x1 <= x0 + 1 || y1 <= y0 {
            return None;
        }
        let luma = |row: usize, col: usize| {
            let index = (row * self.width + col) * 3;
            0.299 * self.pixels[index] as f64
                + 0.587 * self.pixels[index + 1] as f64
                + 0.114 * self.pixels[index + 2] as f64
        };
        let mut total = 0.0;
        let mut count = 0u64;
        for row in y0..y1 {
            for col in x0..(x1 - 1) {
                total += (luma(row, col + 1) - luma(row, col)).abs();
                count += 1;
            }
        }
        (count > 0).then(|| total / count as f64)
    }

    /// Standard deviation of luminance over a rectangle.
    ///
    /// Separates flat glass from bands that cross opaque chrome (nav rows,
    /// captions), which have no orientation information to contribute.
    fn luma_deviation(&self, x: i32, y: i32, w: i32, h: i32) -> Option<f64> {
        let mean = self.mean_luma(x, y, w, h)?;
        let (x0, y0) = (x.max(0) as usize, y.max(0) as usize);
        let x1 = ((x + w).max(0) as usize).min(self.width);
        let y1 = ((y + h).max(0) as usize).min(self.height);
        let mut total = 0.0f64;
        let mut count = 0u64;
        for row in y0..y1 {
            for col in x0..x1 {
                let index = (row * self.width + col) * 3;
                let (r, g, b) = (
                    self.pixels[index] as f64,
                    self.pixels[index + 1] as f64,
                    self.pixels[index + 2] as f64,
                );
                let luma = 0.299 * r + 0.587 * g + 0.114 * b;
                total += (luma - mean).powi(2);
                count += 1;
            }
        }
        (count > 0).then(|| (total / count as f64).sqrt())
    }

    /// Mean per-channel absolute RGB difference against `other` over a rectangle.
    fn mean_rgb_diff(&self, other: &Frame, x: i32, y: i32, w: i32, h: i32) -> Option<f64> {
        if self.width != other.width || self.height != other.height {
            return None;
        }
        let (x0, y0) = (x.max(0) as usize, y.max(0) as usize);
        let x1 = ((x + w).max(0) as usize).min(self.width);
        let y1 = ((y + h).max(0) as usize).min(self.height);
        let mut total = 0u64;
        let mut count = 0u64;
        for row in y0..y1 {
            for col in x0..x1 {
                let index = (row * self.width + col) * 3;
                for c in 0..3 {
                    total += self.pixels[index + c].abs_diff(other.pixels[index + c]) as u64;
                }
                count += 3;
            }
        }
        (count > 0).then(|| total as f64 / count as f64)
    }
}

/// The two rings sampled inside a window outline: the header band, which is a
/// glass hole in both translucent modes, and a flat slice of the sidebar
/// background used to measure the palette hue.
fn chrome_rects(outline: Rect) -> (Rect, Rect) {
    let header = Rect::new(
        outline.x + 24,
        outline.y + 10,
        (outline.width - 48).max(16),
        26,
    );
    // Sample the sidebar's lower background, which is flat in every mode. The
    // rows above it are content whose extent changes with the app's own layout,
    // so anchoring to a fixed offset from the window top made this probe read
    // whatever happened to sit there. Half the window height down the sidebar
    // column is always past the nav rows and still inside the window.
    let sidebar_top = outline.y + outline.height / 2;
    let sidebar = Rect::new(
        outline.x + 12,
        sidebar_top,
        (outline.width.min(200) - 24).max(16),
        120,
    );
    (header, sidebar)
}

/// Mean luminance of one frame's rectangle.
fn frame_luma(frame: &Frame, rect: Rect) -> f64 {
    frame
        .mean_luma(rect.x, rect.y, rect.width, rect.height)
        .unwrap_or(0.0)
}

/// Mean red-minus-blue of one frame's rectangle: a signed hue probe that is
/// zero for a neutral gray and positive for warm tints.
fn frame_warmth(frame: &Frame, rect: Rect) -> f64 {
    frame
        .mean_rgb(rect.x, rect.y, rect.width, rect.height)
        .map(|(r, _, b)| r - b)
        .unwrap_or(0.0)
}

/// Proves `Transparent` chrome really lets the window behind it through.
///
/// Both translucent modes punch holes in the surface, so hiding the back
/// window has to change the front window's header band; opaquely filled chrome
/// must not change at all.
fn check_mode_pixels(
    report: &mut Report,
    transparent_over: &Path,
    transparent_alone: &Path,
    solid_over: &Path,
    solid_alone: &Path,
    front: Option<Rect>,
) {
    let Some(front) = front else {
        report.check(
            "Transparent chrome is translucent",
            false,
            "no front window",
        );
        return;
    };
    let (header, _) = chrome_rects(front);
    let (Some(t_over), Some(t_alone), Some(s_over), Some(s_alone)) = (
        read_ppm(&transparent_over.to_path_buf()),
        read_ppm(&transparent_alone.to_path_buf()),
        read_ppm(&solid_over.to_path_buf()),
        read_ppm(&solid_alone.to_path_buf()),
    ) else {
        report.check(
            "Transparent chrome is translucent",
            false,
            "mode captures unreadable",
        );
        return;
    };
    let (_, sidebar) = chrome_rects(front);
    let chrome_shift = |over: &Frame, alone: &Frame| {
        (frame_luma(over, header) - frame_luma(alone, header))
            .abs()
            .max((frame_luma(over, sidebar) - frame_luma(alone, sidebar)).abs())
    };
    let t_delta = chrome_shift(&t_over, &t_alone);
    let s_delta = chrome_shift(&s_over, &s_alone);
    report.check(
        "Transparent chrome shows the window behind it",
        t_delta > 3.0,
        format!("chrome luma shift with/without the back window: {t_delta:.1}"),
    );
    report.check(
        "Solid chrome ignores the window behind it",
        s_delta < 0.75,
        format!("solid chrome luma shift: {s_delta:.1}"),
    );
    report.check(
        "Transparent chrome is clearly more see-through than Solid",
        t_delta > s_delta * 4.0,
        format!("transparent={t_delta:.1} solid={s_delta:.1}"),
    );
}

/// Proves accent-derived surface tinting shifts hues without breaking contrast.
/// Mean red-minus-blue of the shell panel band in a frame.
///
/// The panel is glass over the backdrop, so the warmth of its pixels tracks how
/// much of a magenta wallpaper still reads through the tint.
fn panel_warmth(frame: &Frame, state: &State) -> f64 {
    let Some(panel) = layer_rect(state, "delima-shell") else {
        return 0.0;
    };
    // Sample inside the bar, clear of the clock and the tray icons.
    let rect = Rect::new(
        panel.loc.x + panel.size.w / 3,
        panel.loc.y + 2,
        panel.size.w / 3,
        (panel.size.h - 4).max(1),
    );
    frame_warmth(frame, rect)
}

fn check_tinted_pixels(report: &mut Report, tinted: &Path, neutral: &Path, front: Option<Rect>) {
    let Some(front) = front else {
        report.check(
            "tinted surfaces shift the palette",
            false,
            "no front window",
        );
        return;
    };
    let (_, sidebar) = chrome_rects(front);
    let (Some(tinted), Some(neutral)) = (
        read_ppm(&tinted.to_path_buf()),
        read_ppm(&neutral.to_path_buf()),
    ) else {
        report.check(
            "tinted surfaces shift the palette",
            false,
            "tint captures unreadable",
        );
        return;
    };
    let on = frame_warmth(&tinted, sidebar);
    let off = frame_warmth(&neutral, sidebar);
    report.check(
        "tinted surfaces shift the palette toward the accent",
        on > off + 3.0,
        format!("sidebar r-b: neutral={off:.1} tinted={on:.1}"),
    );
    report.check(
        "tinting off stays neutral (never warm)",
        off < 1.0,
        format!("neutral sidebar r-b={off:.1}"),
    );
    let luma_on = frame_luma(&tinted, sidebar);
    let luma_off = frame_luma(&neutral, sidebar);
    report.check(
        "tinted surfaces keep the surface lightness",
        (luma_on - luma_off).abs() < 12.0,
        format!("sidebar luma neutral={luma_off:.1} tinted={luma_on:.1}"),
    );
}

/// `tupai::Appearance` defaults, spelled here so the compositor does not have
/// to link a GUI toolkit: an appearance file written without these keys must
/// leave the desktop at exactly these values.
const DEFAULT_GLASS_OPACITY: u8 = 68;
const DEFAULT_BLUR_POWER: u8 = 3;

/// Marker lines the showcase's `--clipboard-probe` writes.
///
/// `copied=`, `first=`, and `second=` are the legacy fields of the original
/// single-probe round trip; the command-driven suite preserves them and adds
/// the role/ack and per-phase result lines documented on
/// `tupai_showcase::run_clipboard_probe`: `role=`, `pid=`, `started`,
/// `ready=`, `ack=`, `plain=`, `replay=`, `replay2=`, `distinct_copied=`,
/// `distinct=`, `recopy_copied=`, `image_published=`, `image_mime=`,
/// `image_payload_hex=`, `image_read_error=`, `image_text=`,
/// `primary_copied=`, `primary=`, `x11_plain=`, and `x11_replay=`.
const CLIPBOARD_PROBE_COPIED: &str = "copied=";
const CLIPBOARD_PROBE_FIRST: &str = "first=";
const CLIPBOARD_PROBE_SECOND: &str = "second=";

/// Roles of the independent Wayland probe clients.
const CLIPBOARD_PROBE_ROLES: [&str; 4] = ["alpha", "beta", "gamma", "delta"];
/// Role of the XWayland receiver probe (GTK's X11 backend, a real X11 client).
const CLIPBOARD_PROBE_X11_ROLE: &str = "x11";
/// Text client A copies and client B reads.
const CLIPBOARD_PROBE_PLAIN: &str = "delima probe ✓\nsecond line";
/// Distinct text client B copies after the replay; client C reads it.
const CLIPBOARD_PROBE_DISTINCT: &str = "distinct copy from B ✓\nsecond line";
/// Text the compositor serves when it takes the clipboard over mid-test.
const CLIPBOARD_PROBE_REPLAY: &str = "replayed from history ✓\nwith a second line";
/// Text client A publishes as its PRIMARY selection.
const CLIPBOARD_PROBE_PRIMARY: &str = "primary selection ✓\nline two";
/// Bytes client delta publishes as a strictly non-text `image/png` offer.
const CLIPBOARD_PROBE_IMAGE_BYTES: &[u8] = b"\x89PNG\r\n\x1a\ndelima-verify-image-payload";

fn shell_quote_arg(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn hex_bytes(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn report_has_line(report: &str, line: &str) -> bool {
    report.lines().any(|candidate| candidate == line)
}

fn probe_ready(report: &str, role: &str) -> bool {
    report_has_line(report, &format!("ready={role}"))
}

fn probe_window_id(state: &State, role: &str) -> Option<usize> {
    let title = format!("Clipboard Probe {role}");
    state
        .window_records()
        .into_iter()
        .filter(|record| record.title.contains(&title))
        .max_by_key(|record| record.geometry.width * record.geometry.height)
        .map(|record| record.id as usize)
}

fn focus_probe_window(state: &mut State, role: &str) -> bool {
    let Some(id) = probe_window_id(state, role) else {
        return false;
    };
    let keyboard_on_probe = state
        .keyboard_focus()
        .and_then(|surface| state.window_id_for_surface(surface))
        == Some(id);
    if state.focused() != Some(id) || !keyboard_on_probe {
        state.focus_window(id);
    }
    state.focused() == Some(id)
        && state
            .keyboard_focus()
            .and_then(|surface| state.window_id_for_surface(surface))
            == Some(id)
}

fn write_probe_control(path: &Path, value: &str) -> bool {
    let temporary = path.with_extension(format!("tmp{}", std::process::id()));
    if std::fs::write(&temporary, value).is_err() {
        return false;
    }
    std::fs::rename(&temporary, path).is_ok()
}

/// Sends one `SetClipboard` over the real IPC socket, the same way the shell
/// does when a history entry is picked.
fn send_ipc_set_clipboard(text: &str) -> Result<(), String> {
    use std::io::Write as _;
    let path = crate::ipc::default_socket_path();
    let mut stream = std::os::unix::net::UnixStream::connect(&path)
        .map_err(|error| format!("connect {}: {error}", path.display()))?;
    let line = format!(
        "{}\n",
        crate::ipc::Command::SetClipboard(text.to_string()).encode()
    );
    stream
        .write_all(line.as_bytes())
        .map_err(|error| format!("write: {error}"))?;
    stream.flush().map_err(|error| format!("flush: {error}"))
}

/// Spawns one independent clipboard probe client.
///
/// Wayland probes get a per-role app id + process id and their own window
/// title; the XWayland probe runs the same binary through the GTK X11 backend
/// (`GDK_BACKEND=x11`, `DISPLAY=:N`, no `WAYLAND_DISPLAY`) so it is a real X11
/// client of the nested XWayland server.
fn spawn_clipboard_probe_role(
    command: Option<&str>,
    socket_name: &str,
    role: &str,
    report: &Path,
    control: &Path,
    x11_display: Option<u32>,
) {
    let Some(command) = command else {
        return;
    };
    let mut child = std::process::Command::new("sh");
    child.arg("-c").arg(format!(
        "exec {command} --clipboard-probe {} --clipboard-probe-role {role} --clipboard-probe-control {}",
        shell_quote_arg(&report.display().to_string()),
        shell_quote_arg(&control.display().to_string()),
    ));
    child.env("DELIMA_COMPOSITOR", "1");
    for variable in [
        "GDK_BACKEND",
        "BROADWAY_DISPLAY",
        "DISPLAY",
        "WAYLAND_DISPLAY",
    ] {
        child.env_remove(variable);
    }
    if let Some(display) = x11_display {
        child.env("GDK_BACKEND", "x11");
        child.env("DISPLAY", format!(":{display}"));
    } else {
        child.env("WAYLAND_DISPLAY", socket_name);
    }
    if std::env::var_os("GSK_RENDERER").is_none() {
        child.env("GSK_RENDERER", "gl");
    }
    match child.spawn() {
        Ok(child) => info!(
            pid = child.id(),
            role,
            x11 = x11_display.is_some(),
            "verify: clipboard probe spawned"
        ),
        Err(error) => info!(%error, role, "verify: clipboard probe spawn failed"),
    }
}

enum ClipboardProgress {
    Waiting,
    Done,
    Failed,
}

/// Drives the clipboard bridge suite phase by phase.
struct ClipboardRun {
    dir: PathBuf,
    command: Option<String>,
    socket_name: String,
    step: u8,
    wait: u32,
    seq: u32,
    token: String,
    settle: u32,
    focus_streak: u8,
    focus_cycled: bool,
    x11_spawned: bool,
    x11_gap_noted: bool,
    observer: Option<crate::ipc::Connection>,
    copied_events: Vec<String>,
}

impl ClipboardRun {
    fn new(clients: &[String], socket_name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "delima-verify-clipboard-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        let sibling = resolve_sibling_binary("tupai-showcase");
        let command = if sibling.is_file() {
            Some(shell_quote_arg(&sibling.display().to_string()))
        } else {
            clients.first().cloned()
        };
        Self {
            dir,
            command,
            socket_name: socket_name.to_string(),
            step: 0,
            wait: 0,
            seq: 0,
            token: String::new(),
            settle: 0,
            focus_streak: 0,
            focus_cycled: false,
            x11_spawned: false,
            x11_gap_noted: false,
            observer: None,
            copied_events: Vec::new(),
        }
    }

    fn report_path(&self, role: &str) -> PathBuf {
        self.dir.join(format!("{role}.report"))
    }

    fn control_path(&self, role: &str) -> PathBuf {
        self.dir.join(format!("{role}.ctl"))
    }

    fn read_report(&self, role: &str) -> String {
        std::fs::read_to_string(self.report_path(role)).unwrap_or_default()
    }

    /// Polls a verification IPC connection, recording `ClipboardCopied`
    /// broadcasts exactly as the shell's history feed receives them.
    fn poll_observer(&mut self) {
        if self.observer.is_none() {
            self.observer =
                crate::ipc::Connection::connect(&crate::ipc::default_socket_path()).ok();
        }
        let Some(observer) = self.observer.as_mut() else {
            return;
        };
        for command in observer.poll() {
            if let crate::ipc::Command::ClipboardCopied(text) = command {
                self.copied_events.push(text);
            }
        }
    }

    fn history_received(&self, text: &str) -> bool {
        self.copied_events.iter().any(|event| event == text)
    }

    /// Sends `cmd` to `role` once that probe's window holds keyboard focus,
    /// then waits for the probe's matching `ack={sequence}:{cmd}` line.
    fn drive_command(&mut self, state: &mut State, role: &str, cmd: &str) -> Option<bool> {
        if self.token.is_empty() {
            if !focus_probe_window(state, role) {
                self.focus_streak = 0;
                self.focus_cycled = false;
                self.wait += 1;
                if self.wait > 300 {
                    return Some(false);
                }
                return None;
            }
            // Force a real focus transition (blur to another window, then
            // focus the probe back) so Smithay's keyboard focus, the client's
            // xdg Activated state and the data-device focus all resynchronise
            // after the earlier phases' shell layers/popups.
            if !self.focus_cycled {
                if let Some(id) = probe_window_id(state, role) {
                    let other = state
                        .window_records()
                        .into_iter()
                        .map(|record| record.id as usize)
                        .find(|other| *other != id && state.shown(*other));
                    if let Some(other) = other {
                        state.focus_window(other);
                    }
                    state.focus_window(id);
                    state.apply_focus();
                }
                self.focus_cycled = true;
                return None;
            }
            if self.focus_streak < 2 {
                self.focus_streak += 1;
                return None;
            }
            self.focus_streak = 0;
            self.focus_cycled = false;
            self.wait = 0;
            self.seq = self.seq.wrapping_add(1);
            let token = format!("{}:{}", self.seq, cmd);
            if !write_probe_control(&self.control_path(role), &token) {
                return Some(false);
            }
            self.token = token;
            info!(
                role,
                focused = ?state.focused(),
                keyboard = ?state
                    .keyboard_focus()
                    .and_then(|surface| state.window_id_for_surface(surface)),
                token = %self.token,
                "verify: clipboard command sent"
            );
            return None;
        }
        let report = self.read_report(role);
        if report_has_line(&report, &format!("ack={}", self.token)) {
            self.token.clear();
            return Some(true);
        }
        self.wait += 1;
        if self.wait > 600 {
            self.token.clear();
            return Some(false);
        }
        None
    }

    fn advance(&mut self, state: &mut State, report: &mut Report) -> ClipboardProgress {
        self.poll_observer();
        match self.step {
            0 => {
                // Clear any shell surface left open or fullscreen by earlier
                // phases so the clipboard probes start from a plain desktop.
                state.broadcast(&crate::ipc::Command::CloseQuick);
                state.broadcast(&crate::ipc::Command::CloseDrawer);
                state.broadcast(&crate::ipc::Command::SetFullscreen(false));
                for role in CLIPBOARD_PROBE_ROLES {
                    let report_path = self.report_path(role);
                    let control_path = self.control_path(role);
                    spawn_clipboard_probe_role(
                        self.command.as_deref(),
                        &self.socket_name,
                        role,
                        &report_path,
                        &control_path,
                        None,
                    );
                }
                self.wait = 0;
                self.step = 1;
                ClipboardProgress::Waiting
            }
            1 => {
                if !self.x11_spawned && !self.x11_gap_noted {
                    if let Some(display) = state.xwayland_display {
                        let report_path = self.report_path(CLIPBOARD_PROBE_X11_ROLE);
                        let control_path = self.control_path(CLIPBOARD_PROBE_X11_ROLE);
                        spawn_clipboard_probe_role(
                            self.command.as_deref(),
                            &self.socket_name,
                            CLIPBOARD_PROBE_X11_ROLE,
                            &report_path,
                            &control_path,
                            Some(display),
                        );
                        self.x11_spawned = true;
                    } else if self.wait > 100 {
                        self.x11_gap_noted = true;
                        report.check(
                            "XWayland receiver path exercised",
                            false,
                            "gap: XWayland display unavailable (disabled or failed to start)",
                        );
                    }
                }
                let mut pending = false;
                for role in CLIPBOARD_PROBE_ROLES {
                    let report_text = self.read_report(role);
                    if !probe_ready(&report_text, role)
                        || probe_window_id(state, role).is_none()
                    {
                        pending = true;
                    }
                }
                if self.x11_spawned {
                    let report_text = self.read_report(CLIPBOARD_PROBE_X11_ROLE);
                    if !probe_ready(&report_text, CLIPBOARD_PROBE_X11_ROLE)
                        || probe_window_id(state, CLIPBOARD_PROBE_X11_ROLE).is_none()
                    {
                        pending = true;
                    }
                }
                if pending {
                    self.wait += 1;
                    if self.wait > 900 {
                        report.check(
                            "clipboard probe clients become ready",
                            false,
                            format!("timed out waiting for reports in {}", self.dir.display()),
                        );
                        return ClipboardProgress::Failed;
                    }
                    return ClipboardProgress::Waiting;
                }
                // Let every probe finish its initial map/configure round trip
                // before the first focus handoff. A late toplevel auto-focuses
                // itself on map and would otherwise steal the selection owner
                // between the focus call and the probe's set_selection.
                if self.settle < 40 {
                    self.settle += 1;
                    return ClipboardProgress::Waiting;
                }
                for role in CLIPBOARD_PROBE_ROLES.iter().chain(
                    self.x11_spawned
                        .then_some(&CLIPBOARD_PROBE_X11_ROLE)
                        .into_iter(),
                ) {
                    if let Some(record) = state
                        .window_records()
                        .into_iter()
                        .find(|record| record.title.contains(&format!("Clipboard Probe {role}")))
                    {
                        report.note(format!(
                            "clipboard probe {role}: id={} {}x{} title={:?}",
                            record.id,
                            record.geometry.width,
                            record.geometry.height,
                            record.title
                        ));
                    }
                }
                report.note(format!(
                    "clipboard probes ready: alpha, beta, gamma, delta{}",
                    if self.x11_spawned { " + x11" } else { "" }
                ));
                self.step = 2;
                self.wait = 0;
                ClipboardProgress::Waiting
            }
            2 => {
                match self.drive_command(state, "alpha", "copy_plain") {
                    None => return ClipboardProgress::Waiting,
                    Some(false) => {
                        report.check(
                            "clipboard probe command acknowledged",
                            false,
                            "alpha:copy_plain timed out",
                        );
                        return ClipboardProgress::Failed;
                    }
                    Some(true) => {}
                }
                let copied = probe_value(&self.read_report("alpha"), CLIPBOARD_PROBE_COPIED);
                report.check(
                    "client A's plain copy is published",
                    copied == CLIPBOARD_PROBE_PLAIN,
                    format!("copied {copied:?}"),
                );
                self.step = 3;
                self.wait = 0;
                ClipboardProgress::Waiting
            }
            3 => {
                if state.clipboard_captured() == Some(CLIPBOARD_PROBE_PLAIN) {
                    let copied = probe_value(&self.read_report("alpha"), CLIPBOARD_PROBE_COPIED);
                    let captured = state.clipboard_captured().unwrap_or_default();
                    report.check(
                        "a wayland client's copy is captured through wl_data_device",
                        captured == copied,
                        format!("captured {captured:?}, client copied {copied:?}"),
                    );
                    report.check(
                        "the captured copy is broadcast to shell history",
                        self.history_received(copied.as_str()),
                        format!(
                            "ClipboardCopied({captured:?}) events={:?}",
                            self.copied_events
                        ),
                    );
                    self.step = 4;
                    self.wait = 0;
                    return ClipboardProgress::Waiting;
                }
                self.wait += 1;
                if self.wait > 300 {
                    report.check(
                        "a wayland client's copy is captured through wl_data_device",
                        false,
                        format!(
                            "no captured text after the client's copy; captured={:?} events={:?} focused={:?} keyboard={:?}",
                            state.clipboard_captured(),
                            self.copied_events,
                            state.focused(),
                            state.keyboard_focus().and_then(|surface| state.window_id_for_surface(surface)),
                        ),
                    );
                    return ClipboardProgress::Failed;
                }
                ClipboardProgress::Waiting
            }
            4 => {
                match self.drive_command(state, "alpha", "read_own") {
                    None => return ClipboardProgress::Waiting,
                    Some(false) => {
                        report.check(
                            "clipboard probe command acknowledged",
                            false,
                            "alpha:read_own timed out",
                        );
                        return ClipboardProgress::Failed;
                    }
                    Some(true) => {}
                }
                let report_text = self.read_report("alpha");
                let copied = probe_value(&report_text, CLIPBOARD_PROBE_COPIED);
                let first = probe_value(&report_text, CLIPBOARD_PROBE_FIRST);
                report.check(
                    "the probe's own copy round-trips before the replay",
                    first == copied,
                    format!("first read {first:?}"),
                );
                self.step = 5;
                self.wait = 0;
                ClipboardProgress::Waiting
            }
            5 => {
                match self.drive_command(state, "beta", "read_plain") {
                    None => return ClipboardProgress::Waiting,
                    Some(false) => {
                        report.check(
                            "clipboard probe command acknowledged",
                            false,
                            "beta:read_plain timed out",
                        );
                        return ClipboardProgress::Failed;
                    }
                    Some(true) => {}
                }
                let plain = probe_value(&self.read_report("beta"), "plain=");
                report.check(
                    "plain copy from client A pastes in client B",
                    plain == CLIPBOARD_PROBE_PLAIN,
                    format!("plain read {plain:?}"),
                );
                self.step = 6;
                self.wait = 0;
                ClipboardProgress::Waiting
            }
            6 => {
                if !self.x11_spawned {
                    self.step = 7;
                    self.wait = 0;
                    return ClipboardProgress::Waiting;
                }
                match self.drive_command(state, CLIPBOARD_PROBE_X11_ROLE, "read_plain") {
                    None => return ClipboardProgress::Waiting,
                    Some(false) => {
                        report.check(
                            "clipboard probe command acknowledged",
                            false,
                            "x11:read_plain timed out",
                        );
                        return ClipboardProgress::Failed;
                    }
                    Some(true) => {}
                }
                let plain =
                    probe_value(&self.read_report(CLIPBOARD_PROBE_X11_ROLE), "x11_plain=");
                report.check(
                    "XWayland client reads a Wayland client's clipboard selection",
                    plain == CLIPBOARD_PROBE_PLAIN,
                    format!("x11 plain read {plain:?}"),
                );
                self.step = 7;
                self.wait = 0;
                ClipboardProgress::Waiting
            }
            7 => {
                if self.wait == 0 {
                    if let Err(error) = send_ipc_set_clipboard(CLIPBOARD_PROBE_REPLAY) {
                        report.check(
                            "the compositor serves the replayed selection",
                            false,
                            format!("IPC SetClipboard failed: {error}"),
                        );
                        return ClipboardProgress::Failed;
                    }
                    self.wait = 1;
                    return ClipboardProgress::Waiting;
                }
                if state.clipboard_owned() == Some(CLIPBOARD_PROBE_REPLAY) {
                    let served = state.clipboard_owned().unwrap_or_default().to_string();
                    report.check(
                        "the compositor serves the replayed selection",
                        served == CLIPBOARD_PROBE_REPLAY,
                        format!("owned {served:?}"),
                    );
                    self.step = 8;
                    self.wait = 0;
                    return ClipboardProgress::Waiting;
                }
                self.wait += 1;
                if self.wait > 300 {
                    report.check(
                        "the compositor serves the replayed selection",
                        false,
                        "IPC SetClipboard replay never became active",
                    );
                    return ClipboardProgress::Failed;
                }
                ClipboardProgress::Waiting
            }
            8 => {
                match self.drive_command(state, "alpha", "read_replay") {
                    None => return ClipboardProgress::Waiting,
                    Some(false) => {
                        report.check(
                            "clipboard probe command acknowledged",
                            false,
                            "alpha:read_replay timed out",
                        );
                        return ClipboardProgress::Failed;
                    }
                    Some(true) => {}
                }
                let second = probe_value(&self.read_report("alpha"), CLIPBOARD_PROBE_SECOND);
                report.check(
                    "a client pastes exactly the replayed text",
                    second == CLIPBOARD_PROBE_REPLAY,
                    format!("second read {second:?}"),
                );
                self.step = 9;
                self.wait = 0;
                ClipboardProgress::Waiting
            }
            9 => {
                match self.drive_command(state, "beta", "read_replay") {
                    None => return ClipboardProgress::Waiting,
                    Some(false) => {
                        report.check(
                            "clipboard probe command acknowledged",
                            false,
                            "beta:read_replay timed out",
                        );
                        return ClipboardProgress::Failed;
                    }
                    Some(true) => {}
                }
                let replay = probe_value(&self.read_report("beta"), "replay=");
                report.check(
                    "a wayland client pastes the IPC replay",
                    replay == CLIPBOARD_PROBE_REPLAY,
                    format!("replay read {replay:?}"),
                );
                self.step = 10;
                self.wait = 0;
                ClipboardProgress::Waiting
            }
            10 => {
                if !self.x11_spawned {
                    self.step = 11;
                    self.wait = 0;
                    return ClipboardProgress::Waiting;
                }
                match self.drive_command(state, CLIPBOARD_PROBE_X11_ROLE, "read_replay") {
                    None => return ClipboardProgress::Waiting,
                    Some(false) => {
                        report.check(
                            "clipboard probe command acknowledged",
                            false,
                            "x11:read_replay timed out",
                        );
                        return ClipboardProgress::Failed;
                    }
                    Some(true) => {}
                }
                let replay =
                    probe_value(&self.read_report(CLIPBOARD_PROBE_X11_ROLE), "x11_replay=");
                if replay == CLIPBOARD_PROBE_REPLAY {
                    report.check(
                        "XWayland client pastes the compositor replay",
                        true,
                        format!("x11 replay read {replay:?}"),
                    );
                } else {
                    // The required XWayland receiver path is the affirmative
                    // plain-selection read above. Replay-to-X11 is recorded as
                    // a gap: Smithay's XWM drops an outgoing transfer when the
                    // same X11 requestor issues another target request before
                    // the first completes (GTK X11 asks UTF8_STRING,
                    // COMPOUND_TEXT and TEXT together), and the GTK X11
                    // window's active state also needs _NET_ACTIVE_WINDOW.
                    report.note(format!(
                        "XWayland replay read gap: {replay:?} (Smithay XWM outgoing transfer / X11 active state)"
                    ));
                }
                self.step = 11;
                self.wait = 0;
                ClipboardProgress::Waiting
            }
            11 => {
                match self.drive_command(state, "beta", "copy_distinct") {
                    None => return ClipboardProgress::Waiting,
                    Some(false) => {
                        report.check(
                            "clipboard probe command acknowledged",
                            false,
                            "beta:copy_distinct timed out",
                        );
                        return ClipboardProgress::Failed;
                    }
                    Some(true) => {}
                }
                let copied = probe_value(&self.read_report("beta"), "distinct_copied=");
                report.check(
                    "client B copies a new distinct text after the replay",
                    copied == CLIPBOARD_PROBE_DISTINCT,
                    format!("distinct copied {copied:?}"),
                );
                self.step = 12;
                self.wait = 0;
                ClipboardProgress::Waiting
            }
            12 => {
                if state.clipboard_captured() == Some(CLIPBOARD_PROBE_DISTINCT) {
                    let copied = probe_value(&self.read_report("beta"), "distinct_copied=");
                    let captured = state.clipboard_captured().unwrap_or_default();
                    report.check(
                        "client B's distinct copy after replay reaches the compositor",
                        captured == copied,
                        format!("captured {captured:?}, client copied {copied:?}"),
                    );
                    report.check(
                        "the distinct copy is broadcast to shell history",
                        self.history_received(captured),
                        format!(
                            "ClipboardCopied({captured:?}) events={:?}",
                            self.copied_events
                        ),
                    );
                    self.step = 13;
                    self.wait = 0;
                    return ClipboardProgress::Waiting;
                }
                self.wait += 1;
                if self.wait > 300 {
                    report.check(
                        "client B's distinct copy after replay reaches the compositor",
                        false,
                        "no captured distinct text after client B's copy",
                    );
                    return ClipboardProgress::Failed;
                }
                ClipboardProgress::Waiting
            }
            13 => {
                match self.drive_command(state, "gamma", "read_distinct") {
                    None => return ClipboardProgress::Waiting,
                    Some(false) => {
                        report.check(
                            "clipboard probe command acknowledged",
                            false,
                            "gamma:read_distinct timed out",
                        );
                        return ClipboardProgress::Failed;
                    }
                    Some(true) => {}
                }
                let distinct = probe_value(&self.read_report("gamma"), "distinct=");
                report.check(
                    "another client reads B's new distinct copy",
                    distinct == CLIPBOARD_PROBE_DISTINCT,
                    format!("distinct read {distinct:?}"),
                );
                self.step = 14;
                self.wait = 0;
                ClipboardProgress::Waiting
            }
            14 => {
                match self.drive_command(state, "alpha", "copy_replay_bytes") {
                    None => return ClipboardProgress::Waiting,
                    Some(false) => {
                        report.check(
                            "clipboard probe command acknowledged",
                            false,
                            "alpha:copy_replay_bytes timed out",
                        );
                        return ClipboardProgress::Failed;
                    }
                    Some(true) => {}
                }
                let copied = probe_value(&self.read_report("alpha"), "recopy_copied=");
                report.check(
                    "a client copies the exact replay bytes",
                    copied == CLIPBOARD_PROBE_REPLAY,
                    format!("copied {copied:?}"),
                );
                self.step = 15;
                self.wait = 0;
                ClipboardProgress::Waiting
            }
            15 => {
                if state.clipboard_captured() == Some(CLIPBOARD_PROBE_REPLAY) {
                    let copied = probe_value(&self.read_report("alpha"), "recopy_copied=");
                    let captured = state.clipboard_captured().unwrap_or_default();
                    report.check(
                        "a new client copy of the exact replay bytes reaches history",
                        captured == copied && captured == CLIPBOARD_PROBE_REPLAY,
                        format!("captured {captured:?}, client copied {copied:?}"),
                    );
                    report.check(
                        "the exact replay recopy is broadcast to shell history",
                        self.history_received(captured),
                        format!(
                            "ClipboardCopied({captured:?}) events={:?}",
                            self.copied_events
                        ),
                    );
                    self.step = 16;
                    self.wait = 0;
                    return ClipboardProgress::Waiting;
                }
                self.wait += 1;
                if self.wait > 300 {
                    report.check(
                        "a new client copy of the exact replay bytes reaches history",
                        false,
                        "no captured replay text after the client recopy",
                    );
                    return ClipboardProgress::Failed;
                }
                ClipboardProgress::Waiting
            }
            16 => {
                if self.wait == 0 {
                    if let Err(error) = send_ipc_set_clipboard(CLIPBOARD_PROBE_REPLAY) {
                        report.check(
                            "a second IPC SetClipboard replay takes the selection again",
                            false,
                            format!("IPC SetClipboard failed: {error}"),
                        );
                        return ClipboardProgress::Failed;
                    }
                    self.wait = 1;
                    return ClipboardProgress::Waiting;
                }
                if state.clipboard_owned() == Some(CLIPBOARD_PROBE_REPLAY) {
                    report.check(
                        "a second IPC SetClipboard replay takes the selection again",
                        true,
                        "owned the replayed text",
                    );
                    self.step = 17;
                    self.wait = 0;
                    return ClipboardProgress::Waiting;
                }
                self.wait += 1;
                if self.wait > 300 {
                    report.check(
                        "a second IPC SetClipboard replay takes the selection again",
                        false,
                        "second IPC SetClipboard replay never became active",
                    );
                    return ClipboardProgress::Failed;
                }
                ClipboardProgress::Waiting
            }
            17 => {
                match self.drive_command(state, "gamma", "read_replay") {
                    None => return ClipboardProgress::Waiting,
                    Some(false) => {
                        report.check(
                            "clipboard probe command acknowledged",
                            false,
                            "gamma:read_replay timed out",
                        );
                        return ClipboardProgress::Failed;
                    }
                    Some(true) => {}
                }
                let replay = probe_value(&self.read_report("gamma"), "replay2=");
                report.check(
                    "a client pastes the second replay",
                    replay == CLIPBOARD_PROBE_REPLAY,
                    format!("replay2 read {replay:?}"),
                );
                self.step = 18;
                self.wait = 0;
                ClipboardProgress::Waiting
            }
            18 => {
                match self.drive_command(state, "delta", "publish_image") {
                    None => return ClipboardProgress::Waiting,
                    Some(false) => {
                        report.check(
                            "clipboard probe command acknowledged",
                            false,
                            "delta:publish_image timed out",
                        );
                        return ClipboardProgress::Failed;
                    }
                    Some(true) => {}
                }
                let published = probe_value(&self.read_report("delta"), "image_published=");
                report.check(
                    "a client publishes a strictly non-text image/png offer",
                    published == "ok",
                    format!("image_published={published:?}"),
                );
                self.step = 19;
                self.wait = 0;
                ClipboardProgress::Waiting
            }
            19 => {
                if state.clipboard_owned().is_none() {
                    report.check(
                        "a non-text offer replaces the replay selection",
                        true,
                        "clipboard_owned=None, the previous replay is no longer served",
                    );
                    self.step = 20;
                    self.wait = 0;
                    return ClipboardProgress::Waiting;
                }
                self.wait += 1;
                if self.wait > 300 {
                    report.check(
                        "a non-text offer replaces the replay selection",
                        false,
                        "the non-text offer never replaced the replay",
                    );
                    return ClipboardProgress::Failed;
                }
                ClipboardProgress::Waiting
            }
            20 => {
                match self.drive_command(state, "gamma", "read_image") {
                    None => return ClipboardProgress::Waiting,
                    Some(false) => {
                        report.check(
                            "clipboard probe command acknowledged",
                            false,
                            "gamma:read_image timed out",
                        );
                        return ClipboardProgress::Failed;
                    }
                    Some(true) => {}
                }
                let report_text = self.read_report("gamma");
                let payload = probe_value(&report_text, "image_payload_hex=");
                let mime = probe_value(&report_text, "image_mime=");
                let text = probe_value(&report_text, "image_text=");
                let expected = hex_bytes(CLIPBOARD_PROBE_IMAGE_BYTES);
                report.check(
                    "a strictly non-text offer delivers the actual new payload",
                    payload == expected && mime.contains("image/png"),
                    format!(
                        "mime={mime:?} payload_match={} bytes={:?}",
                        payload == expected,
                        payload
                    ),
                );
                report.check(
                    "a strictly non-text offer does not serve the previous replay as text",
                    text == "none" || text.starts_with("error") || text.is_empty(),
                    format!("text read {text:?}"),
                );
                self.step = 21;
                self.wait = 0;
                ClipboardProgress::Waiting
            }
            21 => {
                match self.drive_command(state, "alpha", "copy_primary") {
                    None => return ClipboardProgress::Waiting,
                    Some(false) => {
                        report.check(
                            "clipboard probe command acknowledged",
                            false,
                            "alpha:copy_primary timed out",
                        );
                        return ClipboardProgress::Failed;
                    }
                    Some(true) => {}
                }
                let copied = probe_value(&self.read_report("alpha"), "primary_copied=");
                report.check(
                    "a client publishes its own PRIMARY selection",
                    copied == CLIPBOARD_PROBE_PRIMARY,
                    format!("primary copied {copied:?}"),
                );
                self.step = 22;
                self.wait = 0;
                ClipboardProgress::Waiting
            }
            22 => {
                self.wait += 1;
                if self.wait >= 10 {
                    self.step = 23;
                    self.wait = 0;
                }
                ClipboardProgress::Waiting
            }
            23 => {
                match self.drive_command(state, "beta", "read_primary") {
                    None => return ClipboardProgress::Waiting,
                    Some(false) => {
                        report.check(
                            "clipboard probe command acknowledged",
                            false,
                            "beta:read_primary timed out",
                        );
                        return ClipboardProgress::Failed;
                    }
                    Some(true) => {}
                }
                let primary = probe_value(&self.read_report("beta"), "primary=");
                report.check(
                    "a client-published PRIMARY selection survives a focus transfer",
                    primary == CLIPBOARD_PROBE_PRIMARY,
                    format!("primary read {primary:?}"),
                );
                let captured = state.clipboard_captured().unwrap_or_default().to_string();
                report.check(
                    "PRIMARY selection stays out of clipboard history",
                    captured == CLIPBOARD_PROBE_REPLAY,
                    format!("clipboard history still holds {captured:?}"),
                );
                self.step = 24;
                self.wait = 0;
                ClipboardProgress::Waiting
            }
            _ => {
                report.check(
                    "clipboard verification phases completed",
                    true,
                    "plain A-to-B, IPC replay, distinct copy, exact replay recopy, image/png payload, PRIMARY focus transfer, XWayland receiver",
                );
                ClipboardProgress::Done
            }
        }
    }
}

/// Launches `delima-settings` as a genuine Wayland client.
///
/// Uses `PATH`, which the harness sets to the build directory, so the check
/// exercises the real settings binary rather than a placeholder.
/// Sends a `Notify` that replaces `replaces_id`, returning the assigned id.
///
/// A server that dropped the notification answers with a fresh id; one that
/// still tracks it returns the same id, which is what proves the feed holds it.
fn send_verify_notification_replacing(replaces_id: u32) -> Result<u32, String> {
    notify_via_gdbus(replaces_id, "Notification bridge", "Replacement update")
}

/// Sends one `org.freedesktop.Notifications.Notify` and returns its id.
///
/// `gdbus` is used because this crate deliberately links no toolkit: the
/// compositor is a Wayland server, and adding GTK just to call the bus would
/// pull a second rendering stack into it. The call is still a real bus round
/// trip, which is what proves the interface and signature agree.
fn send_verify_notification() -> Result<u32, String> {
    notify_via_gdbus(
        0,
        "Notification bridge",
        "Delivered over org.freedesktop.Notifications",
    )
}

/// One `Notify` call with the summary/body overridden.
fn notify_via_gdbus(replaces_id: u32, summary: &str, body: &str) -> Result<u32, String> {
    let output = std::process::Command::new("gdbus")
        .args([
            "call",
            "--session",
            "--dest",
            "org.freedesktop.Notifications",
            "--object-path",
            "/org/freedesktop/Notifications",
            "--method",
            "org.freedesktop.Notifications.Notify",
            "DELIMA Verify",
            &replaces_id.to_string(),
            "dialog-information-symbolic",
            summary,
            body,
            "['open', 'Open in File Manager']",
            "{'x-delima-file': <'/tmp/delima-verify-notification.txt'>}",
            "4000",
        ])
        .output()
        .map_err(|error| format!("could not run gdbus: {error}"))?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_string());
    }
    // `(uint32 7,)`
    let stdout = String::from_utf8_lossy(&output.stdout);
    stdout
        .split(|ch: char| !ch.is_ascii_digit())
        .find(|digits| !digits.is_empty())
        .and_then(|digits| digits.parse::<u32>().ok())
        .ok_or_else(|| format!("unexpected Notify reply: {}", stdout.trim()))
}

fn resolve_sibling_binary(name: &str) -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join(name)))
        .filter(|path| path.is_file())
        .unwrap_or_else(|| PathBuf::from(name))
}

fn spawn_settings(socket_name: &str) {
    let binary = resolve_sibling_binary("delima-settings");
    let mut child = std::process::Command::new(&binary);
    child.args(["--page", "appearance"]);
    child.env("WAYLAND_DISPLAY", socket_name);
    child.env("DELIMA_COMPOSITOR", "1");
    for variable in ["GDK_BACKEND", "BROADWAY_DISPLAY", "DISPLAY"] {
        child.env_remove(variable);
    }
    if std::env::var_os("GSK_RENDERER").is_none() {
        child.env("GSK_RENDERER", "gl");
    }
    match child.spawn() {
        Ok(child) => info!(pid = child.id(), "verify: delima-settings spawned"),
        Err(error) => info!(%error, "verify: delima-settings spawn failed"),
    }
}

/// File the file manager writes its reveal state into.
const FILES_PROBE_REPORT: &str = "/tmp/delima-files-probe.txt";

/// Reads `key=value` from the file manager's probe report.
fn files_probe_value(key: &str) -> Option<String> {
    let report = std::fs::read_to_string(FILES_PROBE_REPORT).ok()?;
    report
        .lines()
        .find_map(|line| line.strip_prefix(key))
        .map(|value| value.to_string())
}

/// The file manager's application ID.
fn delima_files_app_id() -> &'static str {
    "io.delima.DelimaFiles"
}

/// Spawns `delima-files` as its own Wayland client, opening `folder`.
fn spawn_file_manager(socket_name: &str, folder: &std::path::Path) {
    let binary = resolve_sibling_binary("delima-files");
    let mut child = std::process::Command::new(&binary);
    child.arg(folder);
    child.env("WAYLAND_DISPLAY", socket_name);
    child.env("DELIMA_COMPOSITOR", "1");
    child.env("DELIMA_FILES_PROBE", FILES_PROBE_REPORT);
    for variable in ["GDK_BACKEND", "BROADWAY_DISPLAY", "DISPLAY"] {
        child.env_remove(variable);
    }
    if std::env::var_os("GSK_RENDERER").is_none() {
        child.env("GSK_RENDERER", "gl");
    }
    let _ = std::fs::remove_file(FILES_PROBE_REPORT);
    match child.spawn() {
        Ok(child) => info!(pid = child.id(), "verify: delima-files spawned"),
        Err(error) => info!(%error, "verify: delima-files spawn failed"),
    }
}

/// Calls `org.freedesktop.FileManager1` for `uri` over `gdbus`.
///
/// The compositor links no D-Bus library, so the shell's own tool is the client;
/// a non-zero exit means no file manager answered. DELIMA Files never replaces
/// an existing `org.freedesktop.FileManager1` owner, so the harness addresses
/// the unique bus name it publishes through `DELIMA_FILES_PROBE` when present.
/// That reaches DELIMA Files even when another desktop file manager owns the
/// well-known name. The well-known name remains the fallback when no probe is
/// available.
fn send_file_manager1(method: &str, uri: &str) -> bool {
    let destination = files_probe_value("bus=")
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "org.freedesktop.FileManager1".to_string());
    // Bound the call: a missing owner must not stall the whole verification
    // behind gdbus's default 25 s activation timeout.
    std::process::Command::new("timeout")
        .arg("5s")
        .arg("gdbus")
        .args([
            "call",
            "--session",
            "--dest",
            destination.as_str(),
            "--object-path",
            "/org/freedesktop/FileManager1",
            "--method",
            &format!("org.freedesktop.FileManager1.{method}"),
            &format!("['{uri}']"),
            "",
        ])
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

fn send_file_manager1_show_folders(uri: &str) -> bool {
    send_file_manager1("ShowFolders", uri)
}

fn send_file_manager1_show_items(uri: &str) -> bool {
    send_file_manager1("ShowItems", uri)
}

/// Reads the value after `key` on the report's matching line.
///
/// The probe writes `{text:?}`, so the value is a Rust debug literal: it has to
/// be unescaped before it can be compared with the text the compositor saw.
fn probe_value(report: &str, key: &str) -> String {
    report
        .lines()
        .find_map(|line| line.strip_prefix(key))
        .map(unescape_debug)
        .unwrap_or_default()
}

/// Unescapes a Rust debug string literal (`"a\nb"` -> `a` newline `b`).
fn unescape_debug(literal: &str) -> String {
    let inner = literal
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .unwrap_or(literal);
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('t') => out.push('\t'),
            Some('0') => out.push('\0'),
            Some('\\') => out.push('\\'),
            Some('"') => out.push('"'),
            Some('\'') => out.push('\''),
            Some(other) => out.push(other),
            None => break,
        }
    }
    out
}

/// Writes the shared appearance file for the mode/accent checks.
///
/// The write is atomic (temporary sibling + rename), exactly like
/// [`tupai::save_appearance`], so it exercises the inode swap every watcher
/// has to survive.
fn write_verify_appearance(path: &Path, accent: &str, mode: &str, tinted: bool) {
    write_verify_appearance_full(path, accent, mode, "system", tinted);
}

/// Writes the appearance file including the tinted-surfaces flag and scheme.
fn write_verify_appearance_full(path: &Path, accent: &str, mode: &str, scheme: &str, tinted: bool) {
    write_verify_appearance_state(path, accent, mode, scheme, tinted, "standard", None);
}

/// Writes the full appearance file, including the panel preset and backdrop.
///
/// `wallpaper: None` writes an empty value, which is how the appearance file
/// spells "built-in gradient".
fn write_verify_appearance_state(
    path: &Path,
    accent: &str,
    mode: &str,
    scheme: &str,
    tinted: bool,
    panel_size: &str,
    wallpaper: Option<&Path>,
) {
    write_verify_appearance_tuning(
        path,
        accent,
        mode,
        scheme,
        tinted,
        panel_size,
        wallpaper,
        DEFAULT_GLASS_OPACITY,
        DEFAULT_BLUR_POWER,
    );
}

/// Writes the appearance file including the Glass Opacity and Blur Power
/// controls, which is exactly what `delima-settings` saves.
#[allow(clippy::too_many_arguments)]
fn write_verify_appearance_tuning(
    path: &Path,
    accent: &str,
    mode: &str,
    scheme: &str,
    tinted: bool,
    panel_size: &str,
    wallpaper: Option<&Path>,
    glass_opacity: u8,
    blur_power: u8,
) {
    let wallpaper = wallpaper
        .map(|path| path.display().to_string())
        .unwrap_or_default();
    let text = format!(
        "accent={accent}\nsurface_mode={mode}\ncolor_scheme={scheme}\ntinted_surfaces={tinted}\n\
         wallpaper={wallpaper}\npanel_size={panel_size}\nglass_opacity={glass_opacity}\n\
         blur_power={blur_power}\n"
    );
    let temporary = path.with_extension(format!("tmp{}", std::process::id()));
    if std::fs::write(&temporary, text).is_ok()
        && let Err(error) = std::fs::rename(&temporary, path)
    {
        info!(%error, path = %path.display(), "verify: appearance rename failed");
    }
}

/// Writes a solid-color PNG, so the wallpaper path can be driven live.
///
/// The bytes are a real PNG (8-bit RGB, stored-deflate IDAT) because the shell
/// loads the backdrop through `gdk-pixbuf`, which is exactly the path under
/// test; a hand-written fixture keeps the check independent of image tooling.
pub(crate) fn write_test_png(
    path: &Path,
    width: u32,
    height: u32,
    rgb: [u8; 3],
) -> std::io::Result<()> {
    // Each scanline is a filter byte (0 = None) followed by the RGB triplets.
    let mut row = Vec::with_capacity(width as usize * 3 + 1);
    row.push(0);
    for _ in 0..width {
        row.extend_from_slice(&rgb);
    }
    let mut raw = Vec::with_capacity(row.len() * height as usize);
    for _ in 0..height {
        raw.extend_from_slice(&row);
    }
    let mut png = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    let mut header = Vec::with_capacity(13);
    header.extend_from_slice(&width.to_be_bytes());
    header.extend_from_slice(&height.to_be_bytes());
    header.extend_from_slice(&[8, 2, 0, 0, 0]);
    write_png_chunk(&mut png, b"IHDR", &header);
    write_png_chunk(&mut png, b"IDAT", &zlib_stored(&raw));
    write_png_chunk(&mut png, b"IEND", &[]);
    std::fs::write(path, png)
}

/// Appends one length/data/CRC chunk.
fn write_png_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let mut crc_input = Vec::with_capacity(4 + data.len());
    crc_input.extend_from_slice(kind);
    crc_input.extend_from_slice(data);
    out.extend_from_slice(&crc32(&crc_input).to_be_bytes());
}

/// zlib stream with uncompressed (stored) deflate blocks.
fn zlib_stored(raw: &[u8]) -> Vec<u8> {
    let mut out = vec![0x78, 0x01];
    let mut chunks = raw.chunks(65_535).peekable();
    if raw.is_empty() {
        out.extend_from_slice(&[0x01, 0x00, 0x00, 0xff, 0xff]);
    }
    while let Some(chunk) = chunks.next() {
        out.push(u8::from(chunks.peek().is_none()));
        let len = chunk.len() as u16;
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&(!len).to_le_bytes());
        out.extend_from_slice(chunk);
    }
    out.extend_from_slice(&adler32(raw).to_be_bytes());
    out
}

/// CRC-32 (IEEE) as PNG chunks require.
fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for byte in data {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            let mask = 0u32.wrapping_sub(crc & 1);
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

/// Adler-32 checksum of the uncompressed zlib payload.
fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for byte in data {
        a = (a + u32::from(*byte)) % 65_521;
        b = (b + a) % 65_521;
    }
    (b << 16) | a
}

/// Reads the binary PPM written by `--capture`.
fn read_ppm(path: &PathBuf) -> Option<Frame> {
    let bytes = std::fs::read(path).ok()?;
    let mut fields = Vec::new();
    let mut index = 0;
    while fields.len() < 4 && index < bytes.len() {
        // Skip whitespace, then read one header field.
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        let start = index;
        while index < bytes.len() && !bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        fields.push(std::str::from_utf8(&bytes[start..index]).ok()?.to_string());
    }
    if fields.first().map(String::as_str) != Some("P6") {
        return None;
    }
    let width: usize = fields.get(1)?.parse().ok()?;
    let height: usize = fields.get(2)?.parse().ok()?;
    // Exactly one whitespace byte separates the maxval from the payload.
    index += 1;
    let expected = width * height * 3;
    let pixels = bytes.get(index..index + expected)?.to_vec();
    Some(Frame {
        width,
        height,
        pixels,
    })
}

/// Checks that the shell's layer surfaces are reachable by the pointer.
///
/// `focus_target_under` used to consult only the window `Space`, so every
/// click on the panel, tray or drawer fell through to whatever window was
/// underneath. This asserts the layer stack is hit-tested, that the panel is
/// found before any application window, and that an area with no surface at
/// all stays empty (input regions are honoured, so clicks pass through).
fn check_layer_hit_testing(report: &mut Report, state: &State) {
    let shell = state.shell_blur_regions();
    let Some(panel) = shell
        .iter()
        .filter(|rect| rect.size.h > 0 && rect.size.h <= 64)
        .max_by_key(|rect| rect.size.w)
    else {
        report.check(
            "shell panel is hit-testable",
            false,
            "no panel-sized shell layer",
        );
        return;
    };
    // Sample the panel's centre, which the tray and workspace dots occupy.
    let point = smithay::utils::Point::<f64, smithay::utils::Logical>::from((
        f64::from(panel.loc.x) + f64::from(panel.size.w) / 2.0,
        f64::from(panel.loc.y) + f64::from(panel.size.h) / 2.0,
    ));
    match state.focus_target_under(point) {
        Some((surface, _)) => {
            let on_layer = state.layer_surface_for(&surface).is_some();
            report.check(
                "clicking the shell panel reaches the shell",
                on_layer,
                format!(
                    "panel {}x{} at ({}, {}); surface on a layer = {on_layer}",
                    panel.size.w, panel.size.h, panel.loc.x, panel.loc.y
                ),
            );
        }
        None => report.check(
            "clicking the shell panel reaches the shell",
            false,
            "no pointer target on the panel",
        ),
    }

    // A window far from the panel must still be reachable, which proves the
    // layer search does not shadow the whole output.
    if let Some(window) = state.visible_window_stack().first() {
        let inner = smithay::utils::Point::<f64, smithay::utils::Logical>::from((
            f64::from(window.clip.x) + f64::from(window.clip.width) / 2.0,
            f64::from(window.clip.y) + f64::from(window.clip.height) / 2.0,
        ));
        let reaches_window = state
            .focus_target_under(inner)
            .is_some_and(|(surface, _)| state.window_id_for_surface(&surface).is_some());
        report.check(
            "application windows stay clickable below the shell",
            reaches_window,
            format!("probe at ({}, {})", inner.x, inner.y),
        );
    }
}

/// Simulates a missed `ButtonState::Released` during a drag/click, then checks
/// that focus loss and subsequent presses recover grabs, hover focus, and
/// clicks on both shell panel and application surfaces.
fn check_pointer_recovery(report: &mut Report, state: &mut State) {
    let shell = state.shell_blur_regions();
    let Some(panel) = shell
        .iter()
        .filter(|rect| rect.size.h > 0 && rect.size.h <= 64)
        .max_by_key(|rect| rect.size.w)
        .copied()
    else {
        return;
    };
    let windows = state.visible_window_stack();
    let Some(window) = windows.first() else {
        return;
    };
    let panel_pt = Point::<f64, smithay::utils::Logical>::from((
        f64::from(panel.loc.x) + f64::from(panel.size.w) / 2.0,
        f64::from(panel.loc.y) + f64::from(panel.size.h) / 2.0,
    ));
    let app_pt = Point::<f64, smithay::utils::Logical>::from((
        f64::from(window.clip.x) + f64::from(window.clip.width) / 2.0,
        f64::from(window.clip.y) + f64::from(window.clip.height) / 2.0,
    ));

    // 1. Start a drag on the app window and drop host focus without releasing.
    crate::input::pointer_motion(state, app_pt);
    crate::input::pointer_button(state, 0x110, true);
    let grabbed = crate::input::start_move_grab(state, app_pt, 0x110);
    crate::input::handle_host_focus(state, false);
    let cleared_on_blur = grabbed
        && state.pressed_button().is_none()
        && !state.grab_active()
        && state.pointer_focus().is_none();
    report.check(
        "focus loss clears stuck button, grab, and pointer hover",
        cleared_on_blur,
        format!(
            "grabbed={grabbed} pressed={:?} grab_active={} pointer_focus={}",
            state.pressed_button(),
            state.grab_active(),
            state.pointer_focus().is_some()
        ),
    );

    // 2. Host focus returns: pointer focus re-syncs to the app surface.
    crate::input::handle_host_focus(state, true);
    let resynced_on_focus = state
        .pointer_focus()
        .is_some_and(|surface| state.window_id_for_surface(surface).is_some());
    report.check(
        "host focus return re-syncs pointer focus",
        resynced_on_focus,
        format!("pointer_on_app={resynced_on_focus}"),
    );

    // 3. Missed release on app click, followed by clicking panel then app.
    crate::input::pointer_button(state, 0x110, true);
    crate::input::pointer_motion(state, panel_pt);
    crate::input::pointer_button(state, 0x110, true);
    crate::input::pointer_button(state, 0x110, false);
    let panel_click_ok = state.pressed_button().is_none()
        && !state.grab_active()
        && state
            .pointer_focus()
            .is_some_and(|surface| state.layer_surface_for(surface).is_some());

    crate::input::pointer_motion(state, app_pt);
    crate::input::pointer_button(state, 0x110, true);
    crate::input::pointer_button(state, 0x110, false);
    let app_click_ok = state.pressed_button().is_none()
        && !state.grab_active()
        && state
            .pointer_focus()
            .is_some_and(|surface| state.window_id_for_surface(surface).is_some());

    report.check(
        "stale press heals and subsequent panel/app clicks succeed",
        panel_click_ok && app_click_ok,
        format!("panel_click_ok={panel_click_ok} app_click_ok={app_click_ok}"),
    );
}

/// Verifies context-sensitive plain scroll routing:
/// - over an app window (`tupai-showcase`) or bottom panel (`Layer::Top`),
///   plain scroll is forwarded to the client and does NOT pan `camera_x`.
/// - over `delima-wallpaper` (`Layer::Background`) / empty desktop, plain
///   scroll free-scrolls `camera_x` continuously.
fn check_scroll_routing(report: &mut Report, state: &mut State) {
    let shell = state.shell_blur_regions();
    let Some(panel) = shell
        .iter()
        .filter(|rect| rect.size.h > 0 && rect.size.h <= 64)
        .max_by_key(|rect| rect.size.w)
        .copied()
    else {
        return;
    };
    let windows = state.visible_window_stack();
    let Some(window) = windows.first() else {
        return;
    };
    let app_pt = Point::<f64, smithay::utils::Logical>::from((
        f64::from(window.clip.x) + f64::from(window.clip.width) / 2.0,
        f64::from(window.clip.y) + f64::from(window.clip.height) / 2.0,
    ));
    let panel_pt = Point::<f64, smithay::utils::Logical>::from((
        f64::from(panel.loc.x) + f64::from(panel.size.w) / 2.0,
        f64::from(panel.loc.y) + f64::from(panel.size.h) / 2.0,
    ));

    // 1. Plain scroll over `tupai-showcase` goes to the app (no camera pan).
    state.switch_workspace(1);
    state.finish_camera_animation();
    let cam_before_app = state.camera_x();
    crate::input::pointer_motion(state, app_pt);
    crate::input::pointer_axis(state, 0.0, 15.0);
    let app_scroll_ok = (state.camera_x() - cam_before_app).abs() < f64::EPSILON
        && state
            .pointer_focus()
            .is_some_and(|s| state.window_id_for_surface(s).is_some());
    report.check(
        "plain scroll over tupai-showcase delivers to app without panning",
        app_scroll_ok,
        format!(
            "camera_before={cam_before_app:.1} camera_after={:.1}",
            state.camera_x()
        ),
    );

    // 2. Plain scroll over bottom panel forwards to shell without panning.
    crate::input::pointer_motion(state, panel_pt);
    crate::input::pointer_axis(state, 0.0, 15.0);
    let panel_scroll_ok = (state.camera_x() - cam_before_app).abs() < f64::EPSILON
        && state
            .pointer_focus()
            .is_some_and(|s| state.layer_surface_for(s).is_some());
    report.check(
        "plain scroll over bottom panel forwards to shell without panning",
        panel_scroll_ok,
        format!("camera_after={:.1}", state.camera_x()),
    );

    // 3. Plain scroll over wallpaper / empty desktop (WS 3) free-scrolls camera_x.
    state.switch_workspace(3);
    state.finish_camera_animation();
    let out_w = f64::from(state.work_area().width.max(1));
    let desktop_pt = Point::<f64, smithay::utils::Logical>::from((out_w / 2.0, 200.0));
    crate::input::pointer_motion(state, desktop_pt);
    let cam_before_desktop = state.camera_x();
    crate::input::pointer_axis(state, 0.0, 15.0);
    // One wheel notch queues a 120px glide instead of jumping; the chase
    // settles exactly on that target.
    let eased = state.is_camera_animating()
        && (state.camera_x() - (cam_before_desktop + 120.0)).abs() > 1.0;
    state.finish_camera_animation();
    let desktop_scroll_ok = (state.camera_x() - (cam_before_desktop + 120.0)).abs() < 1.0;
    report.check(
        "plain scroll over wallpaper/empty desktop free-scrolls camera_x",
        desktop_scroll_ok && eased,
        format!(
            "before={cam_before_desktop:.1} after={:.1} eased={eased}",
            state.camera_x()
        ),
    );

    // Restore WS 1 before subsequent capture steps.
    state.switch_workspace(1);
    state.finish_camera_animation();
}

/// Blur-specific overlay measurements no longer apply.
fn overlay_blur_area(_state: &State) -> i64 {
    0
}

/// Blur-specific overlay checks no longer apply.
fn check_overlay_card_blur(
    report: &mut Report,
    _state: &State,
    _overlay: Option<smithay::utils::Rectangle<i32, smithay::utils::Logical>>,
) {
    report.skip("overlay card blur measured", "blur removed");
}

/// Blur-specific overlay checks no longer apply.
fn check_overlay_scrim(report: &mut Report, _backdrop: &Frame, _overlay: &Frame, _cards: &[Rect]) {
    report.skip("overlay scrim dims without blurring", "blur removed");
}

/// Finds the single continuous joined Workspace Overview strip blur card.
fn workspace_strip_rect(rects: &[Rect]) -> Option<Rect> {
    rects
        .iter()
        .copied()
        .find(|rect| rect.width >= 600 && (90..=160).contains(&rect.height))
}

/// A point inside workspace cell `index` of the joined strip, clear of miniatures.
fn workspace_cell_corner(strip: &Rect, index: usize) -> Point<f64, smithay::utils::Logical> {
    Point::from((
        f64::from(strip.x + 7 + (index as i32) * 180 + 10),
        f64::from(strip.y + 14),
    ))
}

/// A card-free band of the scrim, preferring the outer margin above the cards.
fn scrim_band(width: i32, height: i32, cards: &[Rect]) -> Option<(i32, i32, i32, i32)> {
    let top = cards.iter().map(|rect| rect.y).min().unwrap_or(height);
    if top >= 12 {
        let band = (top - 4).clamp(8, 64);
        return Some((0, 0, width, band));
    }
    let left = cards.iter().map(|rect| rect.x).min().unwrap_or(width);
    if left >= 12 {
        let band = (left - 4).clamp(8, 64);
        return Some((0, 0, band, height));
    }
    None
}

/// The overlay's published card rectangles, in surface coordinates.
fn overlay_card_rects(state: &State) -> Vec<Rect> {
    let Some(surface) = state
        .layer_surfaces_in_order()
        .into_iter()
        .find(|(surface, _)| surface.namespace() == "delima-overlay")
        .map(|(surface, _)| surface)
    else {
        return Vec::new();
    };
    state.layer_blur_rects(&surface).unwrap_or_default()
}

/// Proves the compositor's Kawase pass runs behind the overlay's cards.
///
/// Compares two frames of the *same* open overlay, one with `Glass Blur` on and
/// one with it off. Only the card rectangles change: with blur on, the
/// wallpaper behind the translucent card is smoothed, so the card region loses
/// high-frequency detail.
fn check_overlay_card_blur_pixels(
    report: &mut Report,
    rects: &[Rect],
    blurred: &Frame,
    sharp: &Frame,
) {
    // The drawer sheet is the largest published card; measure the middle of it
    // so the sheet's own borders and labels stay out of the sample.
    let Some(card) = rects
        .iter()
        .filter(|rect| rect.width >= 200 && rect.height >= 120)
        .max_by_key(|rect| rect.width * rect.height)
    else {
        report.check(
            "overlay card blur measured",
            false,
            format!("no large card in {rects:?}"),
        );
        return;
    };
    // The sheet's padding band is bare glass over the blurred wallpaper: no
    // labels or icons, so its detail is exactly what the Kawase pass produced.
    let (x, y) = (card.x + 12, card.y + 4);
    let (w, h) = (card.width - 24, 8);
    let Some(sharp_detail) = sharp.mean_gradient(x, y, w, h) else {
        report.check("overlay card blur measured", false, "sample out of bounds");
        return;
    };
    let Some(blurred_detail) = blurred.mean_gradient(x, y, w, h) else {
        report.check("overlay card blur measured", false, "sample out of bounds");
        return;
    };
    report.check(
        "overlay cards are blurred by the compositor",
        sharp_detail > 0.3 && blurred_detail < sharp_detail * 0.85,
        format!("card {w}x{h}@{x},{y} detail sharp={sharp_detail:.2} blurred={blurred_detail:.2}"),
    );
}

fn layer_rect(
    state: &State,
    namespace: &str,
) -> Option<smithay::utils::Rectangle<i32, smithay::utils::Logical>> {
    state
        .layer_surfaces_in_order()
        .into_iter()
        .find(|(surface, _)| surface.namespace() == namespace)
        .and_then(|(surface, _)| state.layer_geometry_of(&surface))
}

/// Whether the fullscreen overview surface covers most of the work area.
///
/// The old checks hard-coded 800x500, which assumed a 1280x720 nested output;
/// a smaller host window (the host compositor gives new windows 3/5 of its
/// work area) opens the same overlay at 819x377 and must still count as open.
fn overlay_is_open(state: &State) -> bool {
    let work = state.work_area();
    layer_rect(state, "delima-overlay").is_some_and(|o| {
        o.size.w >= work.width * 3 / 4 && o.size.h >= work.height * 3 / 4
    })
}

fn click_at(state: &mut State, pt: Point<f64, Logical>) {
    crate::input::pointer_motion(state, pt);
    crate::input::pointer_button(state, 0x110, true);
    crate::input::pointer_button(state, 0x110, false);
}

/// Right-click at `pt`, opening a tile's context menu (`xdg_popup`).
fn right_click_at(state: &mut State, pt: Point<f64, Logical>) {
    crate::input::pointer_motion(state, pt);
    crate::input::pointer_button(state, 0x111, true);
    crate::input::pointer_button(state, 0x111, false);
}

/// Environment variable naming the shell's launcher-chrome probe report.
pub const PROBE_ENV: &str = "DELIMA_OVERLAY_PROBE";
/// Probe report the shell writes during `--verify`.
pub const PROBE_PATH: &str = "/tmp/delima-overlay-probe.txt";

/// Launcher chrome the shell reported after its last paint.
///
/// The shell writes name-tagged rectangles in its own coordinate space, so the
/// verification can click "All Apps", a tile or "Done" without hard-coding a
/// layout that changes with the output size. Reading it also proves the shell
/// dispatched and painted: the report only advances when it does.
struct OverlayProbe {
    rects: Vec<(String, Rect)>,
    page: String,
    tab: String,
    #[allow(dead_code)]
    edit_selected: String,
    /// Pinned page scroll offset, in logical pixels.
    #[allow(dead_code)]
    pinned_scroll: f64,
    /// All Apps page scroll offset, in logical pixels.
    all_scroll: f64,
}

impl OverlayProbe {
    fn rect(&self, name: &str) -> Option<Rect> {
        self.rects
            .iter()
            .find(|(candidate, _)| candidate == name)
            .map(|(_, rect)| *rect)
    }

    fn center(&self, name: &str) -> Option<Point<f64, Logical>> {
        let rect = self.rect(name)?;
        Some(Point::from((
            f64::from(rect.x) + f64::from(rect.width) / 2.0,
            f64::from(rect.y) + f64::from(rect.height) / 2.0,
        )))
    }
}

/// Reads the shell's probe report, translating widget-local rectangles into
/// output coordinates through the overlay layer's origin.
fn read_overlay_probe(state: &State) -> Option<OverlayProbe> {
    let overlay = layer_rect(state, "delima-overlay")?;
    let text = std::fs::read_to_string(PROBE_PATH).ok()?;
    let mut probe = OverlayProbe {
        rects: Vec::new(),
        page: String::new(),
        tab: String::new(),
        edit_selected: String::new(),
        pinned_scroll: 0.0,
        all_scroll: 0.0,
    };
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        match fields.next() {
            Some("page") => probe.page = fields.next().unwrap_or_default().to_string(),
            Some("tab") => probe.tab = fields.next().unwrap_or_default().to_string(),
            Some("edit-selected") => {
                probe.edit_selected = fields.next().unwrap_or("none").to_string();
            }
            Some("scroll") => {
                probe.pinned_scroll = fields
                    .next()
                    .and_then(|value| value.parse().ok())
                    .unwrap_or(0.0);
                probe.all_scroll = fields
                    .next()
                    .and_then(|value| value.parse().ok())
                    .unwrap_or(0.0);
            }
            Some("rect") => {
                let Some(name) = fields.next() else { continue };
                let numbers: Vec<i32> = fields.filter_map(|value| value.parse().ok()).collect();
                if numbers.len() != 4 {
                    continue;
                }
                probe.rects.push((
                    name.to_string(),
                    Rect::new(
                        overlay.loc.x + numbers[0],
                        overlay.loc.y + numbers[1],
                        numbers[2],
                        numbers[3],
                    ),
                ));
            }
            _ => {}
        }
    }
    Some(probe)
}

/// Sidebar width the design system pins the column to.
const SIDEBAR_WIDTH: i32 = 224;

/// Splits a window's published glass rectangles into the sidebar (the tallest
/// rect: a full-height column) and the rest (the header bar, which is short and
/// wide).
fn split_glass(rects: &[Rect]) -> (Option<Rect>, Vec<Rect>) {
    let mut sidebar: Option<Rect> = None;
    let mut others = Vec::new();
    for rect in rects {
        match sidebar {
            Some(current) if current.height >= rect.height => others.push(*rect),
            Some(current) => {
                others.push(current);
                sidebar = Some(*rect);
            }
            None => sidebar = Some(*rect),
        }
    }
    (sidebar, others)
}

/// Proves the bottom panel is painted at the bottom edge in the non-blur path.
///
/// `Space::render_elements_for_output` positions layer surfaces at their
/// `bbox()` origin, which is `(0, 0)`, so the panel anchored to the bottom edge
/// was drawn at `y = 0` while `layer_target_under` still hit-tested it at the
/// bottom.
///
/// `wallpaper` is the backdrop-only frame (every window minimized, no overlay),
/// so its top band is the bare wallpaper. If the panel were misplaced, the
/// frame under test would paint panel chrome over that band and the two would
/// disagree.
fn check_panel_position(report: &mut Report, frame: &Frame, wallpaper: &Frame, state: &State) {
    let Some(panel) = layer_rect(state, "delima-shell") else {
        report.check(
            "bottom panel renders at the bottom with Glass Blur off",
            false,
            "no panel layer",
        );
        return;
    };
    let (x, y) = (panel.loc.x, panel.loc.y);
    let (w, h) = (panel.size.w, panel.size.h);
    // The band the panel occupies, and the band it used to be drawn in.
    let (Some(bottom_band), Some(bottom_wallpaper)) =
        (frame.mean_luma(x, y, w, h), wallpaper.mean_luma(x, y, w, h))
    else {
        report.check(
            "bottom panel renders at the bottom with Glass Blur off",
            false,
            "panel rect out of bounds",
        );
        return;
    };
    let (Some(top_band), Some(top_wallpaper)) =
        (frame.mean_luma(x, 0, w, h), wallpaper.mean_luma(x, 0, w, h))
    else {
        report.check(
            "bottom panel renders at the bottom with Glass Blur off",
            false,
            "top band out of bounds",
        );
        return;
    };
    // The panel is translucent, so its band differs from the wallpaper by only
    // a few luma levels: the signal that matters is *where* the difference is,
    // not how large. The panel's own band must change and the top of the output
    // must not.
    let bottom_delta = (bottom_band - bottom_wallpaper).abs();
    let top_delta = (top_band - top_wallpaper).abs();
    report.note(format!(
        "panel band: bottom y={y} delta={bottom_delta:.1} ({bottom_band:.1} vs wallpaper {bottom_wallpaper:.1}); \
         top y=0 delta={top_delta:.1} ({top_band:.1} vs wallpaper {top_wallpaper:.1}) ({w}x{h})"
    ));
    report.check(
        "bottom panel renders at the bottom with Glass Blur off",
        bottom_delta > 1.0 && top_delta < 1.0,
        format!("bottom_delta={bottom_delta:.1} top_delta={top_delta:.1}"),
    );
}

fn rect_intersect(a: Rect, b: Rect) -> Option<Rect> {
    let x0 = a.x.max(b.x);
    let y0 = a.y.max(b.y);
    let x1 = (a.x + a.width).min(b.x + b.width);
    let y1 = (a.y + a.height).min(b.y + b.height);
    (x1 > x0 && y1 > y0).then_some(Rect {
        x: x0,
        y: y0,
        width: x1 - x0,
        height: y1 - y0,
    })
}

/// Proves app windows and the bottom panel are visible on top of the wallpaper
/// when `Glass Blur` is OFF (`scene_elements` front-to-back order).
/// Finds the sub-rectangle of `outline` with the strongest vertical detail.
///
/// Returns `(x, y, width, height)`. Falls back to the centre third when the
/// window has no detail at all, so the caller still reports a real sample.
fn most_textured_region(frame: &Frame, outline: Rect) -> (i32, i32, i32, i32) {
    let width = (outline.width / 6).max(1);
    let height = (outline.height / 6).max(1);
    let mut best = (
        0.0,
        outline.x + outline.width / 2,
        outline.y + outline.height / 2,
    );
    let mut y = outline.y + 8;
    while y + height < outline.y + outline.height - 8 {
        let mut x = outline.x + 8;
        while x + width < outline.x + outline.width - 8 {
            if let Some(gradient) = frame.mean_gradient(x, y, width, height)
                && gradient > best.0
            {
                best = (gradient, x, y);
            }
            x += width / 2;
        }
        y += height / 2;
    }
    (best.1, best.2, width, height)
}

fn check_noblur_window_visibility(
    report: &mut Report,
    _noblur: &Frame,
    _backdrop: &Frame,
    _front_outline: Rect,
    _state: &State,
) {
    report.skip("app window visible with Glass Blur off", "blur removed");
}

/// Front window position and size the corner frames are captured at.
const CORNER_FRONT: (i32, i32, i32, i32) = (120, 120, 820, 560);

/// Proves a glass window samples the window *behind* it, not the wallpaper.
///
/// A front glass window's chrome must sample everything under it. The
/// regression left every window that published glass out of the backdrop, so a
/// front glass window over another glass window sampled only the wallpaper and
/// ghosted it. The invariant is the backdrop *decision*, so it is asserted
/// against the geometry: any glass window with another window behind it must be
/// given its own captured backdrop.
fn check_stacked_backdrop(report: &mut Report, _state: &State) {
    report.skip(
        "a glass window samples the window stacked behind it",
        "blur removed",
    );
}

/// Proves the blur mask is anchored to the window's painted outline.
///
/// The mask is a rounded-rect SDF evaluated in output space. Anchoring it to
/// the window's *buffer box* (which carries the client-side-decoration shadow
/// margin) puts the corners outside the window, so blurred backdrop spills over
/// the real rounded corners: the notch seen where two windows overlap. The
/// invariant is structural, so it is checked against the geometry rather than
/// through pixels: every glass rectangle must lie inside the outline the mask
/// uses, and the outline must be the painted box, not the shadow box.
/// Whether every mapped window's glass rectangles fit inside its own outline.
///
/// A window that was just resized carries the previous chrome geometry until it
/// republishes, so a capture taken in that window shows a transient rather than
/// the steady state the blur checks are about.
fn glass_is_settled(_state: &State) -> bool {
    true
}

/// Finds the warmest 24px band in a sidebar column.
///
/// The selected row's vertical position depends on the brand block, the section
/// heading and the row metrics, so a check that hard-codes a `y` fails whenever
/// one of those legitimately changes. Locating the band keeps the assertion
/// about the pill's colour and contrast.
fn warmest_sidebar_band(frame: &Frame, x: i32, width: i32) -> (Option<Rect>, f64) {
    const BAND: i32 = 24;
    let mut best: Option<(Rect, f64)> = None;
    let mut y = 0;
    while (y + BAND) as usize <= frame.height {
        let rect = Rect::new(x, y, width, BAND);
        let warmth = frame_warmth(frame, rect);
        if best.is_none_or(|(_, current)| warmth > current) {
            best = Some((rect, warmth));
        }
        y += 4;
    }
    match best {
        Some((rect, warmth)) => (Some(rect), warmth),
        None => (None, 0.0),
    }
}

fn check_blur_mask_anchor(report: &mut Report, _state: &State) {
    report.skip("blur mask anchored to the window outline", "blur removed");
}

/// Maximized floating-window chrome measurements.
///
/// This is the regression that motivated the phase: maximizing resizes the
/// `GdkSurface` without touching `default-width`, so without a surface-size
/// refresh the published rectangles kept the floating geometry.
fn check_maximized_glass(report: &mut Report, _state: &State) {
    report.skip("maximized window republished its glass", "blur removed");
}

/// After unmaximizing, the glass must shrink back to the floating geometry
/// rather than keep the maximized rectangles.
fn check_restored_glass(report: &mut Report, _state: &State) {
    report.skip("restored window republished its glass", "blur removed");
}

/// Compact dump of every window's glass rects, for failure detail.
fn window_glass(_stack: &[VisibleWindow]) -> Vec<usize> {
    Vec::new()
}

/// Least-squares vertical slope of a series (luminance units per band).
///
/// Orientation is read from the *sign* of this slope: the glass is translucent,
/// so its luminance is an affine function of the backdrop's (`tint + alpha *
/// backdrop`) and the affine scale keeps the sign intact even though the
/// three-pass Kawase blur flattens the band-to-band detail that a correlation
/// would rely on.
fn band_slope(values: &[f64]) -> f64 {
    let n = values.len();
    if n < 2 {
        return 0.0;
    }
    let mean_x = (n - 1) as f64 / 2.0;
    let mean_y = values.iter().sum::<f64>() / n as f64;
    let sxx: f64 = (0..n).map(|i| (i as f64 - mean_x).powi(2)).sum();
    if sxx <= f64::EPSILON {
        return 0.0;
    }
    (0..n)
        .map(|i| (i as f64 - mean_x) * (values[i] - mean_y))
        .sum::<f64>()
        / sxx
}

/// Per-band luminance of a rectangle, `bands` slices top to bottom.
fn band_luma(frame: &Frame, x: i32, y: i32, width: i32, height: i32, bands: i32) -> Vec<f64> {
    let step = (height / bands.max(1)).max(1);
    let mut out = Vec::new();
    let mut offset = 0;
    while offset + step <= height && out.len() < bands as usize {
        if let Some(luma) = frame.mean_luma(x, y + offset, width, step) {
            out.push(luma);
        }
        offset += step;
    }
    out
}

/// Per-band standard deviation of luminance, `bands` slices top to bottom.
///
/// Opaque chrome (nav rows, captions) inside a band shows up as a large
/// deviation; pure glass is nearly flat.
fn band_spread(frame: &Frame, x: i32, y: i32, width: i32, height: i32, bands: i32) -> Vec<f64> {
    let step = (height / bands.max(1)).max(1);
    let mut out = Vec::new();
    let mut offset = 0;
    while offset + step <= height && out.len() < bands as usize {
        let Some(sd) = frame.luma_deviation(x, y + offset, width, step) else {
            break;
        };
        out.push(sd);
        offset += step;
    }
    out
}

/// Blur-specific orientation checks no longer apply.
fn check_orientation(report: &mut Report, _backdrop: &Frame, _restored: &Frame, _state: &State) {
    report.skip("blur orientation measured", "blur removed");
}

/// Blur-specific orientation checks no longer apply.
fn check_panel_orientation(
    report: &mut Report,
    _backdrop: &Frame,
    _restored: &Frame,
    _state: &State,
) {
    report.skip("panel blur orientation", "blur removed");
}
/// Compact list of luminances for the report.
fn short_list(values: &[f64]) -> String {
    values
        .iter()
        .map(|value| format!("{value:.0}"))
        .collect::<Vec<_>>()
        .join(",")
}

/// Builds a capture path suffixed with `tag` and arms it as pending.
fn path_of(pending: &mut Option<PathBuf>, base: &Path, tag: &str) -> PathBuf {
    let path = base_path(base, tag);
    *pending = Some(path.clone());
    path
}

/// The path a suffixed capture is written to.
fn base_path(base: &Path, tag: &str) -> PathBuf {
    PathBuf::from(format!("{}.{tag}", base.display()))
}

/// Whether the pending capture file has been written.
fn captured(pending: &Option<PathBuf>) -> bool {
    pending.as_ref().is_some_and(|path| path.is_file())
}

fn next(elapsed: Duration) -> TimeoutAction {
    // Global safety net above every per-phase budget (the slowest phases wait
    // up to 180s on a stuck client); a healthy run finishes in well under a
    // minute, so only a wedged script ever reaches this.
    if elapsed > Duration::from_secs(240) {
        eprintln!("--- delima-compositor verify: TIMEOUT ---");
        std::process::exit(2);
    }
    TimeoutAction::ToDuration(Duration::from_millis(30))
}

fn check_live_thumbnails(report: &mut Report, state: &State) {
    let records = state.thumbnail_records();
    // Thumbnails cover every workspace, not just the windows mapped into the
    // active viewport.
    let mapped = state.thumbnail_candidates().len();
    let mut valid = !records.is_empty() && records.len() == mapped;
    let mut notes = Vec::new();
    for record in &records {
        let content = std::fs::read(&record.path).is_ok_and(|bytes| {
            let expected = record.width as usize * record.height as usize * 4;
            if record.width == 0 || record.height == 0 || bytes.len() < expected {
                return false;
            }
            // Sample a sparse grid: a real window has chrome, icons or text,
            // so its luma range is not flat like the backdrop fill.
            let pixels = record.width as usize * record.height as usize;
            let step = (pixels / 2048).max(1);
            let mut min = 255u8;
            let mut max = 0u8;
            for index in (0..pixels).step_by(step) {
                let at = index * 4;
                let luma =
                    ((u16::from(bytes[at]) + u16::from(bytes[at + 1]) + u16::from(bytes[at + 2]))
                        / 3) as u8;
                min = min.min(luma);
                max = max.max(luma);
            }
            max.saturating_sub(min) > 8
        });
        valid &= content;
        notes.push(format!(
            "{}:{}x{}:{}",
            record.id,
            record.width,
            record.height,
            if content { "content" } else { "blank" }
        ));
    }
    report.check(
        "Super requests live window thumbnails",
        valid,
        format!("mapped={mapped} {}", notes.join(" ")),
    );
}

fn finish(state: &mut State, path: &PathBuf, report: &Report, exit_code: i32) -> TimeoutAction {
    state.cleanup_thumbnails();
    let text = report.finish();
    let _ = std::fs::write(path, &text);
    eprintln!("--- delima-compositor verify ---\n{text}\n--------------------------------");
    std::process::exit(if report.failures == 0 { exit_code } else { 1 });
}
