//! Bare-metal DRM/KMS backend: real scanout, real input, real session.
//!
//! This backend owns the display. It opens the primary GPU through a `libseat`
//! session, scans out through `DrmCompositor` on every connected connector, and
//! reads input straight from `libinput`. All compositor behaviour — element
//! order, SSD, animations, IPC — comes from the same shared modules the
//! nested backend uses, so the desktop looks and behaves identically.
//!
//! Three invariants shape the code:
//!
//! - **Idle costs nothing.** A frame is rendered only when something is
//!   damaged, and only submitted when the previous submission's VBlank has been
//!   acknowledged. An undamaged monitor submits zero frames.
//! - **Nothing is hard-coded.** The GPU comes from `udev::primary_gpu`, and
//!   connectors come from the kernel, so `card0` vs `card1` and `HDMI-A-1` vs
//!   `DP-1` never matter.
//! - **Session changes are reversible.** A VT switch pauses the seat, which
//!   drops DRM master and suspends input; switching back restores modes, the
//!   cursor and a full redraw.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use smithay::backend::allocator::Buffer as AllocatorBuffer;
use smithay::backend::allocator::Fourcc;
use smithay::backend::allocator::gbm::{GbmAllocator, GbmBufferFlags, GbmDevice};
use smithay::backend::drm::compositor::{DrmCompositor, FrameFlags, PrimaryPlaneElement};
use smithay::backend::drm::exporter::gbm::GbmFramebufferExporter;
use smithay::backend::drm::gbm::GbmFramebuffer;
use smithay::backend::drm::{
    DrmDevice, DrmDeviceFd, DrmEvent, DrmEventMetadata, DrmEventTime, DrmNode, NodeType, VrrSupport,
};
use smithay::backend::egl::{EGLContext, EGLDisplay};
use smithay::backend::libinput::LibinputInputBackend;
use smithay::backend::renderer::element::Kind;
use smithay::backend::renderer::element::RenderElement;
use smithay::backend::renderer::element::UnderlyingStorage;
use smithay::backend::renderer::element::memory::{
    MemoryRenderBuffer, MemoryRenderBufferRenderElement,
};
use smithay::backend::renderer::element::surface::render_elements_from_surface_tree;
use smithay::backend::renderer::gles::GlesRenderer;
use smithay::backend::renderer::utils::CommitCounter;
use smithay::backend::session::libseat::LibSeatSession;
use smithay::backend::session::{Event as SessionEvent, Session};
use smithay::backend::udev::{UdevBackend, UdevEvent};
use smithay::input::pointer::{CursorIcon, CursorImageStatus};
use smithay::output::{Mode, Output, PhysicalProperties, Scale, Subpixel};
use smithay::reexports::calloop::{EventLoop, RegistrationToken};
use smithay::reexports::drm::Device as _;
use smithay::reexports::drm::DriverCapability;
use smithay::reexports::drm::control::atomic::AtomicModeReq;
use smithay::reexports::drm::control::{self, Device as ControlDevice, connector, crtc};
use smithay::reexports::drm::control::{AtomicCommitFlags, plane, property};
use smithay::reexports::wayland_protocols::wp::presentation_time::server::wp_presentation_feedback;
use smithay::reexports::wayland_server::Display;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{Clock, Monotonic};
use smithay::utils::{DeviceFd, Logical, Physical, Point, Rectangle, Size, Transform};
use smithay::wayland::dmabuf::get_dmabuf;
use smithay::wayland::presentation::Refresh;
use std::io::ErrorKind;
use xcursor::CursorTheme;

use smithay::wayland::socket::ListeningSocketSource;
use tracing::{debug, info, warn};

use crate::backend::{Backend, Resolved};
use crate::fps_overlay::PresentationMode;
use crate::kms_modes::{
    HardwareCapabilities, KmsMode, Layout, capabilities, mode_for_request, ordered_modes,
    pick_mode, refresh_hz,
};
use crate::monitors::{MonitorConfigFile, MonitorEntry, VrrPolicy};
use crate::scene::{BACKDROP, Scene};
use crate::state::{State, TouchReticleState};

/// Everything the DRM backend needs from the command line.
pub struct Config {
    /// Commands to spawn once the socket is bound.
    pub spawn: Vec<String>,
    /// Launch `delima-shell --layer-shell` alongside the compositor.
    pub with_shell: bool,
    /// Wallpaper image forwarded to `delima-shell`.
    pub wallpaper: Option<PathBuf>,
    /// Requested socket name.
    pub socket: Option<PathBuf>,
    /// Disable XWayland (`--no-xwayland`).
    pub no_xwayland: bool,
    /// Stop the compositor when a `--spawn` client terminates.
    pub exit_with_spawn: bool,
}

/// One connected output and everything that belongs to it.
struct OutputState {
    /// Wayland output global.
    output: Output,
    /// Connector this output drives.
    connector: connector::Handle,
    /// CRTC the connector is bound to.
    crtc: crtc::Handle,
    /// KMS compositor: swapchain, planes and damage tracker in one.
    compositor: DrmCompositor<
        GbmAllocator<DrmDeviceFd>,
        GbmFramebufferExporter<DrmDeviceFd>,
        (),
        DrmDeviceFd,
    >,
    /// The mode currently programmed.
    mode: Mode,
    /// A frame is in flight, waiting for its VBlank.
    submitted: bool,
    /// Whether the in-flight frame was queued through `DrmCompositor::queue_frame`
    /// and therefore needs `frame_submitted()` on VBlank. A raw async page flip
    /// bypasses that internal state and must never call it.
    frame_queued: bool,
    /// Lock-transition proof for the in-flight frame, present only when the
    /// frame was rendered with lock protection and submitted successfully.
    in_flight_lock: Option<LockFrameMetadata>,
    /// Scene or layout damage that requires a full frame.
    scene_dirty: bool,
    /// Cursor/reticle-only damage, which may ride along in a scene frame or
    /// submit on its own when the output is idle.
    cursor_dirty: bool,
    reticle_window: ReticleWindow,
    /// Reticle press state last committed to KMS.
    ///
    /// A press/release flip must never wait for the deferred hover window:
    /// users read a delayed click highlight as input lag.
    reticle_pressed: bool,
    cursor_only_pending: bool,
    /// Global position in the logical space.
    location: Point<i32, Logical>,
    /// Connector name, for logs and layout keys.
    name: String,
    /// Whether the output is enabled (a saved `enabled = 0` keeps it dark).
    enabled: bool,
    /// Wayland global registered for this output, removed on unplug.
    global: smithay::reexports::wayland_server::backend::GlobalId,
    /// VRR capability of this output, probed once.
    vrr_support: VrrSupport,
    /// VRR policy from `monitors.conf`.
    vrr_policy: VrrPolicy,
    /// Set when `use_vrr` was rejected; avoids retrying every frame.
    vrr_failed: bool,
    /// Cached primary-plane property handles for async page flips.
    primary_props: PrimaryPlaneProps,
    /// Set when the driver/connector rejected async page flips for this
    /// session, so the fallback never spams errors.
    async_flip_rejected: bool,
    /// The framebuffer handed to the in-flight async page flip; destroyed when
    /// the VBlank retires the frame.
    async_flip_fb: Option<GbmFramebuffer>,
    /// Presentation feedback for the frame currently in flight.
    pending_presentation: Option<smithay::desktop::utils::OutputPresentationFeedback>,
    /// Whether the in-flight frame used an async page flip (no Vsync flag).
    pending_tearing: bool,
    /// Last VBlank sequence number, for the monotonic fallback path.
    vblank_seq: u64,
    /// Whether the last rendered fullscreen frame engaged direct scanout, for
    /// once-per-transition diagnostics.
    last_direct_scanout: bool,
    /// Last logged reason direct scanout was unavailable during fullscreen.
    last_scanout_block_reason: Option<&'static str>,
    /// Cursor plane element identity/location last committed to KMS.
    ///
    /// An async tearing page flip bypasses `DrmCompositor`'s plane commit, so
    /// it may only run when the cursor plane is unchanged; a stationary visible
    /// cursor must not disable async flips, while a cursor move or image change
    /// must go through the normal atomic commit to update the cursor plane.
    last_cursor_signature: Option<CursorSignature>,
}

/// Identity and placement of one cursor-plane render element.
#[derive(Clone, Debug, PartialEq)]
struct CursorSignature {
    id: smithay::backend::renderer::element::Id,
    commit: CommitCounter,
    geometry: Rectangle<i32, Physical>,
    /// Effective cursor image/hotspot that produced this element, used to
    /// decide whether a cursor-only move can reposition the existing plane
    /// bitmap with `move_cursor` instead of re-rendering a frame.
    plane: CursorPlaneSignature,
}

impl CursorSignature {
    fn of<E: RenderElement<GlesRenderer>>(element: &E, plane: CursorPlaneSignature) -> Self {
        Self {
            id: element.id().clone(),
            commit: element.current_commit(),
            geometry: element.geometry(1.0.into()),
            plane,
        }
    }
}

/// What bitmap/status is currently uploaded to the cursor plane, independent
/// of where the pointer sits.
#[derive(Clone, Debug)]
struct CursorPlaneSignature {
    /// Client/system cursor status, or `None` while a compositor reticle
    /// replaces it. `cursor_elements()` ignores `cursor_status()` whenever a
    /// reticle is active, so the status must not invalidate that plane either.
    status: Option<CursorImageStatus>,
    reticle: Option<TouchReticleState>,
    scale: f64,
    hotspot: Point<f64, Logical>,
}

impl PartialEq for CursorPlaneSignature {
    fn eq(&self, other: &Self) -> bool {
        self.reticle == other.reticle
            && self.scale == other.scale
            && self.hotspot == other.hotspot
            && (self.reticle.is_some() || self.status == other.status)
    }
}

/// Effective cursor plane signature for the current compositor state, or
/// `None` when the cursor is hidden (no plane element is programmed).
fn cursor_plane_signature(
    state: &State,
    cache: &mut CursorCache,
    scale: f64,
) -> Option<CursorPlaneSignature> {
    if let Some(reticle) = state.keymapper_touch_reticle() {
        let bitmap = cache.reticle_bitmap(reticle.pressed, reticle.accent_rgb, scale);
        return Some(CursorPlaneSignature {
            // The reticle fully replaces the cursor bitmap; `cursor_status()`
            // is deliberately absent from the equality key.
            status: None,
            reticle: Some(reticle),
            scale,
            hotspot: bitmap.hotspot,
        });
    }
    match state.render_cursor_status().as_ref() {
        CursorImageStatus::Hidden => None,
        CursorImageStatus::Named(icon) => {
            let bitmap = cache.bitmap(*icon, scale);
            Some(CursorPlaneSignature {
                status: Some(CursorImageStatus::Named(*icon)),
                reticle: None,
                scale,
                hotspot: bitmap.hotspot,
            })
        }
        CursorImageStatus::Surface(surface) => {
            let has_buffer = smithay::backend::renderer::utils::with_renderer_surface_state(
                surface,
                |state| state.buffer().is_some(),
            )
            .unwrap_or(false);
            if has_buffer {
                Some(CursorPlaneSignature {
                    status: Some(CursorImageStatus::Surface(surface.clone())),
                    reticle: None,
                    scale,
                    hotspot: cursor_surface_hotspot(surface),
                })
            } else {
                // `cursor_elements` keeps a visible arrow until the surface
                // has pixels; mirror that effective bitmap here.
                let bitmap = cache.bitmap(CursorIcon::Default, scale);
                Some(CursorPlaneSignature {
                    status: Some(CursorImageStatus::Named(CursorIcon::Default)),
                    reticle: None,
                    scale,
                    hotspot: bitmap.hotspot,
                })
            }
        }
    }
}

/// Primary-plane KMS property handles needed to issue an async page flip
/// without going through `DrmCompositor`.
#[derive(Default, Debug, Clone)]
struct PrimaryPlaneProps {
    crtc_id: Option<property::Handle>,
    fb_id: Option<property::Handle>,
    src_x: Option<property::Handle>,
    src_y: Option<property::Handle>,
    src_w: Option<property::Handle>,
    src_h: Option<property::Handle>,
    crtc_x: Option<property::Handle>,
    crtc_y: Option<property::Handle>,
    crtc_w: Option<property::Handle>,
    crtc_h: Option<property::Handle>,
    rotation: Option<property::Handle>,
    alpha: Option<property::Handle>,
    in_fence_fd: Option<property::Handle>,
}

impl PrimaryPlaneProps {
    /// Reads the property handles of `plane` from the DRM device.
    fn probe(device: &DrmDeviceFd, plane: plane::Handle) -> Self {
        let mut props = Self::default();
        let Ok(set) = device.get_properties(plane) else {
            return props;
        };
        for (handle, _value) in &set {
            let Ok(info) = device.get_property(*handle) else {
                continue;
            };
            let name = info.name().to_string_lossy();
            match name.as_ref() {
                "CRTC_ID" => props.crtc_id = Some(*handle),
                "FB_ID" => props.fb_id = Some(*handle),
                "SRC_X" => props.src_x = Some(*handle),
                "SRC_Y" => props.src_y = Some(*handle),
                "SRC_W" => props.src_w = Some(*handle),
                "SRC_H" => props.src_h = Some(*handle),
                "CRTC_X" => props.crtc_x = Some(*handle),
                "CRTC_Y" => props.crtc_y = Some(*handle),
                "CRTC_W" => props.crtc_w = Some(*handle),
                "CRTC_H" => props.crtc_h = Some(*handle),
                "rotation" => props.rotation = Some(*handle),
                "alpha" => props.alpha = Some(*handle),
                "IN_FENCE_FD" => props.in_fence_fd = Some(*handle),
                _ => {}
            }
        }
        props
    }

    /// Whether every mandatory primary-plane property was found.
    fn is_complete(&self) -> bool {
        self.crtc_id.is_some()
            && self.fb_id.is_some()
            && self.src_x.is_some()
            && self.src_y.is_some()
            && self.src_w.is_some()
            && self.src_h.is_some()
            && self.crtc_x.is_some()
            && self.crtc_y.is_some()
            && self.crtc_w.is_some()
            && self.crtc_h.is_some()
    }
}

/// How the in-flight frame reached KMS.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FrameSubmissionKind {
    /// Queued through `DrmCompositor::queue_frame`.
    Queued,
    /// Submitted directly as an async page flip.
    AsyncFlip,
}

/// Lock proof attached to a successfully submitted frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LockFrameMetadata {
    /// Pending-output transition the frame was rendered for.
    transition: u64,
    /// Submission path that must be the one retiring on VBlank.
    submission: FrameSubmissionKind,
}

/// Metadata for a protected submission, or `None` for an unprotected one.
fn submitted_lock_frame(
    transition: Option<u64>,
    submission: FrameSubmissionKind,
) -> Option<LockFrameMetadata> {
    transition.map(|transition| LockFrameMetadata {
        transition,
        submission,
    })
}

/// Returns the lock transition a retiring frame confirms, or `None` when the
/// frame was unprotected, stale, mismatched with its submission path, or did
/// not retire successfully.
fn retiring_lock_transition(
    metadata: Option<LockFrameMetadata>,
    retired_submission: Option<FrameSubmissionKind>,
    pending_transition: Option<u64>,
) -> Option<u64> {
    let metadata = metadata?;
    let retired = retired_submission?;
    if metadata.submission != retired {
        return None;
    }
    let pending = pending_transition?;
    (metadata.transition == pending).then_some(pending)
}

impl OutputState {
    fn size(&self) -> Size<i32, Physical> {
        self.mode.size
    }

    /// Drops the in-flight frame bookkeeping after the hardware state was
    /// reset or the frame can no longer retire.
    fn cancel_in_flight_frame(&mut self) {
        self.submitted = false;
        self.frame_queued = false;
        self.reticle_window = ReticleWindow::default();
        self.cursor_only_pending = false;
        self.in_flight_lock = None;
        self.async_flip_fb = None;
        self.pending_presentation = None;
        self.pending_tearing = false;
    }
}

/// One enabled output as a screenshot can see it.
#[derive(Debug, Clone, Copy)]
struct ScreenshotOutput {
    /// Global logical origin.
    location: Point<i32, Logical>,
    /// Physical mode size; what the capture renders at.
    size: Size<i32, Physical>,
    /// Fractional output scale, for the logical extent of the hit test.
    scale: f64,
}

/// Picks the output a screenshot captures: the one under the pointer, else the
/// first by position.
///
/// The pointer lives in global *logical* coordinates while a mode is reported
/// in physical pixels, so the hit test converts each output's size with its own
/// scale. Comparing a fractional panel's physical width against a logical
/// pointer accepted clicks well past the right edge and captured the wrong
/// monitor.
fn screenshot_output(
    pointer: Point<f64, Logical>,
    candidates: &[ScreenshotOutput],
) -> Option<(Point<i32, Logical>, Size<i32, Physical>)> {
    if candidates.is_empty() {
        return None;
    }
    let mut sorted = candidates.to_vec();
    sorted.sort_by_key(|candidate| (candidate.location.x, candidate.location.y));
    sorted
        .iter()
        .find(|candidate| {
            let (logical_w, logical_h) =
                crate::monitors::logical_size(candidate.size.w, candidate.size.h, candidate.scale);
            pointer.x >= f64::from(candidate.location.x)
                && pointer.y >= f64::from(candidate.location.y)
                && pointer.x < f64::from(candidate.location.x + logical_w)
                && pointer.y < f64::from(candidate.location.y + logical_h)
        })
        .or_else(|| sorted.first())
        .map(|candidate| (candidate.location, candidate.size))
}

/// Opt-in lightweight frame-pipeline diagnostics, enabled by setting
/// Optional one-line-per-second performance summary, enabled with
/// `DELIMA_PERF_LOG=<path>`. When the variable is unset this is `None` and the
/// hot paths only pay one branch; no timers, allocations or formatting run.
///
/// The summary includes the shared capture pipeline counters:
/// `shared_capture_renders` / `shared_capture_reuses` (scene renders reused by
/// compatible consumers), `capture_consumer_deliveries` / `capture_consumer_skips`
/// (fan-out and backpressure), `shared_capture_readbacks` and `readback_bytes`
/// (zero for pure DMA-BUF deliveries), `ext_dmabuf_frames` (ready DMA-BUF
/// frames), `deferred_fences` / `blocking_fences`, and `capture_ms` /
/// `max_capture_ms` for the offscreen capture service span.
struct PerfLog {
    path: PathBuf,
    interval_start: Instant,
    frames_queued: u64,
    cursor_only: u64,
    scene_behind_cursor: u64,
    reticle_merged: u64,
    keymap_visible: u64,
    scanout_eligible: u64,
    max_render: Duration,
    move_cursor_ok: u64,
    move_cursor_err: u64,
    cursor_fallback_frames: u64,
    vblanks: u64,
    max_vblank_ms: f64,
    last_vblank: Option<Instant>,
    last_move_cursor_err: String,
    /// Total time spent in offscreen capture/readback this interval.
    capture_total: Duration,
    /// Longest single capture/readback stall this interval.
    max_capture: Duration,
    /// GPU-to-CPU bytes read back this interval.
    readback_bytes: u64,
    /// `ext_image_copy_capture` frames rendered directly into client DMA-BUFs.
    ext_dmabuf_frames: u64,
    deferred_fences: u64,
    blocking_fences: u64,
    /// Shared capture scene render passes (one per compatible key/change).
    shared_capture_renders: u64,
    /// Consumer requests served by reusing an existing shared render.
    shared_capture_reuses: u64,
    /// Capture frames delivered to consumers.
    capture_consumer_deliveries: u64,
    /// Capture frames skipped/dropped for slow or paced consumers.
    capture_consumer_skips: u64,
    /// Shared GPU-to-CPU capture readbacks submitted.
    shared_capture_readbacks: u64,
    /// `FramedWindowElement` offscreen bakes (scene cache misses).
    offscreen_window_frames: u64,
    /// Elements Smithay assigned to overlay planes on queued frames.
    overlay_planes_used: u64,
    /// Synthetic `wl_touch` down/up events delivered this interval.
    touch_down_up: u64,
    /// Synthetic `wl_touch.motion` events delivered this interval.
    touch_motion_sent: u64,
    /// Motion reports collapsed by the per-slot coalescer this interval.
    touch_motion_coalesced: u64,
    physical_touch_events: u64,
    max_physical_age_ms: u32,
    max_mapped_age_ms: u32,
    /// Longest single `Kms::tick()` this interval.
    max_tick: Duration,
}

impl PerfLog {
    fn from_env() -> Option<Self> {
        let path = std::env::var_os("DELIMA_PERF_LOG")?;
        if path.is_empty() {
            return None;
        }
        Some(Self {
            path: PathBuf::from(path),
            interval_start: Instant::now(),
            frames_queued: 0,
            cursor_only: 0,
            scene_behind_cursor: 0,
            reticle_merged: 0,
            keymap_visible: 0,
            scanout_eligible: 0,
            max_render: Duration::ZERO,
            move_cursor_ok: 0,
            move_cursor_err: 0,
            cursor_fallback_frames: 0,
            vblanks: 0,
            max_vblank_ms: 0.0,
            last_vblank: None,
            last_move_cursor_err: String::new(),
            capture_total: Duration::ZERO,
            max_capture: Duration::ZERO,
            readback_bytes: 0,
            ext_dmabuf_frames: 0,
            deferred_fences: 0,
            blocking_fences: 0,
            shared_capture_renders: 0,
            shared_capture_reuses: 0,
            capture_consumer_deliveries: 0,
            capture_consumer_skips: 0,
            shared_capture_readbacks: 0,
            offscreen_window_frames: 0,
            overlay_planes_used: 0,
            touch_down_up: 0,
            touch_motion_sent: 0,
            touch_motion_coalesced: 0,
            physical_touch_events: 0,
            max_physical_age_ms: 0,
            max_mapped_age_ms: 0,
            max_tick: Duration::ZERO,
        })
    }

    /// Records one capture/screencopy service span.
    fn record_capture(&mut self, elapsed: Duration) {
        self.capture_total = self.capture_total.saturating_add(elapsed);
        self.max_capture = self.max_capture.max(elapsed);
    }

    fn record_vblank(&mut self, now: Instant) {
        self.vblanks += 1;
        if let Some(last) = self.last_vblank {
            let elapsed_ms = now.saturating_duration_since(last).as_secs_f64() * 1000.0;
            if elapsed_ms > self.max_vblank_ms {
                self.max_vblank_ms = elapsed_ms;
            }
        }
        self.last_vblank = Some(now);
    }

    fn record_move_cursor_error(&mut self, error: &std::io::Error) {
        self.move_cursor_err += 1;
        self.last_move_cursor_err = error
            .to_string()
            .chars()
            .map(|c| if c.is_whitespace() { '_' } else { c })
            .collect();
    }

    fn flush_if_due(&mut self, direct_scanout: bool) {
        let now = Instant::now();
        if now.saturating_duration_since(self.interval_start) < Duration::from_secs(1) {
            return;
        }
        self.interval_start = now;
        let line = format!(
            "direct_scanout={} frames_queued={} move_cursor_ok={} move_cursor_err={} cursor_fallback_frames={} vblanks={} max_vblank_ms={:.2} last_move_cursor_err={} cursor_only={} scene_behind_cursor={} reticle_merged={} keymap_visible={} scanout_eligible={} max_render_ms={:.2} capture_ms={:.2} max_capture_ms={:.2} readback_bytes={} offscreen_window_frames={} overlay_planes_used={} ext_dmabuf_frames={} deferred_fences={} blocking_fences={} shared_capture_renders={} shared_capture_reuses={} capture_consumer_deliveries={} capture_consumer_skips={} shared_capture_readbacks={} touch_down_up={} touch_motion_sent={} touch_motion_coalesced={} physical_touch_events={} max_physical_age_ms={} max_mapped_age_ms={} max_tick_ms={:.2}\n",
            direct_scanout,
            self.frames_queued,
            self.move_cursor_ok,
            self.move_cursor_err,
            self.cursor_fallback_frames,
            self.vblanks,
            self.max_vblank_ms,
            self.last_move_cursor_err,
            self.cursor_only,
            self.scene_behind_cursor,
            self.reticle_merged,
            self.keymap_visible,
            self.scanout_eligible,
            self.max_render.as_secs_f64() * 1000.0,
            self.capture_total.as_secs_f64() * 1000.0,
            self.max_capture.as_secs_f64() * 1000.0,
            self.readback_bytes,
            self.offscreen_window_frames,
            self.overlay_planes_used,
            self.ext_dmabuf_frames,
            self.deferred_fences,
            self.blocking_fences,
            self.shared_capture_renders,
            self.shared_capture_reuses,
            self.capture_consumer_deliveries,
            self.capture_consumer_skips,
            self.shared_capture_readbacks,
            self.touch_down_up,
            self.touch_motion_sent,
            self.touch_motion_coalesced,
            self.physical_touch_events,
            self.max_physical_age_ms,
            self.max_mapped_age_ms,
            self.max_tick.as_secs_f64() * 1000.0,
        );
        use std::io::Write as _;
        match std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
        {
            Ok(mut file) => {
                let _ = file.write_all(line.as_bytes());
            }
            Err(error) => warn!(%error, path = %self.path.display(), "perf log append failed"),
        }
        self.frames_queued = 0;
        self.cursor_only = 0;
        self.scene_behind_cursor = 0;
        self.reticle_merged = 0;
        self.keymap_visible = 0;
        self.scanout_eligible = 0;
        self.max_render = Duration::ZERO;
        self.move_cursor_ok = 0;
        self.move_cursor_err = 0;
        self.cursor_fallback_frames = 0;
        self.vblanks = 0;
        self.max_vblank_ms = 0.0;
        self.capture_total = Duration::ZERO;
        self.max_capture = Duration::ZERO;
        self.readback_bytes = 0;
        self.ext_dmabuf_frames = 0;
        self.deferred_fences = 0;
        self.blocking_fences = 0;
        self.shared_capture_renders = 0;
        self.shared_capture_reuses = 0;
        self.capture_consumer_deliveries = 0;
        self.capture_consumer_skips = 0;
        self.shared_capture_readbacks = 0;
        self.offscreen_window_frames = 0;
        self.overlay_planes_used = 0;
        self.touch_down_up = 0;
        self.touch_motion_sent = 0;
        self.touch_motion_coalesced = 0;
        self.physical_touch_events = 0;
        self.max_physical_age_ms = 0;
        self.max_mapped_age_ms = 0;
        self.max_tick = Duration::ZERO;
    }
}

/// The bare-metal backend's live state.
struct Kms {
    /// Seat that owns the DRM and input devices.
    session: LibSeatSession,
    /// DRM device node the compositor scans out on.
    node: DrmNode,
    /// Render node path, reported in the dmabuf feedback.
    render_node: PathBuf,
    /// Render-node DRM fd backing `linux-drm-syncobj-v1` imports, when the
    /// node could be opened.
    render_device_fd: Option<DrmDeviceFd>,
    /// DRM device, kept for connector discovery and mode setting.
    device: DrmDevice,
    /// GBM device the swapchains allocate from.
    gbm: GbmDevice<DrmDeviceFd>,
    /// EGL display bound to the GBM device.
    #[allow(dead_code)]
    egl_display: EGLDisplay,
    /// GLES renderer shared by every output.
    renderer: GlesRenderer,
    /// Outputs keyed by connector name.
    outputs: HashMap<String, OutputState>,
    /// Layout of connected outputs.
    layout: Layout,
    /// `monitors.conf` as loaded at startup and updated by `ApplyMonitor`.
    monitors: MonitorConfigFile,
    /// Shared scene state.
    scene: Scene,
    /// `libinput` context, kept next to the event source it feeds.
    ///
    /// The event source owns the devices, but the *seat* owns their lifetime:
    /// a pause must `suspend()` the context or the kernel closes every fd
    /// underneath a live handle, and an activation must `resume()` it or the
    /// keyboard and pointer stay dead after a VT round trip.
    libinput: Option<smithay::reexports::input::Libinput>,
    /// Named cursor bitmaps and theme images, cached per `(icon, scale)`.
    cursor_cache: CursorCache,
    /// Shell IPC listener, kept alive by the backend.
    ///
    /// The listener is not a source of frames, but dropping it would unlink the
    /// socket and leave `delima-shell` connected to nothing; it must outlive
    /// every event loop iteration, so it lives here instead of in `run`.
    ipc_server: Option<crate::ipc::Server>,
    /// Loop handle, used to arm the animation wakeup.
    loop_handle: Option<smithay::reexports::calloop::LoopHandle<'static, State>>,
    /// Whether the animation wakeup timer is already armed.
    anim_wakeup_armed: std::rc::Rc<std::cell::Cell<bool>>,
    /// Whether a failed frame queue already armed a short retry timer.
    frame_retry_armed: std::rc::Rc<std::cell::Cell<bool>>,
    /// Whether a buffered touch-motion flush already armed its timer.
    touch_motion_wakeup_armed: std::rc::Rc<std::cell::Cell<bool>>,
    /// Whether the session is paused (VT switched away).
    paused: bool,
    /// Hardware capability summary for logs and frame flags.
    capabilities: HardwareCapabilities,
    /// Whether the driver advertises atomic async page flips.
    atomic_async_flip: bool,
    /// Whether a shutdown was requested by a signal or shortcut.
    exit_requested: bool,
    /// `libinput` event source token.
    input_token: Option<RegistrationToken>,
    /// udev monitor token.
    udev_token: Option<RegistrationToken>,
    /// Signal source token.
    signal_token: Option<RegistrationToken>,
    /// Session notifier token.
    session_token: Option<RegistrationToken>,
    /// DRM notifier token.
    drm_token: Option<RegistrationToken>,
    /// Seat notifier; its event source is what turns seat callbacks into
    /// `SessionEvent`s, so it must live as long as the session.
    session_notifier: Option<smithay::backend::session::libseat::LibSeatSessionNotifier>,
    /// DRM notifier, kept for the device's VBlank event source.
    drm_notifier: Option<smithay::backend::drm::DrmDeviceNotifier>,
    /// Seat events, delivered from the seat's own thread.
    session_rx: Option<smithay::reexports::calloop::channel::Channel<SessionEvent>>,
    /// DRM events, delivered from the kernel's page-flip thread.
    drm_rx:
        Option<smithay::reexports::calloop::channel::Channel<(DrmEvent, Option<DrmEventMetadata>)>>,
    /// udev events, delivered from the monitor thread.
    udev_rx: Option<smithay::reexports::calloop::channel::Channel<UdevEvent>>,
    /// Virtual terminal a shortcut asked for, applied between frames.
    pending_vt: Option<i32>,
    /// Last lock generation seen; a change forces every output to repaint its
    /// full area with fresh swapchain damage history.
    lock_generation: u64,
    /// Optional opt-in perf summary logger.
    perf: Option<PerfLog>,
    /// Rate-limits `move_cursor` rejection warnings to once per second.
    last_cursor_move_warn: Option<Instant>,
}

/// Runs the compositor on bare metal.
///
/// Returns an error rather than panicking when there is no seat, no GPU or no
/// connected connector, so a scripted run can report why it could not start.
pub fn run(config: Config, resolved: Resolved) -> Result<(), Box<dyn std::error::Error>> {
    debug_assert_eq!(resolved.backend, Backend::Drm);

    let mut display: Display<State> = Display::new()?;
    let mut event_loop: EventLoop<State> = EventLoop::try_new()?;
    let mut kms = Kms::new()?;
    kms.loop_handle = Some(event_loop.handle().clone());

    // Every connected connector is brought up before any client connects, so a
    // saved `monitors.conf` entry is applied at startup instead of waiting for
    // a hotplug. `add_output` skips connectors saved as `enabled = 0`.
    let connectors = kms.enumerate_connectors()?;
    if connectors.is_empty() {
        return Err("no connected DRM connector with a usable mode".into());
    }
    for handle in connectors {
        kms.add_output(handle, &display.handle())?;
    }
    let primary = kms
        .outputs
        .values()
        .next()
        .map(|output| output.output.clone())
        .ok_or("no enabled DRM connector with a usable mode")?;

    let mut state = State::new(&display.handle(), primary);
    // Touch counters are only maintained while the perf log is enabled; the
    // coalescer itself always runs because it is what keeps input responsive.
    state.set_input_diagnostics(kms.perf.is_some());
    // Explicit sync is backed by the DRM render node (falling back to the KMS
    // device fd on the same device); a node without syncobj eventfd leaves the
    // global absent instead of failing the session.
    let sync_device = kms
        .render_device_fd
        .clone()
        .unwrap_or_else(|| kms.device.device_fd().clone());
    state.enable_explicit_sync(&sync_device);
    for output_state in kms.outputs.values() {
        state
            .space_mut()
            .map_output(&output_state.output, output_state.location);
    }
    let _ = state.output_manager_state();
    // `State::new` starts with the nested backend's 1920x1080 default, which
    // on a 1366x768 panel would leave the camera and the work area wider than
    // the screen: maximized and snapped windows then extend past the right
    // edge and the workspace strip pans by the wrong amount.
    let placements = kms.layout.placements();
    let (ring_width, ring_height) = crate::kms_modes::largest_output(&placements);
    info!(
        width = ring_width,
        height = ring_height,
        outputs = kms.outputs.len(),
        "syncing work area and workspace strip to the DRM layout"
    );
    state.reconcile_output_work_area(ring_width.max(1), ring_height.max(1));
    // The primary's mode was fixed by `add_output`; park the initial cursor
    // at its center so the login screen starts mid-screen.
    state.recenter_initial_pointer();

    // dmabuf must be advertised with the real render node and the modifiers the
    // hardware negotiated, or clients send buffers the GPU cannot scan out.
    kms.advertise_dmabuf(&mut state);
    // The snapshot is published after dmabuf so the capability record reports
    // what clients were actually told.
    kms.publish_monitors(&mut state);

    let socket = match config.socket.as_ref().and_then(|path| path.to_str()) {
        Some(name) => ListeningSocketSource::with_name(name)?,
        None => ListeningSocketSource::new_auto()?,
    };
    let socket_name = socket.socket_name().to_string_lossy().into_owned();
    // SAFETY: single-threaded; only read later by this process.
    unsafe {
        std::env::set_var("DELIMA_WAYLAND_DISPLAY", &socket_name);
    }
    info!(socket = %socket_name, "Wayland socket bound");

    event_loop
        .handle()
        .insert_source(socket, |stream, _, state: &mut State| {
            // Same non-blocking rationale as the nested backend: a client that stops
            // reading must never stall the compositor inside `writev`.
            if let Err(error) = stream.set_nonblocking(true) {
                warn!(%error, "cannot make the client socket non-blocking");
                return;
            }
            if let Err(error) = state
                .display_handle()
                .insert_client(stream, Arc::new(crate::state::ClientState::default()))
            {
                warn!(%error, "failed to accept client");
            }
        })?;

    // The IPC seam and the clipboard bridge are backend-independent.
    state.install_clipboard_loop(event_loop.handle().clone());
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
    // Kept on `Kms`, never in this scope: the listener must outlive the loop
    // body, and `tick` is the only place that may accept and broadcast.
    kms.ipc_server = ipc_server;
    if let Some(server) = kms.ipc_server.as_ref()
        && let Ok(fd) = server.try_clone_fd()
    {
        let _ = event_loop.handle().insert_source(
            smithay::reexports::calloop::generic::Generic::new(
                fd,
                smithay::reexports::calloop::Interest::READ,
                smithay::reexports::calloop::Mode::Level,
            ),
            |_, _, _state: &mut State| Ok(smithay::reexports::calloop::PostAction::Continue),
        );
    }
    let capture_path = crate::capture_stream::default_socket_path();
    match state.bind_capture_stream(&capture_path) {
        Ok(()) => {
            info!(path = %capture_path.display(), "capture stream socket bound");
            if let Some(fd) = state.capture_stream_fd() {
                match event_loop.handle().insert_source(
                    smithay::reexports::calloop::generic::Generic::new(
                        fd,
                        smithay::reexports::calloop::Interest::READ,
                        smithay::reexports::calloop::Mode::Level,
                    ),
                    |_, _, state: &mut State| {
                        state.capture_stream.note_listener_readable();
                        Ok(smithay::reexports::calloop::PostAction::Continue)
                    },
                ) {
                    Ok(_) => state.capture_stream.drive_accept_from_watch(),
                    Err(error) => {
                        warn!(%error, "failed to register capture stream listener");
                    }
                }
            }
        }
        Err(error) => {
            warn!(%error, path = %capture_path.display(), "failed to bind capture stream socket")
        }
    }

    let display_fd = display
        .backend()
        .poll_fd()
        .try_clone_to_owned()
        .map_err(|error| format!("failed to duplicate the Wayland poll fd: {error}"))?;
    event_loop.handle().insert_source(
        smithay::reexports::calloop::generic::Generic::new(
            display_fd,
            smithay::reexports::calloop::Interest::READ,
            smithay::reexports::calloop::Mode::Level,
        ),
        |_, _, _state: &mut State| Ok(smithay::reexports::calloop::PostAction::Continue),
    )?;

    kms.setup_libinput(&event_loop)?;
    kms.setup_udev(&event_loop)?;
    kms.setup_signals(&event_loop)?;
    kms.setup_session_notifier(&event_loop)?;
    kms.setup_drm_notifier(&event_loop)?;

    info!(
        node = %kms.node.dev_path().map(|path| path.display().to_string()).unwrap_or_default(),
        render_node = %kms.render_node.display(),
        outputs = kms.outputs.len(),
        "bare-metal compositor started"
    );
    crate::xwayland::init(
        &mut state,
        event_loop.handle(),
        config.no_xwayland,
        &socket_name,
    );
    crate::process::publish_activation_environment(&socket_name, None);

    let loop_signal = event_loop.get_signal();
    if config.with_shell {
        crate::process::launch_shell(&socket_name, config.wallpaper.as_deref());
        crate::process::launch_polkit_agent(&socket_name);
    }
    for command in &config.spawn {
        crate::process::spawn_with_exit(
            command,
            &socket_name,
            config.exit_with_spawn.then(|| loop_signal.clone()),
        );
    }

    let start = Instant::now();
    let mut last_frame = Instant::now();
    // Captured before `run` borrows the loop: `stop` is the only supported
    // way out of `EventLoop::run`, and it lets the `Drop` impls for the DRM
    // device, the seat and libinput run. `std::process::exit` skipped all of
    // them, leaving the text VT in the graphics mode the compositor set.
    event_loop.run(None, &mut state, |state| {
        kms.tick(state, &mut display, start, &mut last_frame);
        if kms.exit_requested || state.exit_requested() {
            info!("exit requested; stopping the event loop to restore the text VT");
            loop_signal.stop();
        }
    })?;

    info!("event loop stopped; releasing the session");
    state.cleanup_capture_stream();
    kms.shutdown();
    // Explicit so the `Drop` order is visible: the seat (and with it DRM
    // master and the input devices) is released before `run` returns.
    drop(kms);
    Ok(())
}

impl Kms {
    /// Opens the session, the primary GPU and the renderer.
    fn new() -> Result<Self, Box<dyn std::error::Error>> {
        let (mut session, notifier) = LibSeatSession::new()?;
        let seat = session.seat();
        info!(seat = %seat, "libseat session opened");

        // `udev::primary_gpu` honours the boot_vga flag and falls back across
        // valid DRM cards, so this never assumes `card0`.
        let card_path = smithay::backend::udev::primary_gpu(&seat)?
            .ok_or("no primary DRM GPU found for this seat")?;
        let node = DrmNode::from_path(&card_path)?;
        let render_node = node
            .dev_path_with_type(NodeType::Render)
            .ok_or("primary GPU has no render node")?;
        info!(card = %card_path.display(), render_node = %render_node.display(), "primary GPU selected");
        // The syncobj protocol imports client timelines on the render node; if
        // it cannot be opened the KMS device fd (same DRM device) is used.
        let render_device_fd = session
            .open(
                &render_node,
                smithay::reexports::rustix::fs::OFlags::RDWR
                    | smithay::reexports::rustix::fs::OFlags::CLOEXEC,
            )
            .ok()
            .map(|fd| DrmDeviceFd::new(DeviceFd::from(fd)));

        let fd = session.open(
            &card_path,
            smithay::reexports::rustix::fs::OFlags::RDWR
                | smithay::reexports::rustix::fs::OFlags::CLOEXEC,
        )?;
        let (device, drm_notifier) = DrmDevice::new(DrmDeviceFd::new(DeviceFd::from(fd)), false)?;
        let gbm = GbmDevice::new(device.device_fd().clone())?;
        let egl_display = unsafe { EGLDisplay::new(gbm.clone())? };
        let context = EGLContext::new(&egl_display)?;
        let mut renderer = unsafe { GlesRenderer::new(context)? };

        {
            use smithay::backend::egl::EGLDevice;
            match EGLDevice::device_for_display(renderer.egl_context().display()) {
                Ok(device) => {
                    let software = device.is_software();
                    info!(
                        software,
                        render_node = ?device.render_device_path().ok(),
                        "EGL device"
                    );
                    if software {
                        warn!("renderer is software-backed; expect low frame rates");
                    }
                }
                Err(error) => warn!(%error, "EGL device query failed"),
            }
        }

        let connectors = enumerate_connector_names(&device);
        info!(connectors = ?connectors, "DRM device opened");

        let caps = probe_capabilities(&device);
        let atomic_async_flip = device
            .get_driver_capability(DriverCapability::AtomicASyncPageFlip)
            .map(|value| value != 0)
            .unwrap_or(false);
        info!(
            hardware = %caps.summary(),
            atomic_async_flip,
            "KMS capabilities"
        );

        let scene = Scene::new(&mut renderer);

        Ok(Self {
            session,
            node,
            render_node,
            render_device_fd,
            device,
            gbm,
            egl_display,
            renderer,
            outputs: HashMap::new(),
            layout: Layout::default(),
            monitors: MonitorConfigFile::load(&crate::monitors::default_config_path()),
            scene,
            libinput: None,
            cursor_cache: CursorCache::default(),
            ipc_server: None,
            loop_handle: None,
            anim_wakeup_armed: std::rc::Rc::new(std::cell::Cell::new(false)),
            frame_retry_armed: std::rc::Rc::new(std::cell::Cell::new(false)),
            touch_motion_wakeup_armed: std::rc::Rc::new(std::cell::Cell::new(false)),
            paused: false,
            capabilities: caps,
            atomic_async_flip,
            exit_requested: false,
            input_token: None,
            udev_token: None,
            signal_token: None,
            session_token: None,
            drm_token: None,
            session_notifier: Some(notifier),
            drm_notifier: Some(drm_notifier),
            session_rx: None,
            drm_rx: None,
            udev_rx: None,
            pending_vt: None,
            lock_generation: 0,
            perf: PerfLog::from_env(),
            last_cursor_move_warn: None,
        })
    }

    /// Connectors that report a connected display with at least one mode.
    fn enumerate_connectors(&self) -> Result<Vec<connector::Handle>, Box<dyn std::error::Error>> {
        let resources = self.device.resource_handles()?;
        let mut connected = Vec::new();
        for handle in resources.connectors() {
            let Ok(info) = self.device.get_connector(*handle, false) else {
                continue;
            };
            if info.state() == connector::State::Connected && !info.modes().is_empty() {
                connected.push(*handle);
            }
        }
        Ok(connected)
    }

    /// Creates an output, its KMS compositor, and registers it in `Space`.
    fn add_output(
        &mut self,
        handle: connector::Handle,
        display_handle: &smithay::reexports::wayland_server::DisplayHandle,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let info = self.device.get_connector(handle, true)?;
        let name = connector_name(&info);
        if self.outputs.contains_key(&name) {
            return Ok(());
        }

        // A saved configuration is authoritative at startup and on hotplug. A
        // connector saved as disabled stays dark; a saved mode is used only
        // when the connector actually advertises it.
        let saved = self.monitors.get(&name);
        if saved.as_ref().is_some_and(|entry| !entry.enabled) {
            info!(connector = %name, "output disabled by monitors.conf");
            return Ok(());
        }
        let modes = read_modes(&info);
        let requested = saved.as_ref().and_then(|entry| {
            mode_for_request(&modes, entry.width, entry.height, entry.refresh_mhz)
        });
        if saved.is_some() && requested.is_none() {
            warn!(
                connector = %name,
                "saved mode is not advertised by the connector; using the best mode"
            );
        }
        let chosen = requested
            .or_else(|| pick_mode(&modes))
            .ok_or_else(|| format!("{name}: no usable mode"))?;
        // The exact KMS mode the pick corresponds to; `pick_mode` works on the
        // Smithay form, but `create_surface` needs the kernel's own struct.
        let drm_mode = drm_mode_for(&info, chosen)
            .ok_or_else(|| format!("{name}: chosen mode is not advertised by the connector"))?;

        // `connector::Info::size` is the physical size in millimetres, and is
        // `None` when the sink does not report one.
        let (mm_width, mm_height) = info.size().unwrap_or((0, 0));
        let physical = PhysicalProperties {
            size: Size::from((mm_width as i32, mm_height as i32)),
            subpixel: match info.subpixel() {
                connector::SubPixel::HorizontalRgb => Subpixel::HorizontalRgb,
                connector::SubPixel::HorizontalBgr => Subpixel::HorizontalBgr,
                connector::SubPixel::VerticalRgb => Subpixel::VerticalRgb,
                connector::SubPixel::VerticalBgr => Subpixel::VerticalBgr,
                connector::SubPixel::None => Subpixel::None,
                _ => Subpixel::Unknown,
            },
            make: connector_make(&name),
            model: connector_model(&info, &name),
        };
        let output = Output::new(name.clone(), physical);

        // Every advertised mode is registered, best first, so a client can pick
        // an alternative without the compositor re-probing the connector.
        for mode in ordered_modes(&modes) {
            output.add_mode(mode.mode);
        }
        output.set_preferred(chosen.mode);

        let scale_milli = saved
            .as_ref()
            .map_or(crate::monitors::DEFAULT_SCALE_MILLI, |entry| {
                entry.scale_milli
            });
        let scale = scale_for_milli(scale_milli);
        let position = saved.as_ref().map_or((0, 0), |entry| (entry.x, entry.y));
        // Real scanout uses `Normal`. The nested backend uses `Flipped180`
        // because a GLES swapchain is Y-inverted relative to a host window; KMS
        // scanout is already right-side-up, so flipping here would present the
        // whole desktop upside down.
        output.change_current_state(
            Some(chosen.mode),
            Some(Transform::Normal),
            Some(scale),
            Some(Point::from(position)),
        );

        let crtc = self.pick_crtc(handle, &info)?;
        let drm_surface = self.device.create_surface(crtc, drm_mode, &[handle])?;
        let primary_props =
            PrimaryPlaneProps::probe(&self.device.device_fd().clone(), drm_surface.plane());

        let allocator = GbmAllocator::new(
            self.gbm.clone(),
            GbmBufferFlags::RENDERING | GbmBufferFlags::SCANOUT,
        );
        // `Some(node)` lets the exporter accept client buffers for direct
        // scan-out; `None` would disable it entirely.
        let exporter = GbmFramebufferExporter::new(self.gbm.clone(), Some(self.node));
        use smithay::backend::renderer::ImportDma;
        let render_formats: Vec<_> = self.renderer.dmabuf_formats().into_iter().collect();
        let modifier_count = render_formats
            .iter()
            .map(|format| format.modifier)
            .collect::<std::collections::HashSet<_>>()
            .len();
        let cursor_size = self.device.cursor_size();
        let cursor_size = Size::<u32, smithay::utils::Buffer>::from((cursor_size.w, cursor_size.h));

        let compositor = DrmCompositor::new(
            &output,
            drm_surface,
            None,
            allocator,
            exporter,
            [Fourcc::Xrgb8888, Fourcc::Argb8888],
            render_formats,
            cursor_size,
            Some(self.gbm.clone()),
        )?;
        let vrr_support = compositor
            .vrr_supported(handle)
            .unwrap_or(VrrSupport::NotSupported);
        let vrr_policy = saved.as_ref().map_or(VrrPolicy::Auto, |entry| entry.vrr);

        let global = output.create_global::<State>(&display_handle);
        // The ring and the work area are logical, so a 1.5x scaled 2560x1440
        // panel occupies 1707x960 there.
        let logical_size = crate::monitors::logical_size(
            chosen.mode.size.w,
            chosen.mode.size.h,
            scale.fractional_scale(),
        );
        self.layout.upsert(name.clone(), logical_size);
        if saved.is_some() {
            self.layout.set_position(&name, Some(position));
        }
        let placements = self.layout.placements();
        debug_assert!(crate::kms_modes::layout_is_disjoint(&placements));

        info!(
            connector = %name,
            make = %output.physical_properties().make,
            model = %output.physical_properties().model,
            physical_mm = %format!("{}x{}", output.physical_properties().size.w, output.physical_properties().size.h),
            active = %format!(
                "{}x{}@{:.2}Hz",
                chosen.mode.size.w,
                chosen.mode.size.h,
                refresh_hz(chosen.mode.refresh)
            ),
            scale = scale_milli,
            position = %format!("{},{}", position.0, position.1),
            modes = modes.len(),
            modifiers = modifier_count,
            direct_scanout = self.capabilities.direct_scanout,
            hardware_cursor = self.capabilities.hardware_cursor,
            vrr = ?vrr_support,
            vrr_policy = vrr_policy.as_str(),
            "output enabled"
        );

        self.outputs.insert(
            name.clone(),
            OutputState {
                output,
                connector: handle,
                crtc,
                compositor,
                mode: chosen.mode,
                submitted: false,
                frame_queued: false,
                in_flight_lock: None,
                scene_dirty: true,
                cursor_dirty: false,
                reticle_window: ReticleWindow::default(),
                reticle_pressed: false,
                cursor_only_pending: false,
                location: Point::from(position),
                name,
                enabled: true,
                global,
                vrr_support,
                vrr_policy,
                vrr_failed: false,
                primary_props,
                async_flip_rejected: !self.atomic_async_flip,
                async_flip_fb: None,
                pending_presentation: None,
                pending_tearing: false,
                vblank_seq: 0,
                last_direct_scanout: false,
                last_scanout_block_reason: None,
                last_cursor_signature: None,
            },
        );
        self.relayout();
        Ok(())
    }

    /// Finds a CRTC for a connector: a free one, else the connector's encoder.
    fn pick_crtc(
        &self,
        _handle: connector::Handle,
        info: &connector::Info,
    ) -> Result<crtc::Handle, Box<dyn std::error::Error>> {
        let resources = self.device.resource_handles()?;
        let used: Vec<crtc::Handle> = self.outputs.values().map(|output| output.crtc).collect();
        if let Some(free) = resources.crtcs().iter().find(|crtc| !used.contains(crtc)) {
            return Ok(*free);
        }
        info.encoders()
            .iter()
            .find_map(|encoder| self.device.get_encoder(*encoder).ok()?.crtc())
            .ok_or_else(|| "no CRTC available for connector".into())
    }

    /// Removes an output when its connector reports disconnected.
    fn remove_output(
        &mut self,
        name: &str,
        display_handle: &smithay::reexports::wayland_server::DisplayHandle,
    ) {
        if let Some(output_state) = self.outputs.remove(name) {
            // The global must be withdrawn explicitly, or clients keep a stale
            // `wl_output` for a monitor that is gone.
            display_handle.remove_global::<State>(output_state.global);
            self.layout.remove(name);
            self.relayout();
            info!(connector = %name, "output removed");
        }
    }

    /// Recomputes every output's global position after a hotplug.
    fn relayout(&mut self) {
        let connectors: Vec<String> = self
            .layout
            .connectors()
            .into_iter()
            .map(str::to_owned)
            .collect();
        for placed in self.layout.placements() {
            let Some(connector) = connectors.get(placed.index).cloned() else {
                continue;
            };
            let Some(output_state) = self.outputs.get_mut(&connector) else {
                continue;
            };
            output_state.location = (placed.x, placed.y).into();
            output_state
                .output
                .change_current_state(None, None, None, Some(output_state.location));
            output_state.scene_dirty = true;
        }
    }

    /// Rebuilds the monitor snapshot and capability record for the shell.
    fn publish_monitors(&mut self, state: &mut State) {
        let records = self.monitor_records();
        let caps = self.hardware_caps_record();
        state.set_monitors(records);
        state.set_hardware_caps(caps);
        state.broadcast_monitors();
        state.sync_xwayland_outputs();
    }

    /// Every live output as an IPC monitor record.
    fn monitor_records(&self) -> Vec<crate::ipc::MonitorRecord> {
        let mut names: Vec<&String> = self.outputs.keys().collect();
        names.sort();
        names
            .into_iter()
            .filter_map(|name| {
                let output_state = self.outputs.get(name)?;
                let physical = output_state.output.physical_properties();
                let modes = self
                    .device
                    .get_connector(output_state.connector, false)
                    .ok()
                    .map(|info| {
                        read_modes(&info)
                            .into_iter()
                            .map(|mode| crate::ipc::MonitorMode {
                                width: mode.mode.size.w.max(0) as u32,
                                height: mode.mode.size.h.max(0) as u32,
                                refresh_mhz: mode.mode.refresh.max(0) as u32,
                                preferred: mode.preferred,
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let scale = output_state.output.current_scale().fractional_scale();
                Some(crate::ipc::MonitorRecord {
                    connector: name.clone(),
                    make_model: format!("{} {}", physical.make, physical.model)
                        .trim()
                        .to_owned(),
                    enabled: output_state.enabled,
                    width: output_state.mode.size.w.max(0) as u32,
                    height: output_state.mode.size.h.max(0) as u32,
                    refresh_mhz: output_state.mode.refresh.max(0) as u32,
                    scale_milli: (scale * 1000.0).round().max(0.0) as u32,
                    x: output_state.location.x,
                    y: output_state.location.y,
                    physical_mm: (physical.size.w.max(0) as u32, physical.size.h.max(0) as u32),
                    modes,
                })
            })
            .collect()
    }

    /// The hardware capability record reported to the shell.
    fn hardware_caps_record(&self) -> crate::ipc::HardwareCapsRecord {
        let caps = self.capabilities;
        crate::ipc::HardwareCapsRecord {
            backend: "drm".into(),
            gpu_node: self
                .node
                .dev_path()
                .map(|path| path.display().to_string())
                .unwrap_or_default(),
            render_node: self.render_node.display().to_string(),
            atomic: caps.atomic,
            hardware_cursor: caps.hardware_cursor,
            direct_scanout: caps.direct_scanout,
            dmabuf: crate::process::dmabuf_enabled(),
            overlay_planes: caps.overlay_planes as u32,
            cursor_planes: caps.cursor_planes as u32,
            modifiers: caps.modifiers as u32,
        }
    }

    /// Applies one `ApplyMonitor` request live and persists it.
    ///
    /// Every failure path logs and returns: a stale connector name or a mode
    /// the panel never advertised must never panic the compositor.
    fn apply_monitor(
        &mut self,
        state: &mut State,
        display_handle: &smithay::reexports::wayland_server::DisplayHandle,
        entry: MonitorEntry,
    ) {
        // A monitor saved as disabled has no live output. Enabling it brings
        // one up through the same path a hotplug uses.
        if !self.outputs.contains_key(&entry.connector) {
            if !entry.enabled {
                warn!(
                    connector = %entry.connector,
                    "ApplyMonitor: unknown connector"
                );
                return;
            }
            let handle = self.enumerate_connectors().ok().and_then(|handles| {
                handles.into_iter().find(|handle| {
                    self.device
                        .get_connector(*handle, false)
                        .ok()
                        .is_some_and(|info| connector_name(&info) == entry.connector)
                })
            });
            let Some(handle) = handle else {
                warn!(
                    connector = %entry.connector,
                    "ApplyMonitor: connector is not connected"
                );
                return;
            };
            self.monitors.upsert(&entry);
            if let Err(error) = self.add_output(handle, display_handle) {
                warn!(
                    %error,
                    connector = %entry.connector,
                    "ApplyMonitor: failed to enable the output"
                );
                return;
            }
            if let Some(output_state) = self.outputs.get(&entry.connector) {
                let output = output_state.output.clone();
                let location = output_state.location;
                state.space_mut().map_output(&output, location);
            }
            self.finish_monitor_change(state, &entry);
            return;
        }
        let Some(output_state) = self.outputs.get_mut(&entry.connector) else {
            return;
        };
        if !entry.enabled {
            output_state.enabled = false;
            output_state.cancel_in_flight_frame();
            let output = output_state.output.clone();
            state.space_mut().unmap_output(&output);
            self.layout.remove(&entry.connector);
            self.relayout();
            info!(connector = %entry.connector, "monitor disabled by IPC");
            self.finish_monitor_change(state, &entry);
            return;
        }

        let Ok(info) = self.device.get_connector(output_state.connector, false) else {
            warn!(
                connector = %entry.connector,
                "ApplyMonitor: connector disappeared"
            );
            return;
        };
        let modes = read_modes(&info);
        let Some(chosen) = mode_for_request(&modes, entry.width, entry.height, entry.refresh_mhz)
        else {
            warn!(
                connector = %entry.connector,
                width = entry.width,
                height = entry.height,
                refresh_mhz = entry.refresh_mhz,
                "ApplyMonitor: mode is not advertised by the connector"
            );
            return;
        };
        let Some(drm_mode) = drm_mode_for(&info, chosen) else {
            warn!(
                connector = %entry.connector,
                "ApplyMonitor: the chosen mode has no kernel mode"
            );
            return;
        };
        if let Err(error) = output_state.compositor.use_mode(drm_mode) {
            warn!(
                %error,
                connector = %entry.connector,
                "ApplyMonitor: the CRTC rejected the mode"
            );
            return;
        }
        let scale = scale_for_milli(entry.scale_milli);
        let position = Point::from((entry.x, entry.y));
        let logical = crate::monitors::logical_size(
            chosen.mode.size.w,
            chosen.mode.size.h,
            scale.fractional_scale(),
        );
        output_state.mode = chosen.mode;
        output_state.enabled = true;
        output_state.cancel_in_flight_frame();
        output_state.scene_dirty = true;
        output_state.vrr_policy = entry.vrr;
        output_state.vrr_failed = false;
        output_state.async_flip_rejected = !self.atomic_async_flip;
        output_state.last_cursor_signature = None;
        output_state.primary_props = PrimaryPlaneProps::probe(
            &self.device.device_fd().clone(),
            output_state.compositor.plane(),
        );
        let output = output_state.output.clone();
        output.change_current_state(
            Some(chosen.mode),
            Some(Transform::Normal),
            Some(scale),
            Some(position),
        );
        state.space_mut().map_output(&output, position);
        self.layout.upsert(entry.connector.clone(), logical);
        self.layout
            .set_position(&entry.connector, Some((entry.x, entry.y)));
        self.relayout();
        info!(
            connector = %entry.connector,
            width = chosen.mode.size.w,
            height = chosen.mode.size.h,
            refresh_mhz = chosen.mode.refresh,
            scale_milli = entry.scale_milli,
            x = entry.x,
            y = entry.y,
            "monitor applied live"
        );
        self.finish_monitor_change(state, &entry);
    }

    /// Recomputes the work area, persists the entry and refreshes the shell.
    fn finish_monitor_change(&mut self, state: &mut State, entry: &MonitorEntry) {
        let placements = self.layout.placements();
        let (ring_width, ring_height) = crate::kms_modes::largest_output(&placements);
        state.reconcile_output_work_area(ring_width.max(1), ring_height.max(1));
        // A mode, scale or position change moves the primary's center; while
        // no real input has moved the pointer yet, the initial cursor follows.
        state.recenter_initial_pointer();
        self.monitors.upsert(entry);
        let path = crate::monitors::default_config_path();
        if let Err(error) = self.monitors.save_atomic(&path) {
            warn!(%error, path = %path.display(), "failed to save monitors.conf");
        }
        self.publish_monitors(state);
        state.refresh_fractional_scales();
        state.mark_ipc_dirty();
        self.scene.invalidate();
        for output_state in self.outputs.values_mut() {
            output_state.scene_dirty = true;
        }
    }

    /// Advertises `zwp_linux_dmabuf_v1` bound to the real render node.
    ///
    /// `State` owns the global (the nested backend creates the same one), so
    /// this only feeds it the hardware's format set. Creating a second global
    /// here would make the compositor advertise `zwp_linux_dmabuf_v1` twice.
    fn advertise_dmabuf(&mut self, state: &mut State) {
        use smithay::backend::renderer::ImportDma;
        let formats: Vec<_> = self.renderer.dmabuf_formats().into_iter().collect();
        if formats.is_empty() {
            warn!("renderer reports no dmabuf formats; dmabuf stays disabled");
            return;
        }
        // Advertise v4 feedback with the real render-node device ID and the
        // primary-plane scanout formats/modifiers, so games allocate buffers
        // that can reach the CRTC without a GL composition pass.
        let main_device = DrmNode::from_path(&self.render_node)
            .ok()
            .map(|node| node.dev_id())
            .or_else(|| {
                self.render_device_fd
                    .as_ref()
                    .and_then(|fd| fd.dev_id().ok())
            })
            .unwrap_or_else(|| self.node.dev_id());
        let mut scanout_formats = Vec::new();
        for output in self.outputs.values() {
            if !output.enabled {
                continue;
            }
            for format in output.compositor.surface().plane_info().formats.iter() {
                if formats.iter().any(|render| render == format)
                    && !scanout_formats.contains(format)
                {
                    scanout_formats.push(*format);
                }
            }
        }
        if scanout_formats.is_empty() {
            scanout_formats.clone_from(&formats);
        }
        state.init_dmabuf_global_with_feedback(
            main_device,
            formats.iter().copied(),
            scanout_formats.iter().copied(),
        );
        crate::process::set_dmabuf_enabled(true);
        let modifiers = formats
            .iter()
            .map(|format| format.modifier)
            .collect::<std::collections::HashSet<_>>()
            .len();
        info!(
            render_node = %self.render_node.display(),
            main_device,
            formats = formats.len(),
            scanout_formats = scanout_formats.len(),
            modifiers,
            "dmabuf advertised"
        );
    }

    /// Installs `libinput` on the seat.
    fn setup_libinput(
        &mut self,
        event_loop: &EventLoop<'static, State>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let interface: smithay::backend::libinput::LibinputSessionInterface<LibSeatSession> =
            self.session.clone().into();
        let mut context: smithay::reexports::input::Libinput =
            smithay::reexports::input::Libinput::new_with_udev(interface);
        // Without this the context has no seat and opens *zero* devices: the
        // compositor then sees no keyboard (not even `Ctrl+Alt+F2`), no
        // pointer and no switch events, while the rest of the loop looks
        // healthy. It is the single step that makes libinput live.
        let seat = self.session.seat();
        context
            .udev_assign_seat(&seat)
            .map_err(|()| format!("failed to assign libinput to seat {seat}"))?;
        // The backend owns the context for its event source; this reference is
        // the one `set_paused` suspends and resumes, so a VT switch closes and
        // reopens the devices through the same seat.
        self.libinput = Some(context.clone());
        let input = LibinputInputBackend::new(context);
        let token = event_loop
            .handle()
            .insert_source(input, |event, _, state: &mut State| {
                crate::kms_input::dispatch(state, event);
            })?;
        self.input_token = Some(token);
        info!("libinput device backend attached");
        Ok(())
    }

    /// Installs the udev monitor for connector hotplug.
    fn setup_udev(
        &mut self,
        event_loop: &EventLoop<'static, State>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let seat = self.session.seat();
        let udev = UdevBackend::new(&seat)?;
        let (sender, receiver) = smithay::reexports::calloop::channel::channel::<UdevEvent>();
        let token =
            event_loop
                .handle()
                .insert_source(udev, move |event, _, _state: &mut State| {
                    let _ = sender.send(event);
                })?;
        self.udev_rx = Some(receiver);
        self.udev_token = Some(token);
        Ok(())
    }

    /// Installs SIGINT/SIGTERM handling so the seat is released cleanly.
    ///
    /// `calloop`'s `signals` source is behind a feature this build does not
    /// enable, so the handler is installed with `sigaction` directly and wakes
    /// the loop through a self-pipe. The handler only writes one byte, which is
    /// all that is async-signal-safe.
    fn setup_signals(
        &mut self,
        event_loop: &EventLoop<'static, State>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        use std::os::fd::AsRawFd;

        let (reader, writer) = std::io::pipe()?;
        let write_fd = writer.as_raw_fd();
        // The write end must stay alive for the process: if it were closed the
        // reader would report EOF and the loop would spin. It is leaked on
        // purpose and reclaimed by process exit.
        std::mem::forget(writer);

        // SAFETY: `sigaction` is called before any other thread exists and the
        // handler only calls `write(2)` on a descriptor it owns, which is
        // async-signal-safe. `SA_RESTART` keeps unrelated syscalls running.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = signal_wake as *const () as usize;
            action.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&mut action.sa_mask);
            for signal in [libc::SIGINT, libc::SIGTERM] {
                if libc::sigaction(signal, &action, std::ptr::null_mut()) != 0 {
                    return Err(format!(
                        "failed to install handler for signal {signal}: {}",
                        std::io::Error::last_os_error()
                    )
                    .into());
                }
            }
            WAKE_FD.store(write_fd, std::sync::atomic::Ordering::Relaxed);
        }

        let token = event_loop.handle().insert_source(
            smithay::reexports::calloop::generic::Generic::new(
                reader,
                smithay::reexports::calloop::Interest::READ,
                smithay::reexports::calloop::Mode::Level,
            ),
            |_, _, state: &mut State| {
                info!("termination signal received");
                state.request_exit();
                Ok(smithay::reexports::calloop::PostAction::Continue)
            },
        )?;
        self.signal_token = Some(token);
        Ok(())
    }

    /// Pumps seat pause/activate events.
    ///
    /// The notifier is the only thing that turns libseat's callbacks into
    /// `SessionEvent`s, so it is owned by `Kms` and registered here. The events
    /// themselves are delivered through a channel because the callback runs on
    /// the seat's own thread and cannot borrow the compositor.
    fn setup_session_notifier(
        &mut self,
        event_loop: &EventLoop<'static, State>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let Some(notifier) = self.session_notifier.take() else {
            return Ok(());
        };
        let (sender, receiver) = smithay::reexports::calloop::channel::channel::<SessionEvent>();
        // The notifier is a calloop source; its callback hands each event to the
        // channel, which `tick` drains. Nothing borrows the compositor from the
        // seat's thread.
        let token =
            event_loop
                .handle()
                .insert_source(notifier, move |event, _, _state: &mut State| {
                    let _ = sender.send(event);
                })?;
        self.session_rx = Some(receiver);
        self.session_token = Some(token);
        Ok(())
    }

    /// Pumps VBlank and error events from the DRM device.
    ///
    /// A VBlank is the only signal that a submitted frame reached the screen,
    /// so it is what releases the output for its next frame. Events are routed
    /// through a channel for the same reason the seat notifier uses one: the
    /// callback cannot borrow the compositor.
    fn setup_drm_notifier(
        &mut self,
        event_loop: &EventLoop<'static, State>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let Some(notifier) = self.drm_notifier.take() else {
            return Ok(());
        };
        let (sender, receiver) =
            smithay::reexports::calloop::channel::channel::<(DrmEvent, Option<DrmEventMetadata>)>();
        let token = event_loop.handle().insert_source(
            notifier,
            move |event, metadata, _state: &mut State| {
                let _ = sender.send((event, *metadata));
            },
        )?;
        self.drm_rx = Some(receiver);
        self.drm_token = Some(token);
        Ok(())
    }

    /// One event loop iteration: dispatch everything, then render what changed.
    ///
    /// The order is the nested backend's, and it matters: a client commit is
    /// only presentable after `dispatch_clients`, a shell command only answers
    /// after the IPC seam ran, and the raster caches must be refreshed before
    /// the frame that reads them. Rendering first and dispatching afterwards
    /// leaves every `wl_buffer` one frame late.
    fn tick(
        &mut self,
        state: &mut State,
        display: &mut Display<State>,
        start: Instant,
        last_frame: &mut Instant,
    ) {
        let tick_start = self.perf.as_ref().map(|_| Instant::now());
        // a) Device, session, hotplug and VT events.
        self.drain_seat_events();
        let vblank_fired = self.drain_drm_events(state);
        self.drain_udev_events(display, state);
        if let Some(vt) = state.take_vt_switch() {
            self.pending_vt = Some(vt);
        }
        self.drain_vt_request();

        if self.paused {
            // DRM master is gone: the swapchains and planes belong to the VT
            // that is on screen now, so nothing may touch them until the
            // session comes back.
            return;
        }

        // a2) Synthetic touch motion buffered by the per-slot 4 ms cap is
        // written to clients before any scene work. The `flush_clients` below
        // sends it in this same tick instead of waiting behind render/capture,
        // and a buffered final point arms a one-shot wakeup so the finger
        // never stops short of where the user left it.
        if let Some(deadline) = state.flush_pending_touch_motion(Instant::now()) {
            self.schedule_touch_motion_wake(deadline);
        }

        // Give Android the batch before animations and client commits. One
        // flush per batch keeps multi-contact frames intact even at high Hz.
        if std::mem::take(&mut state.touch_flush_pending) {
            let _ = display.flush_clients();
        }

        // b) Animations advance on wall time, never on client damage.
        let now = Instant::now();
        state.tick_camera_animation(now);
        state.tick_window_animations(now);
        let animations_changed = state.is_camera_animating() || state.is_window_animating();
        if animations_changed {
            state.mark_needs_redraw();
        }
        let mut scene_changed = animations_changed;

        // c) Client traffic before the frame that shows it. Protocol-only
        // requests (e.g. registering wl_surface.frame) must not mark the scene
        // dirty; actual commits/damage/UI changes raise `State::needs_redraw`.
        let _ = display.dispatch_clients(state);
        // Let clients start the next frame alongside IPC, capture and
        // rendering. Flush callbacks with the retired presentation feedback.
        if vblank_fired {
            crate::scene::deliver_frame_callbacks(state, start.elapsed());
        }
        let _ = display.flush_clients();

        // d) The shell IPC seam: accept, answer, and re-broadcast the desktop
        //    snapshot so `delima-shell` can draw the bar and its workspace
        //    thumbnails at all.
        if let Some(server) = self.ipc_server.as_ref() {
            let clients = server.accept();
            if !clients.is_empty() {
                state.add_ipc_clients(clients);
                scene_changed = true;
            }
        }
        for command in state.poll_ipc() {
            state.broadcast(&command);
            scene_changed = true;
        }
        state.tick_session_lock();
        let lock_generation = state.session_lock_generation();
        if lock_generation != self.lock_generation {
            self.lock_generation = lock_generation;
            for output_state in self.outputs.values_mut() {
                output_state.scene_dirty = true;
                output_state.compositor.reset_buffer_ages();
            }
            self.scene.invalidate();
            scene_changed = true;
        }
        // A monitor change reprograms the CRTC and the compositor's swapchain,
        // which only the backend can do.
        let display_handle = display.handle();
        while let Some(entry) = state.take_monitor_apply() {
            self.apply_monitor(state, &display_handle, entry);
            state.mark_needs_redraw();
            scene_changed = true;
        }
        if state.ipc_dirty() {
            state.broadcast_state();
            scene_changed = true;
        }
        // A client that committed a dmabuf waits for the notifier before it
        // maps the surface: without this drain the buffer is never imported
        // and the window never appears.
        let pending_dmabufs = state.take_pending_dmabufs();
        if !pending_dmabufs.is_empty() {
            use smithay::backend::renderer::ImportDma;
            for (dmabuf, notifier) in pending_dmabufs {
                match self.renderer.import_dmabuf(&dmabuf, None) {
                    Ok(_) => {
                        let _ = notifier.successful::<State>();
                    }
                    Err(error) => {
                        warn!(%error, "dmabuf import failed");
                        notifier.failed();
                    }
                }
            }
            scene_changed = true;
        }

        // A shell's `ApplyInputConfig` must reach the real devices without
        // waiting for the next physical input event, which is the only other
        // place this queue is drained.
        if let Some(config) = state.take_device_config() {
            crate::kms_input::apply_device_config(&config);
        }

        // e) Chained state and raster caches that the frame reads.
        state.refresh_ssd();
        let frame_program = self.scene.frame_program().cloned();
        // Pending screenshot and keymapper pixel samples capture the output
        // under the pointer, else the first enabled one. Resolve that target
        // with the frame's own output geometry; the offscreen renders run
        // after `render_dirty`, so their readbacks cannot delay the flip.
        let capture_requests =
            state.screenshot_pending() || state.keymapper_pixel_sampling_pending();
        let capture_target = if capture_requests {
            // The output under the pointer, else the first enabled one. The
            // pointer is in logical coordinates while an output's mode size is
            // physical, so each candidate carries its *logical* extent for the
            // hit test and its physical size for the capture: mixing the two
            // makes a fractionally scaled panel capture the wrong output (or
            // reject a click that is plainly on it).
            let pointer = state.pointer_location();
            let candidates: Vec<ScreenshotOutput> = self
                .outputs
                .values()
                .filter(|output| output.enabled)
                .map(|output| ScreenshotOutput {
                    location: output.location,
                    size: output.size(),
                    scale: output.output.current_scale().fractional_scale(),
                })
                .collect();
            screenshot_output(pointer, &candidates).map(|(origin, size)| {
                let scale = candidates
                    .iter()
                    .find(|candidate| candidate.location == origin && candidate.size == size)
                    .map_or(1.0, |candidate| candidate.scale);
                (origin, size, scale)
            })
        } else {
            None
        };

        // f) Capture-only wakeups are serviced unconditionally after
        // render_dirty. Do not spend a scanout pass on a timer or fence.
        let (state_scene, state_cursor) = state.take_kms_redraw_flags();
        let scene_damaged = scene_changed || state_scene;

        // g) One frame per ~16ms while an animation runs, so a 60Hz scene does
        //    not chase every VBlank of a 144Hz panel.
        if scene_damaged || state_cursor {
            for output_state in self.outputs.values_mut() {
                if scene_damaged {
                    output_state.scene_dirty = true;
                }
                if state_cursor {
                    output_state.cursor_dirty = true;
                }
            }
        }
        if (state.is_camera_animating() || state.is_window_animating())
            && last_frame.elapsed() >= Duration::from_millis(16)
        {
            for output_state in self.outputs.values_mut() {
                output_state.scene_dirty = true;
            }
            *last_frame = Instant::now();
        }

        self.render_dirty(state);

        // Captures run after the scanout flip is submitted: their readbacks
        // can no longer delay this tick's `render_frame`/`queue_frame`. A
        // capture-only wakeup still reaches them because this block runs on
        // every tick, whether or not `render_dirty` queued a frame.
        // Capture timing is opt-in together with the perf log: no timer is
        // constructed at all when `DELIMA_PERF_LOG` is unset.
        let capture_start = self.perf.as_ref().map(|_| Instant::now());
        let mut capture_bytes = 0u64;
        crate::scene::capture_thumbnails(state, &mut self.renderer, frame_program.as_ref());
        if capture_requests {
            if let Some((origin, size, scale)) = capture_target {
                if state.keymapper_pixel_sampling_pending() {
                    capture_bytes += crate::scene::service_keymapper_pixel_samples(
                        state,
                        &mut self.renderer,
                        &mut self.scene,
                        origin,
                        size,
                        scale,
                    );
                }
                if state.screenshot_pending() {
                    capture_bytes += crate::scene::capture_pending_screenshot(
                        state,
                        &mut self.renderer,
                        &mut self.scene,
                        origin,
                        size,
                    );
                }
            } else {
                let _ = state.take_screenshot_request();
                for (_, _, request_id) in state.take_keymapper_pixel_requests() {
                    state.reply_waydroid_pixel_sample(request_id, [0, 0, 0]);
                }
                let _ = state.take_keymapper_auto_sample_requests();
            }
        }
        crate::scene::capture_close_cache(state, &mut self.renderer, frame_program.as_ref());
        crate::scene::capture_closing_snapshots(state, &mut self.renderer, frame_program.as_ref());
        if let (Some(perf), Some(start)) = (self.perf.as_mut(), capture_start) {
            perf.record_capture(start.elapsed());
            perf.readback_bytes += capture_bytes;
        }

        let capture_start = self.perf.as_ref().map(|_| Instant::now());
        let mut pipeline = std::mem::take(&mut state.capture_pipeline);
        pipeline.begin_tick(state);
        let screencopy_bytes =
            crate::screencopy::service_pending(
                state,
                &mut self.renderer,
                &mut self.scene,
                &mut pipeline,
            );
        let stream_stats = crate::capture_stream::tick(
            state,
            &mut self.renderer,
            &mut self.scene,
            &mut pipeline,
        );
        let image_copy_stats = crate::image_copy_capture::service_pending(
            state,
            &mut self.renderer,
            &mut self.scene,
            &mut pipeline,
        );
        let pipeline_tick = pipeline.finish_tick();
        state.capture_pipeline = pipeline;
        if let Some(delay) = pipeline_tick.next_wake {
            crate::capture_stream::arm_wakeup(state, delay);
        }
        if let (Some(perf), Some(start)) = (self.perf.as_mut(), capture_start) {
            perf.record_capture(start.elapsed());
            perf.readback_bytes += screencopy_bytes
                + stream_stats.readback_bytes
                + image_copy_stats.readback_bytes
                + pipeline_tick.stats.readback_bytes;
            perf.ext_dmabuf_frames += image_copy_stats.dmabuf_frames;
            perf.deferred_fences += image_copy_stats.deferred_fences;
            perf.blocking_fences += image_copy_stats.blocking_fences;
            perf.shared_capture_renders += pipeline_tick.stats.shared_renders;
            perf.shared_capture_reuses += pipeline_tick.stats.shared_reuses;
            perf.capture_consumer_deliveries += pipeline_tick.stats.consumer_deliveries;
            perf.capture_consumer_skips += pipeline_tick.stats.consumer_skips;
            perf.shared_capture_readbacks += pipeline_tick.stats.shared_readbacks;
        }
        if let (Some(perf), Some(start)) = (self.perf.as_mut(), tick_start) {
            perf.max_tick = perf.max_tick.max(start.elapsed());
            let stats = state.take_touch_input_stats();
            perf.touch_down_up += stats.down_up;
            perf.touch_motion_sent += stats.motion_sent;
            perf.touch_motion_coalesced += stats.motion_coalesced;
            perf.physical_touch_events += stats.physical_events;
            perf.max_physical_age_ms = perf.max_physical_age_ms.max(stats.max_physical_age_ms);
            perf.max_mapped_age_ms = perf.max_mapped_age_ms.max(stats.max_mapped_age_ms);
        }
        self.maybe_flush_perf_log();
        // Without a flip event, only idle outputs and tearing clients get
        // window frame callbacks; normal VSync windows/games MUST wait for
        // VBlank so mouse motion or unrelated wakeups never break frame pacing.
        // Layer surfaces with queued callbacks are flushed separately so shell
        // chrome (e.g. the panel while Overview is open) never stalls. Never
        // deliver twice on the same dispatch.
        let outputs_idle = self
            .outputs
            .values()
            .filter(|output| output.enabled)
            .all(|output| !output.submitted);
        let tearing = state.active_fullscreen_wants_tearing();
        if needs_late_callbacks(vblank_fired, outputs_idle, tearing) {
            crate::scene::deliver_frame_callbacks(state, start.elapsed());
        } else if !vblank_fired && crate::state::has_pending_layer_frame_callbacks(state) {
            crate::scene::deliver_layer_frame_callbacks(state, start.elapsed());
        }
        let _ = display.flush_clients();

        // An animation with an empty scene (or a frame still waiting on its
        // commit) never earns a VBlank, so nothing would wake the loop again.
        // Arm a one-shot timer instead of relying on input to arrive.
        let animating = state.is_camera_animating() || state.is_window_animating();
        if animating && self.outputs.values().any(|output| !output.submitted) {
            self.schedule_animation_wake();
        }
    }

    /// Appends the optional perf summary once per second.
    fn maybe_flush_perf_log(&mut self) {
        if self.perf.is_none() {
            return;
        }
        let offscreen_window_frames = self.scene.take_offscreen_window_bakes();
        let direct_scanout = self
            .outputs
            .values()
            .any(|output| output.last_direct_scanout);
        if let Some(perf) = self.perf.as_mut() {
            perf.offscreen_window_frames += offscreen_window_frames;
            perf.flush_if_due(direct_scanout);
        }
    }

    /// Arms one 16ms wakeup while an animation has no frame in flight.
    ///
    /// VBlank is the normal clock: a submitted frame comes back as a
    /// `DrmEvent`, which is what paces the next one. A scene that could not
    /// queue anything produces no VBlank at all, so this is the fallback that
    /// keeps the animation from freezing until the next input event.
    fn schedule_animation_wake(&mut self) {
        if self.anim_wakeup_armed.replace(true) {
            return;
        }
        let Some(handle) = self.loop_handle.clone() else {
            self.anim_wakeup_armed.set(false);
            return;
        };
        let armed = self.anim_wakeup_armed.clone();
        let inserted = handle.insert_source(
            smithay::reexports::calloop::timer::Timer::from_duration(Duration::from_millis(16)),
            move |_, _, state: &mut State| {
                armed.set(false);
                state.mark_needs_redraw();
                smithay::reexports::calloop::timer::TimeoutAction::Drop
            },
        );
        if inserted.is_err() {
            // The loop is gone (shutting down) or out of sources: clear the
            // guard so a later frame can arm it again instead of going mute.
            self.anim_wakeup_armed.set(false);
        }
    }

    /// Arms a one-shot wakeup for the latest buffered synthetic touch motion.
    ///
    /// Input arrives as calloop callbacks between ticks; when the 4 ms slot
    /// interval has not elapsed yet, the newest point stays buffered. This
    /// timer guarantees it is emitted as the finger's resting position even
    /// when no further raw mouse report arrives.
    fn schedule_touch_motion_wake(&mut self, deadline: Instant) {
        if self.touch_motion_wakeup_armed.replace(true) {
            return;
        }
        let Some(handle) = self.loop_handle.clone() else {
            self.touch_motion_wakeup_armed.set(false);
            return;
        };
        let armed = self.touch_motion_wakeup_armed.clone();
        let inserted = handle.insert_source(
            smithay::reexports::calloop::timer::Timer::from_deadline(deadline),
            move |_, _, _state: &mut State| {
                armed.set(false);
                smithay::reexports::calloop::timer::TimeoutAction::Drop
            },
        );
        if inserted.is_err() {
            self.touch_motion_wakeup_armed.set(false);
        }
    }

    /// Arms a short wakeup after a failed frame queue/render so a transient
    /// DRM error cannot leave an output dirty with no future wakeup.
    fn schedule_frame_retry(&mut self) {
        if self.frame_retry_armed.replace(true) {
            return;
        }
        let Some(handle) = self.loop_handle.clone() else {
            self.frame_retry_armed.set(false);
            return;
        };
        let armed = self.frame_retry_armed.clone();
        let inserted = handle.insert_source(
            smithay::reexports::calloop::timer::Timer::from_duration(Duration::from_millis(8)),
            move |_, _, state: &mut State| {
                armed.set(false);
                state.mark_needs_redraw();
                smithay::reexports::calloop::timer::TimeoutAction::Drop
            },
        );
        if inserted.is_err() {
            self.frame_retry_armed.set(false);
        }
    }

    /// Bookkeeping for a rendered frame that produced no elements.
    ///
    /// The planes programmed by the previous non-empty frame are still active
    /// on the CRTC, so `last_cursor_signature` must be preserved.
    fn apply_empty_frame_state(
        scene_dirty: &mut bool,
        cursor_dirty: &mut bool,
        frame_queued: &mut bool,
        last_cursor_signature: &mut Option<CursorSignature>,
    ) {
        *scene_dirty = false;
        *cursor_dirty = false;
        *frame_queued = false;
        let _ = last_cursor_signature;
    }

    /// Renders and submits a frame for every output that needs one.
    fn render_dirty(&mut self, state: &mut State) {
        let mut names: Vec<String> = self.outputs.keys().cloned().collect();
        names.sort();
        for name in names {
            let (origin, size, output_scale, crtc, last_plane, fast_candidate) = {
                let Some(output_state) = self.outputs.get(&name) else {
                    continue;
                };
                // Never queue a second frame while the previous one is in flight:
                // this is what paces submissions to VBlank.
                if !output_frame_ready(
                    output_state.enabled,
                    output_state.submitted,
                    output_state.scene_dirty,
                    output_state.cursor_dirty,
                ) {
                    continue;
                }
                // Only a cursor-inclusive stream needs a composited frame for
                // pointer motion; cursorless streams leave the hardware
                // `move_cursor` fast path intact.
                let fast_candidate = self.capabilities.cursor_without_redraw()
                    && !output_state.scene_dirty
                    && output_state.cursor_dirty
                    && !state.capture_stream.has_cursor_streams()
                    && !state.image_copy_capture.wants_cursor_composite()
                    && !state.dnd_icon_active();
                (
                    output_state.location,
                    output_state.size(),
                    output_state.output.current_scale().fractional_scale(),
                    output_state.crtc,
                    output_state
                        .last_cursor_signature
                        .as_ref()
                        .map(|signature| signature.plane.clone()),
                    fast_candidate,
                )
            };

            // Cursor-only motion on hardware supporting an independent cursor
            // plane: move the already-programmed plane with `move_cursor`
            // instead of stealing the CRTC's VBlank flip slot for a full
            // `render_frame`/`queue_frame`. Anything that changes the bitmap,
            // hotspot, scale, or output entry falls through to the normal path.
            if fast_candidate {
                let pointer = state.pointer_location();
                let local = pointer - origin.to_f64();
                if cursor_pointer_inside(local, size, output_scale)
                    && let Some(last_plane) = last_plane
                    && let Some(plane) =
                        cursor_plane_signature(state, &mut self.cursor_cache, output_scale)
                    && last_plane == plane
                {
                    let loc = cursor_element_location(local, plane.hotspot, output_scale);
                    #[allow(deprecated)]
                    let moved_result = ControlDevice::move_cursor(&self.device, crtc, (loc.x, loc.y));
                    match moved_result {
                        Ok(()) => {
                            if let Some(perf) = self.perf.as_mut() {
                                perf.move_cursor_ok += 1;
                            }
                            if let Some(output_state) = self.outputs.get_mut(&name) {
                                output_state.cursor_dirty = false;
                                if let Some(signature) =
                                    output_state.last_cursor_signature.as_mut()
                                {
                                    signature.geometry.loc = loc;
                                }
                            }
                            continue;
                        }
                        Err(error) => {
                            if let Some(perf) = self.perf.as_mut() {
                                perf.record_move_cursor_error(&error);
                            }
                            let now = Instant::now();
                            let should_warn = self.last_cursor_move_warn.map_or(true, |last| {
                                now.saturating_duration_since(last) >= Duration::from_secs(1)
                            });
                            if should_warn {
                                self.last_cursor_move_warn = Some(now);
                                warn!(
                                    %error,
                                    connector = %name,
                                    "move_cursor rejected; falling back to a full frame"
                                );
                            }
                        }
                    }
                }
                if let Some(perf) = self.perf.as_mut() {
                    perf.cursor_fallback_frames += 1;
                }
            }

            let Some(output_state) = self.outputs.get_mut(&name) else {
                continue;
            };
            let cursor_only = !output_state.scene_dirty;
            let reticle = state.keymapper_touch_reticle();
            let reticle_pressed = reticle.as_ref().is_some_and(|reticle| reticle.pressed);
            // Hover motion can share the game's flip slot, but a press or
            // release bitmap flip is direct feedback: submit it immediately.
            let press_changed = reticle_pressed != output_state.reticle_pressed;
            if cursor_only
                && reticle.is_some()
                && state.fullscreen_active()
                && !press_changed
                && let Some(handle) = self.loop_handle.as_ref()
                && output_state.reticle_window.defer(Instant::now(), |deadline| {
                    use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
                    // The dirty bit remains set. Waking the loop is enough.
                    handle
                        .insert_source(Timer::from_deadline(deadline), |_, _, _| {
                            TimeoutAction::Drop
                        })
                        .is_ok()
                })
            {
                continue;
            }
            let render_start = self.perf.as_ref().map(|_| Instant::now());
            // Capture the pending lock transition before the scene is built;
            // only a frame rendered while this output is protected may confirm
            // it when its VBlank retires.
            let lock_transition =
                state.session_lock_pending_transition(&output_state.output);

            let elements: Vec<crate::scene::UiElement> =
                self.scene
                    .scene_elements_at(state, &mut self.renderer, origin, size);

            // The cursor is an element like any other. Its `Kind::Cursor` lets
            // `DrmCompositor` move it on its own cursor plane when the hardware
            // supports one, while a driver without a usable cursor plane falls
            // back to software-compositing the same element instead of hiding
            // the pointer.
            let mut elements = elements;
            let mut cursor_plane = None;
            {
                let pointer = state.pointer_location();
                let local = pointer - origin.to_f64();
                // `local` is logical while `size` is physical; compare both in
                // physical output pixels so fractional scales do not include
                // the cursor past the right/bottom edge.
                if cursor_pointer_inside(local, size, output_scale) {
                    cursor_plane =
                        cursor_plane_signature(state, &mut self.cursor_cache, output_scale);
                    let cursors = cursor_elements(
                        &mut self.renderer,
                        state.render_cursor_status().as_ref(),
                        local,
                        output_scale,
                        &mut self.cursor_cache,
                        state.keymapper_touch_reticle(),
                    );
                    elements.splice(0..0, cursors);
                }
            }
            // Direct scan-out: with the atomic API and the negotiated
            // modifiers, `DrmCompositor` can hand an opaque fullscreen client's
            // buffer straight to the primary plane. The flags are a permission
            // list, so they follow the capability instead of inverting it.
            let scanout_block_reason = if self.capabilities.can_scanout_fullscreen() {
                state.fullscreen_direct_scanout_block_reason()
            } else {
                Some("kms_unsupported")
            };
            let clean_fullscreen = state.fullscreen_direct_scanout_ready();
            let can_scanout = self.capabilities.can_scanout_fullscreen() && clean_fullscreen;
            let flags = frame_flags(can_scanout, self.capabilities.cursor_without_redraw());
            let tearing = can_scanout && state.active_fullscreen_wants_tearing();
            let fullscreen_active = state.fullscreen_active();
            let mut need_retry = false;
            let mut frame_submitted = false;
            let mut overlay_planes = 0u64;
            {
                let Some(output_state) = self.outputs.get_mut(&name) else {
                    continue;
                };
                // VRR policy: auto enables only for a clean fullscreen window
                // that is not tearing on a Supported output; leaving fullscreen
                // turns it off so the desktop and cursor stay smooth.
                let want_vrr = desired_vrr(
                    output_state.vrr_policy,
                    output_state.vrr_support,
                    clean_fullscreen,
                    tearing,
                );
                if !output_state.vrr_failed && output_state.compositor.vrr_enabled() != want_vrr {
                    match output_state.compositor.use_vrr(want_vrr) {
                        Ok(()) => {
                            output_state.scene_dirty = true;
                        }
                        Err(error) => {
                            warn!(%error, connector = %name, "use_vrr rejected");
                            output_state.vrr_failed = true;
                        }
                    }
                }
                output_state.in_flight_lock = None;
                match output_state.compositor.render_frame(
                    &mut self.renderer,
                    &elements,
                    BACKDROP,
                    flags,
                ) {
                    Ok(result) => {
                        overlay_planes = result.overlay_elements.len() as u64;
                        if result.is_empty {
                            Self::apply_empty_frame_state(
                                &mut output_state.scene_dirty,
                                &mut output_state.cursor_dirty,
                                &mut output_state.frame_queued,
                                &mut output_state.last_cursor_signature,
                            );
                            output_state.in_flight_lock = None;
                        } else {
                            let scanout_engaged = can_scanout
                                && matches!(
                                    &result.primary_element,
                                    PrimaryPlaneElement::Element(_)
                                );
                            if fullscreen_active {
                                let block_reason = if scanout_engaged {
                                    None
                                } else {
                                    Some(scanout_block_reason.unwrap_or("drm_rejected"))
                                };
                                if scanout_engaged != output_state.last_direct_scanout
                                    || (!scanout_engaged
                                        && block_reason != output_state.last_scanout_block_reason)
                                {
                                    output_state.last_direct_scanout = scanout_engaged;
                                    output_state.last_scanout_block_reason = block_reason;
                                    if scanout_engaged {
                                        info!(
                                            connector = %name,
                                            "fullscreen direct scanout engaged"
                                        );
                                    } else {
                                        info!(
                                            connector = %name,
                                            reason = block_reason.unwrap_or("unknown"),
                                            "fullscreen direct scanout fell back to swapchain composition"
                                        );
                                    }
                                }
                            } else {
                                output_state.last_direct_scanout = false;
                                output_state.last_scanout_block_reason = None;
                            }
                            let presentation = state
                                .take_presentation_feedback(&output_state.output, &result.states);
                            let cursor_signature =
                                result.cursor_element.and_then(|element| {
                                    cursor_plane.as_ref().map(|plane| {
                                        CursorSignature::of(&element, plane.clone())
                                    })
                                });
                            let cursor_unchanged =
                                cursor_signature == output_state.last_cursor_signature;
                            let async_attempt = tearing
                                && !output_state.async_flip_rejected
                                && !output_state.compositor.surface().commit_pending()
                                && cursor_unchanged
                                && result.overlay_elements.is_empty();
                            let flipped_async = if async_attempt {
                                match try_async_flip(
                                    output_state,
                                    &result.primary_element,
                                    &mut self.renderer,
                                    &self.gbm,
                                    output_state.mode.size,
                                ) {
                                    AsyncFlipOutcome::Submitted(fb) => {
                                        output_state.async_flip_fb = Some(fb);
                                        state.record_presented_frame(
                                            Instant::now(),
                                            PresentationMode::Async,
                                        );
                                        true
                                    }
                                    AsyncFlipOutcome::Unsupported(error) => {
                                        debug!(%error, connector = %name, "async page flip unsupported; using sync atomic flip");
                                        output_state.async_flip_rejected = true;
                                        false
                                    }
                                    AsyncFlipOutcome::NotApplicable => false,
                                }
                            } else {
                                false
                            };
                            if flipped_async {
                                output_state.submitted = true;
                                // Raw atomic page flip bypassed
                                // `DrmCompositor::queue_frame`; on VBlank we
                                // must not call `frame_submitted()`.
                                output_state.frame_queued = false;
                                output_state.in_flight_lock = submitted_lock_frame(
                                    lock_transition,
                                    FrameSubmissionKind::AsyncFlip,
                                );
                                output_state.scene_dirty = false;
                                output_state.cursor_dirty = false;
                                output_state.pending_tearing = true;
                                output_state.pending_presentation = Some(presentation);
                                frame_submitted = true;
                            } else if let Err(error) = output_state.compositor.queue_frame(()) {
                                warn!(%error, connector = %name, "failed to queue frame");
                                output_state.frame_queued = false;
                                output_state.in_flight_lock = None;
                                output_state.last_cursor_signature = None;
                                need_retry = true;
                            } else {
                                output_state.submitted = true;
                                output_state.frame_queued = true;
                                output_state.in_flight_lock = submitted_lock_frame(
                                    lock_transition,
                                    FrameSubmissionKind::Queued,
                                );
                                output_state.scene_dirty = false;
                                output_state.cursor_dirty = false;
                                output_state.pending_tearing = false;
                                output_state.pending_presentation = Some(presentation);
                                output_state.last_cursor_signature = cursor_signature.clone();
                                output_state.reticle_pressed = reticle_pressed;
                                frame_submitted = true;
                            }
                        }
                    }
                    Err(error) => {
                        warn!(%error, connector = %name, "render_frame failed");
                        output_state.in_flight_lock = None;
                        output_state.last_cursor_signature = None;
                        need_retry = true;
                    }
                }
                if frame_submitted {
                    output_state.cursor_only_pending = cursor_only;
                }
                if frame_submitted
                    && let Some(perf) = self.perf.as_mut()
                {
                    perf.reticle_merged +=
                        u64::from(!cursor_only && output_state.reticle_window.armed);
                    perf.frames_queued += 1;
                    perf.cursor_only += u64::from(cursor_only);
                    perf.keymap_visible += u64::from(state.has_visible_layer("delima-keymapper"));
                    perf.scanout_eligible += u64::from(can_scanout);
                    perf.overlay_planes_used += overlay_planes;
                }
            }
            if let (Some(perf), Some(start)) = (self.perf.as_mut(), render_start) {
                perf.max_render = perf.max_render.max(start.elapsed());
            }
            if need_retry {
                self.schedule_frame_retry();
            }
        }
    }

    /// Handles a VBlank for the CRTC that submitted the frame.
    fn on_vblank(
        &mut self,
        crtc: crtc::Handle,
        metadata: Option<DrmEventMetadata>,
        state: &mut State,
    ) {
        if let Some(perf) = self.perf.as_mut() {
            perf.record_vblank(Instant::now());
        }
        let name = self
            .outputs
            .iter()
            .find(|(_, output_state)| output_state.crtc == crtc)
            .map(|(name, _)| name.clone());
        let Some(name) = name else {
            return;
        };
        let animating = state.is_camera_animating() || state.is_window_animating();
        let Some(mut output_state) = self.outputs.remove(&name) else {
            return;
        };
        let had_frame = output_state.submitted;
        if output_state.cursor_only_pending
            && output_state.scene_dirty
            && let Some(perf) = self.perf.as_mut()
        {
            perf.scene_behind_cursor += 1;
        }
        output_state.cursor_only_pending = false;
        output_state.reticle_window = if had_frame
            && !output_state.pending_tearing
            && state.keymapper_touch_reticle().is_some()
            && state.fullscreen_active()
            && output_state.mode.refresh > 0
        {
            let lag = match metadata.map(|meta| meta.time) {
                Some(DrmEventTime::Monotonic(time)) => {
                    let now: Duration = Clock::<Monotonic>::new().now().into();
                    now.saturating_sub(time)
                }
                _ => Duration::ZERO,
            };
            ReticleWindow::after_flip(Instant::now(), output_state.mode.refresh, lag)
        } else {
            ReticleWindow::default()
        };
        output_state.submitted = false;
        let lock_metadata = output_state.in_flight_lock.take();
        // The async flip framebuffer is only free to destroy once the flip
        // actually retired.
        output_state.async_flip_fb = None;
        let vrr_enabled = output_state.compositor.vrr_enabled();
        let retired_queued = vblank_retires_compositor_frame(&mut output_state.frame_queued);
        let queued_retirement_ok = if retired_queued {
            match output_state.compositor.frame_submitted() {
                Ok(Some(())) => true,
                Ok(None) => {
                    warn!(
                        connector = %output_state.name,
                        crtc = ?output_state.connector,
                        "frame_submitted found no pending frame"
                    );
                    false
                }
                Err(error) => {
                    warn!(
                        %error,
                        connector = %output_state.name,
                        crtc = ?output_state.connector,
                        "frame_submitted failed"
                    );
                    false
                }
            }
        } else {
            false
        };
        if retired_queued {
            let mode = if vrr_enabled {
                PresentationMode::Vrr
            } else if output_state.last_direct_scanout {
                PresentationMode::DirectScanout
            } else {
                PresentationMode::Composited
            };
            state.record_presented_frame(Instant::now(), mode);
        }
        let pending_tearing = output_state.pending_tearing;
        output_state.pending_tearing = false;
        if let Some(mut feedback) = output_state.pending_presentation.take() {
            let (time, refresh, seq, flags) = presentation_timing(
                metadata,
                output_state.mode.refresh,
                vrr_enabled,
                pending_tearing,
                &mut output_state.vblank_seq,
            );
            feedback.presented(
                smithay::utils::Time::<smithay::utils::Monotonic>::from(time),
                refresh,
                seq,
                flags,
            );
        }
        // A running animation needs another frame even with no client damage.
        if animating {
            output_state.scene_dirty = true;
        }
        let retired_submission = if !had_frame {
            None
        } else if retired_queued {
            queued_retirement_ok.then_some(FrameSubmissionKind::Queued)
        } else if pending_tearing {
            Some(FrameSubmissionKind::AsyncFlip)
        } else {
            None
        };
        let pending_transition = state.session_lock_pending_transition(&output_state.output);
        if let Some(transition) =
            retiring_lock_transition(lock_metadata, retired_submission, pending_transition)
        {
            state.lock_confirm_output(&output_state.output, transition);
        }
        self.outputs.insert(name, output_state);
    }

    /// Applies every pending seat event.
    fn drain_seat_events(&mut self) {
        let Some(receiver) = self.session_rx.as_mut() else {
            return;
        };
        // `Channel::try_recv` yields the payload directly; closure is reported
        // by the same `TryRecvError` the standard channel uses.
        let mut events: Vec<SessionEvent> = Vec::new();
        while let Ok(event) = receiver.try_recv() {
            events.push(event);
        }
        for event in events {
            match event {
                SessionEvent::PauseSession => self.set_paused(true),
                SessionEvent::ActivateSession => self.set_paused(false),
            }
        }
    }

    /// Applies every pending udev event: connector hotplug.
    ///
    /// A change on the primary DRM card means a connector was plugged or
    /// unplugged, so the connector list is re-read and outputs are created or
    /// removed to match. Only this device is watched: another card's hotplug
    /// does not change what this compositor scans out.
    fn drain_udev_events(&mut self, display: &mut Display<State>, state: &mut State) {
        let Some(receiver) = self.udev_rx.as_mut() else {
            return;
        };
        let mut events: Vec<UdevEvent> = Vec::new();
        while let Ok(event) = receiver.try_recv() {
            events.push(event);
        }
        if events.is_empty() {
            return;
        }
        for event in &events {
            match event {
                UdevEvent::Changed { device_id } => debug!(device_id, "DRM device changed"),
                UdevEvent::Added { device_id, path } => {
                    info!(device_id, path = %path.display(), "DRM device added")
                }
                UdevEvent::Removed { device_id } => info!(device_id, "DRM device removed"),
            }
        }
        self.rescan_connectors(display, state);
    }

    /// Re-reads the connector list and reconciles the live outputs with it.
    fn rescan_connectors(&mut self, display: &mut Display<State>, state: &mut State) {
        let Ok(connected) = self.enumerate_connectors() else {
            warn!("failed to re-enumerate connectors");
            return;
        };
        let mut present: Vec<String> = Vec::new();
        for handle in connected {
            let Ok(info) = self.device.get_connector(handle, false) else {
                continue;
            };
            present.push(connector_name(&info));
        }

        // Unplug first: a removed connector must release its CRTC before a new
        // one can claim it.
        let gone: Vec<String> = self
            .outputs
            .keys()
            .filter(|name| !present.contains(name))
            .cloned()
            .collect();
        for name in &gone {
            // Unmap from the space first: the output's `wl_output` global is
            // withdrawn by `remove_output`, and the space must stop drawing it
            // in the same step.
            if let Some(output_state) = self.outputs.get(name) {
                let output = output_state.output.clone();
                state.space_mut().unmap_output(&output);
            }
            self.remove_output(name, &display.handle());
        }

        for handle in self.enumerate_connectors().unwrap_or_default() {
            let Ok(info) = self.device.get_connector(handle, false) else {
                continue;
            };
            let name = connector_name(&info);
            if self.outputs.contains_key(&name) {
                continue;
            }
            match self.add_output(handle, &display.handle()) {
                Ok(()) => {
                    if let Some(output_state) = self.outputs.get(&name) {
                        // `add_output` already registered the `wl_output`
                        // global; the space only needs to start drawing it.
                        let location = output_state.location;
                        let output = output_state.output.clone();
                        state.space_mut().map_output(&output, location);
                    }
                    info!(connector = %name, "hotplug: output mapped");
                }
                Err(error) => warn!(%error, connector = %name, "hotplug: output failed"),
            }
        }

        // The workspace ring pans one output at a time, so it is sized to the
        // *largest* monitor in the new layout: a ring sized for the smallest
        // would clip a window snapped to the right half of a bigger one.
        let placements = self.layout.placements();
        let (ring_width, ring_height) = crate::kms_modes::largest_output(&placements);
        let total_width = crate::kms_modes::layout_width(&placements);
        debug_assert!(total_width >= ring_width);
        state.reconcile_output_work_area(ring_width.max(1), ring_height.max(1));
        // A hot-plug or unplug changed the primary's placement; while the
        // user never touched the pointer, the initial position follows.
        state.recenter_initial_pointer();
        state.mark_ipc_dirty();
        self.publish_monitors(state);
        for output_state in self.outputs.values_mut() {
            output_state.scene_dirty = true;
        }
        self.scene.invalidate();
    }

    /// Performs a pending virtual-terminal switch.
    ///
    /// `Ctrl+Alt+Fn` only records the request: the seat must change VT from the
    /// loop, before any client dispatch, so the switch happens between frames.
    fn drain_vt_request(&mut self) {
        let Some(vt) = self.pending_vt.take() else {
            return;
        };
        info!(vt, paused = self.paused, "switching virtual terminal now");
        if let Err(error) = self.session.change_vt(vt) {
            warn!(%error, vt, "failed to change virtual terminal");
        }
    }

    /// Applies every pending DRM event, returning whether a VBlank fired.
    fn drain_drm_events(&mut self, state: &mut State) -> bool {
        let Some(receiver) = self.drm_rx.as_mut() else {
            return false;
        };
        let mut events: Vec<(DrmEvent, Option<DrmEventMetadata>)> = Vec::new();
        while let Ok(event) = receiver.try_recv() {
            events.push(event);
        }
        let mut vblank_fired = false;
        for (event, metadata) in events {
            match event {
                DrmEvent::VBlank(crtc) => {
                    self.on_vblank(crtc, metadata, state);
                    vblank_fired = true;
                }
                DrmEvent::Error(error) => warn!(%error, "DRM event error"),
            }
        }
        vblank_fired
    }

    /// Handles a session pause or activation.
    fn set_paused(&mut self, paused: bool) {
        if self.paused == paused {
            return;
        }
        self.paused = paused;
        if paused {
            // Dropping DRM master hands the display to the VT. libinput must
            // be suspended *before* the kernel revokes the device fds, or its
            // handles are closed underneath a live context and never reopen.
            info!("session paused; releasing DRM master and suspending input");
            // `libinput_suspend` returns void: closing the devices cannot
            // fail, and the context stays valid for `resume`.
            if let Some(libinput) = self.libinput.as_mut() {
                libinput.suspend();
            }
            self.device.pause();
            for output_state in self.outputs.values_mut() {
                output_state.cancel_in_flight_frame();
            }
        } else {
            info!("session activated; restoring outputs");
            if let Err(error) = self.device.activate(false) {
                warn!(%error, "failed to reactivate DRM device");
            }
            // Resuming reopens every device through the seat: without it the
            // keyboard and pointer stay dead until the compositor restarts.
            if let Some(libinput) = self.libinput.as_mut()
                && libinput.resume().is_err()
            {
                warn!("failed to resume libinput");
            }
            // The other VT overwrote the screen, so every output must be fully
            // redrawn and re-moded.
            for output_state in self.outputs.values_mut() {
                output_state.scene_dirty = true;
                output_state.cancel_in_flight_frame();
                output_state.last_cursor_signature = None;
                let _ = output_state.compositor.reset_state();
            }
            self.scene.invalidate();
        }
    }

    /// Releases the seat and the DRM device cleanly.
    fn shutdown(&mut self) {
        info!("releasing DRM master and closing seat");
        for (_, mut output_state) in self.outputs.drain() {
            let _ = output_state.compositor.reset_state();
        }
        self.device.pause();
        // The seat is about to go away: close the input devices explicitly
        // instead of letting the context be dropped mid-syscall.
        if let Some(libinput) = self.libinput.as_mut() {
            libinput.suspend();
        }
    }
}

/// Write end of the signal self-pipe, set once by `setup_signals`.
static WAKE_FD: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

/// Async-signal-safe SIGINT/SIGTERM handler: one `write(2)`, nothing else.
extern "C" fn signal_wake(_signal: libc::c_int) {
    let fd = WAKE_FD.load(std::sync::atomic::Ordering::Relaxed);
    if fd >= 0 {
        // SAFETY: `fd` is the write end of the self-pipe, opened before the
        // handler was installed and never closed while it can fire. `write` is
        // async-signal-safe; a short write or `EAGAIN` is fine, the loop only
        // needs to wake once.
        unsafe {
            let byte = 1u8;
            let _ = libc::write(fd, std::ptr::from_ref(&byte).cast(), 1);
        }
    }
}

/// Reads the connector's advertised modes into the pure `KmsMode` form.
fn read_modes(info: &connector::Info) -> Vec<KmsMode> {
    info.modes()
        .iter()
        .map(|mode| {
            let (width, height) = mode.size();
            let refresh = (mode.vrefresh() as i32) * 1000;
            let size = (i32::from(width), i32::from(height));
            // Interlace is a `ModeFlags` bit, not a `ModeTypeFlags` one.
            let mut kms_mode = if mode.flags().contains(control::ModeFlags::INTERLACE) {
                KmsMode::interlaced(size, refresh)
            } else {
                KmsMode::progressive(size, refresh)
            };
            if mode.mode_type().contains(control::ModeTypeFlags::PREFERRED) {
                kms_mode = kms_mode.preferred();
            }
            kms_mode
        })
        .collect()
}

/// The kernel's own mode struct matching a picked [`KmsMode`].
fn drm_mode_for(info: &connector::Info, chosen: KmsMode) -> Option<control::Mode> {
    info.modes()
        .iter()
        .find(|mode| {
            let (width, height) = mode.size();
            (i32::from(width), i32::from(height)) == (chosen.mode.size.w, chosen.mode.size.h)
                && (mode.vrefresh() as i32) * 1000 == chosen.mode.refresh
        })
        .copied()
}

/// Output scale from a milli-unit value, clamped to the supported range.
fn scale_for_milli(scale_milli: u32) -> Scale {
    let milli = scale_milli.clamp(
        crate::monitors::MIN_SCALE_MILLI,
        crate::monitors::MAX_SCALE_MILLI,
    );
    if milli % 1000 == 0 {
        Scale::Integer((milli / 1000) as i32)
    } else {
        Scale::Fractional(f64::from(milli) / 1000.0)
    }
}

/// The connector's name, e.g. `HDMI-A-1`.
fn connector_name(info: &connector::Info) -> String {
    format!("{}-{}", connector_kind(info), info.interface_id())
}

/// The connector class as the kernel spells it (`HDMI-A`, `DP`, `eDP`).
fn connector_kind(info: &connector::Info) -> String {
    info.interface().as_str().to_owned()
}

/// A best-effort make for a connector.
///
/// KMS exposes no vendor string, so the connector class is the most honest
/// thing to report; EDID parsing for display settings lives in `delima-shell`,
/// where it is actually needed.
fn connector_make(name: &str) -> String {
    name.split('-').next().unwrap_or("DRM").to_owned()
}

/// A best-effort model for a connector, from EDID when the kernel exposes it.
fn connector_model(_info: &connector::Info, name: &str) -> String {
    // `drm` 0.14 exposes no EDID blob, so it is read from sysfs, which is where
    // the kernel publishes the connector's EDID verbatim.
    sysfs_edid(name)
        .and_then(|edid| edid_model(&edid))
        .unwrap_or_else(|| name.to_owned())
}

/// Reads `/sys/class/drm/<connector>/edid` for a connector.
fn sysfs_edid(connector: &str) -> Option<Vec<u8>> {
    std::fs::read(format!("/sys/class/drm/{connector}/edid"))
        .ok()
        .filter(|bytes| !bytes.is_empty())
}

/// Extracts the monitor name descriptor from raw EDID bytes.
///
/// EDID stores the model in an 18-byte descriptor block tagged `0xFC`; the
/// payload is a 13-byte, newline-terminated ASCII string.
#[must_use]
pub fn edid_model(edid: &[u8]) -> Option<String> {
    if edid.len() < 128 || !edid.starts_with(&[0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00]) {
        return None;
    }
    for block in edid.chunks_exact(18) {
        if block[0] == 0x00 && block[1] == 0x00 && block[3] == 0xfc {
            let text: Vec<u8> = block[5..18]
                .iter()
                .copied()
                .take_while(|byte| *byte != 0x0a && *byte != 0x00)
                .collect();
            let model = String::from_utf8_lossy(&text).trim().to_owned();
            if !model.is_empty() {
                return Some(model);
            }
        }
    }
    None
}

/// Names of every connector the device exposes, for the startup log.
fn enumerate_connector_names(device: &DrmDevice) -> Vec<String> {
    let Ok(resources) = device.resource_handles() else {
        return Vec::new();
    };
    resources
        .connectors()
        .iter()
        .filter_map(|handle| device.get_connector(*handle, false).ok())
        .map(|info| {
            let name = connector_name(&info);
            if info.state() == connector::State::Connected {
                name
            } else {
                format!("{name}(disconnected)")
            }
        })
        .collect()
}

/// Probes plane and API capabilities for the startup log and frame flags.
fn probe_capabilities(device: &DrmDevice) -> HardwareCapabilities {
    // `DrmDevice` already enables atomic + universal planes while opening (its
    // own constructor does it), so the flag is read from the surface API
    // instead of re-setting a capability.
    let atomic = device
        .resource_handles()
        .ok()
        .and_then(|resources| resources.crtcs().first().copied())
        .and_then(|crtc| device.planes(&crtc).ok())
        .is_some();
    // Plane counts come from Smithay's own probe: it already handles the
    // `UniversalPlanes` capability, z-position and per-CRTC filtering.
    let mut overlay = 0usize;
    let mut cursor = 0usize;
    if let Ok(resources) = device.resource_handles()
        && let Some(crtc) = resources.crtcs().first()
        && let Ok(planes) = device.planes(crtc)
    {
        overlay = planes.overlay.len();
        cursor = planes.cursor.len();
    }
    capabilities(atomic, overlay, cursor, cursor > 0, 0)
}

/// What an async page-flip attempt did.
enum AsyncFlipOutcome {
    /// The kernel accepted the flip; the imported framebuffer must stay alive
    /// until the VBlank retires it.
    Submitted(GbmFramebuffer),
    /// The driver or connector rejected async flips (EINVAL/unsupported): the
    /// caller falls back to the synchronous atomic flip and caches the
    /// rejection for the session.
    Unsupported(std::io::Error),
    /// The frame could not be expressed as a primary-plane async flip (e.g. a
    /// composited swapchain buffer); fall back without caching rejection.
    NotApplicable,
}

/// Whether `err` means the driver/connector refuses async page flips.
#[must_use]
pub fn is_unsupported_async_flip(err: &std::io::Error) -> bool {
    if matches!(
        err.raw_os_error(),
        Some(code)
            if code == libc::EINVAL
                || code == libc::ENOTSUP
                || code == libc::EOPNOTSUPP
                || code == libc::ENOSYS
    ) {
        return true;
    }
    matches!(err.kind(), ErrorKind::InvalidInput | ErrorKind::Unsupported)
}

/// A reticle bitmap change requires an atomic flip. Leave the slot open
/// for a game buffer until three quarters of the refresh period have passed.
/// Hardware moves bypass this entirely. The deadline is fixed at retirement
/// so a continuous stream of motion cannot postpone the fallback indefinitely.
#[derive(Default)]
struct ReticleWindow {
    deadline: Option<Instant>,
    armed: bool,
}

impl ReticleWindow {
    fn after_flip(now: Instant, refresh_mhz: i32, lag: Duration) -> Self {
        let budget = Duration::from_nanos(750_000_000_000 / refresh_mhz.max(1) as u64);
        Self {
            deadline: budget.checked_sub(lag).map(|remaining| now + remaining),
            armed: false,
        }
    }

    fn defer(&mut self, now: Instant, arm: impl FnOnce(Instant) -> bool) -> bool {
        let Some(deadline) = self.deadline.filter(|deadline| *deadline > now) else {
            return false;
        };
        self.armed = self.armed || arm(deadline);
        self.armed
    }
}

/// Whether the output can accept a scene frame or hardware cursor update.
#[must_use]
fn output_frame_ready(
    enabled: bool,
    submitted: bool,
    scene_dirty: bool,
    cursor_dirty: bool,
) -> bool {
    enabled && !submitted && (scene_dirty || cursor_dirty)
}

/// Whether VRR should be enabled for this frame.
///
/// - `Auto`: only while a clean fullscreen window is active and not tearing on
///   a `Supported` output, so leaving fullscreen disables VRR and keeps the
///   desktop and cursor smooth.
/// - `On`: keep VRR enabled whenever the output supports it (and the frame is
///   not an async tearing flip, which conflicts with adaptive timing).
/// - `Off`: never.
#[must_use]
pub fn desired_vrr(
    policy: VrrPolicy,
    support: VrrSupport,
    fullscreen_clean: bool,
    tearing: bool,
) -> bool {
    match policy {
        VrrPolicy::Off => false,
        VrrPolicy::On => support != VrrSupport::NotSupported && !tearing,
        VrrPolicy::Auto => support == VrrSupport::Supported && fullscreen_clean && !tearing,
    }
}

/// VBlank callbacks were already flushed before rendering. Otherwise
/// window/game frame callbacks wait until the output retires its frame, except
/// when outputs are idle or tearing is active.
fn needs_late_callbacks(vblank: bool, outputs_idle: bool, tearing: bool) -> bool {
    !vblank && (outputs_idle || tearing)
}

/// Presentation timing for one retired frame.
///
/// Uses the DRM VBlank metadata when available (real hardware clock and
/// sequence) and falls back to `CLOCK_MONOTONIC` plus the mode refresh
/// interval. A tearing frame omits the `Vsync` flag; a frame presented with
/// VRR reports a variable refresh interval.
#[must_use]
pub fn presentation_timing(
    metadata: Option<DrmEventMetadata>,
    refresh_mhz: i32,
    vrr_enabled: bool,
    tearing: bool,
    seq_counter: &mut u64,
) -> (Duration, Refresh, u64, wp_presentation_feedback::Kind) {
    let interval =
        Duration::from_nanos(1_000_000_000_000u64 / u64::from(refresh_mhz.max(1) as u32));
    let (time, hw_clock, seq) = match metadata {
        Some(meta) => {
            let seq = u64::from(meta.sequence);
            *seq_counter = seq;
            match meta.time {
                DrmEventTime::Monotonic(time) => (time, true, seq),
                DrmEventTime::Realtime(_) => {
                    let now: Duration = Clock::<Monotonic>::new().now().into();
                    (now, false, seq)
                }
            }
        }
        None => {
            *seq_counter = seq_counter.wrapping_add(1);
            let now: Duration = Clock::<Monotonic>::new().now().into();
            (now, false, *seq_counter)
        }
    };
    let mut flags = if tearing {
        wp_presentation_feedback::Kind::empty()
    } else {
        wp_presentation_feedback::Kind::Vsync
    };
    if hw_clock {
        flags |=
            wp_presentation_feedback::Kind::HwClock | wp_presentation_feedback::Kind::HwCompletion;
    }
    let refresh = if vrr_enabled {
        Refresh::variable(interval)
    } else {
        Refresh::fixed(interval)
    };
    (time, refresh, seq, flags)
}

/// Issues an asynchronous atomic page flip for a direct-scanout primary-plane
/// element.
///
/// `DrmCompositor` has no async-flip entry point, so the primary plane's
/// properties are programmed directly from the client's dmabuf. On success the
/// prepared `DrmCompositor` frame is left untouched (it is dropped by the next
/// `render_frame`), and the returned framebuffer is retained until VBlank.
fn try_async_flip(
    output_state: &mut OutputState,
    primary: &PrimaryPlaneElement<
        '_,
        smithay::backend::allocator::gbm::GbmBuffer,
        GbmFramebuffer,
        crate::scene::UiElement,
    >,
    renderer: &mut GlesRenderer,
    gbm: &GbmDevice<DrmDeviceFd>,
    mode: Size<i32, Physical>,
) -> AsyncFlipOutcome {
    let PrimaryPlaneElement::Element(element) = primary else {
        return AsyncFlipOutcome::NotApplicable;
    };
    let props = &output_state.primary_props;
    if !props.is_complete() {
        return AsyncFlipOutcome::NotApplicable;
    }
    let element = *element;
    let Some(UnderlyingStorage::Wayland(buffer)) = element.underlying_storage(renderer) else {
        return AsyncFlipOutcome::NotApplicable;
    };
    let Ok(dmabuf) = get_dmabuf(buffer) else {
        return AsyncFlipOutcome::NotApplicable;
    };
    let drm = output_state.compositor.surface().device_fd().clone();
    let fb = match smithay::backend::drm::gbm::framebuffer_from_dmabuf(
        &drm, gbm, dmabuf, false, false,
    ) {
        Ok(fb) => fb,
        Err(_) => return AsyncFlipOutcome::NotApplicable,
    };
    let crtc = output_state.crtc;
    let plane = output_state.compositor.plane();
    let size = dmabuf.size();
    let mut req = AtomicModeReq::new();
    let mut set = |handle: Option<property::Handle>, value: property::Value<'_>| {
        if let Some(handle) = handle {
            req.add_property(plane, handle, value);
        }
    };
    set(props.crtc_id, property::Value::CRTC(Some(crtc)));
    set(
        props.fb_id,
        property::Value::Framebuffer(Some(*fb.as_ref())),
    );
    set(props.src_x, property::Value::UnsignedRange(0));
    set(props.src_y, property::Value::UnsignedRange(0));
    set(
        props.src_w,
        property::Value::UnsignedRange((size.w.max(1) as u64) << 16),
    );
    set(
        props.src_h,
        property::Value::UnsignedRange((size.h.max(1) as u64) << 16),
    );
    set(props.crtc_x, property::Value::SignedRange(0));
    set(props.crtc_y, property::Value::SignedRange(0));
    set(
        props.crtc_w,
        property::Value::UnsignedRange(mode.w.max(1) as u64),
    );
    set(
        props.crtc_h,
        property::Value::UnsignedRange(mode.h.max(1) as u64),
    );
    set(props.rotation, property::Value::Bitmask(1));
    set(props.alpha, property::Value::UnsignedRange(0xffff));
    set(props.in_fence_fd, property::Value::SignedRange(-1));
    let flags = AtomicCommitFlags::PAGE_FLIP_EVENT
        | AtomicCommitFlags::NONBLOCK
        | AtomicCommitFlags::PAGE_FLIP_ASYNC;
    match drm.atomic_commit(flags, req) {
        Ok(()) => AsyncFlipOutcome::Submitted(fb),
        Err(error) if is_unsupported_async_flip(&error) => AsyncFlipOutcome::Unsupported(error),
        Err(_) => AsyncFlipOutcome::NotApplicable,
    }
}

/// Consumes the queued-through-`DrmCompositor` marker for a retiring VBlank.
///
/// Returns `true` only when the retired frame was submitted via
/// `DrmCompositor::queue_frame` and therefore needs `frame_submitted()`. A raw
/// async page flip bypasses that internal state and must leave it untouched.
fn vblank_retires_compositor_frame(frame_queued: &mut bool) -> bool {
    std::mem::take(frame_queued)
}

/// Per-frame flags for one output.
///
/// `DrmCompositor` reads these as a permission list, not as a preference: a
/// plane may only be used when its flag is present, and an element that finds
/// no permitted plane is rendered into the primary buffer instead.
///
/// - Capable hardware (atomic API + negotiated scan-out modifiers) may hand an
///   opaque fullscreen client's buffer straight to the primary plane. The
///   cursor plane is kept in the set as well, so a mouse move is a plane
///   reposition rather than a full re-composite of the desktop.
/// - Capable = false keeps the default set: an assignment simply fails and the
///   frame is composed on the GPU, which is always correct.
#[must_use]
pub fn frame_flags(can_scanout_fullscreen: bool, hardware_cursor: bool) -> FrameFlags {
    let mut flags = FrameFlags::DEFAULT;
    if can_scanout_fullscreen {
        // ANY lets RGBA/ARGB8888 fullscreen clients (osu!lazer, Wine/XWayland)
        // still reach the primary plane when their buffer format differs from
        // the swapchain's XRGB8888.
        flags |=
            FrameFlags::ALLOW_PRIMARY_PLANE_SCANOUT | FrameFlags::ALLOW_PRIMARY_PLANE_SCANOUT_ANY;
    } else {
        flags.remove(FrameFlags::ALLOW_PRIMARY_PLANE_SCANOUT);
        flags.remove(FrameFlags::ALLOW_PRIMARY_PLANE_SCANOUT_ANY);
    }
    if hardware_cursor {
        flags |= FrameFlags::ALLOW_CURSOR_PLANE_SCANOUT;
    } else {
        flags.remove(FrameFlags::ALLOW_CURSOR_PLANE_SCANOUT);
    }
    flags
}

/// A cursor bitmap uploaded into a [`MemoryRenderBuffer`] carrying a stable
/// `Id` and `CommitCounter`, so `DrmCompositor` can reposition the cursor plane
/// instead of re-uploading it on every motion event.
struct CursorBitmap {
    buffer: MemoryRenderBuffer,
    /// Hotspot offset in logical pixels from the image's top-left corner.
    hotspot: Point<f64, Logical>,
    /// Explicit logical destination size, normalized from the theme image's
    /// nominal size to `XCURSOR_SIZE` logical pixels.
    size: Option<Size<i32, Logical>>,
    /// Source rectangle when the destination logical size scales the bitmap.
    src: Option<Rectangle<f64, Logical>>,
}

/// Named cursor images cached per `(icon, scale)`.
pub(crate) struct CursorCache {
    entries: HashMap<(CursorIcon, u64), CursorBitmap>,
    /// Compositor-drawn touch reticle bitmaps keyed by `(pressed, accent, scale)`.
    reticles: HashMap<(bool, [u8; 3], u64), CursorBitmap>,
    theme: Option<CursorTheme>,
    theme_loaded: bool,
    /// Uploads performed; one per `(icon, scale)` pair.
    #[cfg(test)]
    uploads: usize,
}

impl Default for CursorCache {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            reticles: HashMap::new(),
            theme: None,
            theme_loaded: false,
            #[cfg(test)]
            uploads: 0,
        }
    }
}

impl CursorCache {
    /// The cached bitmap for `icon` at `scale`, loading the XCursor theme on
    /// first use and falling back to the built-in arrow when absent.
    fn bitmap(&mut self, icon: CursorIcon, scale: f64) -> &CursorBitmap {
        let key = (icon, scale.to_bits());
        if !self.entries.contains_key(&key) {
            if !self.theme_loaded {
                self.theme_loaded = true;
                self.theme = load_cursor_theme();
            }
            let bitmap = build_cursor_bitmap(self.theme.as_ref(), icon, scale);
            self.entries.insert(key, bitmap);
            #[cfg(test)]
            {
                self.uploads += 1;
            }
        }
        self.entries.get(&key).expect("just inserted")
    }

    /// The cached compositor-drawn touch reticle for `(pressed, accent, scale)`.
    fn reticle_bitmap(&mut self, pressed: bool, accent: [u8; 3], scale: f64) -> &CursorBitmap {
        let key = (pressed, accent, scale.to_bits());
        if !self.reticles.contains_key(&key) {
            let bitmap = build_reticle_bitmap(pressed, accent, scale);
            self.reticles.insert(key, bitmap);
        }
        self.reticles.get(&key).expect("just inserted")
    }
}

/// Picks the configured/Adwaita/default XCursor theme, if any is installed.
fn load_cursor_theme() -> Option<CursorTheme> {
    let mut names = Vec::new();
    if let Ok(theme) = std::env::var("XCURSOR_THEME") {
        let theme = theme.trim();
        if !theme.is_empty() {
            names.push(theme.to_owned());
        }
    }
    names.push("Adwaita".to_owned());
    names.push("default".to_owned());
    for name in names {
        let theme = CursorTheme::load(&name);
        if theme.load_icon("left_ptr").is_some() || theme.load_icon("default").is_some() {
            return Some(theme);
        }
    }
    None
}

/// XCursor theme names for each `CursorIcon`, most specific first.
fn cursor_names(icon: CursorIcon) -> &'static [&'static str] {
    match icon {
        CursorIcon::Default => &["left_ptr", "default", "arrow"],
        CursorIcon::ContextMenu => &["context-menu", "left_ptr"],
        CursorIcon::Help => &["help", "question_arrow"],
        CursorIcon::Pointer => &["pointer", "hand2", "pointing_hand"],
        CursorIcon::Progress => &["progress", "left_ptr_watch"],
        CursorIcon::Wait => &["wait", "watch"],
        CursorIcon::Cell => &["cell", "crosshair"],
        CursorIcon::Crosshair => &["crosshair", "cross"],
        CursorIcon::Text => &["text", "xterm", "ibeam"],
        CursorIcon::VerticalText => &["vertical-text"],
        CursorIcon::Alias => &["alias", "dnd-link", "link"],
        CursorIcon::Copy => &["copy", "dnd-copy"],
        CursorIcon::Move => &["move", "fleur", "all-scroll"],
        CursorIcon::NoDrop => &["no-drop", "dnd-none", "crossed_circle"],
        CursorIcon::NotAllowed => &["not-allowed", "crossed_circle"],
        CursorIcon::Grab => &["grab", "openhand", "hand1"],
        CursorIcon::Grabbing => &["grabbing", "closedhand", "fleur"],
        CursorIcon::EResize => &["e-resize", "east_side", "right_side"],
        CursorIcon::NResize => &["n-resize", "north_side", "top_side"],
        CursorIcon::NeResize => &["ne-resize", "top_right_corner"],
        CursorIcon::NwResize => &["nw-resize", "top_left_corner"],
        CursorIcon::SResize => &["s-resize", "south_side", "bottom_side"],
        CursorIcon::SeResize => &["se-resize", "bottom_right_corner"],
        CursorIcon::SwResize => &["sw-resize", "bottom_left_corner"],
        CursorIcon::WResize => &["w-resize", "west_side", "left_side"],
        CursorIcon::EwResize => &["ew-resize", "sb_h_double_arrow", "left_right"],
        CursorIcon::NsResize => &["ns-resize", "sb_v_double_arrow", "top_bottom"],
        CursorIcon::NeswResize => &["nesw-resize", "fd_double_arrow"],
        CursorIcon::NwseResize => &["nwse-resize", "bd_double_arrow"],
        CursorIcon::ColResize => &["col-resize", "sb_h_double_arrow"],
        CursorIcon::RowResize => &["row-resize", "sb_v_double_arrow"],
        CursorIcon::AllScroll => &["all-scroll", "fleur"],
        CursorIcon::ZoomIn => &["zoom-in"],
        CursorIcon::ZoomOut => &["zoom-out"],
        CursorIcon::DndAsk => &["dnd-ask"],
        _ => &["left_ptr", "default"],
    }
}

#[derive(Clone)]
struct ThemeCursor {
    /// Nominal XCursor size (`image.size`), which may differ from the actual
    /// bitmap dimensions.
    size: i32,
    width: i32,
    height: i32,
    xhot: f64,
    yhot: f64,
    pixels: Vec<u8>,
}

/// Nominal cursor size in logical pixels (`XCURSOR_SIZE`, default 24).
fn cursor_logical_size() -> i32 {
    std::env::var("XCURSOR_SIZE")
        .ok()
        .and_then(|value| value.trim().parse::<i32>().ok())
        .filter(|size| *size > 0)
        .unwrap_or(24)
}

fn load_theme_cursor(theme: &CursorTheme, icon: CursorIcon, target: u32) -> Option<ThemeCursor> {
    for name in cursor_names(icon)
        .iter()
        .chain(cursor_names(CursorIcon::Default).iter())
    {
        let Some(path) = theme.load_icon(name) else {
            continue;
        };
        let Ok(bytes) = std::fs::read(path) else {
            continue;
        };
        let Some(images) = xcursor::parser::parse_xcursor(&bytes) else {
            continue;
        };
        let Some(image) = images.into_iter().min_by_key(|image| {
            let size_diff = (i64::from(image.size) - i64::from(target)).abs();
            let width_diff = (i64::from(image.width) - i64::from(target)).abs();
            (size_diff, width_diff)
        }) else {
            continue;
        };
        if image.width == 0 || image.height == 0 {
            continue;
        }
        return Some(ThemeCursor {
            size: image.size.max(1) as i32,
            width: image.width as i32,
            height: image.height as i32,
            xhot: image.xhot as f64,
            yhot: image.yhot as f64,
            pixels: image.pixels_rgba,
        });
    }
    None
}

fn build_cursor_bitmap(theme: Option<&CursorTheme>, icon: CursorIcon, scale: f64) -> CursorBitmap {
    let nominal_logical = cursor_logical_size();
    let pixel_scale = scale.round().max(1.0) as i32;
    let target = (nominal_logical * pixel_scale.max(1)).max(1) as u32;
    if let Some(theme) = theme
        && let Some(image) = load_theme_cursor(theme, icon, target)
    {
        return theme_cursor_bitmap(image, nominal_logical);
    }
    let image = arrow_cursor();
    let buffer = MemoryRenderBuffer::from_slice(
        &image.pixels,
        Fourcc::Argb8888,
        (image.width, image.height),
        1,
        Transform::Normal,
        None,
    );
    let ratio = f64::from(nominal_logical.max(1)) / f64::from(image.width.max(1));
    CursorBitmap {
        buffer,
        hotspot: Point::from((image.xhot * ratio, image.yhot * ratio)),
        size: Some(Size::from((nominal_logical.max(1), nominal_logical.max(1)))),
        src: None,
    }
}

/// Builds a cursor bitmap whose logical destination size and hotspot are
/// normalized to `nominal_logical` logical pixels.
///
/// An XCursor theme may return an image whose nominal `image.size` differs
/// from the requested `nominal_logical * scale` (for example a 32px or 48px
/// asset on a 1x display). The destination size and hotspot use the same
/// `nominal_logical / image.size` ratio so the cursor renders at the configured
/// logical size with its tip exactly on the pointer.
fn theme_cursor_bitmap(image: ThemeCursor, nominal_logical: i32) -> CursorBitmap {
    let ratio = f64::from(nominal_logical.max(1)) / f64::from(image.size.max(1));
    let logical_w = (f64::from(image.width) * ratio).round().max(1.0) as i32;
    let logical_h = (f64::from(image.height) * ratio).round().max(1.0) as i32;
    // Keep the buffer at scale 1 and carry the scale in the explicit
    // destination size. This avoids integer truncation when an XCursor image
    // dimension is not divisible by the output scale.
    let buffer = MemoryRenderBuffer::from_slice(
        &image.pixels,
        Fourcc::Argb8888,
        (image.width, image.height),
        1,
        Transform::Normal,
        None,
    );
    let hotspot = Point::from((image.xhot * ratio, image.yhot * ratio));
    CursorBitmap {
        buffer,
        hotspot,
        size: Some(Size::from((logical_w, logical_h))),
        src: Some(Rectangle::from_size(Size::from((
            f64::from(image.width),
            f64::from(image.height),
        )))),
    }
}

/// Hotspot of a client-supplied cursor surface, in logical surface coords.
///
/// By the `wl_pointer.set_cursor` spec, both the hotspot and `buffer_delta`
/// are already surface-local logical coordinates. Only the buffer offset is
/// subtracted; the surface `buffer_scale` must never divide them.
pub(crate) fn cursor_surface_hotspot(surface: &WlSurface) -> Point<f64, Logical> {
    use smithay::backend::renderer::utils::with_renderer_surface_state;
    use smithay::wayland::compositor::SurfaceAttributes;
    let hotspot = smithay::wayland::compositor::with_states(surface, |states| {
        states
            .data_map
            .get::<smithay::input::pointer::CursorImageSurfaceData>()
            .and_then(|attributes| attributes.lock().ok().map(|attributes| attributes.hotspot))
            .unwrap_or_else(|| Point::from((0, 0)))
    });
    let (committed_scale, buffer_offset) =
        smithay::wayland::compositor::with_states(surface, |states| {
            let mut cached = states.cached_state.get::<SurfaceAttributes>();
            let attrs = cached.current();
            (
                attrs.buffer_scale,
                attrs.buffer_delta.unwrap_or_else(|| Point::from((0, 0))),
            )
        });
    let buffer_scale = with_renderer_surface_state(surface, |state| state.buffer_scale())
        .unwrap_or(committed_scale)
        .max(1);
    adjust_surface_hotspot(hotspot, buffer_scale, buffer_offset)
}

/// Applies the committed buffer offset to a logical cursor hotspot.
///
/// `hotspot` and `buffer_delta` are already in surface-local logical
/// coordinates, so `buffer_scale` is deliberately not applied.
fn adjust_surface_hotspot(
    hotspot: Point<i32, Logical>,
    _buffer_scale: i32,
    buffer_offset: Point<i32, Logical>,
) -> Point<f64, Logical> {
    Point::from((
        f64::from(hotspot.x) - f64::from(buffer_offset.x),
        f64::from(hotspot.y) - f64::from(buffer_offset.y),
    ))
}

/// Rounds a cursor's top-left physical position once, so the GPU draw and the
/// DRM cursor plane agree on fractional pointer/hotspot coordinates.
fn cursor_element_location(
    pointer: Point<f64, Logical>,
    hotspot: Point<f64, Logical>,
    scale: f64,
) -> Point<i32, Physical> {
    (pointer - hotspot).to_physical(scale).to_i32_round()
}

/// Whether the pointer lies inside an output, comparing in physical pixels.
///
/// `local` is logical while the output mode is physical; using logical
/// coordinates against the physical mode incorrectly includes points past the
/// right/bottom edge on scaled outputs.
pub(crate) fn cursor_pointer_inside(
    local: Point<f64, Logical>,
    output_size: Size<i32, Physical>,
    scale: f64,
) -> bool {
    let physical = local.to_physical(scale);
    physical.x.is_finite()
        && physical.y.is_finite()
        && physical.x >= 0.0
        && physical.y >= 0.0
        && physical.x < f64::from(output_size.w)
        && physical.y < f64::from(output_size.h)
}

/// Render elements for the active cursor status, front-to-back.
pub(crate) fn cursor_elements(
    renderer: &mut GlesRenderer,
    status: &CursorImageStatus,
    pointer: Point<f64, Logical>,
    scale: f64,
    cache: &mut CursorCache,
    reticle: Option<TouchReticleState>,
) -> Vec<crate::scene::UiElement> {
    if let Some(reticle) = reticle {
        return reticle_cursor_elements(renderer, reticle, pointer, scale, cache);
    }
    match status {
        CursorImageStatus::Hidden => Vec::new(),
        CursorImageStatus::Named(icon) => {
            named_cursor_elements(renderer, *icon, pointer, scale, cache)
        }
        CursorImageStatus::Surface(surface) => {
            let hotspot = cursor_surface_hotspot(surface);
            let location = cursor_element_location(pointer, hotspot, scale);
            let elements = render_elements_from_surface_tree::<
                GlesRenderer,
                crate::scene::SurfaceElement,
            >(renderer, surface, location, scale, 1.0, Kind::Cursor);
            if elements.is_empty() {
                // A cursor surface can be committed one frame after
                // `set_cursor`; keep a visible arrow until it has pixels.
                named_cursor_elements(renderer, CursorIcon::Default, pointer, scale, cache)
            } else {
                elements
                    .into_iter()
                    .map(crate::scene::UiElement::from)
                    .collect()
            }
        }
    }
}

fn reticle_cursor_elements(
    renderer: &mut GlesRenderer,
    reticle: TouchReticleState,
    pointer: Point<f64, Logical>,
    scale: f64,
    cache: &mut CursorCache,
) -> Vec<crate::scene::UiElement> {
    let bitmap = cache.reticle_bitmap(reticle.pressed, reticle.accent_rgb, scale);
    let location = cursor_element_location(pointer, bitmap.hotspot, scale);
    MemoryRenderBufferRenderElement::from_buffer(
        renderer,
        location.to_f64(),
        &bitmap.buffer,
        Some(1.0),
        bitmap.src,
        bitmap.size,
        Kind::Cursor,
    )
    .map(|element| vec![crate::scene::UiElement::Ssd(element)])
    .unwrap_or_default()
}

/// Compositor-owned round accent touch reticle.
///
/// Hover: 20 px accent ring with a subtle dark halo and tiny center dot.
/// Pressed: high-opacity filled accent dot inside the same 20 px canvas.
/// Keeping one logical canvas and hotspot means press/release never changes
/// the cursor-plane dimensions or hotspot.
fn build_reticle_bitmap(pressed: bool, accent: [u8; 3], scale: f64) -> CursorBitmap {
    let logical_diameter: i32 = 20;
    let pixel_scale = scale.round().max(1.0);
    let pixel_diameter = (f64::from(logical_diameter) * pixel_scale).round().max(1.0) as i32;
    let s = pixel_diameter as f32 / logical_diameter as f32;
    let center = logical_diameter as f32 * 0.5;
    let mut pixels = vec![0u8; (pixel_diameter * pixel_diameter * 4) as usize];
    let halo = if pressed {
        [0, 0, 0, 96]
    } else {
        [0, 0, 0, 72]
    };
    let accent_color = [accent[0], accent[1], accent[2], 255];
    for y in 0..pixel_diameter {
        for x in 0..pixel_diameter {
            let lx = (x as f32 + 0.5) / s;
            let ly = (y as f32 + 0.5) / s;
            let radius = ((lx - center).powi(2) + (ly - center).powi(2)).sqrt();
            let index = ((y * pixel_diameter + x) * 4) as usize;
            let halo_radius = if pressed { 8.0 } else { 10.0 };
            let halo_cov = ((halo_radius - radius) * s + 0.5).clamp(0.0, 1.0);
            if halo_cov > 0.0 {
                blend_premultiplied(
                    &mut pixels[index..index + 4],
                    reticle_premultiply(halo, halo_cov),
                );
            }
            if pressed {
                let dot_cov = ((5.5 - radius) * s + 0.5).clamp(0.0, 1.0);
                if dot_cov > 0.0 {
                    blend_premultiplied(
                        &mut pixels[index..index + 4],
                        reticle_premultiply(accent_color, dot_cov),
                    );
                }
            } else {
                let outer = 9.2;
                let inner = 7.0;
                let ring_cov = ((outer - radius) * s + 0.5).clamp(0.0, 1.0)
                    * ((radius - inner) * s + 0.5).clamp(0.0, 1.0);
                if ring_cov > 0.0 {
                    blend_premultiplied(
                        &mut pixels[index..index + 4],
                        reticle_premultiply(accent_color, ring_cov),
                    );
                }
                let dot_cov = ((2.0 - radius) * s + 0.5).clamp(0.0, 1.0);
                if dot_cov > 0.0 {
                    blend_premultiplied(
                        &mut pixels[index..index + 4],
                        reticle_premultiply(accent_color, dot_cov),
                    );
                }
            }
        }
    }
    let buffer = MemoryRenderBuffer::from_slice(
        &pixels,
        Fourcc::Abgr8888,
        (pixel_diameter, pixel_diameter),
        1,
        Transform::Normal,
        None,
    );
    CursorBitmap {
        buffer,
        hotspot: Point::from((
            f64::from(logical_diameter) * 0.5,
            f64::from(logical_diameter) * 0.5,
        )),
        size: Some(Size::from((logical_diameter, logical_diameter))),
        src: Some(Rectangle::from_size(Size::from((
            f64::from(pixel_diameter),
            f64::from(pixel_diameter),
        )))),
    }
}

fn reticle_premultiply(color: [u8; 4], coverage: f32) -> [u8; 4] {
    let alpha = (f32::from(color[3]) / 255.0) * coverage.clamp(0.0, 1.0);
    [
        (f32::from(color[0]) * alpha).round() as u8,
        (f32::from(color[1]) * alpha).round() as u8,
        (f32::from(color[2]) * alpha).round() as u8,
        (alpha * 255.0).round() as u8,
    ]
}

fn blend_premultiplied(dst: &mut [u8], src: [u8; 4]) {
    let inverse = 1.0 - f32::from(src[3]) / 255.0;
    for (channel, source) in src.into_iter().enumerate() {
        dst[channel] = (f32::from(source) + f32::from(dst[channel]) * inverse)
            .round()
            .clamp(0.0, 255.0) as u8;
    }
}

fn named_cursor_elements(
    renderer: &mut GlesRenderer,
    icon: CursorIcon,
    pointer: Point<f64, Logical>,
    scale: f64,
    cache: &mut CursorCache,
) -> Vec<crate::scene::UiElement> {
    let bitmap = cache.bitmap(icon, scale);
    let location = cursor_element_location(pointer, bitmap.hotspot, scale);
    MemoryRenderBufferRenderElement::from_buffer(
        renderer,
        location.to_f64(),
        &bitmap.buffer,
        Some(1.0),
        bitmap.src,
        bitmap.size,
        Kind::Cursor,
    )
    .map(|element| vec![crate::scene::UiElement::Ssd(element)])
    .unwrap_or_default()
}

/// A cursor bitmap ready for the GPU (fallback arrow).
struct CursorImage {
    width: i32,
    height: i32,
    xhot: f64,
    yhot: f64,
    /// RGBA8, row-major, top-down.
    pixels: Vec<u8>,
}

/// Rasterises the arrow cursor used when no XCursor theme is installed or the
/// theme lacks the requested icon.
fn arrow_cursor() -> CursorImage {
    const SIZE: i32 = 24;
    let mut pixels = vec![0u8; (SIZE * SIZE * 4) as usize];
    for y in 0..SIZE {
        // The arrow's leading edge runs from the top-left corner down to the
        // middle, then back up to the tail: width grows with `y` until the
        // barb, then collapses.
        let edge = if y < 16 { y + 1 } else { 32 - y };
        for x in 0..edge.max(0) {
            let index = ((y * SIZE + x) * 4) as usize;
            // A 1px dark outline keeps the white fill readable on light windows.
            let outline = x == 0 || y == 0 || x == edge - 1;
            let (r, g, b) = if outline {
                (32, 32, 32)
            } else {
                (245, 245, 245)
            };
            pixels[index] = r;
            pixels[index + 1] = g;
            pixels[index + 2] = b;
            pixels[index + 3] = 255;
        }
    }
    CursorImage {
        width: SIZE,
        height: SIZE,
        xhot: 0.0,
        yhot: 0.0,
        pixels,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Regression: the capture used to compare the logical pointer against a
    /// physical mode size, so a 1.5x panel claimed ~1.5x its real width and a
    /// click on the neighbour captured the wrong monitor.
    #[test]
    fn screenshot_picks_the_output_the_logical_pointer_is_on() {
        // Left panel: 2560x1440 at 1.5x -> 1707x960 logical.
        let left = ScreenshotOutput {
            location: Point::from((0, 0)),
            size: (2560, 1440).into(),
            scale: 1.5,
        };
        // Right panel: 1920x1080 at 1x, starting where the left one ends.
        let right = ScreenshotOutput {
            location: Point::from((1707, 0)),
            size: (1920, 1080).into(),
            scale: 1.0,
        };
        let outputs = [right, left];

        // Inside the left panel near its right edge, but past the 1.5x
        // physical width: still the left output.
        assert_eq!(
            screenshot_output(Point::from((1600.0, 900.0)), &outputs),
            Some((Point::from((0, 0)), (2560, 1440).into()))
        );
        // Just past the left panel's logical right edge: the right output.
        assert_eq!(
            screenshot_output(Point::from((1708.0, 10.0)), &outputs),
            Some((Point::from((1707, 0)), (1920, 1080).into()))
        );
        // Off every output: the first by position, never the pointer's guess.
        assert_eq!(
            screenshot_output(Point::from((-5.0, -5.0)), &outputs),
            Some((Point::from((0, 0)), (2560, 1440).into()))
        );
        assert_eq!(screenshot_output(Point::from((0.0, 0.0)), &[]), None);
    }

    #[test]
    fn edid_model_is_read_from_the_descriptor_block() {
        let mut edid = vec![0u8; 128];
        edid[..8].copy_from_slice(&[0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00]);
        // Descriptor blocks start at offset 54; tag 0xFC carries the name.
        let block = 54;
        edid[block + 3] = 0xfc;
        let name = b"DELIMA X24\n  ";
        edid[block + 5..block + 5 + name.len()].copy_from_slice(name);
        assert_eq!(edid_model(&edid).as_deref(), Some("DELIMA X24"));
    }

    #[test]
    fn edid_model_rejects_non_edid_data() {
        assert_eq!(edid_model(&[0u8; 64]), None);
        assert_eq!(edid_model(b"not an edid at all"), None);
    }

    #[test]
    fn the_arrow_cursor_is_inside_the_smallest_cursor_plane() {
        // 64x64 is the smallest plane size any DRM driver reports; a bigger
        // arrow would be rejected by the compositor on those devices.
        let arrow = arrow_cursor();
        assert!(arrow.width > 0 && arrow.width <= 64);
        assert!(arrow.height > 0 && arrow.height <= 64);
        assert_eq!(
            arrow.pixels.len(),
            (arrow.width * arrow.height * 4) as usize,
            "one RGBA8 word per pixel"
        );
        // Fully opaque body, transparent margin: a cursor must not have a
        // semi-transparent border or it ghosts on movement.
        let alpha: Vec<u8> = arrow.pixels.chunks_exact(4).map(|p| p[3]).collect();
        assert!(alpha.iter().any(|a| *a == 255));
        assert!(alpha.iter().any(|a| *a == 0));
    }

    #[test]
    fn named_cursors_map_to_xcursor_theme_names() {
        assert_eq!(cursor_names(CursorIcon::Default)[0], "left_ptr");
        assert_eq!(cursor_names(CursorIcon::Text)[0], "text");
        assert_eq!(cursor_names(CursorIcon::Pointer)[0], "pointer");
        assert_eq!(cursor_names(CursorIcon::EwResize)[0], "ew-resize");
        // With no theme at all the built-in arrow is a valid fallback bitmap.
        let bitmap = build_cursor_bitmap(None, CursorIcon::Default, 1.0);
        assert!(bitmap.size.is_some());
        assert_eq!(bitmap.hotspot, Point::from((0.0, 0.0)));
    }

    #[test]
    fn connector_make_never_invents_a_vendor() {
        assert_eq!(connector_make("HDMI-A-1"), "HDMI");
        assert_eq!(connector_make("DP-2"), "DP");
        assert_eq!(connector_make("eDP-1"), "eDP");
    }

    /// The flags are a permission list: a capable device gets scan-out, and
    /// the inverted pairing (`DEFAULT` when capable) is what turned every
    /// fullscreen client on bare metal into a composed frame.
    #[test]
    fn scanout_flags_follow_the_capability() {
        let capable = frame_flags(true, true);
        assert!(
            capable.contains(FrameFlags::ALLOW_PRIMARY_PLANE_SCANOUT),
            "a capable device must be allowed to scan out a fullscreen client"
        );
        assert!(
            capable.contains(FrameFlags::ALLOW_PRIMARY_PLANE_SCANOUT_ANY),
            "RGBA/ARGB8888 fullscreen games must qualify for primary-plane scanout"
        );
        assert!(
            capable.contains(FrameFlags::ALLOW_CURSOR_PLANE_SCANOUT),
            "the cursor keeps its own plane"
        );
        // A desktop frame (no fullscreen) on hardware-cursor devices must keep
        // the cursor plane permission instead of dropping back to DEFAULT.
        let desktop = frame_flags(false, true);
        assert!(desktop.contains(FrameFlags::ALLOW_CURSOR_PLANE_SCANOUT));
        assert!(!desktop.contains(FrameFlags::ALLOW_PRIMARY_PLANE_SCANOUT));
        assert!(!desktop.contains(FrameFlags::ALLOW_PRIMARY_PLANE_SCANOUT_ANY));
        let no_cursor = frame_flags(false, false);
        assert!(!no_cursor.contains(FrameFlags::ALLOW_CURSOR_PLANE_SCANOUT));
        let only_primary = frame_flags(true, false);
        assert!(only_primary.contains(FrameFlags::ALLOW_PRIMARY_PLANE_SCANOUT));
        assert!(only_primary.contains(FrameFlags::ALLOW_PRIMARY_PLANE_SCANOUT_ANY));
        assert!(!only_primary.contains(FrameFlags::ALLOW_CURSOR_PLANE_SCANOUT));
        assert_ne!(capable, desktop);
    }

    #[test]
    fn vrr_auto_policy_tracks_clean_fullscreen_and_tearing() {
        // Auto enables only for a clean fullscreen, non-tearing frame on a
        // Supported output; leaving fullscreen disables it again.
        assert!(desired_vrr(
            VrrPolicy::Auto,
            VrrSupport::Supported,
            true,
            false
        ));
        assert!(!desired_vrr(
            VrrPolicy::Auto,
            VrrSupport::Supported,
            false,
            false
        ));
        assert!(!desired_vrr(
            VrrPolicy::Auto,
            VrrSupport::Supported,
            true,
            true
        ));
        assert!(!desired_vrr(
            VrrPolicy::Auto,
            VrrSupport::RequiresModeset,
            true,
            false
        ));
        assert!(!desired_vrr(
            VrrPolicy::Auto,
            VrrSupport::NotSupported,
            true,
            false
        ));
        // On forces VRR whenever supported, even on the desktop, but never
        // alongside an async tearing flip.
        assert!(desired_vrr(
            VrrPolicy::On,
            VrrSupport::Supported,
            false,
            false
        ));
        assert!(desired_vrr(
            VrrPolicy::On,
            VrrSupport::RequiresModeset,
            false,
            false
        ));
        assert!(!desired_vrr(
            VrrPolicy::On,
            VrrSupport::NotSupported,
            true,
            false
        ));
        assert!(!desired_vrr(
            VrrPolicy::On,
            VrrSupport::Supported,
            true,
            true
        ));
        // Off never enables it.
        assert!(!desired_vrr(
            VrrPolicy::Off,
            VrrSupport::Supported,
            true,
            false
        ));
    }

    #[test]
    fn async_flip_rejection_is_cached_only_for_driver_unsupported_errors() {
        let einval = std::io::Error::from_raw_os_error(libc::EINVAL);
        let enotsup = std::io::Error::from_raw_os_error(libc::ENOTSUP);
        let eopnotsupp = std::io::Error::from_raw_os_error(libc::EOPNOTSUPP);
        let ebusy = std::io::Error::from_raw_os_error(libc::EBUSY);
        assert!(is_unsupported_async_flip(&einval));
        assert!(is_unsupported_async_flip(&enotsup));
        assert!(is_unsupported_async_flip(&eopnotsupp));
        assert!(is_unsupported_async_flip(&std::io::Error::new(
            ErrorKind::Unsupported,
            "no async flip"
        )));
        assert!(!is_unsupported_async_flip(&ebusy));
        assert!(!is_unsupported_async_flip(
            &std::io::Error::from_raw_os_error(libc::ENOMEM)
        ));
    }

    #[test]
    fn frame_callbacks_wait_for_vblank_but_startup_and_tearing_fire() {
        assert!(!needs_late_callbacks(false, false, false));
        assert!(needs_late_callbacks(false, true, false));
        assert!(needs_late_callbacks(false, false, true));
        for idle in [false, true] {
            for tearing in [false, true] {
                assert!(
                    !needs_late_callbacks(true, idle, tearing),
                    "already flushed"
                );
            }
        }
    }

    #[test]
    fn reticle_fallback_has_one_fixed_wakeup_and_reserves_render_time() {
        let now = Instant::now();
        let mut window = ReticleWindow::after_flip(now, 60_000, Duration::from_millis(2));
        let expected = now + Duration::from_micros(10_500);
        assert!(window.defer(now, |deadline| deadline == expected));
        assert!(window.defer(now + Duration::from_millis(9), |_| panic!("rearmed")));
        assert!(!window.defer(expected, |_| panic!("late")));
        assert!(!ReticleWindow::default().defer(now, |_| true));
        assert!(!ReticleWindow::after_flip(now, 120_000, Duration::from_millis(7))
            .defer(now, |_| true));
        assert!(!ReticleWindow::after_flip(now, 60_000, Duration::ZERO)
            .defer(now, |_| false));
    }

    #[test]
    fn fullscreen_reticle_leaves_the_flip_slot_for_game_damage() {
        let now = Instant::now();
        let mut window = ReticleWindow::after_flip(now, 60_000, Duration::ZERO);
        // A button event at 2 ms would previously have queued a cursor-only
        // flip. Game damage at 9 ms must still be able to submit this refresh.
        let pressed = now + Duration::from_millis(2);
        let mut wakeup = None;
        let submitted = !window.defer(pressed, |deadline| {
            wakeup = Some(deadline);
            true
        });
        assert!(output_frame_ready(true, submitted, true, true));
        let deadline = wakeup.unwrap();
        assert!(deadline > now + Duration::from_millis(9));
        assert!(deadline < now + Duration::from_micros(16_666));
        // The timer must not submit a second frame behind the merged flip.
        assert!(!output_frame_ready(true, true, false, false));
    }

    #[test]
    fn cursor_only_dirty_output_submits_immediately_when_idle() {
        // Ordinary cursor moves remain eligible immediately.
        assert!(output_frame_ready(true, false, false, true));
        // A scene frame still waits for the previous submission to retire.
        assert!(!output_frame_ready(true, true, false, true));
        assert!(!output_frame_ready(true, true, true, true));
        // Undamaged, disabled or cursor-only with a clean output does nothing.
        assert!(!output_frame_ready(true, false, false, false));
        assert!(!output_frame_ready(false, false, false, true));
        // A dirty scene submits on its own as before.
        assert!(output_frame_ready(true, false, true, false));
    }

    #[test]
    fn presentation_timing_prefers_drm_metadata_and_marks_tearing() {
        let mut seq = 0;
        let metadata = DrmEventMetadata {
            time: DrmEventTime::Monotonic(Duration::from_millis(1234)),
            sequence: 42,
        };
        let (time, refresh, out_seq, flags) =
            presentation_timing(Some(metadata), 60_000, false, false, &mut seq);
        assert_eq!(time, Duration::from_millis(1234));
        assert_eq!(out_seq, 42);
        assert_eq!(refresh, Refresh::fixed(Duration::from_nanos(16_666_666)));
        assert!(flags.contains(wp_presentation_feedback::Kind::Vsync));
        assert!(flags.contains(wp_presentation_feedback::Kind::HwClock));
        assert!(flags.contains(wp_presentation_feedback::Kind::HwCompletion));

        // Async tearing omits Vsync.
        let (_, _, _, flags) = presentation_timing(Some(metadata), 60_000, false, true, &mut seq);
        assert!(!flags.contains(wp_presentation_feedback::Kind::Vsync));

        // VRR reports a variable refresh interval.
        let (_, refresh, _, _) =
            presentation_timing(Some(metadata), 144_000, true, false, &mut seq);
        assert_eq!(refresh, Refresh::variable(Duration::from_nanos(6_944_444)));

        // No DRM metadata: monotonic fallback with an incrementing sequence.
        let (time, _, first, flags) = presentation_timing(None, 60_000, false, false, &mut seq);
        assert!(time > Duration::ZERO);
        assert_eq!(first, 43);
        assert!(flags.contains(wp_presentation_feedback::Kind::Vsync));
        assert!(!flags.contains(wp_presentation_feedback::Kind::HwClock));
    }

    /// One upload per scale, not one per mouse move: the render element's `Id`
    /// and `CommitCounter` are the buffer's, which is what lets
    /// `DrmCompositor` reposition the cursor plane instead of re-uploading it.
    #[test]
    fn cursor_bitmaps_are_uploaded_once_per_icon_and_scale() {
        let mut cache = CursorCache::default();
        let _ = cache.bitmap(CursorIcon::Default, 1.0);
        let _ = cache.bitmap(CursorIcon::Default, 1.0);
        let _ = cache.bitmap(CursorIcon::Default, 1.0);
        assert_eq!(cache.uploads, 1, "one upload serves every motion event");
        let _ = cache.bitmap(CursorIcon::Default, 2.0);
        assert_eq!(
            cache.uploads, 2,
            "a different device scale needs a new bitmap"
        );
        let _ = cache.bitmap(CursorIcon::Default, 2.0);
        assert_eq!(cache.uploads, 2, "and only one per scale");
        let _ = cache.bitmap(CursorIcon::Text, 2.0);
        assert_eq!(cache.uploads, 3, "each named icon is cached separately");
    }

    /// The offscreen desktop is written and sampled with one transform. A flip
    /// here mirrors the whole scene vertically on bare metal.
    #[test]
    fn the_scene_texture_transform_is_upright() {
        assert_eq!(crate::scene::SCENE_TEXTURE_TRANSFORM, Transform::Normal);
        assert_ne!(
            crate::scene::SCENE_TEXTURE_TRANSFORM,
            Transform::Flipped180,
            "Flipped180 is for presented targets, not offscreen textures"
        );
    }

    fn theme_image(size: i32, width: i32, height: i32, xhot: f64, yhot: f64) -> ThemeCursor {
        ThemeCursor {
            size,
            width,
            height,
            xhot,
            yhot,
            pixels: vec![0; (width * height * 4) as usize],
        }
    }

    #[test]
    fn theme_cursor_bitmap_scales_size_and_hotspot_together() {
        // A theme may return an image whose nominal `size` differs from the
        // logical 24px target. The hotspot follows the exact same
        // nominal/image.size ratio as the destination size.
        for scale in [1.0_f64, 1.25, 1.5, 2.0] {
            let image = theme_image(48, 37, 29, 5.0, 7.0);
            let bitmap = theme_cursor_bitmap(image.clone(), 24);
            let size = bitmap.size.expect("explicit logical cursor size");
            assert!(size.w >= 1 && size.h >= 1);
            let ratio = 24.0 / f64::from(image.size);
            assert_eq!(size.w, (f64::from(image.width) * ratio).round() as i32);
            assert_eq!(size.h, (f64::from(image.height) * ratio).round() as i32);
            let expected_x = image.xhot * ratio;
            let expected_y = image.yhot * ratio;
            assert!(
                (bitmap.hotspot.x - expected_x).abs() < 0.001,
                "scale {scale}: tip x {} != {expected_x}",
                bitmap.hotspot.x
            );
            assert!(
                (bitmap.hotspot.y - expected_y).abs() < 0.001,
                "scale {scale}: tip y {} != {expected_y}",
                bitmap.hotspot.y
            );
            let src = bitmap.src.expect("full image source");
            assert_eq!(src.loc, Point::from((0.0, 0.0)));
            assert_eq!(
                (src.size.w, src.size.h),
                (f64::from(image.width), f64::from(image.height))
            );
        }
    }

    #[test]
    fn theme_cursor_bitmap_normalizes_48px_theme_to_24px_logical() {
        let image = theme_image(48, 48, 48, 24.0, 12.0);
        let bitmap = theme_cursor_bitmap(image, 24);
        let size = bitmap.size.expect("explicit logical cursor size");
        assert_eq!((size.w, size.h), (24, 24));
        assert_eq!(bitmap.hotspot, Point::from((12.0, 6.0)));
    }

    #[test]
    fn adjust_surface_hotspot_does_not_divide_by_buffer_scale() {
        // Wayland defines hotspot and buffer_delta in surface-local logical
        // coordinates; buffer_scale must not shrink them.
        let scale_one = adjust_surface_hotspot(Point::from((24, 14)), 1, Point::from((4, 2)));
        let scale_two = adjust_surface_hotspot(Point::from((24, 14)), 2, Point::from((4, 2)));
        assert_eq!(scale_one, Point::from((20.0, 12.0)));
        assert_eq!(scale_two, scale_one);
        assert_eq!(
            adjust_surface_hotspot(Point::from((5, 7)), 0, Point::from((0, 0))),
            Point::from((5.0, 7.0))
        );
    }

    #[test]
    fn on_vblank_after_async_flip_does_not_call_frame_submitted() {
        // try_async_flip leaves frame_queued false; the retiring VBlank must
        // not call DrmCompositor::frame_submitted on its internal state.
        let mut frame_queued = false;
        assert!(!vblank_retires_compositor_frame(&mut frame_queued));
        assert!(!frame_queued);
        // A normal queue_frame path still retires exactly once.
        frame_queued = true;
        assert!(vblank_retires_compositor_frame(&mut frame_queued));
        assert!(!frame_queued);
        assert!(!vblank_retires_compositor_frame(&mut frame_queued));
    }

    fn lock_test_output(name: &str, location: (i32, i32)) -> Output {
        let output = Output::new(
            name.to_string(),
            PhysicalProperties {
                size: (0, 0).into(),
                subpixel: Subpixel::Unknown,
                make: "DELIMA".into(),
                model: "Lock Test".into(),
            },
        );
        let mode = Mode {
            size: (1920, 1080).into(),
            refresh: 60_000,
        };
        output.add_mode(mode);
        output.set_preferred(mode);
        output.change_current_state(
            Some(mode),
            Some(Transform::Normal),
            Some(Scale::Integer(1)),
            Some(Point::from(location)),
        );
        output
    }

    fn lock_test_state() -> (Display<State>, State) {
        let display: Display<State> = Display::new().expect("wayland display");
        let output = lock_test_output("DELIMA-1", (0, 0));
        let state = State::new_for_tests(&display.handle(), output);
        (display, state)
    }

    /// Mirrors the in-flight frame bookkeeping `render_dirty`/`on_vblank` use,
    /// without requiring a real DRM device.
    struct SimulatedFrame {
        submitted: bool,
        submission: FrameSubmissionKind,
        metadata: Option<LockFrameMetadata>,
    }

    impl SimulatedFrame {
        fn new() -> Self {
            Self {
                submitted: false,
                submission: FrameSubmissionKind::Queued,
                metadata: None,
            }
        }

        fn submit(&mut self, transition: Option<u64>, submission: FrameSubmissionKind) {
            self.submitted = true;
            self.submission = submission;
            self.metadata = submitted_lock_frame(transition, submission);
        }

        fn retire(
            &mut self,
            retirement_ok: bool,
            pending_transition: Option<u64>,
        ) -> Option<u64> {
            let had_frame = std::mem::take(&mut self.submitted);
            let metadata = self.metadata.take();
            let retired = (had_frame && retirement_ok).then_some(self.submission);
            retiring_lock_transition(metadata, retired, pending_transition)
        }
    }

    fn retire_simulated(
        state: &mut State,
        output: &Output,
        frame: &mut SimulatedFrame,
        retirement_ok: bool,
    ) -> bool {
        let pending = state.session_lock_pending_transition(output);
        let Some(transition) = frame.retire(retirement_ok, pending) else {
            return false;
        };
        state.lock_confirm_output(output, transition)
    }

    #[test]
    fn kms_lock_confirmation_waits_for_protected_submission() {
        let (_display, mut state) = lock_test_state();
        let output = state.output().clone();
        let mut frame = SimulatedFrame::new();

        // 1. A desktop frame is submitted before the lock request.
        assert_eq!(state.session_lock_pending_transition(&output), None);
        frame.submit(
            state.session_lock_pending_transition(&output),
            FrameSubmissionKind::Queued,
        );
        // 2. The session requests a lock while that desktop frame is in flight.
        state.request_internal_lock();
        let pending = state
            .session_lock_pending_transition(&output)
            .expect("pending lock transition");
        // 3. The old desktop frame retires: it must not acknowledge the lock.
        assert!(!retire_simulated(&mut state, &output, &mut frame, true));
        assert!(!state.session_lock.session_locked);
        assert_eq!(
            state.session_lock_pending_transition(&output),
            Some(pending)
        );
        // 4. A frame rendered with lock protection for that transition submits.
        frame.submit(
            state.session_lock_pending_transition(&output),
            FrameSubmissionKind::Queued,
        );
        // 5. It retires successfully and acknowledges the lock.
        assert!(retire_simulated(&mut state, &output, &mut frame, true));
        assert!(state.session_lock.session_locked);
        assert_eq!(state.session_lock_pending_transition(&output), None);
    }

    #[test]
    fn kms_lock_confirmation_rejects_stale_and_failed_metadata() {
        let (display, mut state) = lock_test_state();
        let output = state.output().clone();
        output.create_global::<State>(&display.handle());
        state.space_mut().map_output(&output, (0, 0));
        state.request_internal_lock();
        let transition = state
            .session_lock_pending_transition(&output)
            .expect("pending lock transition");

        // A failed retirement is not confirmation.
        let mut frame = SimulatedFrame::new();
        frame.submit(Some(transition), FrameSubmissionKind::Queued);
        assert!(!retire_simulated(&mut state, &output, &mut frame, false));
        assert!(!state.session_lock.session_locked);

        // Metadata from one submission path cannot confirm the other.
        let mut frame = SimulatedFrame::new();
        frame.submit(Some(transition), FrameSubmissionKind::Queued);
        assert_eq!(
            retiring_lock_transition(
                frame.metadata.take(),
                Some(FrameSubmissionKind::AsyncFlip),
                state.session_lock_pending_transition(&output),
            ),
            None
        );
        assert!(!state.session_lock.session_locked);

        // Unprotected or stale metadata never confirms.
        let pending = state.session_lock_pending_transition(&output);
        assert_eq!(
            retiring_lock_transition(None, Some(FrameSubmissionKind::Queued), pending),
            None
        );
        assert_eq!(
            retiring_lock_transition(
                submitted_lock_frame(None, FrameSubmissionKind::Queued),
                Some(FrameSubmissionKind::Queued),
                pending,
            ),
            None
        );
        assert_eq!(
            retiring_lock_transition(
                submitted_lock_frame(Some(transition.wrapping_sub(1)), FrameSubmissionKind::Queued),
                Some(FrameSubmissionKind::Queued),
                pending,
            ),
            None
        );

        // A matching async-flip submission retires successfully and confirms.
        let mut frame = SimulatedFrame::new();
        frame.submit(Some(transition), FrameSubmissionKind::AsyncFlip);
        assert!(retire_simulated(&mut state, &output, &mut frame, true));
        assert!(state.session_lock.session_locked);
    }

    #[test]
    fn kms_new_output_needs_its_own_protected_submission() {
        let (display, mut state) = lock_test_state();
        let primary = state.output().clone();
        primary.create_global::<State>(&display.handle());
        state.space_mut().map_output(&primary, (0, 0));
        state.request_internal_lock();
        let primary_transition = state
            .session_lock_pending_transition(&primary)
            .expect("primary pending");

        // Output appears after the lock request and becomes pending in the
        // same transition.
        let added = lock_test_output("HDMI-1", (1920, 0));
        added.create_global::<State>(&display.handle());
        state.space_mut().map_output(&added, (1920, 0));
        state.tick_session_lock();
        let added_transition = state
            .session_lock_pending_transition(&added)
            .expect("added output pending");
        assert_ne!(primary_transition, added_transition);

        // An unprotected in-flight frame for the added output has no proof,
        // and a proof from the earlier output/transition cannot stand in.
        assert_eq!(
            retiring_lock_transition(
                None,
                Some(FrameSubmissionKind::Queued),
                Some(added_transition),
            ),
            None
        );
        assert_eq!(
            retiring_lock_transition(
                submitted_lock_frame(Some(primary_transition), FrameSubmissionKind::Queued),
                Some(FrameSubmissionKind::Queued),
                Some(added_transition),
            ),
            None
        );

        // Only the added output's own protected retirement satisfies it.
        let mut frame = SimulatedFrame::new();
        frame.submit(Some(added_transition), FrameSubmissionKind::Queued);
        assert!(retire_simulated(&mut state, &added, &mut frame, true));
        assert!(
            !state.session_lock.session_locked,
            "the primary output is still pending"
        );
        assert!(state.lock_confirm_output(&primary, primary_transition));
        assert!(state.session_lock.session_locked);
    }

    #[test]
    fn cursor_element_location_rounds_fractional_coordinates_once() {
        let pointer = Point::from((100.5, 40.25));
        let hotspot = Point::from((1.25, 2.5));
        let location = cursor_element_location(pointer, hotspot, 1.5);
        // (100.5 - 1.25) * 1.5 = 148.875 -> 149; (40.25 - 2.5) * 1.5 = 56.625 -> 57.
        assert_eq!(location, Point::from((149, 57)));
    }

    #[test]
    fn cursor_pointer_inside_compares_physical_output_bounds() {
        let size = Size::<i32, Physical>::from((1920, 1080));
        // At scale 2 the logical output is 960x540; logical x=961 is outside.
        assert!(cursor_pointer_inside(
            Point::from((958.0, 538.0)),
            size,
            2.0
        ));
        assert!(!cursor_pointer_inside(
            Point::from((961.0, 538.0)),
            size,
            2.0
        ));
        assert!(!cursor_pointer_inside(
            Point::from((500.0, -0.5)),
            size,
            1.0
        ));
        assert!(!cursor_pointer_inside(
            Point::from((f64::NAN, 10.0)),
            size,
            1.0
        ));
    }

    #[test]
    fn cursor_plane_signature_ignores_status_with_reticle() {
        let reticle = TouchReticleState {
            pressed: false,
            accent_rgb: [120, 200, 255],
        };
        let hotspot = Point::from((10.0, 10.0));
        let with_hidden = CursorPlaneSignature {
            status: Some(CursorImageStatus::Hidden),
            reticle: Some(reticle),
            scale: 1.5,
            hotspot,
        };
        let with_named = CursorPlaneSignature {
            status: Some(CursorImageStatus::Named(CursorIcon::Default)),
            reticle: Some(reticle),
            scale: 1.5,
            hotspot,
        };
        assert_eq!(
            with_hidden, with_named,
            "cursor_status must not invalidate the reticle cursor plane"
        );

        let no_reticle_hidden = CursorPlaneSignature {
            status: Some(CursorImageStatus::Hidden),
            reticle: None,
            scale: 1.5,
            hotspot,
        };
        let no_reticle_named = CursorPlaneSignature {
            status: Some(CursorImageStatus::Named(CursorIcon::Default)),
            reticle: None,
            scale: 1.5,
            hotspot,
        };
        assert_ne!(
            no_reticle_hidden, no_reticle_named,
            "without a reticle the cursor status still identifies the bitmap"
        );
    }

    #[test]
    fn empty_frame_keeps_cursor_plane_tracking() {
        let plane = CursorPlaneSignature {
            status: Some(CursorImageStatus::Named(CursorIcon::Default)),
            reticle: None,
            scale: 1.0,
            hotspot: Point::from((2.0, 3.0)),
        };
        let signature = Some(CursorSignature {
            id: smithay::backend::renderer::element::Id::new(),
            commit: CommitCounter::from(7),
            geometry: Rectangle::from_size(Size::from((24, 24))),
            plane,
        });
        let mut last_cursor_signature = signature.clone();
        let mut scene_dirty = true;
        let mut cursor_dirty = true;
        let mut frame_queued = true;
        Kms::apply_empty_frame_state(
            &mut scene_dirty,
            &mut cursor_dirty,
            &mut frame_queued,
            &mut last_cursor_signature,
        );
        assert!(!scene_dirty);
        assert!(!cursor_dirty);
        assert!(!frame_queued);
        assert_eq!(
            last_cursor_signature, signature,
            "an empty frame leaves the previously programmed cursor plane tracked"
        );
    }

    #[test]
    fn reticle_hover_and_pressed_share_logical_size_and_hotspot() {
        for scale in [1.0_f64, 1.25, 1.5, 2.0] {
            let hover = build_reticle_bitmap(false, [255, 128, 0], scale);
            let pressed = build_reticle_bitmap(true, [255, 128, 0], scale);
            assert_eq!(hover.size, pressed.size, "scale {scale}");
            assert_eq!(hover.size, Some(Size::from((20, 20))), "scale {scale}");
            assert_eq!(hover.hotspot, pressed.hotspot, "scale {scale}");
            assert_eq!(
                hover.hotspot,
                Point::from((10.0, 10.0)),
                "scale {scale}: fixed logical hotspot"
            );
            assert_eq!(
                hover.src.map(|src| (src.size.w, src.size.h)),
                pressed.src.map(|src| (src.size.w, src.size.h)),
                "scale {scale}: same pixel canvas"
            );
        }
    }
}
