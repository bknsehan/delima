//! `org.freedesktop.impl.portal.Notification` backend.
//!
//! Sandboxed applications send serialized notifications through the portal
//! frontend; this backend translates them into `org.freedesktop.Notifications`
//! calls on the session bus (served by `delima-shell`). Notification ids are
//! remembered per `(app_id, id)` so updates replace in place and
//! `RemoveNotification` withdraws the right daemon notification. Action
//! activations from the daemon are mapped back onto the portal's
//! `ActionInvoked` signal.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use gtk::gio;
use gtk::glib;
use gtk::glib::prelude::ToVariant;

use crate::portal::OBJECT_PATH as PORTAL_OBJECT_PATH;

/// Backend interface implemented here.
pub const INTERFACE: &str = "org.freedesktop.impl.portal.Notification";
/// Interface version (version 2 adds `SupportedOptions`, markup body, icon and
/// sound serialization).
pub const VERSION: u32 = 2;

/// Well-known name of the desktop notification daemon.
pub const DAEMON_BUS_NAME: &str = "org.freedesktop.Notifications";
/// Object path of the desktop notification daemon.
pub const DAEMON_OBJECT_PATH: &str = "/org/freedesktop/Notifications";
/// Interface of the desktop notification daemon.
pub const DAEMON_INTERFACE: &str = "org.freedesktop.Notifications";

/// Introspection data for `org.freedesktop.impl.portal.Notification`.
pub const XML: &str = r#"<node>
  <interface name="org.freedesktop.impl.portal.Notification">
    <method name="AddNotification">
      <arg type="s" name="app_id" direction="in"/>
      <arg type="s" name="id" direction="in"/>
      <arg type="a{sv}" name="notification" direction="in"/>
    </method>
    <method name="RemoveNotification">
      <arg type="s" name="app_id" direction="in"/>
      <arg type="s" name="id" direction="in"/>
    </method>
    <property name="SupportedOptions" type="a{sv}" access="read"/>
    <signal name="ActionInvoked">
      <arg type="s" name="app_id"/>
      <arg type="s" name="id"/>
      <arg type="s" name="action"/>
      <arg type="av" name="parameter"/>
    </signal>
    <property name="version" type="u" access="read"/>
  </interface>
</node>"#;

/// One button on a portal notification.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PortalButton {
    /// Action key delivered on activation.
    pub action: String,
    /// User-visible button label.
    pub label: String,
}

/// Parsed portal notification vardict.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PortalNotification {
    /// Notification title (`title`).
    pub title: String,
    /// Plain body (`body`).
    pub body: String,
    /// Optional markup body (`markup-body`).
    pub markup_body: Option<String>,
    /// Symbolic icon name or icon path (`icon`).
    pub icon: Option<String>,
    /// Priority string: `low`, `normal`, `high` or `urgent`.
    pub priority: Option<String>,
    /// Action invoked when the notification body is clicked.
    pub default_action: Option<String>,
    /// Action buttons (`buttons`).
    pub buttons: Vec<PortalButton>,
    /// Optional category (`category`).
    pub category: Option<String>,
}

impl PortalNotification {
    /// Parses the portal notification vardict, ignoring malformed fields.
    #[must_use]
    pub fn parse(notification: &HashMap<String, glib::Variant>) -> Self {
        let title = string_field(notification, "title").unwrap_or_default();
        let body = string_field(notification, "body").unwrap_or_default();
        let markup_body =
            string_field(notification, "markup-body").filter(|value| !value.is_empty());
        let icon = notification.get("icon").and_then(parse_icon);
        let priority = string_field(notification, "priority").filter(|value| !value.is_empty());
        let default_action =
            string_field(notification, "default-action").filter(|value| !value.is_empty());
        let buttons = notification
            .get("buttons")
            .map(parse_buttons)
            .unwrap_or_default();
        let category = string_field(notification, "category").filter(|value| !value.is_empty());
        Self {
            title,
            body,
            markup_body,
            icon,
            priority,
            default_action,
            buttons,
            category,
        }
    }

    /// Body text forwarded to the daemon, preferring `markup-body`.
    #[must_use]
    pub fn effective_body(&self) -> &str {
        self.markup_body.as_deref().unwrap_or(&self.body)
    }

    /// Icon string forwarded to the daemon.
    #[must_use]
    pub fn app_icon(&self) -> String {
        self.icon.clone().unwrap_or_default()
    }

    /// `urgency` hint byte: `0` low, `1` normal, `2` critical.
    #[must_use]
    pub fn urgency(&self) -> u8 {
        urgency_for_priority(self.priority.as_deref())
    }

    /// Flattened `actions` array for `org.freedesktop.Notifications`.
    ///
    /// Each button becomes `[action, label, ...]`; `default-action` adds the
    /// conventional `default` key with an empty label.
    #[must_use]
    pub fn notify_actions(&self) -> Vec<String> {
        let mut actions = Vec::with_capacity(self.buttons.len() * 2 + 2);
        for button in &self.buttons {
            if button.action.is_empty() {
                continue;
            }
            actions.push(button.action.clone());
            if button.label.is_empty() {
                actions.push(button.action.clone());
            } else {
                actions.push(button.label.clone());
            }
        }
        if let Some(default) = &self.default_action
            && !default.is_empty()
            && !self.buttons.iter().any(|button| button.action == "default")
        {
            actions.push("default".to_string());
            actions.push(String::new());
        }
        actions
    }
}

fn string_field(notification: &HashMap<String, glib::Variant>, key: &str) -> Option<String> {
    notification
        .get(key)
        .and_then(|value| value.get::<String>())
}

/// Maps the portal priority string to the notification daemon urgency byte.
///
/// Matches the reference backend: `low` is 0, `normal`/`high` are 1 and
/// `urgent` is critical (2).
#[must_use]
pub fn urgency_for_priority(priority: Option<&str>) -> u8 {
    match priority
        .map(str::trim)
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("low") => 0,
        Some("urgent") => 2,
        _ => 1,
    }
}

fn unwrap_variant(value: &glib::Variant) -> glib::Variant {
    if value.type_().as_str() == "v" {
        value
            .get::<glib::Variant>()
            .unwrap_or_else(|| value.clone())
    } else {
        value.clone()
    }
}

/// Extracts a usable icon name/path from a portal `icon` value.
fn parse_icon(value: &glib::Variant) -> Option<String> {
    let value = unwrap_variant(value);
    if let Some(text) = value.get::<String>() {
        let text = text.trim();
        return (!text.is_empty()).then(|| text.to_string());
    }
    if value.is_container() && value.n_children() >= 2 {
        let kind = value.child_value(0).get::<String>().unwrap_or_default();
        if kind == "themed" {
            let inner = unwrap_variant(&value.child_value(1));
            if let Some(names) = inner.get::<Vec<String>>() {
                return names.into_iter().find(|name| !name.trim().is_empty());
            }
            if let Some(name) = inner.get::<String>() {
                let name = name.trim();
                return (!name.is_empty()).then(|| name.to_string());
            }
        }
    }
    None
}

fn parse_buttons(value: &glib::Variant) -> Vec<PortalButton> {
    if !value.is_container() {
        return Vec::new();
    }
    let mut buttons = Vec::new();
    for index in 0..value.n_children() {
        let button = value.child_value(index);
        let Some(fields) = button.get::<HashMap<String, glib::Variant>>() else {
            continue;
        };
        let action = fields
            .get("action")
            .and_then(|value| value.get::<String>())
            .unwrap_or_default();
        if action.is_empty() {
            continue;
        }
        let label = fields
            .get("label")
            .and_then(|value| value.get::<String>())
            .unwrap_or_default();
        buttons.push(PortalButton { action, label });
    }
    buttons
}

/// Builds the `Notify` parameter tuple `(susssasa{sv}i)`.
#[must_use]
pub fn notify_parameters(
    app_name: &str,
    replaces_id: u32,
    notification: &PortalNotification,
) -> glib::Variant {
    let dict = glib::VariantDict::new(None);
    dict.insert_value("urgency", &notification.urgency().to_variant());
    if !app_name.is_empty() {
        dict.insert_value("desktop-entry", &app_name.to_variant());
    }
    if let Some(category) = &notification.category
        && !category.is_empty()
    {
        dict.insert_value("category", &category.to_variant());
    }
    let hints = dict.end();
    glib::Variant::tuple_from_iter([
        app_name.to_variant(),
        replaces_id.to_variant(),
        notification.app_icon().to_variant(),
        notification.title.to_variant(),
        notification.effective_body().to_variant(),
        notification.notify_actions().to_variant(),
        hints,
        (-1i32).to_variant(),
    ])
}

// --------------------------------------------------------------- lifecycle

#[derive(Clone, Debug, Default)]
struct Tracked {
    app_id: String,
    id: String,
    default_action: Option<String>,
}

#[derive(Default)]
struct Inner {
    /// `(app_id, portal_id)` -> daemon notification id.
    map: HashMap<(String, String), u32>,
    /// daemon notification id -> portal identity.
    reverse: HashMap<u32, Tracked>,
}

#[derive(Clone)]
struct Shared {
    inner: Rc<RefCell<Inner>>,
    connection: gio::DBusConnection,
}

/// The exported `org.freedesktop.impl.portal.Notification` object.
pub struct NotificationService {
    shared: Shared,
    _node: gio::DBusNodeInfo,
    registration: Option<gio::RegistrationId>,
    _action_subscription: gio::SignalSubscription,
    _closed_subscription: gio::SignalSubscription,
}

impl NotificationService {
    /// Registers the Notification interface on `connection` at
    /// `/org/freedesktop/portal/desktop`.
    pub fn register(connection: &gio::DBusConnection) -> Result<Self, glib::Error> {
        let node = gio::DBusNodeInfo::for_xml(XML)?;
        let interface = node
            .lookup_interface(INTERFACE)
            .expect("Notification XML declares its own interface");
        let shared = Shared {
            inner: Rc::new(RefCell::new(Inner::default())),
            connection: connection.clone(),
        };
        let callback = shared.clone();
        let registration = connection
            .register_object(PORTAL_OBJECT_PATH, &interface)
            .method_call(
                move |_connection, _sender, _path, _interface, method, parameters, invocation| {
                    callback.dispatch(method, parameters, invocation);
                },
            )
            .property(|_connection, _sender, _path, _interface, name| match name {
                "version" => VERSION.to_variant(),
                "SupportedOptions" => HashMap::<String, glib::Variant>::new().to_variant(),
                _ => 0u32.to_variant(),
            })
            .build()?;

        let action_subscription = subscribe_action(connection, &shared.inner);
        let closed_subscription = subscribe_closed(connection, &shared.inner);

        Ok(Self {
            shared,
            _node: node,
            registration: Some(registration),
            _action_subscription: action_subscription,
            _closed_subscription: closed_subscription,
        })
    }

    /// Number of remembered notifications (for tests and diagnostics).
    #[must_use]
    pub fn tracked_count(&self) -> usize {
        self.shared.inner.borrow().map.len()
    }
}

impl Drop for NotificationService {
    fn drop(&mut self) {
        if let Some(registration) = self.registration.take() {
            let _ = self.shared.connection.unregister_object(registration);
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
            "AddNotification" => self.add_notification(&parameters, invocation),
            "RemoveNotification" => self.remove_notification(&parameters, invocation),
            other => invocation.return_dbus_error(
                "org.freedesktop.DBus.Error.UnknownMethod",
                &format!("{other} is not implemented"),
            ),
        }
    }

    fn add_notification(&self, parameters: &glib::Variant, invocation: gio::DBusMethodInvocation) {
        let app_id = parameters
            .child_value(0)
            .get::<String>()
            .unwrap_or_default();
        let id = parameters
            .child_value(1)
            .get::<String>()
            .unwrap_or_default();
        let fields = parameters
            .child_value(2)
            .get::<HashMap<String, glib::Variant>>()
            .unwrap_or_default();
        let notification = PortalNotification::parse(&fields);
        let replaces_id = self
            .inner
            .borrow()
            .map
            .get(&(app_id.clone(), id.clone()))
            .copied()
            .unwrap_or(0);
        let params = notify_parameters(&app_id, replaces_id, &notification);
        let inner = self.inner.clone();
        let default_action = notification.default_action.clone();
        self.connection.call(
            Some(DAEMON_BUS_NAME),
            DAEMON_OBJECT_PATH,
            DAEMON_INTERFACE,
            "Notify",
            Some(&params),
            None,
            gio::DBusCallFlags::NONE,
            1_500,
            None::<&gio::Cancellable>,
            move |result| {
                match result {
                    Ok(reply) => {
                        let daemon_id = reply.child_value(0).get::<u32>().unwrap_or(0);
                        if daemon_id != 0 {
                            let mut inner = inner.borrow_mut();
                            if let Some(previous) =
                                inner.map.insert((app_id.clone(), id.clone()), daemon_id)
                                && previous != daemon_id
                            {
                                inner.reverse.remove(&previous);
                            }
                            inner.reverse.insert(
                                daemon_id,
                                Tracked {
                                    app_id,
                                    id,
                                    default_action,
                                },
                            );
                        }
                    }
                    Err(error) => {
                        eprintln!(
                            "xdg-desktop-portal-delima: notification daemon unavailable: {error}"
                        );
                        let mut inner = inner.borrow_mut();
                        if let Some(previous) = inner.map.remove(&(app_id, id)) {
                            inner.reverse.remove(&previous);
                        }
                    }
                }
                invocation.return_value(None);
            },
        );
    }

    fn remove_notification(
        &self,
        parameters: &glib::Variant,
        invocation: gio::DBusMethodInvocation,
    ) {
        let app_id = parameters
            .child_value(0)
            .get::<String>()
            .unwrap_or_default();
        let id = parameters
            .child_value(1)
            .get::<String>()
            .unwrap_or_default();
        let daemon_id = {
            let mut inner = self.inner.borrow_mut();
            let daemon_id = inner.map.remove(&(app_id, id));
            if let Some(daemon_id) = daemon_id {
                inner.reverse.remove(&daemon_id);
            }
            daemon_id
        };
        if let Some(daemon_id) = daemon_id {
            let params = (daemon_id,).to_variant();
            self.connection.call(
                Some(DAEMON_BUS_NAME),
                DAEMON_OBJECT_PATH,
                DAEMON_INTERFACE,
                "CloseNotification",
                Some(&params),
                None,
                gio::DBusCallFlags::NONE,
                1_000,
                None::<&gio::Cancellable>,
                move |result| {
                    if let Err(error) = result {
                        eprintln!(
                            "xdg-desktop-portal-delima: could not close notification: {error}"
                        );
                    }
                    invocation.return_value(None);
                },
            );
        } else {
            invocation.return_value(None);
        }
    }
}

fn subscribe_action(
    connection: &gio::DBusConnection,
    inner: &Rc<RefCell<Inner>>,
) -> gio::SignalSubscription {
    let weak = Rc::downgrade(inner);
    let emitter = connection.clone();
    connection.subscribe_to_signal(
        Some(DAEMON_BUS_NAME),
        Some(DAEMON_INTERFACE),
        Some("ActionInvoked"),
        Some(DAEMON_OBJECT_PATH),
        None,
        gio::DBusSignalFlags::NONE,
        move |signal| {
            let parameters = &signal.parameters;
            if !parameters.is_container() || parameters.n_children() < 2 {
                return;
            }
            let Some(daemon_id) = parameters.child_value(0).get::<u32>() else {
                return;
            };
            let action = parameters
                .child_value(1)
                .get::<String>()
                .unwrap_or_default();
            let Some(inner) = weak.upgrade() else {
                return;
            };
            let target = inner.borrow().reverse.get(&daemon_id).cloned();
            let Some(tracked) = target else {
                return;
            };
            let action = if action == "default" {
                match tracked.default_action {
                    Some(default) if !default.is_empty() => default,
                    _ => return,
                }
            } else {
                action
            };
            let parameters = (
                tracked.app_id,
                tracked.id,
                action,
                Vec::<glib::Variant>::new(),
            )
                .to_variant();
            let _ = emitter.emit_signal(
                None,
                PORTAL_OBJECT_PATH,
                INTERFACE,
                "ActionInvoked",
                Some(&parameters),
            );
        },
    )
}

fn subscribe_closed(
    connection: &gio::DBusConnection,
    inner: &Rc<RefCell<Inner>>,
) -> gio::SignalSubscription {
    let weak = Rc::downgrade(inner);
    connection.subscribe_to_signal(
        Some(DAEMON_BUS_NAME),
        Some(DAEMON_INTERFACE),
        Some("NotificationClosed"),
        Some(DAEMON_OBJECT_PATH),
        None,
        gio::DBusSignalFlags::NONE,
        move |signal| {
            let parameters = &signal.parameters;
            if !parameters.is_container() || parameters.n_children() < 1 {
                return;
            }
            let Some(daemon_id) = parameters.child_value(0).get::<u32>() else {
                return;
            };
            let Some(inner) = weak.upgrade() else {
                return;
            };
            let mut inner = inner.borrow_mut();
            if let Some(tracked) = inner.reverse.remove(&daemon_id) {
                inner.map.remove(&(tracked.app_id, tracked.id));
            }
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn button_dict(action: &str, label: Option<&str>) -> HashMap<String, glib::Variant> {
        let mut map = HashMap::new();
        map.insert("action".to_string(), action.to_variant());
        if let Some(label) = label {
            map.insert("label".to_string(), label.to_variant());
        }
        map
    }

    #[test]
    fn notification_parses_fields_buttons_and_priority() {
        let mut notification = HashMap::new();
        notification.insert("title".to_string(), "Build done".to_variant());
        notification.insert("body".to_string(), "All targets passed".to_variant());
        notification.insert("priority".to_string(), "urgent".to_variant());
        notification.insert("default-action".to_string(), "default-open".to_variant());
        notification.insert("category".to_string(), "im.received".to_variant());
        notification.insert(
            "buttons".to_string(),
            vec![
                button_dict("open", Some("Open")),
                button_dict("dismiss", None),
                button_dict("", Some("Ignored")),
            ]
            .to_variant(),
        );
        let parsed = PortalNotification::parse(&notification);
        assert_eq!(parsed.title, "Build done");
        assert_eq!(parsed.effective_body(), "All targets passed");
        assert_eq!(parsed.urgency(), 2);
        assert_eq!(parsed.category.as_deref(), Some("im.received"));
        assert_eq!(
            parsed.notify_actions(),
            vec![
                "open".to_string(),
                "Open".to_string(),
                "dismiss".to_string(),
                "dismiss".to_string(),
                "default".to_string(),
                String::new(),
            ]
        );
    }

    #[test]
    fn markup_body_wins_over_plain_body() {
        let mut notification = HashMap::new();
        notification.insert("body".to_string(), "plain".to_variant());
        notification.insert("markup-body".to_string(), "<b>rich</b>".to_variant());
        let parsed = PortalNotification::parse(&notification);
        assert_eq!(parsed.effective_body(), "<b>rich</b>");
        assert_eq!(parsed.body, "plain");
    }

    #[test]
    fn priority_maps_to_urgency_bytes() {
        assert_eq!(urgency_for_priority(Some("low")), 0);
        assert_eq!(urgency_for_priority(Some("normal")), 1);
        assert_eq!(urgency_for_priority(Some("high")), 1);
        assert_eq!(urgency_for_priority(Some("urgent")), 2);
        assert_eq!(urgency_for_priority(Some("unknown")), 1);
        assert_eq!(urgency_for_priority(None), 1);
        assert_eq!(urgency_for_priority(Some(" LOW ")), 0);
    }

    #[test]
    fn icon_accepts_string_and_themed_tuple() {
        let mut notification = HashMap::new();
        notification.insert(
            "icon".to_string(),
            "dialog-information-symbolic".to_variant(),
        );
        let parsed = PortalNotification::parse(&notification);
        assert_eq!(parsed.app_icon(), "dialog-information-symbolic".to_string());

        let themed = (
            "themed".to_string(),
            vec!["utilities-terminal-symbolic".to_string()].to_variant(),
        )
            .to_variant();
        notification.insert("icon".to_string(), themed);
        let parsed = PortalNotification::parse(&notification);
        assert_eq!(parsed.app_icon(), "utilities-terminal-symbolic");

        // Bytes icons are deprecated and ignored rather than forwarded.
        let bytes = ("bytes".to_string(), vec![1u8, 2, 3].to_variant()).to_variant();
        notification.insert("icon".to_string(), bytes);
        let parsed = PortalNotification::parse(&notification);
        assert_eq!(parsed.app_icon(), "");
    }

    #[test]
    fn notify_parameters_match_the_notifications_signature() {
        let notification = PortalNotification {
            title: "Hello".to_string(),
            body: "World".to_string(),
            markup_body: None,
            icon: Some("mail-message-new".to_string()),
            priority: Some("urgent".to_string()),
            default_action: Some("open".to_string()),
            buttons: vec![PortalButton {
                action: "reply".to_string(),
                label: "Reply".to_string(),
            }],
            category: Some("email".to_string()),
        };
        let params = notify_parameters("org.example.Mail", 7, &notification);
        assert_eq!(params.type_().as_str(), "(susssasa{sv}i)");
        assert_eq!(
            params.child_value(0).get::<String>().as_deref(),
            Some("org.example.Mail")
        );
        assert_eq!(params.child_value(1).get::<u32>(), Some(7));
        assert_eq!(
            params.child_value(2).get::<String>().as_deref(),
            Some("mail-message-new")
        );
        assert_eq!(
            params.child_value(3).get::<String>().as_deref(),
            Some("Hello")
        );
        assert_eq!(
            params.child_value(4).get::<String>().as_deref(),
            Some("World")
        );
        assert_eq!(
            params.child_value(5).get::<Vec<String>>(),
            Some(vec![
                "reply".to_string(),
                "Reply".to_string(),
                "default".to_string(),
                String::new(),
            ])
        );
        assert_eq!(params.child_value(7).get::<i32>(), Some(-1));

        let hints = params.child_value(6);
        let dict = glib::VariantDict::new(Some(&hints));
        assert_eq!(
            dict.lookup_value("urgency", None)
                .and_then(|value| value.get::<u8>()),
            Some(2)
        );
        assert_eq!(
            dict.lookup_value("category", None)
                .and_then(|value| value.get::<String>())
                .as_deref(),
            Some("email")
        );
    }

    #[test]
    fn malformed_notification_fields_are_ignored() {
        let mut notification = HashMap::new();
        notification.insert("title".to_string(), 42u32.to_variant());
        notification.insert("buttons".to_string(), "bad".to_variant());
        notification.insert("icon".to_string(), 17u32.to_variant());
        notification.insert("priority".to_string(), 3u8.to_variant());
        let parsed = PortalNotification::parse(&notification);
        assert_eq!(parsed.title, "");
        assert!(parsed.buttons.is_empty());
        assert!(parsed.icon.is_none());
        assert!(parsed.priority.is_none());
        assert_eq!(parsed.urgency(), 1);
    }
}
