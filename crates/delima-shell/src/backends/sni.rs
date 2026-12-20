//! `org.kde.StatusNotifierWatcher` service and StatusNotifierItem tracking.
//!
//! The shell owns the watcher bus name, exports the interface, and follows the
//! tray items registered with it. Properties are fetched through
//! `org.freedesktop.DBus.Properties.GetAll`; exits arrive as `NameOwnerChanged`
//! and item updates as `NewIcon` / `NewStatus` / `NewTitle`. Everything is
//! event-driven on the GLib main loop — no polling and no worker thread.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use gtk::gio;
use gtk::glib;
use gtk::prelude::*;

/// Well-known bus name of the watcher service.
pub const BUS_NAME: &str = "org.kde.StatusNotifierWatcher";
/// Object path the watcher interface is exported at.
pub const OBJECT_PATH: &str = "/StatusNotifierWatcher";
/// Watcher interface name.
pub const WATCHER_INTERFACE: &str = "org.kde.StatusNotifierWatcher";
/// StatusNotifierItem interface exported by tray applications.
pub const ITEM_INTERFACE: &str = "org.kde.StatusNotifierItem";
/// Default object path used when a registration names only a bus name.
pub const DEFAULT_ITEM_PATH: &str = "/StatusNotifierItem";
/// Standard D-Bus properties interface.
const PROPERTIES_INTERFACE: &str = "org.freedesktop.DBus.Properties";
/// Canonical exported menu interface used by most StatusNotifierItems.
pub const DBUSMENU_INTERFACE: &str = "com.canonical.dbusmenu";
/// Object path some libraries use to mean "this item has no D-Bus menu".
const NO_DBUSMENU: &str = "/NO_DBUSMENU";
/// D-Bus daemon interface (name-owner tracking).
const DBUS_INTERFACE: &str = "org.freedesktop.DBus";
const DBUS_PATH: &str = "/org/freedesktop/DBus";

const WATCHER_XML: &str = r#"
<node>
  <interface name="org.kde.StatusNotifierWatcher">
    <method name="RegisterStatusNotifierItem">
      <arg name="service" type="s" direction="in"/>
    </method>
    <method name="RegisterStatusNotifierHost">
      <arg name="service" type="s" direction="in"/>
    </method>
    <property name="RegisteredStatusNotifierItems" type="as" access="read"/>
    <property name="IsStatusNotifierHostRegistered" type="b" access="read"/>
    <property name="ProtocolVersion" type="i" access="read"/>
    <signal name="StatusNotifierItemRegistered">
      <arg name="service" type="s"/>
    </signal>
    <signal name="StatusNotifierItemUnregistered">
      <arg name="service" type="s"/>
    </signal>
    <signal name="StatusNotifierHostRegistered"/>
  </interface>
</node>
"#;

/// Address of one StatusNotifierItem on the session bus.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ItemAddress {
    /// Destination used for method calls and property queries.
    pub bus_name: String,
    /// Object path exporting `org.kde.StatusNotifierItem`.
    pub object_path: String,
}

impl ItemAddress {
    /// The canonical identifier announced in `RegisteredStatusNotifierItems`.
    ///
    /// Default-path items are just their bus name; custom-path items append
    /// the path (`:1.42/org/ayatana/NotificationItem/steam/Menu`), which is
    /// what SNI hosts expect and what disambiguates several items on one
    /// connection.
    #[must_use]
    pub fn key(&self) -> String {
        if self.object_path == DEFAULT_ITEM_PATH {
            self.bus_name.clone()
        } else {
            format!("{}{}", self.bus_name, self.object_path)
        }
    }
}

/// Parses the `service` argument of `RegisterStatusNotifierItem`.
///
/// Clients send either a bus name (`":1.42"` or a well-known name) with the
/// default path, or an object path (`"/org/ayatana/NotificationItem/steam/Menu"`)
/// paired with the caller's unique name. Combined `bus/path` forms are also
/// accepted, as emitted by some Qt bindings.
#[must_use]
pub fn parse_service(service: &str, sender: &str) -> Option<ItemAddress> {
    let service = service.trim();
    if service.is_empty() {
        return None;
    }
    let (bus_name, object_path) = if service.starts_with('/') {
        if sender.is_empty() {
            return None;
        }
        (sender.to_string(), service.to_string())
    } else if let Some((bus, path)) = service.split_once('/') {
        if bus.is_empty() {
            return None;
        }
        (bus.to_string(), format!("/{path}"))
    } else {
        (service.to_string(), DEFAULT_ITEM_PATH.to_string())
    };
    if !valid_bus_name(&bus_name) || !valid_object_path(&object_path) {
        return None;
    }
    Some(ItemAddress {
        bus_name,
        object_path,
    })
}

fn valid_bus_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('/')
        && name.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.' | b':')
        })
}

fn valid_object_path(path: &str) -> bool {
    path.starts_with('/')
        && !path.ends_with('/')
        && !path.contains("//")
        && path.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.' | b'/')
        })
}

/// One tracked tray item, already reduced to what the Side Panel needs.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Item {
    /// Canonical registered identifier; stable across property refreshes.
    pub key: String,
    /// `Id` property, used for display and icon fallbacks.
    pub id: String,
    /// `Title` property (`Name` in some bindings).
    pub title: String,
    /// Theme icon name, or a resolved fallback.
    pub icon_name: String,
    /// Absolute file path resolved from `IconThemePath` or `IconPixmap`.
    pub icon_path: Option<String>,
    /// `Status` property (`Passive`, `Active`, `NeedsAttention`).
    pub status: String,
    /// Whether the current status asks for attention.
    pub attention: bool,
    /// Optional tooltip text parsed from `ToolTip`.
    pub tooltip: Option<String>,
    /// Whether activating the item should invoke `ContextMenu` instead.
    pub item_is_menu: bool,
    /// Object path exporting `com.canonical.dbusmenu`, when the item has one.
    pub menu: Option<String>,
}

/// One row of an application-exported `com.canonical.dbusmenu` menu.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MenuEntry {
    /// D-Bus menu item id passed back to `Event`.
    pub id: i32,
    /// Visible row text.
    pub label: String,
    /// Whether the row can be activated.
    pub enabled: bool,
    /// Whether the row should be displayed at all.
    pub visible: bool,
    /// `type=separator` row.
    pub separator: bool,
    /// `checkmark` or `radio` for toggle rows.
    pub toggle_type: Option<String>,
    /// `0` unchecked, `1` checked, `-1`/other indeterminate.
    pub toggle_state: i32,
    /// Optional themed icon name.
    pub icon_name: Option<String>,
    /// Nested rows when the entry owns a submenu.
    pub children: Vec<MenuEntry>,
}

impl MenuEntry {
    /// Whether this entry opens a submenu rather than firing a command.
    #[must_use]
    pub fn is_submenu(&self) -> bool {
        !self.children.is_empty()
    }

    /// Whether a toggle row should paint the checked indicator.
    #[must_use]
    pub fn is_checked(&self) -> bool {
        self.toggle_type.is_some() && self.toggle_state == 1
    }

    /// Whether activating this row should reveal the application window.
    ///
    /// StatusNotifierItem has no standard "show window" role: applications
    /// export a plain command row (`Show Serein`, `Open`, `Restore`, ...).
    /// Matching the leading verb lets the shell restore a window the
    /// application minimized itself without treating `Mute`, `Minimize`,
    /// `Restart` or `Quit` as reveal actions.
    #[must_use]
    pub fn opens_window(&self) -> bool {
        if self.separator
            || !self.enabled
            || self.is_submenu()
            || self.toggle_type.is_some()
        {
            return false;
        }
        let label = self.label.trim().to_ascii_lowercase();
        if label.is_empty() {
            return false;
        }
        let phrase = |text: &str| {
            label == text
                || label
                    .strip_prefix(text)
                    .is_some_and(|rest| rest.starts_with(char::is_whitespace))
        };
        if phrase("bring to front") {
            return true;
        }
        matches!(
            label.split_whitespace().next(),
            Some("show" | "open" | "restore" | "unminimize" | "activate" | "present" | "focus" | "raise")
        )
    }

    /// Whether this row is the application's explicit hide-to-tray action.
    ///
    /// Only the app's own `Minimize`/`Hide` row qualifies. A compositor
    /// minimize, the window's close button, and every other minimized tray app
    /// stay in the taskbar: treating `minimized` alone as tray-only would make
    /// ordinary minimizes disappear.
    #[must_use]
    pub fn hides_window(&self) -> bool {
        if self.separator
            || !self.enabled
            || self.is_submenu()
            || self.toggle_type.is_some()
        {
            return false;
        }
        let label = self.label.trim().to_ascii_lowercase();
        matches!(
            label.split_whitespace().next(),
            Some("minimize" | "minimise" | "hide")
        )
    }

    /// Whether activating this row only completes after the window is shown.
    ///
    /// Serein queues `Quit Serein` while minimized but does not run it until
    /// its tray item is activated (the same path as a tray left-click). The
    /// shell therefore re-activates/restores the window after this row, while
    /// still letting the application own any confirmation dialog or veto.
    #[must_use]
    pub fn activates_when_hidden(&self) -> bool {
        if self.separator
            || !self.enabled
            || self.is_submenu()
            || self.toggle_type.is_some()
        {
            return false;
        }
        let label = self.label.trim().to_ascii_lowercase();
        if label.starts_with("close to tray") {
            return false;
        }
        matches!(
            label.split_whitespace().next(),
            Some("quit" | "exit" | "close" | "restart" | "shutdown")
        ) || label.starts_with("log out")
            || label.starts_with("sign out")
    }
}

/// A menu snapshot fetched from an application's exported menu.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Menu {
    /// Item key the menu belongs to.
    pub key: String,
    /// Top-level rows, already ordered as the application sent them.
    pub entries: Vec<MenuEntry>,
}

struct RegisteredItem {
    address: ItemAddress,
    /// Unique bus owner, resolved for well-known-name registrations.
    owner: Option<String>,
    item: Item,
}

/// Pure item table, independent of a bus connection so removal and updates can
/// be unit-tested directly.
#[derive(Default)]
struct Registry {
    items: BTreeMap<String, RegisteredItem>,
}

impl Registry {
    fn register(&mut self, address: ItemAddress, owner: Option<String>) -> bool {
        let key = address.key();
        if let Some(existing) = self.items.get_mut(&key) {
            if owner.is_some() {
                existing.owner = owner;
            }
            return false;
        }
        let item = Item {
            key: key.clone(),
            id: String::new(),
            title: String::new(),
            icon_name: "application-x-executable".to_string(),
            icon_path: None,
            status: "Active".to_string(),
            attention: false,
            tooltip: None,
            item_is_menu: false,
            menu: None,
        };
        self.items.insert(
            key,
            RegisteredItem {
                address,
                owner,
                item,
            },
        );
        true
    }

    fn address(&self, key: &str) -> Option<ItemAddress> {
        self.items.get(key).map(|entry| entry.address.clone())
    }

    #[cfg(test)]
    fn contains(&self, key: &str) -> bool {
        self.items.contains_key(key)
    }

    fn set_owner(&mut self, key: &str, owner: String) -> bool {
        let Some(entry) = self.items.get_mut(key) else {
            return false;
        };
        if entry.owner.as_deref() == Some(owner.as_str()) {
            return false;
        }
        entry.owner = Some(owner);
        true
    }

    /// Updates the unique owner of every item registered under `bus_name`.
    fn set_owner_by_bus(&mut self, bus_name: &str, owner: String) -> Vec<String> {
        let mut changed = Vec::new();
        for (key, entry) in &mut self.items {
            if entry.address.bus_name == bus_name && entry.owner.as_deref() != Some(owner.as_str()) {
                entry.owner = Some(owner.clone());
                changed.push(key.clone());
            }
        }
        changed
    }

    /// Replaces an item's properties, returning its previous icon path.
    fn replace_item(&mut self, item: Item) -> Option<Option<String>> {
        let entry = self.items.get_mut(&item.key)?;
        let old_icon = entry.item.icon_path.clone();
        entry.item = item;
        Some(old_icon)
    }

    /// Removes every item whose destination or resolved owner is `bus_name`.
    fn remove_by_bus(&mut self, bus_name: &str) -> Vec<RegisteredItem> {
        let keys: Vec<String> = self
            .items
            .iter()
            .filter(|(_, entry)| {
                entry.address.bus_name == bus_name
                    || entry.owner.as_deref() == Some(bus_name)
            })
            .map(|(key, _)| key.clone())
            .collect();
        keys.into_iter()
            .filter_map(|key| self.items.remove(&key))
            .collect()
    }

    fn keys(&self) -> Vec<String> {
        self.items.keys().cloned().collect()
    }

    fn list(&self) -> Vec<Item> {
        self.items.values().map(|entry| entry.item.clone()).collect()
    }

    fn find_by_sender(&self, sender: &str, path: &str) -> Vec<String> {
        self.items
            .iter()
            .filter(|(_, entry)| {
                (entry.address.bus_name == sender
                    || entry.owner.as_deref() == Some(sender))
                    && entry.address.object_path == path
            })
            .map(|(key, _)| key.clone())
            .collect()
    }
}

struct Shared {
    connection: gio::DBusConnection,
    registry: RefCell<Registry>,
    on_change: Rc<dyn Fn(Vec<Item>)>,
}

/// A running StatusNotifierWatcher.
///
/// Dropping it unregisters the object, releases the well-known name, removes
/// signal subscriptions, and cleans generated pixmap files.
pub struct Service {
    connection: gio::DBusConnection,
    _node: gio::DBusNodeInfo,
    shared: Rc<Shared>,
    registration: Option<gio::RegistrationId>,
    owner: Option<gio::OwnerId>,
    _subscriptions: Vec<gio::SignalSubscription>,
}

impl Service {
    /// Starts the watcher and reports every item-list change to `on_change`.
    ///
    /// Returns `None` when the shell must stay off the bus (mock/self-test/
    /// verify harnesses) or when no session bus is reachable.
    pub fn start(on_change: impl Fn(Vec<Item>) + 'static) -> Option<Self> {
        if !Self::should_serve() {
            return None;
        }
        let connection = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE).ok()?;
        let node = gio::DBusNodeInfo::for_xml(WATCHER_XML).ok()?;
        let interface = node.lookup_interface(WATCHER_INTERFACE)?;

        let shared = Rc::new(Shared {
            connection: connection.clone(),
            registry: RefCell::new(Registry::default()),
            on_change: Rc::new(on_change),
        });

        // Export before owning the name so a client that sees the name appear
        // always finds the interface ready.
        let method_shared = shared.clone();
        let property_shared = shared.clone();
        let registration = connection
            .register_object(OBJECT_PATH, &interface)
            .method_call(move |_connection, sender, _path, _interface, method, params, invocation| {
                match method {
                    "RegisterStatusNotifierItem" => {
                        let Some(service) = params.child_value(0).get::<String>() else {
                            invocation.return_error(
                                gio::IOErrorEnum::InvalidArgument,
                                "RegisterStatusNotifierItem expects a service string",
                            );
                            return;
                        };
                        let Some(address) = parse_service(&service, sender.unwrap_or("")) else {
                            invocation.return_error(
                                gio::IOErrorEnum::InvalidArgument,
                                "service must be a bus name or object path",
                            );
                            return;
                        };
                        invocation.return_value(None);
                        method_shared.register_item(address);
                    }
                    "RegisterStatusNotifierHost" => {
                        if params.n_children() == 0
                            || params.child_value(0).get::<String>().is_none()
                        {
                            invocation.return_error(
                                gio::IOErrorEnum::InvalidArgument,
                                "RegisterStatusNotifierHost expects a service string",
                            );
                            return;
                        }
                        invocation.return_value(None);
                        emit_watcher_signal(
                            &method_shared.connection,
                            "StatusNotifierHostRegistered",
                            None,
                        );
                    }
                    other => {
                        invocation.return_error(
                            gio::IOErrorEnum::NotSupported,
                            &format!("{other} is not implemented"),
                        );
                    }
                }
            })
            .property(move |_connection, _sender, _path, _interface, property| {
                match property {
                    "RegisteredStatusNotifierItems" => {
                        property_shared.registry.borrow().keys().to_variant()
                    }
                    "IsStatusNotifierHostRegistered" => true.to_variant(),
                    "ProtocolVersion" => 0i32.to_variant(),
                    _ => glib::Variant::from(()),
                }
            })
            .build()
            .ok()?;

        let mut subscriptions = Vec::new();

        // A process exit (or well-known name owner change) arrives here.
        let name_shared = shared.clone();
        subscriptions.push(connection.subscribe_to_signal(
            Some(DBUS_INTERFACE),
            Some(DBUS_INTERFACE),
            Some("NameOwnerChanged"),
            None,
            None,
            gio::DBusSignalFlags::NONE,
            move |signal| {
                if signal.parameters.n_children() < 3 {
                    return;
                }
                let Some(name) = signal.parameters.child_value(0).get::<String>() else {
                    return;
                };
                let Some(new_owner) = signal.parameters.child_value(2).get::<String>() else {
                    return;
                };
                if new_owner.is_empty() {
                    name_shared.remove_by_bus(&name);
                } else {
                    let keys = name_shared
                        .registry
                        .borrow_mut()
                        .set_owner_by_bus(&name, new_owner);
                    for key in keys {
                        name_shared.query_properties(&key);
                    }
                }
            },
        ));

        // NewIcon / NewStatus / NewTitle / NewAttentionIcon / NewToolTip.
        let item_shared = shared.clone();
        subscriptions.push(connection.subscribe_to_signal(
            None,
            Some(ITEM_INTERFACE),
            None,
            None,
            None,
            gio::DBusSignalFlags::NONE,
            move |signal| {
                if !matches!(
                    signal.signal_name,
                    "NewIcon" | "NewStatus" | "NewTitle" | "NewAttentionIcon" | "NewToolTip"
                ) {
                    return;
                }
                for key in item_shared
                    .registry
                    .borrow()
                    .find_by_sender(signal.sender_name, signal.object_path)
                {
                    item_shared.query_properties(&key);
                }
            },
        ));

        // Some toolkits update SNI properties through PropertiesChanged only.
        let props_shared = shared.clone();
        subscriptions.push(connection.subscribe_to_signal(
            None,
            Some(PROPERTIES_INTERFACE),
            Some("PropertiesChanged"),
            None,
            None,
            gio::DBusSignalFlags::NONE,
            move |signal| {
                if signal.parameters.n_children() < 1 {
                    return;
                }
                let interface: Option<String> = signal.parameters.child_value(0).get();
                if interface.as_deref() != Some(ITEM_INTERFACE) {
                    return;
                }
                for key in props_shared
                    .registry
                    .borrow()
                    .find_by_sender(signal.sender_name, signal.object_path)
                {
                    props_shared.query_properties(&key);
                }
            },
        ));

        let owner = gio::bus_own_name_on_connection(
            &connection,
            BUS_NAME,
            gio::BusNameOwnerFlags::NONE,
            |_connection, _name| {},
            |_connection, _name| {},
        );

        Some(Self {
            connection,
            _node: node,
            shared,
            registration: Some(registration),
            owner: Some(owner),
            _subscriptions: subscriptions,
        })
    }

    /// Whether this process should own the watcher name.
    ///
    /// Tests and harnesses stay off the bus unless explicitly opted in so a
    /// test run never steals the live desktop's watcher name.
    #[must_use]
    pub fn should_serve() -> bool {
        match std::env::var("DELIMA_SNI_DBUS").ok().as_deref() {
            Some("0") | Some("off") | Some("false") => false,
            Some("1") | Some("on") | Some("true") => true,
            Some(_) => true,
            None => !cfg!(test) && !delima_system::mock(),
        }
    }

    /// Registered item keys, in bus-order for stable UI output.
    #[must_use]
    pub fn registered(&self) -> Vec<String> {
        self.shared.registry.borrow().keys()
    }

    /// Current item snapshot.
    #[must_use]
    pub fn items(&self) -> Vec<Item> {
        self.shared.registry.borrow().list()
    }

    /// Calls `Activate(x, y)` (or `ContextMenu(x, y)` for menu-only items) on
    /// the registered item addressed by `key`.
    pub fn activate(&self, key: &str, x: i32, y: i32) {
        let (address, context_menu) = {
            let registry = self.shared.registry.borrow();
            let Some(entry) = registry.items.get(key) else {
                return;
            };
            (entry.address.clone(), entry.item.item_is_menu)
        };
        self.call_item(&address, activation_method(context_menu), x, y);
    }

    /// Calls `ContextMenu(x, y)` on the registered item addressed by `key`.
    pub fn context_menu(&self, key: &str, x: i32, y: i32) {
        let Some(address) = self.shared.registry.borrow().address(key) else {
            return;
        };
        self.call_item(&address, "ContextMenu", x, y);
    }

    /// Fetches the application-exported `com.canonical.dbusmenu` layout for
    /// `key`, or reports `None` when the item has no usable D-Bus menu.
    ///
    /// `AboutToShow` runs before `GetLayout` so applications that build their
    /// rows lazily see the same open sequence a native host performs. Its
    /// boolean reply is not treated as a veto: several toolkits return `false`
    /// for the virtual root id while still exporting a populated layout (Serein
    /// does exactly that). Only a missing path, a failed/empty layout is
    /// reported as `None`, which makes the caller fall back to the item's own
    /// `ContextMenu` popup.
    pub fn request_menu(&self, key: &str, on_menu: impl Fn(Option<Menu>) + 'static) {
        let (address, menu_path) = {
            let registry = self.shared.registry.borrow();
            let Some(entry) = registry.items.get(key) else {
                on_menu(None);
                return;
            };
            (entry.address.clone(), entry.item.menu.clone())
        };
        let Some(menu_path) = menu_path else {
            on_menu(None);
            return;
        };
        let key = key.to_string();
        let connection = self.connection.clone();
        let destination = address.bus_name.clone();
        let first_destination = destination.clone();
        let about_path = menu_path.clone();
        self.connection.call(
            Some(&first_destination),
            &menu_path,
            DBUSMENU_INTERFACE,
            "AboutToShow",
            Some(&(0i32,).to_variant()),
            Some(glib::VariantTy::new("(b)").expect("valid type")),
            gio::DBusCallFlags::NO_AUTO_START,
            // A menu that cannot answer promptly falls back to the item's own
            // popup instead of leaving the click unanswered for D-Bus' default.
            2_000,
            gio::Cancellable::NONE,
            move |_result| {
                // The reply only means the application finished preparing the
                // menu; its boolean is not a veto (see the method docs).
                let layout_destination = destination.clone();
                let layout_path = about_path.clone();
                connection.call(
                    Some(&layout_destination),
                    &layout_path,
                    DBUSMENU_INTERFACE,
                    "GetLayout",
                    Some(&(0i32, -1i32, Vec::<String>::new()).to_variant()),
                    Some(glib::VariantTy::new("(u(ia{sv}av))").expect("valid type")),
                    gio::DBusCallFlags::NO_AUTO_START,
                    2_000,
                    gio::Cancellable::NONE,
                    move |result| {
                        let menu = result
                            .ok()
                            .and_then(|reply| menu_from_layout(&key, &reply))
                            .filter(|menu| !menu.entries.is_empty());
                        on_menu(menu);
                    },
                );
            },
        );
    }

    /// Sends one `Event` back to the application's exported menu.
    pub fn send_menu_event(&self, key: &str, item_id: i32, event: &str) {
        let (address, menu_path) = {
            let registry = self.shared.registry.borrow();
            let Some(entry) = registry.items.get(key) else {
                return;
            };
            (entry.address.clone(), entry.item.menu.clone())
        };
        let Some(menu_path) = menu_path else {
            return;
        };
        let event = event.to_string();
        let event_for_log = event.clone();
        let destination = address.bus_name.clone();
        let menu_path_for_log = menu_path.clone();
        self.connection.call(
            Some(&destination),
            &menu_path,
            DBUSMENU_INTERFACE,
            "Event",
            Some(&(item_id, event, 0i32.to_variant(), 0u32).to_variant()),
            None,
            gio::DBusCallFlags::NO_AUTO_START,
            -1,
            gio::Cancellable::NONE,
            move |result| {
                if let Err(error) = result {
                    eprintln!(
                        "delima-shell: tray menu {event_for_log} on {menu_path_for_log} failed: {error}"
                    );
                }
            },
        );
    }

    fn call_item(&self, address: &ItemAddress, method: &str, x: i32, y: i32) {
        let method_name = method.to_string();
        let destination = address.bus_name.clone();
        let path = address.object_path.clone();
        let path_for_log = path.clone();
        self.connection.call(
            Some(&destination),
            &path,
            ITEM_INTERFACE,
            method,
            Some(&(x, y).to_variant()),
            None,
            gio::DBusCallFlags::NO_AUTO_START,
            -1,
            gio::Cancellable::NONE,
            move |result| {
                if let Err(error) = result {
                    eprintln!(
                        "delima-shell: tray {method_name} on {path_for_log} failed: {error}"
                    );
                }
            },
        );
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        if let Some(owner) = self.owner.take() {
            gio::bus_unown_name(owner);
        }
        if let Some(registration) = self.registration.take() {
            let _ = self.connection.unregister_object(registration);
        }
        let registry = self.shared.registry.borrow();
        for entry in registry.items.values() {
            cleanup_generated_icon(entry.item.icon_path.as_deref());
        }
    }
}

impl Shared {
    fn register_item(self: &Rc<Self>, address: ItemAddress) {
        let key = address.key();
        let owner = if address.bus_name.starts_with(':') {
            Some(address.bus_name.clone())
        } else {
            None
        };
        let added = self.registry.borrow_mut().register(address.clone(), owner);
        if added {
            emit_watcher_signal(
                &self.connection,
                "StatusNotifierItemRegistered",
                Some(&(key.clone(),).to_variant()),
            );
            self.notify_changed();
        }
        self.query_properties(&key);
        if !address.bus_name.starts_with(':') {
            let shared = Rc::clone(self);
            let bus_name = address.bus_name.clone();
            let owner_key = key.clone();
            self.connection.call(
                Some(DBUS_INTERFACE),
                DBUS_PATH,
                DBUS_INTERFACE,
                "GetNameOwner",
                Some(&(bus_name,).to_variant()),
                Some(glib::VariantTy::new("(s)").expect("valid type")),
                gio::DBusCallFlags::NONE,
                1000,
                gio::Cancellable::NONE,
                move |result| {
                    let Ok(reply) = result else {
                        return;
                    };
                    let Some(owner) = reply.child_value(0).get::<String>() else {
                        return;
                    };
                    shared.registry.borrow_mut().set_owner(&owner_key, owner);
                },
            );
        }
    }

    fn query_properties(self: &Rc<Self>, key: &str) {
        let Some(address) = self.registry.borrow().address(key) else {
            return;
        };
        let shared = Rc::clone(self);
        let key = key.to_string();
        self.connection.call(
            Some(&address.bus_name),
            &address.object_path,
            PROPERTIES_INTERFACE,
            "GetAll",
            Some(&(ITEM_INTERFACE,).to_variant()),
            Some(glib::VariantTy::new("(a{sv})").expect("valid type")),
            gio::DBusCallFlags::NO_AUTO_START,
            -1,
            gio::Cancellable::NONE,
            move |result| {
                let Ok(reply) = result else {
                    return;
                };
                let item = item_from_properties(&key, &reply.child_value(0));
                shared.update_item(item);
            },
        );
    }

    fn update_item(&self, item: Item) {
        let new_icon = item.icon_path.clone();
        let old_icon = self.registry.borrow_mut().replace_item(item);
        match old_icon {
            Some(old_icon) => {
                if old_icon != new_icon {
                    cleanup_generated_icon(old_icon.as_deref());
                }
                self.notify_changed();
            }
            None => {
                // The item was removed while its property query was in flight.
                cleanup_generated_icon(new_icon.as_deref());
            }
        }
    }

    fn remove_by_bus(&self, bus_name: &str) {
        let removed = self.registry.borrow_mut().remove_by_bus(bus_name);
        if removed.is_empty() {
            return;
        }
        for entry in &removed {
            cleanup_generated_icon(entry.item.icon_path.as_deref());
            emit_watcher_signal(
                &self.connection,
                "StatusNotifierItemUnregistered",
                Some(&(entry.item.key.clone(),).to_variant()),
            );
        }
        self.notify_changed();
    }

    fn notify_changed(&self) {
        let items = self.registry.borrow().list();
        (self.on_change)(items);
    }
}

fn emit_watcher_signal(
    connection: &gio::DBusConnection,
    member: &str,
    parameters: Option<&glib::Variant>,
) {
    let _ = connection.emit_signal(
        None,
        OBJECT_PATH,
        WATCHER_INTERFACE,
        member,
        parameters,
    );
}

/// SNI method a primary click must invoke for this item.
///
/// `ItemIsMenu` means the item has no independent window to activate, so the
/// click opens its menu instead; that behavior predates D-Bus menu rendering and
/// must survive it.
fn activation_method(item_is_menu: bool) -> &'static str {
    if item_is_menu { "ContextMenu" } else { "Activate" }
}

/// Reduces a `GetAll` property dictionary to a display-ready [`Item`].
fn item_from_properties(key: &str, properties: &glib::Variant) -> Item {
    let dict = glib::VariantDict::new(Some(properties));
    let text = |name: &str| -> Option<String> {
        dict.lookup::<String>(name)
            .ok()
            .flatten()
            .filter(|value| !value.trim().is_empty())
    };
    let id = text("Id").unwrap_or_default();
    let title = text("Title").unwrap_or_default();
    let status = text("Status").unwrap_or_else(|| "Active".to_string());
    let attention = status == "NeedsAttention";
    let icon_name = text("IconName").unwrap_or_default();
    let attention_icon = text("AttentionIconName").unwrap_or_default();
    let chosen_icon = if attention && !attention_icon.is_empty() {
        attention_icon
    } else {
        icon_name
    };
    let theme_path = text("IconThemePath").unwrap_or_default();
    let icon_pixmap = dict.lookup_value("IconPixmap", None);
    let attention_pixmap = dict.lookup_value("AttentionIconPixmap", None);
    let chosen_pixmap = if attention {
        attention_pixmap.as_ref().or(icon_pixmap.as_ref())
    } else {
        icon_pixmap.as_ref()
    };
    let (icon_name, icon_path) =
        resolve_icon(key, &id, &chosen_icon, &theme_path, chosen_pixmap);
    let tooltip = dict
        .lookup_value("ToolTip", None)
        .and_then(|value| tooltip_text(&value));
    let item_is_menu = dict
        .lookup::<bool>("ItemIsMenu")
        .ok()
        .flatten()
        .unwrap_or(false);
    let menu = text("Menu")
        .filter(|path| path != NO_DBUSMENU && valid_object_path(path));

    Item {
        key: key.to_string(),
        id,
        title,
        icon_name,
        icon_path,
        status,
        attention,
        tooltip,
        item_is_menu,
        menu,
    }
}

/// Reduces a `GetLayout` reply to the rows the Side Panel renders.
fn menu_from_layout(key: &str, reply: &glib::Variant) -> Option<Menu> {
    if reply.n_children() < 2 {
        return None;
    }
    let root = reply.child_value(1);
    if root.n_children() < 3 {
        return None;
    }
    Some(Menu {
        key: key.to_string(),
        entries: menu_children(&root.child_value(2)),
    })
}

fn menu_children(children: &glib::Variant) -> Vec<MenuEntry> {
    if !children.is_container() {
        return Vec::new();
    }
    (0..children.n_children())
        .filter_map(|index| menu_entry(&children.child_value(index)))
        .collect()
}

/// Parses one `(ia{sv}av)` row. Array elements arrive as variants in some
/// bindings and as bare structs in others, so both shapes are accepted.
fn menu_entry(value: &glib::Variant) -> Option<MenuEntry> {
    let owned;
    let entry = if value.is_type(glib::VariantTy::VARIANT) {
        owned = value.child_value(0);
        &owned
    } else {
        value
    };
    if entry.n_children() < 3 {
        return None;
    }
    let id = entry.child_value(0).get::<i32>()?;
    let dict = glib::VariantDict::new(Some(&entry.child_value(1)));
    let text = |name: &str| -> Option<String> {
        dict.lookup::<String>(name)
            .ok()
            .flatten()
            .filter(|value| !value.is_empty())
    };
    let kind = text("type");
    let separator = kind.as_deref() == Some("separator");
    let toggle_type = text("toggle-type")
        .filter(|kind| matches!(kind.as_str(), "checkmark" | "radio"));
    Some(MenuEntry {
        id,
        label: text("label").unwrap_or_default(),
        enabled: dict
            .lookup::<bool>("enabled")
            .ok()
            .flatten()
            .unwrap_or(true),
        visible: dict
            .lookup::<bool>("visible")
            .ok()
            .flatten()
            .unwrap_or(true),
        separator,
        toggle_type,
        toggle_state: dict
            .lookup::<i32>("toggle-state")
            .ok()
            .flatten()
            .unwrap_or(0),
        icon_name: text("icon-name"),
        children: menu_children(&entry.child_value(2)),
    })
}

/// Extracts a human-readable tooltip from `(sa(iiay)ss)`.
fn tooltip_text(tooltip: &glib::Variant) -> Option<String> {
    if !tooltip.is_container() || tooltip.n_children() < 4 {
        return None;
    }
    let title: String = tooltip.child_value(2).get().unwrap_or_default();
    let description: String = tooltip.child_value(3).get().unwrap_or_default();
    let title = title.trim();
    let description = description.trim();
    if !title.is_empty() {
        Some(title.to_string())
    } else if !description.is_empty() {
        Some(description.to_string())
    } else {
        None
    }
}

/// Resolves an SNI icon to either a file path (custom theme dir or pixmap) or
/// a themed icon name with a sensible fallback.
fn resolve_icon(
    key: &str,
    id: &str,
    icon_name: &str,
    icon_theme_path: &str,
    icon_pixmap: Option<&glib::Variant>,
) -> (String, Option<String>) {
    let raw_name = icon_name.trim();
    if raw_name.starts_with('/') && Path::new(raw_name).is_file() {
        return (
            fallback_theme_name(raw_name, id),
            Some(raw_name.to_string()),
        );
    }
    let theme_path = icon_theme_path.trim();
    if !theme_path.is_empty() && !raw_name.is_empty() {
        if let Some(path) = find_icon_in_theme(Path::new(theme_path), raw_name) {
            return (
                fallback_theme_name(raw_name, id),
                Some(path.to_string_lossy().into_owned()),
            );
        }
    }
    if let Some(pixmap) = icon_pixmap {
        if let Some(path) = write_pixmap_icon(key, pixmap) {
            return (fallback_theme_name(raw_name, id), Some(path));
        }
    }
    (fallback_theme_name(raw_name, id), None)
}

fn fallback_theme_name(icon_name: &str, id: &str) -> String {
    let icon = icon_name.trim();
    if !icon.is_empty() && !icon.contains('/') {
        let stripped = match icon.rsplit_once('.') {
            Some((stem, extension))
                if matches!(extension, "png" | "svg" | "xpm") && !stem.is_empty() =>
            {
                stem
            }
            _ => icon,
        };
        return stripped.to_string();
    }
    let id = id.trim();
    if !id.is_empty() {
        let normalized = id.to_ascii_lowercase().replace([' ', '/'], "-");
        if !normalized.is_empty() && normalized.chars().any(char::is_alphanumeric) {
            return normalized;
        }
    }
    "application-x-executable".to_string()
}

/// Searches an application-provided `IconThemePath` for `icon_name`.
///
/// Runtime tray directories are often flat (`/tmp/.../steam.png`) or a shallow
/// hicolor tree (`.../hicolor/48x48/apps/steam.png`), so direct lookup runs
/// first and a bounded recursive walk covers themed layouts.
fn find_icon_in_theme(theme_path: &Path, icon_name: &str) -> Option<PathBuf> {
    if theme_path.is_file() {
        return Some(theme_path.to_path_buf());
    }
    let base_name = icon_name.rsplit('/').next().unwrap_or(icon_name).trim();
    if base_name.is_empty() {
        return None;
    }
    let mut names = Vec::new();
    if Path::new(base_name).extension().is_some() {
        names.push(base_name.to_string());
    } else {
        for extension in ["png", "svg", "xpm"] {
            names.push(format!("{base_name}.{extension}"));
        }
        names.push(base_name.to_string());
    }
    for name in &names {
        let candidate = theme_path.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    let mut budget = 500usize;
    find_icon_recursive(theme_path, &names, 4, &mut budget)
}

fn find_icon_recursive(
    dir: &Path,
    names: &[String],
    depth: u8,
    budget: &mut usize,
) -> Option<PathBuf> {
    if depth == 0 || *budget == 0 {
        return None;
    }
    let entries = std::fs::read_dir(dir).ok()?;
    let mut directories = Vec::new();
    for entry in entries.flatten() {
        if *budget == 0 {
            break;
        }
        *budget -= 1;
        let path = entry.path();
        if names
            .iter()
            .any(|name| entry.file_name() == std::ffi::OsStr::new(name.as_str()))
            && path.is_file()
        {
            return Some(path);
        }
        if depth > 1 && path.is_dir() {
            directories.push(path);
        }
    }
    for directory in directories {
        if let Some(found) = find_icon_recursive(&directory, names, depth - 1, budget) {
            return Some(found);
        }
    }
    None
}

/// Parses `a(iiay)` and returns the largest valid ARGB32 pixmap.
fn largest_icon_pixmap(variant: &glib::Variant) -> Option<(u32, u32, Vec<u8>)> {
    if !variant.is_container() {
        return None;
    }
    let mut best: Option<(u32, u32, Vec<u8>)> = None;
    for index in 0..variant.n_children() {
        let entry = variant.child_value(index);
        if !entry.is_container() || entry.n_children() < 3 {
            continue;
        }
        let Some(width) = entry.child_value(0).get::<i32>() else {
            continue;
        };
        let Some(height) = entry.child_value(1).get::<i32>() else {
            continue;
        };
        let Some(data) = entry.child_value(2).get::<Vec<u8>>() else {
            continue;
        };
        if width <= 0 || height <= 0 {
            continue;
        }
        let width = width as u32;
        let height = height as u32;
        let expected = width as usize * height as usize * 4;
        if data.len() < expected {
            continue;
        }
        let area = width as usize * height as usize;
        let replace = best
            .as_ref()
            .is_none_or(|(best_w, best_h, _)| area > *best_w as usize * *best_h as usize);
        if replace {
            best = Some((width, height, data));
        }
    }
    best
}

fn write_pixmap_icon(key: &str, pixmap_variant: &glib::Variant) -> Option<String> {
    let (width, height, argb) = largest_icon_pixmap(pixmap_variant)?;
    let png = encode_argb_png(width, height, &argb)?;
    let directory = generated_icon_dir();
    std::fs::create_dir_all(&directory).ok()?;
    let name = format!("{:016x}.png", fnv1a(key));
    let path = directory.join(name);
    std::fs::write(&path, png).ok()?;
    Some(path.to_string_lossy().into_owned())
}

fn generated_icon_dir() -> PathBuf {
    std::env::temp_dir().join("delima-shell-sni")
}

fn cleanup_generated_icon(path: Option<&str>) {
    let Some(path) = path else {
        return;
    };
    let path = Path::new(path);
    if path.parent() == Some(generated_icon_dir().as_path()) {
        let _ = std::fs::remove_file(path);
    }
}

fn fnv1a(input: &str) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in input.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Encodes a network-order ARGB32 pixmap as an uncompressed PNG.
///
/// Stored deflate blocks keep this dependency-free; tray icons are tiny, so
/// the larger file never matters and GTK loads the result as an ordinary PNG.
fn encode_argb_png(width: u32, height: u32, argb: &[u8]) -> Option<Vec<u8>> {
    if width == 0 || height == 0 || width > 4096 || height > 4096 {
        return None;
    }
    let pixel_count = width as usize * height as usize;
    if argb.len() < pixel_count * 4 {
        return None;
    }
    let stride = width as usize * 4;
    let mut raw = Vec::with_capacity((stride + 1) * height as usize);
    for row in 0..height as usize {
        raw.push(0); // filter: None
        let start = row * stride;
        for pixel in 0..width as usize {
            let index = start + pixel * 4;
            let a = argb[index];
            let r = argb[index + 1];
            let g = argb[index + 2];
            let b = argb[index + 3];
            raw.extend_from_slice(&[r, g, b, a]);
        }
    }

    let mut zlib = Vec::with_capacity(raw.len() + 32);
    zlib.extend_from_slice(&[0x78, 0x01]);
    let mut offset = 0usize;
    while offset < raw.len() {
        let chunk = (raw.len() - offset).min(65_535);
        let last = offset + chunk == raw.len();
        zlib.push(u8::from(last));
        let length = chunk as u16;
        zlib.extend_from_slice(&length.to_le_bytes());
        zlib.extend_from_slice(&(!length).to_le_bytes());
        zlib.extend_from_slice(&raw[offset..offset + chunk]);
        offset += chunk;
    }
    zlib.extend_from_slice(&adler32(&raw).to_be_bytes());

    let mut png = Vec::with_capacity(zlib.len() + 64);
    png.extend_from_slice(&[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]);
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
    write_png_chunk(&mut png, b"IHDR", &ihdr);
    write_png_chunk(&mut png, b"IDAT", &zlib);
    write_png_chunk(&mut png, b"IEND", &[]);
    Some(png)
}

fn write_png_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let crc = crc32_update(crc32_update(0, kind), data);
    out.extend_from_slice(&crc.to_be_bytes());
}

fn crc32_update(mut crc: u32, bytes: &[u8]) -> u32 {
    crc = !crc;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

fn adler32(bytes: &[u8]) -> u32 {
    let mut a = 1u32;
    let mut b = 0u32;
    for &byte in bytes {
        a = (a + u32::from(byte)) % 65_521;
        b = (b + a) % 65_521;
    }
    (b << 16) | a
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_names_resolve_to_bus_and_default_path() {
        let unique = parse_service(":1.42", ":1.99").expect("unique bus name");
        assert_eq!(unique.bus_name, ":1.42");
        assert_eq!(unique.object_path, DEFAULT_ITEM_PATH);
        assert_eq!(unique.key(), ":1.42");

        let well_known =
            parse_service("org.kde.StatusNotifierItem-1234-1", ":1.99").expect("well-known");
        assert_eq!(well_known.bus_name, "org.kde.StatusNotifierItem-1234-1");
        assert_eq!(well_known.object_path, DEFAULT_ITEM_PATH);
        assert_eq!(well_known.key(), "org.kde.StatusNotifierItem-1234-1");
    }

    #[test]
    fn object_paths_pair_with_the_sender_bus_name() {
        let address = parse_service("/org/ayatana/NotificationItem/steam/Menu", ":1.42")
            .expect("path registration");
        assert_eq!(address.bus_name, ":1.42");
        assert_eq!(address.object_path, "/org/ayatana/NotificationItem/steam/Menu");
        assert_eq!(
            address.key(),
            ":1.42/org/ayatana/NotificationItem/steam/Menu"
        );

        // Combined `bus/path` form keeps the custom path.
        let combined =
            parse_service(":1.50/StatusNotifierItem", ":1.42").expect("combined form");
        assert_eq!(combined.bus_name, ":1.50");
        assert_eq!(combined.object_path, DEFAULT_ITEM_PATH);
        assert_eq!(combined.key(), ":1.50");
    }

    #[test]
    fn empty_or_malformed_registrations_are_rejected() {
        assert!(parse_service("", ":1.42").is_none());
        assert!(parse_service("   ", ":1.42").is_none());
        assert!(parse_service("/StatusNotifierItem", "").is_none());
        assert!(parse_service("bad name", ":1.42").is_none());
        assert!(parse_service("/bad path!", ":1.42").is_none());
    }

    #[test]
    fn registry_tracks_and_removes_both_registration_forms() {
        let mut registry = Registry::default();
        let unique = parse_service(":1.42", ":1.99").expect("unique");
        let custom = parse_service("/org/ayatana/NotificationItem/steam/Menu", ":1.43")
            .expect("custom path");
        let well_known =
            parse_service("org.kde.StatusNotifierItem-123-1", ":1.99").expect("well-known");

        assert!(registry.register(unique.clone(), Some(":1.42".into())));
        assert!(!registry.register(unique.clone(), None), "duplicate ignored");
        assert!(registry.register(custom.clone(), Some(":1.43".into())));
        assert!(registry.register(well_known.clone(), None));
        assert_eq!(
            registry.keys(),
            vec![
                ":1.42".to_string(),
                ":1.43/org/ayatana/NotificationItem/steam/Menu".to_string(),
                "org.kde.StatusNotifierItem-123-1".to_string(),
            ]
        );

        let removed = registry.remove_by_bus(":1.43");
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].address, custom);
        assert!(!registry.contains(":1.43/org/ayatana/NotificationItem/steam/Menu"));

        // A well-known item is removed when its resolved unique owner exits.
        let changed = registry.set_owner_by_bus("org.kde.StatusNotifierItem-123-1", ":1.77".into());
        assert_eq!(changed, vec!["org.kde.StatusNotifierItem-123-1".to_string()]);
        let removed = registry.remove_by_bus(":1.77");
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].address.bus_name, "org.kde.StatusNotifierItem-123-1");
        assert_eq!(registry.keys(), vec![":1.42".to_string()]);
    }

    #[test]
    fn needs_attention_uses_attention_icon_and_id_fallback() {
        let dict = glib::VariantDict::new(None);
        dict.insert("Id", "steam");
        dict.insert("Title", "Steam");
        dict.insert("IconName", "steam_tray");
        dict.insert("AttentionIconName", "steam_attention");
        dict.insert("Status", "NeedsAttention");
        let item = item_from_properties(":1.42", &dict.end());
        assert_eq!(item.id, "steam");
        assert_eq!(item.title, "Steam");
        assert_eq!(item.icon_name, "steam_attention");
        assert!(item.attention);

        let empty = glib::VariantDict::new(None);
        let item = item_from_properties(":1.42", &empty.end());
        assert_eq!(item.icon_name, "application-x-executable");

        let id_only = glib::VariantDict::new(None);
        id_only.insert("Id", "Steam");
        let item = item_from_properties(":1.42", &id_only.end());
        assert_eq!(item.icon_name, "steam");
    }

    #[test]
    fn menu_only_items_keep_context_menu_activation() {
        assert_eq!(activation_method(false), "Activate");
        assert_eq!(activation_method(true), "ContextMenu");
    }

    #[test]
    fn reveal_labels_are_distinct_from_state_and_lifecycle_rows() {
        let entry = |label: &str| MenuEntry {
            id: 1,
            label: label.into(),
            enabled: true,
            visible: true,
            separator: false,
            toggle_type: None,
            toggle_state: 0,
            icon_name: None,
            children: Vec::new(),
        };
        for label in [
            "Show Serein",
            "Open",
            "Restore Window",
            "Unminimize",
            "Activate",
            "Bring to front",
        ] {
            assert!(entry(label).opens_window(), "{label}");
        }
        for label in [
            "Minimize Serein",
            "Restart Serein",
            "Quit Serein",
            "Close",
            "Mute",
            "Deafen",
            "",
        ] {
            assert!(!entry(label).opens_window(), "{label}");
        }

        let mut checked = entry("Show");
        checked.toggle_type = Some("checkmark".into());
        checked.toggle_state = 1;
        assert!(!checked.opens_window(), "toggle rows never reveal");

        let mut disabled = entry("Open");
        disabled.enabled = false;
        assert!(!disabled.opens_window(), "disabled rows never reveal");
    }

    #[test]
    fn explicit_hide_and_lifecycle_rows_are_distinct() {
        let entry = |label: &str| MenuEntry {
            id: 1,
            label: label.into(),
            enabled: true,
            visible: true,
            separator: false,
            toggle_type: None,
            toggle_state: 0,
            icon_name: None,
            children: Vec::new(),
        };
        for label in ["Minimize Serein", "Hide", "Minimise to tray"] {
            assert!(entry(label).hides_window(), "{label}");
        }
        for label in ["Quit Serein", "Restart Serein", "Show Serein", ""] {
            assert!(!entry(label).hides_window(), "{label}");
        }
        for label in [
            "Quit Serein",
            "Exit",
            "Close",
            "Restart Serein",
            "Log out",
            "Sign out",
        ] {
            assert!(entry(label).activates_when_hidden(), "{label}");
        }
        for label in ["Close to tray", "Show Serein", "Minimize Serein"] {
            assert!(!entry(label).activates_when_hidden(), "{label}");
        }
        let mut toggle = entry("Quit");
        toggle.toggle_type = Some("checkmark".into());
        assert!(!toggle.hides_window());
        assert!(!toggle.activates_when_hidden());
        let mut disabled = entry("Minimize");
        disabled.enabled = false;
        assert!(!disabled.hides_window());
        assert!(!disabled.activates_when_hidden());
        assert!(!entry("Quit Serein").opens_window());
        assert!(!entry("Minimize Serein").opens_window());
    }

    #[test]
    fn exported_menu_path_is_read_from_item_properties() {
        let dict = glib::VariantDict::new(None);
        dict.insert("Menu", "/MenuBar");
        let item = item_from_properties(":1.42", &dict.end());
        assert_eq!(item.menu.as_deref(), Some("/MenuBar"));

        let sentinel = glib::VariantDict::new(None);
        sentinel.insert("Menu", "/NO_DBUSMENU");
        let item = item_from_properties(":1.42", &sentinel.end());
        assert_eq!(item.menu, None, "the sentinel path means no menu");

        let missing = glib::VariantDict::new(None);
        let item = item_from_properties(":1.42", &missing.end());
        assert_eq!(item.menu, None);
    }

    #[test]
    fn dbusmenu_layout_parses_labels_toggles_and_submenus() {
        let properties = |pairs: &[(&str, glib::Variant)]| {
            let dict = glib::VariantDict::new(None);
            for (key, value) in pairs {
                dict.insert_value(key, value);
            }
            dict.end()
        };
        let text = |value: &str| value.to_variant();
        let row = |id: i32, props: glib::Variant, children: Vec<glib::Variant>| {
            glib::Variant::tuple_from_iter([
                id.to_variant(),
                props,
                glib::Variant::array_from_iter::<glib::Variant>(children),
            ])
        };
        let wrapped = |row: glib::Variant| glib::Variant::from_variant(&row);
        let reply = glib::Variant::tuple_from_iter([
            1u32.to_variant(),
            row(
                0,
                properties(&[("children-display", text("submenu"))]),
                vec![
                    wrapped(row(
                        11,
                        properties(&[
                            ("enabled", false.to_variant()),
                            ("label", text("bknsehan")),
                        ]),
                        vec![],
                    )),
                    wrapped(row(12, properties(&[("type", text("separator"))]), vec![])),
                    wrapped(row(
                        13,
                        properties(&[("label", text("Show Serein"))]),
                        vec![],
                    )),
                    wrapped(row(
                        14,
                        properties(&[
                            ("label", text("Hidden")),
                            ("visible", false.to_variant()),
                        ]),
                        vec![],
                    )),
                    wrapped(row(
                        15,
                        properties(&[
                            ("label", text("Mute")),
                            ("toggle-state", 1i32.to_variant()),
                            ("toggle-type", text("checkmark")),
                        ]),
                        vec![],
                    )),
                    wrapped(row(
                        20,
                        properties(&[("label", text("More"))]),
                        vec![wrapped(row(
                            21,
                            properties(&[("label", text("Nested"))]),
                            vec![],
                        ))],
                    )),
                ],
            ),
        ]);
        let menu = menu_from_layout(":1.668", &reply).expect("menu");
        assert_eq!(menu.key, ":1.668");
        assert_eq!(menu.entries.len(), 6);

        assert_eq!(menu.entries[0].id, 11);
        assert_eq!(menu.entries[0].label, "bknsehan");
        assert!(!menu.entries[0].enabled);
        assert!(menu.entries[1].separator);
        assert_eq!(menu.entries[2].label, "Show Serein");
        assert!(menu.entries[2].enabled);
        assert!(!menu.entries[3].visible);

        let mute = &menu.entries[4];
        assert_eq!(mute.toggle_type.as_deref(), Some("checkmark"));
        assert!(mute.is_checked());
        assert!(!mute.is_submenu());

        let more = &menu.entries[5];
        assert!(more.is_submenu());
        assert_eq!(more.children[0].label, "Nested");
    }

    #[test]
    fn empty_or_malformed_menu_layouts_have_no_rows() {
        let empty = glib::Variant::parse(
            Some(glib::VariantTy::new("(u(ia{sv}av))").expect("layout type")),
            "(1, (0, @a{sv} {}, @av []))",
        )
        .expect("parse empty layout");
        let menu = menu_from_layout(":1.42", &empty).expect("menu");
        assert!(menu.entries.is_empty());

        let unrelated = glib::Variant::parse(None, "('not a layout',)").expect("parse tuple");
        assert_eq!(menu_from_layout(":1.42", &unrelated), None);
    }

    #[test]
    fn runtime_icon_theme_path_and_pixmaps_resolve_to_files() {
        let directory = std::env::temp_dir().join(format!(
            "delima-sni-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::create_dir_all(directory.join("hicolor/48x48/apps")).expect("temp icon dirs");
        let icon_file = directory.join("hicolor/48x48/apps/steam.png");
        std::fs::write(&icon_file, b"png").expect("temp icon");
        let (_, path) = resolve_icon(":1.42", "steam", "steam", directory.to_str().unwrap(), None);
        assert_eq!(path.as_deref(), Some(icon_file.to_str().unwrap()));

        let png_path = generated_icon_dir().join(format!("{:016x}.png", fnv1a(":1.43")));
        let png = encode_argb_png(1, 1, &[255, 0, 255, 0]).expect("png");
        assert_eq!(&png[..8], &[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]);
        assert_eq!(&png[12..20], b"IHDR\x00\x00\x00\x01");
        std::fs::create_dir_all(generated_icon_dir()).expect("generated dir");
        std::fs::write(&png_path, &png).expect("write temp png");
        cleanup_generated_icon(Some(png_path.to_str().unwrap()));
        assert!(!png_path.exists(), "our generated temp icon is removed");

        // A file outside our temp directory must never be removed.
        let unrelated = std::env::temp_dir().join(format!(
            "delima-sni-unrelated-{}.png",
            std::process::id()
        ));
        std::fs::write(&unrelated, b"keep").expect("unrelated file");
        cleanup_generated_icon(Some(unrelated.to_str().unwrap()));
        assert!(unrelated.exists());
        let _ = std::fs::remove_file(&unrelated);
        let _ = std::fs::remove_dir_all(&directory);
    }
}
