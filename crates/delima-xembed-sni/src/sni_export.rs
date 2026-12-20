//! `org.kde.StatusNotifierItem` export on the session bus.
//!
//! Every docked XEmbed window gets its own bus connection and object at
//! `/StatusNotifierItem/{window-id}`. A separate connection per item is
//! deliberate: when the item undocks, dropping the connection makes the
//! watcher's `NameOwnerChanged` handling remove exactly that item, even though
//! the watcher interface daemon only tracks unique bus names.
//!
//! The exporter follows `org.kde.StatusNotifierWatcher` and re-registers every
//! live item when the shell restarts.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

use gtk::gio;
use gtk::glib;
use gtk::prelude::*;

use crate::xembed::{Click, TrayIcon, TraySnapshot, X11Manager};

/// Well-known bus name of the watcher service (matches `delima-shell`).
pub const WATCHER_BUS_NAME: &str = "org.kde.StatusNotifierWatcher";
/// Object path the watcher interface is exported at.
pub const WATCHER_PATH: &str = "/StatusNotifierWatcher";
/// Watcher interface name.
pub const WATCHER_INTERFACE: &str = "org.kde.StatusNotifierWatcher";
/// StatusNotifierItem interface name.
pub const ITEM_INTERFACE: &str = "org.kde.StatusNotifierItem";

const ITEM_XML: &str = r#"
<node>
  <interface name="org.kde.StatusNotifierItem">
    <method name="ContextMenu">
      <arg name="x" type="i" direction="in"/>
      <arg name="y" type="i" direction="in"/>
    </method>
    <method name="Activate">
      <arg name="x" type="i" direction="in"/>
      <arg name="y" type="i" direction="in"/>
    </method>
    <method name="SecondaryActivate">
      <arg name="x" type="i" direction="in"/>
      <arg name="y" type="i" direction="in"/>
    </method>
    <method name="Scroll">
      <arg name="delta" type="i" direction="in"/>
      <arg name="orientation" type="s" direction="in"/>
    </method>
    <signal name="NewTitle"/>
    <signal name="NewIcon"/>
    <signal name="NewAttentionIcon"/>
    <signal name="NewOverlayIcon"/>
    <signal name="NewToolTip"/>
    <signal name="NewStatus">
      <arg name="status" type="s"/>
    </signal>
    <property name="Category" type="s" access="read"/>
    <property name="Id" type="s" access="read"/>
    <property name="Title" type="s" access="read"/>
    <property name="Status" type="s" access="read"/>
    <property name="WindowId" type="i" access="read"/>
    <property name="IconName" type="s" access="read"/>
    <property name="IconPixmap" type="a(iiay)" access="read"/>
    <property name="OverlayIconName" type="s" access="read"/>
    <property name="OverlayIconPixmap" type="a(iiay)" access="read"/>
    <property name="AttentionIconName" type="s" access="read"/>
    <property name="AttentionIconPixmap" type="a(iiay)" access="read"/>
    <property name="AttentionMovieName" type="s" access="read"/>
    <property name="ToolTip" type="(sa(iiay)ss)" access="read"/>
    <property name="ItemIsMenu" type="b" access="read"/>
    <property name="Menu" type="o" access="read"/>
    <property name="IconThemePath" type="s" access="read"/>
  </interface>
</node>
"#;

/// Object path for one XEmbed window.
#[must_use]
pub fn item_path(window: u32) -> String {
    format!("/StatusNotifierItem/{window}")
}

struct ItemData {
    id: String,
    title: String,
    status: String,
    icon: Option<TrayIcon>,
}

struct ExportedItem {
    connection: gio::DBusConnection,
    path: String,
    registration: gio::RegistrationId,
    data: Rc<RefCell<ItemData>>,
}

#[derive(Clone)]
struct WatcherEntry {
    connection: gio::DBusConnection,
    path: String,
}

/// The running exporter.
pub struct SniExporter {
    node: gio::DBusNodeInfo,
    /// Session bus address used to open one private connection per item.
    session_address: String,
    items: BTreeMap<u32, ExportedItem>,
    watcher_entries: Rc<RefCell<Vec<WatcherEntry>>>,
    _watcher_subscription: gio::SignalSubscription,
}

impl SniExporter {
    /// Connects to the session bus and starts following the watcher.
    pub fn start() -> Result<Self, glib::Error> {
        let connection = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE)?;
        let node = gio::DBusNodeInfo::for_xml(ITEM_XML)?;
        let session_address =
            gio::dbus_address_get_for_bus_sync(gio::BusType::Session, gio::Cancellable::NONE)?
                .to_string();
        let watcher_entries: Rc<RefCell<Vec<WatcherEntry>>> = Rc::new(RefCell::new(Vec::new()));

        let entries = Rc::clone(&watcher_entries);
        let subscription = connection.subscribe_to_signal(
            Some("org.freedesktop.DBus"),
            Some("org.freedesktop.DBus"),
            Some("NameOwnerChanged"),
            Some("/org/freedesktop/DBus"),
            Some(WATCHER_BUS_NAME),
            gio::DBusSignalFlags::NONE,
            move |signal| {
                if signal.parameters.n_children() < 3 {
                    return;
                }
                let Some(name) = signal.parameters.child_value(0).get::<String>() else {
                    return;
                };
                if name != WATCHER_BUS_NAME {
                    return;
                }
                let new_owner: Option<String> = signal.parameters.child_value(2).get();
                if new_owner.as_deref().unwrap_or_default().is_empty() {
                    return;
                }
                // The shell restarted: announce every live item to the new
                // watcher owner. Each call is made on the item's own
                // connection so the watcher sees the right unique name.
                for entry in entries.borrow().iter() {
                    register_with_watcher(&entry.connection, &entry.path);
                }
            },
        );

        Ok(Self {
            node,
            session_address,
            items: BTreeMap::new(),
            watcher_entries,
            _watcher_subscription: subscription,
        })
    }

    /// Exports one docked item, or refreshes it if it already exists.
    pub fn add_item(&mut self, window: u32, snapshot: TraySnapshot, x11: Rc<RefCell<X11Manager>>) {
        if self.items.contains_key(&window) {
            self.update_metadata(window, &snapshot);
            if let Some(icon) = snapshot.icon {
                self.update_icon(window, icon);
            }
            return;
        }

        // A private connection per item gives each object its own unique bus
        // name. `gio::bus_get_sync` would return the process-wide singleton,
        // and then undocking one item could never be observed separately.
        let connection = match gio::DBusConnection::for_address_sync(
            &self.session_address,
            gio::DBusConnectionFlags::AUTHENTICATION_CLIENT
                | gio::DBusConnectionFlags::MESSAGE_BUS_CONNECTION,
            None,
            gio::Cancellable::NONE,
        ) {
            Ok(connection) => connection,
            Err(error) => {
                eprintln!(
                    "delima-xembed-sni: unable to open a D-Bus connection for window {window}: {error}"
                );
                return;
            }
        };
        let Some(interface) = self.node.lookup_interface(ITEM_INTERFACE) else {
            eprintln!("delima-xembed-sni: StatusNotifierItem interface missing from XML");
            return;
        };
        let path = item_path(window);
        let data = Rc::new(RefCell::new(ItemData {
            id: snapshot.id,
            title: snapshot.title,
            status: "Active".to_owned(),
            icon: snapshot.icon,
        }));

        let property_data = Rc::clone(&data);
        let method_x11 = Rc::clone(&x11);
        let registration = match connection
            .register_object(&path, &interface)
            .method_call(
                move |_connection, _sender, _path, _interface, method, parameters, invocation| {
                    invocation.return_value(None);
                    let mut manager = method_x11.borrow_mut();
                    match method {
                        "Activate" => manager.activate(window, Click::Primary),
                        "SecondaryActivate" => manager.activate(window, Click::Secondary),
                        "ContextMenu" => manager.activate(window, Click::Context),
                        "Scroll" => {
                            if parameters.n_children() >= 2 {
                                let delta =
                                    parameters.child_value(0).get::<i32>().unwrap_or_default();
                                let orientation: Option<String> = parameters.child_value(1).get();
                                let horizontal = orientation
                                    .as_deref()
                                    .is_some_and(|value| value.eq_ignore_ascii_case("horizontal"));
                                manager.activate(window, Click::Scroll(delta, horizontal));
                            }
                        }
                        _ => {}
                    }
                },
            )
            .property(move |_connection, _sender, _path, _interface, property| {
                let data = property_data.borrow();
                match property {
                    "Category" => "ApplicationStatus".to_variant(),
                    "Id" => data.id.to_variant(),
                    "Title" => data.title.to_variant(),
                    "Status" => data.status.to_variant(),
                    "WindowId" => (window as i32).to_variant(),
                    "IconName" => "".to_variant(),
                    "IconPixmap" => pixmap_variant(data.icon.as_ref()),
                    "OverlayIconName" => "".to_variant(),
                    "OverlayIconPixmap" => empty_pixmap_variant(),
                    "AttentionIconName" => "".to_variant(),
                    "AttentionIconPixmap" => empty_pixmap_variant(),
                    "AttentionMovieName" => "".to_variant(),
                    "ToolTip" => tooltip_variant(),
                    "ItemIsMenu" => false.to_variant(),
                    "Menu" => "/NO_DBUS_MENU".to_variant(),
                    "IconThemePath" => "".to_variant(),
                    _ => glib::Variant::from(()),
                }
            })
            .build()
        {
            Ok(registration) => registration,
            Err(error) => {
                eprintln!("delima-xembed-sni: unable to export {path}: {error}");
                return;
            }
        };

        self.watcher_entries.borrow_mut().push(WatcherEntry {
            connection: connection.clone(),
            path: path.clone(),
        });
        register_with_watcher(&connection, &path);
        self.items.insert(
            window,
            ExportedItem {
                connection,
                path,
                registration,
                data,
            },
        );
        self.update_status(window, "Active");
    }

    /// Removes the D-Bus object and closes its connection.
    ///
    /// Closing the per-item connection is what makes `delima-shell` drop the
    /// item: the watcher follows the unique bus name, not the object path.
    pub fn remove_item(&mut self, window: u32) {
        let Some(item) = self.items.remove(&window) else {
            return;
        };
        self.watcher_entries
            .borrow_mut()
            .retain(|entry| entry.path != item.path);
        let _ = item.connection.unregister_object(item.registration);
        // Closing the private connection releases the unique bus name, which
        // is what makes the watcher (and the shell) forget this one item.
        let _ = item.connection.close_sync(gio::Cancellable::NONE);
    }

    /// Updates title and id, emitting `NewTitle` when the title changed.
    pub fn update_metadata(&mut self, window: u32, snapshot: &TraySnapshot) {
        let Some(item) = self.items.get(&window) else {
            return;
        };
        let connection = item.connection.clone();
        let path = item.path.clone();
        let data = Rc::clone(&item.data);
        let changed = {
            let mut data = data.borrow_mut();
            let changed = data.id != snapshot.id || data.title != snapshot.title;
            data.id.clone_from(&snapshot.id);
            data.title.clone_from(&snapshot.title);
            changed
        };
        if changed {
            emit(&connection, &path, "NewTitle", None);
        }
    }

    /// Updates the icon and emits `NewIcon`.
    pub fn update_icon(&mut self, window: u32, icon: TrayIcon) {
        let Some(item) = self.items.get(&window) else {
            return;
        };
        let connection = item.connection.clone();
        let path = item.path.clone();
        let data = Rc::clone(&item.data);
        let changed = {
            let mut data = data.borrow_mut();
            if data.icon.as_ref() == Some(&icon) {
                false
            } else {
                data.icon = Some(icon);
                true
            }
        };
        if changed {
            emit(&connection, &path, "NewIcon", None);
        }
    }

    /// Updates the status property and emits `NewStatus`.
    pub fn update_status(&mut self, window: u32, status: &str) {
        let Some(item) = self.items.get(&window) else {
            return;
        };
        let connection = item.connection.clone();
        let path = item.path.clone();
        let data = Rc::clone(&item.data);
        let changed = {
            let mut data = data.borrow_mut();
            if data.status == status {
                false
            } else {
                data.status = status.to_owned();
                true
            }
        };
        if changed {
            let parameters = (status,).to_variant();
            emit(&connection, &path, "NewStatus", Some(&parameters));
        }
    }
}

fn register_with_watcher(connection: &gio::DBusConnection, path: &str) {
    if let Err(error) = connection.call_sync(
        Some(WATCHER_BUS_NAME),
        WATCHER_PATH,
        WATCHER_INTERFACE,
        "RegisterStatusNotifierItem",
        Some(&(path,).to_variant()),
        None,
        gio::DBusCallFlags::NO_AUTO_START,
        5_000,
        gio::Cancellable::NONE,
    ) {
        eprintln!(
            "delima-xembed-sni: StatusNotifierWatcher is not available; {path} will register when it appears ({error})"
        );
    }
}

fn emit(
    connection: &gio::DBusConnection,
    path: &str,
    member: &str,
    parameters: Option<&glib::Variant>,
) {
    let _ = connection.emit_signal(None, path, ITEM_INTERFACE, member, parameters);
}

fn pixmap_variant(icon: Option<&TrayIcon>) -> glib::Variant {
    let pixmaps = icon
        .iter()
        .map(|icon| (icon.width, icon.height, icon.data.clone()).to_variant())
        .collect::<Vec<_>>();
    glib::Variant::array_from_iter::<(i32, i32, Vec<u8>)>(pixmaps)
}

fn empty_pixmap_variant() -> glib::Variant {
    glib::Variant::array_from_iter::<(i32, i32, Vec<u8>)>([])
}

fn tooltip_variant() -> glib::Variant {
    glib::Variant::tuple_from_iter([
        "".to_variant(),
        empty_pixmap_variant(),
        "".to_variant(),
        "".to_variant(),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn item_paths_are_valid_object_paths() {
        let path = item_path(0x1234);
        assert_eq!(path, "/StatusNotifierItem/4660");
        assert!(path.starts_with('/'));
        assert!(path.split('/').skip(1).all(|element| {
            element
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        }));
    }

    #[test]
    fn item_xml_exports_the_required_interface() {
        let node = gio::DBusNodeInfo::for_xml(ITEM_XML).expect("valid item XML");
        let interface = node
            .lookup_interface(ITEM_INTERFACE)
            .expect("StatusNotifierItem interface");
        for method in ["Activate", "SecondaryActivate", "ContextMenu", "Scroll"] {
            assert!(interface.lookup_method(method).is_some(), "{method}");
        }
        for property in [
            "Category",
            "Id",
            "Title",
            "Status",
            "IconPixmap",
            "ItemIsMenu",
            "WindowId",
        ] {
            assert!(interface.lookup_property(property).is_some(), "{property}");
        }
        for signal in ["NewIcon", "NewTitle", "NewStatus"] {
            assert!(interface.lookup_signal(signal).is_some(), "{signal}");
        }
    }

    #[test]
    fn empty_pixmap_variant_has_the_sni_type() {
        assert_eq!(empty_pixmap_variant().type_().as_str(), "a(iiay)");
        assert_eq!(pixmap_variant(None).type_().as_str(), "a(iiay)");
    }

    #[test]
    fn tooltip_variant_has_the_sni_type() {
        assert_eq!(tooltip_variant().type_().as_str(), "(sa(iiay)ss)");
    }
}
