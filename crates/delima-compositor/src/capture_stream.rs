//! Non-blocking compositor capture stream socket (`delima-capture.sock`).
//!
//! A capture client speaks one newline-terminated ASCII request:
//!
//! - `LIST` reports every enabled monitor and closes.
//! - `STREAM output=<name|primary> region=<full|x,y,w,h> cursor=<0|1> fps=<1..=120>`
//!   replies `OK <width> <height> rgba8 <fps>` and then receives a sequence of
//!   binary frames: a 16-byte little-endian header (`b"CHFR"`, width, height,
//!   seq) followed by tightly packed RGBA8 pixels.
//!
//! Every stream owns a dedicated writer thread and a two-slot bounded channel.
//! The compositor only ever calls `try_send`, so a client that stops reading
//! loses frames instead of stalling rendering. Idle streams do no GPU work:
//! after the first frame a stream only re-renders when the scene changed (or
//! the cursor changed on a cursor-inclusive stream), and never faster than its
//! requested frame interval.

use std::cell::Cell;
use std::fmt::Write as _;
use std::io::{ErrorKind, Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{SyncSender, TrySendError, sync_channel};
use std::sync::Arc;
use std::time::{Duration, Instant};

use smithay::backend::renderer::gles::GlesRenderer;
use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay::reexports::rustix::event::{PollFd, PollFlags, Timespec, poll};
use smithay::utils::{Logical, Physical, Point, Rectangle, Size};
use tracing::{info, warn};

use crate::capture_pipeline::{CaptureKey, CapturePipeline, CpuPixels};
use crate::ipc::MonitorRecord;
use crate::scene::Scene;
use crate::state::State;

/// Socket file name inside the user runtime directory.
pub const SOCKET_FILE_NAME: &str = "delima-capture.sock";
/// Binary frame header magic.
pub const FRAME_MAGIC: &[u8; 4] = b"CHFR";
/// Header bytes before the RGBA8 payload.
pub const FRAME_HEADER_LEN: usize = 16;
/// Bounded per-stream queue depth (frames waiting for the writer thread).
const STREAM_QUEUE_DEPTH: usize = 2;
/// Reject absurdly long request lines instead of growing forever.
const MAX_REQUEST_BYTES: usize = 4096;
/// Delay before collecting a submitted capture readback. One display frame
/// gives the GPU time to finish the copy before `map_texture` blocks.
const CAPTURE_COLLECT_DELAY: Duration = Duration::from_millis(16);

/// Counters returned by one capture-stream service pass.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct CaptureTickStats {
    /// Bytes mapped from GPU to CPU on this tick.
    pub readback_bytes: u64,
}

/// One frame whose PBO readback was submitted on the previous tick.
#[cfg(test)]
struct PendingFrame<P> {
    payload: P,
    scene_epoch: u64,
    cursor_epoch: u64,
    seq: u32,
}

/// Single-slot state machine that holds frame N-1 while frame N is submitted.
///
/// It is deliberately GPU-free so unit tests can exercise the ordering, the
/// first-frame delay, and the reset paths (resize, lock, close).
#[cfg(test)]
struct LegacyPendingSlot<P> {
    pending: Option<PendingFrame<P>>,
}

#[cfg(test)]
impl<P> LegacyPendingSlot<P> {
    fn new() -> Self {
        Self { pending: None }
    }

    fn has_pending(&self) -> bool {
        self.pending.is_some()
    }

    /// Stores a newly submitted frame. A caller that respects
    /// [`Self::has_pending`] never evicts an uncollected frame.
    fn store(&mut self, frame: PendingFrame<P>) -> Option<PendingFrame<P>> {
        self.pending.replace(frame)
    }

    /// Takes the previously submitted frame for mapping and packet emission.
    fn take_completed(&mut self) -> Option<PendingFrame<P>> {
        self.pending.take()
    }

    /// Drops any pending mapping; used on resize, lock, or client close.
    fn clear(&mut self) -> Option<PendingFrame<P>> {
        self.pending.take()
    }
}

/// Runtime directory capture socket path.
///
/// Prefers `$XDG_RUNTIME_DIR`; falls back to `/run/user/<uid>` parsed from
/// `/proc/self/status`, matching `delima-ipc`.
#[must_use]
pub fn default_socket_path() -> PathBuf {
    let directory = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(format!("/run/user/{}", runtime_uid())));
    directory.join(SOCKET_FILE_NAME)
}

/// Numeric uid parsed from `/proc/self/status`, falling back to 0.
fn runtime_uid() -> u32 {
    let Ok(status) = std::fs::read_to_string("/proc/self/status") else {
        return 0;
    };
    status
        .lines()
        .find_map(|line| line.strip_prefix("Uid:"))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|value| value.parse().ok())
        .unwrap_or(0)
}

/// One parsed client request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CaptureRequest {
    List,
    Stream(StreamRequest),
}

/// Parameters of a `STREAM` request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StreamRequest {
    pub output: String,
    pub region: RegionRequest,
    pub include_cursor: bool,
    pub fps: u32,
}

/// Requested output region, in output physical pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RegionRequest {
    Full,
    Rect {
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    },
}

fn parse_region(value: &str) -> Result<RegionRequest, String> {
    if value == "full" {
        return Ok(RegionRequest::Full);
    }
    let parts: Vec<&str> = value.split(',').collect();
    if parts.len() != 4 {
        return Err("region must be full or x,y,w,h".to_owned());
    }
    let x = parts[0]
        .parse::<i32>()
        .map_err(|_| "region x is not an integer".to_owned())?;
    let y = parts[1]
        .parse::<i32>()
        .map_err(|_| "region y is not an integer".to_owned())?;
    let width = parts[2]
        .parse::<i32>()
        .map_err(|_| "region width is not an integer".to_owned())?;
    let height = parts[3]
        .parse::<i32>()
        .map_err(|_| "region height is not an integer".to_owned())?;
    Ok(RegionRequest::Rect {
        x,
        y,
        width,
        height,
    })
}

/// Parses one newline-trimmed ASCII request line.
pub(crate) fn parse_request_line(line: &str) -> Result<CaptureRequest, String> {
    let line = line.trim_end_matches(['\r', '\n']);
    let mut parts = line.split_ascii_whitespace();
    let Some(command) = parts.next() else {
        return Err("empty request".to_owned());
    };
    match command {
        "LIST" => {
            if parts.next().is_some() {
                return Err("LIST takes no arguments".to_owned());
            }
            Ok(CaptureRequest::List)
        }
        "STREAM" => {
            let mut output: Option<String> = None;
            let mut region: Option<RegionRequest> = None;
            let mut cursor: Option<bool> = None;
            let mut fps: Option<u32> = None;
            for token in parts {
                let Some((key, value)) = token.split_once('=') else {
                    return Err(format!("malformed field '{token}'"));
                };
                match key {
                    "output" => {
                        if value.is_empty() {
                            return Err("output name is empty".to_owned());
                        }
                        if output.replace(value.to_owned()).is_some() {
                            return Err("duplicate output field".to_owned());
                        }
                    }
                    "region" => {
                        if region.is_some() {
                            return Err("duplicate region field".to_owned());
                        }
                        region = Some(parse_region(value)?);
                    }
                    "cursor" => {
                        if cursor.is_some() {
                            return Err("duplicate cursor field".to_owned());
                        }
                        cursor = Some(match value {
                            "0" => false,
                            "1" => true,
                            _ => return Err("cursor must be 0 or 1".to_owned()),
                        });
                    }
                    "fps" => {
                        if fps.is_some() {
                            return Err("duplicate fps field".to_owned());
                        }
                        let parsed = value
                            .parse::<u32>()
                            .map_err(|_| "fps is not an integer".to_owned())?;
                        if !(1..=120).contains(&parsed) {
                            return Err("fps must be between 1 and 120".to_owned());
                        }
                        fps = Some(parsed);
                    }
                    _ => return Err(format!("unknown field '{key}'")),
                }
            }
            let output = output.ok_or_else(|| "missing output field".to_owned())?;
            let region = region.ok_or_else(|| "missing region field".to_owned())?;
            let include_cursor = cursor.ok_or_else(|| "missing cursor field".to_owned())?;
            let fps = fps.ok_or_else(|| "missing fps field".to_owned())?;
            Ok(CaptureRequest::Stream(StreamRequest {
                output,
                region,
                include_cursor,
                fps,
            }))
        }
        _ => Err(format!("unknown request '{command}'")),
    }
}

/// One enabled monitor as the capture socket reports it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct OutputView {
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub phys_w: u32,
    pub phys_h: u32,
    pub logical_w: u32,
    pub logical_h: u32,
    pub refresh_mhz: u32,
    pub primary: bool,
    pub scale: f64,
}

/// Enabled monitor snapshot, with the first enabled record marked primary.
pub(crate) fn output_views(monitors: &[MonitorRecord]) -> Vec<OutputView> {
    let mut views = Vec::new();
    let mut first = true;
    for monitor in monitors.iter().filter(|monitor| monitor.enabled) {
        let scale = if monitor.scale_milli > 0 {
            f64::from(monitor.scale_milli) / 1000.0
        } else {
            1.0
        };
        let (logical_w, logical_h) = crate::monitors::logical_size(
            monitor.width.min(i32::MAX as u32) as i32,
            monitor.height.min(i32::MAX as u32) as i32,
            scale,
        );
        views.push(OutputView {
            name: monitor.connector.clone(),
            x: monitor.x,
            y: monitor.y,
            phys_w: monitor.width,
            phys_h: monitor.height,
            logical_w: logical_w.max(0) as u32,
            logical_h: logical_h.max(0) as u32,
            refresh_mhz: monitor.refresh_mhz,
            primary: first,
            scale,
        });
        first = false;
    }
    views
}

/// Formats the complete `LIST` reply.
pub(crate) fn list_reply(monitors: &[MonitorRecord]) -> String {
    let mut reply = String::new();
    for view in output_views(monitors) {
        let _ = writeln!(
            reply,
            "OUTPUT {} {} {} {} {} {} {} {} {}",
            view.name,
            view.x,
            view.y,
            view.phys_w,
            view.phys_h,
            view.logical_w,
            view.logical_h,
            view.refresh_mhz,
            u8::from(view.primary)
        );
    }
    reply.push_str("END\n");
    reply
}

/// Validated stream configuration.
#[derive(Clone, Debug)]
struct StreamConfig {
    name: String,
    origin: Point<i32, Logical>,
    output_size: Size<i32, Physical>,
    scale: f64,
    region: Rectangle<i32, Physical>,
    include_cursor: bool,
    fps: u32,
    interval: Duration,
}

fn resolve_stream(
    monitors: &[MonitorRecord],
    request: &StreamRequest,
) -> Result<StreamConfig, String> {
    let views = output_views(monitors);
    let view = if request.output == "primary" {
        views.iter().find(|view| view.primary)
    } else {
        views.iter().find(|view| view.name == request.output)
    }
    .ok_or_else(|| format!("unknown output '{}'", request.output))?;
    let phys_w = view.phys_w.min(i32::MAX as u32) as i32;
    let phys_h = view.phys_h.min(i32::MAX as u32) as i32;
    let (x, y, width, height) = match request.region {
        RegionRequest::Full => (0, 0, phys_w, phys_h),
        RegionRequest::Rect {
            x,
            y,
            width,
            height,
        } => (x, y, width, height),
    };
    let region = crate::scene::clamp_output_region(x, y, width, height, phys_w, phys_h)
        .ok_or_else(|| "region is outside the output".to_owned())?;
    let interval_nanos = 1_000_000_000u64 / u64::from(request.fps.max(1));
    Ok(StreamConfig {
        name: view.name.clone(),
        origin: Point::from((view.x, view.y)),
        output_size: Size::from((phys_w, phys_h)),
        scale: view.scale,
        region,
        include_cursor: request.include_cursor,
        fps: request.fps,
        interval: Duration::from_nanos(interval_nanos.max(1)),
    })
}

/// Formats the `OK` reply for a validated stream request.
fn stream_ok_reply(config: &StreamConfig) -> String {
    format!(
        "OK {} {} rgba8 {}\n",
        config.region.size.w.max(0),
        config.region.size.h.max(0),
        config.fps
    )
}

/// 16-byte little-endian `CHFR` header.
pub(crate) fn frame_header(width: u32, height: u32, seq: u32) -> [u8; FRAME_HEADER_LEN] {
    let mut header = [0u8; FRAME_HEADER_LEN];
    header[0..4].copy_from_slice(FRAME_MAGIC);
    header[4..8].copy_from_slice(&width.to_le_bytes());
    header[8..12].copy_from_slice(&height.to_le_bytes());
    header[12..16].copy_from_slice(&seq.to_le_bytes());
    header
}

/// Copy the bottom-up GL mapping straight into the top-down CHFR packet.
/// The recorder never needs an intermediate full-sized RGBA allocation.
#[cfg(test)]
pub(crate) fn build_frame_packet(
    width: u32,
    height: u32,
    seq: u32,
    pixels: &[u8],
) -> Result<Vec<u8>, String> {
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| "frame dimensions overflow".to_owned())?;
    if pixels.len() != expected {
        return Err(format!(
            "pixel payload is {} bytes, expected {expected} for {width}x{height} rgba8",
            pixels.len()
        ));
    }
    let mut packet = Vec::with_capacity(FRAME_HEADER_LEN + expected);
    packet.extend_from_slice(&frame_header(width, height, seq));
    if width != 0 {
        for row in pixels.rchunks_exact(width as usize * 4) {
            packet.extend_from_slice(row);
        }
    }
    Ok(packet)
}

/// Builds a `CHFR` packet for `region` out of one shared top-down RGBA8 frame.
///
/// Unlike [`build_frame_packet`] the shared pipeline already stores rows in
/// top-down order, so this copies the requested region directly without an
/// intermediate allocation of the full output.
pub(crate) fn build_region_packet(
    width: u32,
    height: u32,
    seq: u32,
    full_pixels: &[u8],
    full_width: u32,
    full_height: u32,
    region: Rectangle<i32, Physical>,
) -> Result<Vec<u8>, String> {
    let full_expected = (full_width as usize)
        .checked_mul(full_height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| "shared frame dimensions overflow".to_owned())?;
    if full_pixels.len() != full_expected {
        return Err(format!(
            "shared frame is {} bytes, expected {full_expected}",
            full_pixels.len()
        ));
    }
    if region.loc.x < 0
        || region.loc.y < 0
        || region.size.w <= 0
        || region.size.h <= 0
        || region.loc.x.saturating_add(region.size.w) > full_width as i32
        || region.loc.y.saturating_add(region.size.h) > full_height as i32
    {
        return Err(format!(
            "capture region {region:?} is outside {full_width}x{full_height}"
        ));
    }
    if region.size.w as u32 != width || region.size.h as u32 != height {
        return Err(format!(
            "packet size {width}x{height} does not match region {:?}",
            region.size
        ));
    }
    let row_bytes = width as usize * 4;
    let expected = row_bytes
        .checked_mul(height as usize)
        .ok_or_else(|| "packet dimensions overflow".to_owned())?;
    let mut packet = Vec::with_capacity(FRAME_HEADER_LEN + expected);
    packet.extend_from_slice(&frame_header(width, height, seq));
    let full_stride = full_width as usize * 4;
    for row in 0..region.size.h as usize {
        let start = (region.loc.y as usize + row) * full_stride + region.loc.x as usize * 4;
        packet.extend_from_slice(&full_pixels[start..start + row_bytes]);
    }
    Ok(packet)
}

/// Result of offering a frame to a stream's writer queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EnqueueOutcome {
    Sent,
    /// Queue full: the frame was dropped for this slow client.
    Dropped,
    /// The writer thread exited (client disconnected).
    Disconnected,
}

/// Non-blocking queue offer; never waits on a slow client.
pub(crate) fn try_enqueue(sender: &SyncSender<Vec<u8>>, packet: Vec<u8>) -> EnqueueOutcome {
    match sender.try_send(packet) {
        Ok(()) => EnqueueOutcome::Sent,
        Err(TrySendError::Full(_)) => EnqueueOutcome::Dropped,
        Err(TrySendError::Disconnected(_)) => EnqueueOutcome::Disconnected,
    }
}

struct PendingClient {
    stream: UnixStream,
    buffer: Vec<u8>,
}

enum ReadOutcome {
    NeedMore,
    Closed,
    Line(String),
}

fn read_request_line(client: &mut PendingClient) -> ReadOutcome {
    let mut chunk = [0u8; 512];
    loop {
        match client.stream.read(&mut chunk) {
            Ok(0) => return ReadOutcome::Closed,
            Ok(count) => {
                client.buffer.extend_from_slice(&chunk[..count]);
                if let Some(position) = client.buffer.iter().position(|byte| *byte == b'\n') {
                    let line = String::from_utf8_lossy(&client.buffer[..position]).into_owned();
                    return ReadOutcome::Line(line);
                }
                if client.buffer.len() > MAX_REQUEST_BYTES {
                    return ReadOutcome::Closed;
                }
            }
            Err(error) if error.kind() == ErrorKind::WouldBlock => return ReadOutcome::NeedMore,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return ReadOutcome::Closed,
        }
    }
}

struct StreamClient {
    config: StreamConfig,
    sender: SyncSender<Vec<u8>>,
    /// Accepted frames not yet written by the writer thread.
    pending_frames: Arc<AtomicUsize>,
    seq: u32,
    first_frame: bool,
    last_capture: Option<Instant>,
    last_delivered_seq: u64,
}

impl StreamClient {
    fn new(
        config: StreamConfig,
        sender: SyncSender<Vec<u8>>,
        pending_frames: Arc<AtomicUsize>,
    ) -> Self {
        Self {
            config,
            sender,
            pending_frames,
            seq: 0,
            first_frame: true,
            last_capture: None,
            last_delivered_seq: 0,
        }
    }

    fn capture_key(&self, state: &State) -> CaptureKey {
        CaptureKey::from_state(
            state,
            &self.config.name,
            self.config.origin,
            self.config.output_size,
            self.config.scale,
            self.config.include_cursor,
        )
    }

    fn queue_full(&self) -> bool {
        self.pending_frames.load(Ordering::Acquire) >= STREAM_QUEUE_DEPTH
    }

    /// Reserves one bounded queue slot and offers `packet`. The reservation is
    /// released by the writer thread after it writes the packet, or immediately
    /// when the channel refuses it.
    fn try_enqueue(&self, packet: Vec<u8>) -> EnqueueOutcome {
        let reserved = self.pending_frames.fetch_update(
            Ordering::AcqRel,
            Ordering::Acquire,
            |pending| (pending < STREAM_QUEUE_DEPTH).then_some(pending + 1),
        );
        if reserved.is_err() {
            return EnqueueOutcome::Dropped;
        }
        match try_enqueue(&self.sender, packet) {
            EnqueueOutcome::Sent => EnqueueOutcome::Sent,
            outcome => {
                self.pending_frames.fetch_sub(1, Ordering::AcqRel);
                outcome
            }
        }
    }

    fn collection_delay(&self, now: Instant) -> Option<Duration> {
        let elapsed = now.saturating_duration_since(self.last_capture?);
        self.config.interval.min(CAPTURE_COLLECT_DELAY)
            .checked_sub(elapsed)
            .filter(|delay| !delay.is_zero())
    }

    /// Invalidates shared-frame pacing after a mode/layout change.
    fn reset_capture_pipeline(&mut self) {
        self.first_frame = true;
        self.last_capture = None;
        self.last_delivered_seq = 0;
    }

    /// Refreshes output geometry from the monitor snapshot.
    ///
    /// A mode or layout change invalidates the pending mapping and pooled
    /// texture and forces a fresh frame, so no stale-size readback is ever
    /// emitted. A missing monitor snapshot leaves the stream untouched.
    fn refresh_output(&mut self, state: &State) -> Result<(), String> {
        let Some((origin, size, scale)) = current_output_geometry(state, &self.config.name) else {
            if !state.monitors().is_empty() {
                return Err("output is no longer available".to_owned());
            }
            return Ok(());
        };
        if origin == self.config.origin
            && size == self.config.output_size
            && (scale - self.config.scale).abs() < f64::EPSILON
        {
            return Ok(());
        }
        self.reset_capture_pipeline();
        self.config.origin = origin;
        self.config.output_size = size;
        self.config.scale = scale;
        let region = self.config.region;
        self.config.region = crate::scene::clamp_output_region(
            region.loc.x,
            region.loc.y,
            region.size.w,
            region.size.h,
            size.w,
            size.h,
        )
        .ok_or_else(|| "capture region is outside the resized output".to_owned())?;
        // Force a fresh shared frame at the new size rather than reusing a
        // stale-size target or returning only when the scene changes.
        self.reset_capture_pipeline();
        Ok(())
    }
}

type OutputGeometry = (Point<i32, Logical>, Size<i32, Physical>, f64);

/// Resolves the stream's current monitor geometry without allocating.
fn current_output_geometry(state: &State, name: &str) -> Option<OutputGeometry> {
    let monitor = state
        .monitors()
        .iter()
        .find(|monitor| monitor.enabled && monitor.connector == name)?;
    let scale = if monitor.scale_milli > 0 {
        f64::from(monitor.scale_milli) / 1000.0
    } else {
        1.0
    };
    Some((
        Point::from((monitor.x, monitor.y)),
        Size::from((
            monitor.width.min(i32::MAX as u32) as i32,
            monitor.height.min(i32::MAX as u32) as i32,
        )),
        scale,
    ))
}

/// Bound capture socket and active streams.
pub struct CaptureServer {
    listener: Option<UnixListener>,
    path: Option<PathBuf>,
    pending: Vec<PendingClient>,
    streams: Vec<StreamClient>,
    wakeup_armed: Rc<Cell<bool>>,
    /// Set by the calloop listener watch when a connection may be waiting.
    listener_ready: bool,
    /// Whether a calloop fd watch drives acceptance instead of a `poll(2)`.
    watch_driven: bool,
}

impl Default for CaptureServer {
    fn default() -> Self {
        Self {
            listener: None,
            path: None,
            pending: Vec::new(),
            streams: Vec::new(),
            wakeup_armed: Rc::new(Cell::new(false)),
            listener_ready: false,
            watch_driven: false,
        }
    }
}

impl Drop for CaptureServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl CaptureServer {
    /// Binds the non-blocking listener, replacing a stale socket file.
    pub(crate) fn bind(&mut self, path: &Path) -> std::io::Result<()> {
        self.shutdown();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        // A leftover socket from a crashed run would block `bind`.
        let _ = std::fs::remove_file(path);
        let listener = UnixListener::bind(path)?;
        listener.set_nonblocking(true)?;
        self.path = Some(path.to_path_buf());
        self.listener = Some(listener);
        Ok(())
    }

    /// Duplicates the listener fd for calloop wakeup registration.
    pub(crate) fn try_clone_fd(&self) -> Option<OwnedFd> {
        self.listener.as_ref()?.as_fd().try_clone_to_owned().ok()
    }

    /// Drops the listener and removes the bound socket file.
    pub(crate) fn shutdown(&mut self) {
        self.listener = None;
        self.pending.clear();
        self.streams.clear();
        self.listener_ready = false;
        self.watch_driven = false;
        if let Some(path) = self.path.take() {
            let _ = std::fs::remove_file(path);
        }
    }

    /// Records that the calloop fd watch observed the listener readable.
    pub(crate) fn note_listener_readable(&mut self) {
        self.listener_ready = true;
    }

    /// Routes acceptance through the calloop fd watch instead of `poll(2)`.
    ///
    /// Until this is called the server probes readiness itself, so backends
    /// or tests without a listener watch keep accepting promptly.
    pub(crate) fn drive_accept_from_watch(&mut self) {
        self.watch_driven = true;
    }

    pub(crate) fn has_streams(&self) -> bool {
        !self.streams.is_empty()
    }

    /// Whether accepted connections are still waiting for their request line.
    pub(crate) fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    /// Whether any active stream requested the cursor to be composited.
    ///
    /// Cursor-only motion can stay on the hardware `move_cursor` fast path
    /// while the active streams are all cursorless.
    pub(crate) fn has_cursor_streams(&self) -> bool {
        self.streams
            .iter()
            .any(|stream| stream.config.include_cursor)
    }

    /// Whether any active stream is running at a continuous 60fps-or-higher
    /// cadence, where offscreen per-window captures must not compete for GPU.
    pub(crate) fn has_continuous_stream(&self) -> bool {
        self.streams.iter().any(|stream| stream.config.fps >= 60)
    }

    fn take_streams(&mut self) -> Vec<StreamClient> {
        std::mem::take(&mut self.streams)
    }

    fn restore_streams(&mut self, streams: Vec<StreamClient>) {
        self.streams = streams;
    }

    /// Drops every active stream, closing its socket; used when the session
    /// locks so a screencast can never observe the desktop.
    pub(crate) fn drop_streams(&mut self) {
        self.streams.clear();
    }

    /// Accepts new connections and reads one request line from each client.
    ///
    /// While `locked` is true, `LIST` remains available but `STREAM` requests
    /// are refused: capture is blocked for the duration of the lock.
    pub(crate) fn poll_requests(&mut self, monitors: &[MonitorRecord], locked: bool) {
        // Idle ticks must not call `accept(2)`: the calloop watch already
        // wakes the loop when a connection arrives, and without a watch a
        // zero-timeout `poll(2)` is one readiness probe instead of a failing
        // accept. Pending clients are still drained on every tick.
        let accept_ready = match self.listener.as_ref() {
            None => false,
            Some(listener) => {
                if self.watch_driven {
                    std::mem::take(&mut self.listener_ready)
                } else {
                    listener_readable(listener)
                }
            }
        };
        let mut accepted = Vec::new();
        if accept_ready && let Some(listener) = self.listener.as_ref() {
            loop {
                match listener.accept() {
                    Ok((stream, _)) => {
                        if stream.set_nonblocking(true).is_err() {
                            continue;
                        }
                        accepted.push(PendingClient {
                            stream,
                            buffer: Vec::new(),
                        });
                    }
                    Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                    Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                    Err(error) => {
                        warn!(%error, "capture socket accept failed");
                        break;
                    }
                }
            }
        }
        self.pending.extend(accepted);

        let pending = std::mem::take(&mut self.pending);
        let mut keep = Vec::new();
        for mut client in pending {
            match read_request_line(&mut client) {
                ReadOutcome::NeedMore => keep.push(client),
                ReadOutcome::Closed => {}
                ReadOutcome::Line(line) => {
                    let PendingClient { stream, .. } = client;
                    handle_request_line(stream, &line, monitors, &mut self.streams, locked);
                }
            }
        }
        self.pending = keep;
    }

    /// Number of active streams (for diagnostics/tests).
    #[cfg(test)]
    #[must_use]
    pub(crate) fn active_streams(&self) -> usize {
        self.streams.len()
    }
}

/// Whether the non-blocking listener has a connection waiting.
///
/// A zero-timeout `poll(2)` avoids the failing `accept(2)` syscall on every
/// idle tick for servers that have no calloop watch feeding them. A poll
/// error falls back to `accept`, which is non-blocking.
fn listener_readable(listener: &UnixListener) -> bool {
    let mut fds = [PollFd::new(listener, PollFlags::IN)];
    let timeout = Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    match poll(&mut fds, Some(&timeout)) {
        Ok(ready) => ready > 0 && fds[0].revents().intersects(PollFlags::IN),
        Err(_) => true,
    }
}

fn write_reply(stream: &UnixStream, bytes: &[u8]) -> std::io::Result<()> {
    stream.set_nonblocking(false)?;
    let _ = stream.set_write_timeout(Some(Duration::from_millis(100)));
    let mut writer = stream;
    writer.write_all(bytes)
}

fn handle_request_line(
    stream: UnixStream,
    line: &str,
    monitors: &[MonitorRecord],
    streams: &mut Vec<StreamClient>,
    locked: bool,
) {
    match parse_request_line(line) {
        Ok(CaptureRequest::List) => {
            let reply = list_reply(monitors);
            let _ = write_reply(&stream, reply.as_bytes());
        }
        Ok(CaptureRequest::Stream(_request)) if locked => {
            let _ = write_reply(&stream, b"ERR session locked\n");
        }
        Ok(CaptureRequest::Stream(request)) => match resolve_stream(monitors, &request) {
            Ok(config) => {
                let reply = stream_ok_reply(&config);
                if write_reply(&stream, reply.as_bytes()).is_err() {
                    return;
                }
                if stream.set_nonblocking(false).is_err() {
                    return;
                }
                let (sender, receiver) = sync_channel::<Vec<u8>>(STREAM_QUEUE_DEPTH);
                let pending_frames = Arc::new(AtomicUsize::new(0));
                let writer_pending = pending_frames.clone();
                let spawn = std::thread::Builder::new()
                    .name("delima-capture-writer".into())
                    .spawn(move || {
                        let mut writer = stream;
                        while let Ok(packet) = receiver.recv() {
                            let result = writer.write_all(&packet);
                            writer_pending.fetch_sub(1, Ordering::AcqRel);
                            if result.is_err() {
                                while receiver.try_recv().is_ok() {
                                    writer_pending.fetch_sub(1, Ordering::AcqRel);
                                }
                                break;
                            }
                        }
                    });
                match spawn {
                    Ok(_) => streams.push(StreamClient::new(config, sender, pending_frames)),
                    Err(error) => warn!(%error, "failed to spawn capture writer thread"),
                }
            }
            Err(reason) => {
                let reply = format!("ERR {reason}\n");
                let _ = write_reply(&stream, reply.as_bytes());
            }
        },
        Err(reason) => {
            let reply = format!("ERR {reason}\n");
            let _ = write_reply(&stream, reply.as_bytes());
        }
    }
}

pub(crate) fn arm_wakeup(state: &mut State, delay: Duration) {
    let armed = state.capture_stream.wakeup_armed.clone();
    if armed.replace(true) {
        return;
    }
    let Some(handle) = state.loop_handle() else {
        armed.set(false);
        return;
    };
    let callback_armed = armed.clone();
    let delay = delay.max(Duration::from_millis(1));
    let inserted = handle.insert_source(
        Timer::from_duration(delay),
        move |_, _, state: &mut State| {
            callback_armed.set(false);
            state.mark_capture_redraw();
            TimeoutAction::Drop
        },
    );
    if inserted.is_err() {
        armed.set(false);
    }
}

/// Services the capture socket and active streams for one render tick.
///
/// A continuous stream runs one tick behind: frame N-1's PBO readback is
/// mapped and enqueued first, then frame N is rendered and copied into a new
/// PBO. The first frame therefore only arms the pipeline; its packet is sent
/// on the next eligible tick after the GPU has had a frame to finish.
pub(crate) fn tick(
    state: &mut State,
    renderer: &mut GlesRenderer,
    scene: &mut Scene,
    pipeline: &mut CapturePipeline,
) -> CaptureTickStats {
    let stats = CaptureTickStats::default();
    if state.session_lock_active() {
        // Reject new stream requests and close existing ones: a screencast
        // must never see a locked desktop. Dropping the stream also drops its
        // pending queue and shared-reference.
        state.poll_capture_stream();
        if state.capture_stream.has_pending() {
            arm_wakeup(state, Duration::from_millis(1));
        }
        state.capture_stream.drop_streams();
        return stats;
    }
    state.poll_capture_stream();
    if state.capture_stream.has_pending() {
        // A connection was accepted before its request bytes arrived. Keep
        // waking the render loop until the line is complete; an idle KMS loop
        // has no other source that would revisit the pending client.
        arm_wakeup(state, Duration::from_millis(1));
    }
    if !state.capture_stream.has_streams() {
        return stats;
    }
    let streams = state.capture_stream.take_streams();
    let now = Instant::now();
    let mut keep = Vec::with_capacity(streams.len());
    let mut next_wake: Option<Duration> = None;

    for mut stream in streams {
        if let Err(error) = stream.refresh_output(state) {
            info!(%error, output = %stream.config.name, "capture stream closed after output change");
            continue;
        }
        let key = stream.capture_key(state);
        pipeline.mark_active(&key);

        // A stalled consumer never requests a shared render or blocks other
        // consumers; it simply skips frames until its bounded queue drains.
        if stream.queue_full() {
            pipeline.record_skip();
            keep.push(stream);
            continue;
        }

        let latest = pipeline.current_seq(&key);
        let wants = stream.first_frame
            || latest.is_none()
            || pipeline.needs_render(&key, state)
            || latest.is_some_and(|seq| seq > stream.last_delivered_seq);
        if !wants {
            keep.push(stream);
            continue;
        }

        let awaiting_readback = pipeline.has_pending_cpu(&key);
        if pipeline.pending_cpu_waiting_for_fence(&key) {
            next_wake = Some(next_wake.map_or(Duration::from_millis(1), |current| {
                current.min(Duration::from_millis(1))
            }));
            keep.push(stream);
            continue;
        }
        if awaiting_readback
            && let Some(delay) = stream.collection_delay(now)
        {
            next_wake = Some(next_wake.map_or(delay, |current| current.min(delay)));
            keep.push(stream);
            continue;
        }

        if !awaiting_readback
            && let Some(last) = stream.last_capture
        {
            let elapsed = now.saturating_duration_since(last);
            if elapsed < stream.config.interval {
                let remaining = stream.config.interval - elapsed;
                next_wake = Some(next_wake.map_or(remaining, |current| current.min(remaining)));
                keep.push(stream);
                continue;
            }
        }

        if let Err(error) = pipeline.ensure_render(&key, state, renderer, scene) {
            warn!(%error, output = %stream.config.name, "capture stream render failed");
            keep.push(stream);
            continue;
        }
        match pipeline.cpu_pixels(&key, renderer) {
            Ok(CpuPixels::Ready(pixels)) => {
                if !stream.first_frame && pixels.seq <= stream.last_delivered_seq {
                    keep.push(stream);
                    continue;
                }
                let width = stream.config.region.size.w.max(0) as u32;
                let height = stream.config.region.size.h.max(0) as u32;
                let packet = match build_region_packet(
                    width,
                    height,
                    stream.seq,
                    &pixels.pixels,
                    pixels.width.max(0) as u32,
                    pixels.height.max(0) as u32,
                    stream.config.region,
                ) {
                    Ok(packet) => packet,
                    Err(error) => {
                        warn!(%error, output = %stream.config.name, "capture stream packet failed");
                        keep.push(stream);
                        continue;
                    }
                };
                match stream.try_enqueue(packet) {
                    EnqueueOutcome::Sent => {
                        stream.seq = stream.seq.wrapping_add(1);
                        stream.last_delivered_seq = pixels.seq;
                        stream.first_frame = false;
                        if !awaiting_readback {
                            stream.last_capture = Some(now);
                        }
                        pipeline.record_delivery();
                        keep.push(stream);
                    }
                    EnqueueOutcome::Dropped => {
                        pipeline.record_skip();
                        // Keep `last_delivered_seq` unchanged so the next
                        // successful frame still covers every skipped change.
                        keep.push(stream);
                    }
                    EnqueueOutcome::Disconnected => {
                        info!(output = %stream.config.name, "capture stream client disconnected");
                    }
                }
            }
            Ok(CpuPixels::Pending(delay)) => {
                stream.last_capture = Some(now);
                next_wake = Some(next_wake.map_or(delay, |current| current.min(delay)));
                keep.push(stream);
            }
            Err(error) => {
                warn!(%error, output = %stream.config.name, "capture stream readback failed");
                keep.push(stream);
            }
        }
    }

    state.capture_stream.restore_streams(keep);
    if let Some(delay) = next_wake {
        arm_wakeup(state, delay);
    }
    stats
}

#[cfg(test)]
mod tests {
    use super::*;

    #[expect(clippy::too_many_arguments)]
    fn monitor(
        connector: &str,
        enabled: bool,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
        refresh_mhz: u32,
        scale_milli: u32,
    ) -> MonitorRecord {
        MonitorRecord {
            connector: connector.to_owned(),
            make_model: "DELIMA Test".into(),
            enabled,
            width,
            height,
            refresh_mhz,
            scale_milli,
            x,
            y,
            physical_mm: (0, 0),
            modes: Vec::new(),
        }
    }

    fn stream_client(include_cursor: bool) -> StreamClient {
        let (sender, _receiver) = sync_channel::<Vec<u8>>(1);
        StreamClient::new(
            StreamConfig {
                name: "DP-1".into(),
                origin: Point::from((0, 0)),
                output_size: Size::from((1920, 1080)),
                scale: 1.0,
                region: Rectangle::new(Point::from((0, 0)), Size::from((100, 100))),
                include_cursor,
                fps: 60,
                interval: Duration::from_millis(16),
            },
            sender,
            Arc::new(AtomicUsize::new(0)),
        )
    }

    fn pending_frame(seq: u32) -> PendingFrame<u32> {
        PendingFrame {
            payload: seq,
            scene_epoch: 7,
            cursor_epoch: 3,
            seq,
        }
    }

    #[test]
    fn has_cursor_streams_tracks_active_cursor_requests() {
        let mut server = CaptureServer::default();
        assert!(!server.has_cursor_streams());
        server.streams.push(stream_client(false));
        assert!(
            !server.has_cursor_streams(),
            "cursorless streams keep the hardware move_cursor path"
        );
        server.streams.push(stream_client(true));
        assert!(server.has_cursor_streams());
    }

    #[test]
    fn capture_pipeline_holds_first_frame_and_emits_it_next_tick() {
        let mut pipeline = LegacyPendingSlot::new();
        assert!(pipeline.store(pending_frame(0)).is_none());
        assert!(pipeline.has_pending(), "the first frame stays pending");

        let first = pipeline.take_completed().expect("first frame");
        assert_eq!(first.seq, 0);
        assert_eq!(first.payload, 0);
        assert!(!pipeline.has_pending());

        assert!(pipeline.store(pending_frame(1)).is_none());
        let second = pipeline.take_completed().expect("second frame");
        assert_eq!(second.seq, 1);
        assert_eq!(second.payload, 1);
        assert_eq!(second.scene_epoch, 7);
        assert_eq!(second.cursor_epoch, 3);
    }

    #[test]
    fn capture_pipeline_clear_discards_pending_on_resize_lock_or_close() {
        let mut pipeline = LegacyPendingSlot::new();
        assert!(pipeline.store(pending_frame(9)).is_none());
        assert!(pipeline.clear().is_some());
        assert!(!pipeline.has_pending());
        assert!(pipeline.take_completed().is_none());
    }

    #[test]
    fn parses_list_and_stream_requests() {
        assert_eq!(parse_request_line("LIST\n"), Ok(CaptureRequest::List));
        assert_eq!(
            parse_request_line("STREAM output=primary region=10,20,300,400 cursor=1 fps=60\n"),
            Ok(CaptureRequest::Stream(StreamRequest {
                output: "primary".into(),
                region: RegionRequest::Rect {
                    x: 10,
                    y: 20,
                    width: 300,
                    height: 400,
                },
                include_cursor: true,
                fps: 60,
            }))
        );
        assert_eq!(
            parse_request_line("STREAM output=DP-1 region=full cursor=0 fps=120\r\n"),
            Ok(CaptureRequest::Stream(StreamRequest {
                output: "DP-1".into(),
                region: RegionRequest::Full,
                include_cursor: false,
                fps: 120,
            }))
        );
        assert!(parse_request_line("LIST extra\n").is_err());
        assert!(parse_request_line("STREAM output=DP-1 region=full cursor=0\n").is_err());
        assert!(parse_request_line("STREAM output=DP-1 region=full cursor=2 fps=60\n").is_err());
        assert!(parse_request_line("STREAM output=DP-1 region=full cursor=0 fps=0\n").is_err());
        assert!(parse_request_line("STREAM output=DP-1 region=full cursor=0 fps=121\n").is_err());
        assert!(parse_request_line("STREAM output=DP-1 region=1,2,3 cursor=0 fps=60\n").is_err());
        assert!(
            parse_request_line("STREAM output=DP-1 region=full cursor=0 fps=60 extra=1\n").is_err()
        );
        assert!(parse_request_line("\n").is_err());
    }

    #[test]
    fn list_reports_enabled_monitors_with_logical_sizes_and_primary() {
        let monitors = vec![
            monitor("DP-1", true, 0, 0, 1920, 1080, 60_000, 1000),
            monitor("HDMI-A-1", true, 1920, 0, 2560, 1440, 144_000, 1500),
            monitor("DP-2", false, 0, 0, 800, 600, 60_000, 1000),
        ];
        assert_eq!(
            list_reply(&monitors),
            concat!(
                "OUTPUT DP-1 0 0 1920 1080 1920 1080 60000 1\n",
                "OUTPUT HDMI-A-1 1920 0 2560 1440 1707 960 144000 0\n",
                "END\n"
            )
        );
    }

    #[test]
    fn stream_resolution_selects_primary_and_clamps_regions() {
        let monitors = vec![
            monitor("DP-1", true, 0, 0, 1920, 1080, 60_000, 1000),
            monitor("HDMI-A-1", true, 1920, 0, 2560, 1440, 144_000, 1500),
        ];
        let primary = StreamRequest {
            output: "primary".into(),
            region: RegionRequest::Full,
            include_cursor: false,
            fps: 30,
        };
        let config = resolve_stream(&monitors, &primary).expect("primary exists");
        assert_eq!(config.name, "DP-1");
        assert_eq!(stream_ok_reply(&config), "OK 1920 1080 rgba8 30\n");

        let clamped = StreamRequest {
            output: "HDMI-A-1".into(),
            region: RegionRequest::Rect {
                x: 2500,
                y: 1400,
                width: 100,
                height: 100,
            },
            include_cursor: true,
            fps: 60,
        };
        let config = resolve_stream(&monitors, &clamped).expect("partially visible region");
        assert_eq!(config.region.loc, Point::from((2500, 1400)));
        assert_eq!(config.region.size, Size::from((60, 40)));
        assert_eq!(stream_ok_reply(&config), "OK 60 40 rgba8 60\n");

        let missing = StreamRequest {
            output: "DP-9".into(),
            region: RegionRequest::Full,
            include_cursor: false,
            fps: 60,
        };
        assert!(resolve_stream(&monitors, &missing).is_err());

        let outside = StreamRequest {
            output: "DP-1".into(),
            region: RegionRequest::Rect {
                x: 2000,
                y: 0,
                width: 100,
                height: 100,
            },
            include_cursor: false,
            fps: 60,
        };
        assert!(resolve_stream(&monitors, &outside).is_err());
    }

    #[test]
    fn chfr_frames_encode_little_endian_header_and_payload() {
        let header = frame_header(640, 480, 7);
        assert_eq!(&header[0..4], b"CHFR");
        assert_eq!(u32::from_le_bytes(header[4..8].try_into().unwrap()), 640);
        assert_eq!(u32::from_le_bytes(header[8..12].try_into().unwrap()), 480);
        assert_eq!(u32::from_le_bytes(header[12..16].try_into().unwrap()), 7);

        let pixels = [1u8, 2, 3, 4, 5, 6, 7, 8];
        let packet = build_frame_packet(2, 1, 3, &pixels).expect("valid frame");
        assert_eq!(packet.len(), FRAME_HEADER_LEN + pixels.len());
        assert_eq!(&packet[0..4], b"CHFR");
        assert_eq!(&packet[16..], &pixels);
        assert!(build_frame_packet(2, 2, 0, &pixels).is_err());
    }

    #[test]
    fn region_packet_crops_top_down_shared_pixels() {
        // 4x4 RGBA image where each pixel's red channel encodes x and green y.
        let mut pixels = vec![0u8; 4 * 4 * 4];
        for y in 0..4 {
            for x in 0..4 {
                let offset = (y * 4 + x) * 4;
                pixels[offset] = x as u8;
                pixels[offset + 1] = y as u8;
                pixels[offset + 2] = 7;
                pixels[offset + 3] = 255;
            }
        }
        let region = Rectangle::new(Point::from((1, 2)), Size::from((2, 2)));
        let packet = build_region_packet(2, 2, 5, &pixels, 4, 4, region).unwrap();
        assert_eq!(&packet[..4], b"CHFR");
        assert_eq!(u32::from_le_bytes(packet[4..8].try_into().unwrap()), 2);
        assert_eq!(u32::from_le_bytes(packet[8..12].try_into().unwrap()), 2);
        assert_eq!(u32::from_le_bytes(packet[12..16].try_into().unwrap()), 5);
        let row0 = &packet[16..16 + 8];
        assert_eq!(&row0[..4], &[1, 2, 7, 255]);
        assert_eq!(&row0[4..8], &[2, 2, 7, 255]);
        let row1 = &packet[24..32];
        assert_eq!(&row1[..4], &[1, 3, 7, 255]);
        assert_eq!(&row1[4..8], &[2, 3, 7, 255]);
        assert!(build_region_packet(3, 2, 0, &pixels, 4, 4, region).is_err());
        assert!(
            build_region_packet(2, 2, 0, &pixels, 4, 4, Rectangle::new(Point::from((3, 3)), Size::from((2, 2))))
                .is_err()
        );
    }

    #[test]
    fn packet_reverses_rows_without_reversing_pixels() {
        let packet = build_frame_packet(2, 2, 7, &(0..16).collect::<Vec<u8>>()).unwrap();
        assert_eq!(&packet[..16], &frame_header(2, 2, 7));
        assert_eq!(&packet[16..], &[8,9,10,11,12,13,14,15,0,1,2,3,4,5,6,7]);
    }

    #[test]
    fn input_wake_does_not_force_early_collection() {
        let mut stream = stream_client(false);
        let now = Instant::now();
        stream.last_capture = Some(now);
        stream.config.interval = Duration::from_millis(33);
        assert_eq!(stream.collection_delay(now + Duration::from_millis(1)), Some(Duration::from_millis(15)));
        assert_eq!(stream.collection_delay(now + CAPTURE_COLLECT_DELAY), None);
        stream.config.interval = Duration::from_millis(8);
        assert_eq!(stream.collection_delay(now + Duration::from_millis(8)), None);
    }

    #[test]
    fn slow_client_frames_are_dropped_without_blocking() {
        let (sender, receiver) = sync_channel::<Vec<u8>>(2);
        assert_eq!(try_enqueue(&sender, vec![1]), EnqueueOutcome::Sent);
        assert_eq!(try_enqueue(&sender, vec![2]), EnqueueOutcome::Sent);
        assert_eq!(try_enqueue(&sender, vec![3]), EnqueueOutcome::Dropped);
        drop(receiver);
        assert_eq!(try_enqueue(&sender, vec![4]), EnqueueOutcome::Disconnected);
    }

    #[test]
    fn watch_driven_accept_skips_idle_ticks_until_the_watch_reports_ready() {
        let path = std::env::temp_dir().join(format!(
            "delima-capture-watch-test-{}-{:?}.sock",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let monitors = vec![monitor("DP-1", true, 0, 0, 1920, 1080, 60_000, 1000)];
        let mut server = CaptureServer::default();
        server.bind(&path).expect("bind temp capture socket");
        server.drive_accept_from_watch();

        let client = UnixStream::connect(&path).expect("connect");
        server.poll_requests(&monitors, false);
        assert!(
            server.pending.is_empty(),
            "a watch-driven idle tick must not accept before the watch fires"
        );

        server.note_listener_readable();
        server.poll_requests(&monitors, false);
        assert_eq!(
            server.pending.len(),
            1,
            "the watch wakeup lets the next tick accept the connection"
        );
        assert!(!server.listener_ready, "readiness is consumed by the tick");

        drop(client);
        server.shutdown();
    }

    #[test]
    fn accepted_connection_without_request_line_reports_pending_wakeup() {
        let path = std::env::temp_dir().join(format!(
            "delima-capture-pending-test-{}-{:?}.sock",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let monitors = vec![monitor("DP-1", true, 0, 0, 1920, 1080, 60_000, 1000)];
        let mut server = CaptureServer::default();
        server.bind(&path).expect("bind temp capture socket");
        server.drive_accept_from_watch();
        let _client = UnixStream::connect(&path).expect("connect without writing");
        server.note_listener_readable();
        server.poll_requests(&monitors, false);
        assert_eq!(server.pending.len(), 1);
        assert!(
            server.has_pending(),
            "an accepted client without a complete request must keep the render loop waking"
        );
        server.shutdown();
    }

    #[test]
    fn socket_handles_list_invalid_stream_and_cleans_up() {
        let path = std::env::temp_dir().join(format!(
            "delima-capture-test-{}-{:?}.sock",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let monitors = vec![monitor("DP-1", true, 0, 0, 1920, 1080, 60_000, 1000)];
        let mut server = CaptureServer::default();
        server.bind(&path).expect("bind temp capture socket");

        let mut reply_for = |request: &str| -> String {
            let mut client = UnixStream::connect(&path).expect("connect");
            client
                .set_read_timeout(Some(Duration::from_secs(2)))
                .expect("read timeout");
            client.write_all(request.as_bytes()).expect("write request");
            client.flush().expect("flush request");
            let mut reply = Vec::new();
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline {
                server.poll_requests(&monitors, false);
                let mut chunk = [0u8; 256];
                match client.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(count) => {
                        reply.extend_from_slice(&chunk[..count]);
                        if reply.ends_with(b"END\n") || reply.contains(&b'\n') {
                            break;
                        }
                    }
                    Err(error) if error.kind() == ErrorKind::WouldBlock => {}
                    Err(_) => break,
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            String::from_utf8_lossy(&reply).into_owned()
        };

        let list = reply_for("LIST\n");
        assert_eq!(list, "OUTPUT DP-1 0 0 1920 1080 1920 1080 60000 1\nEND\n");
        let invalid = reply_for("STREAM output=NOPE region=full cursor=0 fps=60\n");
        assert!(invalid.starts_with("ERR "), "got {invalid:?}");
        let valid = reply_for("STREAM output=primary region=0,0,100,50 cursor=1 fps=30\n");
        assert_eq!(valid, "OK 100 50 rgba8 30\n");
        assert_eq!(server.active_streams(), 1);

        server.shutdown();
        assert!(!path.exists(), "shutdown removes the socket file");
    }
}
