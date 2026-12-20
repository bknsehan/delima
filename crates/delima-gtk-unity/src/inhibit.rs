//! `org.freedesktop.impl.portal.Inhibit` backend.
//!
//! Tracks active session inhibitors (`Inhibit` + `Request.Close`), monitoring
//! sessions (`CreateMonitor` + `Session.Close`), and session-state transitions
//! in memory. `StateChanged` is broadcast to every active monitoring session
//! when the state changes, and `QueryEndResponse` records that the client saw
//! the `Query End` query.
//!
//! DELIMA's compositor and shell currently have no idle-inhibit IPC, so the
//! backend owns the authoritative in-memory state and exposes
//! [`InhibitService::set_session_state`] for a session coordinator to drive
//! transitions without panicking.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use gtk::gio;
use gtk::glib;
use gtk::glib::prelude::ToVariant;

use crate::portal::OBJECT_PATH as PORTAL_OBJECT_PATH;

/// Backend interface implemented here.
pub const INTERFACE: &str = "org.freedesktop.impl.portal.Inhibit";
/// Request interface exported for each `Inhibit` call.
pub const REQUEST_INTERFACE: &str = "org.freedesktop.impl.portal.Request";
/// Session interface exported for each `CreateMonitor` call.
pub const SESSION_INTERFACE: &str = "org.freedesktop.impl.portal.Session";
/// Response code: monitor created.
pub const RESPONSE_SUCCESS: u32 = 0;
/// Response code: cancelled.
pub const RESPONSE_CANCELLED: u32 = 1;
/// Response code: could not create monitor.
pub const RESPONSE_ERROR: u32 = 2;

/// Flags: logout is inhibited.
pub const INHIBIT_LOGOUT: u32 = 1;
/// Flags: user switching is inhibited.
pub const INHIBIT_USER_SWITCH: u32 = 2;
/// Flags: suspend is inhibited.
pub const INHIBIT_SUSPEND: u32 = 4;
/// Flags: idle is inhibited.
pub const INHIBIT_IDLE: u32 = 8;

/// Introspection data for `org.freedesktop.impl.portal.Inhibit`.
pub const XML: &str = r#"<node>
  <interface name="org.freedesktop.impl.portal.Inhibit">
    <method name="Inhibit">
      <arg type="o" name="handle" direction="in"/>
      <arg type="s" name="app_id" direction="in"/>
      <arg type="s" name="window" direction="in"/>
      <arg type="u" name="flags" direction="in"/>
      <arg type="a{sv}" name="options" direction="in"/>
    </method>
    <method name="CreateMonitor">
      <arg type="o" name="handle" direction="in"/>
      <arg type="o" name="session_handle" direction="in"/>
      <arg type="s" name="app_id" direction="in"/>
      <arg type="s" name="window" direction="in"/>
      <arg type="u" name="response" direction="out"/>
    </method>
    <signal name="StateChanged">
      <arg type="o" name="session_handle" direction="out"/>
      <arg type="a{sv}" name="state" direction="out"/>
    </signal>
    <method name="QueryEndResponse">
      <arg type="o" name="session_handle" direction="in"/>
    </method>
  </interface>
</node>"#;

/// Introspection data for `org.freedesktop.impl.portal.Request`.
pub const REQUEST_XML: &str = r#"<node>
  <interface name="org.freedesktop.impl.portal.Request">
    <method name="Close"/>
  </interface>
</node>"#;

/// Introspection data for `org.freedesktop.impl.portal.Session`.
pub const SESSION_XML: &str = r#"<node>
  <interface name="org.freedesktop.impl.portal.Session">
    <method name="Close"/>
    <signal name="Closed"/>
    <property name="version" type="u" access="read"/>
  </interface>
</node>"#;

/// Session state carried by `StateChanged` (`session-state`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SessionState {
    /// `1`: session is running.
    #[default]
    Running,
    /// `2`: the session is asking clients whether it may end.
    QueryEnd,
    /// `3`: the session is ending.
    Ending,
}

impl SessionState {
    /// Portal numeric value.
    #[must_use]
    pub fn as_u32(self) -> u32 {
        match self {
            Self::Running => 1,
            Self::QueryEnd => 2,
            Self::Ending => 3,
        }
    }

    /// Parses a portal numeric value.
    #[must_use]
    pub fn from_u32(value: u32) -> Option<Self> {
        match value {
            1 => Some(Self::Running),
            2 => Some(Self::QueryEnd),
            3 => Some(Self::Ending),
            _ => None,
        }
    }

    /// Human-readable label.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::QueryEnd => "query-end",
            Self::Ending => "ending",
        }
    }
}

/// One active inhibitor.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Inhibitor {
    /// Requesting application id.
    pub app_id: String,
    /// Parent window identifier.
    pub window: String,
    /// Bitmask of [`INHIBIT_LOGOUT`] etc.
    pub flags: u32,
    /// User-visible reason, when supplied.
    pub reason: Option<String>,
}

/// One active monitor session.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MonitorInfo {
    /// Requesting application id.
    pub app_id: String,
    /// Parent window identifier.
    pub window: String,
    /// Whether the client acknowledged a `Query End` state.
    pub query_end_acknowledged: bool,
}

/// Builds the `StateChanged` state vardict.
#[must_use]
pub fn state_dict(state: SessionState, screensaver_active: bool) -> HashMap<String, glib::Variant> {
    let mut dict = HashMap::new();
    dict.insert("session-state".to_string(), state.as_u32().to_variant());
    dict.insert(
        "screensaver-active".to_string(),
        screensaver_active.to_variant(),
    );
    dict
}

struct ActiveInhibitor {
    info: Inhibitor,
    registration: gio::RegistrationId,
}

struct ActiveMonitor {
    info: MonitorInfo,
    registration: gio::RegistrationId,
}

struct Inner {
    inhibitors: HashMap<String, ActiveInhibitor>,
    monitors: HashMap<String, ActiveMonitor>,
    session_state: SessionState,
    screensaver_active: bool,
}

#[derive(Clone)]
struct Shared {
    inner: Rc<RefCell<Inner>>,
    connection: gio::DBusConnection,
    request_interface: gio::DBusInterfaceInfo,
    session_interface: gio::DBusInterfaceInfo,
}

/// The exported `org.freedesktop.impl.portal.Inhibit` object.
pub struct InhibitService {
    connection: gio::DBusConnection,
    shared: Shared,
    _node: gio::DBusNodeInfo,
    _request_node: gio::DBusNodeInfo,
    _session_node: gio::DBusNodeInfo,
    registration: Option<gio::RegistrationId>,
}

impl InhibitService {
    /// Registers the Inhibit interface on `connection`.
    pub fn register(connection: &gio::DBusConnection) -> Result<Self, glib::Error> {
        let node = gio::DBusNodeInfo::for_xml(XML)?;
        let interface = node
            .lookup_interface(INTERFACE)
            .expect("Inhibit XML declares its own interface");
        let request_node = gio::DBusNodeInfo::for_xml(REQUEST_XML)?;
        let request_interface = request_node
            .lookup_interface(REQUEST_INTERFACE)
            .expect("Request XML declares its own interface");
        let session_node = gio::DBusNodeInfo::for_xml(SESSION_XML)?;
        let session_interface = session_node
            .lookup_interface(SESSION_INTERFACE)
            .expect("Session XML declares its own interface");
        let shared = Shared {
            inner: Rc::new(RefCell::new(Inner {
                inhibitors: HashMap::new(),
                monitors: HashMap::new(),
                session_state: SessionState::Running,
                screensaver_active: false,
            })),
            connection: connection.clone(),
            request_interface,
            session_interface,
        };
        let callback = shared.clone();
        let registration = connection
            .register_object(PORTAL_OBJECT_PATH, &interface)
            .method_call(
                move |_connection, _sender, _path, _interface, method, parameters, invocation| {
                    callback.dispatch(method, parameters, invocation);
                },
            )
            .build()?;
        Ok(Self {
            connection: connection.clone(),
            shared,
            _node: node,
            _request_node: request_node,
            _session_node: session_node,
            registration: Some(registration),
        })
    }

    /// Number of active inhibitors (for tests and diagnostics).
    #[must_use]
    pub fn inhibitor_count(&self) -> usize {
        self.shared.inner.borrow().inhibitors.len()
    }

    /// Number of active monitoring sessions (for tests and diagnostics).
    #[must_use]
    pub fn monitor_count(&self) -> usize {
        self.shared.inner.borrow().monitors.len()
    }

    /// Bitwise OR of every active inhibitor's flags.
    #[must_use]
    pub fn inhibited_flags(&self) -> u32 {
        self.shared
            .inner
            .borrow()
            .inhibitors
            .values()
            .fold(0u32, |flags, inhibitor| flags | inhibitor.info.flags)
    }

    /// Returns the inhibitor recorded for `handle`.
    #[must_use]
    pub fn inhibitor(&self, handle: &str) -> Option<Inhibitor> {
        self.shared
            .inner
            .borrow()
            .inhibitors
            .get(handle)
            .map(|active| active.info.clone())
    }

    /// Returns monitor metadata for `session_handle`.
    #[must_use]
    pub fn monitor(&self, session_handle: &str) -> Option<MonitorInfo> {
        self.shared
            .inner
            .borrow()
            .monitors
            .get(session_handle)
            .map(|active| active.info.clone())
    }

    /// Current session state.
    #[must_use]
    pub fn session_state(&self) -> SessionState {
        self.shared.inner.borrow().session_state
    }

    /// Whether the screensaver is currently marked active.
    #[must_use]
    pub fn screensaver_active(&self) -> bool {
        self.shared.inner.borrow().screensaver_active
    }

    /// Whether `session_handle` acknowledged a `Query End` state.
    #[must_use]
    pub fn query_end_acknowledged(&self, session_handle: &str) -> bool {
        self.shared
            .inner
            .borrow()
            .monitors
            .get(session_handle)
            .is_some_and(|monitor| monitor.info.query_end_acknowledged)
    }

    /// Updates the session state and emits `StateChanged` to every monitor.
    ///
    /// Returns `true` when the state changed.
    pub fn set_session_state(&self, state: SessionState) -> bool {
        let changed = {
            let mut inner = self.shared.inner.borrow_mut();
            let changed = inner.session_state != state;
            inner.session_state = state;
            changed
        };
        if changed {
            self.shared.emit_state_changed();
        }
        changed
    }

    /// Marks the screensaver active/inactive and emits `StateChanged` when it
    /// changes.
    pub fn set_screensaver_active(&self, active: bool) -> bool {
        let changed = {
            let mut inner = self.shared.inner.borrow_mut();
            let changed = inner.screensaver_active != active;
            inner.screensaver_active = active;
            changed
        };
        if changed {
            self.shared.emit_state_changed();
        }
        changed
    }

    /// Marks the current session as querying clients before ending.
    pub fn request_query_end(&self) -> bool {
        self.set_session_state(SessionState::QueryEnd)
    }

    /// Drop every inhibitor and monitor object and unregister them.
    pub fn shutdown(&self) {
        self.shared.shutdown_all();
    }
}

impl Drop for InhibitService {
    fn drop(&mut self) {
        self.shared.shutdown_all();
        if let Some(registration) = self.registration.take() {
            let _ = self.connection.unregister_object(registration);
        }
    }
}

impl Shared {
    fn dispatch(
        &self,
        method: &str,
        parameters: glib::Variant,
        invocation: gio::DBusMethodInvocation,
    ) {
        match method {
            "Inhibit" => self.inhibit(&parameters, invocation),
            "CreateMonitor" => self.create_monitor(&parameters, invocation),
            "QueryEndResponse" => self.query_end_response(&parameters, invocation),
            other => invocation.return_dbus_error(
                "org.freedesktop.DBus.Error.UnknownMethod",
                &format!("{other} is not implemented"),
            ),
        }
    }

    fn inhibit(&self, parameters: &glib::Variant, invocation: gio::DBusMethodInvocation) {
        let handle = parameters
            .child_value(0)
            .get::<String>()
            .unwrap_or_default();
        let app_id = parameters
            .child_value(1)
            .get::<String>()
            .unwrap_or_default();
        let window = parameters
            .child_value(2)
            .get::<String>()
            .unwrap_or_default();
        let flags = parameters.child_value(3).get::<u32>().unwrap_or_default();
        let options = parameters
            .child_value(4)
            .get::<HashMap<String, glib::Variant>>()
            .unwrap_or_default();
        if !glib::Variant::is_object_path(&handle)
            || self.inner.borrow().inhibitors.contains_key(&handle)
            || self.inner.borrow().monitors.contains_key(&handle)
        {
            invocation.return_dbus_error(
                "org.freedesktop.portal.Error.Failed",
                "invalid or duplicate inhibitor handle",
            );
            return;
        }
        let registration = match self.register_request_object(&handle) {
            Ok(registration) => registration,
            Err(error) => {
                invocation.return_dbus_error(
                    "org.freedesktop.portal.Error.Failed",
                    &format!("could not export request: {error}"),
                );
                return;
            }
        };
        let reason = options
            .get("reason")
            .and_then(|value| value.get::<String>())
            .filter(|reason| !reason.is_empty());
        self.inner.borrow_mut().inhibitors.insert(
            handle,
            ActiveInhibitor {
                info: Inhibitor {
                    app_id,
                    window,
                    flags,
                    reason,
                },
                registration,
            },
        );
        invocation.return_value(None);
    }

    fn create_monitor(&self, parameters: &glib::Variant, invocation: gio::DBusMethodInvocation) {
        let handle = parameters
            .child_value(0)
            .get::<String>()
            .unwrap_or_default();
        let session_handle = parameters
            .child_value(1)
            .get::<String>()
            .unwrap_or_default();
        let app_id = parameters
            .child_value(2)
            .get::<String>()
            .unwrap_or_default();
        let window = parameters
            .child_value(3)
            .get::<String>()
            .unwrap_or_default();
        if !glib::Variant::is_object_path(&handle)
            || !glib::Variant::is_object_path(&session_handle)
        {
            invocation.return_value(Some(&(RESPONSE_ERROR,).to_variant()));
            return;
        }
        {
            let inner = self.inner.borrow();
            if inner.monitors.contains_key(&session_handle)
                || inner.inhibitors.contains_key(&session_handle)
            {
                drop(inner);
                invocation.return_value(Some(&(RESPONSE_ERROR,).to_variant()));
                return;
            }
        }
        let registration = match self.register_session_object(&session_handle) {
            Ok(registration) => registration,
            Err(error) => {
                eprintln!("xdg-desktop-portal-delima: could not export inhibit session: {error}");
                invocation.return_value(Some(&(RESPONSE_ERROR,).to_variant()));
                return;
            }
        };
        self.inner.borrow_mut().monitors.insert(
            session_handle,
            ActiveMonitor {
                info: MonitorInfo {
                    app_id,
                    window,
                    query_end_acknowledged: false,
                },
                registration,
            },
        );
        invocation.return_value(Some(&(RESPONSE_SUCCESS,).to_variant()));
    }

    fn query_end_response(
        &self,
        parameters: &glib::Variant,
        invocation: gio::DBusMethodInvocation,
    ) {
        let session_handle = parameters
            .child_value(0)
            .get::<String>()
            .unwrap_or_default();
        if let Some(monitor) = self.inner.borrow_mut().monitors.get_mut(&session_handle) {
            monitor.info.query_end_acknowledged = true;
        }
        invocation.return_value(None);
    }

    fn register_request_object(
        &self,
        request_path: &str,
    ) -> Result<gio::RegistrationId, glib::Error> {
        let callback = self.clone();
        let path = request_path.to_string();
        self.connection
            .register_object(request_path, &self.request_interface)
            .method_call(
                move |_connection, _sender, _path, _interface, method, _parameters, invocation| {
                    match method {
                        "Close" => {
                            invocation.return_value(None);
                            callback.close_inhibitor(&path);
                        }
                        other => invocation.return_dbus_error(
                            "org.freedesktop.DBus.Error.UnknownMethod",
                            &format!("{other} is not implemented"),
                        ),
                    }
                },
            )
            .build()
    }

    fn register_session_object(
        &self,
        session_path: &str,
    ) -> Result<gio::RegistrationId, glib::Error> {
        let callback = self.clone();
        let path = session_path.to_string();
        self.connection
            .register_object(session_path, &self.session_interface)
            .method_call(
                move |_connection, _sender, _path, _interface, method, _parameters, invocation| {
                    match method {
                        "Close" => {
                            invocation.return_value(None);
                            callback.close_monitor(&path);
                        }
                        other => invocation.return_dbus_error(
                            "org.freedesktop.DBus.Error.UnknownMethod",
                            &format!("{other} is not implemented"),
                        ),
                    }
                },
            )
            .property(|_connection, _sender, _path, _interface, name| match name {
                "version" => 1u32.to_variant(),
                _ => 0u32.to_variant(),
            })
            .build()
    }

    fn close_inhibitor(&self, request_path: &str) {
        let active = {
            let mut inner = self.inner.borrow_mut();
            inner.inhibitors.remove(request_path)
        };
        if let Some(active) = active {
            let _ = self.connection.unregister_object(active.registration);
        }
    }

    fn close_monitor(&self, session_path: &str) {
        let active = {
            let mut inner = self.inner.borrow_mut();
            inner.monitors.remove(session_path)
        };
        let Some(active) = active else {
            return;
        };
        let _ = self
            .connection
            .emit_signal(None, session_path, SESSION_INTERFACE, "Closed", None);
        let _ = self.connection.unregister_object(active.registration);
    }

    fn emit_state_changed(&self) {
        let (state, screensaver_active, monitors) = {
            let inner = self.inner.borrow();
            let monitors = inner.monitors.keys().cloned().collect::<Vec<_>>();
            (inner.session_state, inner.screensaver_active, monitors)
        };
        let dict = state_dict(state, screensaver_active);
        for session_handle in monitors {
            let Ok(path) = glib::variant::ObjectPath::try_from(session_handle.as_str()) else {
                continue;
            };
            let parameters = (path, dict.clone()).to_variant();
            if let Err(error) = self.connection.emit_signal(
                None,
                PORTAL_OBJECT_PATH,
                INTERFACE,
                "StateChanged",
                Some(&parameters),
            ) {
                eprintln!(
                    "xdg-desktop-portal-delima: could not emit Inhibit.StateChanged: {error}"
                );
            }
        }
    }

    fn shutdown_all(&self) {
        let (inhibitors, monitors) = {
            let mut inner = self.inner.borrow_mut();
            (
                std::mem::take(&mut inner.inhibitors),
                std::mem::take(&mut inner.monitors),
            )
        };
        for (_, active) in inhibitors {
            let _ = self.connection.unregister_object(active.registration);
        }
        for (path, active) in monitors {
            let _ =
                self.connection
                    .emit_signal(None, path.as_str(), SESSION_INTERFACE, "Closed", None);
            let _ = self.connection.unregister_object(active.registration);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_state_numbers_match_the_spec() {
        assert_eq!(SessionState::Running.as_u32(), 1);
        assert_eq!(SessionState::QueryEnd.as_u32(), 2);
        assert_eq!(SessionState::Ending.as_u32(), 3);
        assert_eq!(SessionState::from_u32(1), Some(SessionState::Running));
        assert_eq!(SessionState::from_u32(2), Some(SessionState::QueryEnd));
        assert_eq!(SessionState::from_u32(3), Some(SessionState::Ending));
        assert_eq!(SessionState::from_u32(0), None);
        assert_eq!(SessionState::from_u32(4), None);
        assert_eq!(SessionState::QueryEnd.label(), "query-end");
    }

    #[test]
    fn inhibit_flag_constants_are_distinct_bits() {
        assert_eq!(INHIBIT_LOGOUT, 1);
        assert_eq!(INHIBIT_USER_SWITCH, 2);
        assert_eq!(INHIBIT_SUSPEND, 4);
        assert_eq!(INHIBIT_IDLE, 8);
        let combined = INHIBIT_LOGOUT | INHIBIT_SUSPEND;
        assert_eq!(combined, 5);
    }

    #[test]
    fn state_dict_matches_the_portal_shape() {
        let dict = state_dict(SessionState::QueryEnd, true);
        let variant = dict.to_variant();
        assert_eq!(variant.type_().as_str(), "a{sv}");
        assert_eq!(
            dict.get("session-state")
                .and_then(|value| value.get::<u32>()),
            Some(2)
        );
        assert_eq!(
            dict.get("screensaver-active")
                .and_then(|value| value.get::<bool>()),
            Some(true)
        );
    }
}
