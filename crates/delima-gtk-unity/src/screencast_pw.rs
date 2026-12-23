//! Native `ext-image-copy-capture-v1` -> PipeWire screencast backend.
//!
//! The portal worker in this module owns three things on one dedicated thread
//! (`delima-pw-screencast`):
//!
//! 1. a Wayland client connection that binds the selected `wl_output` and
//!    drives an `ext_image_copy_capture_v1` session;
//! 2. a PipeWire provider stream (`MediaType=Video`, `MediaCategory=Capture`,
//!    `MediaRole=Screen`) whose node is published to consumers such as OBS;
//! 3. producer-allocated buffers (`StreamFlags::ALLOC_BUFFERS`): zero-copy
//!    `SPA_DATA_DmaBuf` planes exported from GBM and imported into Wayland via
//!    `zwp_linux_dmabuf_v1`, with a `SPA_DATA_MemFd` + `wl_shm` fallback when
//!    no render node or no dmabuf-capable consumer is available.
//!
//! Only `delima_pw_buffer_ffi` writes raw `spa_data`/`spa_chunk` fields; this
//! module stays `#![forbid(unsafe_code)]`. Buffers are allocated in
//! `add_buffer`, released in `remove_buffer`, and each slot keeps the GBM
//! buffer object, its duped plane fds and the `wl_buffer` alive until then.

use std::cell::RefCell;
use std::io::Cursor;
use std::mem::size_of;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use delima_native_capture::{
    BufferChoice, CaptureFormat, DamageRegion, FrameOutcome, NativeBufferSlot, NativeCaptureError,
    NativeCaptureSession, PlaneInfo, PlaneLayout, SlotBuffers,
};
use delima_pw_buffer_ffi::{
    DamageRegion as FfiDamageRegion, FrameChunk, PlaneDesc, PwBuffer, data_type_mask_for,
    mask_allows,
};
use libspa_sys::{
    SPA_META_VideoDamage, SPA_PARAM_BUFFERS_buffers, SPA_PARAM_BUFFERS_dataType,
    SPA_PARAM_META_size, SPA_PARAM_META_type, spa_meta_region,
};
use pipewire as pw;
use pw::properties::properties;
use pw::spa;
use spa::buffer::DataType;
use spa::param::format::{FormatProperties, MediaSubtype, MediaType};
use spa::param::format_utils;
use spa::param::video::{VideoFormat, VideoInfoRaw};
use spa::pod::serialize::PodSerializer;
use spa::pod::{Pod, Property, Value, object, property};
use spa::support::system::IoFlags;
use spa::utils::{Choice, ChoiceEnum, ChoiceFlags, Fraction, Id, Rectangle, SpaTypes};


/// Backend selected for the stream, reported in the startup log.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Backend {
    /// Zero-copy dma-buf planes imported through `zwp_linux_dmabuf_v1`.
    PipeWireDmabuf,
    /// `SPA_DATA_MemFd` planes exported into a `wl_shm` buffer.
    PipeWireMemFd,
    /// CHFR socket feeding `gst-launch-1.0 pipewiresink`.
    LegacyChfr,
}

impl Backend {
    /// Stable token used in the portal startup log.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::PipeWireDmabuf => "pipewire-dmabuf",
            Self::PipeWireMemFd => "pipewire-memfd",
            Self::LegacyChfr => "legacy-chfr",
        }
    }
}

type CaptureSession = NativeCaptureSession;
type BufferSlot = NativeBufferSlot;

trait CaptureFormatSpa {
    fn spa_format(self) -> VideoFormat;
}

impl CaptureFormatSpa for CaptureFormat {
    fn spa_format(self) -> VideoFormat {
        match self {
            CaptureFormat::Bgra => VideoFormat::BGRA,
            CaptureFormat::Bgrx => VideoFormat::BGRx,
        }
    }
}

fn capture_format_from_spa(format: VideoFormat) -> Option<CaptureFormat> {
    if format == VideoFormat::BGRx {
        Some(CaptureFormat::Bgrx)
    } else if format == VideoFormat::BGRA {
        Some(CaptureFormat::Bgra)
    } else {
        None
    }
}

fn capture_backend(capture: &CaptureSession) -> Backend {
    match capture.choice() {
        BufferChoice::Dmabuf { .. } => Backend::PipeWireDmabuf,
        BufferChoice::Shm(_) => Backend::PipeWireMemFd,
    }
}

/// Returns the DMA-BUF format (with its modifier) when the capture session
/// negotiated one, plus the SHM formats the compositor can write. Consumers
/// that cannot import DMA-BUF (software/EGL-less Chromium, GStreamer) negotiate
/// the SHM alternative instead of failing with "no more output formats".
fn capture_pipewire_formats(
    capture: &CaptureSession,
) -> (Option<(VideoFormat, u64)>, Vec<VideoFormat>) {
    let preferred = capture.preferred_format();
    let other = match preferred {
        CaptureFormat::Bgrx => CaptureFormat::Bgra,
        CaptureFormat::Bgra => CaptureFormat::Bgrx,
    };
    let mut shm_formats = Vec::with_capacity(2);
    if capture.shm_formats().contains(&preferred.wl_format()) {
        shm_formats.push(preferred.spa_format());
    }
    if capture.shm_formats().contains(&other.wl_format()) {
        shm_formats.push(other.spa_format());
    }
    match capture.choice() {
        BufferChoice::Dmabuf { modifier, .. } => {
            (Some((preferred.spa_format(), modifier)), shm_formats)
        }
        BufferChoice::Shm(_) => {
            if shm_formats.is_empty() {
                shm_formats.push(preferred.spa_format());
            }
            (None, shm_formats)
        }
    }
}

fn update_capture_params(capture: &CaptureSession, stream: &pw::stream::Stream, size: (u32, u32), fps: u32) -> bool {
    let (dmabuf_format, shm_formats) = capture_pipewire_formats(capture);
    let Some(params) = StreamParams::build(
        size.0,
        size.1,
        fps,
        dmabuf_format,
        &shm_formats,
    ) else {
        return false;
    };
    let mut pods = params.pods();
    stream.update_params(&mut pods).is_ok()
}

impl From<NativeCaptureError> for StartError {
    fn from(error: NativeCaptureError) -> Self {
        match error {
            NativeCaptureError::Unsupported(message) => Self::Unsupported(message),
            NativeCaptureError::Failed(message) => Self::Failed(message),
            NativeCaptureError::Stopped => Self::Failed("capture session stopped".to_owned()),
        }
    }
}

/// Maximum `SPA_META_VideoDamage` regions published per PipeWire buffer.
pub(crate) const MAX_SPA_DAMAGE_REGIONS: usize = 4;
/// Maximum regions retained in one slot's damage ledger before coalescing
/// into a bounding rectangle.
pub(crate) const MAX_LEDGER_DAMAGE_REGIONS: usize = 8;
const MIN_FPS: u32 = 1;
const MAX_FPS: u32 = 240;
/// Minimum fallback wait before an unchanged frame is delivered while the
/// compositor holds a capture frame waiting for source damage. This must stay
/// comfortably above the compositor's readback delay so a slow GPU readback
/// is never mistaken for an unchanged frame.
const PENDING_STALL_FLOOR: Duration = Duration::from_millis(100);

/// Inter-frame interval for a bounded frames-per-second value.
pub(crate) fn frame_interval(fps: u32) -> Duration {
    Duration::from_nanos(1_000_000_000 / u64::from(fps.clamp(MIN_FPS, MAX_FPS)))
}

/// Converts a SPA `Fraction` to rounded whole fps, rejecting unknown zero
/// numerator/denominator values.
pub(crate) fn fraction_to_fps(fraction: Fraction) -> Option<u32> {
    if fraction.num == 0 || fraction.denom == 0 {
        return None;
    }
    let fps = (u64::from(fraction.num) + u64::from(fraction.denom) / 2)
        / u64::from(fraction.denom);
    Some((fps as u32).clamp(MIN_FPS, MAX_FPS))
}

/// Caps a consumer-negotiated cadence to an output's refresh rate in fps.
fn capped_fps(output_fps: u32, negotiated: Option<Fraction>) -> u32 {
    let target = negotiated.and_then(fraction_to_fps).unwrap_or(output_fps);
    target.min(output_fps).clamp(MIN_FPS, MAX_FPS)
}

/// Consumer-demand pacing state for one capture stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Pacing {
    interval: Duration,
    last_capture: Option<Instant>,
}

impl Pacing {
    pub(crate) fn new(fps: u32) -> Self {
        Self {
            interval: frame_interval(fps),
            last_capture: None,
        }
    }

    /// Updates the cadence without restarting the stream or forgetting when
    /// the previous capture was started.
    pub(crate) fn set_fps(&mut self, fps: u32) {
        self.interval = frame_interval(fps);
    }

    pub(crate) fn interval(&self) -> Duration {
        self.interval
    }

    pub(crate) fn due(&self, now: Instant) -> bool {
        self.last_capture
            .is_none_or(|last| now.saturating_duration_since(last) >= self.interval)
    }

    pub(crate) fn mark_capture(&mut self, now: Instant) {
        self.last_capture = Some(now);
    }

    /// Longest a no-damage capture may hold a PipeWire buffer before the
    /// unchanged frame is released to the consumer.
    pub(crate) fn stall_timeout(&self) -> Duration {
        self.interval().max(PENDING_STALL_FLOOR)
    }
}

pub(crate) fn full_damage(size: (u32, u32)) -> DamageRegion {
    DamageRegion {
        x: 0,
        y: 0,
        width: size.0,
        height: size.1,
    }
}

pub(crate) fn clamp_region(region: DamageRegion, size: (u32, u32)) -> Option<DamageRegion> {
    if region.width == 0 || region.height == 0 || size.0 == 0 || size.1 == 0 {
        return None;
    }
    let x0 = i64::from(region.x).max(0);
    let y0 = i64::from(region.y).max(0);
    let x1 = (i64::from(region.x) + i64::from(region.width)).min(i64::from(size.0));
    let y1 = (i64::from(region.y) + i64::from(region.height)).min(i64::from(size.1));
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    Some(DamageRegion {
        x: x0 as i32,
        y: y0 as i32,
        width: (x1 - x0) as u32,
        height: (y1 - y0) as u32,
    })
}

fn regions_overlap_or_touch(a: DamageRegion, b: DamageRegion) -> bool {
    let ax2 = i64::from(a.x) + i64::from(a.width);
    let ay2 = i64::from(a.y) + i64::from(a.height);
    let bx2 = i64::from(b.x) + i64::from(b.width);
    let by2 = i64::from(b.y) + i64::from(b.height);
    ax2 >= i64::from(b.x)
        && bx2 >= i64::from(a.x)
        && ay2 >= i64::from(b.y)
        && by2 >= i64::from(a.y)
}

fn merge_region(a: DamageRegion, b: DamageRegion) -> DamageRegion {
    let x0 = i64::from(a.x).min(i64::from(b.x));
    let y0 = i64::from(a.y).min(i64::from(b.y));
    let x1 = (i64::from(a.x) + i64::from(a.width))
        .max(i64::from(b.x) + i64::from(b.width));
    let y1 = (i64::from(a.y) + i64::from(a.height))
        .max(i64::from(b.y) + i64::from(b.height));
    DamageRegion {
        x: x0 as i32,
        y: y0 as i32,
        width: (x1 - x0) as u32,
        height: (y1 - y0) as u32,
    }
}

/// Clamps, merges overlapping/touching regions, and returns deterministic
/// top-to-bottom, left-to-right order.
pub(crate) fn merge_regions(regions: &[DamageRegion], size: (u32, u32)) -> Vec<DamageRegion> {
    let mut merged: Vec<DamageRegion> = Vec::new();
    for region in regions {
        let Some(mut region) = clamp_region(*region, size) else {
            continue;
        };
        let mut index = 0;
        while index < merged.len() {
            if regions_overlap_or_touch(merged[index], region) {
                region = merge_region(merged.remove(index), region);
            } else {
                index += 1;
            }
        }
        merged.push(region);
    }
    merged.sort_by_key(|region| (region.y, region.x, region.height, region.width));
    merged
}

fn bounding_region(regions: &[DamageRegion]) -> Option<DamageRegion> {
    let first = *regions.first()?;
    let mut bounds = first;
    for region in &regions[1..] {
        bounds = merge_region(bounds, *region);
    }
    Some(bounds)
}

/// Bounds a list to `max` regions, merging everything into one bounding
/// rectangle when the merged list would exceed the limit. Over-reporting is
/// always preferred to dropping coverage.
pub(crate) fn bound_regions(
    regions: &[DamageRegion],
    max: usize,
    size: (u32, u32),
) -> Vec<DamageRegion> {
    let merged = merge_regions(regions, size);
    if merged.len() <= max {
        merged
    } else {
        bounding_region(&merged).into_iter().collect()
    }
}

/// Builds the PipeWire `VideoDamage` list for one completed capture. The
/// compositor reports the pixels that actually changed since this buffer was
/// last captured; requested damage is only a hint and must not mask new scene
/// damage that overlaps it.
pub(crate) fn published_damage(
    full_requested: bool,
    reported_damage: &[DamageRegion],
    size: (u32, u32),
) -> Vec<DamageRegion> {
    if full_requested {
        return vec![full_damage(size)];
    }
    bound_regions(reported_damage, MAX_SPA_DAMAGE_REGIONS, size)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct SlotDamage {
    known: bool,
    pending: Vec<DamageRegion>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DamageRequest {
    pub(crate) known: bool,
    pub(crate) damage: Vec<DamageRegion>,
}

/// Per-PipeWire-buffer damage ledger. Missing entries are unknown and request
/// a full update on their first use.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct DamageBook {
    slots: Vec<(usize, SlotDamage)>,
}

impl DamageBook {
    pub(crate) fn reset(&mut self) {
        self.slots.clear();
    }

    pub(crate) fn remove(&mut self, slot: usize) {
        self.slots.retain(|(id, _)| *id != slot);
    }

    fn find(&self, slot: usize) -> Option<&SlotDamage> {
        self.slots
            .iter()
            .find(|(id, _)| *id == slot)
            .map(|(_, damage)| damage)
    }

    pub(crate) fn is_current(&self, slot: usize) -> bool {
        self.find(slot)
            .is_some_and(|damage| damage.known && damage.pending.is_empty())
    }

    pub(crate) fn request(&self, slot: usize, size: (u32, u32)) -> DamageRequest {
        match self.find(slot) {
            Some(damage) if damage.known => DamageRequest {
                known: true,
                damage: damage.pending.clone(),
            },
            _ => DamageRequest {
                known: false,
                damage: vec![full_damage(size)],
            },
        }
    }

    /// Updates the ledger only after a capture actually reached `ready`.
    /// `reported` is the actual change since this slot's previous capture.
    /// Propagating it to other known slots is intentionally conservative: if
    /// a new scene change overlaps previously requested damage, subtracting
    /// the request would silently drop the overlap and leave another slot
    /// stale. A later capture that finds no change clears the extra pending
    /// state again.
    pub(crate) fn record_success(
        &mut self,
        slot: usize,
        known_before: bool,
        reported: &[DamageRegion],
        size: (u32, u32),
    ) {
        let new_damage = if known_before {
            bound_regions(reported, MAX_LEDGER_DAMAGE_REGIONS, size)
        } else {
            Vec::new()
        };
        for (id, damage) in &mut self.slots {
            if *id != slot && damage.known && !new_damage.is_empty() {
                let mut combined = damage.pending.clone();
                combined.extend_from_slice(&new_damage);
                damage.pending = bound_regions(&combined, MAX_LEDGER_DAMAGE_REGIONS, size);
            }
        }
        self.remove(slot);
        self.slots.push((
            slot,
            SlotDamage {
                known: true,
                pending: Vec::new(),
            },
        ));
    }

    pub(crate) fn record_failure(&mut self, slot: usize) {
        self.remove(slot);
    }
}

/// Why the native backend could not take over.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum StartError {
    /// The capture protocol or a usable Wayland display is absent; the caller
    /// may fall back to the legacy CHFR bridge.
    Unsupported(String),
    /// Native startup failed before a node was published and the worker was
    /// joined, so the capture session and PipeWire stream are gone. The
    /// legacy CHFR fallback is safe unless the request was cancelled.
    StartupFailed(String),
    /// Native startup or cleanup failed and fallback must not run.
    Failed(String),
    /// The request was cancelled while the native stream was starting.
    Cancelled,
}

/// Node information returned to the portal `Start` reply.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct StartInfo {
    /// PipeWire node id.
    pub node_id: u32,
    /// PipeWire `object.serial`.
    pub serial: u64,
    /// Captured frame width.
    pub width: u32,
    /// Captured frame height.
    pub height: u32,
    /// Activated backend.
    pub backend: Backend,
}

/// A running native stream. Dropping it stops the worker thread.
pub(crate) struct PipeWireSession {
    info: StartInfo,
    stop: Arc<AtomicBool>,
    failed: Arc<AtomicBool>,
    quit: pw::channel::Sender<()>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl PipeWireSession {
    /// Node id and negotiated size.
    pub(crate) fn info(&self) -> &StartInfo {
        &self.info
    }

    /// Whether the worker or the capture session failed on its own.
    pub(crate) fn is_failed(&self) -> bool {
        if self.stop.load(Ordering::Relaxed) {
            return false;
        }
        self.failed.load(Ordering::Relaxed)
            || self
                .worker
                .as_ref()
                .is_some_and(std::thread::JoinHandle::is_finished)
    }

    /// Stops the worker and waits briefly for it to unwind.
    pub(crate) fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.quit.send(());
        let Some(worker) = self.worker.take() else {
            return;
        };
        let deadline = Instant::now() + Duration::from_secs(2);
        while !worker.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        if worker.is_finished() {
            let _ = worker.join();
        } else {
            eprintln!(
                "xdg-desktop-portal-delima: pipewire screencast worker did not stop within 2s"
            );
        }
    }
}

impl Drop for PipeWireSession {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Starts the native producer.
///
/// The call blocks until the PipeWire node is visible (`Paused`) or a startup
/// timeout expires. It must therefore not run on the GLib main loop; the
/// portal calls it from its existing `delima-screencast-start` thread.
/// `StartError::Unsupported` (protocol or display absent) and
/// `StartError::StartupFailed` (worker cleaned up before publishing a node)
/// keep the legacy CHFR fallback; cancelled requests and uncleaned failures
/// are reported to the portal.
pub(crate) fn start(
    monitor: &str,
    refresh_mhz: u32,
    include_cursor: bool,
    stop: Arc<AtomicBool>,
) -> Result<PipeWireSession, StartError> {
    start_native(monitor, refresh_mhz, include_cursor, stop)
}

fn start_native(
    monitor: &str,
    refresh_mhz: u32,
    include_cursor: bool,
    stop: Arc<AtomicBool>,
) -> Result<PipeWireSession, StartError> {
    if stop.load(Ordering::SeqCst) {
        return Err(StartError::Cancelled);
    }
    let fps = refresh_mhz_to_fps(refresh_mhz);
    let (start_tx, start_rx) = mpsc::channel::<Result<StartInfo, StartError>>();
    let (quit, quit_rx) = pw::channel::channel::<()>();
    let quit_worker = quit.clone();
    let stop_worker = stop.clone();
    let failed = Arc::new(AtomicBool::new(false));
    let failed_worker = failed.clone();
    let monitor_name = monitor.to_string();

    let worker = std::thread::Builder::new()
        .name("delima-pw-screencast".to_string())
        .spawn(move || {
            if let Err(error) = run_worker(
                &monitor_name,
                fps,
                include_cursor,
                stop_worker,
                failed_worker,
                quit_worker,
                quit_rx,
                &start_tx,
            ) {
                let _ = start_tx.send(Err(error));
            }
        })
        .map_err(|error| StartError::Failed(format!("spawn pipewire worker: {error}")))?;

    match start_rx.recv_timeout(Duration::from_secs(6)) {
        Ok(Ok(info)) => Ok(PipeWireSession {
            info,
            stop,
            failed,
            quit,
            worker: Some(worker),
        }),
        Ok(Err(error)) => {
            let _ = quit.send(());
            let joined = join_bounded(worker);
            Err(classify_start_failure(
                error,
                stop.load(Ordering::SeqCst),
                joined,
            ))
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            let _ = quit.send(());
            let joined = join_bounded(worker);
            Err(classify_start_failure(
                StartError::Failed("timed out waiting for the PipeWire node".to_string()),
                stop.load(Ordering::SeqCst),
                joined,
            ))
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            let joined = join_bounded(worker);
            Err(classify_start_failure(
                StartError::Failed(
                    "PipeWire worker exited before publishing a node".to_string(),
                ),
                stop.load(Ordering::SeqCst),
                joined,
            ))
        }
    }
}

/// Separates cancellations from clean startup failures whose worker exited.
/// Only cleaned failures may run the legacy fallback.
fn classify_start_failure(error: StartError, cancelled: bool, worker_joined: bool) -> StartError {
    if cancelled || matches!(error, StartError::Cancelled) {
        return StartError::Cancelled;
    }
    let message = match error {
        StartError::Unsupported(reason) => return StartError::Unsupported(reason),
        StartError::Cancelled => return StartError::Cancelled,
        StartError::Failed(message) | StartError::StartupFailed(message) => message,
    };
    if worker_joined {
        StartError::StartupFailed(message)
    } else {
        StartError::Failed(format!("{message}; worker did not stop"))
    }
}

/// Waits briefly for a failed worker to unwind without hanging the portal.
fn join_bounded(worker: std::thread::JoinHandle<()>) -> bool {
    let deadline = Instant::now() + Duration::from_secs(2);
    while !worker.is_finished() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    if worker.is_finished() {
        let _ = worker.join();
        true
    } else {
        false
    }
}

/// Converts millihertz to a whole frames-per-second value bounded to a sane
/// PipeWire range.
pub(crate) fn refresh_mhz_to_fps(refresh_mhz: u32) -> u32 {
    if refresh_mhz == 0 {
        return 60;
    }
    let fps = (refresh_mhz + 500) / 1000;
    fps.clamp(1, 240)
}

// ------------------------------------------------------------------ worker

#[allow(clippy::too_many_arguments)]
fn run_worker(
    monitor: &str,
    fps: u32,
    include_cursor: bool,
    stop: Arc<AtomicBool>,
    failed: Arc<AtomicBool>,
    quit: pw::channel::Sender<()>,
    quit_rx: pw::channel::Receiver<()>,
    start_tx: &mpsc::Sender<Result<StartInfo, StartError>>,
) -> Result<(), StartError> {
    if stop.load(Ordering::SeqCst) {
        return Err(StartError::Cancelled);
    }
    let capture = CaptureSession::open(monitor, include_cursor)?;
    if stop.load(Ordering::SeqCst) {
        return Err(StartError::Cancelled);
    }
    let width = capture.width();
    let height = capture.height();
    if width == 0 || height == 0 {
        return Err(StartError::Failed(
            "capture session advertised an empty frame".to_string(),
        ));
    }
    let (dmabuf_format, shm_formats) = capture_pipewire_formats(&capture);
    let default_format = capture.preferred_format().spa_format();
    let stream_params = StreamParams::build(
        width,
        height,
        fps,
        dmabuf_format,
        &shm_formats,
    )
    .ok_or_else(|| StartError::Failed("could not build the SPA stream params".to_string()))?;

    let node_name = format!(
        "delima-screencast-{}-{}",
        std::process::id(),
        NEXT_STREAM.fetch_add(1, Ordering::Relaxed)
    );
    let startup = Rc::new(RefCell::new(Startup {
        paused: false,
        node_id: 0,
        serial: 0,
        paused_since: None,
        start_tx: Some(start_tx.clone()),
        width,
        height,
        backend: Backend::PipeWireMemFd,
    }));

    let mainloop = pw::main_loop::MainLoopRc::new(None)
        .map_err(|error| StartError::Failed(format!("create PipeWire main loop: {error}")))?;
    let context = pw::context::ContextRc::new(&mainloop, None)
        .map_err(|error| StartError::Failed(format!("create PipeWire context: {error}")))?;
    let core = context
        .connect_rc(None)
        .map_err(|error| StartError::Failed(format!("connect to PipeWire: {error}")))?;

    let registry = core
        .get_registry_rc()
        .map_err(|error| StartError::Failed(format!("PipeWire registry: {error}")))?;
    let serial_for_registry = startup.clone();
    let node_name_for_registry = node_name.clone();
    let failed_for_registry = failed.clone();
    let stop_for_registry = stop.clone();
    let quit_for_registry = quit.clone();
    let _registry_listener = registry
        .add_listener_local()
        .global(move |global| {
            let Some(props) = global.props else {
                return;
            };
            if props.get("node.name") != Some(node_name_for_registry.as_str()) {
                return;
            }
            if let Some(serial) = props
                .get("object.serial")
                .and_then(|value| value.parse::<u64>().ok())
            {
                serial_for_registry.borrow_mut().serial = serial;
            }
            // Publish as soon as the serial arrives instead of waiting for
            // the next timer tick.
            emit_start(
                &serial_for_registry,
                &failed_for_registry,
                &stop_for_registry,
                &quit_for_registry,
            );
        })
        .register();

    let stream_props = properties! {
        *pw::keys::MEDIA_TYPE => "Video",
        *pw::keys::MEDIA_CATEGORY => "Capture",
        *pw::keys::MEDIA_ROLE => "Screen",
        *pw::keys::MEDIA_NAME => "DELIMA Screen Share",
        *pw::keys::NODE_NAME => node_name.as_str(),
        *pw::keys::NODE_DESCRIPTION => "DELIMA Screen Share",
        *pw::keys::APP_NAME => "xdg-desktop-portal-delima",
        *pw::keys::CLIENT_NAME => "delima-screencast",
    };
    let stream = pw::stream::StreamBox::new(&core, &node_name, stream_props)
        .map_err(|error| StartError::Failed(format!("create PipeWire stream: {error}")))?;

    let backend_initial = capture_backend(&capture);
    startup.borrow_mut().backend = backend_initial;
    let stream_core = Rc::new(RefCell::new(StreamCore::new(
        capture,
        fps,
        default_format,
        failed.clone(),
        quit.clone(),
    )));

    let deadline_core = stream_core.clone();
    let deadline_timer = mainloop.loop_().add_timer(move |_| {
        if let Ok(mut core) = deadline_core.try_borrow_mut() {
            core.drive_deadline(Instant::now());
        }
    });
    let wayland_fd = {
        let core = stream_core.borrow();
        core.capture.connection_fd()
    };
    let wayland_core = stream_core.clone();
    let wayland_io = mainloop.loop_().add_io(wayland_fd, IoFlags::IN, move |_| {
        if let Ok(mut core) = wayland_core.try_borrow_mut() {
            core.pump_wayland();
        }
    });

    let data = PwUserData {
        core: stream_core.clone(),
        startup: startup.clone(),
        deadline_timer,
    };

    let quit_state = quit.clone();
    let failed_state = failed.clone();
    let startup_state = startup.clone();
    let stop_state = stop.clone();
    let listener = stream
        .add_local_listener_with_user_data(data)
        .state_changed(move |stream, _data, _old, new| {
            match new {
                pw::stream::StreamState::Paused | pw::stream::StreamState::Streaming => {
                    let mut startup = startup_state.borrow_mut();
                    startup.paused = true;
                    startup.node_id = stream.node_id();
                    startup.paused_since.get_or_insert_with(Instant::now);
                }
                pw::stream::StreamState::Error(message) => {
                    failed_state.store(true, Ordering::SeqCst);
                    eprintln!("xdg-desktop-portal-delima: pipewire stream error: {message}");
                    if let Some(start_tx) = startup_state.borrow_mut().start_tx.take() {
                        let _ = start_tx.send(Err(StartError::Failed(message)));
                    }
                    let _ = quit_state.send(());
                }
                _ => {}
            }
            emit_start(&startup_state, &failed_state, &stop_state, &quit_state);
        })
        .param_changed(|_stream, data, id, param| {
            if id != spa::param::ParamType::Format.as_raw() {
                return;
            }
            let Some(param) = param else {
                return;
            };
            let Ok((media_type, media_subtype)) = format_utils::parse_format(param) else {
                return;
            };
            if media_type != MediaType::Video || media_subtype != MediaSubtype::Raw {
                return;
            }
            let mut info = VideoInfoRaw::new();
            if info.parse(param).is_ok() {
                let Ok(mut core) = data.core.try_borrow_mut() else {
                    return;
                };
                let format = info.format();
                let modifier = info.modifier();
                let size = info.size();
                let width = u32::try_from(size.width).unwrap_or(0);
                let height = u32::try_from(size.height).unwrap_or(0);
                let target = capped_fps(core.output_fps, Some(info.framerate()));
                if core.negotiated != format
                    || core.negotiated_modifier != modifier
                    || core.negotiated_size != (width, height)
                    || core.negotiated_fps != target
                {
                    core.negotiated = format;
                    core.negotiated_modifier = modifier;
                    core.negotiated_size = (width, height);
                    core.negotiated_fps = target;
                    core.ledger.reset();
                    eprintln!(
                        "xdg-desktop-portal-delima: pipewire negotiated format={:?} {}x{} @ {} fps modifier=0x{:x}",
                        format, width, height, target, modifier
                    );
                }
                core.target_fps = target;
                core.pacing.set_fps(target);
            }
        })
        .add_buffer(|_stream, data, raw| data.add_buffer(raw))
        .remove_buffer(|_stream, data, raw| data.remove_buffer(raw))
        .process(|stream, data| data.process(stream))
        .register()
        .map_err(|error| StartError::Failed(format!("register stream listener: {error}")))?;

    let mut params = stream_params.pods();
    stream
        .connect(
            spa::utils::Direction::Output,
            None,
            // Matches xdg-desktop-portal-cosmic: a capture source allocates
            // its own buffers and is scheduled by the graph, not as driver.
            pw::stream::StreamFlags::ALLOC_BUFFERS | pw::stream::StreamFlags::NO_CONVERT,
            &mut params,
        )
        .map_err(|error| StartError::Failed(format!("connect PipeWire stream: {error}")))?;

    let _receiver = quit_rx.attach(mainloop.loop_(), {
        let weak = mainloop.downgrade();
        move |_| {
            if let Some(mainloop) = weak.upgrade() {
                mainloop.quit();
            }
        }
    });

    let core_timer = stream_core.clone();
    let startup_timer = startup.clone();
    let stop_timer = stop.clone();
    let failed_timer = failed.clone();
    let quit_timer = quit.clone();
    let timer = mainloop.loop_().add_timer(move |_| {
        if stop_timer.load(Ordering::Relaxed) {
            let _ = quit_timer.send(());
            return;
        }
        if let Ok(core) = core_timer.try_borrow()
            && (core.capture.is_stopped() || core.failed.load(Ordering::SeqCst))
        {
            failed_timer.store(true, Ordering::SeqCst);
            let _ = quit_timer.send(());
            return;
        }
        emit_start(&startup_timer, &failed_timer, &stop_timer, &quit_timer);
    });
    // A zero initial expiry (`None`) never fires a callback on the PipeWire
    // loop, which left startup stuck whenever Paused arrived before the
    // registry delivered the serial. Arm the first expiry explicitly.
    let _ = timer.update_timer(
        Some(Duration::from_millis(100)),
        Some(Duration::from_millis(100)),
    );

    mainloop.run();
    if let Ok(mut core) = stream_core.try_borrow_mut() {
        core.shutdown();
    }
    drop(wayland_io);
    drop(_receiver);
    drop(timer);
    drop(listener);
    drop(stream);
    drop(stream_core);
    drop(_registry_listener);
    drop(registry);
    drop(core);
    drop(context);
    drop(mainloop);
    if stop.load(Ordering::SeqCst) {
        Err(StartError::Cancelled)
    } else {
        Ok(())
    }
}

/// Monotonic per-process stream counter used to keep node names unique.
static NEXT_STREAM: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);

/// Grace period for the registry global to deliver the node serial after the
/// stream reaches `Paused` before publishing the node with serial 0.
const STARTUP_SERIAL_GRACE: Duration = Duration::from_millis(300);

struct Startup {
    paused: bool,
    node_id: u32,
    serial: u64,
    paused_since: Option<Instant>,
    start_tx: Option<mpsc::Sender<Result<StartInfo, StartError>>>,
    width: u32,
    height: u32,
    backend: Backend,
}

impl Startup {
    fn ready(&mut self, now: Instant) -> Option<StartInfo> {
        if self.start_tx.is_none() || !self.paused || self.node_id == 0 {
            return None;
        }
        if self.serial == 0 {
            // The registry global can arrive just after the state change.
            // Give it a short grace period, then report the node without a
            // serial rather than failing the whole Start request.
            let since = *self.paused_since.get_or_insert(now);
            if now.saturating_duration_since(since) < STARTUP_SERIAL_GRACE {
                return None;
            }
        }
        Some(StartInfo {
            node_id: self.node_id,
            serial: self.serial,
            width: self.width,
            height: self.height,
            backend: self.backend,
        })
    }
}

fn emit_start(
    startup: &Rc<RefCell<Startup>>,
    failed: &Arc<AtomicBool>,
    stop: &Arc<AtomicBool>,
    quit: &pw::channel::Sender<()>,
) {
    let mut startup = startup.borrow_mut();
    if startup.start_tx.is_none() {
        return;
    }
    if stop.load(Ordering::SeqCst) {
        if let Some(start_tx) = startup.start_tx.take() {
            let _ = start_tx.send(Err(StartError::Cancelled));
        }
        let _ = quit.send(());
        return;
    }
    let Some(info) = startup.ready(Instant::now()) else {
        return;
    };
    let Some(start_tx) = startup.start_tx.take() else {
        return;
    };
    if failed.load(Ordering::Relaxed) {
        let _ = start_tx.send(Err(StartError::Failed(
            "PipeWire stream failed during startup".to_string(),
        )));
        let _ = quit.send(());
        return;
    }
    let _ = start_tx.send(Ok(info));
}

/// Index-addressed slot table. `BufferSlot` ids are stored in
/// `pw_buffer.user_data` and stay valid for the stream lifetime.
struct SlotTable<T> {
    slots: Vec<Option<T>>,
}

impl<T> SlotTable<T> {
    fn new() -> Self {
        Self { slots: Vec::new() }
    }

    fn insert(&mut self, slot: T) -> usize {
        let id = self.slots.len();
        self.slots.push(Some(slot));
        id
    }

    fn get(&self, id: usize) -> Option<&T> {
        self.slots.get(id).and_then(Option::as_ref)
    }

    fn take(&mut self, id: usize) -> Option<T> {
        self.slots.get_mut(id).and_then(Option::take)
    }
}

struct PendingCapture {
    buffer: PwBuffer,
    slot_id: usize,
    known_before: bool,
    unchanged_fallback: bool,
    started_at: Instant,
    stall_timeout: Duration,
}

struct QueuedRequest {
    buffer: PwBuffer,
    slot_id: usize,
}

/// Shared state owned by one PipeWire stream. Both the PipeWire callbacks and
/// the Wayland socket IO source operate on this on the dedicated worker
/// thread; no callback ever blocks waiting for the compositor.
struct StreamCore {
    capture: CaptureSession,
    slots: SlotTable<BufferSlot>,
    ledger: DamageBook,
    pacing: Pacing,
    output_fps: u32,
    target_fps: u32,
    negotiated: VideoFormat,
    negotiated_modifier: u64,
    negotiated_size: (u32, u32),
    negotiated_fps: u32,
    advertised_size: (u32, u32),
    stream_ptr: Option<*mut pw::sys::pw_stream>,
    pending: Option<PendingCapture>,
    queued: Option<QueuedRequest>,
    needs_reparam: bool,
    failed: Arc<AtomicBool>,
    quit: pw::channel::Sender<()>,
}

impl StreamCore {
    fn new(
        capture: CaptureSession,
        output_fps: u32,
        negotiated: VideoFormat,
        failed: Arc<AtomicBool>,
        quit: pw::channel::Sender<()>,
    ) -> Self {
        let size = (capture.width(), capture.height());
        Self {
            capture,
            slots: SlotTable::new(),
            ledger: DamageBook::default(),
            pacing: Pacing::new(output_fps),
            output_fps,
            target_fps: output_fps,
            negotiated,
            negotiated_modifier: 0,
            negotiated_size: size,
            negotiated_fps: output_fps,
            advertised_size: size,
            stream_ptr: None,
            pending: None,
            queued: None,
            needs_reparam: false,
            failed,
            quit,
        }
    }

    fn fail_stream(&mut self) {
        self.capture.mark_stopped();
        self.failed.store(true, Ordering::SeqCst);
        let _ = self.quit.send(());
    }

    fn queue_raw(&self, buffer: PwBuffer) {
        if let Some(pointer) = self.stream_ptr {
            delima_pw_buffer_ffi::queue_buffer(pointer, buffer);
        }
    }

    fn slot_descriptor(&self, slot_id: usize) -> Option<(FrameChunk, (u32, u32))> {
        self.slots
            .get(slot_id)
            .map(|slot| (frame_chunk_for_layout(slot.layout), slot.size))
    }

    fn deliver_corrupted(&mut self, buffer: PwBuffer) {
        finish_frame(
            buffer,
            FrameChunk {
                offset: 0,
                stride: 0,
                size: 0,
                corrupted: true,
            },
            &[],
        );
        self.queue_raw(buffer);
    }

    fn deliver_unchanged(&mut self, pending: PendingCapture) {
        let Some((chunk, _)) = self.slot_descriptor(pending.slot_id) else {
            // The buffer was removed by PipeWire; it is no longer safe to
            // finish or queue the stale pointer.
            return;
        };
        finish_frame(pending.buffer, chunk, &[]);
        self.queue_raw(pending.buffer);
    }

    fn complete_capture(
        &mut self,
        pending: PendingCapture,
        outcome: FrameOutcome,
        reported: Vec<DamageRegion>,
    ) {
        match outcome {
            FrameOutcome::Ready => {
                let Some((chunk, size)) = self.slot_descriptor(pending.slot_id) else {
                    // The slot was released with its pw_buffer; do not touch
                    // the stale raw buffer after PipeWire freed it.
                    self.ledger.record_failure(pending.slot_id);
                    return;
                };
                let full_requested = !pending.known_before;
                let published = published_damage(full_requested, &reported, size);
                self.ledger
                    .record_success(pending.slot_id, pending.known_before, &reported, size);
                finish_frame(pending.buffer, chunk, &published);
                self.queue_raw(pending.buffer);
            }
            FrameOutcome::FailedBufferConstraints => {
                self.ledger.record_failure(pending.slot_id);
                self.needs_reparam = true;
                self.deliver_corrupted(pending.buffer);
            }
            FrameOutcome::FailedStopped => {
                self.ledger.record_failure(pending.slot_id);
                self.fail_stream();
                self.deliver_corrupted(pending.buffer);
            }
            FrameOutcome::FailedUnknown => {
                self.ledger.record_failure(pending.slot_id);
                eprintln!("xdg-desktop-portal-delima: capture failed: unknown compositor error");
                self.fail_stream();
                self.deliver_corrupted(pending.buffer);
            }
        }
    }

    fn pump_wayland(&mut self) {
        if let Err(error) = self.capture.pump_read() {
            eprintln!("xdg-desktop-portal-delima: capture pump failed: {error}");
            self.ledger.reset();
            self.fail_stream();
            if let Some(pending) = self.pending.take() {
                self.capture.cancel_frame();
                self.deliver_corrupted(pending.buffer);
            }
            return;
        }
        if self.capture.is_stopped() {
            if let Some(pending) = self.pending.take() {
                self.ledger.record_failure(pending.slot_id);
                self.capture.cancel_frame();
                self.deliver_corrupted(pending.buffer);
            }
            self.fail_stream();
            return;
        }
        if let Some((outcome, reported)) = self.capture.take_outcome()
            && let Some(pending) = self.pending.take()
        {
            self.complete_capture(pending, outcome, reported);
        }
    }

    fn drive_deadline(&mut self, now: Instant) {
        let expired = self.pending.as_ref().is_some_and(|pending| {
            now.saturating_duration_since(pending.started_at) >= pending.stall_timeout
        });
        if !expired {
            return;
        }
        let Some(pending) = self.pending.take() else {
            return;
        };
        self.capture.cancel_frame();
        if pending.unchanged_fallback && self.ledger.is_current(pending.slot_id) {
            self.deliver_unchanged(pending);
        } else {
            self.ledger.record_failure(pending.slot_id);
            self.deliver_corrupted(pending.buffer);
        }
    }

    fn shutdown(&mut self) {
        self.capture.cancel_frame();
        if let Some(pending) = self.pending.take() {
            self.ledger.record_failure(pending.slot_id);
            self.deliver_corrupted(pending.buffer);
        }
        if let Some(queued) = self.queued.take() {
            self.deliver_corrupted(queued.buffer);
        }
    }

    fn refresh_reparam(&mut self, stream: &pw::stream::Stream) {
        let size = (self.capture.width(), self.capture.height());
        if size != self.advertised_size
            && size.0 > 0
            && size.1 > 0
            && update_capture_params(&self.capture, stream, size, self.target_fps)
        {
            self.advertised_size = size;
            // A mode/constraint change invalidates every buffer's damage
            // history; the next capture for each reused slot must be full.
            self.ledger.reset();
        }
        if self.needs_reparam
            && size.0 > 0
            && size.1 > 0
            && update_capture_params(&self.capture, stream, size, self.target_fps)
        {
            self.needs_reparam = false;
            self.ledger.reset();
        }
    }

    fn slot_is_valid(&self, slot_id: usize, size: (u32, u32)) -> bool {
        let negotiated = capture_format_from_spa(self.negotiated);
        self.slots.get(slot_id).is_some_and(|slot| {
            size.0 > 0
                && size.1 > 0
                && slot.size == size
                && negotiated.is_some_and(|format| slot.format == format)
                && slot.generation == self.capture.constraint_generation()
        })
    }

    fn start_capture(
        &mut self,
        buffer: PwBuffer,
        slot_id: usize,
        now: Instant,
    ) -> Option<Duration> {
        let Some((size, wl_buffer)) = self
            .slots
            .get(slot_id)
            .map(|slot| (slot.size, slot.wl_buffer()))
        else {
            self.ledger.record_failure(slot_id);
            self.deliver_corrupted(buffer);
            return None;
        };
        let request = self.ledger.request(slot_id, size);
        let unchanged_fallback = request.known && request.damage.is_empty();
        match self.capture.start_frame(&wl_buffer, &request.damage) {
            Ok(()) => {
                self.pacing.mark_capture(now);
                let stall_timeout = self.pacing.stall_timeout();
                self.pending = Some(PendingCapture {
                    buffer,
                    slot_id,
                    known_before: request.known,
                    unchanged_fallback,
                    started_at: now,
                    stall_timeout,
                });
                Some(stall_timeout)
            }
            Err(NativeCaptureError::Unsupported(message)) => {
                eprintln!("xdg-desktop-portal-delima: capture failed: {message}");
                self.ledger.record_failure(slot_id);
                self.fail_stream();
                self.deliver_corrupted(buffer);
                None
            }
            Err(NativeCaptureError::Stopped) => {
                self.ledger.record_failure(slot_id);
                self.fail_stream();
                self.deliver_corrupted(buffer);
                None
            }
            Err(NativeCaptureError::Failed(message)) => {
                eprintln!("xdg-desktop-portal-delima: capture failed: {message}");
                self.ledger.record_failure(slot_id);
                self.fail_stream();
                self.deliver_corrupted(buffer);
                None
            }
        }
    }

    /// Handles one consumer-provided buffer: validates it, delivers unchanged
    /// content early when pacing forbids a capture, or starts the single
    /// asynchronous capture.
    fn handle_buffer(
        &mut self,
        buffer: PwBuffer,
        slot_id: usize,
        stream: &pw::stream::Stream,
        now: Instant,
    ) -> Option<Duration> {
        self.refresh_reparam(stream);
        let size = (self.capture.width(), self.capture.height());
        if !self.slot_is_valid(slot_id, size) {
            if self.slots.get(slot_id).is_some() && size.0 > 0 && size.1 > 0 {
                let _ = update_capture_params(&self.capture, stream, size, self.target_fps);
            }
            self.ledger.record_failure(slot_id);
            self.deliver_corrupted(buffer);
            return None;
        }
        if !self.pacing.due(now) {
            if self.ledger.is_current(slot_id) {
                if let Some((chunk, _)) = self.slot_descriptor(slot_id) {
                    finish_frame(buffer, chunk, &[]);
                } else {
                    finish_frame(
                        buffer,
                        FrameChunk {
                            offset: 0,
                            stride: 0,
                            size: 0,
                            corrupted: true,
                        },
                        &[],
                    );
                }
                self.queue_raw(buffer);
            } else {
                self.queued = Some(QueuedRequest { buffer, slot_id });
            }
            return None;
        }
        self.start_capture(buffer, slot_id, now)
    }
}

impl Drop for StreamCore {
    fn drop(&mut self) {
        self.capture.cancel_frame();
        for id in 0..self.slots.slots.len() {
            if let Some(slot) = self.slots.take(id) {
                slot.release();
            }
        }
    }
}

struct PwUserData<'l> {
    core: Rc<RefCell<StreamCore>>,
    startup: Rc<RefCell<Startup>>,
    deadline_timer: pw::loop_::TimerSource<'l>,
}

impl<'l> PwUserData<'l> {
    /// Allocates the resources for one `pw_buffer` and stores its slot id.
    fn add_buffer(&mut self, raw: *mut pw::sys::pw_buffer) {
        let Some(buffer) = PwBuffer::from_raw(raw) else {
            return;
        };
        let Ok(mut core) = self.core.try_borrow_mut() else {
            return;
        };
        let failed = core.failed.clone();
        let size = (core.capture.width(), core.capture.height());
        let generation = core.capture.constraint_generation();
        let negotiated = capture_format_from_spa(core.negotiated);
        let dmabuf_offered = capture_pipewire_formats(&core.capture)
            .0
            .is_some_and(|(format, _)| format == core.negotiated)
            && mask_allows(buffer.data_type_mask(), DataType::DmaBuf);
        let allocated =
            core.capture
                .allocate_slot(size, generation, dmabuf_offered, negotiated);
        let (slot, buffers) = match allocated {
            Ok(allocated) => allocated,
            Err(message) => {
                fail(&failed, format!("allocate PipeWire buffer: {message}"));
                return;
            }
        };
        let is_dmabuf = matches!(buffers, SlotBuffers::Dmabuf(_));
        let id = core.slots.insert(slot);
        core.ledger.remove(id);
        let populated = match &buffers {
            SlotBuffers::Dmabuf(planes) => {
                let planes: Vec<PlaneDesc> = planes
                    .iter()
                    .map(|plane| ff_plane_desc(*plane))
                    .collect();
                buffer.populate_dmabuf_buffer(&planes)
            }
            SlotBuffers::MemFd(plane) => buffer.populate_memfd_buffer(ff_plane_desc(*plane)),
        };
        let attached = populated
            .map_err(|error| error.to_string())
            .and_then(|()| buffer.attach_slot_id(id).map_err(|error| error.to_string()));
        if let Err(message) = attached {
            if let Some(slot) = core.slots.take(id) {
                slot.release();
            }
            core.ledger.remove(id);
            fail(&failed, format!("populate PipeWire buffer: {message}"));
            return;
        }
        let layout = core.slots.get(id).map(|slot| slot.layout);
        eprintln!(
            "xdg-desktop-portal-delima: pipewire slot {} type={} format={:?} {}x{} generation={} dmabuf_offered={} layout={:?}",
            id,
            if is_dmabuf { "dmabuf" } else { "memfd" },
            negotiated,
            size.0,
            size.1,
            generation,
            dmabuf_offered,
            layout
        );
        drop(core);
        if let Ok(mut startup) = self.startup.try_borrow_mut() {
            startup.backend = if is_dmabuf {
                Backend::PipeWireDmabuf
            } else {
                Backend::PipeWireMemFd
            };
        }
    }

    /// Releases the slot referenced by a `pw_buffer` that PipeWire drops.
    fn remove_buffer(&mut self, raw: *mut pw::sys::pw_buffer) {
        let Some(buffer) = PwBuffer::from_raw(raw) else {
            return;
        };
        let Some(id) = buffer.read_slot_id() else {
            return;
        };
        let Ok(mut core) = self.core.try_borrow_mut() else {
            return;
        };
        // PipeWire frees a removed pw_buffer immediately. If it is still held
        // by an in-flight capture or a pacing queue, drop our handle without
        // touching its spa_data and cancel the Wayland frame.
        if core
            .pending
            .as_ref()
            .is_some_and(|pending| pending.buffer.raw_ptr() == raw)
        {
            let pending = core.pending.take().expect("pending was present");
            core.capture.cancel_frame();
            core.ledger.record_failure(pending.slot_id);
        }
        if core
            .queued
            .as_ref()
            .is_some_and(|queued| queued.buffer.raw_ptr() == raw)
        {
            let queued = core.queued.take().expect("queued was present");
            core.ledger.record_failure(queued.slot_id);
        }
        if let Some(slot) = core.slots.take(id) {
            slot.release();
        }
        core.ledger.remove(id);
    }

    fn process(&mut self, stream: &pw::stream::Stream) {
        let arm = {
            let Ok(mut core) = self.core.try_borrow_mut() else {
                return;
            };
            core.stream_ptr = Some(stream.as_raw_ptr());
            let had_pending = core.pending.is_some();
            core.pump_wayland();
            if core.capture.is_stopped() || core.failed.load(Ordering::SeqCst) {
                return;
            }
            if core.pending.is_some() || had_pending {
                // At most one capture frame is in flight. Returning without
                // dequeuing coalesces this consumer request; the next graph
                // cycle picks up the newly freed buffer pool.
                return;
            }
            let now = Instant::now();
            if let Some(queued) = core.queued.take() {
                core.handle_buffer(queued.buffer, queued.slot_id, stream, now)
            } else {
                let Some(buffer) = delima_pw_buffer_ffi::dequeue_buffer(stream.as_raw_ptr())
                else {
                    return;
                };
                let Some(slot_id) = buffer.read_slot_id() else {
                    delima_pw_buffer_ffi::queue_buffer(stream.as_raw_ptr(), buffer);
                    return;
                };
                core.handle_buffer(buffer, slot_id, stream, now)
            }
        };
        if let Some(timeout) = arm {
            let _ = self.deadline_timer.update_timer(Some(timeout), None);
        }
    }
}

fn ff_plane_desc(plane: PlaneInfo) -> PlaneDesc {
    PlaneDesc {
        fd: plane.fd,
        offset: plane.offset,
        stride: plane.stride,
        size: plane.size,
        maxsize: plane.maxsize,
    }
}

fn frame_chunk_for_layout(layout: PlaneLayout) -> FrameChunk {
    FrameChunk {
        offset: layout.offset,
        stride: layout.stride,
        size: layout.size,
        corrupted: false,
    }
}

fn finish_frame(buffer: PwBuffer, chunk: FrameChunk, damage: &[DamageRegion]) {
    let damage: Vec<FfiDamageRegion> = damage
        .iter()
        .map(|region| FfiDamageRegion {
            x: region.x,
            y: region.y,
            width: region.width,
            height: region.height,
        })
        .collect();
    if let Err(error) = buffer.finish_frame_chunk(chunk, &damage) {
        eprintln!("xdg-desktop-portal-delima: finish PipeWire buffer: {error}");
    }
}

fn fail(failed: &Arc<AtomicBool>, message: String) {
    failed.store(true, Ordering::SeqCst);
    eprintln!("xdg-desktop-portal-delima: {message}");
}


// -------------------------------------------------------------- SPA format

/// Owned serialized `SPA_PARAM_EnumFormat` pod.
///
/// The byte buffer owns the pod; [`SpaFormatPod::pod`] borrows it for
/// `pw_stream_connect`/`update_params`.
pub(crate) struct SpaFormatPod {
    bytes: Vec<u8>,
}

impl SpaFormatPod {
    /// Builds a raw video format pod that advertises `formats` in preference
    /// order, fixed at `width` x `height` and `fps`.
    ///
    /// `modifier` is `Some` for the dmabuf path: consumers need the DRM format
    /// modifier to map the exported planes, and it must match the GBM
    /// allocation of every slot.
    pub(crate) fn build(
        width: u32,
        height: u32,
        fps: u32,
        formats: &[VideoFormat],
        modifier: Option<u64>,
    ) -> Option<Self> {
        let format_prop = match formats {
            [] => return None,
            [only] => property!(FormatProperties::VideoFormat, Id, *only),
            [first, second] => property!(
                FormatProperties::VideoFormat,
                Choice,
                Enum,
                Id,
                *first,
                *first,
                *second
            ),
            [first, second, third, ..] => property!(
                FormatProperties::VideoFormat,
                Choice,
                Enum,
                Id,
                *first,
                *first,
                *second,
                *third
            ),
        };
        let media_type = property!(FormatProperties::MediaType, Id, MediaType::Video);
        let media_subtype = property!(FormatProperties::MediaSubtype, Id, MediaSubtype::Raw);
        let size = property!(
            FormatProperties::VideoSize,
            Rectangle,
            Rectangle { width, height }
        );
        let framerate = property!(
            FormatProperties::VideoFramerate,
            Fraction,
            Fraction { num: fps, denom: 1 }
        );
        // The modifier is fixed before connecting: every GBM slot is allocated
        // with exactly this value, so consumers can assume it (the "fixated"
        // form used by xdg-desktop-portal-cosmic).
        let modifier_prop = modifier.map(|modifier| Property {
            key: FormatProperties::VideoModifier.as_raw(),
            flags: spa::pod::PropertyFlags::MANDATORY,
            value: Value::Long(modifier as i64),
        });
        let mut object = object!(
            SpaTypes::ObjectParamFormat,
            spa::param::ParamType::EnumFormat,
            media_type,
            media_subtype,
            format_prop,
            size,
            framerate
        );
        object.properties.extend(modifier_prop);
        let (cursor, _) =
            PodSerializer::serialize(Cursor::new(Vec::new()), &Value::Object(object)).ok()?;
        Some(Self {
            bytes: cursor.into_inner(),
        })
    }

    /// Borrows the serialized pod.
    pub(crate) fn pod(&self) -> &Pod {
        Pod::from_bytes(&self.bytes).expect("serialized pod is always valid")
    }
}

/// Owned serialized pod for non-format parameters.
struct OwnedPod {
    bytes: Vec<u8>,
}

impl OwnedPod {
    fn from_object(object: spa::pod::Object) -> Option<Self> {
        let (cursor, _) =
            PodSerializer::serialize(Cursor::new(Vec::new()), &Value::Object(object)).ok()?;
        Some(Self {
            bytes: cursor.into_inner(),
        })
    }

    fn pod(&self) -> &Pod {
        Pod::from_bytes(&self.bytes).expect("serialized pod is always valid")
    }
}

/// Formats, `SPA_PARAM_Buffers` and `SPA_PARAM_Meta` passed to
/// `pw_stream_connect` and re-sent by `update_params` on resize.
pub(crate) struct StreamParams {
    formats: Vec<SpaFormatPod>,
    buffers: OwnedPod,
    meta: OwnedPod,
}

/// Bytes reserved for `SPA_META_VideoDamage` (four regions).
const META_DAMAGE_BYTES: i32 = size_of::<spa_meta_region>() as i32 * 4;

impl StreamParams {
    pub(crate) fn build(
        width: u32,
        height: u32,
        fps: u32,
        dmabuf_format: Option<(VideoFormat, u64)>,
        shm_formats: &[VideoFormat],
    ) -> Option<Self> {
        let mut formats = Vec::with_capacity(2);
        if let Some((format, modifier)) = dmabuf_format {
            formats.push(SpaFormatPod::build(
                width,
                height,
                fps,
                &[format],
                Some(modifier),
            )?);
        }
        if !shm_formats.is_empty() {
            formats.push(SpaFormatPod::build(width, height, fps, shm_formats, None)?);
        }
        if formats.is_empty() {
            return None;
        }
        let dmabuf_capable = dmabuf_format.is_some();
        let buffers = OwnedPod::from_object(object!(
            SpaTypes::ObjectParamBuffers,
            spa::param::ParamType::Buffers,
            Property::new(SPA_PARAM_BUFFERS_buffers, Value::Int(4)),
            Property::new(
                SPA_PARAM_BUFFERS_dataType,
                Value::Choice(spa::pod::ChoiceValue::Int(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Flags {
                        default: buffer_data_type_mask(dmabuf_capable),
                        flags: Vec::new(),
                    },
                ))),
            ),
        ))?;
        let meta = OwnedPod::from_object(object!(
            SpaTypes::ObjectParamMeta,
            spa::param::ParamType::Meta,
            Property::new(SPA_PARAM_META_type, Value::Id(Id(SPA_META_VideoDamage))),
            Property::new(SPA_PARAM_META_size, Value::Int(META_DAMAGE_BYTES)),
        ))?;
        Some(Self {
            formats,
            buffers,
            meta,
        })
    }

    pub(crate) fn pods(&self) -> Vec<&Pod> {
        let mut pods: Vec<&Pod> = self.formats.iter().map(SpaFormatPod::pod).collect();
        pods.push(self.buffers.pod());
        pods.push(self.meta.pod());
        pods
    }
}

/// `SPA_PARAM_BUFFERS_dataType` mask; `DmaBuf` comes first when GBM is ready.
pub(crate) fn buffer_data_type_mask(dmabuf_capable: bool) -> i32 {
    if dmabuf_capable {
        data_type_mask_for(&[DataType::DmaBuf, DataType::MemFd]) as i32
    } else {
        data_type_mask_for(&[DataType::MemFd]) as i32
    }
}

// -------------------------------------------------------------- formats

#[cfg(test)]
mod tests {
    use super::*;
    use delima_native_capture::{
        DRM_FORMAT_ARGB8888, DRM_FORMAT_MOD_INVALID, DRM_FORMAT_MOD_LINEAR, DRM_FORMAT_XRGB8888,
        DmabufFormat, choose_buffer, cursor_option, decode_dev_t, dev_major, dev_minor,
        find_render_node,
    };
    use std::ffi::OsStr;
    use std::path::{Path, PathBuf};
    use wayland_protocols::ext::image_copy_capture::v1::client::ext_image_copy_capture_manager_v1;

    fn encode_dev_t(major: u32, minor: u32) -> u64 {
        (u64::from(major & 0xfff) << 8)
            | u64::from(minor & 0xff)
            | (u64::from(major & !0xfff) << 32)
            | (u64::from(minor & !0xff) << 12)
    }

    fn display_path(runtime: &Path, name: &str) -> PathBuf {
        let path = Path::new(name);
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            runtime.join(OsStr::new(name))
        }
    }

    #[test]
    fn startup_publishes_without_serial_after_grace_and_keeps_late_serial() {
        let (tx, _rx) = mpsc::channel();
        let base = Instant::now();
        let mut startup = Startup {
            paused: true,
            node_id: 42,
            serial: 0,
            paused_since: Some(base),
            start_tx: Some(tx.clone()),
            width: 1280,
            height: 720,
            backend: Backend::PipeWireDmabuf,
        };
        assert!(
            startup
                .ready(base + Duration::from_millis(299))
                .is_none(),
            "node must wait for the serial within the grace period"
        );
        let info = startup
            .ready(base + STARTUP_SERIAL_GRACE)
            .expect("node published after grace");
        assert_eq!(info.node_id, 42);
        assert_eq!(info.serial, 0);

        let (tx, _rx) = mpsc::channel();
        startup.start_tx = Some(tx);
        startup.serial = 9001;
        let info = startup.ready(base).expect("serial wins immediately");
        assert_eq!(info.serial, 9001);

        startup.paused = false;
        assert!(startup.ready(base).is_none());
        startup.paused = true;
        startup.node_id = 0;
        assert!(startup.ready(base).is_none());
    }

    #[test]
    fn startup_failure_classification_gates_legacy_fallback() {
        assert_eq!(
            classify_start_failure(StartError::Failed("node never appeared".into()), false, true),
            StartError::StartupFailed("node never appeared".into())
        );
        assert_eq!(
            classify_start_failure(StartError::Failed("timed out".into()), true, true),
            StartError::Cancelled
        );
        assert_eq!(
            classify_start_failure(StartError::Failed("timed out".into()), false, false),
            StartError::Failed("timed out; worker did not stop".into())
        );
        assert_eq!(
            classify_start_failure(StartError::Unsupported("no protocol".into()), false, true),
            StartError::Unsupported("no protocol".into())
        );
        assert_eq!(
            classify_start_failure(StartError::Cancelled, false, true),
            StartError::Cancelled
        );
    }

    #[test]
    fn backend_tokens_match_the_startup_log_contract() {
        assert_eq!(Backend::PipeWireDmabuf.as_str(), "pipewire-dmabuf");
        assert_eq!(Backend::PipeWireMemFd.as_str(), "pipewire-memfd");
        assert_eq!(Backend::LegacyChfr.as_str(), "legacy-chfr");
    }

    fn decode_flags_choice(pod: &Pod) -> i32 {
        assert!(pod.is_choice(), "dataType must be a SPA Choice pod");
        // `Pod::as_bytes()` stops at `8 + pod.size()`, while `PodDeserializer`
        // consumes the 8-byte alignment padding that follows a 20-byte Int choice.
        let mut bytes = pod.as_bytes().to_vec();
        let rem = bytes.len() % 8;
        if rem != 0 {
            bytes.resize(bytes.len() + (8 - rem), 0);
        }
        let (_, value) =
            spa::pod::deserialize::PodDeserializer::deserialize_any_from(&bytes)
                .expect("deserialize dataType choice");
        match value {
            Value::Choice(spa::pod::ChoiceValue::Int(Choice(_, ChoiceEnum::Flags { default, .. }))) => {
                default
            }
            other => panic!("expected SPA_POD_CHOICE_FLAGS_Int for dataType, got {other:?}"),
        }
    }

    #[test]
    fn stream_params_advertise_dmabuf_first_with_memfd_fallback() {
        let params = StreamParams::build(
            1920,
            1080,
            60,
            Some((VideoFormat::BGRA, DRM_FORMAT_MOD_LINEAR)),
            &[VideoFormat::BGRA, VideoFormat::BGRx],
        )
        .expect("stream params");
        let pods = params.pods();
        assert_eq!(pods.len(), 4, "two format pods, buffers, meta");
        let format = pods[0].as_object().expect("dmabuf format object");
        assert_eq!(format.id(), Id(spa::param::ParamType::EnumFormat.as_raw()));
        assert!(
            format
                .find_prop(Id(FormatProperties::VideoModifier.as_raw()))
                .is_some(),
            "dmabuf format must advertise the DRM modifier"
        );
        let shm_format = pods[1].as_object().expect("shm format object");
        assert_eq!(
            shm_format.id(),
            Id(spa::param::ParamType::EnumFormat.as_raw())
        );
        assert!(
            shm_format
                .find_prop(Id(FormatProperties::VideoModifier.as_raw()))
                .is_none(),
            "shm fallback format must not require a DRM modifier"
        );
        let buffers = pods[2].as_object().expect("buffers object");
        assert_eq!(buffers.id(), Id(spa::param::ParamType::Buffers.as_raw()));
        assert_eq!(
            buffers
                .find_prop(Id(SPA_PARAM_BUFFERS_buffers))
                .expect("buffers count")
                .value()
                .get_int()
                .unwrap(),
            4
        );
        let mask = decode_flags_choice(
            buffers
                .find_prop(Id(SPA_PARAM_BUFFERS_dataType))
                .expect("dataType mask")
                .value(),
        );
        assert_eq!(mask, (1 << 3) | (1 << 2));
        assert_ne!(mask & (1 << 3), 0, "SPA_DATA_DmaBuf must be offered first");
        assert_ne!(
            mask & (1 << 2),
            0,
            "SPA_DATA_MemFd fallback must be offered"
        );

        let meta = pods[3].as_object().expect("meta object");
        assert_eq!(
            meta.find_prop(Id(SPA_PARAM_META_type))
                .expect("meta type")
                .value()
                .get_id()
                .unwrap(),
            Id(SPA_META_VideoDamage)
        );
        assert!(
            meta.find_prop(Id(SPA_PARAM_META_size))
                .expect("meta size")
                .value()
                .get_int()
                .unwrap()
                > 0
        );

        let shm_only =
            StreamParams::build(640, 480, 30, None, &[VideoFormat::BGRx]).expect("shm params");
        assert_eq!(shm_only.pods().len(), 3, "format, buffers, meta");
        assert!(
            shm_only.pods()[0]
                .as_object()
                .unwrap()
                .find_prop(Id(FormatProperties::VideoModifier.as_raw()))
                .is_none(),
            "shm format must not advertise a DRM modifier"
        );
        let shm_buffers = shm_only.pods()[1].as_object().unwrap();
        let shm_mask = decode_flags_choice(
            shm_buffers
                .find_prop(Id(SPA_PARAM_BUFFERS_dataType))
                .expect("dataType mask")
                .value(),
        );
        assert_eq!(shm_mask, 1 << 2);
    }

    #[test]
    fn published_dmabuf_chunk_preserves_padded_slot_stride_and_offset() {
        let layout = PlaneLayout {
            offset: 4096,
            stride: 5632,
            size: 5632 * 768,
            maxsize: 4096 + 5632 * 768,
        };
        let chunk = frame_chunk_for_layout(layout);
        assert_eq!(chunk.offset, 4096, "plane offset must survive publication");
        assert_eq!(chunk.stride, 5632, "allocated stride must survive publication");
        assert_eq!(chunk.size, 5632 * 768);
        assert!(!chunk.corrupted);
        assert_eq!(layout.maxsize, 4096 + 5632 * 768);

        let memfd = PlaneLayout {
            offset: 0,
            stride: 5464,
            size: 5464 * 768,
            maxsize: 5464 * 768,
        };
        let chunk = frame_chunk_for_layout(memfd);
        assert_eq!((chunk.offset, chunk.stride, chunk.size), (0, 5464, 5464 * 768));
    }

    #[test]
    fn buffer_slot_table_keeps_ids_stable_and_frees_on_remove() {
        let mut table: SlotTable<u32> = SlotTable::new();
        let first = table.insert(11);
        let second = table.insert(22);
        assert_eq!((first, second), (0, 1));
        assert_eq!(table.get(first), Some(&11));
        assert_eq!(table.take(first), Some(11));
        assert_eq!(table.get(first), None);
        assert_eq!(table.take(first), None);
        // A freed index is never handed out again while the stream lives.
        let third = table.insert(33);
        assert_eq!(third, 2);
        assert_eq!(table.get(second), Some(&22));
        assert_eq!(table.take(second), Some(22));
        assert_eq!(table.take(third), Some(33));
    }

    #[test]
    fn dev_t_round_trips_and_finds_render_node() {
        let device = encode_dev_t(226, 128);
        assert_eq!(dev_major(device), 226);
        assert_eq!(dev_minor(device), 128);
        assert_eq!(decode_dev_t(&device.to_ne_bytes()), Some(device));
        assert_eq!(decode_dev_t(&[0u8; 3]), None);

        let found =
            find_render_node(
                device,
                ["card0", "renderD128", "renderD129"],
                |name| match name {
                    "renderD128" => Some((226, 128)),
                    "renderD129" => Some((226, 129)),
                    _ => Some((226, 0)),
                },
            );
        assert_eq!(found.as_deref(), Some("renderD128"));
        assert_eq!(
            find_render_node(device, ["card0", "renderD129"], |_| Some((226, 129))),
            None
        );
    }

    #[test]
    fn format_intersection_prefers_linear_dmabuf_then_bgrx_shm() {
        let dmabuf = [
            DmabufFormat {
                fourcc: DRM_FORMAT_XRGB8888,
                modifiers: vec![4, DRM_FORMAT_MOD_LINEAR],
            },
            DmabufFormat {
                fourcc: DRM_FORMAT_ARGB8888,
                modifiers: vec![DRM_FORMAT_MOD_LINEAR],
            },
        ];
        assert_eq!(
            choose_buffer(&[0, 1], &dmabuf, true),
            Some(BufferChoice::Dmabuf {
                fourcc: DRM_FORMAT_ARGB8888,
                modifier: DRM_FORMAT_MOD_LINEAR,
                encoding: Some(CaptureFormat::Bgra),
            })
        );
        assert_eq!(
            choose_buffer(&[0, 1], &dmabuf, false),
            Some(BufferChoice::Shm(CaptureFormat::Bgrx))
        );
        assert_eq!(
            choose_buffer(&[0], &[], false),
            Some(BufferChoice::Shm(CaptureFormat::Bgra))
        );
        assert_eq!(choose_buffer(&[], &[], false), None);
        assert_eq!(
            choose_buffer(
                &[1],
                &[DmabufFormat {
                    fourcc: DRM_FORMAT_XRGB8888,
                    modifiers: vec![DRM_FORMAT_MOD_INVALID],
                }],
                true
            ),
            Some(BufferChoice::Shm(CaptureFormat::Bgrx))
        );
    }

    #[test]
    fn spa_format_pod_parses_back_to_the_requested_video_format() {
        // PipeWire fixates the choice before `param_changed`, so the pod the
        // portal parses back is always a plain value.
        let pod =
            SpaFormatPod::build(1280, 720, 60, &[VideoFormat::BGRx], None).expect("format pod");
        let (media_type, media_subtype) =
            format_utils::parse_format(pod.pod()).expect("parse format type");
        assert_eq!(media_type, MediaType::Video);
        assert_eq!(media_subtype, MediaSubtype::Raw);
        let mut info = VideoInfoRaw::new();
        info.parse(pod.pod()).expect("parse video info");
        assert_eq!(info.format(), VideoFormat::BGRx);
        assert_eq!(info.size().width, 1280);
        assert_eq!(info.size().height, 720);
        assert_eq!(info.framerate(), Fraction { num: 60, denom: 1 });
        assert!(SpaFormatPod::build(10, 10, 60, &[], None).is_none());
        assert!(
            SpaFormatPod::build(1280, 720, 60, &[VideoFormat::BGRx, VideoFormat::BGRA], None)
                .is_some(),
            "the runtime advertises both BGRx and BGRA"
        );
    }

    #[test]
    fn cursor_mode_only_paints_on_embedded() {
        assert_eq!(
            cursor_option(2),
            ext_image_copy_capture_manager_v1::Options::PaintCursors
        );
        assert!(cursor_option(1).is_empty());
        assert!(cursor_option(0).is_empty());
    }

    #[test]
    fn refresh_rate_maps_to_a_bounded_fps() {
        assert_eq!(refresh_mhz_to_fps(0), 60);
        assert_eq!(refresh_mhz_to_fps(59_940), 60);
        assert_eq!(refresh_mhz_to_fps(144_000), 144);
        assert_eq!(refresh_mhz_to_fps(1_000), 1);
    }

    #[test]
    fn display_paths_accept_absolute_and_runtime_names() {
        assert_eq!(
            display_path(Path::new("/run/user/1000"), "wayland-0"),
            PathBuf::from("/run/user/1000/wayland-0")
        );
        assert_eq!(
            display_path(Path::new("/run/user/1000"), "/tmp/wayland-test"),
            PathBuf::from("/tmp/wayland-test")
        );
    }

    #[test]
    fn pacing_tracks_interval_and_renegotiated_fps() {
        let start = Instant::now();
        let mut pacing = Pacing::new(60);
        assert_eq!(pacing.interval(), frame_interval(60));
        assert!(pacing.due(start));
        pacing.mark_capture(start);
        assert!(!pacing.due(start + Duration::from_millis(10)));
        assert!(pacing.due(start + Duration::from_millis(17)));
        pacing.set_fps(30);
        assert_eq!(pacing.interval(), frame_interval(30));
        assert!(!pacing.due(start + Duration::from_millis(20)));
        assert!(pacing.due(start + Duration::from_millis(34)));
        pacing.set_fps(120);
        assert_eq!(pacing.interval(), frame_interval(120));
        assert!(pacing.stall_timeout() >= Duration::from_millis(33));
    }

    #[test]
    fn capped_fps_limits_consumer_to_output_refresh() {
        assert_eq!(capped_fps(60, Some(Fraction { num: 60, denom: 1 })), 60);
        assert_eq!(capped_fps(60, Some(Fraction { num: 30, denom: 1 })), 30);
        assert_eq!(capped_fps(60, Some(Fraction { num: 120, denom: 1 })), 60);
        assert_eq!(capped_fps(144, Some(Fraction { num: 60, denom: 1 })), 60);
        assert_eq!(capped_fps(60, None), 60);
        assert_eq!(capped_fps(60, Some(Fraction { num: 0, denom: 0 })), 60);
        assert_eq!(
            fraction_to_fps(Fraction {
                num: 30000,
                denom: 1001,
            }),
            Some(30)
        );
        assert_eq!(
            fraction_to_fps(Fraction { num: 90, denom: 2 }),
            Some(45)
        );
    }

    #[test]
    fn damage_book_accumulates_per_slot_and_resets_cleanly() {
        let size = (640, 480);
        let mut book = DamageBook::default();
        let full = full_damage(size);
        let initial0 = book.request(0, size);
        assert!(!initial0.known);
        assert_eq!(initial0.damage, vec![full]);
        book.record_success(0, false, &[full], size);
        assert!(book.is_current(0));

        let initial1 = book.request(1, size);
        assert!(!initial1.known);
        assert_eq!(initial1.damage, vec![full]);
        book.record_success(1, false, &[full], size);
        assert!(
            book.is_current(0),
            "first use of another buffer must not dirty an already current slot"
        );

        let changed = DamageRegion {
            x: 10,
            y: 20,
            width: 30,
            height: 40,
        };
        book.record_success(0, true, &[changed], size);
        assert!(book.is_current(0));
        let request1 = book.request(1, size);
        assert!(request1.known);
        assert_eq!(request1.damage, vec![changed]);
        book.record_success(1, true, &[changed], size);
        assert!(book.is_current(1));
        assert_eq!(
            book.request(0, size).damage,
            vec![changed],
            "a conservative overlapping report may require one revalidation"
        );
        book.record_success(0, true, &[], size);
        assert!(book.is_current(0), "an empty report clears pending damage");
        assert!(book.is_current(1));

        book.record_failure(1);
        let retry = book.request(1, size);
        assert!(!retry.known);
        assert_eq!(retry.damage, vec![full]);
        book.reset();
        assert!(!book.request(0, size).known);
        assert!(!book.request(1, size).known);
    }

    #[test]
    fn damage_book_carries_skipped_frame_damage_to_other_slots() {
        let size = (640, 480);
        let mut book = DamageBook::default();
        let full = full_damage(size);
        book.record_success(0, false, &[full], size);
        book.record_success(1, false, &[full], size);
        // Frames skipped by pacing: the next successful capture reports the
        // accumulated scene damage while the client sent no catch-up damage.
        let a = DamageRegion {
            x: 0,
            y: 0,
            width: 8,
            height: 8,
        };
        let b = DamageRegion {
            x: 100,
            y: 50,
            width: 20,
            height: 10,
        };
        book.record_success(0, true, &[a, b], size);
        assert_eq!(book.request(1, size).damage, vec![a, b]);
    }

    #[test]
    fn damage_book_preserves_overlapping_continuous_motion_across_rotating_buffers() {
        let size = (640, 480);
        let mut book = DamageBook::default();
        let full = full_damage(size);
        for slot in 0..4 {
            book.record_success(slot, false, &[full], size);
        }
        let motion = DamageRegion {
            x: 100,
            y: 80,
            width: 240,
            height: 160,
        };
        for round in 0..12u32 {
            let slot = (round % 4) as usize;
            // Each capture reports damage in the same moving region. The
            // previously current slots must stay dirty even though the new
            // report overlaps the damage already requested from this slot.
            book.record_success(slot, true, &[motion], size);
            assert!(book.is_current(slot));
            for other in 0..4 {
                if other == slot {
                    continue;
                }
                let request = book.request(other, size);
                assert!(request.known);
                assert!(
                    !request.damage.is_empty(),
                    "slot {other} lost overlapping continuous motion in round {round}"
                );
            }
        }
        // Revalidation with no new scene change clears the conservative
        // pending flags again instead of ping-ponging forever.
        for slot in 0..4 {
            book.record_success(slot, true, &[], size);
        }
        for slot in 0..4 {
            assert!(book.is_current(slot));
        }
    }

    #[test]
    fn damage_merge_is_bounded_and_never_drops_coverage() {
        let size = (640, 480);
        let regions = [
            DamageRegion {
                x: 0,
                y: 0,
                width: 10,
                height: 10,
            },
            DamageRegion {
                x: 10,
                y: 0,
                width: 10,
                height: 10,
            },
            DamageRegion {
                x: 100,
                y: 0,
                width: 10,
                height: 10,
            },
            DamageRegion {
                x: 200,
                y: 0,
                width: 10,
                height: 10,
            },
            DamageRegion {
                x: 300,
                y: 0,
                width: 10,
                height: 10,
            },
            DamageRegion {
                x: 400,
                y: 0,
                width: 10,
                height: 10,
            },
        ];
        let merged = merge_regions(&regions, size);
        assert_eq!(
            merged[0],
            DamageRegion {
                x: 0,
                y: 0,
                width: 20,
                height: 10,
            },
            "touching regions merge"
        );
        let bounded = bound_regions(&regions, MAX_SPA_DAMAGE_REGIONS, size);
        assert_eq!(bounded.len(), 1);
        assert_eq!(
            bounded[0],
            DamageRegion {
                x: 0,
                y: 0,
                width: 410,
                height: 10,
            },
            "overflow coalesces into a bounding rectangle"
        );
        let clamped = merge_regions(
            &[DamageRegion {
                x: -5,
                y: -5,
                width: 20,
                height: 20,
            }],
            size,
        );
        assert_eq!(
            clamped,
            vec![DamageRegion {
                x: 0,
                y: 0,
                width: 15,
                height: 15,
            }]
        );
    }

    #[test]
    fn published_video_damage_uses_real_capture_damage_with_four_region_cap() {
        let size = (640, 480);
        let full = full_damage(size);
        assert_eq!(
            published_damage(true, &[], size),
            vec![full],
            "first frame/full redraw publishes full output"
        );
        let partial = DamageRegion {
            x: 10,
            y: 10,
            width: 20,
            height: 20,
        };
        assert_eq!(published_damage(false, &[partial], size), vec![partial]);
        let five: Vec<DamageRegion> = (0..5)
            .map(|index| DamageRegion {
                x: index * 20,
                y: 0,
                width: 10,
                height: 10,
            })
            .collect();
        let bounded = published_damage(false, &five, size);
        assert_eq!(bounded.len(), 1);
        assert!(
            bounded[0].x == 0 && bounded[0].width >= 90,
            "bounding region keeps every damaged pixel covered"
        );
    }
}
