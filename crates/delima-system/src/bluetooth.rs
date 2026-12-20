//! Bluetooth state and BlueZ (`org.bluez`) parsing helpers.
//!
//! Nothing here opens a D-Bus connection or touches the hardware: the
//! settings page converts `org.bluez` variants and `bluetoothctl` output into
//! these plain records and calls the live D-Bus API itself. Every parser is
//! pure so unit tests never need a Bluetooth adapter.

use std::collections::BTreeMap;
use std::path::Path;

use crate::{Command, mock, tool_available};

/// BlueZ's well-known bus name.
pub const BLUEZ_SERVICE: &str = "org.bluez";
/// BlueZ object manager interface exported at `/`.
pub const OBJECT_MANAGER_INTERFACE: &str = "org.freedesktop.DBus.ObjectManager";
/// Standard D-Bus properties interface.
pub const PROPERTIES_INTERFACE: &str = "org.freedesktop.DBus.Properties";
/// BlueZ adapter interface.
pub const ADAPTER_INTERFACE: &str = "org.bluez.Adapter1";
/// BlueZ device interface.
pub const DEVICE_INTERFACE: &str = "org.bluez.Device1";
/// BlueZ battery interface exported on the device path.
pub const BATTERY_INTERFACE: &str = "org.bluez.Battery1";
/// BlueZ pairing agent interface implemented by the settings window.
pub const AGENT_INTERFACE: &str = "org.bluez.Agent1";
/// BlueZ agent manager interface exported at `/org/bluez`.
pub const AGENT_MANAGER_INTERFACE: &str = "org.bluez.AgentManager1";
/// Object path of the BlueZ agent manager.
pub const AGENT_MANAGER_PATH: &str = "/org/bluez";
/// sysfs root listing rfkill switches.
pub const RFKILL_ROOT: &str = "/sys/class/rfkill";

/// One Bluetooth adapter (`org.bluez.Adapter1`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BluetoothAdapter {
    /// D-Bus object path (`/org/bluez/hci0`).
    pub path: String,
    /// Controller MAC address.
    pub address: String,
    /// Controller name reported by BlueZ.
    pub name: String,
    /// User-visible adapter alias.
    pub alias: String,
    /// Whether the radio is powered on.
    pub powered: bool,
    /// Whether device discovery is running.
    pub discovering: bool,
    /// Whether incoming pairing is accepted.
    pub pairable: bool,
}

impl BluetoothAdapter {
    /// Human label for the adapter, preferring the alias and falling back to
    /// its name and address.
    #[must_use]
    pub fn display_name(&self) -> &str {
        if !self.alias.trim().is_empty() {
            self.alias.as_str()
        } else if !self.name.trim().is_empty() {
            self.name.as_str()
        } else {
            self.address.as_str()
        }
    }
}

/// One Bluetooth device (`org.bluez.Device1` plus optional battery state).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BluetoothDevice {
    /// D-Bus object path (`/org/bluez/hci0/dev_...`).
    pub path: String,
    /// Device MAC address.
    pub address: String,
    /// Device name reported by the remote device.
    pub name: String,
    /// Local alias for the device.
    pub alias: String,
    /// BlueZ icon hint (`audio-headset`, `input-mouse`, `phone`, ...).
    pub icon: String,
    /// Whether the device is paired.
    pub paired: bool,
    /// Whether the device is trusted.
    pub trusted: bool,
    /// Whether the device is currently connected.
    pub connected: bool,
    /// Received signal strength indicator in dBm.
    pub rssi: Option<i16>,
    /// Battery percentage reported through `org.bluez.Battery1`.
    pub battery_percentage: Option<u8>,
    /// Whether this is an audio device (handled by PipeWire/WirePlumber).
    pub is_audio: bool,
    /// Whether this is an input device (mouse, keyboard, gamepad).
    pub is_input: bool,
}

impl BluetoothDevice {
    /// Human label for the device, preferring the alias and falling back to
    /// its name and address.
    #[must_use]
    pub fn display_name(&self) -> &str {
        if !self.alias.trim().is_empty() {
            self.alias.as_str()
        } else if !self.name.trim().is_empty() {
            self.name.as_str()
        } else {
            self.address.as_str()
        }
    }

    /// Symbolic icon used in the paired and nearby lists.
    #[must_use]
    pub fn category_icon(&self) -> &'static str {
        let icon = self.icon.to_ascii_lowercase();
        if self.is_audio || icon.starts_with("audio-") {
            "audio-headset-symbolic"
        } else if icon.contains("mouse") || icon.contains("pointing") {
            "input-mouse-symbolic"
        } else if icon.contains("keyboard") {
            "input-keyboard-symbolic"
        } else if self.is_input {
            "input-keyboard-symbolic"
        } else if icon.contains("phone") {
            "phone-symbolic"
        } else {
            "bluetooth-symbolic"
        }
    }
}

/// Whether a device with this BlueZ `Icon` hint and Bluetooth class is audio.
///
/// Class major device class is bits 8..=12; `0x04` is audio/video and `0x02`
/// is phone (which can also carry audio services).
#[must_use]
pub fn device_is_audio(icon: &str, class: Option<u32>) -> bool {
    let icon = icon.to_ascii_lowercase();
    icon.starts_with("audio-")
        || icon.contains("headset")
        || icon.contains("headphone")
        || icon.contains("speaker")
        || class.is_some_and(|class| matches!((class >> 8) & 0x1f, 0x02 | 0x04))
}

/// Whether a device with this BlueZ `Icon` hint and Bluetooth class is input.
///
/// `0x05` is the peripheral major device class (mouse, keyboard, gamepad).
#[must_use]
pub fn device_is_input(icon: &str, class: Option<u32>) -> bool {
    let icon = icon.to_ascii_lowercase();
    icon.starts_with("input-")
        || icon.contains("keyboard")
        || icon.contains("mouse")
        || class.is_some_and(|class| (class >> 8) & 0x1f == 0x05)
}

/// A small subset of D-Bus property values used by `org.bluez`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BluetoothValue {
    /// Boolean (`b`).
    Bool(bool),
    /// String, object path or signature (`s`, `o`, `g`).
    String(String),
    /// String array (`as`, used for UUIDs and invalidated properties).
    StringList(Vec<String>),
    /// Byte (`y`).
    U8(u8),
    /// Signed 16-bit integer (`n`, used for RSSI and TxPower).
    I16(i16),
    /// Unsigned 16-bit integer (`q`).
    U16(u16),
    /// Unsigned 32-bit integer (`u`, used for Class and passkeys).
    U32(u32),
    /// Unsigned 64-bit integer (`t`).
    U64(u64),
    /// Any other D-Bus type this page does not inspect.
    Other,
}

impl BluetoothValue {
    /// Boolean value, when this is a boolean.
    #[must_use]
    pub fn as_bool(&self) -> Option<bool> {
        if let Self::Bool(value) = self {
            Some(*value)
        } else {
            None
        }
    }

    /// String value, when this is a string-like value.
    #[must_use]
    pub fn as_str(&self) -> Option<&str> {
        if let Self::String(value) = self {
            Some(value.as_str())
        } else {
            None
        }
    }

    /// Byte value, when this is a byte.
    #[must_use]
    pub fn as_u8(&self) -> Option<u8> {
        if let Self::U8(value) = self {
            Some(*value)
        } else {
            None
        }
    }

    /// Signed 16-bit value, when this is one.
    #[must_use]
    pub fn as_i16(&self) -> Option<i16> {
        if let Self::I16(value) = self {
            Some(*value)
        } else {
            None
        }
    }

    /// Unsigned 32-bit value, when this is one.
    #[must_use]
    pub fn as_u32(&self) -> Option<u32> {
        if let Self::U32(value) = self {
            Some(*value)
        } else {
            None
        }
    }
}

/// Properties of one D-Bus interface keyed by property name.
pub type PropertyMap = BTreeMap<String, BluetoothValue>;

/// One BlueZ object path with its interface property maps.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BluetoothObject {
    /// Object path (`/org/bluez/hci0`, `/org/bluez/hci0/dev_...`).
    pub path: String,
    /// Interface name to property map.
    pub interfaces: BTreeMap<String, PropertyMap>,
}

impl BluetoothObject {
    /// Parses the `org.bluez.Adapter1` interface, when present.
    #[must_use]
    pub fn adapter(&self) -> Option<BluetoothAdapter> {
        adapter_from_properties(&self.path, self.interfaces.get(ADAPTER_INTERFACE)?)
    }

    /// Parses the `org.bluez.Device1` interface and combines battery state.
    #[must_use]
    pub fn device(&self) -> Option<BluetoothDevice> {
        let properties = self.interfaces.get(DEVICE_INTERFACE)?;
        let battery_percentage = self
            .interfaces
            .get(BATTERY_INTERFACE)
            .and_then(|properties| properties.get("Percentage"))
            .and_then(BluetoothValue::as_u8);
        device_from_properties(&self.path, properties, battery_percentage)
    }
}

fn string_property(properties: &PropertyMap, key: &str) -> String {
    properties
        .get(key)
        .and_then(BluetoothValue::as_str)
        .unwrap_or_default()
        .to_string()
}

/// Converts `org.bluez.Adapter1` properties into a model record.
///
/// Returns `None` when the mandatory `Address` property is missing or empty.
#[must_use]
pub fn adapter_from_properties(
    path: &str,
    properties: &PropertyMap,
) -> Option<BluetoothAdapter> {
    let address = properties.get("Address")?.as_str()?.trim();
    if address.is_empty() {
        return None;
    }
    Some(BluetoothAdapter {
        path: path.to_string(),
        address: address.to_string(),
        name: string_property(properties, "Name"),
        alias: string_property(properties, "Alias"),
        powered: properties
            .get("Powered")
            .and_then(BluetoothValue::as_bool)
            .unwrap_or(false),
        discovering: properties
            .get("Discovering")
            .and_then(BluetoothValue::as_bool)
            .unwrap_or(false),
        pairable: properties
            .get("Pairable")
            .and_then(BluetoothValue::as_bool)
            .unwrap_or(false),
    })
}

/// Converts `org.bluez.Device1` properties into a model record.
///
/// `battery_percentage` is the value read from `org.bluez.Battery1` when that
/// interface sits on the same object path. Returns `None` when `Address` is
/// missing or empty.
#[must_use]
pub fn device_from_properties(
    path: &str,
    properties: &PropertyMap,
    battery_percentage: Option<u8>,
) -> Option<BluetoothDevice> {
    let address = properties.get("Address")?.as_str()?.trim();
    if address.is_empty() {
        return None;
    }
    let icon = string_property(properties, "Icon");
    let class = properties.get("Class").and_then(BluetoothValue::as_u32);
    let battery_percentage = battery_percentage
        .or_else(|| {
            properties
                .get("Percentage")
                .and_then(BluetoothValue::as_u8)
        })
        .map(|percentage| percentage.min(100));
    Some(BluetoothDevice {
        path: path.to_string(),
        address: address.to_string(),
        name: string_property(properties, "Name"),
        alias: string_property(properties, "Alias"),
        paired: properties
            .get("Paired")
            .and_then(BluetoothValue::as_bool)
            .unwrap_or(false),
        trusted: properties
            .get("Trusted")
            .and_then(BluetoothValue::as_bool)
            .unwrap_or(false),
        connected: properties
            .get("Connected")
            .and_then(BluetoothValue::as_bool)
            .unwrap_or(false),
        rssi: properties.get("RSSI").and_then(BluetoothValue::as_i16),
        battery_percentage,
        is_audio: device_is_audio(&icon, class),
        is_input: device_is_input(&icon, class),
        icon,
    })
}

/// Applies changed D-Bus properties to an existing property map.
pub fn apply_property_changes(target: &mut PropertyMap, changed: &PropertyMap) {
    for (key, value) in changed {
        target.insert(key.clone(), value.clone());
    }
}

/// Parsed view of the BlueZ objects relevant to the settings page.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct BluetoothSnapshot {
    /// Adapters sorted by object path.
    pub adapters: Vec<BluetoothAdapter>,
    /// Devices sorted by object path.
    pub devices: Vec<BluetoothDevice>,
}

impl BluetoothSnapshot {
    /// Builds a snapshot from BlueZ objects.
    #[must_use]
    pub fn from_objects<'a>(objects: impl IntoIterator<Item = &'a BluetoothObject>) -> Self {
        let mut adapters = Vec::new();
        let mut devices = Vec::new();
        for object in objects {
            if let Some(adapter) = object.adapter() {
                adapters.push(adapter);
            }
            if let Some(device) = object.device() {
                devices.push(device);
            }
        }
        adapters.sort_by(|left, right| left.path.cmp(&right.path));
        devices.sort_by(|left, right| left.path.cmp(&right.path));
        Self { adapters, devices }
    }

    /// First adapter, when one is present.
    #[must_use]
    pub fn primary_adapter(&self) -> Option<&BluetoothAdapter> {
        self.adapters.first()
    }

    /// Whether an adapter is present.
    #[must_use]
    pub fn has_adapter(&self) -> bool {
        !self.adapters.is_empty()
    }

    /// Paired devices with connected devices first, then by display name.
    #[must_use]
    pub fn paired_devices(&self) -> Vec<&BluetoothDevice> {
        let mut paired: Vec<&BluetoothDevice> = self
            .devices
            .iter()
            .filter(|device| device.paired)
            .collect();
        paired.sort_by(|left, right| {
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
        paired
    }

    /// Unpaired discovered devices, strongest signal first.
    #[must_use]
    pub fn nearby_devices(&self) -> Vec<&BluetoothDevice> {
        let mut nearby: Vec<&BluetoothDevice> = self
            .devices
            .iter()
            .filter(|device| !device.paired)
            .collect();
        nearby.sort_by(|left, right| {
            right
                .rssi
                .unwrap_or(i16::MIN)
                .cmp(&left.rssi.unwrap_or(i16::MIN))
                .then_with(|| {
                    left.display_name()
                        .to_lowercase()
                        .cmp(&right.display_name().to_lowercase())
                })
                .then_with(|| left.path.cmp(&right.path))
        });
        nearby
    }

    /// A connected audio device, when one is active.
    #[must_use]
    pub fn connected_audio_device(&self) -> Option<&BluetoothDevice> {
        self.devices
            .iter()
            .find(|device| device.connected && device.is_audio)
    }

    /// Availability status derived from the adapter list and radio block.
    #[must_use]
    pub fn status(&self, radio_blocked: bool) -> BluetoothStatus {
        if self.adapters.is_empty() {
            BluetoothStatus::NoAdapter
        } else if radio_blocked {
            BluetoothStatus::RadioBlocked
        } else {
            BluetoothStatus::Ready
        }
    }
}

/// Clear state / error states shown by the Bluetooth page.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BluetoothStatus {
    /// Adapter present, radio available and no operation running.
    Ready,
    /// No `org.bluez.Adapter1` object exists (no dongle, or BlueZ is stopped).
    NoAdapter,
    /// The Bluetooth rfkill switch is soft- or hard-blocked.
    RadioBlocked,
    /// Pairing or connecting to a device.
    Connecting {
        /// Device being paired or connected.
        device: String,
    },
    /// BlueZ's agent is waiting for the user to confirm or enter pairing data.
    PairingPrompt {
        /// Device being paired.
        device: String,
        /// Passkey to confirm, when BlueZ supplied one.
        passkey: Option<u32>,
    },
    /// A Bluetooth operation failed with a user-readable message.
    Failed(String),
}

impl BluetoothStatus {
    /// Whether this is the normal idle state.
    #[must_use]
    pub fn is_ready(&self) -> bool {
        matches!(self, Self::Ready)
    }

    /// One-line banner text for this status, or `None` when idle.
    #[must_use]
    pub fn banner(&self) -> Option<String> {
        match self {
            Self::Ready => None,
            Self::NoAdapter => Some(
                "No Bluetooth adapter detected. Plug in a USB Bluetooth dongle; this page updates \
                 automatically."
                    .to_string(),
            ),
            Self::RadioBlocked => Some(
                "Bluetooth radio is blocked. Unblock it with `rfkill unblock bluetooth` or a \
                 hardware switch."
                    .to_string(),
            ),
            Self::Connecting { device } => Some(format!("Connecting to {device}…")),
            Self::PairingPrompt { device, passkey } => Some(match passkey {
                Some(passkey) => format!(
                    "Pairing with {device} — confirm passkey {}.",
                    format_passkey(*passkey)
                ),
                None => format!("Pairing with {device} — confirm the prompt."),
            }),
            Self::Failed(message) => Some(message.clone()),
        }
    }
}

/// Formats a six-digit Bluetooth passkey (`0` to `999999`).
#[must_use]
pub fn format_passkey(passkey: u32) -> String {
    format!("{:06}", passkey % 1_000_000)
}

/// rfkill block state of the Bluetooth radio.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum RadioBlock {
    /// Radio is not blocked.
    #[default]
    None,
    /// Soft-blocked (`rfkill block bluetooth`).
    Soft,
    /// Hard-blocked (firmware or hardware switch).
    Hard,
}

impl RadioBlock {
    /// Whether any block is active.
    #[must_use]
    pub fn is_blocked(self) -> bool {
        !matches!(self, Self::None)
    }
}

/// Parses `rfkill list bluetooth` output.
#[must_use]
pub fn parse_rfkill_bluetooth(text: &str) -> RadioBlock {
    let mut soft = false;
    let mut hard = false;
    for line in text.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        let blocked = matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "yes" | "true" | "1"
        );
        if key == "hard blocked" && blocked {
            hard = true;
        } else if key == "soft blocked" && blocked {
            soft = true;
        }
    }
    if hard {
        RadioBlock::Hard
    } else if soft {
        RadioBlock::Soft
    } else {
        RadioBlock::None
    }
}

fn read_rfkill_flag(path: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    matches!(
        text.trim().to_ascii_lowercase().as_str(),
        "1" | "yes" | "true"
    )
}

/// Reads Bluetooth rfkill switches under an explicit sysfs root.
#[must_use]
pub fn rfkill_block_at(root: &Path) -> RadioBlock {
    let Ok(entries) = std::fs::read_dir(root) else {
        return RadioBlock::None;
    };
    let mut soft = false;
    for entry in entries.filter_map(Result::ok) {
        let dir = entry.path();
        let kind = std::fs::read_to_string(dir.join("type")).unwrap_or_default();
        if kind.trim() != "bluetooth" {
            continue;
        }
        if read_rfkill_flag(&dir.join("hard")) {
            return RadioBlock::Hard;
        }
        if read_rfkill_flag(&dir.join("soft")) {
            soft = true;
        }
    }
    if soft {
        RadioBlock::Soft
    } else {
        RadioBlock::None
    }
}

/// Reads the host's Bluetooth rfkill state from sysfs.
#[must_use]
pub fn probe_rfkill_block() -> RadioBlock {
    rfkill_block_at(Path::new(RFKILL_ROOT))
}

/// One controller row from `bluetoothctl list`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BluetoothctlController {
    /// Controller MAC address.
    pub address: String,
    /// Controller name.
    pub name: String,
    /// Whether `[default]` was reported.
    pub default: bool,
}

/// Parses `bluetoothctl list`.
#[must_use]
pub fn parse_bluetoothctl_list(text: &str) -> Vec<BluetoothctlController> {
    let mut controllers = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        let Some(rest) = line.strip_prefix("Controller ") else {
            continue;
        };
        let mut parts = rest.split_whitespace();
        let Some(address) = parts.next() else {
            continue;
        };
        let mut name_parts: Vec<&str> = parts.collect();
        let default = name_parts.iter().any(|part| *part == "[default]");
        name_parts.retain(|part| *part != "[default]");
        controllers.push(BluetoothctlController {
            address: address.to_string(),
            name: name_parts.join(" "),
            default,
        });
    }
    controllers
}

/// One device row from `bluetoothctl devices`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BluetoothctlDevice {
    /// Device MAC address.
    pub address: String,
    /// Device name.
    pub name: String,
}

/// Parses `bluetoothctl devices`.
#[must_use]
pub fn parse_bluetoothctl_devices(text: &str) -> Vec<BluetoothctlDevice> {
    let mut devices = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        let Some(rest) = line.strip_prefix("Device ") else {
            continue;
        };
        let mut parts = rest.splitn(2, char::is_whitespace);
        let Some(address) = parts.next() else {
            continue;
        };
        let name = parts.next().unwrap_or_default().trim();
        devices.push(BluetoothctlDevice {
            address: address.to_string(),
            name: name.to_string(),
        });
    }
    devices
}

fn parse_yes_no(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "yes" | "true" | "1"
    )
}

fn parse_battery_percentage(value: &str) -> Option<u8> {
    let value = value.trim();
    let numeric = if let Some(start) = value.find('(')
        && let Some(end) = value[start + 1..].find(')')
    {
        value[start + 1..start + 1 + end].trim()
    } else {
        value
    };
    let percentage = if let Some(hex) = numeric
        .strip_prefix("0x")
        .or_else(|| numeric.strip_prefix("0X"))
    {
        u8::from_str_radix(hex, 16).ok()?
    } else {
        numeric.parse::<u8>().ok()?
    };
    Some(percentage.min(100))
}

fn parse_class(value: &str) -> Option<u32> {
    let value = value.trim();
    if let Some(hex) = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
    {
        u32::from_str_radix(hex, 16).ok()
    } else {
        value.parse::<u32>().ok()
    }
}

/// Parses `bluetoothctl info <address>` into a device record.
#[must_use]
pub fn parse_bluetoothctl_info(text: &str) -> Option<BluetoothDevice> {
    let mut address = None;
    let mut properties = PropertyMap::new();
    let mut battery = None;
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Device ") {
            address = rest.split_whitespace().next().map(str::to_string);
            continue;
        }
        let Some((key, value)) = trimmed.split_once(':') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim();
        match key {
            "Name" | "Alias" | "Icon" => {
                properties.insert(key.to_string(), BluetoothValue::String(value.to_string()));
            }
            "Paired" | "Trusted" | "Connected" => {
                properties.insert(key.to_string(), BluetoothValue::Bool(parse_yes_no(value)));
            }
            "Class" => {
                if let Some(class) = parse_class(value) {
                    properties.insert("Class".to_string(), BluetoothValue::U32(class));
                }
            }
            "RSSI" => {
                if let Ok(rssi) = value.parse::<i16>() {
                    properties.insert("RSSI".to_string(), BluetoothValue::I16(rssi));
                }
            }
            "Battery Percentage" => {
                battery = parse_battery_percentage(value);
            }
            _ => {}
        }
    }
    let address = address?;
    properties.insert(
        "Address".to_string(),
        BluetoothValue::String(address.clone()),
    );
    let path = format!("/org/bluez/hci0/dev_{}", address.replace(':', "_"));
    device_from_properties(&path, &properties, battery)
}

/// Realistic sample adapter and devices for mock runs and page tests.
#[must_use]
pub fn mock_snapshot() -> BluetoothSnapshot {
    let adapter = BluetoothAdapter {
        path: "/org/bluez/hci0".to_string(),
        address: "00:1A:7D:DA:71:13".to_string(),
        name: "QWER".to_string(),
        alias: "QWER".to_string(),
        powered: true,
        discovering: true,
        pairable: true,
    };
    let devices = vec![
        BluetoothDevice {
            path: "/org/bluez/hci0/dev_AC_12_2F_00_00_01".to_string(),
            address: "AC:12:2F:00:00:01".to_string(),
            name: "SoundCore Life Q30".to_string(),
            alias: "SoundCore Life Q30".to_string(),
            icon: "audio-headset".to_string(),
            paired: true,
            trusted: true,
            connected: true,
            rssi: None,
            battery_percentage: Some(75),
            is_audio: true,
            is_input: false,
        },
        BluetoothDevice {
            path: "/org/bluez/hci0/dev_AC_12_2F_00_00_02".to_string(),
            address: "AC:12:2F:00:00:02".to_string(),
            name: "MX Master 3".to_string(),
            alias: "MX Master 3".to_string(),
            icon: "input-mouse".to_string(),
            paired: true,
            trusted: true,
            connected: false,
            rssi: None,
            battery_percentage: Some(60),
            is_audio: false,
            is_input: true,
        },
        BluetoothDevice {
            path: "/org/bluez/hci0/dev_AC_12_2F_00_00_03".to_string(),
            address: "AC:12:2F:00:00:03".to_string(),
            name: "Keychron K3".to_string(),
            alias: "Keychron K3".to_string(),
            icon: "input-keyboard".to_string(),
            paired: true,
            trusted: true,
            connected: true,
            rssi: None,
            battery_percentage: Some(85),
            is_audio: false,
            is_input: true,
        },
        BluetoothDevice {
            path: "/org/bluez/hci0/dev_AC_12_2F_00_00_04".to_string(),
            address: "AC:12:2F:00:00:04".to_string(),
            name: "WH-1000XM4".to_string(),
            alias: "WH-1000XM4".to_string(),
            icon: "audio-headset".to_string(),
            paired: false,
            trusted: false,
            connected: false,
            rssi: Some(-58),
            battery_percentage: None,
            is_audio: true,
            is_input: false,
        },
        BluetoothDevice {
            path: "/org/bluez/hci0/dev_AC_12_2F_00_00_05".to_string(),
            address: "AC:12:2F:00:00:05".to_string(),
            name: "Pixel 8".to_string(),
            alias: "Pixel 8".to_string(),
            icon: "phone".to_string(),
            paired: false,
            trusted: false,
            connected: false,
            rssi: Some(-66),
            battery_percentage: None,
            is_audio: false,
            is_input: false,
        },
    ];
    BluetoothSnapshot {
        adapters: vec![adapter],
        devices,
    }
}

/// Whether `bluetoothctl` is installed.
#[must_use]
pub fn available() -> bool {
    tool_available("bluetoothctl")
}

/// Diagnostic command: `bluetoothctl list`.
#[must_use]
pub fn bluetoothctl_list_command() -> Option<Command> {
    if mock() {
        return None;
    }
    available().then(|| Command::new("bluetoothctl", ["list"]))
}

/// Diagnostic command: `bluetoothctl devices`.
#[must_use]
pub fn bluetoothctl_devices_command() -> Option<Command> {
    if mock() {
        return None;
    }
    available().then(|| Command::new("bluetoothctl", ["devices"]))
}

/// Diagnostic command: `bluetoothctl info <address>`.
#[must_use]
pub fn bluetoothctl_info_command(address: &str) -> Option<Command> {
    if mock() || address.trim().is_empty() {
        return None;
    }
    available().then(|| Command::new("bluetoothctl", ["info", address]))
}

/// Fallback diagnostic command: `rfkill list bluetooth`.
#[must_use]
pub fn rfkill_list_command() -> Option<Command> {
    if mock() {
        return None;
    }
    tool_available("rfkill").then(|| Command::new("rfkill", ["list", "bluetooth"]))
}

/// Turns a BlueZ D-Bus error name and detail into a user-facing sentence.
#[must_use]
pub fn describe_bluez_error(name: &str, detail: &str) -> String {
    let suffix = name.rsplit('.').next().unwrap_or(name);
    let friendly = match suffix {
        "Blocked" => Some("Bluetooth radio is blocked (rfkill or hardware switch)."),
        "NotReady" => Some("Bluetooth adapter is not ready."),
        "NotAvailable" => Some("Bluetooth adapter is unavailable."),
        "DoesNotExist" => Some("The adapter or device no longer exists."),
        "AlreadyExists" => Some("The device is already paired."),
        "InProgress" => Some("Another Bluetooth operation is already in progress."),
        "AuthenticationCanceled" => Some("Pairing was canceled."),
        "AuthenticationRejected" => Some("Pairing was rejected."),
        "AuthenticationFailed" => Some("Pairing authentication failed."),
        "AuthenticationTimeout" => Some("Pairing timed out."),
        "ConnectionAttemptFailed" => Some("The connection attempt failed."),
        "NotSupported" => Some("This Bluetooth operation is not supported."),
        "InvalidArguments" => Some("Bluetooth rejected the request arguments."),
        "Failed" => Some("The Bluetooth operation failed."),
        _ => None,
    };
    let detail = detail.trim();
    match (friendly, detail.is_empty()) {
        (Some(text), true) => text.to_string(),
        (Some(text), false) => format!("{text} ({detail})"),
        (None, false) => detail.to_string(),
        (None, true) if !name.is_empty() => name.to_string(),
        (None, true) => "Bluetooth request failed.".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn properties(pairs: &[(&str, BluetoothValue)]) -> PropertyMap {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_string(), value.clone()))
            .collect()
    }

    fn device_with(address: &str, name: &str, icon: &str, paired: bool, connected: bool) -> BluetoothDevice {
        BluetoothDevice {
            path: format!("/org/bluez/hci0/dev_{}", address.replace(':', "_")),
            address: address.to_string(),
            name: name.to_string(),
            alias: name.to_string(),
            icon: icon.to_string(),
            paired,
            trusted: paired,
            connected,
            rssi: None,
            battery_percentage: None,
            is_audio: icon.starts_with("audio-"),
            is_input: icon.starts_with("input-"),
        }
    }

    #[test]
    fn adapter_properties_parse_with_defaults_and_alias_fallback() {
        let props = properties(&[
            ("Address", BluetoothValue::String("00:1A:7D:DA:71:13".into())),
            ("Name", BluetoothValue::String("QWER".into())),
            ("Alias", BluetoothValue::String("Desktop Dongle".into())),
            ("Powered", BluetoothValue::Bool(true)),
            ("Discovering", BluetoothValue::Bool(true)),
            ("Pairable", BluetoothValue::Bool(false)),
        ]);
        let adapter = adapter_from_properties("/org/bluez/hci0", &props).expect("adapter");
        assert_eq!(adapter.path, "/org/bluez/hci0");
        assert_eq!(adapter.address, "00:1A:7D:DA:71:13");
        assert_eq!(adapter.alias, "Desktop Dongle");
        assert_eq!(adapter.display_name(), "Desktop Dongle");
        assert!(adapter.powered);
        assert!(adapter.discovering);
        assert!(!adapter.pairable);

        let no_alias = properties(&[
            ("Address", BluetoothValue::String("00:1A:7D:DA:71:13".into())),
            ("Name", BluetoothValue::String("QWER".into())),
        ]);
        let adapter = adapter_from_properties("/org/bluez/hci0", &no_alias).expect("adapter");
        assert_eq!(adapter.display_name(), "QWER");
        assert!(!adapter.powered);
        assert!(!adapter.discovering);

        let mut no_address = no_alias;
        no_address.remove("Address");
        assert_eq!(adapter_from_properties("/org/bluez/hci0", &no_address), None);
    }

    #[test]
    fn device_properties_detect_categories_battery_and_rssi() {
        let props = properties(&[
            ("Address", BluetoothValue::String("AC:12:2F:00:00:01".into())),
            ("Name", BluetoothValue::String("SoundCore Life Q30".into())),
            ("Icon", BluetoothValue::String("audio-headset".into())),
            ("Paired", BluetoothValue::Bool(true)),
            ("Trusted", BluetoothValue::Bool(true)),
            ("Connected", BluetoothValue::Bool(true)),
            ("RSSI", BluetoothValue::I16(-54)),
        ]);
        let device = device_from_properties("/org/bluez/hci0/dev_1", &props, Some(140))
            .expect("device");
        assert_eq!(device.display_name(), "SoundCore Life Q30");
        assert!(device.paired);
        assert!(device.trusted);
        assert!(device.connected);
        assert_eq!(device.rssi, Some(-54));
        assert_eq!(device.battery_percentage, Some(100));
        assert!(device.is_audio);
        assert!(!device.is_input);
        assert_eq!(device.category_icon(), "audio-headset-symbolic");

        let class_audio = properties(&[
            ("Address", BluetoothValue::String("AC:12:2F:00:00:02".into())),
            ("Class", BluetoothValue::U32(0x0024_0404)),
        ]);
        let device = device_from_properties("/org/bluez/hci0/dev_2", &class_audio, None)
            .expect("class audio");
        assert!(device.is_audio);
        assert_eq!(device.display_name(), "AC:12:2F:00:00:02");

        let class_input = properties(&[
            ("Address", BluetoothValue::String("AC:12:2F:00:00:03".into())),
            ("Class", BluetoothValue::U32(0x0000_0540)),
        ]);
        let device = device_from_properties("/org/bluez/hci0/dev_3", &class_input, None)
            .expect("class input");
        assert!(device.is_input);
        assert!(!device.is_audio);
        assert_eq!(device.category_icon(), "input-keyboard-symbolic");
    }

    #[test]
    fn category_icons_cover_audio_input_phone_and_fallback() {
        let mut mouse = device_with("AA:BB:CC:DD:EE:01", "Mouse", "input-mouse", true, false);
        assert_eq!(mouse.category_icon(), "input-mouse-symbolic");
        assert!(mouse.is_input);
        assert!(!mouse.is_audio);

        let keyboard = device_with("AA:BB:CC:DD:EE:02", "Keyboard", "input-keyboard", true, false);
        assert_eq!(keyboard.category_icon(), "input-keyboard-symbolic");

        let phone = device_with("AA:BB:CC:DD:EE:03", "Phone", "phone", false, false);
        assert_eq!(phone.category_icon(), "phone-symbolic");

        let headset = device_with("AA:BB:CC:DD:EE:04", "Headset", "audio-headset", false, false);
        assert_eq!(headset.category_icon(), "audio-headset-symbolic");

        let other = device_with("AA:BB:CC:DD:EE:05", "Other", "", false, false);
        assert_eq!(other.category_icon(), "bluetooth-symbolic");

        mouse.icon = "input-gaming".to_string();
        assert_eq!(mouse.category_icon(), "input-keyboard-symbolic");
    }

    #[test]
    fn object_combines_device_and_battery_interfaces() {
        let object = BluetoothObject {
            path: "/org/bluez/hci0/dev_AC_12_2F_00_00_01".to_string(),
            interfaces: BTreeMap::from([
                (
                    DEVICE_INTERFACE.to_string(),
                    properties(&[
                        ("Address", BluetoothValue::String("AC:12:2F:00:00:01".into())),
                        ("Alias", BluetoothValue::String("Headset".into())),
                        ("Icon", BluetoothValue::String("audio-headset".into())),
                        ("Paired", BluetoothValue::Bool(true)),
                    ]),
                ),
                (
                    BATTERY_INTERFACE.to_string(),
                    properties(&[("Percentage", BluetoothValue::U8(64))]),
                ),
            ]),
        };
        let device = object.device().expect("device");
        assert_eq!(device.alias, "Headset");
        assert_eq!(device.battery_percentage, Some(64));
        assert!(device.is_audio);
        assert_eq!(object.adapter(), None);
    }

    #[test]
    fn snapshot_sorts_paired_and_nearby_devices_and_finds_audio() {
        let objects = vec![
            BluetoothObject {
                path: "/org/bluez/hci0".to_string(),
                interfaces: BTreeMap::from([(
                    ADAPTER_INTERFACE.to_string(),
                    properties(&[
                        ("Address", BluetoothValue::String("00:1A:7D:DA:71:13".into())),
                        ("Powered", BluetoothValue::Bool(true)),
                    ]),
                )]),
            },
            BluetoothObject {
                path: "/org/bluez/hci0/dev_1".to_string(),
                interfaces: BTreeMap::from([(
                    DEVICE_INTERFACE.to_string(),
                    properties(&[
                        ("Address", BluetoothValue::String("AA:BB:CC:DD:EE:01".into())),
                        ("Alias", BluetoothValue::String("Zebra Headset".into())),
                        ("Icon", BluetoothValue::String("audio-headset".into())),
                        ("Paired", BluetoothValue::Bool(true)),
                        ("Connected", BluetoothValue::Bool(false)),
                    ]),
                )]),
            },
            BluetoothObject {
                path: "/org/bluez/hci0/dev_2".to_string(),
                interfaces: BTreeMap::from([(
                    DEVICE_INTERFACE.to_string(),
                    properties(&[
                        ("Address", BluetoothValue::String("AA:BB:CC:DD:EE:02".into())),
                        ("Alias", BluetoothValue::String("Alpha Headset".into())),
                        ("Icon", BluetoothValue::String("audio-headset".into())),
                        ("Paired", BluetoothValue::Bool(true)),
                        ("Connected", BluetoothValue::Bool(true)),
                    ]),
                )]),
            },
            BluetoothObject {
                path: "/org/bluez/hci0/dev_3".to_string(),
                interfaces: BTreeMap::from([(
                    DEVICE_INTERFACE.to_string(),
                    properties(&[
                        ("Address", BluetoothValue::String("AA:BB:CC:DD:EE:03".into())),
                        ("Alias", BluetoothValue::String("Weak Mouse".into())),
                        ("Icon", BluetoothValue::String("input-mouse".into())),
                        ("RSSI", BluetoothValue::I16(-80)),
                    ]),
                )]),
            },
            BluetoothObject {
                path: "/org/bluez/hci0/dev_4".to_string(),
                interfaces: BTreeMap::from([(
                    DEVICE_INTERFACE.to_string(),
                    properties(&[
                        ("Address", BluetoothValue::String("AA:BB:CC:DD:EE:04".into())),
                        ("Alias", BluetoothValue::String("Strong Phone".into())),
                        ("Icon", BluetoothValue::String("phone".into())),
                        ("RSSI", BluetoothValue::I16(-41)),
                    ]),
                )]),
            },
        ];
        let snapshot = BluetoothSnapshot::from_objects(&objects);
        assert_eq!(snapshot.adapters.len(), 1);
        assert_eq!(snapshot.devices.len(), 4);
        let paired: Vec<&str> = snapshot
            .paired_devices()
            .into_iter()
            .map(BluetoothDevice::display_name)
            .collect();
        assert_eq!(paired, ["Alpha Headset", "Zebra Headset"]);
        let nearby: Vec<&str> = snapshot
            .nearby_devices()
            .into_iter()
            .map(BluetoothDevice::display_name)
            .collect();
        assert_eq!(nearby, ["Strong Phone", "Weak Mouse"]);
        assert_eq!(
            snapshot
                .connected_audio_device()
                .map(BluetoothDevice::display_name),
            Some("Alpha Headset")
        );
        assert_eq!(snapshot.status(false), BluetoothStatus::Ready);
        assert_eq!(snapshot.status(true), BluetoothStatus::RadioBlocked);
    }

    #[test]
    fn property_changes_update_existing_values() {
        let mut current = properties(&[
            ("Address", BluetoothValue::String("AA:BB:CC:DD:EE:01".into())),
            ("Connected", BluetoothValue::Bool(false)),
        ]);
        let changed = properties(&[
            ("Connected", BluetoothValue::Bool(true)),
            ("Name", BluetoothValue::String("Mouse".into())),
        ]);
        apply_property_changes(&mut current, &changed);
        assert_eq!(current.get("Connected"), Some(&BluetoothValue::Bool(true)));
        assert_eq!(
            current.get("Name"),
            Some(&BluetoothValue::String("Mouse".into()))
        );
        assert_eq!(
            current.get("Address"),
            Some(&BluetoothValue::String("AA:BB:CC:DD:EE:01".into()))
        );
    }

    #[test]
    fn status_banners_cover_every_state() {
        assert_eq!(BluetoothStatus::Ready.banner(), None);
        assert!(BluetoothStatus::Ready.is_ready());
        assert!(BluetoothStatus::NoAdapter.banner().unwrap().contains("No Bluetooth adapter"));
        assert!(BluetoothStatus::RadioBlocked.banner().unwrap().contains("rfkill"));
        assert!(
            BluetoothStatus::Connecting {
                device: "Mouse".into()
            }
            .banner()
            .unwrap()
            .contains("Connecting to Mouse")
        );
        let prompt = BluetoothStatus::PairingPrompt {
            device: "Headset".into(),
            passkey: Some(123456),
        };
        assert!(prompt.banner().unwrap().contains("123456"));
        let prompt = BluetoothStatus::PairingPrompt {
            device: "Headset".into(),
            passkey: None,
        };
        assert!(prompt.banner().unwrap().contains("confirm the prompt"));
        assert_eq!(
            BluetoothStatus::Failed("boom".into()).banner().as_deref(),
            Some("boom")
        );
        assert_eq!(format_passkey(42), "000042");
        assert_eq!(format_passkey(123456), "123456");
    }

    #[test]
    fn empty_snapshot_reports_no_adapter() {
        let snapshot = BluetoothSnapshot::default();
        assert!(!snapshot.has_adapter());
        assert_eq!(snapshot.status(false), BluetoothStatus::NoAdapter);
        assert_eq!(snapshot.primary_adapter(), None);
        assert!(snapshot.paired_devices().is_empty());
        assert!(snapshot.nearby_devices().is_empty());
    }

    #[test]
    fn bluetoothctl_list_parses_default_and_spaced_names() {
        let text = "\
Controller 00:1A:7D:DA:71:13 QWER [default]
Controller AA:BB:CC:DD:EE:FF Bluetooth Adapter 2
garbage line
";
        let controllers = parse_bluetoothctl_list(text);
        assert_eq!(controllers.len(), 2);
        assert_eq!(controllers[0].address, "00:1A:7D:DA:71:13");
        assert_eq!(controllers[0].name, "QWER");
        assert!(controllers[0].default);
        assert_eq!(controllers[1].name, "Bluetooth Adapter 2");
        assert!(!controllers[1].default);
    }

    #[test]
    fn bluetoothctl_devices_parses_rows() {
        let devices = parse_bluetoothctl_devices(
            "Device AC:12:2F:00:00:01 SoundCore Life Q30\nDevice AC:12:2F:00:00:02\n",
        );
        assert_eq!(devices.len(), 2);
        assert_eq!(devices[0].address, "AC:12:2F:00:00:01");
        assert_eq!(devices[0].name, "SoundCore Life Q30");
        assert_eq!(devices[1].name, "");
    }

    #[test]
    fn bluetoothctl_info_parses_device_fields_and_battery_forms() {
        let text = "\
Device AC:12:2F:00:00:01 SoundCore Life Q30
\tName: SoundCore Life Q30
\tAlias: Office Headset
\tClass: 0x00240404
\tIcon: audio-headset
\tPaired: yes
\tTrusted: yes
\tConnected: yes
\tRSSI: -52
\tBattery Percentage: 0x4b (75)
";
        let device = parse_bluetoothctl_info(text).expect("device");
        assert_eq!(device.address, "AC:12:2F:00:00:01");
        assert_eq!(device.alias, "Office Headset");
        assert_eq!(device.rssi, Some(-52));
        assert_eq!(device.battery_percentage, Some(75));
        assert!(device.paired && device.trusted && device.connected);
        assert!(device.is_audio);
        assert_eq!(device.category_icon(), "audio-headset-symbolic");
        assert_eq!(parse_bluetoothctl_info("no device line").is_none(), true);

        let decimal = "\
Device AA:BB:CC:DD:EE:02 Mouse
\tName: Mouse
\tIcon: input-mouse
\tPaired: no
\tBattery Percentage: 90
";
        let device = parse_bluetoothctl_info(decimal).expect("mouse");
        assert_eq!(device.battery_percentage, Some(90));
        assert!(!device.paired);
        assert_eq!(device.category_icon(), "input-mouse-symbolic");
    }

    #[test]
    fn rfkill_parser_detects_soft_and_hard_blocks() {
        let clear = "1: hci0: Bluetooth\n\tSoft blocked: no\n\tHard blocked: no\n";
        assert_eq!(parse_rfkill_bluetooth(clear), RadioBlock::None);
        let soft = "1: hci0: Bluetooth\n\tSoft blocked: yes\n\tHard blocked: no\n";
        assert_eq!(parse_rfkill_bluetooth(soft), RadioBlock::Soft);
        let hard = "1: hci0: Bluetooth\n\tSoft blocked: yes\n\tHard blocked: yes\n";
        assert_eq!(parse_rfkill_bluetooth(hard), RadioBlock::Hard);
        assert!(RadioBlock::Soft.is_blocked());
        assert!(!RadioBlock::None.is_blocked());
    }

    #[test]
    fn rfkill_sysfs_probe_reads_only_bluetooth_switches() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default();
        let root = std::env::temp_dir().join(format!(
            "delima-bluetooth-rfkill-{}-{unique}",
            std::process::id()
        ));
        let wifi = root.join("rfkill0");
        let bluetooth = root.join("rfkill1");
        std::fs::create_dir_all(&wifi).unwrap();
        std::fs::create_dir_all(&bluetooth).unwrap();
        std::fs::write(wifi.join("type"), "wlan\n").unwrap();
        std::fs::write(wifi.join("soft"), "1\n").unwrap();
        std::fs::write(bluetooth.join("type"), "bluetooth\n").unwrap();
        std::fs::write(bluetooth.join("soft"), "0\n").unwrap();
        std::fs::write(bluetooth.join("hard"), "0\n").unwrap();
        assert_eq!(rfkill_block_at(&root), RadioBlock::None);

        std::fs::write(bluetooth.join("soft"), "1\n").unwrap();
        assert_eq!(rfkill_block_at(&root), RadioBlock::Soft);

        std::fs::write(bluetooth.join("hard"), "1\n").unwrap();
        assert_eq!(rfkill_block_at(&root), RadioBlock::Hard);

        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(
            rfkill_block_at(Path::new("/definitely/missing/rfkill")),
            RadioBlock::None
        );
    }

    #[test]
    fn bluez_errors_map_to_readable_messages() {
        assert!(describe_bluez_error("org.bluez.Error.Blocked", "").contains("blocked"));
        assert!(
            describe_bluez_error("org.bluez.Error.ConnectionAttemptFailed", "page timeout")
                .contains("page timeout")
        );
        assert_eq!(
            describe_bluez_error("com.example.Error.Custom", "custom detail"),
            "custom detail"
        );
        assert_eq!(
            describe_bluez_error("com.example.Error.Custom", ""),
            "com.example.Error.Custom"
        );
    }

    #[test]
    fn mock_snapshot_is_realistic_and_does_not_touch_hardware() {
        let snapshot = mock_snapshot();
        assert_eq!(snapshot.adapters.len(), 1);
        assert_eq!(snapshot.adapters[0].address, "00:1A:7D:DA:71:13");
        assert_eq!(snapshot.adapters[0].display_name(), "QWER");
        assert_eq!(snapshot.paired_devices().len(), 3);
        assert_eq!(snapshot.nearby_devices().len(), 2);
        let audio = snapshot.connected_audio_device().expect("connected audio");
        assert_eq!(audio.display_name(), "SoundCore Life Q30");
        assert_eq!(audio.battery_percentage, Some(75));
        assert!(
            snapshot
                .paired_devices()
                .iter()
                .any(|device| device.category_icon() == "input-mouse-symbolic")
        );
        assert!(
            snapshot
                .nearby_devices()
                .iter()
                .any(|device| device.category_icon() == "phone-symbolic")
        );
    }

    #[test]
    fn diagnostic_command_builders_reject_empty_targets() {
        assert_eq!(bluetoothctl_info_command("   "), None);
        assert_eq!(bluetoothctl_info_command(""), None);
    }
}
