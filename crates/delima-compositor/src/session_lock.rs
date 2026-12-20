//! `ext-session-lock-v1` protocol glue and the compositor's lock state.
//!
//! Policy (when a lock may start, which client may recover it, when `locked`
//! may be sent, and that only the current locker can unlock) lives on [`State`];
//! this module owns the Wayland objects and the surface configure/commit
//! validation required by the protocol.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, MutexGuard};

use smithay::backend::renderer::buffer_dimensions;
use smithay::output::Output;
use smithay::reexports::wayland_protocols::ext::session_lock::v1::server::{
    ext_session_lock_manager_v1::{self, ExtSessionLockManagerV1},
    ext_session_lock_surface_v1::{self, ExtSessionLockSurfaceV1},
    ext_session_lock_v1::{self, ExtSessionLockV1},
};
use smithay::reexports::wayland_server::backend::{ClientId, GlobalId, ObjectId};
use smithay::reexports::wayland_server::protocol::wl_output::WlOutput;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, Weak,
};
use smithay::utils::{IsAlive, Logical, Serial, Size, SERIAL_COUNTER};
use smithay::wayland::compositor::{self, BufferAssignment, SurfaceAttributes};
use smithay::wayland::viewporter::ViewportCachedState;

use crate::state::State;

/// Surface role for `ext_session_lock_surface_v1`.
const LOCK_SURFACE_ROLE: &str = "ext_session_lock_surface_v1";

/// User data carried by an `ext_session_lock_surface_v1` object.
#[derive(Debug)]
pub(crate) struct LockSurfaceData {
    /// Back-reference to the `wl_surface`; the attributes live on the surface,
    /// so this must be weak to avoid a reference cycle.
    surface: Weak<WlSurface>,
}

/// One configure event the compositor sent to a lock surface.
#[derive(Clone, Copy, Debug)]
struct LockConfigure {
    serial: Serial,
    state: LockSurfaceState,
}

/// The size a lock surface was configured with.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct LockSurfaceState {
    size: Option<Size<u32, Logical>>,
}

/// Surface-local lock state, stored in the `wl_surface`'s `data_map`.
struct LockSurfaceAttributes {
    ext_surface: ExtSessionLockSurfaceV1,
    lock_id: ObjectId,
    pending_configures: Vec<LockConfigure>,
    last_acked: Option<LockSurfaceState>,
    configure_serial: Option<Serial>,
    current: LockSurfaceState,
}

impl LockSurfaceAttributes {
    fn new(ext_surface: ExtSessionLockSurfaceV1, lock_id: ObjectId) -> Self {
        Self {
            ext_surface,
            lock_id,
            pending_configures: Vec::new(),
            last_acked: None,
            configure_serial: None,
            current: LockSurfaceState::default(),
        }
    }
}

/// Wraps the attributes in a mutex so they can live in the surface map.
struct LockSurfaceAttributesCell {
    inner: Mutex<LockSurfaceAttributes>,
}

impl LockSurfaceAttributesCell {
    fn new(attributes: LockSurfaceAttributes) -> Self {
        Self {
            inner: Mutex::new(attributes),
        }
    }

    fn lock(&self) -> MutexGuard<'_, LockSurfaceAttributes> {
        self.inner.lock().unwrap_or_else(|error| error.into_inner())
    }
}

/// The live `ext_session_lock_v1` client, if any.
pub(crate) struct Locker {
    pub(crate) lock: ExtSessionLockV1,
    pub(crate) client_id: ClientId,
    pub(crate) locked_sent: bool,
}

/// One lock surface currently displayed for an output.
pub(crate) struct LockSurfaceEntry {
    pub(crate) output: Output,
    pub(crate) surface: WlSurface,
    pub(crate) ext_surface: ExtSessionLockSurfaceV1,
    pub(crate) lock_id: ObjectId,
    pub(crate) client_id: ClientId,
    pub(crate) configured: Option<Size<u32, Logical>>,
}

/// The compositor's explicit session-lock state.
pub(crate) struct SessionLock {
    /// Kept for the session's lifetime so the global stays advertised.
    _global: GlobalId,
    /// The session is in lock isolation (from any accepted lock request until
    /// an authorized unlock). Never cleared by a disconnect or logind signal.
    pub(crate) active: bool,
    /// A protected frame has been presented on every output and (for an
    /// external locker) the `locked` event has been sent. The shell is told
    /// `LockState(true)` exactly once on this transition.
    pub(crate) session_locked: bool,
    /// The current live ext-session-lock client, if any.
    pub(crate) locker: Option<Locker>,
    /// Outputs that still need a protected frame presented before the current
    /// locker receives `locked`, keyed to the lock transition that requires
    /// them. A frame submitted for an older transition cannot satisfy a newer
    /// pending entry.
    pub(crate) pending_outputs: HashMap<Output, u64>,
    /// Monotonic token source for pending output transitions.
    next_pending_transition: u64,
    /// Outputs seen by the last lock synchronization, so hotplug additions and
    /// removals are detected without polling the backend.
    pub(crate) known_outputs: HashSet<Output>,
    /// Lock surfaces currently authorized for display.
    pub(crate) surfaces: Vec<LockSurfaceEntry>,
    /// Bumped on every lock state, surface or output-geometry change so
    /// backends reset their damage trackers and redraw the whole output.
    pub(crate) generation: u64,
    /// Test-only override for the peer uid seen by the lock request handler.
    #[cfg(test)]
    pub(crate) test_peer_uid: Option<u32>,
}

impl SessionLock {
    /// Registers the `ext_session_lock_manager_v1` global.
    pub(crate) fn new(dh: &DisplayHandle) -> Self {
        let global = dh.create_global::<State, ExtSessionLockManagerV1, ()>(1, ());
        Self {
            _global: global,
            active: false,
            session_locked: false,
            locker: None,
            pending_outputs: HashMap::new(),
            next_pending_transition: 0,
            known_outputs: HashSet::new(),
            surfaces: Vec::new(),
            generation: 0,
            #[cfg(test)]
            test_peer_uid: None,
        }
    }

    pub(crate) fn bump(&mut self) {
        self.generation = self.generation.wrapping_add(1);
    }

    /// Requires a fresh protected frame from `output` for the current lock
    /// transition and returns the token that frame must carry.
    pub(crate) fn mark_pending(&mut self, output: Output) -> u64 {
        self.next_pending_transition = self.next_pending_transition.wrapping_add(1);
        let transition = self.next_pending_transition;
        self.pending_outputs.insert(output, transition);
        transition
    }

    /// Lock transition a protected frame for `output` must belong to, if any.
    pub(crate) fn pending_transition(&self, output: &Output) -> Option<u64> {
        if !self.active {
            return None;
        }
        self.pending_outputs.get(output).copied()
    }

    pub(crate) fn is_current_locker(&self, id: &ObjectId) -> bool {
        self.locker
            .as_ref()
            .is_some_and(|locker| locker.lock.id() == *id)
    }

    pub(crate) fn has_surface_for_output(&self, output: &Output) -> bool {
        self.surfaces.iter().any(|entry| entry.output == *output)
    }

    pub(crate) fn active_lock_surface(&self, surface: &WlSurface) -> bool {
        self.active
            && self
                .surfaces
                .iter()
                .any(|entry| entry.surface == *surface && entry.surface.alive())
    }

    pub(crate) fn lock_surfaces(&self) -> Vec<WlSurface> {
        self.surfaces
            .iter()
            .filter(|entry| entry.surface.alive())
            .map(|entry| entry.surface.clone())
            .collect()
    }

    pub(crate) fn surface_for_output_at(
        &self,
        origin: smithay::utils::Point<i32, Logical>,
    ) -> Option<WlSurface> {
        self.surfaces
            .iter()
            .find(|entry| entry.output.current_location() == origin && entry.surface.alive())
            .map(|entry| entry.surface.clone())
    }

    pub(crate) fn peer_uid(&self, actual: u32) -> u32 {
        #[cfg(test)]
        {
            self.test_peer_uid.unwrap_or(actual)
        }
        #[cfg(not(test))]
        {
            actual
        }
    }
}

/// Whether a lock request from `peer_uid` is authorized to act as a locker.
///
/// Only a client running as the same user as the compositor may lock or
/// recover the session. A failed `/proc/self/status` read is represented by
/// `None` and denies every request.
#[must_use]
pub(crate) fn lock_authorized(peer_uid: u32, compositor_uid: Option<u32>) -> bool {
    compositor_uid == Some(peer_uid)
}

/// Numeric uid of this compositor process.
#[must_use]
pub(crate) fn current_uid() -> Option<u32> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    status
        .lines()
        .find_map(|line| line.strip_prefix("Uid:"))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|value| value.parse().ok())
}

/// Logical size of an output, in surface-local pixels for a lock surface.
#[must_use]
pub(crate) fn output_logical_size(output: &Output) -> (u32, u32) {
    let (width, height) = output
        .current_mode()
        .map_or((1920, 1080), |mode| (mode.size.w, mode.size.h));
    let scale = output.current_scale().fractional_scale();
    let (width, height) = crate::monitors::logical_size(width, height, scale);
    (width.max(1) as u32, height.max(1) as u32)
}

impl GlobalDispatch<ExtSessionLockManagerV1, ()> for State {
    fn bind(
        _state: &mut Self,
        _handle: &DisplayHandle,
        _client: &Client,
        resource: New<ExtSessionLockManagerV1>,
        _global_data: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init(resource, ());
    }
}

impl Dispatch<ExtSessionLockManagerV1, ()> for State {
    fn request(
        state: &mut Self,
        client: &Client,
        _manager: &ExtSessionLockManagerV1,
        request: ext_session_lock_manager_v1::Request,
        _data: &(),
        dhandle: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            ext_session_lock_manager_v1::Request::Lock { id } => {
                let lock = data_init.init(id, ());
                state.lock_handle_request(client, &lock, dhandle);
            }
            ext_session_lock_manager_v1::Request::Destroy => {}
            _ => {}
        }
    }
}

impl Dispatch<ExtSessionLockV1, ()> for State {
    fn request(
        state: &mut Self,
        client: &Client,
        lock: &ExtSessionLockV1,
        request: ext_session_lock_v1::Request,
        _data: &(),
        dhandle: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            ext_session_lock_v1::Request::GetLockSurface {
                id,
                surface,
                output,
            } => {
                state.lock_handle_get_surface(
                    client,
                    lock,
                    id,
                    surface,
                    output,
                    dhandle,
                    data_init,
                );
            }
            ext_session_lock_v1::Request::UnlockAndDestroy => {
                state.lock_handle_unlock_and_destroy(client, lock);
            }
            ext_session_lock_v1::Request::Destroy => {
                state.lock_handle_destroy(client, lock);
            }
            _ => {}
        }
    }

    fn destroyed(
        state: &mut Self,
        _client: ClientId,
        resource: &ExtSessionLockV1,
        _data: &(),
    ) {
        state.lock_handle_object_destroyed(&resource.id());
    }
}

impl Dispatch<ExtSessionLockSurfaceV1, LockSurfaceData> for State {
    fn request(
        state: &mut Self,
        _client: &Client,
        resource: &ExtSessionLockSurfaceV1,
        request: ext_session_lock_surface_v1::Request,
        data: &LockSurfaceData,
        _dhandle: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            ext_session_lock_surface_v1::Request::AckConfigure { serial } => {
                let Ok(surface) = data.surface.upgrade() else {
                    return;
                };
                state.lock_handle_surface_ack(resource, &surface, serial);
            }
            ext_session_lock_surface_v1::Request::Destroy => {
                state.lock_remove_surfaces_for_ext(&resource.id());
            }
            _ => {}
        }
    }

    fn destroyed(
        state: &mut Self,
        _client: ClientId,
        resource: &ExtSessionLockSurfaceV1,
        _data: &LockSurfaceData,
    ) {
        state.lock_remove_surfaces_for_ext(&resource.id());
    }
}

/// Sends a configure for `size` to a lock surface, remembering its serial.
pub(crate) fn send_lock_configure(
    surface: &WlSurface,
    ext_surface: &ExtSessionLockSurfaceV1,
    size: Size<u32, Logical>,
) {
    compositor::with_states(surface, |states| {
        let Some(cell) = states.data_map.get::<LockSurfaceAttributesCell>() else {
            return;
        };
        let mut attributes = cell.lock();
        if attributes.ext_surface.id() != ext_surface.id() {
            return;
        }
        let serial = SERIAL_COUNTER.next_serial();
        attributes.pending_configures.push(LockConfigure {
            serial,
            state: LockSurfaceState { size: Some(size) },
        });
        ext_surface.configure(serial.into(), size.w, size.h);
    });
}

/// Inserts the surface attributes and commit hooks for a new lock surface.
pub(crate) fn install_lock_surface(
    surface: &WlSurface,
    ext_surface: ExtSessionLockSurfaceV1,
    lock_id: ObjectId,
) {
    compositor::with_states(surface, |states| {
        let inserted = states
            .data_map
            .insert_if_missing_threadsafe::<LockSurfaceAttributesCell, _>(|| {
                LockSurfaceAttributesCell::new(LockSurfaceAttributes::new(
                    ext_surface.clone(),
                    lock_id.clone(),
                ))
            });
        if !inserted
            && let Some(cell) = states.data_map.get::<LockSurfaceAttributesCell>()
        {
            let mut attributes = cell.lock();
            attributes.ext_surface = ext_surface;
            attributes.lock_id = lock_id;
        }
    });
    compositor::add_pre_commit_hook::<State, _>(surface, lock_surface_pre_commit);
    compositor::add_post_commit_hook::<State, _>(surface, lock_surface_post_commit);
}

fn lock_surface_pre_commit(_state: &mut State, _dh: &DisplayHandle, surface: &WlSurface) {
    let error = compositor::with_states(surface, |states| {
        let Some(cell) = states.data_map.get::<LockSurfaceAttributesCell>() else {
            return None;
        };
        let attributes = cell.lock();
        let Some(acked) = attributes.last_acked else {
            return Some((
                attributes.ext_surface.clone(),
                ext_session_lock_surface_v1::Error::CommitBeforeFirstAck,
                "Committed before the first ack_configure.",
            ));
        };
        let mut guard = states.cached_state.get::<SurfaceAttributes>();
        let surface_attributes = guard.pending();
        if let Some(assignment) = surface_attributes.buffer.as_ref() {
            match assignment {
                BufferAssignment::Removed => {
                    return Some((
                        attributes.ext_surface.clone(),
                        ext_session_lock_surface_v1::Error::NullBuffer,
                        "Surface attached a NULL buffer.",
                    ));
                }
                BufferAssignment::NewBuffer(buffer) => {
                    if let Some(buf_size) = buffer_dimensions(buffer) {
                        let viewport_dst = states
                            .cached_state
                            .get::<ViewportCachedState>()
                            .pending()
                            .dst;
                        let surface_size = if let Some(dst) = viewport_dst {
                            Size::from((dst.w.max(0) as u32, dst.h.max(0) as u32))
                        } else {
                            let scale = surface_attributes.buffer_scale;
                            let transform = surface_attributes.buffer_transform.into();
                            let logical: Size<i32, Logical> =
                                buf_size.to_logical(scale, transform);
                            Size::from((logical.w.max(0) as u32, logical.h.max(0) as u32))
                        };
                        if Some(surface_size) != acked.size {
                            return Some((
                                attributes.ext_surface.clone(),
                                ext_session_lock_surface_v1::Error::DimensionsMismatch,
                                "Surface dimensions do not match acked configure.",
                            ));
                        }
                    }
                }
            }
        }
        None
    });
    if let Some((ext_surface, code, message)) = error {
        ext_surface.post_error(code, message.to_owned());
    }
}

fn lock_surface_post_commit(state: &mut State, _dh: &DisplayHandle, surface: &WlSurface) {
    compositor::with_states(surface, |states| {
        let Some(cell) = states.data_map.get::<LockSurfaceAttributesCell>() else {
            return;
        };
        let mut attributes = cell.lock();
        if let Some(acked) = attributes.last_acked {
            attributes.current = acked;
        }
    });
    state.on_lock_surface_commit(surface);
}

/// Validates and applies an `ack_configure` for a lock surface.
pub(crate) fn ack_lock_surface(
    surface: &WlSurface,
    ext_surface: &ExtSessionLockSurfaceV1,
    serial: u32,
    current_lock: Option<&ObjectId>,
) -> Result<Option<Size<u32, Logical>>, (ExtSessionLockSurfaceV1, ext_session_lock_surface_v1::Error)> {
    let serial = Serial::from(serial);
    compositor::with_states(surface, |states| {
        let Some(cell) = states.data_map.get::<LockSurfaceAttributesCell>() else {
            return Err((
                ext_surface.clone(),
                ext_session_lock_surface_v1::Error::InvalidSerial,
            ));
        };
        let mut attributes = cell.lock();
        if attributes.ext_surface.id() != ext_surface.id()
            || current_lock != Some(&attributes.lock_id)
        {
            return Err((
                attributes.ext_surface.clone(),
                ext_session_lock_surface_v1::Error::InvalidSerial,
            ));
        }
        let Some(configure) = attributes
            .pending_configures
            .iter()
            .find(|configure| configure.serial == serial)
            .copied()
        else {
            return Err((
                attributes.ext_surface.clone(),
                ext_session_lock_surface_v1::Error::InvalidSerial,
            ));
        };
        attributes
            .pending_configures
            .retain(|configure| configure.serial > serial);
        attributes.last_acked = Some(configure.state);
        attributes.configure_serial = Some(serial);
        Ok(configure.state.size)
    })
}

/// Validates that a lock surface has no buffer attached yet.
pub(crate) fn surface_has_no_buffer(surface: &WlSurface) -> bool {
    compositor::with_states(surface, |states| {
        let mut guard = states.cached_state.get::<SurfaceAttributes>();
        let pending = matches!(
            guard.pending().buffer,
            Some(BufferAssignment::NewBuffer(_))
        );
        let current = matches!(
            guard.current().buffer,
            Some(BufferAssignment::NewBuffer(_))
        );
        !(pending || current)
    })
}

/// Gives a wl_surface the lock-surface role.
pub(crate) fn give_lock_role(surface: &WlSurface) -> bool {
    compositor::give_role(surface, LOCK_SURFACE_ROLE).is_ok()
}

/// User data for a newly created lock surface object.
#[must_use]
pub(crate) fn surface_data(surface: &WlSurface) -> LockSurfaceData {
    LockSurfaceData {
        surface: surface.downgrade(),
    }
}

/// Resolves the managed output for a client's `wl_output` object.
#[must_use]
pub(crate) fn output_from_resource(output: &WlOutput) -> Option<Output> {
    Output::from_resource(output)
}


#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, mpsc};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use smithay::backend::input::KeyState;
    use smithay::output::{Mode, PhysicalProperties, Scale, Subpixel};
    use smithay::reexports::wayland_server::Display;
    use smithay::utils::Point;
    use wayland_client::protocol::{wl_compositor, wl_output, wl_registry, wl_surface};
    use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle};
    use wayland_protocols::ext::session_lock::v1::client::{
        ext_session_lock_manager_v1, ext_session_lock_surface_v1, ext_session_lock_v1,
    };

    use crate::ipc;
    use crate::state::State;

    const OUTPUT_NAME: &str = "DELIMA-1";
    const OUTPUT_SIZE: (i32, i32) = (1920, 1080);

    #[derive(Clone, Debug)]
    struct LockSnapshot {
        active: bool,
        session_locked: bool,
        locker_present: bool,
        locker_locked_sent: bool,
        surfaces: Vec<(String, bool)>,
        pending: Vec<String>,
        known: Vec<String>,
        pointer_focus_lock: bool,
        keyboard_focus_lock: bool,
        cursor_hidden: bool,
        exit_requested: bool,
        active_streams: usize,
        generation: u64,
    }

    enum ServerCmd {
        ConfirmOutput(String),
        AddOutput {
            name: String,
            location: (i32, i32),
        },
        RemoveOutput(String),
        SetTestPeerUid(Option<u32>),
        Snapshot(mpsc::Sender<LockSnapshot>),
        SendExitChord(mpsc::Sender<()>),
        RequestThumbnailsLocked(mpsc::Sender<bool>),
        SurfaceAt {
            origin: (i32, i32),
            reply: mpsc::Sender<bool>,
        },
    }

    struct Ready {
        socket: PathBuf,
        ipc: PathBuf,
        capture: PathBuf,
    }

    struct LockServer {
        ready: Ready,
        control: mpsc::Sender<ServerCmd>,
        stop: Arc<AtomicBool>,
        join: Option<std::thread::JoinHandle<()>>,
    }

    fn temp_path(prefix: &str, suffix: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "{prefix}-{}-{:?}.{suffix}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ))
    }

    fn make_output(name: &str, size: (i32, i32), location: (i32, i32)) -> Output {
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
            size: size.into(),
            refresh: 60_000,
        };
        output.add_mode(mode);
        output.set_preferred(mode);
        output.change_current_state(
            Some(mode),
            Some(smithay::utils::Transform::Normal),
            Some(Scale::Integer(1)),
            Some(Point::from(location)),
        );
        output
    }

    fn snapshot(state: &State) -> LockSnapshot {
        let surfaces = state
            .session_lock
            .surfaces
            .iter()
            .map(|entry| (entry.output.name().to_string(), entry.surface.alive()))
            .collect();
        let pending = state
            .session_lock
            .pending_outputs
            .iter()
            .map(|(output, _)| output.name().to_string())
            .collect();
        let known = state
            .session_lock
            .known_outputs
            .iter()
            .map(|output| output.name().to_string())
            .collect();
        LockSnapshot {
            active: state.session_lock.active,
            session_locked: state.session_lock.session_locked,
            locker_present: state.session_lock.locker.is_some(),
            locker_locked_sent: state
                .session_lock
                .locker
                .as_ref()
                .is_some_and(|locker| locker.locked_sent),
            surfaces,
            pending,
            known,
            pointer_focus_lock: state
                .pointer_focus()
                .is_some_and(|surface| state.session_lock.active_lock_surface(surface)),
            keyboard_focus_lock: state
                .keyboard_focus()
                .is_some_and(|surface| state.session_lock.active_lock_surface(surface)),
            cursor_hidden: matches!(
                state.cursor_status(),
                smithay::input::pointer::CursorImageStatus::Hidden
            ),
            exit_requested: state.exit_requested(),
            active_streams: state.capture_stream.active_streams(),
            generation: state.session_lock.generation,
        }
    }

    fn press_exit_chord(state: &mut State) {
        for evdev in [29u32, 56, 14] {
            let Some(keyboard) = state.seat().get_keyboard() else {
                return;
            };
            let _ = keyboard.input::<(), _>(
                state,
                smithay::input::keyboard::Keycode::from(evdev + 8),
                KeyState::Pressed,
                SERIAL_COUNTER.next_serial(),
                0,
                |data, modifiers, keysym| {
                    crate::input::shortcut(data, modifiers, keysym, KeyState::Pressed)
                },
            );
        }
    }

    impl LockServer {
        fn start() -> Self {
            let (ready_tx, ready_rx) = mpsc::channel();
            let (control_tx, control_rx) = mpsc::channel();
            let stop = Arc::new(AtomicBool::new(false));
            let server_stop = stop.clone();
            let join = std::thread::spawn(move || {
                let socket = temp_path("delima-lock-test", "sock");
                let ipc_path = temp_path("delima-lock-test-ipc", "sock");
                let capture_path = temp_path("delima-lock-test-cap", "sock");
                let listener = UnixListener::bind(&socket).expect("bind wayland socket");
                listener
                    .set_nonblocking(true)
                    .expect("nonblocking wayland listener");
                let mut display: Display<State> = Display::new().expect("display");
                let output = make_output(OUTPUT_NAME, OUTPUT_SIZE, (0, 0));
                let mut state = State::new_for_tests(&display.handle(), output.clone());
                let primary_global = output.create_global::<State>(&display.handle());
                state.space_mut().map_output(&output, (0, 0));
                state.set_monitors(vec![ipc::MonitorRecord {
                    connector: OUTPUT_NAME.into(),
                    make_model: "DELIMA Lock Test".into(),
                    enabled: true,
                    width: OUTPUT_SIZE.0 as u32,
                    height: OUTPUT_SIZE.1 as u32,
                    refresh_mhz: 60_000,
                    scale_milli: 1000,
                    x: 0,
                    y: 0,
                    physical_mm: (0, 0),
                    modes: vec![ipc::MonitorMode {
                        width: OUTPUT_SIZE.0 as u32,
                        height: OUTPUT_SIZE.1 as u32,
                        refresh_mhz: 60_000,
                        preferred: true,
                    }],
                }]);
                state
                    .bind_capture_stream(&capture_path)
                    .expect("bind capture stream");
                let ipc_server = ipc::Server::bind(&ipc_path).expect("bind ipc");
                let _ = ready_tx.send(Ready {
                    socket: socket.clone(),
                    ipc: ipc_path,
                    capture: capture_path,
                });

                let mut outputs: HashMap<String, (Output, GlobalId)> = HashMap::new();
                outputs.insert(OUTPUT_NAME.into(), (output, primary_global));

                while !server_stop.load(Ordering::Relaxed) {
                    while let Ok((stream, _)) = listener.accept() {
                        let _ = stream.set_nonblocking(true);
                        let _ = state.display_handle().insert_client(
                            stream,
                            Arc::new(crate::state::ClientState::default()),
                        );
                    }
                    let _ = display.dispatch_clients(&mut state);
                    let _ = display.flush_clients();
                    let clients = ipc_server.accept();
                    if !clients.is_empty() {
                        state.add_ipc_clients(clients);
                    }
                    for command in state.poll_ipc() {
                        state.broadcast(&command);
                    }
                    state.poll_capture_stream();
                    while let Ok(command) = control_rx.try_recv() {
                        match command {
                            ServerCmd::ConfirmOutput(name) => {
                                if let Some((output, _)) = outputs.get(&name) {
                                    let output = output.clone();
                                    if let Some(transition) =
                                        state.session_lock_pending_transition(&output)
                                    {
                                        state.lock_confirm_output(&output, transition);
                                    }
                                }
                            }
                            ServerCmd::AddOutput { name, location } => {
                                if !outputs.contains_key(&name) {
                                    let output = make_output(&name, OUTPUT_SIZE, location);
                                    let global =
                                        output.create_global::<State>(&display.handle());
                                    state.space_mut().map_output(&output, location);
                                    outputs.insert(name, (output, global));
                                }
                            }
                            ServerCmd::RemoveOutput(name) => {
                                if let Some((output, global)) = outputs.remove(&name) {
                                    state.space_mut().unmap_output(&output);
                                    display.handle().remove_global::<State>(global);
                                }
                            }
                            ServerCmd::SetTestPeerUid(uid) => {
                                state.session_lock.test_peer_uid = uid;
                            }
                            ServerCmd::Snapshot(reply) => {
                                state.tick_session_lock();
                                let _ = reply.send(snapshot(&state));
                            }
                            ServerCmd::SendExitChord(reply) => {
                                press_exit_chord(&mut state);
                                let _ = reply.send(());
                            }
                            ServerCmd::RequestThumbnailsLocked(reply) => {
                                state.request_thumbnails();
                                let _ = reply.send(state.take_thumbnail_request().is_some());
                            }
                            ServerCmd::SurfaceAt { origin, reply } => {
                                let present = state
                                    .session_lock_surface_for_output_at(Point::from(origin))
                                    .is_some();
                                let _ = reply.send(present);
                            }
                        }
                    }
                    state.tick_session_lock();
                    std::thread::sleep(Duration::from_millis(1));
                }
                state.cleanup_thumbnails();
                state.cleanup_capture_stream();
                let _ = std::fs::remove_file(&socket);
            });
            let ready = ready_rx.recv().expect("server ready");
            Self {
                ready,
                control: control_tx,
                stop,
                join: Some(join),
            }
        }

        fn snapshot(&self) -> LockSnapshot {
            let (tx, rx) = mpsc::channel();
            self.control.send(ServerCmd::Snapshot(tx)).expect("send");
            rx.recv_timeout(Duration::from_secs(5)).expect("snapshot")
        }

        fn confirm(&self, name: &str) {
            self.control
                .send(ServerCmd::ConfirmOutput(name.into()))
                .expect("send");
            let _ = self.snapshot();
        }

        fn add_output(&self, name: &str, location: (i32, i32)) {
            self.control
                .send(ServerCmd::AddOutput {
                    name: name.into(),
                    location,
                })
                .expect("send");
            let _ = self.snapshot();
        }

        fn remove_output(&self, name: &str) {
            self.control
                .send(ServerCmd::RemoveOutput(name.into()))
                .expect("send");
            let _ = self.snapshot();
        }

        fn set_test_peer_uid(&self, uid: Option<u32>) {
            self.control
                .send(ServerCmd::SetTestPeerUid(uid))
                .expect("send");
            let _ = self.snapshot();
        }

        fn send_exit_chord(&self) {
            let (tx, rx) = mpsc::channel();
            self.control.send(ServerCmd::SendExitChord(tx)).expect("send");
            rx.recv_timeout(Duration::from_secs(5)).expect("chord");
            let _ = self.snapshot();
        }

        fn request_thumbnails_locked(&self) -> bool {
            let (tx, rx) = mpsc::channel();
            self.control
                .send(ServerCmd::RequestThumbnailsLocked(tx))
                .expect("send");
            rx.recv_timeout(Duration::from_secs(5)).expect("thumbnails")
        }

        fn surface_at(&self, origin: (i32, i32)) -> bool {
            let (tx, rx) = mpsc::channel();
            self.control
                .send(ServerCmd::SurfaceAt { origin, reply: tx })
                .expect("send");
            rx.recv_timeout(Duration::from_secs(5)).expect("surface")
        }
    }

    impl Drop for LockServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(join) = self.join.take() {
                let _ = join.join();
            }
        }
    }

    #[derive(Default)]
    struct LockClientState {
        compositor: Option<wl_compositor::WlCompositor>,
        manager: Option<ext_session_lock_manager_v1::ExtSessionLockManagerV1>,
        output: Option<wl_output::WlOutput>,
        lock: Option<ext_session_lock_v1::ExtSessionLockV1>,
        lock_surface: Option<ext_session_lock_surface_v1::ExtSessionLockSurfaceV1>,
        locked: bool,
        finished: bool,
        configure_serial: Option<u32>,
    }

    struct LockClient {
        conn: Connection,
        queue: EventQueue<LockClientState>,
        state: LockClientState,
        qh: QueueHandle<LockClientState>,
    }

    impl LockClient {
        fn connect(path: &std::path::Path) -> Self {
            let stream = UnixStream::connect(path).expect("connect wayland");
            let conn = Connection::from_socket(stream).expect("wayland client");
            let queue = conn.new_event_queue();
            let qh = queue.handle();
            conn.display().get_registry(&qh, ());
            let mut client = Self {
                conn,
                queue,
                state: LockClientState::default(),
                qh,
            };
            client.roundtrip();
            client
        }

        fn roundtrip(&mut self) -> bool {
            self.queue.roundtrip(&mut self.state).is_ok()
        }

        fn request_lock(&mut self) {
            let manager = self.state.manager.clone().expect("manager");
            let lock = manager.lock(&self.qh, ());
            self.state.lock = Some(lock);
            self.roundtrip();
        }

        fn create_lock_surface(&mut self) {
            let compositor = self.state.compositor.clone().expect("compositor");
            let surface = compositor.create_surface(&self.qh, ());
            let output = self.state.output.clone().expect("wl_output");
            let lock = self.state.lock.as_ref().expect("lock");
            let lock_surface =
                lock.get_lock_surface(&surface, &output, &self.qh, ());
            self.state.lock_surface = Some(lock_surface);
            self.roundtrip();
            if let Some(serial) = self.state.configure_serial.take() {
                self.state
                    .lock_surface
                    .as_ref()
                    .expect("lock surface")
                    .ack_configure(serial);
                self.roundtrip();
            }
        }

        fn unlock_and_destroy(mut self) {
            if let Some(lock) = self.state.lock.take() {
                lock.unlock_and_destroy();
            }
            self.roundtrip();
        }

        fn drop_connection(self) {
            drop(self.conn);
        }
    }

    impl Dispatch<wl_registry::WlRegistry, ()> for LockClientState {
        fn event(
            state: &mut Self,
            registry: &wl_registry::WlRegistry,
            event: wl_registry::Event,
            _data: &(),
            _conn: &Connection,
            qh: &QueueHandle<Self>,
        ) {
            if let wl_registry::Event::Global {
                name, interface, ..
            } = event
            {
                match interface.as_str() {
                    "wl_compositor" => {
                        state.compositor = Some(registry.bind(name, 4, qh, ()));
                    }
                    "wl_output" if state.output.is_none() => {
                        state.output = Some(registry.bind(name, 1, qh, ()));
                    }
                    "ext_session_lock_manager_v1" => {
                        state.manager = Some(registry.bind(name, 1, qh, ()));
                    }
                    _ => {}
                }
            }
        }
    }

    impl Dispatch<ext_session_lock_v1::ExtSessionLockV1, ()> for LockClientState {
        fn event(
            state: &mut Self,
            _lock: &ext_session_lock_v1::ExtSessionLockV1,
            event: ext_session_lock_v1::Event,
            _data: &(),
            _conn: &Connection,
            _qh: &QueueHandle<Self>,
        ) {
            match event {
                ext_session_lock_v1::Event::Locked => state.locked = true,
                ext_session_lock_v1::Event::Finished => state.finished = true,
                _ => {}
            }
        }
    }

    impl Dispatch<ext_session_lock_surface_v1::ExtSessionLockSurfaceV1, ()> for LockClientState {
        fn event(
            state: &mut Self,
            _surface: &ext_session_lock_surface_v1::ExtSessionLockSurfaceV1,
            event: ext_session_lock_surface_v1::Event,
            _data: &(),
            _conn: &Connection,
            _qh: &QueueHandle<Self>,
        ) {
            if let ext_session_lock_surface_v1::Event::Configure { serial, .. } = event {
                state.configure_serial = Some(serial);
            }
        }
    }

    wayland_client::delegate_noop!(LockClientState: ignore wl_compositor::WlCompositor);
    wayland_client::delegate_noop!(LockClientState: ignore wl_surface::WlSurface);
    wayland_client::delegate_noop!(LockClientState: ignore wl_output::WlOutput);
    wayland_client::delegate_noop!(LockClientState: ignore ext_session_lock_manager_v1::ExtSessionLockManagerV1);

    fn wait_ipc<T>(conn: &mut ipc::Connection, mut predicate: impl FnMut(&ipc::Command) -> Option<T>) -> T {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut seen = Vec::new();
        while Instant::now() < deadline {
            for command in conn.poll() {
                if let Some(value) = predicate(&command) {
                    return value;
                }
                seen.push(format!("{command:?}"));
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("timed out waiting for IPC command; seen {seen:?}");
    }

    fn capture_stream_reply(path: &std::path::Path, request: &str) -> String {
        use std::io::{Read, Write};
        let mut stream = UnixStream::connect(path).expect("connect capture");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("timeout");
        stream.write_all(request.as_bytes()).expect("write request");
        let mut reply = Vec::new();
        let mut chunk = [0u8; 256];
        while !reply.contains(&b'\n') {
            let count = stream.read(&mut chunk).expect("read reply");
            if count == 0 {
                break;
            }
            reply.extend_from_slice(&chunk[..count]);
        }
        String::from_utf8_lossy(&reply).into_owned()
    }

    #[test]
    fn only_same_uid_may_lock_or_recover() {
        assert!(lock_authorized(1000, Some(1000)));
        assert!(!lock_authorized(1000, Some(1001)));
        assert!(!lock_authorized(1000, None));
    }

    #[test]
    fn lock_isolation_failure_recovery_and_screencast_contract() {
        let server = LockServer::start();
        let mut shell = ipc::Connection::connect(&server.ready.ipc).expect("ipc connect");
        shell.send(&ipc::Command::RequestMonitors);
        wait_ipc(&mut shell, |command| {
            matches!(command, ipc::Command::MonitorsBegin).then_some(())
        });
        let mut client = LockClient::connect(&server.ready.socket);
        assert!(client.state.manager.is_some(), "lock manager global");
        assert!(client.state.output.is_some(), "wl_output global");

        // Unlocked capture streams still work.
        let unlocked_reply = capture_stream_reply(
            &server.ready.capture,
            "STREAM output=DELIMA-1 region=full cursor=0 fps=60\n",
        );
        assert!(
            unlocked_reply.starts_with("OK 1920 1080 rgba8 60"),
            "unlocked stream must be accepted: {unlocked_reply:?}"
        );
        assert_eq!(server.snapshot().active_streams, 1);

        // Authorized locker requests a lock; `locked` is withheld until a
        // protected frame for every output has been presented.
        client.request_lock();
        let snap = server.snapshot();
        assert!(snap.active);
        assert!(!snap.session_locked);
        assert!(snap.locker_present);
        assert!(!snap.locker_locked_sent);
        assert!(!client.state.locked, "locked event must wait for a frame");
        assert_eq!(server.snapshot().active_streams, 0, "lock drops streams");

        client.create_lock_surface();
        let snap = server.snapshot();
        assert_eq!(snap.surfaces.len(), 1);
        assert!(snap.keyboard_focus_lock);
        assert!(snap.pointer_focus_lock);
        assert!(
            !snap.cursor_hidden,
            "the pointer cursor stays visible over the lock surface"
        );
        assert!(server.surface_at((0, 0)));
        assert!(
            !server.surface_at((OUTPUT_SIZE.0, 0)),
            "only an output's own origin maps to its lock surface"
        );

        server.confirm(OUTPUT_NAME);
        assert!(client.roundtrip());
        assert!(client.state.locked, "locked sent after protected frame");
        let snap = server.snapshot();
        assert!(snap.session_locked);
        assert!(snap.locker_locked_sent);
        wait_ipc(&mut shell, |command| {
            matches!(command, ipc::Command::LockState { locked: true }).then_some(())
        });

        // Desktop shortcuts and capture paths are blocked while locked.
        server.send_exit_chord();
        assert!(!server.snapshot().exit_requested);
        shell.send(&ipc::Command::RequestScreenshot { region: false });
        let empty = wait_ipc(&mut shell, |command| match command {
            ipc::Command::ScreenshotCaptured {
                width,
                height,
                region,
                ..
            } => Some((*width, *height, *region)),
            _ => None,
        });
        assert_eq!(empty, (0, 0, false));
        assert!(!server.request_thumbnails_locked());
        let locked_reply = capture_stream_reply(
            &server.ready.capture,
            "STREAM output=DELIMA-1 region=full cursor=0 fps=60\n",
        );
        assert_eq!(locked_reply, "ERR session locked\n");
        assert_eq!(server.snapshot().active_streams, 0);

        // Locker crash: session stays locked, surfaces disappear, fallback is
        // protected by the compositor and shell state is not cleared.
        client.drop_connection();
        let deadline = Instant::now() + Duration::from_secs(5);
        while server.snapshot().locker_present && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        let snap = server.snapshot();
        assert!(snap.active, "disconnect must not unlock");
        assert!(snap.session_locked);
        assert!(!snap.locker_present);
        assert!(snap.surfaces.is_empty());
        assert!(!snap.keyboard_focus_lock);
        assert!(!snap.pointer_focus_lock);

        // Unauthorized recovery is refused.
        let real_uid = current_uid().expect("compositor uid");
        server.set_test_peer_uid(Some(real_uid.wrapping_add(1)));
        let mut denied = LockClient::connect(&server.ready.socket);
        denied.request_lock();
        assert!(denied.state.finished, "unauthorized locker is finished");
        assert!(!denied.state.locked);
        assert!(server.snapshot().active);
        assert!(!server.snapshot().locker_present);
        server.set_test_peer_uid(None);

        // Authorized recovery: a second same-uid locker claims the still-locked
        // session, receives `locked` only after a new protected frame, and can
        // then unlock.
        let mut recovery = LockClient::connect(&server.ready.socket);
        recovery.request_lock();
        let snap = server.snapshot();
        assert!(snap.locker_present);
        assert!(!snap.locker_locked_sent);
        assert!(!recovery.state.locked);
        server.confirm(OUTPUT_NAME);
        assert!(recovery.roundtrip());
        assert!(recovery.state.locked);
        recovery.unlock_and_destroy();
        let snap = server.snapshot();
        assert!(!snap.active);
        assert!(!snap.session_locked);
        assert!(!snap.cursor_hidden);
        wait_ipc(&mut shell, |command| {
            matches!(command, ipc::Command::LockState { locked: false }).then_some(())
        });

        // Unlocked capture works again after unlock.
        let restored = capture_stream_reply(
            &server.ready.capture,
            "STREAM output=DELIMA-1 region=full cursor=0 fps=60\n",
        );
        assert!(
            restored.starts_with("OK 1920 1080 rgba8 60"),
            "stream must work after unlock: {restored:?}"
        );
        assert_eq!(server.snapshot().active_streams, 1);
    }

    #[test]
    fn output_hotplug_while_locked_is_protected_and_configured() {
        let server = LockServer::start();
        let mut client = LockClient::connect(&server.ready.socket);
        client.request_lock();
        assert!(server.snapshot().active);

        // A new output added before `locked` must also receive a protected
        // frame before the locker is told the session is locked.
        server.add_output("HDMI-1", (OUTPUT_SIZE.0, 0));
        let snap = server.snapshot();
        assert_eq!(snap.known.len(), 2);
        assert_eq!(snap.pending.len(), 2);
        assert!(snap.pending.contains(&"HDMI-1".to_owned()));

        server.confirm(OUTPUT_NAME);
        assert!(!client.roundtrip() || !client.state.locked);
        assert!(!client.state.locked, "one output is still unprotected");
        assert!(!server.snapshot().session_locked);

        server.confirm("HDMI-1");
        assert!(client.roundtrip());
        assert!(client.state.locked, "locked only after every output");
        let snap = server.snapshot();
        assert!(snap.session_locked);
        assert!(snap.pending.is_empty());

        // Outputs added while already locked get fallback protection and bump
        // the generation so backends repaint the full area.
        let before = snap.generation;
        server.add_output("DP-2", (0, OUTPUT_SIZE.1));
        let snap = server.snapshot();
        assert_eq!(snap.known.len(), 3);
        assert!(snap.generation > before);
        assert!(
            !server.surface_at((0, OUTPUT_SIZE.1)),
            "a new output has no lock surface yet and must use fallback"
        );

        server.remove_output("HDMI-1");
        let snap = server.snapshot();
        assert!(!snap.known.contains(&"HDMI-1".to_owned()));
        assert!(
            !snap.surfaces.iter().any(|(name, _)| name == "HDMI-1"),
            "unplugged output drops its lock surface"
        );
        assert!(snap.active);
    }

    #[test]
    fn invalid_unlock_before_locked_keeps_session_locked() {
        let server = LockServer::start();
        let mut client = LockClient::connect(&server.ready.socket);
        client.request_lock();
        assert!(server.snapshot().active);
        assert!(!client.state.locked);

        // unlock_and_destroy before the locked event is a protocol error and
        // must never unlock the compositor.
        client.unlock_and_destroy();
        let deadline = Instant::now() + Duration::from_secs(5);
        while server.snapshot().locker_present && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        let snap = server.snapshot();
        assert!(snap.active, "invalid unlock does not unlock");
        assert!(!snap.locker_present, "protocol error disconnects the locker");
        assert!(!snap.session_locked);
        server.confirm(OUTPUT_NAME);
        let snap = server.snapshot();
        assert!(snap.active);
        assert!(snap.session_locked, "fallback completes the lock");
    }

    #[test]
    fn internal_lock_request_blocks_capture_and_is_recoverable() {
        let server = LockServer::start();
        let mut shell = ipc::Connection::connect(&server.ready.ipc).expect("ipc");
        shell.send(&ipc::Command::RequestLock);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !server.snapshot().active && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        let snap = server.snapshot();
        assert!(snap.active);
        assert!(!snap.session_locked);
        assert!(!snap.locker_present);
        assert!(snap.pending.contains(&OUTPUT_NAME.to_owned()));

        server.confirm(OUTPUT_NAME);
        let snap = server.snapshot();
        assert!(snap.session_locked);
        wait_ipc(&mut shell, |command| {
            matches!(command, ipc::Command::LockState { locked: true }).then_some(())
        });

        // Recovery is limited to a same-uid ext-session-lock client.
        let mut recovery = LockClient::connect(&server.ready.socket);
        recovery.request_lock();
        assert!(server.snapshot().locker_present);
        assert!(!recovery.state.locked);
        server.confirm(OUTPUT_NAME);
        assert!(recovery.roundtrip());
        assert!(recovery.state.locked);
        recovery.unlock_and_destroy();
        assert!(!server.snapshot().active);
    }
}
