//! BlueZ Quick Settings adapter: reads `org.bluez` over the system bus,
//! toggles adapter power and connects/disconnects paired devices.
//!
//! Parsing lives in [`delima_system::bluetooth`]; this module only converts
//! GIO D-Bus variants into that model and drives the asynchronous calls. Every
//! call is issued from the GTK main loop with `call_future`, so the shell never
//! blocks waiting on BlueZ.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

use gtk::gio;
use gtk::glib::{self, prelude::ToVariant};

use delima_system::bluetooth::{
    self, ADAPTER_INTERFACE, BLUEZ_SERVICE, BluetoothDevice, BluetoothObject, BluetoothSnapshot,
    BluetoothValue, DEVICE_INTERFACE, OBJECT_MANAGER_INTERFACE, PROPERTIES_INTERFACE, PropertyMap,
};
use crate::quick_state::{BluetoothQuickDevice, QuickState};

const QUERY_TIMEOUT_MS: i32 = 3_000;
const CONNECT_TIMEOUT_MS: i32 = 30_000;

/// Whether the live BlueZ backend may be queried.
///
/// Mock runs never touch `org.bluez`, so no fake adapter ever appears.
#[must_use]
pub fn available() -> bool {
    !super::mock_backends()
}

/// Live `org.bluez` signal subscriptions on the system bus.
///
/// Dropping this handle removes the match rules, so a torn-down shell stops
/// receiving adapter and device updates.
pub struct SignalSubscription {
    _connection: gio::DBusConnection,
    _subscriptions: Vec<gio::SignalSubscription>,
}

/// Subscribes to live `org.bluez` object and property signals.
///
/// Watches `InterfacesAdded` / `InterfacesRemoved` from BlueZ's object
/// manager, `PropertiesChanged` for `org.bluez.*` interfaces, and
/// `NameOwnerChanged` so BlueZ starting or stopping also triggers a refresh.
/// `on_change` is called on the main loop for each matching signal; the caller
/// coalesces bursts. Mock runs never touch the system bus.
pub fn subscribe_signals(
    on_change: impl Fn() + 'static,
    slot: Rc<RefCell<Option<SignalSubscription>>>,
) {
    if !available() {
        return;
    }
    glib::spawn_future_local(async move {
        let Ok(connection) = gio::bus_get_future(gio::BusType::System).await else {
            return;
        };
        let on_change: Rc<dyn Fn()> = Rc::new(on_change);
        let mut subscriptions = Vec::with_capacity(4);

        let added = connection.subscribe_to_signal(
            Some(BLUEZ_SERVICE),
            Some(OBJECT_MANAGER_INTERFACE),
            Some("InterfacesAdded"),
            Some("/"),
            None,
            gio::DBusSignalFlags::NONE,
            {
                let on_change = on_change.clone();
                move |_| on_change()
            },
        );
        subscriptions.push(added);

        let removed = connection.subscribe_to_signal(
            Some(BLUEZ_SERVICE),
            Some(OBJECT_MANAGER_INTERFACE),
            Some("InterfacesRemoved"),
            Some("/"),
            None,
            gio::DBusSignalFlags::NONE,
            {
                let on_change = on_change.clone();
                move |_| on_change()
            },
        );
        subscriptions.push(removed);

        let changed = connection.subscribe_to_signal(
            Some(BLUEZ_SERVICE),
            Some(PROPERTIES_INTERFACE),
            Some("PropertiesChanged"),
            None,
            None,
            gio::DBusSignalFlags::NONE,
            {
                let on_change = on_change.clone();
                move |signal| {
                    let interface: Option<String> = signal.parameters.child_value(0).get();
                    if interface
                        .as_deref()
                        .is_some_and(|name| name.starts_with("org.bluez."))
                    {
                        on_change();
                    }
                }
            },
        );
        subscriptions.push(changed);

        let owner = connection.subscribe_to_signal(
            Some("org.freedesktop.DBus"),
            Some("org.freedesktop.DBus"),
            Some("NameOwnerChanged"),
            Some("/org/freedesktop/DBus"),
            Some(BLUEZ_SERVICE),
            gio::DBusSignalFlags::NONE,
            {
                let on_change = on_change.clone();
                move |_| on_change()
            },
        );
        subscriptions.push(owner);

        *slot.borrow_mut() = Some(SignalSubscription {
            _connection: connection,
            _subscriptions: subscriptions,
        });
    });
}

/// Queries BlueZ and replaces the Bluetooth slice of [`QuickState`].
pub fn refresh(quick: QuickState) {
    if !available() {
        quick.set_bluetooth_state(false, false, Vec::new());
        return;
    }
    glib::spawn_future_local(async move {
        let connection = match gio::bus_get_future(gio::BusType::System).await {
            Ok(connection) => connection,
            Err(_) => {
                quick.set_bluetooth_state(false, false, Vec::new());
                return;
            }
        };
        match query_snapshot(&connection).await {
            Ok(snapshot) => apply_snapshot(&quick, &snapshot),
            Err(_) => {
                quick.set_bluetooth_state(false, false, Vec::new());
            }
        }
    });
}

/// Powers the primary adapter on or off through `Properties.Set`.
pub fn set_powered(quick: QuickState, enabled: bool) {
    if !available() {
        quick.set_bluetooth_state(false, false, Vec::new());
        return;
    }
    glib::spawn_future_local(async move {
        let Ok(connection) = gio::bus_get_future(gio::BusType::System).await else {
            eprintln!("delima-shell: Bluetooth power change failed: system bus unavailable");
            return;
        };
        let snapshot = match query_snapshot(&connection).await {
            Ok(snapshot) => snapshot,
            Err(error) => {
                eprintln!("delima-shell: Bluetooth query failed: {error}");
                quick.set_bluetooth_state(false, false, Vec::new());
                return;
            }
        };
        let Some(adapter) = snapshot.primary_adapter() else {
            quick.set_bluetooth_state(false, false, Vec::new());
            return;
        };
        if adapter.powered == enabled {
            // Already in the requested state (e.g. restoring "off" on an
            // adapter that is off): do not issue a redundant Set.
            apply_snapshot(&quick, &snapshot);
            return;
        }
        let adapter_path = adapter.path.clone();
        let value = enabled.to_variant();
        let params = property_set_params(ADAPTER_INTERFACE, "Powered", value);
        let result = connection
            .call_future(
                Some(BLUEZ_SERVICE),
                &adapter_path,
                PROPERTIES_INTERFACE,
                "Set",
                Some(&params),
                None,
                gio::DBusCallFlags::NONE,
                QUERY_TIMEOUT_MS,
            )
            .await;
        match query_snapshot(&connection).await {
            Ok(snapshot) => {
                if let Err(error) = result {
                    eprintln!(
                        "delima-shell: Bluetooth power change failed: {}",
                        describe_error(&error)
                    );
                }
                // The real adapter state wins even when the write was refused
                // (for example a hardware rfkill block).
                apply_snapshot(&quick, &snapshot);
            }
            Err(error) => {
                if let Err(error) = result {
                    eprintln!(
                        "delima-shell: Bluetooth power change failed: {}",
                        describe_error(&error)
                    );
                } else {
                    eprintln!("delima-shell: Bluetooth state re-read failed: {error}");
                }
                // Never keep an optimistic value: fall back to the last
                // confirmed snapshot instead of claiming the toggle worked.
                apply_snapshot(&quick, &snapshot);
            }
        }
    });
}

/// Connects or disconnects one device through `Device1.Connect` / `Disconnect`.
pub fn set_device_connected(quick: QuickState, path: String, connect: bool) {
    if !available() || path.trim().is_empty() {
        return;
    }
    glib::spawn_future_local(async move {
        let Ok(connection) = gio::bus_get_future(gio::BusType::System).await else {
            return;
        };
        let method = if connect { "Connect" } else { "Disconnect" };
        let result = connection
            .call_future(
                Some(BLUEZ_SERVICE),
                &path,
                DEVICE_INTERFACE,
                method,
                None,
                None,
                gio::DBusCallFlags::NONE,
                CONNECT_TIMEOUT_MS,
            )
            .await;
        match result {
            Ok(_) => {
                if let Ok(snapshot) = query_snapshot(&connection).await {
                    apply_snapshot(&quick, &snapshot);
                }
            }
            Err(error) => {
                eprintln!(
                    "delima-shell: Bluetooth {method} failed: {}",
                    describe_error(&error)
                );
                // The device may have changed underneath us; refresh the truth.
                if let Ok(snapshot) = query_snapshot(&connection).await {
                    apply_snapshot(&quick, &snapshot);
                }
            }
        }
    });
}

async fn query_snapshot(connection: &gio::DBusConnection) -> Result<BluetoothSnapshot, String> {
    let reply_type = glib::VariantTy::new("(a{oa{sa{sv}}})").ok();
    let reply = connection
        .call_future(
            Some(BLUEZ_SERVICE),
            "/",
            OBJECT_MANAGER_INTERFACE,
            "GetManagedObjects",
            None,
            reply_type,
            gio::DBusCallFlags::NONE,
            QUERY_TIMEOUT_MS,
        )
        .await
        .map_err(|error| describe_error(&error))?;
    let objects = parse_managed_objects(&reply);
    Ok(BluetoothSnapshot::from_objects(objects.values()))
}

fn apply_snapshot(quick: &QuickState, snapshot: &BluetoothSnapshot) {
    let available = snapshot.has_adapter();
    let powered = snapshot
        .primary_adapter()
        .is_some_and(|adapter| adapter.powered);
    let devices = if available {
        quick_devices(snapshot)
    } else {
        Vec::new()
    };
    quick.set_bluetooth_state(available, powered, devices);
}

/// Paired/connected devices ordered connected first, then by display name.
fn quick_devices(snapshot: &BluetoothSnapshot) -> Vec<BluetoothQuickDevice> {
    let mut devices: Vec<&BluetoothDevice> = snapshot
        .devices
        .iter()
        .filter(|device| device.paired || device.connected)
        .collect();
    devices.sort_by(|left, right| {
        right
            .connected
            .cmp(&left.connected)
            .then_with(|| {
                left.display_name()
                    .to_lowercase()
                    .cmp(&right.display_name().to_lowercase())
            })
            .then_with(|| left.path.cmp(&right.path))
    });
    devices
        .into_iter()
        .map(BluetoothQuickDevice::from_device)
        .collect()
}

fn property_set_params(interface: &str, name: &str, value: glib::Variant) -> glib::Variant {
    // `ToVariant` boxes a `Variant` into the `v` slot of `(ssv)`.
    (interface, name, value).to_variant()
}

fn describe_error(error: &glib::Error) -> String {
    let remote = gio::DBusError::remote_error(error);
    let name = remote.as_ref().map_or("", |name| name.as_str());
    let message = error.message();
    let prefix = format!("GDBus.Error:{name}: ");
    let detail = if name.is_empty() {
        message
    } else {
        message.strip_prefix(&prefix).unwrap_or(message)
    };
    bluetooth::describe_bluez_error(name, detail)
}

fn property_value_from_variant(value: &glib::Variant) -> BluetoothValue {
    if value.type_().as_str() == "v"
        && let Some(inner) = value.as_variant()
    {
        return property_value_from_variant(&inner);
    }
    if let Some(value) = value.get::<bool>() {
        BluetoothValue::Bool(value)
    } else if let Some(value) = value.str() {
        BluetoothValue::String(value.to_string())
    } else if let Some(value) = value.get::<u8>() {
        BluetoothValue::U8(value)
    } else if let Some(value) = value.get::<i16>() {
        BluetoothValue::I16(value)
    } else if let Some(value) = value.get::<u16>() {
        BluetoothValue::U16(value)
    } else if let Some(value) = value.get::<u32>() {
        BluetoothValue::U32(value)
    } else if let Some(value) = value.get::<u64>() {
        BluetoothValue::U64(value)
    } else if let Some(value) = value.get::<Vec<String>>() {
        BluetoothValue::StringList(value)
    } else {
        BluetoothValue::Other
    }
}

fn parse_properties_dict(dict: &glib::Variant) -> PropertyMap {
    let mut properties = PropertyMap::new();
    for entry in dict.iter() {
        let Some(key) = entry
            .try_child_value(0)
            .and_then(|value| value.str().map(str::to_string))
        else {
            continue;
        };
        let Some(value) = entry.try_child_value(1) else {
            continue;
        };
        properties.insert(key, property_value_from_variant(&value));
    }
    properties
}

fn parse_interface_map(dict: &glib::Variant) -> BTreeMap<String, PropertyMap> {
    let mut interfaces = BTreeMap::new();
    for entry in dict.iter() {
        let Some(name) = entry
            .try_child_value(0)
            .and_then(|value| value.str().map(str::to_string))
        else {
            continue;
        };
        let Some(properties) = entry.try_child_value(1) else {
            continue;
        };
        interfaces.insert(name, parse_properties_dict(&properties));
    }
    interfaces
}

fn parse_managed_objects(reply: &glib::Variant) -> BTreeMap<String, BluetoothObject> {
    let mut objects = BTreeMap::new();
    let Some(root) = reply.try_child_value(0) else {
        return objects;
    };
    for entry in root.iter() {
        let Some(path) = entry
            .try_child_value(0)
            .and_then(|value| value.str().map(str::to_string))
        else {
            continue;
        };
        let Some(interfaces) = entry.try_child_value(1) else {
            continue;
        };
        objects.insert(
            path.clone(),
            BluetoothObject {
                path,
                interfaces: parse_interface_map(&interfaces),
            },
        );
    }
    objects
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quick_devices_keep_connected_first_and_only_paired_or_connected() {
        let mut snapshot = delima_system::bluetooth::mock_snapshot();
        snapshot.devices.push(BluetoothDevice {
            path: "/org/bluez/hci0/dev_99_99_99_99_99_99".into(),
            address: "99:99:99:99:99:99".into(),
            name: "Nearby Phone".into(),
            alias: String::new(),
            icon: "phone".into(),
            paired: false,
            trusted: false,
            connected: false,
            rssi: Some(-40),
            battery_percentage: None,
            is_audio: false,
            is_input: false,
        });
        let rows = quick_devices(&snapshot);
        assert!(!rows.is_empty());
        assert!(!rows.iter().any(|row| row.name == "Nearby Phone"));
        let first_disconnected = rows.iter().position(|row| !row.connected);
        if let Some(index) = first_disconnected {
            assert!(rows[..index].iter().all(|row| row.connected));
            assert!(rows[index..].iter().all(|row| !row.connected));
        }
    }

    #[test]
    fn a_mocked_run_reports_no_control() {
        if super::super::mock_backends() {
            assert!(!available());
        }
    }
}
