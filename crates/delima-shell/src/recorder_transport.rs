//! Recorder capture transport selection and the native DMA-BUF transport.
//!
//! The recorder automatically selects the native DMA-BUF transport when a
//! compatible hardware encoder probe succeeds; otherwise it keeps the existing
//! CHFR + rawvideo `ffmpeg` pipeline:
//!
//! * [`CaptureBackendKind`] / [`select_backend`] choose `LegacyChfr` or
//!   `NativeDmabuf`, probing compositor and hardware-encoder availability and
//!   falling back for unsupported region captures or missing Wayland/GBM/VA-API
//!   support.
//! * [`NativeDmabufTransport`] opens an `ext-image-copy-capture-v1` session,
//!   allocates GBM DMA-BUF slots, requests paced frames with per-slot damage
//!   accumulation and returns [`DmabufFrameDescriptor`] values. No pixel data
//!   is mapped or copied to the CPU.
//! * [`NativeDmabufWorker`] drives the transport on a dedicated worker thread
//!   and repeats the last completed descriptor at the recording cadence when
//!   the compositor has no new damage.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use delima_native_capture::{
    BufferChoice, CaptureFormat, DamageRegion, DmabufFormat, FrameDetails, FrameOutcome,
    FrameTransform, NativeCaptureError, NativeCaptureSession, PlaneInfo, clamp_region, choose_buffer,
    effective_capture_fps,
};

use crate::recorder::{EncoderPreference, FfmpegEnvironment, RecordingOptions};

/// Transport backend selected for recording.
pub type CaptureBackend = CaptureBackendKind;

/// Which transport selected recording frames.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CaptureBackendKind {
    LegacyChfr,
    NativeDmabuf,
}

impl CaptureBackendKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LegacyChfr => "chfr",
            Self::NativeDmabuf => "native-dmabuf",
        }
    }
}

/// Native capture session capabilities discovered by probing.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NativeProbeInfo {
    pub width: u32,
    pub height: u32,
    pub fourcc: u32,
    pub modifier: u64,
    pub render_node: PathBuf,
}

/// Result of transport selection, including why a fallback happened.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BackendSelection {
    pub kind: CaptureBackendKind,
    pub fallback_reason: Option<String>,
}

impl BackendSelection {
    pub fn legacy(reason: impl Into<String>) -> Self {
        Self {
            kind: CaptureBackendKind::LegacyChfr,
            fallback_reason: Some(reason.into()),
        }
    }

    pub fn native() -> Self {
        Self {
            kind: CaptureBackendKind::NativeDmabuf,
            fallback_reason: None,
        }
    }
}

/// Environment switch used by tests/tools to force the native transport probe.
/// Automatic selection is the production default for non-software encoders.
pub fn env_requests_native() -> bool {
    matches!(
        std::env::var("DELIMA_RECORDER_TRANSPORT")
            .ok()
            .as_deref()
            .map(str::trim),
        Some("native" | "native-dmabuf" | "dmabuf")
    )
}

/// Selects the capture transport. `probe` is injected so the fallback logic is
/// testable without a live compositor; production uses [`probe_native`].
pub fn select_backend(
    options: &RecordingOptions,
    requested_native: bool,
    probe: impl FnOnce(&RecordingOptions) -> Result<(), String>,
) -> BackendSelection {
    if !requested_native {
        return BackendSelection {
            kind: CaptureBackendKind::LegacyChfr,
            fallback_reason: None,
        };
    }
    if options.target.region().is_some() {
        return BackendSelection::legacy(
            "region capture is unsupported by native-dmabuf; using chfr",
        );
    }
    match probe(options) {
        Ok(()) => BackendSelection::native(),
        Err(reason) => BackendSelection::legacy(format!(
            "native-dmabuf prerequisites unavailable ({reason}); using chfr"
        )),
    }
}

fn env_forces_legacy() -> bool {
    matches!(
        std::env::var("DELIMA_RECORDER_TRANSPORT")
            .ok()
            .as_deref()
            .map(str::trim),
        Some("chfr" | "legacy" | "off")
    )
}

/// Pure backend-selection matrix with injected capture and hardware encoder
/// probes. Automatic selection tries native-dmabuf + VA-API unless the
/// preference is `Software` or the explicit environment override disables it.
pub fn select_recording_backend_with_probes(
    options: &RecordingOptions,
    probe_capture: impl FnOnce(&RecordingOptions) -> Result<NativeProbeInfo, String>,
    probe_encoder: impl FnOnce(&RecordingOptions, &NativeProbeInfo) -> Result<String, String>,
) -> BackendSelection {
    select_recording_backend_inner(options, env_forces_legacy(), probe_capture, probe_encoder)
}

/// Injectable selection matrix (including the explicit legacy override).
pub fn select_recording_backend_inner(
    options: &RecordingOptions,
    force_legacy: bool,
    probe_capture: impl FnOnce(&RecordingOptions) -> Result<NativeProbeInfo, String>,
    probe_encoder: impl FnOnce(&RecordingOptions, &NativeProbeInfo) -> Result<String, String>,
) -> BackendSelection {
    if options.encoder == EncoderPreference::Software {
        return BackendSelection::legacy("encoder preference is software");
    }
    if force_legacy {
        return BackendSelection::legacy("native transport disabled by DELIMA_RECORDER_TRANSPORT");
    }
    if options.target.region().is_some() {
        return BackendSelection::legacy(
            "region capture is unsupported by native-dmabuf; using chfr",
        );
    }
    let details = match probe_capture(options) {
        Ok(details) => details,
        Err(reason) => {
            return BackendSelection::legacy(format!(
                "native-dmabuf prerequisites unavailable ({reason}); using chfr"
            ));
        }
    };
    match probe_encoder(options, &details) {
        Ok(_encoder) => BackendSelection::native(),
        Err(reason) => BackendSelection::legacy(format!(
            "native-dmabuf hardware encoder unavailable ({reason}); using chfr"
        )),
    }
}

/// Production selection: probes native capture and the hardware encoder, with
/// automatic fallback to the existing CHFR + ffmpeg recorder path.
pub fn select_recording_backend(
    options: &RecordingOptions,
    environment: &FfmpegEnvironment,
) -> BackendSelection {
    select_recording_backend_with_probes(
        options,
        probe_native_details,
        |options, details| {
            crate::native_encoder::probe_hardware_encoder(options, details, environment)
        },
    )
}

/// Probes Wayland, capture constraints, GBM and one DMA-BUF allocation, and
/// returns the negotiated format/device needed by the hardware encoder probe.
pub fn probe_native_details(options: &RecordingOptions) -> Result<NativeProbeInfo, String> {
    if options.target.region().is_some() {
        return Err("region capture is not supported by native-dmabuf".to_string());
    }
    let mut session = NativeCaptureSession::open(options.target.output(), options.include_cursor)
        .map_err(|error| error.to_string())?;
    if !session.is_dmabuf() {
        return Err("compositor/session did not negotiate DMA-BUF".to_string());
    }
    let size = session
        .buffer_size()
        .filter(|(w, h)| *w > 0 && *h > 0)
        .ok_or_else(|| "capture session advertised no frame size".to_string())?;
    let choice = session.choice();
    let (fourcc, modifier) = match choice {
        BufferChoice::Dmabuf {
            fourcc, modifier, ..
        } => (fourcc, modifier),
        BufferChoice::Shm(_) => {
            return Err("compositor/session did not negotiate DMA-BUF".to_string());
        }
    };
    let render_node = session
        .render_node_path()
        .ok_or_else(|| "capture session has no usable DRM render node".to_string())?;
    let generation = session.constraint_generation();
    let (slot, _planes) = session
        .allocate_dmabuf_slot(size, generation)
        .map_err(|error| format!("DMA-BUF allocation failed: {error}"))?;
    drop(slot);
    Ok(NativeProbeInfo {
        width: size.0,
        height: size.1,
        fourcc,
        modifier,
        render_node,
    })
}

/// Probes Wayland, capture constraints, GBM and one DMA-BUF allocation without
/// keeping any resources alive.
pub fn probe_native(options: &RecordingOptions) -> Result<(), String> {
    probe_native_details(options).map(drop)
}

/// One plane descriptor of a native DMA-BUF frame.
///
/// `fd` is borrowed from the transport-owned slot and remains valid until the
/// frame's [`FrameLease`] is dropped and the slot is reclaimed. No pixel bytes
/// are mapped into this process by the transport.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DmabufPlaneDescriptor {
    pub fd: i32,
    pub offset: u32,
    pub stride: i32,
    pub size: u32,
    pub maxsize: u32,
}

/// Complete metadata for one completed native capture frame.
#[derive(Clone, Debug)]
pub struct DmabufFrameDescriptor {
    /// Internal slot identity, useful for logging/tests.
    pub slot_id: usize,
    /// Monotonic transport frame sequence.
    pub seq: u64,
    pub width: u32,
    pub height: u32,
    pub fourcc: u32,
    pub modifier: u64,
    pub planes: Vec<DmabufPlaneDescriptor>,
    pub damage: Vec<DamageRegion>,
    pub transform: FrameTransform,
    pub presentation_time_ns: Option<u64>,
    pub captured_at: Instant,
    _lease: FrameLease,
}

impl DmabufFrameDescriptor {
    /// Keeps the buffer slot alive while the encoder/consumer uses the fds.
    /// Cloning is allowed; the slot is released when the last lease drops.
    pub fn lease(&self) -> FrameLease {
        self._lease.clone()
    }

    pub fn is_lease_released(&self) -> bool {
        self._lease.is_released()
    }
}

/// Shared lifetime guard for a buffer slot. Dropping the last clone marks the
/// slot reusable and records that the encoder no longer reads the fds.
#[derive(Clone, Debug)]
pub struct FrameLease {
    inner: Arc<LeaseInner>,
}

#[derive(Debug)]
struct LeaseInner {
    released: AtomicBool,
}

impl FrameLease {
    fn new() -> (Self, Weak<LeaseInner>) {
        let inner = Arc::new(LeaseInner {
            released: AtomicBool::new(false),
        });
        let weak = Arc::downgrade(&inner);
        (Self { inner }, weak)
    }

    pub fn is_released(&self) -> bool {
        self.inner.released.load(Ordering::Acquire)
    }
}

impl Drop for FrameLease {
    fn drop(&mut self) {
        if Arc::strong_count(&self.inner) == 1 {
            self.inner.released.store(true, Ordering::Release);
        }
    }
}

/// Per-slot accumulate-then-reset damage ledger for native capture slots.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DmabufDamageBook {
    slots: Vec<SlotTrack>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct SlotTrack {
    known: bool,
    pending: Vec<DamageRegion>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlotDamageRequest {
    pub known: bool,
    pub damage: Vec<DamageRegion>,
}

impl DmabufDamageBook {
    pub fn reset(&mut self) {
        self.slots.clear();
    }

    pub fn ensure_slot(&mut self, slot: usize) {
        if self.slots.len() <= slot {
            self.slots.resize(slot + 1, SlotTrack::default());
        }
    }

    pub fn request(&mut self, slot: usize, size: (u32, u32)) -> SlotDamageRequest {
        self.ensure_slot(slot);
        let track = &self.slots[slot];
        if track.known {
            SlotDamageRequest {
                known: true,
                damage: track.pending.clone(),
            }
        } else {
            SlotDamageRequest {
                known: false,
                damage: vec![DamageRegion::full(size)],
            }
        }
    }

    /// Records a successful capture. The filled slot is current; every other
    /// known slot accumulates the scene damage so its next frame cannot show
    /// stale pixels. Over-reporting is preferred to missing coverage.
    pub fn record_success(
        &mut self,
        slot: usize,
        size: (u32, u32),
        sent_damage: &[DamageRegion],
        reported_damage: &[DamageRegion],
    ) {
        self.ensure_slot(slot);
        let new_damage: Vec<DamageRegion> = if sent_damage.is_empty() {
            reported_damage.to_vec()
        } else {
            reported_damage
                .iter()
                .copied()
                .filter(|region| {
                    clamp_region(*region, size)
                        .is_some_and(|region| !sent_damage.contains(&region))
                })
                .collect()
        };
        for (index, track) in self.slots.iter_mut().enumerate() {
            if index != slot && track.known && !new_damage.is_empty() {
                track.pending.extend_from_slice(&new_damage);
            }
        }
        self.slots[slot] = SlotTrack {
            known: true,
            pending: Vec::new(),
        };
    }

    pub fn record_failure(&mut self, slot: usize) {
        if let Some(track) = self.slots.get_mut(slot) {
            track.known = false;
            track.pending.clear();
        }
    }
}

struct SlotEntry {
    slot: delima_native_capture::NativeBufferSlot,
    planes: Vec<PlaneInfo>,
    lease: Option<Weak<LeaseInner>>,
}

impl SlotEntry {
    fn in_use(&self) -> bool {
        self.lease.as_ref().is_some_and(|lease| {
            lease
                .upgrade()
                .is_some_and(|lease| !lease.released.load(Ordering::Acquire))
        })
    }
}

struct PendingCapture {
    slot_id: usize,
    sent_damage: Vec<DamageRegion>,
    started_at: Instant,
}

/// Synchronous native DMA-BUF capture transport.
///
/// A dedicated worker thread drives this in [`NativeDmabufWorker`]; tests can
/// drive it directly. The worker waits on Wayland up to the frame deadline
/// and returns descriptors without mapping pixels.
pub struct NativeDmabufTransport {
    session: NativeCaptureSession,
    width: u32,
    height: u32,
    fps: u32,
    interval: Duration,
    generation: u64,
    slots: Vec<SlotEntry>,
    damage_book: DmabufDamageBook,
    pending: Option<PendingCapture>,
    seq: u64,
    next_request: Option<Instant>,
    stopped: bool,
    skipped: u64,
}

impl NativeDmabufTransport {
    pub fn open(options: &RecordingOptions) -> Result<Self, String> {
        if options.target.region().is_some() {
            return Err("native-dmabuf only supports full-output capture".to_string());
        }
        let session = NativeCaptureSession::open(options.target.output(), options.include_cursor)
            .map_err(|error| error.to_string())?;
        let (width, height) = session
            .buffer_size()
            .filter(|(w, h)| *w > 0 && *h > 0)
            .ok_or_else(|| "capture session advertised no frame size".to_string())?;
        if !session.is_dmabuf() {
            return Err("capture session did not negotiate DMA-BUF".to_string());
        }
        let fps = effective_capture_fps(options.fps, session.output_refresh_mhz());
        let mut transport = Self {
            session,
            width,
            height,
            fps,
            interval: Duration::from_nanos(1_000_000_000 / u64::from(fps)),
            generation: 0,
            slots: Vec::new(),
            damage_book: DmabufDamageBook::default(),
            pending: None,
            seq: 0,
            next_request: None,
            stopped: false,
            skipped: 0,
        };
        transport.generation = transport.session.constraint_generation();
        transport.allocate_slots()?;
        Ok(transport)
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn fps(&self) -> u32 {
        self.fps
    }

    pub fn skipped_frames(&self) -> u64 {
        self.skipped
    }

    pub fn is_stopped(&self) -> bool {
        self.stopped || self.session.is_stopped()
    }

    pub fn fourcc(&self) -> Option<u32> {
        match self.session.choice() {
            BufferChoice::Dmabuf { fourcc, .. } => Some(fourcc),
            BufferChoice::Shm(_) => None,
        }
    }

    pub fn modifier(&self) -> Option<u64> {
        self.session.choice().modifier()
    }

    pub fn render_node_path(&self) -> Option<std::path::PathBuf> {
        self.session.render_node_path()
    }

    fn allocate_slots(&mut self) -> Result<(), String> {
        self.slots.clear();
        self.damage_book.reset();
        for index in 0..3 {
            let (slot, planes) = self
                .session
                .allocate_dmabuf_slot((self.width, self.height), self.generation)
                .map_err(|error| format!("allocate native capture slot {index}: {error}"))?;
            self.slots.push(SlotEntry {
                slot,
                planes,
                lease: None,
            });
            self.damage_book.ensure_slot(index);
        }
        Ok(())
    }

    fn reclaim_slots(&mut self) {
        for entry in &mut self.slots {
            if entry.lease.as_ref().is_some_and(|lease| {
                lease.upgrade().is_none_or(|inner| {
                    inner.released.load(Ordering::Acquire)
                })
            }) {
                entry.lease = None;
            }
        }
    }

    /// Polls Wayland events and handles constraint/mode changes, stop, and
    /// output loss. Completed frames are consumed by the caller.
    fn poll_events(&mut self, wait: Duration) -> Result<(), String> {
        self.reclaim_slots();
        if self.session.is_stopped() {
            self.stopped = true;
            self.pending = None;
            return Err("capture session stopped".to_string());
        }
        self.session.pump_read_timeout(wait)?;
        if self.session.is_stopped() {
            self.stopped = true;
            self.pending = None;
            return Err("capture session stopped".to_string());
        }
        let new_size = self.session.buffer_size();
        let new_generation = self.session.constraint_generation();
        let size_changed = new_size.is_some_and(|size| size != (self.width, self.height));
        if (size_changed || new_generation != self.generation)
            && let Some((width, height)) = new_size.filter(|(w, h)| *w > 0 && *h > 0)
        {
            self.session.cancel_frame();
            self.pending = None;
            self.width = width;
            self.height = height;
            self.generation = new_generation;
            self.allocate_slots()?;
        }
        Ok(())
    }

    fn request_capture(&mut self, now: Instant) -> Result<(), String> {
        if self.pending.is_some() {
            return Ok(());
        }
        if let Some(due) = self.next_request
            && now < due
        {
            return Ok(());
        }
        let Some(slot_id) = self.slots.iter().position(|slot| !slot.in_use()) else {
            self.skipped += 1;
            return Ok(());
        };
        let request = self
            .damage_book
            .request(slot_id, (self.width, self.height));
        let wl_buffer = self.slots[slot_id].slot.wl_buffer();
        match self.session.start_frame(&wl_buffer, &request.damage) {
            Ok(()) => {
                // Schedule against the prior deadline so small wakeup delays
                // do not accumulate. After a stall skip missed requests.
                let due = self.next_request.unwrap_or(now) + self.interval;
                self.next_request = Some(if due > now { due } else { now + self.interval });
                self.pending = Some(PendingCapture {
                    slot_id,
                    sent_damage: request.damage,
                    started_at: now,
                });
                Ok(())
            }
            Err(NativeCaptureError::Stopped) => {
                self.stopped = true;
                self.damage_book.record_failure(slot_id);
                Err("capture session stopped".to_string())
            }
            Err(NativeCaptureError::Unsupported(message))
            | Err(NativeCaptureError::Failed(message)) => {
                self.damage_book.record_failure(slot_id);
                Err(message)
            }
        }
    }

    fn finish_pending(&mut self, details: FrameDetails) -> Result<Option<DmabufFrameDescriptor>, String> {
        let Some(pending) = self.pending.take() else {
            return Ok(None);
        };
        match details.outcome {
            FrameOutcome::Ready => {
                let size = (self.width, self.height);
                self.damage_book.record_success(
                    pending.slot_id,
                    size,
                    &pending.sent_damage,
                    &details.damage,
                );
                let Some(entry) = self.slots.get_mut(pending.slot_id) else {
                    return Err("capture slot disappeared".to_string());
                };
                let (lease, weak) = FrameLease::new();
                entry.lease = Some(weak);
                self.seq = self.seq.wrapping_add(1);
                let (fourcc, modifier) = match self.session.choice() {
                    BufferChoice::Dmabuf { fourcc, modifier, .. } => (fourcc, modifier),
                    BufferChoice::Shm(_) => return Err("capture session is not DMA-BUF".to_string()),
                };
                let planes = entry
                    .planes
                    .iter()
                    .map(|plane| DmabufPlaneDescriptor {
                        fd: plane.fd,
                        offset: plane.offset,
                        stride: plane.stride,
                        size: plane.size,
                        maxsize: plane.maxsize,
                    })
                    .collect();
                Ok(Some(DmabufFrameDescriptor {
                    slot_id: pending.slot_id,
                    seq: self.seq,
                    width: self.width,
                    height: self.height,
                    fourcc,
                    modifier,
                    planes,
                    damage: details.damage,
                    transform: details.transform,
                    presentation_time_ns: details.presentation_time_ns,
                    captured_at: pending.started_at,
                    _lease: lease,
                }))
            }
            FrameOutcome::FailedBufferConstraints => {
                self.damage_book.record_failure(pending.slot_id);
                self.slots.clear();
                self.damage_book.reset();
                self.allocate_slots()?;
                Ok(None)
            }
            FrameOutcome::FailedStopped => {
                self.damage_book.record_failure(pending.slot_id);
                self.stopped = true;
                Err("capture session stopped".to_string())
            }
            FrameOutcome::FailedUnknown => {
                self.damage_book.record_failure(pending.slot_id);
                self.stopped = true;
                Err("compositor reported an unknown capture failure".to_string())
            }
        }
    }

    /// Polls until a completed frame is available or `timeout` elapses.
    /// Returns `Ok(None)` when the compositor has no new damage; callers may
    /// repeat their last descriptor while keeping the timeline constant.
    pub fn next_frame(&mut self, timeout: Duration) -> Result<Option<DmabufFrameDescriptor>, String> {
        if self.stopped {
            return Ok(None);
        }
        let deadline = Instant::now() + timeout;
        let mut wait = Duration::ZERO;
        loop {
            self.poll_events(wait)?;
            if let Some(details) = self.session.take_outcome_details()
                && let Some(frame) = self.finish_pending(details)?
            {
                return Ok(Some(frame));
            }
            let now = Instant::now();
            if self.pending.is_none() {
                self.request_capture(now)?;
            }
            if now >= deadline {
                return Ok(None);
            }
            // Wait on the Wayland socket. Wake early only for the next
            // request or to return control to the encoder to reclaim slots.
            let wake = match (self.pending.is_some(), self.next_request) {
                (true, _) => deadline,
                (false, Some(due)) if due > now => deadline.min(due),
                _ => deadline,
            };
            wait = wake.saturating_duration_since(Instant::now());
        }
    }

    /// Stops the transport and releases every slot/session resource.
    pub fn stop(&mut self) {
        self.stopped = true;
        self.session.cancel_frame();
        self.pending = None;
        self.slots.clear();
        self.damage_book.reset();
    }
}

impl Drop for NativeDmabufTransport {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Events emitted by the dedicated native capture worker.
#[derive(Clone, Debug)]
pub enum TransportEvent {
    Frame(DmabufFrameDescriptor),
    Error(String),
    Stopped,
}

/// Dedicated-thread driver for [`NativeDmabufTransport`].
///
/// The worker requests frames at the recording cadence, handles protocol
/// events without blocking the shell, and repeats the last completed frame
/// descriptor when the compositor has no new damage so a constant-framerate
/// encoder timeline never stalls and the scene is not re-rendered.
pub struct NativeDmabufWorker {
    rx: Receiver<TransportEvent>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl NativeDmabufWorker {
    pub fn spawn(options: RecordingOptions) -> Result<Self, String> {
        if options.target.region().is_some() {
            return Err("native-dmabuf only supports full-output capture".to_string());
        }
        let transport = NativeDmabufTransport::open(&options)?;
        let (tx, rx) = sync_channel::<TransportEvent>(2);
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = stop.clone();
        let interval = Duration::from_nanos(
            1_000_000_000 / u64::from(transport.fps()),
        );
        let thread = thread::Builder::new()
            .name("delima-native-capture".to_string())
            .spawn(move || {
                run_native_worker(transport, tx, worker_stop, interval);
            })
            .map_err(|error| format!("could not start native capture worker: {error}"))?;
        Ok(Self {
            rx,
            stop,
            thread: Some(thread),
        })
    }

    pub fn try_recv(&self) -> Option<TransportEvent> {
        self.rx.try_recv().ok()
    }

    pub fn recv_timeout(&self, timeout: Duration) -> Option<TransportEvent> {
        self.rx.recv_timeout(timeout).ok()
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for NativeDmabufWorker {
    fn drop(&mut self) {
        self.stop();
    }
}

fn run_native_worker(
    mut transport: NativeDmabufTransport,
    tx: SyncSender<TransportEvent>,
    stop: Arc<AtomicBool>,
    interval: Duration,
) {
    let mut last: Option<DmabufFrameDescriptor> = None;
    let mut next_repeat = Instant::now() + interval;
    while !stop.load(Ordering::Acquire) {
        match transport.next_frame(Duration::from_millis(2)) {
            Ok(Some(frame)) => {
                last = Some(frame.clone());
                next_repeat = Instant::now() + interval;
                match tx.try_send(TransportEvent::Frame(frame)) {
                    Ok(()) => {}
                    // Bounded queue: the encoder is busy; keep the latest
                    // frame as the repeat source and refresh it next damage.
                    Err(TrySendError::Full(_)) => transport.skipped += 1,
                    Err(TrySendError::Disconnected(_)) => break,
                }
            }
            Ok(None) => {}
            Err(error) => {
                let _ = tx.try_send(TransportEvent::Error(error));
                break;
            }
        }
        if stop.load(Ordering::Acquire) {
            break;
        }
        let now = Instant::now();
        if now >= next_repeat
            && let Some(frame) = last.as_ref()
        {
            next_repeat = now + interval;
            match tx.try_send(TransportEvent::Frame(frame.clone())) {
                Ok(()) => {}
                Err(TrySendError::Full(_)) => transport.skipped += 1,
                Err(TrySendError::Disconnected(_)) => break,
            }
        }
    }
    transport.stop();
    let _ = tx.try_send(TransportEvent::Stopped);
}

/// Pure pacing state machine for constant-framerate descriptor repetition.
#[derive(Clone, Debug)]
pub struct FrameRepeatPacer {
    interval: Duration,
    next_due: Option<Instant>,
}

impl FrameRepeatPacer {
    pub fn new(fps: u32) -> Self {
        Self {
            interval: Duration::from_nanos(1_000_000_000 / u64::from(fps.max(1))),
            next_due: None,
        }
    }

    pub fn interval(&self) -> Duration {
        self.interval
    }

    pub fn on_frame(&mut self, now: Instant) {
        self.next_due = Some(now + self.interval);
    }

    pub fn due(&self, now: Instant) -> bool {
        self.next_due.is_some_and(|due| now >= due)
    }

    pub fn take_due(&mut self, now: Instant) -> bool {
        if self.due(now) {
            self.next_due = Some(now + self.interval);
            true
        } else {
            false
        }
    }
}

/// Selects the fourcc/modifier for a native recorder session from the same
/// constraints the portal uses. Kept public for Prompt 4 encoder format setup.
pub fn choose_recorder_format(
    shm_formats: &[u32],
    dmabuf_formats: &[DmabufFormat],
    dmabuf_capable: bool,
) -> Option<(u32, u64)> {
    match choose_buffer(shm_formats, dmabuf_formats, dmabuf_capable)? {
        BufferChoice::Dmabuf {
            fourcc, modifier, ..
        } => Some((fourcc, modifier)),
        BufferChoice::Shm(_) => None,
    }
}

/// Maps a capture encoding to its DRM fourcc, used by Prompt 4.
pub fn encoding_fourcc(encoding: CaptureFormat) -> u32 {
    encoding.fourcc()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recorder::RecordTarget;

    fn options(target: RecordTarget) -> RecordingOptions {
        RecordingOptions {
            target,
            fps: 60,
            include_cursor: true,
            ..RecordingOptions::default()
        }
    }

    #[test]
    fn selector_defaults_to_legacy_without_the_env_switch() {
        let selection = select_backend(
            &options(RecordTarget::Full("DP-1".into())),
            false,
            |_| panic!("probe must not run when native is not requested"),
        );
        assert_eq!(selection.kind, CaptureBackendKind::LegacyChfr);
        assert_eq!(selection.fallback_reason, None);
    }

    #[test]
    fn selector_uses_native_when_probe_succeeds_for_full_output() {
        let selection = select_backend(
            &options(RecordTarget::Full("DP-1".into())),
            true,
            |_| Ok(()),
        );
        assert_eq!(selection.kind, CaptureBackendKind::NativeDmabuf);
        assert_eq!(selection.fallback_reason, None);
    }

    #[test]
    fn selector_falls_back_for_region_and_failed_probe() {
        let region = select_backend(
            &options(RecordTarget::Region {
                output: "DP-1".into(),
                x: 0,
                y: 0,
                width: 320,
                height: 180,
            }),
            true,
            |_| panic!("region probe must not run"),
        );
        assert_eq!(region.kind, CaptureBackendKind::LegacyChfr);
        assert!(region.fallback_reason.unwrap().contains("region"));

        let failed = select_backend(
            &options(RecordTarget::Full("DP-1".into())),
            true,
            |_| Err("no GBM render node".into()),
        );
        assert_eq!(failed.kind, CaptureBackendKind::LegacyChfr);
        assert!(failed.fallback_reason.unwrap().contains("no GBM render node"));
    }

    #[test]
    fn legacy_path_is_selected_when_native_prerequisites_are_absent() {
        let selection = select_backend(
            &options(RecordTarget::Full("DP-1".into())),
            true,
            |_| Err("wayland unavailable".into()),
        );
        assert_eq!(selection.kind, CaptureBackendKind::LegacyChfr);
    }

    #[test]
    fn fourcc_selection_prefers_argb_linear_and_rejects_invalid() {
        let dmabuf = vec![
            DmabufFormat {
                fourcc: 0x3432_5241, // ARGB8888
                modifiers: vec![0x00ff_ffff_ffff_ffff],
            },
            DmabufFormat {
                fourcc: 0x3432_5258, // XRGB8888
                modifiers: vec![4, 0],
            },
        ];
        assert_eq!(
            choose_recorder_format(&[0, 1], &dmabuf, true),
            Some((0x3432_5258, 0))
        );
        assert_eq!(choose_recorder_format(&[0, 1], &dmabuf, false), None);
        assert_eq!(encoding_fourcc(CaptureFormat::Bgra), 0x3432_5241);
    }

    #[test]
    fn damage_book_first_use_is_full_and_reused_slots_accumulate() {
        let size = (640, 480);
        let mut book = DmabufDamageBook::default();
        assert_eq!(book.request(0, size).damage, vec![DamageRegion::full(size)]);
        book.record_success(0, size, &[DamageRegion::full(size)], &[DamageRegion::full(size)]);
        assert!(book.request(0, size).known);
        assert!(book.request(0, size).damage.is_empty());

        // Slot 1 first use is full; reporting its damage must not dirty slot 0,
        // whose full sent damage already covered the same region.
        let full = DamageRegion::full(size);
        book.record_success(1, size, &[full], &[full]);
        assert!(book.request(0, size).damage.is_empty());

        // A partial scene change captured into slot 0 is accumulated for slot 1.
        let partial = DamageRegion {
            x: 10,
            y: 20,
            width: 30,
            height: 40,
        };
        book.record_success(0, size, &[], &[partial]);
        assert_eq!(book.request(1, size).damage, vec![partial]);
        book.record_success(1, size, &[partial], &[partial]);
        assert!(book.request(0, size).damage.is_empty());

        book.record_failure(1);
        assert!(!book.request(1, size).known);
        assert_eq!(book.request(1, size).damage, vec![full]);
        book.reset();
        assert!(!book.request(0, size).known);
    }

    #[test]
    fn damage_request_sent_is_a_minimum_and_reported_covers_new_regions() {
        let size = (100, 100);
        let mut book = DmabufDamageBook::default();
        let full = DamageRegion::full(size);
        book.record_success(0, size, &[full], &[full]);
        book.record_success(1, size, &[full], &[full]);
        let sent = DamageRegion {
            x: 0,
            y: 0,
            width: 10,
            height: 10,
        };
        let extra = DamageRegion {
            x: 50,
            y: 50,
            width: 10,
            height: 10,
        };
        book.record_success(0, size, &[sent], &[sent, extra]);
        assert_eq!(book.request(1, size).damage, vec![extra]);
    }

    #[test]
    fn native_transport_rejects_region_targets_before_opening_wayland() {
        let options = options(RecordTarget::Region {
            output: "DP-1".into(),
            x: 0,
            y: 0,
            width: 320,
            height: 180,
        });
        let error = match NativeDmabufTransport::open(&options) {
            Ok(_) => panic!("region capture must be rejected by native-dmabuf"),
            Err(error) => error,
        };
        assert!(error.contains("full-output"));
        let error = match NativeDmabufWorker::spawn(options) {
            Ok(_) => panic!("region capture must be rejected by native-dmabuf"),
            Err(error) => error,
        };
        assert!(error.contains("full-output"));
    }

    #[test]
    fn descriptor_metadata_and_lease_lifetime() {
        let (lease, weak) = FrameLease::new();
        let descriptor = DmabufFrameDescriptor {
            slot_id: 2,
            seq: 7,
            width: 1920,
            height: 1080,
            fourcc: 0x3432_5241,
            modifier: 0,
            planes: vec![DmabufPlaneDescriptor {
                fd: 42,
                offset: 0,
                stride: 1920 * 4,
                size: 1920 * 4 * 1080,
                maxsize: 1920 * 4 * 1080,
            }],
            damage: vec![DamageRegion {
                x: 4,
                y: 8,
                width: 16,
                height: 12,
            }],
            transform: FrameTransform::Normal,
            presentation_time_ns: Some(123_456_789),
            captured_at: Instant::now(),
            _lease: lease,
        };
        let clone = descriptor.clone();
        assert_eq!(clone.seq, 7);
        assert_eq!(clone.planes.len(), 1);
        assert_eq!(clone.planes[0].fd, 42);
        assert_eq!(clone.damage[0].width, 16);
        assert!(weak.upgrade().is_some());
        drop(clone);
        assert!(
            weak.upgrade()
                .is_some_and(|inner| !inner.released.load(Ordering::Acquire))
        );
        drop(descriptor);
        assert!(
            weak.upgrade().is_none()
                || weak
                    .upgrade()
                    .is_some_and(|inner| inner.released.load(Ordering::Acquire))
        );
    }

    fn native_details() -> NativeProbeInfo {
        NativeProbeInfo {
            width: 1920,
            height: 1080,
            fourcc: 0x3432_5241,
            modifier: 0,
            render_node: PathBuf::from("/dev/dri/renderD128"),
        }
    }

    #[test]
    fn automatic_selection_uses_native_only_with_capture_and_hardware() {
        let auto = options(RecordTarget::Full("DP-1".into()));
        let selection = select_recording_backend_inner(
            &auto,
            false,
            |_| Ok(native_details()),
            |_, _| Ok("vaapi".into()),
        );
        assert_eq!(selection.kind, CaptureBackendKind::NativeDmabuf);
        assert_eq!(selection.fallback_reason, None);

        let software = RecordingOptions {
            encoder: EncoderPreference::Software,
            ..auto.clone()
        };
        let selection = select_recording_backend_inner(
            &software,
            false,
            |_| panic!("software preference must not probe capture"),
            |_, _| panic!("software preference must not probe encoder"),
        );
        assert_eq!(selection.kind, CaptureBackendKind::LegacyChfr);
        assert!(selection.fallback_reason.unwrap().contains("software"));

        let no_capture = select_recording_backend_inner(
            &auto,
            false,
            |_| Err("wayland unavailable".into()),
            |_, _| panic!("encoder probe must not run without capture"),
        );
        assert_eq!(no_capture.kind, CaptureBackendKind::LegacyChfr);
        assert!(no_capture.fallback_reason.unwrap().contains("wayland unavailable"));

        let no_hardware = select_recording_backend_inner(
            &auto,
            false,
            |_| Ok(native_details()),
            |_, _| Err("vah264enc is not installed".into()),
        );
        assert_eq!(no_hardware.kind, CaptureBackendKind::LegacyChfr);
        assert!(
            no_hardware
                .fallback_reason
                .unwrap()
                .contains("vah264enc is not installed")
        );

        let forced = select_recording_backend_inner(
            &auto,
            true,
            |_| panic!("forced legacy must not probe capture"),
            |_, _| panic!("forced legacy must not probe encoder"),
        );
        assert_eq!(forced.kind, CaptureBackendKind::LegacyChfr);
    }

    #[test]
    fn frame_descriptor_validation_checks_size_format_and_planes() {
        let (lease, _) = FrameLease::new();
        let frame = DmabufFrameDescriptor {
            slot_id: 0,
            seq: 1,
            width: 1920,
            height: 1080,
            fourcc: 0x3432_5241,
            modifier: 0,
            planes: vec![DmabufPlaneDescriptor {
                fd: 7,
                offset: 0,
                stride: 1920 * 4,
                size: 1920 * 4 * 1080,
                maxsize: 1920 * 4 * 1080,
            }],
            damage: Vec::new(),
            transform: FrameTransform::Normal,
            presentation_time_ns: None,
            captured_at: Instant::now(),
            _lease: lease,
        };
        assert!(
            crate::native_encoder::validate_frame_descriptor(&frame, 1920, 1080, 0x3432_5241)
                .is_ok()
        );
        assert!(
            crate::native_encoder::validate_frame_descriptor(&frame, 1280, 720, 0x3432_5241)
                .is_err()
        );
        assert!(
            crate::native_encoder::validate_frame_descriptor(&frame, 1920, 1080, 0x3432_5258)
                .is_err()
        );
    }

    #[test]
    fn transport_fps_is_capped_to_output_refresh() {
        assert_eq!(effective_capture_fps(60, Some(60_000)), 60);
        assert_eq!(effective_capture_fps(120, Some(60_000)), 60);
        assert_eq!(effective_capture_fps(30, Some(144_000)), 30);
        assert_eq!(effective_capture_fps(60, None), 60);
    }

    #[test]
    fn frame_repeat_pacer_respects_interval_without_capturing() {
        let start = Instant::now();
        let mut pacer = FrameRepeatPacer::new(60);
        assert!(!pacer.due(start));
        pacer.on_frame(start);
        assert!(!pacer.due(start + Duration::from_millis(5)));
        assert!(pacer.due(start + Duration::from_millis(17)));
        assert!(pacer.take_due(start + Duration::from_millis(17)));
        assert!(!pacer.take_due(start + Duration::from_millis(18)));
        assert_eq!(pacer.interval(), Duration::from_nanos(1_000_000_000 / 60));
    }
}
