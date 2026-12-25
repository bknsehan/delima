//! Non-blocking IPC bridge between `delima-settings` and `delima-compositor`.
//!
//! Connects to `$DELIMA_SHELL_SOCK` or `$XDG_RUNTIME_DIR/delima-shell.sock`
//! (falling back to [`delima_ipc::default_socket_path`]) and integrates with
//! the GLib main loop via `gio::Socket::create_source` + a safety fallback
//! timer so replies arrive without blocking the GTK UI thread.
//!
//! When [`delima_system::mock`] is active (`DELIMA_MOCK_BACKENDS=1`) or when no
//! compositor socket is reachable, the bridge stays offline without hanging or
//! crashing and pages display read-only fallback data.

use std::cell::RefCell;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use delima_ipc::{
    Command, Connection, HardwareCapsRecord, InputConfigRecord, MonitorMode, MonitorRecord,
};
use gtk::{gio, glib};

/// Fallback poll interval while connected, in case a burst of frames arrived
/// or socket readiness coalesced.
const SAFETY_POLL_INTERVAL: Duration = Duration::from_millis(250);

/// Connection state of the compositor IPC bridge.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BridgeStatus {
    /// Connected to a live `delima-compositor` socket.
    Connected,
    /// No compositor socket could be reached (standalone / headless fallback).
    Disconnected,
    /// `DELIMA_MOCK_BACKENDS=1` (or test harness): host IPC is disabled.
    Mocked,
}

/// Active keyboard layout summary reported by the compositor.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct KeyboardLayoutState {
    pub active: usize,
    pub count: usize,
    pub code: String,
    pub name: String,
}

type MonitorsWatcher = Rc<dyn Fn()>;
type InputWatcher = Rc<dyn Fn()>;
type LayoutWatcher = Rc<dyn Fn()>;
type StatusWatcher = Rc<dyn Fn(BridgeStatus)>;

struct Inner {
    socket_path: PathBuf,
    status: BridgeStatus,
    connection: Option<Connection>,
    pending_monitors: Vec<MonitorRecord>,
    monitors_in_flight: bool,
    monitors: Vec<MonitorRecord>,
    hardware_caps: Option<HardwareCapsRecord>,
    input_config: Option<InputConfigRecord>,
    keyboard_layout: Option<KeyboardLayoutState>,
    fd_source: Option<glib::SourceId>,
    timer_source: Option<glib::SourceId>,
    monitors_watchers: Vec<MonitorsWatcher>,
    input_watchers: Vec<InputWatcher>,
    layout_watchers: Vec<LayoutWatcher>,
    status_watchers: Vec<StatusWatcher>,
}

/// Shared non-blocking handle to the `delima-compositor` IPC socket.
#[derive(Clone)]
pub struct CompositorBridge {
    inner: Rc<RefCell<Inner>>,
}

impl CompositorBridge {
    /// Connects to the session's compositor socket unless mocked mode is active.
    #[must_use]
    pub fn connect() -> Self {
        let path = socket_path();
        if delima_system::mock() {
            return Self::new_offline(path, BridgeStatus::Mocked);
        }
        Self::connect_to(path)
    }

    /// Connects to an explicit socket path (used by tests and [`Self::connect`]).
    #[must_use]
    pub fn connect_to(path: PathBuf) -> Self {
        let connection = Connection::connect(&path).ok();
        let status = if connection.is_some() {
            BridgeStatus::Connected
        } else {
            BridgeStatus::Disconnected
        };
        let bridge = Self {
            inner: Rc::new(RefCell::new(Inner {
                socket_path: path,
                status,
                connection,
                pending_monitors: Vec::new(),
                monitors_in_flight: false,
                monitors: Vec::new(),
                hardware_caps: None,
                input_config: None,
                keyboard_layout: None,
                fd_source: None,
                timer_source: None,
                monitors_watchers: Vec::new(),
                input_watchers: Vec::new(),
                layout_watchers: Vec::new(),
                status_watchers: Vec::new(),
            })),
        };
        if bridge.is_live() {
            bridge.attach_sources();
        }
        bridge
    }

    fn new_offline(path: PathBuf, status: BridgeStatus) -> Self {
        Self {
            inner: Rc::new(RefCell::new(Inner {
                socket_path: path,
                status,
                connection: None,
                pending_monitors: Vec::new(),
                monitors_in_flight: false,
                monitors: Vec::new(),
                hardware_caps: None,
                input_config: None,
                keyboard_layout: None,
                fd_source: None,
                timer_source: None,
                monitors_watchers: Vec::new(),
                input_watchers: Vec::new(),
                layout_watchers: Vec::new(),
                status_watchers: Vec::new(),
            })),
        }
    }

    /// Current connection status.
    #[must_use]
    pub fn status(&self) -> BridgeStatus {
        self.inner.borrow().status
    }

    /// True when connected to a live compositor socket.
    #[must_use]
    pub fn is_live(&self) -> bool {
        self.inner.borrow().status == BridgeStatus::Connected
    }

    /// Path this bridge targets.
    #[must_use]
    pub fn socket_path(&self) -> PathBuf {
        self.inner.borrow().socket_path.clone()
    }

    /// Attempts to (re)connect to the compositor socket unless mocked.
    pub fn reconnect(&self) -> bool {
        if delima_system::mock() {
            return false;
        }
        self.detach_sources();
        let path = self.inner.borrow().socket_path.clone();
        let connection = Connection::connect(&path).ok();
        let new_status = if connection.is_some() {
            BridgeStatus::Connected
        } else {
            BridgeStatus::Disconnected
        };
        let changed = {
            let mut inner = self.inner.borrow_mut();
            let prev = inner.status;
            inner.connection = connection;
            inner.status = new_status;
            inner.pending_monitors.clear();
            inner.monitors_in_flight = false;
            prev != new_status
        };
        if new_status == BridgeStatus::Connected {
            self.attach_sources();
        }
        if changed {
            self.notify_status(new_status);
        }
        new_status == BridgeStatus::Connected
    }

    /// Latest committed monitor list, if received.
    #[must_use]
    pub fn monitors(&self) -> Vec<MonitorRecord> {
        self.inner.borrow().monitors.clone()
    }

    /// Latest hardware capability record, if received.
    #[must_use]
    pub fn hardware_caps(&self) -> Option<HardwareCapsRecord> {
        self.inner.borrow().hardware_caps.clone()
    }

    /// Latest input configuration record, if received.
    #[must_use]
    pub fn input_config(&self) -> Option<InputConfigRecord> {
        self.inner.borrow().input_config.clone()
    }

    /// Latest keyboard layout status, if received.
    #[must_use]
    pub fn keyboard_layout(&self) -> Option<KeyboardLayoutState> {
        self.inner.borrow().keyboard_layout.clone()
    }

    /// Sends a raw command if connected.
    pub fn send(&self, command: Command) -> bool {
        let mut became_disconnected = false;
        let sent = {
            let mut inner = self.inner.borrow_mut();
            if let Some(conn) = inner.connection.as_mut() {
                conn.send(&command);
                if conn.is_disconnected() {
                    inner.connection = None;
                    inner.status = BridgeStatus::Disconnected;
                    became_disconnected = true;
                    false
                } else {
                    true
                }
            } else {
                false
            }
        };
        if became_disconnected {
            self.detach_sources();
            self.notify_status(BridgeStatus::Disconnected);
        }
        sent
    }

    /// Requests a fresh monitor and hardware capability snapshot.
    pub fn request_monitors(&self) -> bool {
        self.send(Command::RequestMonitors)
    }

    /// Sends `Command::ApplyMonitor` to apply and persist one output's settings.
    #[allow(clippy::too_many_arguments)]
    pub fn apply_monitor(
        &self,
        name: String,
        enabled: bool,
        width: u32,
        height: u32,
        refresh_mhz: u32,
        scale_milli: u32,
        x: i32,
        y: i32,
    ) -> bool {
        self.send(Command::ApplyMonitor {
            name,
            enabled,
            width,
            height,
            refresh_mhz,
            scale_milli,
            x,
            y,
        })
    }

    /// Requests the current input configuration snapshot.
    pub fn request_input_config(&self) -> bool {
        self.send(Command::RequestInputConfig)
    }

    /// Applies and persists an input configuration record.
    pub fn apply_input_config(&self, record: InputConfigRecord) -> bool {
        if self.send(Command::ApplyInputConfig(record.clone())) {
            self.inner.borrow_mut().input_config = Some(record);
            true
        } else {
            false
        }
    }

    /// Cycles to the next keyboard layout.
    pub fn switch_keyboard_layout(&self) -> bool {
        self.send(Command::SwitchKeyboardLayout)
    }

    /// Registers a callback invoked whenever a monitor or hardware-caps snapshot updates.
    pub fn connect_monitors_changed(&self, watcher: impl Fn() + 'static) {
        self.inner
            .borrow_mut()
            .monitors_watchers
            .push(Rc::new(watcher));
    }

    /// Registers a callback invoked whenever an `InputConfig` arrives.
    pub fn connect_input_changed(&self, watcher: impl Fn() + 'static) {
        self.inner
            .borrow_mut()
            .input_watchers
            .push(Rc::new(watcher));
    }

    /// Registers a callback invoked whenever `KeyboardLayout` updates.
    pub fn connect_layout_changed(&self, watcher: impl Fn() + 'static) {
        self.inner
            .borrow_mut()
            .layout_watchers
            .push(Rc::new(watcher));
    }

    /// Registers a callback invoked whenever the connection status changes.
    pub fn connect_status_changed(&self, watcher: impl Fn(BridgeStatus) + 'static) {
        self.inner
            .borrow_mut()
            .status_watchers
            .push(Rc::new(watcher));
    }

    /// Drains pending IPC commands from the socket and dispatches watchers.
    pub fn drain(&self) {
        let (commands, disconnected) = {
            let mut inner = self.inner.borrow_mut();
            let Some(conn) = inner.connection.as_mut() else {
                return;
            };
            let cmds = conn.poll();
            let disconnected = conn.is_disconnected();
            if disconnected {
                inner.connection = None;
                inner.status = BridgeStatus::Disconnected;
            }
            (cmds, disconnected)
        };

        let mut monitors_updated = false;
        let mut input_updated = false;
        let mut layout_updated = false;

        if !commands.is_empty() {
            let mut inner = self.inner.borrow_mut();
            for command in commands {
                match command {
                    Command::MonitorsBegin => {
                        inner.pending_monitors.clear();
                        inner.monitors_in_flight = true;
                    }
                    Command::Monitor(record) => {
                        if inner.monitors_in_flight {
                            inner.pending_monitors.push(record);
                        }
                    }
                    Command::MonitorsEnd { count } => {
                        let taken = std::mem::take(&mut inner.pending_monitors);
                        inner.monitors_in_flight = false;
                        // Accept the snapshot if framed properly; even if count
                        // differs slightly from a malformed stream, keeping
                        // complete records avoids discarding valid displays.
                        if taken.len() == count || !taken.is_empty() || count == 0 {
                            inner.monitors = taken;
                            monitors_updated = true;
                        }
                    }
                    Command::HardwareCaps(caps) => {
                        inner.hardware_caps = Some(caps);
                        monitors_updated = true;
                    }
                    Command::InputConfig(record) => {
                        inner.input_config = Some(record);
                        input_updated = true;
                    }
                    Command::KeyboardLayout {
                        active,
                        count,
                        code,
                        name,
                    } => {
                        inner.keyboard_layout = Some(KeyboardLayoutState {
                            active,
                            count,
                            code,
                            name,
                        });
                        layout_updated = true;
                    }
                    _ => {}
                }
            }
        }

        if disconnected {
            self.detach_sources();
            self.notify_status(BridgeStatus::Disconnected);
        }
        if monitors_updated {
            let watchers = self.inner.borrow().monitors_watchers.clone();
            for watcher in &watchers {
                watcher();
            }
        }
        if input_updated {
            let watchers = self.inner.borrow().input_watchers.clone();
            for watcher in &watchers {
                watcher();
            }
        }
        if layout_updated {
            let watchers = self.inner.borrow().layout_watchers.clone();
            for watcher in &watchers {
                watcher();
            }
        }
    }

    fn notify_status(&self, status: BridgeStatus) {
        let watchers = self.inner.borrow().status_watchers.clone();
        for watcher in &watchers {
            watcher(status);
        }
    }

    fn detach_sources(&self) {
        let (fd_source, timer_source) = {
            let mut inner = self.inner.borrow_mut();
            (inner.fd_source.take(), inner.timer_source.take())
        };
        if let Some(id) = fd_source {
            id.remove();
        }
        if let Some(id) = timer_source {
            id.remove();
        }
    }

    fn attach_sources(&self) {
        self.detach_sources();

        let cloned_fd = {
            let inner = self.inner.borrow();
            inner
                .connection
                .as_ref()
                .and_then(|conn| conn.try_clone_fd().ok())
        };

        let mut fd_id = None;
        if let Some(fd) = cloned_fd
            && let Ok(socket) = gio::Socket::from_fd(fd)
        {
            use gio::prelude::SocketExtManual;
            let weak = Rc::downgrade(&self.inner);
            let source = socket.create_source(
                glib::IOCondition::IN
                    | glib::IOCondition::HUP
                    | glib::IOCondition::ERR
                    | glib::IOCondition::NVAL,
                gio::Cancellable::NONE,
                Some("delima-settings-ipc"),
                glib::Priority::DEFAULT,
                move |_, cond| {
                    let Some(inner) = weak.upgrade() else {
                        return glib::ControlFlow::Break;
                    };
                    let bridge = Self { inner };
                    bridge.drain();
                    if !bridge.is_live()
                        || cond.intersects(
                            glib::IOCondition::HUP
                                | glib::IOCondition::ERR
                                | glib::IOCondition::NVAL,
                        )
                    {
                        if let Ok(mut inner) = bridge.inner.try_borrow_mut() {
                            inner.fd_source = None;
                        }
                        glib::ControlFlow::Break
                    } else {
                        glib::ControlFlow::Continue
                    }
                },
            );
            fd_id = Some(source.attach(None));
        }

        // Gentle safety timer to catch any buffered socket frames or peer disconnects.
        let weak = Rc::downgrade(&self.inner);
        let timer_id = glib::timeout_add_local(SAFETY_POLL_INTERVAL, move || {
            let Some(inner) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            let bridge = Self { inner };
            bridge.drain();
            if bridge.is_live() {
                glib::ControlFlow::Continue
            } else {
                if let Ok(mut inner) = bridge.inner.try_borrow_mut() {
                    inner.timer_source = None;
                }
                glib::ControlFlow::Break
            }
        });

        let mut inner = self.inner.borrow_mut();
        inner.fd_source = fd_id;
        inner.timer_source = Some(timer_id);
    }
}

/// Resolves the compositor IPC socket path from `$DELIMA_SHELL_SOCK`,
/// `$XDG_RUNTIME_DIR/delima-shell.sock`, or [`delima_ipc::default_socket_path`].
#[must_use]
pub fn socket_path() -> PathBuf {
    resolve_socket_path(
        std::env::var_os("DELIMA_SHELL_SOCK"),
        std::env::var_os("XDG_RUNTIME_DIR"),
    )
}

/// Pure helper for [`socket_path`].
#[must_use]
pub fn resolve_socket_path(
    delima_shell_sock: Option<OsString>,
    xdg_runtime_dir: Option<OsString>,
) -> PathBuf {
    if let Some(sock) = delima_shell_sock.filter(|value| !value.is_empty()) {
        return PathBuf::from(sock);
    }
    if let Some(runtime_dir) = xdg_runtime_dir.filter(|value| !value.is_empty()) {
        return PathBuf::from(runtime_dir).join("delima-shell.sock");
    }
    delima_ipc::default_socket_path()
}

/// Sample read-only monitors & hardware capabilities shown when mocked or disconnected.
#[must_use]
pub fn fallback_monitors(mocked: bool) -> (Vec<MonitorRecord>, HardwareCapsRecord) {
    let monitors = vec![MonitorRecord {
        connector: "eDP-1".into(),
        make_model: if mocked {
            "DELIMA Sample Panel (Mocked)".into()
        } else {
            "DELIMA Local Fallback".into()
        },
        enabled: true,
        width: 1920,
        height: 1080,
        refresh_mhz: 60_000,
        scale_milli: 1000,
        x: 0,
        y: 0,
        physical_mm: (344, 194),
        modes: vec![
            MonitorMode {
                width: 1920,
                height: 1080,
                refresh_mhz: 60_000,
                preferred: true,
            },
            MonitorMode {
                width: 1600,
                height: 900,
                refresh_mhz: 60_000,
                preferred: false,
            },
            MonitorMode {
                width: 1280,
                height: 720,
                refresh_mhz: 60_000,
                preferred: false,
            },
        ],
    }];
    let caps = HardwareCapsRecord {
        backend: if mocked {
            "mock".into()
        } else {
            "offline".into()
        },
        gpu_node: String::new(),
        render_node: String::new(),
        atomic: false,
        hardware_cursor: false,
        direct_scanout: false,
        dmabuf: false,
        overlay_planes: 0,
        cursor_planes: 0,
        modifiers: 0,
    };
    (monitors, caps)
}

/// Default read-only input configuration used when mocked or before the
/// compositor responds; when not mocked, reads `~/.config/delima/input.conf`
/// if present.
#[must_use]
pub fn fallback_input_config() -> InputConfigRecord {
    let defaults = InputConfigRecord {
        layouts: "us".into(),
        variants: String::new(),
        active_layout: 0,
        compose_key: "none".into(),
        repeat_delay: 200,
        repeat_rate: 25,
        pointer_speed: 0.0,
        touchpad_speed: 0.0,
        natural_scroll: false,
        tap_to_click: true,
        tablet_left_handed: false,
        alt_drag: false,
    };
    if delima_system::mock() {
        return defaults;
    }
    let path = input_conf_path();
    let Ok(text) = std::fs::read_to_string(path) else {
        return defaults;
    };
    parse_input_conf(&text, defaults)
}

fn input_conf_path() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|value| !value.is_empty())
                .map(|home| PathBuf::from(home).join(".config"))
        })
        .unwrap_or_else(|| PathBuf::from(".config"));
    base.join("delima").join("input.conf")
}

/// Parses `~/.config/delima/input.conf` lines into an [`InputConfigRecord`].
#[must_use]
pub fn parse_input_conf(text: &str, mut out: InputConfigRecord) -> InputConfigRecord {
    let parse_bool = |value: &str| match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "on" | "yes" => Some(true),
        "0" | "false" | "off" | "no" => Some(false),
        _ => None,
    };
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim();
        match key {
            "layouts" if !value.is_empty() => out.layouts = value.to_string(),
            "variants" => out.variants = value.to_string(),
            "active_layout" => {
                if let Ok(index) = value.parse::<usize>() {
                    out.active_layout = index;
                }
            }
            "compose_key" if !value.is_empty() => out.compose_key = value.to_ascii_lowercase(),
            "repeat_delay" => {
                if let Ok(delay) = value.parse::<u32>() {
                    out.repeat_delay = delay.clamp(1, 5000);
                }
            }
            "repeat_rate" => {
                if let Ok(rate) = value.parse::<u32>() {
                    out.repeat_rate = rate.clamp(1, 200);
                }
            }
            "pointer_speed" => {
                if let Ok(speed) = value.parse::<f64>()
                    && speed.is_finite()
                {
                    out.pointer_speed = speed.clamp(-1.0, 1.0);
                }
            }
            "touchpad_speed" => {
                if let Ok(speed) = value.parse::<f64>()
                    && speed.is_finite()
                {
                    out.touchpad_speed = speed.clamp(-1.0, 1.0);
                }
            }
            "natural_scroll" => {
                if let Some(flag) = parse_bool(value) {
                    out.natural_scroll = flag;
                }
            }
            "tap_to_click" => {
                if let Some(flag) = parse_bool(value) {
                    out.tap_to_click = flag;
                }
            }
            "tablet_left_handed" => {
                if let Some(flag) = parse_bool(value) {
                    out.tablet_left_handed = flag;
                }
            }
            "alt_drag" => {
                if let Some(flag) = parse_bool(value) {
                    out.alt_drag = flag;
                }
            }
            _ => {}
        }
    }
    let count = out
        .layouts
        .split(',')
        .filter(|entry| !entry.trim().is_empty())
        .count()
        .max(1);
    if out.active_layout >= count {
        out.active_layout = 0;
    }
    out
}

/// Checks whether a path is safe to clean up (used only in tests).
#[allow(dead_code)]
fn _is_socket_present(path: &Path) -> bool {
    path.exists()
}

#[cfg(test)]
mod tests {
    use super::*;
    use delima_ipc::Server;
    use std::cell::Cell;
    use std::time::Instant;

    fn temp_socket_path(name: &str) -> PathBuf {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default();
        std::env::temp_dir().join(format!(
            "delima-settings-ipc-{name}-{}-{unique}.sock",
            std::process::id()
        ))
    }

    #[test]
    fn socket_path_prefers_delima_shell_sock_then_xdg_runtime_dir() {
        assert_eq!(
            resolve_socket_path(
                Some(OsString::from("/tmp/custom-delima.sock")),
                Some(OsString::from("/run/user/1000")),
            ),
            PathBuf::from("/tmp/custom-delima.sock")
        );
        assert_eq!(
            resolve_socket_path(
                Some(OsString::from("")),
                Some(OsString::from("/run/user/42"))
            ),
            PathBuf::from("/run/user/42/delima-shell.sock")
        );
        assert_eq!(
            resolve_socket_path(None, None),
            delima_ipc::default_socket_path()
        );
    }

    #[test]
    fn missing_socket_connects_cleanly_offline_without_hanging() {
        let path = temp_socket_path("missing");
        let bridge = CompositorBridge::connect_to(path);
        assert_eq!(bridge.status(), BridgeStatus::Disconnected);
        assert!(!bridge.is_live());
        assert!(!bridge.request_monitors());
        assert!(!bridge.request_input_config());
        assert!(!bridge.switch_keyboard_layout());
    }

    #[test]
    fn parse_input_conf_reads_all_keys_and_clamps_ranges() {
        let base = fallback_input_config();
        let parsed = parse_input_conf(
            "# comment\nlayouts = us,de\nvariants = ,nodeadkeys\nactive_layout = 1\n\
             compose_key = RAlt\nrepeat_delay = 300\nrepeat_rate = 40\n\
             pointer_speed = 0.5\ntouchpad_speed = -2.0\nnatural_scroll = true\n\
             tap_to_click = false\ntablet_left_handed = on\n",
            base,
        );
        assert_eq!(parsed.layouts, "us,de");
        assert_eq!(parsed.variants, ",nodeadkeys");
        assert_eq!(parsed.active_layout, 1);
        assert_eq!(parsed.compose_key, "ralt");
        assert_eq!(parsed.repeat_delay, 300);
        assert_eq!(parsed.repeat_rate, 40);
        assert!((parsed.pointer_speed - 0.5).abs() < f64::EPSILON);
        assert!((parsed.touchpad_speed - (-1.0)).abs() < f64::EPSILON);
        assert!(parsed.natural_scroll);
        assert!(!parsed.tap_to_click);
        assert!(parsed.tablet_left_handed);
    }

    #[test]
    fn bridge_round_trips_monitors_and_input_with_server() {
        let path = temp_socket_path("roundtrip");
        let server = Server::bind(&path).expect("bind server");
        let bridge = CompositorBridge::connect_to(path.clone());
        assert!(bridge.is_live());

        let mon_hits = Rc::new(Cell::new(0usize));
        let input_hits = Rc::new(Cell::new(0usize));
        let mon_clone = mon_hits.clone();
        let input_clone = input_hits.clone();
        bridge.connect_monitors_changed(move || mon_clone.set(mon_clone.get() + 1));
        bridge.connect_input_changed(move || input_clone.set(input_clone.get() + 1));

        assert!(bridge.request_monitors());
        assert!(bridge.request_input_config());

        let deadline = Instant::now() + Duration::from_secs(1);
        let mut client = loop {
            let mut accepted = server.accept();
            if let Some(c) = accepted.pop() {
                break c;
            }
            assert!(Instant::now() < deadline, "server did not accept client");
            std::thread::sleep(Duration::from_millis(5));
        };

        let mut received = Vec::new();
        while received.len() < 2 && Instant::now() < deadline {
            received.extend(client.poll());
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            received,
            vec![Command::RequestMonitors, Command::RequestInputConfig]
        );

        let (monitors, caps) = fallback_monitors(false);
        client.send(&Command::MonitorsBegin);
        for mon in &monitors {
            client.send(&Command::Monitor(mon.clone()));
        }
        client.send(&Command::MonitorsEnd {
            count: monitors.len(),
        });
        client.send(&Command::HardwareCaps(caps.clone()));

        let mut input = fallback_input_config();
        input.layouts = "us,id".into();
        input.natural_scroll = true;
        client.send(&Command::InputConfig(input.clone()));

        let drain_deadline = Instant::now() + Duration::from_secs(1);
        while (mon_hits.get() < 2 || input_hits.get() < 1) && Instant::now() < drain_deadline {
            bridge.drain();
            std::thread::sleep(Duration::from_millis(5));
        }

        assert_eq!(bridge.monitors(), monitors);
        assert_eq!(bridge.hardware_caps(), Some(caps));
        assert_eq!(bridge.input_config(), Some(input));

        drop(server);
        let _ = std::fs::remove_file(path);
    }
}
