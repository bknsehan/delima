//! Server side of `ext-image-capture-source-v1` and
//! `ext-image-copy-capture-v1`.
//!
//! An output capture source is just a `wl_output` handle. A session snapshots
//! that output, advertises the renderer's buffer constraints, and keeps one
//! [`OutputDamageTracker`] so a frame only redraws the region that changed
//! since the previous capture. Frames are serviced from the render tick next
//! to the legacy screencopy path.
//!
//! A DMA-BUF frame is rendered straight into the client's buffer: there is no
//! `glReadPixels`, no offscreen texture and no CPU copy. The GPU fence returned
//! by `finish` is waited on before `ready`, so a consumer (the portal's
//! PipeWire backend) can never read a half-drawn frame. A `wl_shm` buffer uses
//! the existing offscreen readback and [`crate::screencopy`]'s row conversion
//! as a fallback.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use smithay::backend::allocator::dmabuf::Dmabuf;
use smithay::backend::allocator::{Buffer as AllocatorBuffer, Format, Fourcc, Modifier};
use smithay::backend::drm::DrmNode;
use smithay::backend::egl::EGLDevice;
use smithay::backend::renderer::gles::GlesRenderer;
use smithay::backend::renderer::sync::SyncPoint;
use smithay::backend::renderer::{Bind, Frame, Renderer, Texture};
use smithay::output::Output;
use smithay::reexports::wayland_server::backend::{GlobalId, ObjectId};
use smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer;
use smithay::reexports::wayland_server::protocol::wl_output::{Transform as WlTransform, WlOutput};
use smithay::reexports::wayland_server::protocol::wl_shm::Format as ShmFormat;
use smithay::reexports::wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, WEnum,
};
use smithay::utils::{
    Clock, Monotonic, Physical, Point, Rectangle, Size, Transform,
};
use smithay::wayland::dmabuf::get_dmabuf;
use smithay::wayland::shm::{BufferData, with_buffer_contents};
use tracing::debug;

use wayland_protocols::ext::image_capture_source::v1::server::{
    ext_image_capture_source_v1::ExtImageCaptureSourceV1,
    ext_output_image_capture_source_manager_v1::{self, ExtOutputImageCaptureSourceManagerV1},
};
use wayland_protocols::ext::image_copy_capture::v1::server::{
    ext_image_copy_capture_cursor_session_v1::{self, ExtImageCopyCaptureCursorSessionV1},
    ext_image_copy_capture_frame_v1::{self, ExtImageCopyCaptureFrameV1, FailureReason},
    ext_image_copy_capture_manager_v1::{self, ExtImageCopyCaptureManagerV1},
    ext_image_copy_capture_session_v1::{self, ExtImageCopyCaptureSessionV1},
};

use crate::capture_pipeline::{
    CaptureKey, CapturePipeline, CpuPixels, DamageSince, merge_damage,
};
use crate::scene::Scene;
use crate::state::State;

/// Bound on how many client buffers a session remembers. Older entries are
/// evicted and become "unknown" again, which safely forces a full capture.
const MAX_TRACKED_BUFFERS: usize = 8;

/// The shm formats the shm fallback can write.
const SHM_FORMATS: [ShmFormat; 2] = [ShmFormat::Argb8888, ShmFormat::Xrgb8888];

/// Format preference used for `dmabuf_format` advertisement.
const PREFERRED_FOURCCS: [Fourcc; 4] = [
    Fourcc::Argb8888,
    Fourcc::Xrgb8888,
    Fourcc::Abgr8888,
    Fourcc::Xbgr8888,
];

/// Global handles kept on [`State`] for the lifetime of the display.
#[derive(Clone, Debug)]
pub struct CaptureGlobals {
    /// `ext_output_image_capture_source_manager_v1`
    pub _source: GlobalId,
    /// `ext_image_copy_capture_manager_v1`
    pub _copy: GlobalId,
}

/// Output of one capture service pass.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct CaptureServiceStats {
    /// GPU-to-CPU bytes read back on this tick (always zero for DMA-BUF).
    pub readback_bytes: u64,
    /// Frames captured directly into a client DMA-BUF on this tick.
    pub dmabuf_frames: u64,
    /// Unfinished fences registered with calloop or waited on inline.
    pub deferred_fences: u64,
    pub blocking_fences: u64,
}

/// Data behind `ext_image_capture_source_v1`.
struct SourceData {
    /// Output the source was created for. Kept alive for the source object's
    /// lifetime, and read again when a session is created.
    output: WlOutput,
}

/// Mutable state of one capture frame object.
struct FrameState {
    /// Buffer attached by `attach_buffer`.
    buffer: Option<WlBuffer>,
    /// Damage the client reported since the buffer was last captured.
    damage: Vec<Rectangle<i32, Physical>>,
    /// `capture` has been sent; the frame can no longer change.
    captured: bool,
    /// The frame object was destroyed.
    destroyed: bool,
}

/// Protocol data of `ext_image_copy_capture_frame_v1`.
struct FrameShared {
    inner: Mutex<FrameState>,
    session: Arc<SessionShared>,
}

impl FrameShared {
    fn new(session: Arc<SessionShared>) -> Self {
        Self {
            inner: Mutex::new(FrameState {
                buffer: None,
                damage: Vec::new(),
                captured: false,
                destroyed: false,
            }),
            session,
        }
    }

    fn lock(&self) -> MutexGuard<'_, FrameState> {
        self.inner.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn take_for_capture(&self) -> Option<(WlBuffer, Vec<Rectangle<i32, Physical>>)> {
        let mut inner = self.lock();
        let buffer = inner.buffer.take()?;
        Some((buffer, inner.damage.clone()))
    }

    fn restore_buffer(&self, buffer: WlBuffer) {
        self.lock().buffer = Some(buffer);
    }

    fn mark_destroyed(&self) {
        self.lock().destroyed = true;
        self.session.clear_frame();
    }

    fn clear_frame(&self) {
        self.session.clear_frame();
    }

    fn buffer_id(&self) -> Option<ObjectId> {
        self.lock().buffer.as_ref().map(Resource::id)
    }

    fn damage_snapshot(&self) -> Vec<Rectangle<i32, Physical>> {
        self.lock().damage.clone()
    }
}

/// Per-buffer damage history tracked by one capture session.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct BufferTrack {
    /// `false` means the buffer has never been captured under the current
    /// constraints/mode, so its contents are unknown and need a full redraw.
    known: bool,
    /// Damage that occurred since this buffer was last captured.
    pending: Vec<Rectangle<i32, Physical>>,
    /// Shared pipeline sequence last copied into this client buffer.
    last_seq: Option<u64>,
}

/// What one buffer needs before its next capture.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct BufferPlan {
    full: bool,
    pending: Vec<Rectangle<i32, Physical>>,
}

/// Session-wide map of client buffer identity to its accumulated damage.
#[derive(Clone, Debug)]
struct DamageLedger<K> {
    entries: Vec<(K, BufferTrack)>,
}

impl<K> Default for DamageLedger<K> {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
        }
    }
}

impl<K: Clone + PartialEq> DamageLedger<K> {
    fn reset(&mut self) {
        self.entries.clear();
    }

    fn find(&self, key: &K) -> Option<&BufferTrack> {
        self.entries
            .iter()
            .find(|(entry, _)| entry == key)
            .map(|(_, track)| track)
    }

    fn needs_update(&self, key: &K) -> bool {
        match self.find(key) {
            Some(track) => !track.known || !track.pending.is_empty(),
            None => true,
        }
    }

    fn begin(&self, key: &K) -> BufferPlan {
        match self.find(key) {
            Some(track) if track.known => BufferPlan {
                full: false,
                pending: track.pending.clone(),
            },
            _ => BufferPlan {
                full: true,
                pending: Vec::new(),
            },
        }
    }

    /// Records one successful capture into `key`: that buffer is now current,
    /// and every other known buffer receives the scene damage from this frame.
    #[cfg(test)]
    fn commit(
        &mut self,
        key: &K,
        scene_damage: &[Rectangle<i32, Physical>],
        size: Size<i32, Physical>,
    ) {
        for (entry, track) in &mut self.entries {
            if entry != key && track.known && !scene_damage.is_empty() {
                let mut combined = track.pending.clone();
                combined.extend_from_slice(scene_damage);
                track.pending = merge_damage(combined, size);
            }
        }
        self.entries.retain(|(entry, _)| entry != key);
        self.entries.push((
            key.clone(),
            BufferTrack {
                known: true,
                pending: Vec::new(),
                last_seq: None,
            },
        ));
        while self.entries.len() > MAX_TRACKED_BUFFERS {
            self.entries.remove(0);
        }
    }

    fn last_seq(&self, key: &K) -> Option<u64> {
        self.find(key).and_then(|track| track.last_seq)
    }

    /// Records one successful capture from shared sequence `seq`. Damage
    /// between skipped shared renders is recovered from the pipeline history
    /// by the caller using this sequence.
    fn commit_seq(&mut self, key: &K, seq: u64) {
        self.entries.retain(|(entry, _)| entry != key);
        self.entries.push((
            key.clone(),
            BufferTrack {
                known: true,
                pending: Vec::new(),
                last_seq: Some(seq),
            },
        ));
        while self.entries.len() > MAX_TRACKED_BUFFERS {
            self.entries.remove(0);
        }
    }
}

/// Mutable state of one capture session.
struct SessionState {
    /// Protocol object, cleared when the client destroys the session.
    session: Option<ExtImageCopyCaptureSessionV1>,
    /// Output the source pointed at when the session was created.
    output: Option<WlOutput>,
    /// `options` requested at creation.
    paint_cursors: bool,
    /// The session (and every frame) must fail with `stopped`.
    stopped: bool,
    /// The client destroyed the session object.
    destroyed: bool,
    /// Buffer constraints were sent at least once.
    constraints_sent: bool,
    /// Size advertised by the last batch.
    advertised_size: Option<Size<i32, Physical>>,
    /// Full mode (size and refresh) advertised by the last batch.
    advertised_mode: Option<smithay::output::Mode>,
    /// Renderable dmabuf formats advertised by the last batch.
    advertised_dmabuf: Vec<(Fourcc, Vec<u64>)>,
    /// Per-client-buffer damage history.
    buffers: DamageLedger<ObjectId>,
    /// A frame object exists for this session.
    frame_alive: bool,
    /// No successful frame yet; the first frame always carries full damage.
    first_frame: bool,
}

/// Protocol data of `ext_image_copy_capture_session_v1`.
struct SessionShared {
    inner: Mutex<SessionState>,
}

impl SessionShared {
    fn new(output: Option<WlOutput>, paint_cursors: bool) -> Self {
        Self {
            inner: Mutex::new(SessionState {
                session: None,
                output,
                paint_cursors,
                stopped: false,
                destroyed: false,
                constraints_sent: false,
                advertised_size: None,
                advertised_mode: None,
                advertised_dmabuf: Vec::new(),
                buffers: DamageLedger::default(),
                frame_alive: false,
                first_frame: true,
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, SessionState> {
        self.inner.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn set_resource(&self, session: ExtImageCopyCaptureSessionV1) {
        self.lock().session = Some(session);
    }

    fn output(&self) -> Option<WlOutput> {
        self.lock().output.clone()
    }

    fn paint_cursors(&self) -> bool {
        self.lock().paint_cursors
    }

    fn first_frame(&self) -> bool {
        self.lock().first_frame
    }

    fn mark_captured(&self) {
        self.lock().first_frame = false;
    }

    fn advertised_size(&self) -> Option<Size<i32, Physical>> {
        self.lock().advertised_size
    }

    fn is_stopped(&self) -> bool {
        self.lock().stopped
    }

    fn is_destroyed(&self) -> bool {
        self.lock().destroyed
    }

    fn wants_cursor(&self) -> bool {
        let inner = self.lock();
        inner.paint_cursors && !inner.stopped && !inner.destroyed
    }

    fn clear_frame(&self) {
        self.lock().frame_alive = false;
    }

    fn reset_capture_history(&self) {
        self.lock().buffers.reset();
    }

    fn invalidate_capture_history(&self) {
        self.reset_capture_history();
    }

    fn buffer_needs_update(&self, key: &ObjectId) -> bool {
        self.lock().buffers.needs_update(key)
    }

    fn buffer_plan(&self, key: &ObjectId) -> BufferPlan {
        self.lock().buffers.begin(key)
    }

    fn buffer_last_seq(&self, key: &ObjectId) -> Option<u64> {
        self.lock().buffers.last_seq(key)
    }

    fn commit_capture_seq(&self, key: &ObjectId, seq: u64) {
        self.lock().buffers.commit_seq(key, seq);
    }

    /// Sends `stopped` once and permanently disables the session.
    fn stop(&self) {
        let mut inner = self.lock();
        if inner.stopped {
            return;
        }
        inner.stopped = true;
        inner.buffers.reset();
        if let Some(session) = inner.session.as_ref()
            && session.is_alive()
        {
            session.stopped();
        }
    }

    /// Client destroyed the session object. Frames stay valid per protocol.
    fn destroy(&self) {
        let mut inner = self.lock();
        inner.destroyed = true;
        inner.session = None;
        inner.buffers.reset();
    }

    fn dmabuf_allows(&self, format: Format) -> bool {
        let inner = self.lock();
        inner.advertised_dmabuf.iter().any(|(fourcc, modifiers)| {
            *fourcc == format.code
                && modifiers
                    .iter()
                    .any(|modifier| Modifier::from(*modifier) == format.modifier)
        })
    }
}

/// One frame waiting for its `capture` request to be serviced.
struct PendingFrame {
    frame: ExtImageCopyCaptureFrameV1,
    shared: Arc<FrameShared>,
    /// Scene revision observed when `capture` arrived.
    wait_scene_epoch: u64,
    /// Cursor revision observed when `capture` arrived.
    wait_cursor_epoch: u64,
    /// Buffer size the attached buffer must match.
    requested_size: Size<i32, Physical>,
    /// Still subject to the normal lock, destruction and mode checks.
    in_flight: Option<(WlBuffer, RenderedFrame, Arc<AtomicBool>)>,
}

/// Pending sessions and frames owned by the compositor state.
#[derive(Default)]
pub struct ImageCopyCaptureState {
    sessions: Vec<Arc<SessionShared>>,
    pending: Vec<PendingFrame>,
}

impl ImageCopyCaptureState {
    fn add_session(&mut self, shared: Arc<SessionShared>) {
        if shared.is_stopped() || shared.is_destroyed() {
            return;
        }
        self.sessions.push(shared);
    }

    fn remove_session(&mut self, shared: &Arc<SessionShared>) {
        self.sessions.retain(|entry| !Arc::ptr_eq(entry, shared));
    }

    fn remove_frame(&mut self, id: &ObjectId) {
        self.pending.retain(|entry| {
            if entry.frame.id() != *id {
                return true;
            }
            if entry.in_flight.is_some() {
                // The client discarded a frame whose DMA-BUF write may still
                // be in flight: the session history is no longer trustworthy.
                entry.shared.session.invalidate_capture_history();
            }
            false
        });
    }

    /// Whether an active session composites the cursor, which means pointer
    /// motion must take the full composite path instead of `move_cursor`.
    #[must_use]
    pub(crate) fn wants_cursor_composite(&self) -> bool {
        self.sessions.iter().any(|session| session.wants_cursor())
    }

    /// Stops every session and fails every in-flight frame.
    ///
    /// Called on session-lock isolation: a locked desktop frame must never
    /// leave the compositor after the lock transition.
    pub(crate) fn stop_all(&mut self) {
        for session in self.sessions.drain(..) {
            session.stop();
        }
        for entry in self.pending.drain(..) {
            entry.shared.clear_frame();
            if entry.frame.is_alive() {
                entry.frame.failed(FailureReason::Stopped);
            }
        }
    }

    /// Test-only observation of the live session count.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn session_count(&self) -> usize {
        self.sessions.len()
    }

    /// Test-only observation of the pending frame count.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn pending_count(&self) -> usize {
        self.pending.len()
    }

    /// Test-only session injection for flag and lock tests.
    #[cfg(test)]
    fn push_test_session(&mut self, paint_cursors: bool) -> Arc<SessionShared> {
        let shared = Arc::new(SessionShared::new(None, paint_cursors));
        self.sessions.push(shared.clone());
        shared
    }
}

/// Registers both capture globals on `dh`.
#[must_use]
pub fn create_globals(dh: &DisplayHandle) -> CaptureGlobals {
    CaptureGlobals {
        _source: dh.create_global::<State, ExtOutputImageCaptureSourceManagerV1, ()>(1, ()),
        _copy: dh.create_global::<State, ExtImageCopyCaptureManagerV1, ()>(1, ()),
    }
}

impl GlobalDispatch<ExtOutputImageCaptureSourceManagerV1, ()> for State {
    fn bind(
        _state: &mut Self,
        _handle: &DisplayHandle,
        _client: &Client,
        resource: New<ExtOutputImageCaptureSourceManagerV1>,
        _global_data: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init(resource, ());
    }
}

impl Dispatch<ExtOutputImageCaptureSourceManagerV1, ()> for State {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _resource: &ExtOutputImageCaptureSourceManagerV1,
        request: <ExtOutputImageCaptureSourceManagerV1 as Resource>::Request,
        _data: &(),
        _dhandle: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        use ext_output_image_capture_source_manager_v1::Request;
        match request {
            Request::CreateSource { source, output } => {
                data_init.init(source, SourceData { output });
            }
            Request::Destroy => {}
            _ => {}
        }
    }
}

impl Dispatch<ExtImageCaptureSourceV1, SourceData> for State {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _resource: &ExtImageCaptureSourceV1,
        request: <ExtImageCaptureSourceV1 as Resource>::Request,
        _data: &SourceData,
        _dhandle: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        use wayland_protocols::ext::image_capture_source::v1::server::ext_image_capture_source_v1::Request;
        if let Request::Destroy = request {}
    }
}

impl GlobalDispatch<ExtImageCopyCaptureManagerV1, ()> for State {
    fn bind(
        _state: &mut Self,
        _handle: &DisplayHandle,
        _client: &Client,
        resource: New<ExtImageCopyCaptureManagerV1>,
        _global_data: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init(resource, ());
    }
}

impl Dispatch<ExtImageCopyCaptureManagerV1, ()> for State {
    fn request(
        state: &mut Self,
        _client: &Client,
        resource: &ExtImageCopyCaptureManagerV1,
        request: <ExtImageCopyCaptureManagerV1 as Resource>::Request,
        _data: &(),
        _dhandle: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        use ext_image_copy_capture_manager_v1::Request;
        match request {
            Request::CreateSession {
                session,
                source,
                options,
            } => {
                let options = match options {
                    WEnum::Value(options) => options,
                    WEnum::Unknown(_) => {
                        resource.post_error(
                            ext_image_copy_capture_manager_v1::Error::InvalidOption,
                            "invalid capture options",
                        );
                        return;
                    }
                };
                if options.bits() & !ext_image_copy_capture_manager_v1::Options::PaintCursors.bits()
                    != 0
                {
                    resource.post_error(
                        ext_image_copy_capture_manager_v1::Error::InvalidOption,
                        "invalid capture option bits",
                    );
                    return;
                }
                let output = source.data::<SourceData>().map(|data| data.output.clone());
                let shared = Arc::new(SessionShared::new(
                    output,
                    options.contains(ext_image_copy_capture_manager_v1::Options::PaintCursors),
                ));
                let session_resource = data_init.init(session, shared.clone());
                shared.set_resource(session_resource);
                if state.session_lock_active() {
                    shared.stop();
                }
                state.image_copy_capture.add_session(shared);
                // Constraints are sent from the render tick, where the
                // renderer's formats and device are available.
                state.mark_capture_redraw();
            }
            Request::CreatePointerCursorSession {
                session, source, ..
            } => {
                let output = source.data::<SourceData>().map(|data| data.output.clone());
                data_init.init(
                    session,
                    Arc::new(CursorSessionData {
                        output,
                        requested: Mutex::new(false),
                    }),
                );
            }
            Request::Destroy => {}
            _ => {}
        }
    }
}

/// Data behind `ext_image_copy_capture_cursor_session_v1`.
///
/// The output source path is the one portals use for full-output capture. A
/// separate cursor session is accepted so the interface is well-formed, then
/// immediately stopped: the cursor is composited into the main frame instead.
struct CursorSessionData {
    output: Option<WlOutput>,
    requested: Mutex<bool>,
}

impl Dispatch<ExtImageCopyCaptureCursorSessionV1, Arc<CursorSessionData>> for State {
    fn request(
        _state: &mut Self,
        _client: &Client,
        resource: &ExtImageCopyCaptureCursorSessionV1,
        request: <ExtImageCopyCaptureCursorSessionV1 as Resource>::Request,
        data: &Arc<CursorSessionData>,
        _dhandle: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        use ext_image_copy_capture_cursor_session_v1::Request;
        match request {
            Request::GetCaptureSession { session } => {
                let mut requested = data
                    .requested
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                if *requested {
                    drop(requested);
                    resource.post_error(
                        ext_image_copy_capture_cursor_session_v1::Error::DuplicateSession,
                        "get_capture_session was already sent",
                    );
                    return;
                }
                *requested = true;
                drop(requested);
                let shared = Arc::new(SessionShared::new(data.output.clone(), false));
                {
                    let mut inner = shared.lock();
                    inner.stopped = true;
                }
                let session_resource = data_init.init(session, shared);
                session_resource.stopped();
            }
            Request::Destroy => {}
            _ => {}
        }
    }
}

impl Dispatch<ExtImageCopyCaptureSessionV1, Arc<SessionShared>> for State {
    fn request(
        state: &mut Self,
        _client: &Client,
        resource: &ExtImageCopyCaptureSessionV1,
        request: <ExtImageCopyCaptureSessionV1 as Resource>::Request,
        data: &Arc<SessionShared>,
        _dhandle: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        use ext_image_copy_capture_session_v1::Request;
        match request {
            Request::CreateFrame { frame } => {
                let mut inner = data.lock();
                if inner.frame_alive {
                    drop(inner);
                    resource.post_error(
                        ext_image_copy_capture_session_v1::Error::DuplicateFrame,
                        "a frame already exists for this session",
                    );
                    return;
                }
                inner.frame_alive = true;
                let stopped = inner.stopped || inner.destroyed;
                drop(inner);
                let frame_shared = Arc::new(FrameShared::new(data.clone()));
                let frame_resource = data_init.init(frame, frame_shared.clone());
                if stopped {
                    frame_shared.mark_destroyed();
                    frame_resource.failed(FailureReason::Stopped);
                }
            }
            Request::Destroy => {
                data.destroy();
                state.image_copy_capture.remove_session(data);
            }
            _ => {}
        }
    }
}

impl Dispatch<ExtImageCopyCaptureFrameV1, Arc<FrameShared>> for State {
    fn request(
        state: &mut Self,
        _client: &Client,
        resource: &ExtImageCopyCaptureFrameV1,
        request: <ExtImageCopyCaptureFrameV1 as Resource>::Request,
        data: &Arc<FrameShared>,
        _dhandle: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        use ext_image_copy_capture_frame_v1::Request;
        match request {
            Request::AttachBuffer { buffer } => {
                let mut inner = data.lock();
                if inner.captured {
                    drop(inner);
                    resource.post_error(
                        ext_image_copy_capture_frame_v1::Error::AlreadyCaptured,
                        "capture was already sent",
                    );
                    return;
                }
                inner.buffer = Some(buffer);
            }
            Request::DamageBuffer {
                x,
                y,
                width,
                height,
            } => {
                let mut inner = data.lock();
                if inner.captured {
                    drop(inner);
                    resource.post_error(
                        ext_image_copy_capture_frame_v1::Error::AlreadyCaptured,
                        "capture was already sent",
                    );
                    return;
                }
                if invalid_damage(x, y, width, height) {
                    drop(inner);
                    resource.post_error(
                        ext_image_copy_capture_frame_v1::Error::InvalidBufferDamage,
                        "damage region must be inside the buffer",
                    );
                    return;
                }
                inner.damage.push(Rectangle::new(
                    Point::<i32, Physical>::from((x, y)),
                    Size::<i32, Physical>::from((width, height)),
                ));
            }
            Request::Capture => {
                let mut inner = data.lock();
                if inner.captured {
                    drop(inner);
                    resource.post_error(
                        ext_image_copy_capture_frame_v1::Error::AlreadyCaptured,
                        "capture was already sent",
                    );
                    return;
                }
                if inner.buffer.is_none() {
                    drop(inner);
                    resource.post_error(
                        ext_image_copy_capture_frame_v1::Error::NoBuffer,
                        "capture requires an attached buffer",
                    );
                    return;
                }
                inner.captured = true;
                drop(inner);
                let session = data.session.clone();
                let requested_size = session
                    .advertised_size()
                    .or_else(|| current_output_size(&session))
                    .unwrap_or(Size::from((0, 0)));
                state.image_copy_capture.pending.push(PendingFrame {
                    frame: resource.clone(),
                    shared: data.clone(),
                    wait_scene_epoch: state.scene_epoch(),
                    wait_cursor_epoch: state.cursor_epoch(),
                    requested_size,
                    in_flight: None,
                });
                state.mark_capture_redraw();
            }
            Request::Destroy => {
                data.mark_destroyed();
                state.image_copy_capture.remove_frame(&resource.id());
            }
            _ => {}
        }
    }
}

/// A capture target as delivered on this tick.
struct RenderedFrame {
    /// Actual regions written into this client buffer, reported with `damage`.
    damage: Vec<Rectangle<i32, Physical>>,
    /// Transform applied to the buffer contents.
    transform: Transform,
    /// The frame was copied directly into a client DMA-BUF.
    fence: Option<SyncPoint>,
}

/// Failure classes that map to protocol errors or `failed(reason)`.
enum CaptureError {
    /// The attached buffer does not match the advertised constraints.
    BufferConstraints,
    /// Nothing changed since the previous frame; keep waiting.
    NoDamage,
    /// Any other runtime error.
    Unknown(String),
}

/// Advertisement data from the live renderer.
#[derive(Clone, Debug, Default)]
struct DmabufConstraints {
    /// EGL render-node `dev_t`, omitted when there is no render node.
    device: Option<libc::dev_t>,
    /// Fourcc and valid modifiers, in client-facing preference order.
    formats: Vec<(Fourcc, Vec<u64>)>,
}

/// Rendering backend used by the service pass.
enum Backend<'a> {
    Gles(&'a mut GlesRenderer),
    /// Protocol-only test backend: fills the shm buffer without a GPU.
    #[cfg(test)]
    Solid,
}

impl Backend<'_> {
    fn dmabuf_constraints(&self) -> DmabufConstraints {
        match self {
            Self::Gles(renderer) => dmabuf_constraints(renderer),
            #[cfg(test)]
            Self::Solid => DmabufConstraints::default(),
        }
    }

}

/// Services pending capture frames for one render tick.
///
/// Must be called after the backend consumed its redraw flags and after the
/// scanout frame was submitted. DMA-BUF frames stay zero-copy; shm frames read
/// back into the client's pool.
///
/// Damage semantics: the client's `damage_buffer` calls are a *minimum* update
/// region. Each client buffer has its own ledger entry (`known`, `pending`,
/// `last_seq`); first use or an unknown/reset buffer forces full damage, while
/// a reused buffer also receives shared-pipeline damage since its last capture
/// (`pipeline.damage_since`). Events report the actual union written, so a
/// rotated/multi-buffered client never has a stale region reported clean.
pub(crate) fn service_pending(
    state: &mut State,
    renderer: &mut GlesRenderer,
    scene: &mut Scene,
    pipeline: &mut CapturePipeline,
) -> CaptureServiceStats {
    let mut backend = Backend::Gles(renderer);
    service_inner(state, scene, &mut backend, pipeline)
}

/// Protocol-only service pass for tests: no renderer, shm only.
#[cfg(test)]
pub(crate) fn service_pending_for_tests(
    state: &mut State,
    scene: &mut Scene,
    pipeline: &mut CapturePipeline,
) -> CaptureServiceStats {
    let mut backend = Backend::Solid;
    service_inner(state, scene, &mut backend, pipeline)
}

fn service_inner(
    state: &mut State,
    scene: &mut Scene,
    backend: &mut Backend<'_>,
    pipeline: &mut CapturePipeline,
) -> CaptureServiceStats {
    let mut stats = CaptureServiceStats::default();
    if state.session_lock_active() {
        state.image_copy_capture.stop_all();
        return stats;
    }
    if state.image_copy_capture.sessions.is_empty() && state.image_copy_capture.pending.is_empty() {
        return stats;
    }

    // 1. Advertise or refresh constraints. Sessions are cheap clones of an
    //    Arc; taking the list out avoids borrowing the state map while the
    //    output resources and monitor snapshot are read. The renderer's
    //    device/formats are only queried when a batch is actually due.
    let mut dmabuf = None;
    let sessions = state.image_copy_capture.sessions.clone();
    for session in &sessions {
        if session.is_stopped() || session.is_destroyed() {
            continue;
        }
        let Some(output_resource) = session.output() else {
            session.stop();
            continue;
        };
        let Some(output) = Output::from_resource(&output_resource) else {
            session.stop();
            continue;
        };
        if output_disabled(state, &output) {
            session.stop();
            continue;
        }
        let Some(mode) = output.current_mode() else {
            session.stop();
            continue;
        };
        if mode.size.w <= 0 || mode.size.h <= 0 {
            session.stop();
            continue;
        }
        let size = Size::<i32, Physical>::from((mode.size.w, mode.size.h));
        let needs_advertisement = {
            let inner = session.lock();
            !inner.constraints_sent
                || inner.advertised_size != Some(size)
                || inner.advertised_mode != Some(mode)
        };
        if needs_advertisement {
            let dmabuf = dmabuf.get_or_insert_with(|| backend.dmabuf_constraints());
            send_constraints(session, mode, dmabuf);
        }
    }
    state
        .image_copy_capture
        .sessions
        .retain(|session| !session.is_stopped() && !session.is_destroyed());

    let scene_epoch = state.scene_epoch();
    let cursor_epoch = state.cursor_epoch();
    let mut pending = std::mem::take(&mut state.image_copy_capture.pending);
    let mut keep = Vec::with_capacity(pending.len());
    let mut next_wake: Option<Duration> = None;
    for mut entry in pending.drain(..) {
        if !entry.frame.is_alive() {
            entry.shared.clear_frame();
            continue;
        }
        let session = entry.shared.session.clone();
        if session.is_stopped() {
            fail_frame(&entry, FailureReason::Stopped);
            continue;
        }

        let output_resource = session.output();
        let output = output_resource.as_ref().and_then(Output::from_resource);
        let enabled = output
            .as_ref()
            .is_some_and(|output| !output_disabled(state, output));
        let has_mode = output
            .as_ref()
            .and_then(Output::current_mode)
            .is_some_and(|mode| mode.size.w > 0 && mode.size.h > 0);
        if stop_reason(false, output.is_some(), enabled, has_mode).is_some() {
            session.stop();
            fail_frame(&entry, FailureReason::Stopped);
            continue;
        }
        let output = output.expect("a valid output was checked above");
        let mode = output.current_mode().expect("a mode was checked above");
        let size = Size::<i32, Physical>::from((mode.size.w, mode.size.h));
        if size != entry.requested_size {
            // The output changed mode after this frame was attached. The
            // client must reallocate against the fresh constraints.
            fail_frame(&entry, FailureReason::BufferConstraints);
            continue;
        }

        // Keep the shared target alive while a frame is in flight so its
        // damage history and rendered texture are not dropped between the
        // compositor copy and the GPU fence wakeup.
        let paint_cursors = session.paint_cursors();
        let scale = output.current_scale().fractional_scale();
        let origin = output.current_location();
        let key = CaptureKey::from_state(state, &output.name(), origin, size, scale, paint_cursors);
        pipeline.mark_active(&key);

        // Complete the original render without consuming fresh damage or
        // submitting the same buffer a second time on intervening input ticks.
        if let Some((buffer, rendered, signalled)) = &entry.in_flight {
            if !signalled.load(Ordering::Acquire) {
                keep.push(entry);
            } else if !buffer.is_alive() {
                session.invalidate_capture_history();
                fail_frame(&entry, FailureReason::BufferConstraints);
            } else if rendered.fence.as_ref().is_some_and(SyncPoint::is_reached) {
                send_ready(&entry.frame, rendered);
                session.mark_captured();
                stats.dmabuf_frames += 1;
                pipeline.record_delivery();
            } else {
                session.invalidate_capture_history();
                fail_frame(&entry, FailureReason::Unknown);
            }
            continue;
        }

        let first = session.first_frame();
        let Some(buffer_id) = entry.shared.buffer_id() else {
            fail_frame(&entry, FailureReason::Unknown);
            continue;
        };
        let client_damage = entry.shared.damage_snapshot();
        let epochs_changed = scene_epoch != entry.wait_scene_epoch
            || (paint_cursors && cursor_epoch != entry.wait_cursor_epoch);
        let buffer_last_seq = session.buffer_last_seq(&buffer_id);
        let history_dirty = buffer_history_dirty(
            session.buffer_needs_update(&buffer_id),
            pipeline.current_seq(&key),
            buffer_last_seq,
            pipeline.needs_render(&key, state),
        );
        if !first && !epochs_changed && !history_dirty && client_damage.is_empty() {
            keep.push(entry);
            continue;
        }

        let Some((buffer, client_damage)) = entry.shared.take_for_capture() else {
            fail_frame(&entry, FailureReason::Unknown);
            continue;
        };
        if !buffer.is_alive() {
            fail_frame(&entry, FailureReason::BufferConstraints);
            continue;
        }
        let dmabuf = get_dmabuf(&buffer).ok();
        let render_transform = dmabuf
            .as_ref()
            .map(|dmabuf| buffer_transform(dmabuf.y_inverted()))
            .unwrap_or(Transform::Normal);

        let shared = match &mut *backend {
            Backend::Gles(renderer) => match pipeline.ensure_render(&key, state, renderer, scene) {
                Ok(shared) => Some(shared),
                Err(error) => {
                    debug!(%error, "shared capture render failed");
                    entry.shared.restore_buffer(buffer);
                    keep.push(entry);
                    continue;
                }
            },
            #[cfg(test)]
            Backend::Solid => {
                pipeline.ensure_synthetic(&key, scene_epoch, cursor_epoch);
                None
            }
        };
        let shared_seq = shared
            .as_ref()
            .map(|shared| shared.seq)
            .or_else(|| pipeline.current_seq(&key))
            .unwrap_or(0);

        let plan = session.buffer_plan(&buffer_id);

        if let Some(dmabuf) = dmabuf {
            let mut force_full = first || plan.full || buffer_last_seq.is_none();
            let scene_damage = if force_full {
                Vec::new()
            } else {
                match pipeline.damage_since(&key, buffer_last_seq.unwrap_or(0)) {
                    DamageSince::Full => {
                        force_full = true;
                        Vec::new()
                    }
                    DamageSince::Regions(damage) => damage,
                }
            };
            let Some(render_damage) = plan_render_damage(
                force_full,
                &plan.pending,
                &client_damage,
                &scene_damage,
                size,
            ) else {
                entry.shared.restore_buffer(buffer);
                entry.wait_scene_epoch = scene_epoch;
                entry.wait_cursor_epoch = cursor_epoch;
                keep.push(entry);
                continue;
            };
            let changed_damage =
                changed_buffer_damage(force_full, &plan.pending, &scene_damage, size);
            let allowed = session.dmabuf_allows(dmabuf.format());
            let result = match &mut *backend {
                Backend::Gles(renderer) => render_dmabuf_from_shared(
                    renderer,
                    dmabuf,
                    &shared
                        .as_ref()
                        .expect("dmabuf requires a GLES shared render")
                        .texture,
                    size,
                    render_transform,
                    &render_damage,
                    &changed_damage,
                    allowed,
                ),
                #[cfg(test)]
                Backend::Solid => Err(CaptureError::BufferConstraints),
            };
            match result {
                Ok(rendered) => {
                    session.commit_capture_seq(&buffer_id, shared_seq);
                    if let Some(sync) = &rendered.fence
                        && !sync.is_reached()
                    {
                        if let Some(signalled) =
                            sync.export().and_then(|fd| watch_fence(state, fd))
                        {
                            stats.deferred_fences += 1;
                            entry.in_flight = Some((buffer, rendered, signalled));
                            keep.push(entry);
                            continue;
                        }
                        stats.blocking_fences += 1;
                        if wait_sync(sync).is_err() {
                            session.invalidate_capture_history();
                            fail_frame(&entry, FailureReason::Unknown);
                            continue;
                        }
                    }
                    send_ready(&entry.frame, &rendered);
                    session.mark_captured();
                    stats.dmabuf_frames += 1;
                    pipeline.record_delivery();
                }
                Err(CaptureError::BufferConstraints) => {
                    session.invalidate_capture_history();
                    fail_frame(&entry, FailureReason::BufferConstraints);
                }
                Err(CaptureError::Unknown(error)) => {
                    session.invalidate_capture_history();
                    debug!(%error, "ext-image-copy-capture dmabuf copy failed");
                    fail_frame(&entry, FailureReason::Unknown);
                }
                Err(CaptureError::NoDamage) => {
                    entry.shared.restore_buffer(buffer);
                    keep.push(entry);
                }
            }
            continue;
        }

        // shm fallback: validate the pool layout without mapping it, then
        // write only the damaged regions from the shared CPU pixels. A PBO
        // readback may belong to an older sequence than the latest shared
        // render; its pixels, sequence, and damage are delivered together.
        let layout = with_buffer_contents(&buffer, |_, _, data| validate_shm_layout(&data, size));
        if !matches!(layout, Ok(Ok(()))) {
            session.invalidate_capture_history();
            fail_frame(&entry, FailureReason::BufferConstraints);
            continue;
        }
        let cpu = match &mut *backend {
            Backend::Gles(renderer) => match pipeline.cpu_pixels(&key, renderer) {
                Ok(cpu) => cpu,
                Err(error) => {
                    debug!(%error, "shared capture readback failed");
                    entry.shared.restore_buffer(buffer);
                    keep.push(entry);
                    continue;
                }
            },
            #[cfg(test)]
            Backend::Solid => match pipeline.ready_cpu_pixels(&key) {
                Some(pixels) => CpuPixels::Ready(pixels),
                None => CpuPixels::Pending(crate::capture_pipeline::READBACK_DELAY),
            },
        };
        match cpu {
            CpuPixels::Pending(delay) => {
                entry.shared.restore_buffer(buffer);
                next_wake = Some(next_wake.map_or(delay, |current| current.min(delay)));
                keep.push(entry);
            }
            CpuPixels::Ready(pixels) => {
                let delivered_seq = pixels.seq;
                let mut force_full = first || plan.full || buffer_last_seq.is_none();
                let scene_damage = if force_full {
                    Vec::new()
                } else {
                    match pipeline.damage_between(
                        &key,
                        buffer_last_seq.unwrap_or(0),
                        delivered_seq,
                    ) {
                        DamageSince::Full => {
                            force_full = true;
                            Vec::new()
                        }
                        DamageSince::Regions(damage) => damage,
                    }
                };
                let Some(render_damage) = plan_render_damage(
                    force_full,
                    &plan.pending,
                    &client_damage,
                    &scene_damage,
                    size,
                ) else {
                    entry.shared.restore_buffer(buffer);
                    entry.wait_scene_epoch = scene_epoch;
                    entry.wait_cursor_epoch = cursor_epoch;
                    keep.push(entry);
                    continue;
                };
                let changed_damage =
                    changed_buffer_damage(force_full, &plan.pending, &scene_damage, size);
                match crate::screencopy::write_argb8888_regions_from_full(
                    &buffer,
                    size.w.max(0) as u32,
                    size.h.max(0) as u32,
                    &pixels.pixels,
                    &render_damage,
                    true,
                ) {
                    Ok(()) => {
                        session.commit_capture_seq(&buffer_id, delivered_seq);
                        pipeline.record_delivery();
                        send_ready(
                            &entry.frame,
                            &RenderedFrame {
                                damage: changed_damage,
                                transform: Transform::Normal,
                                fence: None,
                            },
                        );
                        session.mark_captured();
                    }
                    Err(error) => {
                        debug!(%error, "ext-image-copy-capture shm write failed");
                        session.invalidate_capture_history();
                        fail_frame(&entry, FailureReason::BufferConstraints);
                    }
                }
            }
        }
    }
    state.image_copy_capture.pending = keep;
    if let Some(delay) = next_wake {
        crate::capture_stream::arm_wakeup(state, delay);
    }
    stats
}

fn fail_frame(entry: &PendingFrame, reason: FailureReason) {
    entry.shared.clear_frame();
    if entry.frame.is_alive() {
        entry.frame.failed(reason);
    }
}

fn current_output_size(session: &SessionShared) -> Option<Size<i32, Physical>> {
    let output = session
        .output()
        .and_then(|output| Output::from_resource(&output))?;
    let mode = output.current_mode()?;
    if mode.size.w <= 0 || mode.size.h <= 0 {
        return None;
    }
    Some(Size::from((mode.size.w, mode.size.h)))
}

/// Sends one complete constraint batch and resets the damage history.
fn send_constraints(
    session: &Arc<SessionShared>,
    mode: smithay::output::Mode,
    dmabuf: &DmabufConstraints,
) {
    let size = Size::<i32, Physical>::from((mode.size.w, mode.size.h));
    let mut inner = session.lock();
    let Some(resource) = inner.session.clone() else {
        inner.destroyed = true;
        return;
    };
    if !resource.is_alive() {
        inner.destroyed = true;
        return;
    }
    resource.buffer_size(size.w.max(0) as u32, size.h.max(0) as u32);
    for format in SHM_FORMATS {
        resource.shm_format(format);
    }
    if let Some(device) = dmabuf.device {
        resource.dmabuf_device(device.to_ne_bytes().to_vec());
        for (fourcc, modifiers) in &dmabuf.formats {
            resource.dmabuf_format(*fourcc as u32, modifier_bytes(modifiers));
        }
    }
    resource.done();
    inner.constraints_sent = true;
    inner.advertised_size = Some(size);
    inner.advertised_mode = Some(mode);
    inner.advertised_dmabuf.clone_from(&dmabuf.formats);
    // A fresh batch invalidates the per-buffer damage ledgers: the client
    // will allocate differently sized or formatted buffers whose contents
    // are unknown.
    inner.buffers.reset();
    inner.first_frame = true;
}

fn send_ready(frame: &ExtImageCopyCaptureFrameV1, rendered: &RenderedFrame) {
    if !frame.is_alive() {
        return;
    }
    frame.transform(WlTransform::from(rendered.transform));
    for damage in &rendered.damage {
        if damage.size.w <= 0 || damage.size.h <= 0 {
            continue;
        }
        frame.damage(damage.loc.x, damage.loc.y, damage.size.w, damage.size.h);
    }
    let elapsed = Duration::from(Clock::<Monotonic>::new().now());
    let seconds = elapsed.as_secs();
    frame.presentation_time(
        (seconds >> 32) as u32,
        seconds as u32,
        elapsed.subsec_nanos(),
    );
    frame.ready();
}

/// Copies damaged regions of the shared GPU texture into a client DMA-BUF.
///
/// No scene render and no CPU copy happen here: the shared pipeline rendered
/// the output once for every compatible consumer.
fn render_dmabuf_from_shared(
    renderer: &mut GlesRenderer,
    dmabuf: &Dmabuf,
    shared_texture: &smithay::backend::renderer::gles::GlesTexture,
    size: Size<i32, Physical>,
    render_transform: Transform,
    render_damage: &[Rectangle<i32, Physical>],
    changed_damage: &[Rectangle<i32, Physical>],
    allowed: bool,
) -> Result<RenderedFrame, CaptureError> {
    let buffer_size = dmabuf.size();
    if buffer_size.w != size.w || buffer_size.h != size.h || !allowed {
        return Err(CaptureError::BufferConstraints);
    }
    if render_damage.is_empty() {
        return Err(CaptureError::NoDamage);
    }
    let mut owned = dmabuf.clone();
    let outcome = {
        let mut framebuffer = renderer
            .bind(&mut owned)
            .map_err(|error| CaptureError::Unknown(format!("bind client dmabuf: {error:?}")))?;
        (|| -> Result<SyncPoint, String> {
            let mut frame = renderer
                .render(&mut framebuffer, size, render_transform)
                .map_err(|error| format!("render client dmabuf: {error:?}"))?;
            let src = Rectangle::from_size(shared_texture.size()).to_f64();
            let dst = Rectangle::from_size(size);
            Frame::render_texture_from_to(
                &mut frame,
                shared_texture,
                src,
                dst,
                render_damage,
                &[],
                Transform::Normal,
                1.0,
            )
            .map_err(|error| format!("copy shared frame: {error:?}"))?;
            frame
                .finish()
                .map_err(|error| format!("finish client dmabuf: {error:?}"))
        })()
    };
    let sync = outcome.map_err(CaptureError::Unknown)?;
    Ok(RenderedFrame {
        damage: changed_damage.to_vec(),
        transform: Transform::Normal,
        fence: Some(sync),
    })
}

/// An exported sync_file becomes readable when GPU writes finish. Only
/// notify the render tick here. A lock or client disconnect may have already
/// discarded the frame, so this callback must never send protocol events.
fn watch_fence(state: &State, fd: std::os::fd::OwnedFd) -> Option<Arc<AtomicBool>> {
    use smithay::reexports::calloop::{Interest, Mode, PostAction, generic::Generic};

    let handle = state.loop_handle()?;
    let signalled = Arc::new(AtomicBool::new(false));
    let notify = signalled.clone();
    handle
        .insert_source(
            Generic::new(fd, Interest::READ, Mode::Level),
            move |_, _, state: &mut State| {
                notify.store(true, Ordering::Release);
                state.mark_capture_redraw();
                Ok(PostAction::Remove)
            },
        )
        .ok()?;
    Some(signalled)
}

fn wait_sync(sync: &SyncPoint) -> Result<(), CaptureError> {
    while sync.wait().is_err() {
        // `Interrupted` means the wait was interrupted, not that the fence
        // fired. Retrying is the documented contract.
    }
    Ok(())
}

/// Validates an attached shm buffer against the advertised size.
fn validate_shm_layout(data: &BufferData, size: Size<i32, Physical>) -> Result<(), String> {
    if !matches!(data.format, ShmFormat::Argb8888 | ShmFormat::Xrgb8888) {
        return Err(format!("unsupported shm format {:?}", data.format));
    }
    if size.w <= 0 || size.h <= 0 {
        return Err("capture size is empty".to_owned());
    }
    if data.width != size.w || data.height != size.h {
        return Err(format!(
            "buffer size {}x{} does not match capture {size:?}",
            data.width, data.height
        ));
    }
    let expected_stride = size.w as usize * 4;
    if data.stride != expected_stride as i32 {
        return Err(format!(
            "buffer stride {} does not match expected {expected_stride}",
            data.stride
        ));
    }
    if data.offset < 0 {
        return Err("buffer offset is negative".to_owned());
    }
    expected_stride
        .checked_mul(size.h as usize)
        .ok_or_else(|| "buffer size overflows".to_owned())?;
    Ok(())
}

fn invalid_damage(x: i32, y: i32, width: i32, height: i32) -> bool {
    x < 0 || y < 0 || width <= 0 || height <= 0
}

/// Builds the union of damage a capture must update. `None` means there is
/// genuinely nothing to draw, so no GPU render or readback may happen.
fn plan_render_damage(
    force_full: bool,
    buffer_damage: &[Rectangle<i32, Physical>],
    client_damage: &[Rectangle<i32, Physical>],
    scene_damage: &[Rectangle<i32, Physical>],
    size: Size<i32, Physical>,
) -> Option<Vec<Rectangle<i32, Physical>>> {
    if force_full {
        return Some(vec![Rectangle::from_size(size)]);
    }
    let mut combined = Vec::with_capacity(
        buffer_damage.len() + client_damage.len() + scene_damage.len(),
    );
    combined.extend_from_slice(buffer_damage);
    combined.extend_from_slice(client_damage);
    combined.extend_from_slice(scene_damage);
    let merged = merge_damage(combined, size);
    (!merged.is_empty()).then_some(merged)
}

/// Actual buffer damage reported to the client after a capture. Client
/// `damage_buffer` hints and compositor-side pending hints only describe what
/// must be copied; the event reports scene content that changed since this
/// buffer was last ready. A full first capture still reports full damage.
fn changed_buffer_damage(
    force_full: bool,
    pending: &[Rectangle<i32, Physical>],
    scene_damage: &[Rectangle<i32, Physical>],
    size: Size<i32, Physical>,
) -> Vec<Rectangle<i32, Physical>> {
    if force_full {
        return vec![Rectangle::from_size(size)];
    }
    let mut combined = pending.to_vec();
    combined.extend_from_slice(scene_damage);
    merge_damage(combined, size)
}

/// Whether a pending frame must update its reused buffer even when the
/// scene/cursor epoch already matches the frame creation time. A buffer is
/// stale when its ledger entry is unknown/pending, the shared target was
/// dropped or needs a fresh render, or the shared sequence advanced since the
/// buffer was last filled (damage from skipped/other-consumer frames).
fn buffer_history_dirty(
    ledger_dirty: bool,
    shared_seq: Option<u64>,
    buffer_last_seq: Option<u64>,
    shared_needs_render: bool,
) -> bool {
    ledger_dirty
        || shared_needs_render
        || shared_seq.is_none()
        || buffer_last_seq.is_none()
        || shared_seq != buffer_last_seq
}

/// Whether a session must stop; pure so the lock/output cases are testable.
fn stop_reason(
    locked: bool,
    has_output: bool,
    enabled: bool,
    has_mode: bool,
) -> Option<FailureReason> {
    if locked || !has_output || !enabled || !has_mode {
        Some(FailureReason::Stopped)
    } else {
        None
    }
}

/// Whether a compositor monitor snapshot marks this output disabled.
///
/// The snapshot is empty in protocol tests and in a compositor that has not
/// published monitors yet; in that case the output's own state is trusted.
fn output_disabled(state: &State, output: &Output) -> bool {
    monitor_disabled(state.monitors(), &output.name(), &state.output().name())
}

/// Whether the published monitor snapshot marks `output_name` disabled.
fn monitor_disabled(
    monitors: &[crate::ipc::MonitorRecord],
    output_name: &str,
    primary_name: &str,
) -> bool {
    if monitors.is_empty() {
        return false;
    }
    match monitors
        .iter()
        .find(|monitor| monitor.connector == output_name)
    {
        Some(monitor) => !monitor.enabled,
        // The nested backend names its Wayland output `delima-nested` but
        // publishes the IPC connector as `WINIT-1`. With one output and one
        // record they necessarily describe each other.
        None if monitors.len() == 1 && output_name == primary_name => !monitors[0].enabled,
        None => true,
    }
}

/// Reads the EGL render node and renderable dmabuf formats.
fn dmabuf_constraints(renderer: &GlesRenderer) -> DmabufConstraints {
    let device = EGLDevice::device_for_display(renderer.egl_context().display())
        .ok()
        .and_then(|device| device.render_device_path().ok())
        .and_then(|path| DrmNode::from_path(path).ok())
        .map(|node| node.dev_id());
    let Some(device) = device else {
        // No render node: shm only. Advertising dmabuf formats without a
        // device would make clients allocate buffers nothing can import.
        return DmabufConstraints::default();
    };
    let formats = group_dmabuf_formats(
        renderer
            .egl_context()
            .dmabuf_render_formats()
            .iter()
            .copied(),
    );
    DmabufConstraints {
        device: Some(device),
        formats,
    }
}

/// Groups renderable formats by fourcc, filters invalid modifiers, and orders
/// the fourccs clients should prefer first.
fn group_dmabuf_formats(formats: impl IntoIterator<Item = Format>) -> Vec<(Fourcc, Vec<u64>)> {
    let mut groups: Vec<(Fourcc, Vec<u64>)> = Vec::new();
    for format in formats {
        if format.modifier == Modifier::Invalid {
            continue;
        }
        let modifier = u64::from(format.modifier);
        match groups.iter_mut().find(|(fourcc, _)| *fourcc == format.code) {
            Some((_, modifiers)) => {
                if !modifiers.contains(&modifier) {
                    modifiers.push(modifier);
                }
            }
            None => groups.push((format.code, vec![modifier])),
        }
    }
    groups.sort_by_key(|(fourcc, _)| fourcc_priority(*fourcc));
    groups
}

fn fourcc_priority(fourcc: Fourcc) -> (u8, u32) {
    let rank = PREFERRED_FOURCCS
        .iter()
        .position(|preferred| *preferred == fourcc)
        .map_or(PREFERRED_FOURCCS.len() as u8, |index| index as u8);
    (rank, fourcc as u32)
}

fn modifier_bytes(modifiers: &[u64]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(modifiers.len() * 8);
    for modifier in modifiers {
        bytes.extend_from_slice(&modifier.to_ne_bytes());
    }
    bytes
}

/// The transform used when rendering into a client buffer.
///
/// `Transform::Normal` is the only orientation that stores row 0 at the top of
/// a DMA-BUF, matching Wayland's and PipeWire's top-down convention. A
/// `Y_INVERT` buffer needs the opposite GLES projection.
fn buffer_transform(y_inverted: bool) -> Transform {
    if y_inverted {
        Transform::Flipped180
    } else {
        Transform::Normal
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::reexports::wayland_server::protocol::wl_shm::Format as ShmFormat;

    fn size(width: i32, height: i32) -> Size<i32, Physical> {
        Size::from((width, height))
    }

    #[test]
    fn dmabuf_formats_prefer_argb_and_filter_invalid_modifiers() {
        let formats = vec![
            Format {
                code: Fourcc::Xbgr8888,
                modifier: Modifier::Linear,
            },
            Format {
                code: Fourcc::Xrgb8888,
                modifier: Modifier::Invalid,
            },
            Format {
                code: Fourcc::Xrgb8888,
                modifier: Modifier::Linear,
            },
            Format {
                code: Fourcc::Argb8888,
                modifier: Modifier::Linear,
            },
            Format {
                code: Fourcc::Argb8888,
                modifier: Modifier::Linear,
            },
            Format {
                code: Fourcc::Abgr8888,
                modifier: Modifier::Linear,
            },
        ];
        let grouped = group_dmabuf_formats(formats);
        let fourccs: Vec<Fourcc> = grouped.iter().map(|(fourcc, _)| *fourcc).collect();
        assert_eq!(
            fourccs,
            vec![
                Fourcc::Argb8888,
                Fourcc::Xrgb8888,
                Fourcc::Abgr8888,
                Fourcc::Xbgr8888
            ]
        );
        assert_eq!(grouped[0].1, vec![u64::from(Modifier::Linear)]);
        assert_eq!(
            grouped[1].1,
            vec![u64::from(Modifier::Linear)],
            "invalid modifiers are not advertised"
        );
    }

    #[test]
    fn modifier_bytes_are_native_endian_u64s() {
        assert_eq!(
            modifier_bytes(&[1, 2]),
            [1u64.to_ne_bytes().as_slice(), 2u64.to_ne_bytes().as_slice()].concat()
        );
    }

    #[test]
    fn shm_layout_rejects_foreign_format_size_and_stride() {
        let data = |format: ShmFormat, width: i32, height: i32, stride: i32| BufferData {
            offset: 0,
            width,
            height,
            stride,
            format,
        };
        assert!(validate_shm_layout(&data(ShmFormat::Argb8888, 4, 2, 16), size(4, 2)).is_ok());
        assert!(
            validate_shm_layout(&data(ShmFormat::Xrgb8888, 4, 2, 16), size(4, 2)).is_ok(),
            "Xrgb8888 is a supported shm format"
        );
        assert!(validate_shm_layout(&data(ShmFormat::Rgb565, 4, 2, 8), size(4, 2)).is_err());
        assert!(validate_shm_layout(&data(ShmFormat::Argb8888, 8, 2, 32), size(4, 2)).is_err());
        assert!(validate_shm_layout(&data(ShmFormat::Argb8888, 4, 2, 20), size(4, 2)).is_err());
        assert!(validate_shm_layout(&data(ShmFormat::Argb8888, 0, 2, 0), size(0, 2)).is_err());
    }

    #[test]
    fn invalid_damage_matches_the_protocol_errors() {
        assert!(invalid_damage(-1, 0, 1, 1));
        assert!(invalid_damage(0, -1, 1, 1));
        assert!(invalid_damage(0, 0, 0, 1));
        assert!(invalid_damage(0, 0, 1, 0));
        assert!(!invalid_damage(0, 0, 1, 1));
        assert!(
            !invalid_damage(100, 100, 1, 1),
            "outside is clamped, not an error"
        );
    }

    #[test]
    fn damage_is_clamped_merged_and_full_only_when_forced() {
        let output = size(640, 480);
        let full = Rectangle::from_size(output);
        assert_eq!(
            plan_render_damage(true, &[], &[], &[], output),
            Some(vec![full])
        );
        let partial = Rectangle::new(Point::from((10, 20)), Size::from((30, 40)));
        assert_eq!(
            plan_render_damage(false, &[], &[partial], &[], output),
            Some(vec![partial]),
            "a partial client request stays partial"
        );
        assert_eq!(
            plan_render_damage(false, &[], &[], &[], output),
            None,
            "no damage means no render"
        );
        let clamped = merge_damage(
            vec![
                Rectangle::new(Point::from((-10, -10)), Size::from((20, 20))),
                Rectangle::new(Point::from((630, 470)), Size::from((100, 100))),
                Rectangle::new(Point::from((0, 0)), Size::from((10, 20))),
            ],
            output,
        );
        assert_eq!(
            clamped,
            vec![
                Rectangle::new(Point::from((0, 0)), Size::from((10, 20))),
                Rectangle::new(Point::from((630, 470)), Size::from((10, 10))),
            ]
        );
    }

    #[test]
    fn first_capture_of_a_buffer_requires_full_damage() {
        let output = size(640, 480);
        let mut ledger = DamageLedger::<u64>::default();
        let plan = ledger.begin(&7);
        assert!(plan.full);
        assert_eq!(
            plan_render_damage(plan.full, &plan.pending, &[], &[], output),
            Some(vec![Rectangle::from_size(output)])
        );
        ledger.commit(&7, &[], output);
        let plan = ledger.begin(&7);
        assert!(!plan.full);
        assert!(plan.pending.is_empty());
    }

    #[test]
    fn reused_buffer_history_dirty_tracks_shared_sequence_and_target_lifetime() {
        assert!(!buffer_history_dirty(false, Some(5), Some(5), false));
        assert!(buffer_history_dirty(true, Some(5), Some(5), false));
        assert!(buffer_history_dirty(false, Some(5), Some(5), true));
        assert!(buffer_history_dirty(false, Some(6), Some(5), false));
        assert!(buffer_history_dirty(false, None, Some(5), false));
        assert!(buffer_history_dirty(false, Some(5), None, false));
        // A frame created after a scene change but before any consumer
        // rendered it must still update a reused buffer once the shared
        // target is stale or another consumer advances the sequence.
        assert!(buffer_history_dirty(false, Some(4), Some(4), true));
        assert!(buffer_history_dirty(false, Some(5), Some(4), false));
    }

    #[test]
    fn reused_buffer_partial_client_damage_is_not_forced_full() {
        let output = size(640, 480);
        let mut ledger = DamageLedger::<u64>::default();
        ledger.commit(&1, &[], output);
        let plan = ledger.begin(&1);
        assert!(!plan.full);
        let partial = Rectangle::new(Point::from((100, 50)), Size::from((20, 10)));
        let damage = plan_render_damage(false, &plan.pending, &[partial], &[], output)
            .expect("partial request renders");
        assert_eq!(damage, vec![partial]);
    }

    #[test]
    fn multi_buffer_rotation_accumulates_scene_damage_per_buffer() {
        let output = size(640, 480);
        let mut ledger = DamageLedger::<u32>::default();
        let a = 1u32;
        let b = 2u32;
        ledger.commit(&a, &[], output);
        assert!(ledger.begin(&b).full, "first use of B is full");
        let d1 = Rectangle::new(Point::from((0, 0)), Size::from((20, 20)));
        ledger.commit(&b, &[d1], output);
        let plan_a = ledger.begin(&a);
        assert!(!plan_a.full);
        assert_eq!(
            plan_a.pending,
            vec![d1],
            "A accumulates damage captured into B"
        );
        let d2 = Rectangle::new(Point::from((100, 100)), Size::from((30, 30)));
        let damage = plan_render_damage(false, &plan_a.pending, &[], &[d2], output)
            .expect("A needs both frames");
        assert_eq!(merge_damage(vec![d1, d2], output), damage);
        assert_eq!(damage.len(), 2);
        ledger.commit(&a, &[d2], output);
        let plan_b = ledger.begin(&b);
        assert_eq!(plan_b.pending, vec![d2]);
        assert!(
            !plan_b.pending.contains(&Rectangle::new(Point::from((100, 100)), Size::from((10, 10)))),
            "a stale region is never reported clean"
        );
    }

    #[test]
    fn ledger_reset_invalidates_every_known_buffer() {
        let output = size(640, 480);
        let mut ledger = DamageLedger::<u32>::default();
        ledger.commit(&1, &[], output);
        ledger.commit(&2, &[], output);
        assert!(!ledger.needs_update(&1));
        assert!(!ledger.needs_update(&2));
        ledger.reset();
        assert!(ledger.needs_update(&1));
        assert!(ledger.needs_update(&2));
        assert!(ledger.begin(&1).full);
        assert!(ledger.begin(&2).full);
    }

    #[test]
    fn session_stop_and_destroy_reset_damage_history() {
        let key = ObjectId::null();
        let shared = SessionShared::new(None, false);
        shared.lock().buffers.commit_seq(&key, 4);
        shared.stop();
        let inner = shared.lock();
        assert!(inner.buffers.entries.is_empty());
        assert!(inner.buffers.last_seq(&key).is_none());
        drop(inner);
        let shared = SessionShared::new(None, true);
        shared.lock().buffers.commit_seq(&key, 5);
        shared.reset_capture_history();
        shared.destroy();
        let inner = shared.lock();
        assert!(inner.buffers.entries.is_empty());
    }

    #[test]
    fn lock_and_missing_output_stop_sessions() {
        assert_eq!(
            stop_reason(true, true, true, true),
            Some(FailureReason::Stopped)
        );
        assert_eq!(
            stop_reason(false, false, true, true),
            Some(FailureReason::Stopped)
        );
        assert_eq!(
            stop_reason(false, true, false, true),
            Some(FailureReason::Stopped)
        );
        assert_eq!(
            stop_reason(false, true, true, false),
            Some(FailureReason::Stopped)
        );
        assert_eq!(stop_reason(false, true, true, true), None);
    }

    #[test]
    fn paint_cursors_marks_the_session_as_a_cursor_stream() {
        let mut state = ImageCopyCaptureState::default();
        let plain = state.push_test_session(false);
        assert!(!state.wants_cursor_composite());
        let cursor = state.push_test_session(true);
        assert!(state.wants_cursor_composite());
        plain.stop();
        assert!(
            state.wants_cursor_composite(),
            "the cursor session is still live"
        );
        cursor.stop();
        assert!(!state.wants_cursor_composite());
    }

    #[test]
    fn stop_all_disables_sessions_and_is_idempotent() {
        let mut state = ImageCopyCaptureState::default();
        let session = state.push_test_session(true);
        state.stop_all();
        assert!(session.is_stopped());
        assert!(!state.wants_cursor_composite());
        assert_eq!(state.session_count(), 0);
        state.stop_all();
    }

    #[test]
    fn buffer_transform_is_top_down_by_default() {
        assert_eq!(buffer_transform(false), Transform::Normal);
        assert_eq!(buffer_transform(true), Transform::Flipped180);
    }

    #[test]
    fn nested_output_name_falls_back_to_the_single_monitor_record() {
        let record = |enabled| crate::ipc::MonitorRecord {
            connector: "WINIT-1".into(),
            make_model: "DELIMA Nested".into(),
            enabled,
            width: 640,
            height: 480,
            refresh_mhz: 60_000,
            scale_milli: 1000,
            x: 0,
            y: 0,
            physical_mm: (0, 0),
            modes: Vec::new(),
        };
        assert!(!monitor_disabled(
            &[record(true)],
            "delima-nested",
            "delima-nested"
        ));
        assert!(monitor_disabled(
            &[record(false)],
            "delima-nested",
            "delima-nested"
        ));
        assert!(
            !monitor_disabled(&[], "delima-nested", "delima-nested"),
            "an unpublished snapshot trusts the output"
        );
        assert!(
            monitor_disabled(&[record(true)], "HDMI-A-1", "DP-1"),
            "a removed output has no matching record"
        );
    }

    /// In-process Wayland client: bind both globals, receive the constraints,
    /// capture one shm frame, then verify the lock transition stops the
    /// session and fails the next frame.
    mod in_process {
        use super::*;
        use std::os::fd::AsFd as _;
        use std::os::unix::net::{UnixListener, UnixStream};
        use std::sync::mpsc;
        use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

        use smithay::output::{Mode, PhysicalProperties, Scale, Subpixel};
        use smithay::reexports::wayland_server::Display;
        use wayland_client::protocol::{wl_buffer, wl_output, wl_registry, wl_shm, wl_shm_pool};
        use wayland_client::{Connection, Dispatch, QueueHandle, WEnum};
        use wayland_protocols::ext::image_capture_source::v1::client::{
            ext_image_capture_source_v1::ExtImageCaptureSourceV1,
            ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1,
        };
        use wayland_protocols::ext::image_copy_capture::v1::client::{
            ext_image_copy_capture_frame_v1::{self as frame, ExtImageCopyCaptureFrameV1},
            ext_image_copy_capture_manager_v1::{self as manager, ExtImageCopyCaptureManagerV1},
            ext_image_copy_capture_session_v1::{self as session, ExtImageCopyCaptureSessionV1},
        };

        use crate::scene::Scene;
        use crate::state::{ClientState, State};

        #[derive(Default)]
        struct Client {
            shm: Option<wl_shm::WlShm>,
            output: Option<wl_output::WlOutput>,
            source_manager: Option<ExtOutputImageCaptureSourceManagerV1>,
            copy_manager: Option<ExtImageCopyCaptureManagerV1>,
            copy_manager_version: u32,
            buffer_size: Option<(u32, u32)>,
            shm_formats: Vec<wl_shm::Format>,
            done: bool,
            stopped: bool,
            ready: bool,
            failed: Option<u32>,
        }

        impl Dispatch<wl_registry::WlRegistry, ()> for Client {
            fn event(
                state: &mut Self,
                registry: &wl_registry::WlRegistry,
                event: wl_registry::Event,
                _data: &(),
                _conn: &Connection,
                qh: &QueueHandle<Self>,
            ) {
                let wl_registry::Event::Global {
                    name,
                    interface,
                    version,
                } = event
                else {
                    return;
                };
                match interface.as_str() {
                    "wl_shm" => state.shm = Some(registry.bind(name, version.min(1), qh, ())),
                    "wl_output" => state.output = Some(registry.bind(name, version.min(1), qh, ())),
                    "ext_output_image_capture_source_manager_v1" => {
                        state.source_manager = Some(registry.bind(name, version.min(1), qh, ()));
                    }
                    "ext_image_copy_capture_manager_v1" => {
                        state.copy_manager_version = version;
                        state.copy_manager = Some(registry.bind(name, version.min(1), qh, ()));
                    }
                    _ => {}
                }
            }
        }

        impl Dispatch<ExtImageCopyCaptureSessionV1, ()> for Client {
            fn event(
                state: &mut Self,
                _proxy: &ExtImageCopyCaptureSessionV1,
                event: session::Event,
                _data: &(),
                _conn: &Connection,
                _qh: &QueueHandle<Self>,
            ) {
                match event {
                    session::Event::BufferSize { width, height } => {
                        state.buffer_size = Some((width, height));
                    }
                    session::Event::ShmFormat {
                        format: WEnum::Value(format),
                    } => state.shm_formats.push(format),
                    session::Event::Done => state.done = true,
                    session::Event::Stopped => state.stopped = true,
                    _ => {}
                }
            }
        }

        impl Dispatch<ExtImageCopyCaptureFrameV1, ()> for Client {
            fn event(
                state: &mut Self,
                _proxy: &ExtImageCopyCaptureFrameV1,
                event: frame::Event,
                _data: &(),
                _conn: &Connection,
                _qh: &QueueHandle<Self>,
            ) {
                match event {
                    frame::Event::Ready => state.ready = true,
                    frame::Event::Failed {
                        reason: WEnum::Value(reason),
                    } => state.failed = Some(reason as u32),
                    _ => {}
                }
            }
        }

        wayland_client::delegate_noop!(Client: ignore wl_shm::WlShm);
        wayland_client::delegate_noop!(Client: ignore wl_shm_pool::WlShmPool);
        wayland_client::delegate_noop!(Client: ignore wl_buffer::WlBuffer);
        wayland_client::delegate_noop!(Client: ignore wl_output::WlOutput);
        wayland_client::delegate_noop!(Client: ignore ExtOutputImageCaptureSourceManagerV1);
        wayland_client::delegate_noop!(Client: ignore ExtImageCopyCaptureManagerV1);
        wayland_client::delegate_noop!(Client: ignore ExtImageCaptureSourceV1);

        #[test]
        fn fence_source_wakes_once_only_after_readiness() {
            use smithay::reexports::calloop::EventLoop;
            use std::io::Write;

            let display = Display::<State>::new().unwrap();
            let output = Output::new(
                "FENCE-1".into(),
                PhysicalProperties {
                    size: (0, 0).into(),
                    subpixel: Subpixel::Unknown,
                    make: "DELIMA".into(),
                    model: "FenceTest".into(),
                },
            );
            let mut state = State::new_for_tests(&display.handle(), output);
            let mut event_loop = EventLoop::try_new().unwrap();
            state.install_clipboard_loop(event_loop.handle());
            let (reader, mut writer) = UnixStream::pair().unwrap();
            let ready = watch_fence(&state, reader.into()).unwrap();
            event_loop.dispatch(Duration::ZERO, &mut state).unwrap();
            assert!(!ready.load(Ordering::Acquire));
            writer.write_all(&[1]).unwrap();
            event_loop.dispatch(Duration::from_millis(100), &mut state).unwrap();
            assert!(ready.swap(false, Ordering::AcqRel));
            event_loop.dispatch(Duration::ZERO, &mut state).unwrap();
            assert!(!ready.load(Ordering::Acquire));
        }

        #[test]
        fn constraints_shm_capture_ready_and_lock_stops_the_session() {
            let mut display: Display<State> = Display::new().expect("wayland display");
            let output = Output::new(
                "CAPTURE-1".into(),
                PhysicalProperties {
                    size: (0, 0).into(),
                    subpixel: Subpixel::Unknown,
                    make: "DELIMA".into(),
                    model: "CaptureTest".into(),
                },
            );
            output.change_current_state(
                Some(Mode {
                    size: (640, 480).into(),
                    refresh: 60_000,
                }),
                Some(Transform::Normal),
                Some(Scale::Integer(1)),
                Some((0, 0).into()),
            );
            output.create_global::<State>(&display.handle());
            let mut state = State::new_for_tests(&display.handle(), output);
            let mut scene = Scene::new_for_tests();
            let mut pipeline = CapturePipeline::default();
            let _ = state.take_needs_redraw();

            let socket_path = std::env::temp_dir().join(format!(
                "delima-image-copy-test-{}-{:?}.sock",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos()
            ));
            let listener = UnixListener::bind(&socket_path).expect("bind");
            let client_path = socket_path.clone();
            let (first_capture_tx, first_capture_rx) = mpsc::channel();
            let (ready_tx, ready_rx) = mpsc::channel();
            let (silent_capture_tx, silent_capture_rx) = mpsc::channel();
            let (release_silent_tx, release_silent_rx) = mpsc::channel();
            let (second_capture_tx, second_capture_rx) = mpsc::channel();
            let (result_tx, result_rx) = mpsc::channel();
            let client = std::thread::spawn(move || {
                let stream = UnixStream::connect(&client_path).expect("connect");
                stream.set_nonblocking(true).expect("nonblocking");
                let conn = Connection::from_socket(stream).expect("client");
                let mut queue = conn.new_event_queue();
                let qh = queue.handle();
                conn.display().get_registry(&qh, ());
                let pump = |conn: &Connection,
                            queue: &mut wayland_client::EventQueue<Client>,
                            client: &mut Client| {
                    let _ = conn.flush();
                    if let Some(guard) = conn.prepare_read() {
                        let _ = guard.read();
                    }
                    let _ = queue.dispatch_pending(client);
                };
                let mut client = Client::default();
                let deadline = Instant::now() + Duration::from_secs(10);
                while (client.source_manager.is_none()
                    || client.copy_manager.is_none()
                    || client.output.is_none()
                    || client.shm.is_none())
                    && Instant::now() < deadline
                {
                    pump(&conn, &mut queue, &mut client);
                    std::thread::sleep(Duration::from_millis(2));
                }
                let source_manager = client
                    .source_manager
                    .clone()
                    .expect("source manager global");
                let copy_manager = client.copy_manager.clone().expect("copy manager global");
                let output = client.output.clone().expect("wl_output global");
                let shm = client.shm.clone().expect("wl_shm global");
                let source = source_manager.create_source(&output, &qh, ());
                let session =
                    copy_manager.create_session(&source, manager::Options::empty(), &qh, ());
                while !client.done && Instant::now() < deadline {
                    pump(&conn, &mut queue, &mut client);
                    std::thread::sleep(Duration::from_millis(2));
                }
                let (width, height) = client.buffer_size.expect("buffer_size event");
                let format = client
                    .shm_formats
                    .iter()
                    .copied()
                    .find(|format| *format == wl_shm::Format::Argb8888)
                    .expect("Argb8888 shm format");
                let bytes = (width as usize) * (height as usize) * 4;
                let shm_path = std::env::temp_dir().join(format!(
                    "delima-image-copy-test-{}-{:?}.shm",
                    std::process::id(),
                    SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_nanos()
                ));
                let file = std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .open(&shm_path)
                    .expect("shm file");
                file.set_len(bytes as u64).expect("shm length");
                let pool = shm.create_pool(file.as_fd(), bytes as i32, &qh, ());
                let buffer = pool.create_buffer(
                    0,
                    width as i32,
                    height as i32,
                    (width as i32) * 4,
                    format,
                    &qh,
                    (),
                );

                let first = session.create_frame(&qh, ());
                first.attach_buffer(&buffer);
                first.capture();
                let _ = conn.flush();
                let _ = first_capture_tx.send(());
                while !client.ready && Instant::now() < deadline {
                    pump(&conn, &mut queue, &mut client);
                    std::thread::sleep(Duration::from_millis(2));
                }
                let first_ready = client.ready;
                let _ = ready_tx.send(first_ready);
                if !first_ready {
                    let _ = result_tx.send((client, 0));
                    return;
                }
                let written = std::fs::read(&shm_path).expect("read captured shm");
                assert_eq!(
                    &written[..4],
                    &[0x60, 0x40, 0x20, 0xf0],
                    "the shm fallback must convert RGBA to BGRA"
                );
                first.destroy();
                client.ready = false;

                // Reusing the same buffer with no damage_buffer request must
                // stay pending instead of rendering or completing early.
                let silent = session.create_frame(&qh, ());
                silent.attach_buffer(&buffer);
                silent.capture();
                let _ = conn.flush();
                let _ = silent_capture_tx.send(());
                while release_silent_rx.try_recv().is_err() && Instant::now() < deadline {
                    pump(&conn, &mut queue, &mut client);
                    std::thread::sleep(Duration::from_millis(2));
                }
                assert!(
                    !client.ready,
                    "a no-damage frame must not complete prematurely"
                );
                silent.destroy();

                // Second frame, then the server locks: both `stopped` and
                // `failed(stopped)` must arrive.
                let second = session.create_frame(&qh, ());
                second.attach_buffer(&buffer);
                second.damage_buffer(0, 0, width as i32, height as i32);
                second.capture();
                let _ = conn.flush();
                let _ = second_capture_tx.send(());
                let wait_until = Instant::now() + Duration::from_secs(10);
                while !(client.stopped && client.failed.is_some()) && Instant::now() < wait_until {
                    pump(&conn, &mut queue, &mut client);
                    std::thread::sleep(Duration::from_millis(2));
                }
                let reported = client.failed;
                second.destroy();
                session.destroy();
                source.destroy();
                buffer.destroy();
                pool.destroy();
                let _ = conn.flush();
                let _ = result_tx.send((client, reported.unwrap_or(0)));
            });

            let stream = listener.accept().expect("accept").0;
            stream.set_nonblocking(true).expect("nonblocking server");
            display
                .handle()
                .insert_client(stream, std::sync::Arc::new(ClientState::default()))
                .expect("insert client");
            let deadline = Instant::now() + Duration::from_secs(10);
            while first_capture_rx.try_recv().is_err() && Instant::now() < deadline {
                let _ = display.dispatch_clients(&mut state);
                let _ = display.flush_clients();
                // Constraints are emitted from the service pass, and the
                // client cannot attach a buffer before receiving them.
                let _ = service_pending_for_tests(&mut state, &mut scene, &mut pipeline);
                std::thread::sleep(Duration::from_millis(2));
            }
            // The channel only proves the client flushed; dispatch the request
            // so the compositor has consumed it. The wake flag is still set if
            // a service pass already captured the frame.
            let mut woke = false;
            while !woke && Instant::now() < deadline {
                let _ = display.dispatch_clients(&mut state);
                let _ = display.flush_clients();
                woke = state.take_needs_redraw();
                std::thread::sleep(Duration::from_millis(2));
            }
            assert!(woke, "capture must request a render-loop pass");
            let mut first_ready = false;
            while !first_ready && Instant::now() < deadline {
                let _ = display.dispatch_clients(&mut state);
                let _ = display.flush_clients();
                if let Ok(ready) = ready_rx.try_recv() {
                    first_ready = ready;
                    break;
                }
                let _ = service_pending_for_tests(&mut state, &mut scene, &mut pipeline);
                std::thread::sleep(Duration::from_millis(2));
            }
            assert!(first_ready, "client must receive ready for the shm frame");

            while silent_capture_rx.try_recv().is_err() && Instant::now() < deadline {
                let _ = display.dispatch_clients(&mut state);
                let _ = display.flush_clients();
                std::thread::sleep(Duration::from_millis(2));
            }
            while state.image_copy_capture.pending_count() == 0 && Instant::now() < deadline {
                let _ = display.dispatch_clients(&mut state);
                let _ = display.flush_clients();
                std::thread::sleep(Duration::from_millis(2));
            }
            for _ in 0..8 {
                let _ = display.dispatch_clients(&mut state);
                let _ = display.flush_clients();
                let _ = service_pending_for_tests(&mut state, &mut scene, &mut pipeline);
                std::thread::sleep(Duration::from_millis(2));
            }
            assert_eq!(
                state.image_copy_capture.pending_count(),
                1,
                "no-damage frames stay pending without a render"
            );
            let _ = release_silent_tx.send(());

            while second_capture_rx.try_recv().is_err() && Instant::now() < deadline {
                let _ = display.dispatch_clients(&mut state);
                let _ = display.flush_clients();
                std::thread::sleep(Duration::from_millis(2));
            }
            // Do not service the second frame: the lock transition must be
            // what stops it.
            while state.image_copy_capture.pending_count() == 0 && Instant::now() < deadline {
                let _ = display.dispatch_clients(&mut state);
                let _ = display.flush_clients();
                std::thread::sleep(Duration::from_millis(2));
            }
            assert_eq!(state.image_copy_capture.pending_count(), 1);
            state.request_internal_lock();
            assert!(state.session_lock_active());
            assert_eq!(state.image_copy_capture.pending_count(), 0);
            // `stop_all` runs synchronously inside the lock transition; flush
            // the queued `stopped`/`failed` events to the client.
            let mut result = None;
            while result.is_none() && Instant::now() < deadline {
                let _ = display.dispatch_clients(&mut state);
                let _ = display.flush_clients();
                let _ = service_pending_for_tests(&mut state, &mut scene, &mut pipeline);
                if let Ok(value) = result_rx.try_recv() {
                    result = Some(value);
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            let (client_result, failed_reason) = result.expect("client result");
            assert_eq!(client_result.copy_manager_version, 1);
            assert!(client_result.done, "constraints must end with done");
            assert_eq!(client_result.buffer_size, Some((640, 480)));
            assert!(
                client_result
                    .shm_formats
                    .contains(&wl_shm::Format::Argb8888)
            );
            assert!(client_result.stopped, "session lock must stop the session");
            assert_eq!(
                failed_reason,
                FailureReason::Stopped as u32,
                "the in-flight frame must fail with stopped"
            );
            assert_eq!(state.image_copy_capture.pending_count(), 0);
            client.join().expect("client thread");
            let _ = std::fs::remove_file(&socket_path);
        }
    }
}
