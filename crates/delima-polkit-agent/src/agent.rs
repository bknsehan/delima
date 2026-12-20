//! D-Bus agent, request parsing and dialog/helper orchestration.

use std::cell::RefCell;
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::mpsc::{self, TryRecvError};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use gtk::gio;
use gtk::glib;
use gtk::glib::prelude::ToVariant;

use crate::flow::{AuthFlow, AuthOutcome, FlowAction};
use crate::helper::{ERROR_CANCELLED, ERROR_FAILED, HelperEvent, HelperSession};
use crate::ui::{AuthDialog, DialogEvent, DialogRequest, IdentityOption};

/// Object path the agent exports on the system bus.
pub const AGENT_OBJECT_PATH: &str = "/org/delima/PolicyKit1/AuthenticationAgent";
/// Interface polkitd calls for authentication.
pub const AGENT_INTERFACE: &str = "org.freedesktop.PolicyKit1.AuthenticationAgent";
/// PolicyKit authority bus name.
pub const AUTHORITY_BUS_NAME: &str = "org.freedesktop.PolicyKit1";
/// PolicyKit authority object path.
pub const AUTHORITY_OBJECT_PATH: &str = "/org/freedesktop/PolicyKit1/Authority";
/// PolicyKit authority interface.
pub const AUTHORITY_INTERFACE: &str = "org.freedesktop.PolicyKit1.Authority";
/// logind bus name.
pub const LOGIND_BUS_NAME: &str = "org.freedesktop.login1";
/// logind manager object path.
pub const LOGIND_OBJECT_PATH: &str = "/org/freedesktop/login1";
/// logind manager interface.
pub const LOGIND_MANAGER_INTERFACE: &str = "org.freedesktop.login1.Manager";

const AGENT_XML: &str = r#"<node>
  <interface name="org.freedesktop.PolicyKit1.AuthenticationAgent">
    <method name="BeginAuthentication">
      <arg type="s" name="action_id" direction="in"/>
      <arg type="s" name="message" direction="in"/>
      <arg type="s" name="icon_name" direction="in"/>
      <arg type="a{ss}" name="details" direction="in"/>
      <arg type="s" name="cookie" direction="in"/>
      <arg type="a(sa{sv})" name="identities" direction="in"/>
    </method>
    <method name="CancelAuthentication">
      <arg type="s" name="cookie" direction="in"/>
    </method>
  </interface>
</node>"#;

/// Why the agent could not start.
#[derive(Debug, Eq, PartialEq)]
pub enum StartError {
    /// Another agent (or another copy of this one) already owns the session in
    /// polkitd. Not fatal: the existing agent keeps serving requests.
    AlreadyRegistered,
    /// Any other startup failure.
    Other(String),
}

impl std::fmt::Display for StartError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AlreadyRegistered => formatter
                .write_str("an authentication agent is already registered for this session"),
            Self::Other(message) => formatter.write_str(message),
        }
    }
}

/// One identity decoded from `BeginAuthentication`'s `a(sa{sv})`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RawIdentity {
    /// Identity kind, normally `unix-user`.
    pub kind: String,
    /// `uid` detail for `unix-user`, when present.
    pub uid: Option<u32>,
}

/// Decoded `BeginAuthentication` arguments.
#[derive(Clone, Debug)]
pub struct ParsedBegin {
    /// PolicyKit action id.
    pub action_id: String,
    /// Localized message.
    pub message: String,
    /// Icon name.
    pub icon_name: String,
    /// Details map, sorted by key.
    pub details: Vec<(String, String)>,
    /// Opaque cookie identifying this request.
    pub cookie: String,
    /// Identities offered by polkitd.
    pub identities: Vec<RawIdentity>,
}

/// A passwd entry resolved for an identity.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UserEntry {
    /// Login name handed to the helper.
    pub username: String,
    /// Human name (GECOS first field), falling back to the username.
    pub display_name: String,
    /// Numeric uid.
    pub uid: u32,
}

/// Decodes the `(sssa{ss}sa(sa{sv}))` parameters of `BeginAuthentication`.
pub fn parse_begin(parameters: &glib::Variant) -> Result<ParsedBegin, String> {
    if parameters.n_children() < 6 {
        return Err("BeginAuthentication needs six arguments".to_string());
    }
    let string_arg = |index: usize, name: &str| -> Result<String, String> {
        parameters
            .try_child_value(index)
            .and_then(|value| value.str().map(str::to_string))
            .ok_or_else(|| format!("invalid {name} argument"))
    };
    let action_id = string_arg(0, "action_id")?;
    let message = string_arg(1, "message")?;
    let icon_name = string_arg(2, "icon_name")?;
    let cookie = string_arg(4, "cookie")?;

    let details_variant = parameters
        .try_child_value(3)
        .ok_or_else(|| "missing details argument".to_string())?;
    let details_map = details_variant
        .get::<HashMap<String, String>>()
        .ok_or_else(|| "invalid details map".to_string())?;
    let mut details: Vec<(String, String)> = details_map.into_iter().collect();
    details.sort_by(|left, right| left.0.cmp(&right.0));

    let identities_variant = parameters
        .try_child_value(5)
        .ok_or_else(|| "missing identities argument".to_string())?;
    let mut identities = Vec::with_capacity(identities_variant.n_children());
    for index in 0..identities_variant.n_children() {
        let child = identities_variant.child_value(index);
        if !child.is_container() || child.n_children() < 2 {
            return Err("malformed identity entry".to_string());
        }
        let kind = child
            .child_value(0)
            .str()
            .ok_or_else(|| "identity kind is not a string".to_string())?
            .to_string();
        let details = child.child_value(1);
        let uid = dict_lookup(&details, "uid").and_then(|value| variant_to_u32(&value));
        identities.push(RawIdentity { kind, uid });
    }

    Ok(ParsedBegin {
        action_id,
        message,
        icon_name,
        details,
        cookie,
        identities,
    })
}

fn dict_lookup(dict: &glib::Variant, key: &str) -> Option<glib::Variant> {
    if !dict.is_container() {
        return None;
    }
    for index in 0..dict.n_children() {
        let entry = dict.child_value(index);
        if !entry.is_container() || entry.n_children() < 2 {
            continue;
        }
        if entry.child_value(0).str() == Some(key) {
            let value = entry.child_value(1);
            // `a{sv}` stores boxed variants; unbox when present.
            return Some(value.get::<glib::Variant>().unwrap_or(value));
        }
    }
    None
}

fn variant_to_u32(value: &glib::Variant) -> Option<u32> {
    if let Some(number) = value.get::<u32>() {
        return Some(number);
    }
    if let Some(number) = value.get::<i32>() {
        return u32::try_from(number).ok();
    }
    if let Some(number) = value.get::<u64>() {
        return u32::try_from(number).ok();
    }
    if let Some(number) = value.get::<i64>() {
        return u32::try_from(number).ok();
    }
    value.str().and_then(|text| text.parse().ok())
}

/// Parses an `/etc/passwd` document and returns the entry for `uid`.
pub fn lookup_user_in(passwd: &str, uid: u32) -> Option<UserEntry> {
    for line in passwd.lines() {
        let mut fields = line.splitn(7, ':');
        let username = fields.next().unwrap_or("");
        let _password = fields.next()?;
        let parsed_uid: u32 = fields.next()?.parse().ok()?;
        let _gid = fields.next()?;
        let gecos = fields.next().unwrap_or("");
        if parsed_uid != uid || username.is_empty() {
            continue;
        }
        let full_name = gecos.split(',').next().unwrap_or("").trim();
        let display_name = if full_name.is_empty() {
            username.to_string()
        } else {
            full_name.to_string()
        };
        return Some(UserEntry {
            username: username.to_string(),
            display_name,
            uid,
        });
    }
    None
}

/// Looks up `uid` in the host's `/etc/passwd`.
pub fn lookup_user(uid: u32) -> Option<UserEntry> {
    let passwd = std::fs::read_to_string("/etc/passwd").ok()?;
    lookup_user_in(&passwd, uid)
}

/// Converts raw polkit identities into selectable user identities.
///
/// Non-user identities (`unix-group`, ...) and uids without a passwd entry
/// are skipped because `polkit-agent-helper-1` only authenticates users.
pub fn build_identity_options(
    identities: &[RawIdentity],
    lookup: impl Fn(u32) -> Option<UserEntry>,
) -> Vec<IdentityOption> {
    let mut options = Vec::new();
    for raw in identities {
        if raw.kind != "unix-user" {
            continue;
        }
        let Some(uid) = raw.uid else {
            continue;
        };
        let Some(user) = lookup(uid) else {
            continue;
        };
        let label = if user.display_name == user.username {
            user.username.clone()
        } else {
            format!("{} ({})", user.display_name, user.username)
        };
        options.push(IdentityOption {
            username: user.username,
            label,
        });
    }
    options
}

/// Chooses the initial identity: the current user when offered, else the first.
#[must_use]
pub fn default_identity_index(identities: &[IdentityOption], current_user: Option<&str>) -> usize {
    current_user
        .and_then(|current| {
            identities
                .iter()
                .position(|identity| identity.username == current)
        })
        .unwrap_or(0)
}

/// Current login name from the environment, when available.
#[must_use]
pub fn current_username() -> Option<String> {
    for variable in ["USER", "LOGNAME"] {
        if let Ok(value) = std::env::var(variable) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

/// Locale passed to `RegisterAuthenticationAgent`.
#[must_use]
pub fn locale_from_env() -> String {
    for variable in ["LC_MESSAGES", "LANG"] {
        if let Ok(value) = std::env::var(variable) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    "C".to_string()
}

/// Extracts the session id from a logind session object path.
#[must_use]
pub fn session_id_from_object_path(path: &str) -> Option<String> {
    let id = path.rsplit('/').next()?.trim();
    (!id.is_empty()).then(|| id.to_string())
}

/// Resolves the current logind session id.
///
/// Uses `$XDG_SESSION_ID` first, then `org.freedesktop.login1.Manager`
/// `GetSessionByPID` on the system bus.
pub fn resolve_session_id() -> Option<String> {
    if let Ok(id) = std::env::var("XDG_SESSION_ID") {
        let trimmed = id.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    let connection = gio::bus_get_sync(gio::BusType::System, gio::Cancellable::NONE).ok()?;
    session_id_from_logind(&connection, std::process::id())
}

/// Asks logind which session `pid` belongs to.
pub fn session_id_from_logind(connection: &gio::DBusConnection, pid: u32) -> Option<String> {
    let parameters = (pid,).to_variant();
    let reply = connection
        .call_sync(
            Some(LOGIND_BUS_NAME),
            LOGIND_OBJECT_PATH,
            LOGIND_MANAGER_INTERFACE,
            "GetSessionByPID",
            Some(&parameters),
            None,
            gio::DBusCallFlags::NONE,
            5_000,
            gio::Cancellable::NONE,
        )
        .ok()?;
    let path = reply.try_child_value(0)?.str()?.to_string();
    session_id_from_object_path(&path)
}

/// Builds the `("unix-session", {"session-id": <id>})` subject variant.
#[must_use]
pub fn session_subject(session_id: &str) -> glib::Variant {
    let dict = glib::VariantDict::new(None);
    dict.insert_value("session-id", &session_id.to_variant());
    glib::Variant::tuple_from_iter(["unix-session".to_variant(), dict.end()])
}

/// Parameters for `RegisterAuthenticationAgent`.
#[must_use]
pub fn register_parameters(session_id: &str, locale: &str, object_path: &str) -> glib::Variant {
    glib::Variant::tuple_from_iter([
        session_subject(session_id),
        locale.to_variant(),
        object_path.to_variant(),
    ])
}

/// Parameters for `UnregisterAuthenticationAgent`.
#[must_use]
pub fn unregister_parameters(session_id: &str, object_path: &str) -> glib::Variant {
    glib::Variant::tuple_from_iter([session_subject(session_id), object_path.to_variant()])
}

fn register_with_authority(
    connection: &gio::DBusConnection,
    session_id: &str,
    locale: &str,
) -> Result<(), glib::Error> {
    let parameters = register_parameters(session_id, locale, AGENT_OBJECT_PATH);
    connection
        .call_sync(
            Some(AUTHORITY_BUS_NAME),
            AUTHORITY_OBJECT_PATH,
            AUTHORITY_INTERFACE,
            "RegisterAuthenticationAgent",
            Some(&parameters),
            None,
            gio::DBusCallFlags::NONE,
            5_000,
            gio::Cancellable::NONE,
        )
        .map(|_| ())
}

fn is_already_registered(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("already exists") || lower.contains("already registered")
}

/// Future+completion pair used to hold a `BeginAuthentication` reply until the
/// helper or the user finishes the request.
#[derive(Default)]
struct WaiterState {
    outcome: Option<AuthOutcome>,
    waker: Option<Waker>,
}

pub(crate) struct AuthWaiter(Rc<RefCell<WaiterState>>);
pub(crate) struct AuthFuture(Rc<RefCell<WaiterState>>);

impl AuthWaiter {
    fn new() -> (Self, AuthFuture) {
        let state = Rc::new(RefCell::new(WaiterState::default()));
        (Self(Rc::clone(&state)), AuthFuture(state))
    }

    fn complete(&self, outcome: AuthOutcome) {
        let waker = {
            let mut state = self.0.borrow_mut();
            if state.outcome.is_some() {
                return;
            }
            state.outcome = Some(outcome);
            state.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

impl Future for AuthFuture {
    type Output = AuthOutcome;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let mut state = self.0.borrow_mut();
        if let Some(outcome) = state.outcome.take() {
            Poll::Ready(outcome)
        } else {
            state.waker = Some(context.waker().clone());
            Poll::Pending
        }
    }
}

struct PendingAuth {
    cookie: String,
    flow: AuthFlow,
    generation: u64,
    session: Option<HelperSession>,
    dialog: Option<AuthDialog>,
    waiter: AuthWaiter,
}

struct AgentInner {
    connection: gio::DBusConnection,
    session_id: String,
    object_path: &'static str,
    registered: bool,
    pending: Option<PendingAuth>,
    generation: u64,
}

/// The registered PolicyKit authentication agent.
pub struct Agent {
    inner: Rc<RefCell<AgentInner>>,
    _node: gio::DBusNodeInfo,
    _registration: gio::RegistrationId,
}

impl Agent {
    /// Exports the agent interface and registers it for `session_id` on the
    /// system bus.
    pub fn start(session_id: String, locale: String) -> Result<Rc<Self>, StartError> {
        let connection = gio::bus_get_sync(gio::BusType::System, gio::Cancellable::NONE)
            .map_err(|error| StartError::Other(format!("cannot connect to system bus: {error}")))?;
        let node = gio::DBusNodeInfo::for_xml(AGENT_XML).map_err(|error| {
            StartError::Other(format!("invalid agent introspection XML: {error}"))
        })?;
        let interface = node
            .lookup_interface(AGENT_INTERFACE)
            .ok_or_else(|| StartError::Other("agent interface missing from XML".to_string()))?;

        let inner = Rc::new(RefCell::new(AgentInner {
            connection: connection.clone(),
            session_id: session_id.clone(),
            object_path: AGENT_OBJECT_PATH,
            registered: false,
            pending: None,
            generation: 0,
        }));

        let weak = Rc::downgrade(&inner);
        let registration = connection
            .register_object(AGENT_OBJECT_PATH, &interface)
            .method_call(
                move |_connection, _sender, _path, _interface, method, parameters, invocation| {
                    let Some(inner) = weak.upgrade() else {
                        invocation.return_dbus_error(
                            "org.freedesktop.DBus.Error.Failed",
                            "agent is shutting down",
                        );
                        return;
                    };
                    match method {
                        "BeginAuthentication" => handle_begin(&inner, parameters, invocation),
                        "CancelAuthentication" => handle_cancel(&inner, &parameters, invocation),
                        _ => invocation.return_dbus_error(
                            "org.freedesktop.DBus.Error.UnknownMethod",
                            "unknown method",
                        ),
                    }
                },
            )
            .build()
            .map_err(|error| {
                StartError::Other(format!("cannot export authentication agent: {error}"))
            })?;

        if let Err(error) = register_with_authority(&connection, &session_id, &locale) {
            let message = error.to_string();
            if is_already_registered(&message) {
                return Err(StartError::AlreadyRegistered);
            }
            return Err(StartError::Other(format!(
                "RegisterAuthenticationAgent failed for session {session_id}: {message}"
            )));
        }
        inner.borrow_mut().registered = true;

        Ok(Rc::new(Self {
            inner,
            _node: node,
            _registration: registration,
        }))
    }

    /// Cancels any active request and unregisters from polkitd. Idempotent.
    pub fn shutdown(&self) {
        shutdown_inner(&self.inner);
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        shutdown_inner(&self.inner);
    }
}

fn shutdown_inner(inner: &Rc<RefCell<AgentInner>>) {
    cancel_pending_all(inner);
    let unregister = {
        let mut state = inner.borrow_mut();
        if state.registered {
            state.registered = false;
            Some((
                state.connection.clone(),
                unregister_parameters(&state.session_id, state.object_path),
            ))
        } else {
            None
        }
    };
    if let Some((connection, parameters)) = unregister {
        if let Err(error) = connection.call_sync(
            Some(AUTHORITY_BUS_NAME),
            AUTHORITY_OBJECT_PATH,
            AUTHORITY_INTERFACE,
            "UnregisterAuthenticationAgent",
            Some(&parameters),
            None,
            gio::DBusCallFlags::NONE,
            2_000,
            gio::Cancellable::NONE,
        ) {
            eprintln!("delima-polkit-agent: failed to unregister authentication agent: {error}");
        }
    }
}

fn cancel_pending_all(inner: &Rc<RefCell<AgentInner>>) {
    let pending = {
        let mut state = inner.borrow_mut();
        state.generation = state.generation.wrapping_add(1);
        state.pending.take()
    };
    if let Some(mut pending) = pending {
        drop(pending.session.take());
        if let Some(dialog) = pending.dialog.take() {
            dialog.close();
        }
        pending.waiter.complete(AuthOutcome::Cancelled);
    }
}

fn dialog_for(inner: &Rc<RefCell<AgentInner>>, cookie: &str) -> Option<AuthDialog> {
    let state = inner.borrow();
    state
        .pending
        .as_ref()
        .filter(|pending| pending.cookie.as_str() == cookie)
        .and_then(|pending| pending.dialog.clone())
}

fn handle_begin(
    inner: &Rc<RefCell<AgentInner>>,
    parameters: glib::Variant,
    invocation: gio::DBusMethodInvocation,
) {
    let raw = match parse_begin(&parameters) {
        Ok(parsed) => parsed,
        Err(message) => {
            invocation.return_dbus_error("org.freedesktop.DBus.Error.InvalidArgs", &message);
            return;
        }
    };

    let options = build_identity_options(&raw.identities, lookup_user);
    if options.is_empty() {
        invocation.return_dbus_error(
            ERROR_FAILED,
            "No supported user identity was offered for authentication",
        );
        return;
    }
    let current = current_username();
    let initial = default_identity_index(&options, current.as_deref());
    let usernames: Vec<String> = options
        .iter()
        .map(|option| option.username.clone())
        .collect();
    let details: Vec<(String, String)> = raw
        .details
        .into_iter()
        .filter(|(key, _)| !key.starts_with("polkit."))
        .collect();
    let request = DialogRequest {
        action_id: raw.action_id,
        message: raw.message,
        icon_name: raw.icon_name,
        details,
        identities: options,
        initial_identity: initial,
    };
    let cookie = raw.cookie;

    // Only one prompt at a time; a new request dismisses the old one.
    cancel_pending_all(inner);

    let (waiter, outcome_future) = AuthWaiter::new();
    glib::spawn_future_local(async move {
        match outcome_future.await {
            AuthOutcome::Success => invocation.return_value(None),
            AuthOutcome::Cancelled => {
                invocation.return_dbus_error(ERROR_CANCELLED, "Authentication cancelled");
            }
            AuthOutcome::Failed(message) => {
                invocation.return_dbus_error(ERROR_FAILED, &message);
            }
        }
    });

    let weak = Rc::downgrade(inner);
    let dialog_cookie = cookie.clone();
    let dialog = AuthDialog::new(request, move |event| {
        if let Some(inner) = weak.upgrade() {
            handle_dialog_event(&inner, &dialog_cookie, event);
        }
    });

    {
        let mut state = inner.borrow_mut();
        state.generation = state.generation.wrapping_add(1);
        let generation = state.generation;
        state.pending = Some(PendingAuth {
            cookie: cookie.clone(),
            flow: AuthFlow::new(usernames, initial),
            generation,
            session: None,
            dialog: Some(dialog),
            waiter,
        });
    }
    if let Some(dialog) = dialog_for(inner, &cookie) {
        dialog.present();
    }
    if let Err(message) = start_helper(inner, &cookie) {
        finish_pending(inner, &cookie, AuthOutcome::Failed(message));
    }
}

fn handle_cancel(
    inner: &Rc<RefCell<AgentInner>>,
    parameters: &glib::Variant,
    invocation: gio::DBusMethodInvocation,
) {
    let cookie = parameters
        .try_child_value(0)
        .and_then(|value| value.str().map(str::to_string))
        .unwrap_or_default();
    let known = inner
        .borrow()
        .pending
        .as_ref()
        .is_some_and(|pending| pending.cookie == cookie);
    if known {
        finish_pending(inner, &cookie, AuthOutcome::Cancelled);
        invocation.return_value(None);
    } else {
        invocation.return_dbus_error(
            ERROR_FAILED,
            "No pending authentication request for that cookie",
        );
    }
}

fn handle_dialog_event(inner: &Rc<RefCell<AgentInner>>, cookie: &str, event: DialogEvent) {
    match event {
        DialogEvent::Submit {
            identity,
            mut secret,
        } => {
            let result = {
                let mut state = inner.borrow_mut();
                let Some(pending) = state.pending.as_mut() else {
                    secret.zeroize();
                    return;
                };
                if pending.cookie.as_str() != cookie {
                    secret.zeroize();
                    return;
                }
                if pending.flow.selected_index() != identity || !pending.flow.on_user_submit() {
                    secret.zeroize();
                    return;
                }
                match pending.session.as_ref() {
                    Some(session) => session.respond(&mut secret),
                    None => {
                        secret.zeroize();
                        Err(std::io::Error::new(
                            std::io::ErrorKind::BrokenPipe,
                            "helper session is not running",
                        ))
                    }
                }
            };
            secret.zeroize();
            if result.is_err() {
                let actions = {
                    let mut state = inner.borrow_mut();
                    let Some(pending) = state.pending.as_mut() else {
                        return;
                    };
                    if pending.cookie.as_str() != cookie {
                        return;
                    }
                    pending.flow.on_helper_failure()
                };
                apply_actions(inner, cookie, actions);
            }
        }
        DialogEvent::Cancel => {
            let actions = {
                let mut state = inner.borrow_mut();
                let Some(pending) = state.pending.as_mut() else {
                    return;
                };
                if pending.cookie.as_str() != cookie {
                    return;
                }
                pending.flow.on_cancel()
            };
            apply_actions(inner, cookie, actions);
        }
        DialogEvent::IdentityChanged(index) => {
            let actions = {
                let mut state = inner.borrow_mut();
                let Some(pending) = state.pending.as_mut() else {
                    return;
                };
                if pending.cookie.as_str() != cookie {
                    return;
                }
                pending.flow.select_identity(index)
            };
            apply_actions(inner, cookie, actions);
        }
    }
}

fn start_helper(inner: &Rc<RefCell<AgentInner>>, cookie: &str) -> Result<(), String> {
    let (username, generation, old_session) = {
        let mut state = inner.borrow_mut();
        state.generation = state.generation.wrapping_add(1);
        let generation = state.generation;
        let Some(pending) = state.pending.as_mut() else {
            return Err("no active authentication request".to_string());
        };
        if pending.cookie.as_str() != cookie {
            return Err("stale authentication request".to_string());
        }
        pending.generation = generation;
        let username = pending.flow.selected_username().to_string();
        (username, generation, pending.session.take())
    };
    drop(old_session);

    let (sender, receiver) = mpsc::channel();
    let session = HelperSession::connect(&username, cookie, move |event| {
        let _ = sender.send(event);
    })
    .map_err(|error| format!("cannot start polkit authentication helper: {error}"))?;

    {
        let mut state = inner.borrow_mut();
        let Some(pending) = state.pending.as_mut() else {
            return Ok(());
        };
        if pending.cookie.as_str() != cookie || pending.generation != generation {
            return Ok(());
        }
        pending.session = Some(session);
    }

    let weak = Rc::downgrade(inner);
    let owned_cookie = cookie.to_string();
    glib::timeout_add_local(Duration::from_millis(15), move || {
        let Some(inner) = weak.upgrade() else {
            return glib::ControlFlow::Break;
        };
        let current = {
            let state = inner.borrow();
            state.pending.as_ref().is_some_and(|pending| {
                pending.cookie == owned_cookie && pending.generation == generation
            })
        };
        if !current {
            return glib::ControlFlow::Break;
        }
        loop {
            match receiver.try_recv() {
                Ok(event) => {
                    if !handle_helper_event(&inner, &owned_cookie, generation, event) {
                        return glib::ControlFlow::Break;
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return glib::ControlFlow::Break,
            }
        }
        glib::ControlFlow::Continue
    });
    Ok(())
}

fn handle_helper_event(
    inner: &Rc<RefCell<AgentInner>>,
    cookie: &str,
    generation: u64,
    event: HelperEvent,
) -> bool {
    let actions = {
        let mut state = inner.borrow_mut();
        let Some(pending) = state.pending.as_mut() else {
            return false;
        };
        if pending.cookie.as_str() != cookie || pending.generation != generation {
            return false;
        }
        match event {
            HelperEvent::PromptEchoOff(text) => pending.flow.on_helper_prompt(false, &text),
            HelperEvent::PromptEchoOn(text) => pending.flow.on_helper_prompt(true, &text),
            HelperEvent::ErrorMsg(text) => pending.flow.on_helper_error(&text),
            HelperEvent::TextInfo(text) => pending.flow.on_helper_info(&text),
            HelperEvent::Failure => pending.flow.on_helper_failure(),
            HelperEvent::Success => pending.flow.on_helper_success(),
        }
    };
    apply_actions(inner, cookie, actions);
    let state = inner.borrow();
    state.pending.as_ref().is_some_and(|pending| {
        pending.cookie.as_str() == cookie && pending.generation == generation
    })
}

fn apply_actions(inner: &Rc<RefCell<AgentInner>>, cookie: &str, actions: Vec<FlowAction>) {
    for action in actions {
        match action {
            FlowAction::ShowPrompt { echo, text } => {
                if let Some(dialog) = dialog_for(inner, cookie) {
                    dialog.set_prompt(echo, &text);
                }
            }
            FlowAction::ShowError(text) => {
                if let Some(dialog) = dialog_for(inner, cookie) {
                    dialog.show_error(&text);
                }
            }
            FlowAction::ShowInfo(text) => {
                if let Some(dialog) = dialog_for(inner, cookie) {
                    dialog.show_info(&text);
                }
            }
            FlowAction::RestartHelper => {
                if let Some(dialog) = dialog_for(inner, cookie) {
                    dialog.set_busy(true);
                }
                if let Err(message) = start_helper(inner, cookie) {
                    finish_pending(inner, cookie, AuthOutcome::Failed(message));
                }
            }
            FlowAction::Finish(outcome) => finish_pending(inner, cookie, outcome),
        }
    }
}

fn finish_pending(inner: &Rc<RefCell<AgentInner>>, cookie: &str, outcome: AuthOutcome) {
    let pending = {
        let mut state = inner.borrow_mut();
        if !state
            .pending
            .as_ref()
            .is_some_and(|pending| pending.cookie.as_str() == cookie)
        {
            return;
        }
        state.generation = state.generation.wrapping_add(1);
        state.pending.take()
    };
    if let Some(mut pending) = pending {
        drop(pending.session.take());
        if let Some(dialog) = pending.dialog.take() {
            dialog.close();
        }
        pending.waiter.complete(outcome);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::IdentityOption;

    fn identity_variant(kind: &str, key: &str, value: glib::Variant) -> glib::Variant {
        let dict = glib::VariantDict::new(None);
        dict.insert_value(key, &value);
        glib::Variant::tuple_from_iter([kind.to_variant(), dict.end()])
    }

    fn begin_parameters(
        details: HashMap<String, String>,
        identities: Vec<glib::Variant>,
    ) -> glib::Variant {
        let identity_type = glib::VariantTy::new("(sa{sv})").expect("identity type");
        let array = glib::Variant::array_from_iter_with_type(identity_type, identities);
        glib::Variant::tuple_from_iter([
            "org.freedesktop.policykit.exec".to_variant(),
            "Authentication is needed".to_variant(),
            "dialog-password".to_variant(),
            details.to_variant(),
            "cookie-123".to_variant(),
            array,
        ])
    }

    #[test]
    fn register_and_unregister_parameters_have_polkit_signatures() {
        let subject = session_subject("c1");
        assert_eq!(subject.type_().as_str(), "(sa{sv})");
        let register = register_parameters("c1", "en_US.UTF-8", AGENT_OBJECT_PATH);
        assert_eq!(register.type_().as_str(), "((sa{sv})ss)");
        let unregister = unregister_parameters("c1", AGENT_OBJECT_PATH);
        assert_eq!(unregister.type_().as_str(), "((sa{sv})s)");
        // The subject's detail key/value are exactly what polkit expects.
        let subject = register.child_value(0);
        assert_eq!(subject.child_value(0).str(), Some("unix-session"));
        let dict = subject.child_value(1);
        let look = dict_lookup(&dict, "session-id").expect("session-id detail");
        assert_eq!(look.str(), Some("c1"));
    }

    #[test]
    fn parse_begin_decodes_all_fields_and_identities() {
        let mut details = HashMap::new();
        details.insert("vendor".to_string(), "ACME".to_string());
        details.insert("polkit.message".to_string(), "ignored by UI".to_string());
        let identities = vec![
            identity_variant("unix-user", "uid", 1000u32.to_variant()),
            identity_variant("unix-group", "gid", 27u32.to_variant()),
        ];
        let parameters = begin_parameters(details, identities);
        assert_eq!(parameters.type_().as_str(), "(sssa{ss}sa(sa{sv}))");
        let parsed = parse_begin(&parameters).expect("parse BeginAuthentication");
        assert_eq!(parsed.action_id, "org.freedesktop.policykit.exec");
        assert_eq!(parsed.message, "Authentication is needed");
        assert_eq!(parsed.icon_name, "dialog-password");
        assert_eq!(parsed.cookie, "cookie-123");
        assert_eq!(
            parsed.details,
            vec![
                ("polkit.message".to_string(), "ignored by UI".to_string()),
                ("vendor".to_string(), "ACME".to_string()),
            ]
        );
        assert_eq!(
            parsed.identities,
            vec![
                RawIdentity {
                    kind: "unix-user".to_string(),
                    uid: Some(1000),
                },
                RawIdentity {
                    kind: "unix-group".to_string(),
                    uid: None,
                },
            ]
        );
    }

    #[test]
    fn parse_begin_rejects_wrong_argument_count() {
        let parameters = glib::Variant::tuple_from_iter(["only".to_variant()]);
        assert!(parse_begin(&parameters).is_err());
    }

    #[test]
    fn identities_filter_non_users_and_unknown_uids_and_label_gecos() {
        let passwd = "alice:x:1000:1000:Alice Example,,,:/home/alice:/bin/bash\n\
                      bob:x:1001:1001::/home/bob:/bin/bash\n";
        let raw = vec![
            RawIdentity {
                kind: "unix-user".to_string(),
                uid: Some(1000),
            },
            RawIdentity {
                kind: "unix-user".to_string(),
                uid: Some(1001),
            },
            RawIdentity {
                kind: "unix-user".to_string(),
                uid: Some(4242),
            },
            RawIdentity {
                kind: "unix-group".to_string(),
                uid: Some(1000),
            },
            RawIdentity {
                kind: "unix-user".to_string(),
                uid: None,
            },
        ];
        let options = build_identity_options(&raw, |uid| lookup_user_in(passwd, uid));
        assert_eq!(
            options,
            vec![
                IdentityOption {
                    username: "alice".to_string(),
                    label: "Alice Example (alice)".to_string(),
                },
                IdentityOption {
                    username: "bob".to_string(),
                    label: "bob".to_string(),
                },
            ]
        );
    }

    #[test]
    fn default_identity_prefers_current_user_else_first() {
        let identities = vec![
            IdentityOption {
                username: "alice".to_string(),
                label: "Alice".to_string(),
            },
            IdentityOption {
                username: "bob".to_string(),
                label: "Bob".to_string(),
            },
        ];
        assert_eq!(default_identity_index(&identities, Some("bob")), 1);
        assert_eq!(default_identity_index(&identities, Some("carol")), 0);
        assert_eq!(default_identity_index(&identities, None), 0);
        assert_eq!(default_identity_index(&[], Some("bob")), 0);
    }

    #[test]
    fn logind_session_path_yields_session_id() {
        assert_eq!(
            session_id_from_object_path("/org/freedesktop/login1/session/c1").as_deref(),
            Some("c1")
        );
        assert_eq!(session_id_from_object_path("/"), None);
        assert_eq!(session_id_from_object_path(""), None);
    }

    #[test]
    fn auth_waiter_holds_then_completes_with_outcome() {
        let (waiter, future) = AuthWaiter::new();
        let mut future = Box::pin(future);
        let waker = Waker::noop();
        let mut context = Context::from_waker(waker);
        assert!(matches!(future.as_mut().poll(&mut context), Poll::Pending));
        waiter.complete(AuthOutcome::Cancelled);
        assert!(matches!(
            future.as_mut().poll(&mut context),
            Poll::Ready(AuthOutcome::Cancelled)
        ));
        // A completed future stays pending until a new outcome is delivered;
        // each outcome is consumed exactly once.
        assert!(matches!(future.as_mut().poll(&mut context), Poll::Pending));
    }
}
