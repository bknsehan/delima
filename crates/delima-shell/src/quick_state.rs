//! Shared Quick Settings & audio/brightness state, independent of GTK.
//!
//! Synchronizes the bottom panel speaker indicator, Quick Popover, Drawer
//! Quick Settings pane, and volume OSD without ownership cycles.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::{Rc, Weak};

#[path = "quick_persist.rs"]
pub mod quick_persist;

use delima_system::audio::{AppMixer, AppVolume};
use delima_system::bluetooth::BluetoothDevice;
use delima_system::network::NetworkDeviceStatus;

/// System power profile.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PowerMode {
    PowerSaver,
    #[default]
    Balanced,
    Performance,
}

impl PowerMode {
    pub const ALL: [PowerMode; 3] = [Self::PowerSaver, Self::Balanced, Self::Performance];

    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::PowerSaver => "Power Saver",
            Self::Balanced => "Balanced",
            Self::Performance => "Performance",
        }
    }

    #[must_use]
    pub fn icon_name(self) -> &'static str {
        match self {
            Self::PowerSaver => "power-profile-power-saver-symbolic",
            Self::Balanced => "power-profile-balanced-symbolic",
            Self::Performance => "power-profile-performance-symbolic",
        }
    }
}

/// Configurable gamepad button for the on-screen keyboard trigger.
///
/// Mirrors the compositor's gamepad button vocabulary so a binding written in
/// `quick.conf` names the same physical button the user sees in Settings.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum OskGamepadButton {
    /// Select / Back / Share (the default trigger).
    #[default]
    Select,
    /// Start / Menu.
    Start,
    /// Bottom face button (Xbox A, PlayStation Cross).
    South,
    /// Right face button (Xbox B, PlayStation Circle).
    East,
    /// Left face button (Xbox X, PlayStation Square).
    West,
    /// Top face button (Xbox Y, PlayStation Triangle).
    North,
    /// Left shoulder bumper (L1).
    LB,
    /// Right shoulder bumper (R1).
    RB,
    /// Left trigger (L2).
    LT,
    /// Right trigger (R2).
    RT,
    /// D-pad up.
    DPadUp,
    /// D-pad down.
    DPadDown,
    /// D-pad left.
    DPadLeft,
    /// D-pad right.
    DPadRight,
    /// Left stick click (L3).
    LeftStick,
    /// Right stick click (R3).
    RightStick,
}

impl OskGamepadButton {
    /// Every selectable button in stable UI order.
    pub const ALL: [Self; 16] = [
        Self::Select,
        Self::Start,
        Self::South,
        Self::East,
        Self::West,
        Self::North,
        Self::LB,
        Self::RB,
        Self::LT,
        Self::RT,
        Self::DPadUp,
        Self::DPadDown,
        Self::DPadLeft,
        Self::DPadRight,
        Self::LeftStick,
        Self::RightStick,
    ];

    /// Canonical `quick.conf` token.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Select => "select",
            Self::Start => "start",
            Self::South => "south",
            Self::East => "east",
            Self::West => "west",
            Self::North => "north",
            Self::LB => "lb",
            Self::RB => "rb",
            Self::LT => "lt",
            Self::RT => "rt",
            Self::DPadUp => "dpad_up",
            Self::DPadDown => "dpad_down",
            Self::DPadLeft => "dpad_left",
            Self::DPadRight => "dpad_right",
            Self::LeftStick => "left_stick",
            Self::RightStick => "right_stick",
        }
    }

    /// Parses a persisted or human button name. Unknown names return `None`.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        let normalized = name.trim().to_ascii_lowercase().replace(['-', ' '], "_");
        match normalized.as_str() {
            "select" | "back" | "share" => Some(Self::Select),
            "start" | "menu" => Some(Self::Start),
            "south" | "a" | "cross" => Some(Self::South),
            "east" | "b" | "circle" => Some(Self::East),
            "west" | "x" | "square" => Some(Self::West),
            "north" | "y" | "triangle" => Some(Self::North),
            "lb" | "l1" | "left_bumper" | "bumper_left" => Some(Self::LB),
            "rb" | "r1" | "right_bumper" | "bumper_right" => Some(Self::RB),
            "lt" | "l2" | "left_trigger" | "trigger_left" => Some(Self::LT),
            "rt" | "r2" | "right_trigger" | "trigger_right" => Some(Self::RT),
            "dpad_up" | "up" => Some(Self::DPadUp),
            "dpad_down" | "down" => Some(Self::DPadDown),
            "dpad_left" | "left" => Some(Self::DPadLeft),
            "dpad_right" | "right" => Some(Self::DPadRight),
            "left_stick" | "left_stick_click" | "l3" | "ls_click" => Some(Self::LeftStick),
            "right_stick" | "right_stick_click" | "r3" | "rs_click" => Some(Self::RightStick),
            _ => None,
        }
    }

    /// Linux evdev key code for this button, when it has a discrete key event.
    #[must_use]
    pub const fn evdev_code(self) -> u16 {
        match self {
            Self::South => 0x130,
            Self::East => 0x131,
            Self::North => 0x133,
            Self::West => 0x134,
            Self::LB => 0x136,
            Self::RB => 0x137,
            Self::LT => 0x138,
            Self::RT => 0x139,
            Self::Select => 0x13a,
            Self::Start => 0x13b,
            Self::LeftStick => 0x13d,
            Self::RightStick => 0x13e,
            Self::DPadUp => 0x220,
            Self::DPadDown => 0x221,
            Self::DPadLeft => 0x222,
            Self::DPadRight => 0x223,
        }
    }

    /// Resolves a raw evdev key code to a supported gamepad button.
    #[must_use]
    pub const fn from_evdev_code(code: u16) -> Option<Self> {
        match code {
            0x130 => Some(Self::South),
            0x131 => Some(Self::East),
            0x133 => Some(Self::North),
            0x134 => Some(Self::West),
            0x136 => Some(Self::LB),
            0x137 => Some(Self::RB),
            0x138 => Some(Self::LT),
            0x139 => Some(Self::RT),
            0x13a => Some(Self::Select),
            0x13b => Some(Self::Start),
            0x13d => Some(Self::LeftStick),
            0x13e => Some(Self::RightStick),
            0x220 => Some(Self::DPadUp),
            0x221 => Some(Self::DPadDown),
            0x222 => Some(Self::DPadLeft),
            0x223 => Some(Self::DPadRight),
            _ => None,
        }
    }

    /// i18n key for the button's human label.
    #[must_use]
    pub const fn label_key(self) -> &'static str {
        match self {
            Self::Select => "osk.binding.gamepad.select",
            Self::Start => "osk.binding.gamepad.start",
            Self::South => "osk.binding.gamepad.south",
            Self::East => "osk.binding.gamepad.east",
            Self::West => "osk.binding.gamepad.west",
            Self::North => "osk.binding.gamepad.north",
            Self::LB => "osk.binding.gamepad.lb",
            Self::RB => "osk.binding.gamepad.rb",
            Self::LT => "osk.binding.gamepad.lt",
            Self::RT => "osk.binding.gamepad.rt",
            Self::DPadUp => "osk.binding.gamepad.dpad_up",
            Self::DPadDown => "osk.binding.gamepad.dpad_down",
            Self::DPadLeft => "osk.binding.gamepad.dpad_left",
            Self::DPadRight => "osk.binding.gamepad.dpad_right",
            Self::LeftStick => "osk.binding.gamepad.left_stick",
            Self::RightStick => "osk.binding.gamepad.right_stick",
        }
    }
}

/// Configurable mouse button for the panel indicator trigger.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum OskMouseButton {
    /// Primary button.
    Left,
    /// Middle button (the default trigger).
    #[default]
    Middle,
    /// Secondary button.
    Right,
    /// First side button.
    Side,
    /// Second extra button.
    Extra,
}

impl OskMouseButton {
    /// Every selectable mouse button in stable UI order.
    pub const ALL: [Self; 5] = [
        Self::Left,
        Self::Middle,
        Self::Right,
        Self::Side,
        Self::Extra,
    ];

    /// Canonical `quick.conf` token.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Middle => "middle",
            Self::Right => "right",
            Self::Side => "side",
            Self::Extra => "extra",
        }
    }

    /// Parses a persisted or human button name. Unknown names return `None`.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        let normalized = name.trim().to_ascii_lowercase().replace(['-', ' '], "_");
        match normalized.as_str() {
            "left" | "lmb" | "primary" | "button1" | "1" => Some(Self::Left),
            "middle" | "mmb" | "button2" | "2" => Some(Self::Middle),
            "right" | "rmb" | "secondary" | "button3" | "3" => Some(Self::Right),
            "side" | "button8" | "8" | "back" => Some(Self::Side),
            "extra" | "button9" | "9" | "forward" => Some(Self::Extra),
            _ => None,
        }
    }

    /// GTK/GDK button number used by the panel indicator gesture.
    #[must_use]
    pub const fn gtk_button(self) -> u32 {
        match self {
            Self::Left => 1,
            Self::Middle => 2,
            Self::Right => 3,
            Self::Side => 8,
            Self::Extra => 9,
        }
    }

    /// Resolves a GTK/GDK button number back to a supported configuration.
    #[must_use]
    pub const fn from_gtk_button(button: u32) -> Option<Self> {
        match button {
            1 => Some(Self::Left),
            2 => Some(Self::Middle),
            3 => Some(Self::Right),
            8 => Some(Self::Side),
            9 => Some(Self::Extra),
            _ => None,
        }
    }

    /// i18n key for the button's human label.
    #[must_use]
    pub const fn label_key(self) -> &'static str {
        match self {
            Self::Left => "osk.binding.mouse.left",
            Self::Middle => "osk.binding.mouse.middle",
            Self::Right => "osk.binding.mouse.right",
            Self::Side => "osk.binding.mouse.side",
            Self::Extra => "osk.binding.mouse.extra",
        }
    }
}

/// Configurable pen-tablet barrel button.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum OskTabletButton {
    /// First barrel/stylus button.
    #[default]
    Barrel1,
    /// Second barrel/stylus button.
    Barrel2,
}

impl OskTabletButton {
    /// Every selectable tablet button in stable UI order.
    pub const ALL: [Self; 2] = [Self::Barrel1, Self::Barrel2];

    /// Canonical `quick.conf` token.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Barrel1 => "barrel1",
            Self::Barrel2 => "barrel2",
        }
    }

    /// Parses a persisted or human button name. Unknown names return `None`.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        let normalized = name.trim().to_ascii_lowercase().replace(['-', ' '], "_");
        match normalized.as_str() {
            "barrel1" | "barrel_1" | "barrel" | "stylus" | "btn_stylus" | "1" => {
                Some(Self::Barrel1)
            }
            "barrel2" | "barrel_2" | "stylus2" | "btn_stylus2" | "2" => Some(Self::Barrel2),
            _ => None,
        }
    }

    /// i18n key for the button's human label.
    #[must_use]
    pub const fn label_key(self) -> &'static str {
        match self {
            Self::Barrel1 => "osk.binding.tablet.barrel1",
            Self::Barrel2 => "osk.binding.tablet.barrel2",
        }
    }
}

struct QuickInner {
    volume: Cell<f64>,
    muted: Cell<bool>,
    brightness: Cell<f64>,
    /// `false` on an AC-only desktop with no panel backlight.
    brightness_available: Cell<bool>,
    wifi: Cell<bool>,
    wifi_network: RefCell<String>,
    dnd: Cell<bool>,
    night_light: Cell<bool>,
    /// On-screen keyboard triggers (all off by default).
    osk_controller: Cell<bool>,
    osk_controller_button: Cell<OskGamepadButton>,
    osk_mouse: Cell<bool>,
    osk_mouse_button: Cell<OskMouseButton>,
    osk_tablet: Cell<bool>,
    osk_tablet_button: Cell<OskTabletButton>,
    audio_output: Cell<usize>,
    audio_input: Cell<usize>,
    power_mode: Cell<PowerMode>,
    /// Real output devices reported by the host, when it has any.
    audio_outputs: RefCell<Vec<AudioDeviceRow>>,
    /// Real input devices reported by the host, when it has any.
    audio_inputs: RefCell<Vec<AudioDeviceRow>>,
    /// Real scanned networks, when the host has any.
    wifi_networks: RefCell<Vec<WifiRow>>,
    /// Real interface statuses reported by `nmcli device show`, when available.
    network_devices: RefCell<Vec<NetworkDeviceStatus>>,
    /// Whether BlueZ reports a Bluetooth adapter on this host.
    bt_available: Cell<bool>,
    /// Whether the primary Bluetooth adapter is powered.
    bt_powered: Cell<bool>,
    /// Paired/connected Bluetooth devices reported by BlueZ.
    bt_devices: RefCell<Vec<BluetoothQuickDevice>>,
    /// MPRIS2 playback state of the followed player.
    media: RefCell<MediaState>,
    /// Per-application playback levels, shared by every shell surface.
    apps: RefCell<AppMixer>,
    /// Where toggles are persisted; `None` keeps the model in memory only.
    persist_path: RefCell<Option<PathBuf>>,
    /// Backend device ids behind the selected audio rows, persisted so restore
    /// can call `set_default_sink`/`set_default_source` before devices load.
    audio_output_id: RefCell<String>,
    audio_input_id: RefCell<String>,
    notifying: Cell<bool>,
    pending_notify: Cell<bool>,
    listeners: RefCell<Vec<Rc<dyn Fn()>>>,
}

/// One audio device the host reported.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AudioDeviceRow {
    /// Backend id used to make the device the default (`wpctl`/`pactl`).
    pub id: String,
    /// Human-facing device name.
    pub name: String,
}

/// One row of the Wi-Fi page.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WifiRow {
    /// Network name.
    pub ssid: String,
    /// Signal strength `0..=100`.
    pub signal: u8,
    /// Whether the network needs a key.
    pub secured: bool,
    /// Security label (`WPA2`, `WPA2 WPA3`, `Open`, ...).
    pub security: String,
    /// Frequency band (`2.4 GHz`, `5 GHz`, `6 GHz`), empty when unknown.
    pub band: String,
    /// Whether this is the active connection.
    pub connected: bool,
}

impl WifiRow {
    /// Converts a detailed `nmcli` scan entry into a tray row.
    #[must_use]
    pub fn from_detail(detail: &delima_system::network::WifiNetworkDetail) -> Self {
        let band = match detail.band_label() {
            "Unknown" => String::new(),
            label => label.to_string(),
        };
        Self {
            ssid: detail.ssid.clone(),
            signal: detail.signal,
            secured: detail.secured,
            security: detail.security_label().to_string(),
            band,
            connected: detail.connected,
        }
    }
}

/// One paired/connected device row on the Bluetooth tray page.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BluetoothQuickDevice {
    /// D-Bus object path used for `Device1.Connect` / `Disconnect`.
    pub path: String,
    /// Device MAC address.
    pub address: String,
    /// Human label (alias, name, or address).
    pub name: String,
    /// Whether the device is currently connected.
    pub connected: bool,
    /// Whether the device is paired.
    pub paired: bool,
    /// Battery percentage reported through `org.bluez.Battery1`.
    pub battery_percentage: Option<u8>,
    /// Symbolic category icon (`audio-headset-symbolic`, `input-mouse-symbolic`, ...).
    pub icon: String,
}

impl BluetoothQuickDevice {
    /// Converts a BlueZ device record into a tray row.
    #[must_use]
    pub fn from_device(device: &BluetoothDevice) -> Self {
        Self {
            path: device.path.clone(),
            address: device.address.clone(),
            name: device.display_name().to_string(),
            connected: device.connected,
            paired: device.paired,
            battery_percentage: device.battery_percentage,
            icon: device.category_icon().to_string(),
        }
    }
}

/// What the Side Panel media widget shows.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct MediaState {
    /// Player short name (`spotify`, `firefox`), empty when none is running.
    pub player: String,
    /// Track title.
    pub title: String,
    /// Secondary line (artist, album, or the player name).
    pub subtitle: String,
    /// Whether audio is currently advancing.
    pub playing: bool,
}

impl MediaState {
    /// Whether a real track is presentable.
    #[must_use]
    pub fn active(&self) -> bool {
        !self.player.is_empty() && !self.title.is_empty()
    }

    /// Title for the widget, or its resting label.
    #[must_use]
    pub fn title_or_idle(&self) -> &str {
        if self.active() {
            &self.title
        } else {
            "Media Playback"
        }
    }

    /// Secondary line for the widget, or its resting label.
    #[must_use]
    pub fn subtitle_or_idle(&self) -> &str {
        if self.active() {
            &self.subtitle
        } else {
            "No active player"
        }
    }

    /// Transport icon matching the playback state.
    #[must_use]
    pub fn icon_name(&self) -> &'static str {
        if self.playing {
            "media-playback-pause-symbolic"
        } else {
            "media-playback-start-symbolic"
        }
    }
}

/// Shared runtime controls (volume, brightness, quick toggles).
#[derive(Clone)]
pub struct QuickState {
    inner: Rc<QuickInner>,
}

impl Default for QuickState {
    fn default() -> Self {
        Self::new()
    }
}

impl QuickState {
    /// Creates the state with sensible desktop defaults.
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Rc::new(QuickInner {
                volume: Cell::new(72.0),
                muted: Cell::new(false),
                brightness: Cell::new(85.0),
                brightness_available: Cell::new(true),
                wifi: Cell::new(true),
                wifi_network: RefCell::new("Delima-5G".to_string()),
                dnd: Cell::new(false),
                night_light: Cell::new(false),
                osk_controller: Cell::new(false),
                osk_controller_button: Cell::new(OskGamepadButton::Select),
                osk_mouse: Cell::new(false),
                osk_mouse_button: Cell::new(OskMouseButton::Middle),
                osk_tablet: Cell::new(false),
                osk_tablet_button: Cell::new(OskTabletButton::Barrel1),
                audio_output: Cell::new(0),
                audio_input: Cell::new(0),
                power_mode: Cell::new(PowerMode::Balanced),
                audio_outputs: RefCell::new(Vec::new()),
                audio_inputs: RefCell::new(Vec::new()),
                wifi_networks: RefCell::new(Vec::new()),
                network_devices: RefCell::new(Vec::new()),
                bt_available: Cell::new(false),
                bt_powered: Cell::new(false),
                bt_devices: RefCell::new(Vec::new()),
                media: RefCell::new(MediaState::default()),
                apps: RefCell::new(AppMixer::new()),
                persist_path: RefCell::new(None),
                audio_output_id: RefCell::new(String::new()),
                audio_input_id: RefCell::new(String::new()),
                notifying: Cell::new(false),
                pending_notify: Cell::new(false),
                listeners: RefCell::new(Vec::new()),
            }),
        }
    }

    #[must_use]
    pub fn volume(&self) -> f64 {
        self.inner.volume.get()
    }

    #[must_use]
    pub fn is_muted(&self) -> bool {
        self.inner.muted.get()
    }

    /// The sink's level as a percentage, independent of its mute flag.
    ///
    /// A muted sink keeps its level: writing that level back or showing it in
    /// an OSD must not collapse it to 0%, or the next unmute would silence it.
    #[must_use]
    pub fn volume_percent(&self) -> u8 {
        self.inner.volume.get().round().clamp(0.0, 100.0) as u8
    }

    #[must_use]
    pub fn brightness(&self) -> f64 {
        self.inner.brightness.get()
    }

    /// Whether this machine has a panel backlight to adjust.
    #[must_use]
    pub fn brightness_available(&self) -> bool {
        self.inner.brightness_available.get()
    }

    /// Records whether a panel backlight exists, hiding the slider when not.
    ///
    /// Called once from the backlight probe. A desktop with only external
    /// monitors has nothing to dim, so the control must not pretend otherwise.
    pub fn set_brightness_available(&self, available: bool) {
        if self.inner.brightness_available.replace(available) == available {
            return;
        }
        self.notify();
    }

    /// Real output devices the host reported, if any.
    #[must_use]
    pub fn audio_outputs(&self) -> Vec<AudioDeviceRow> {
        self.inner.audio_outputs.borrow().clone()
    }

    /// Real input devices the host reported, if any.
    #[must_use]
    pub fn audio_inputs(&self) -> Vec<AudioDeviceRow> {
        self.inner.audio_inputs.borrow().clone()
    }

    /// Replaces the device lists from a host probe.
    pub fn set_audio_devices(&self, outputs: Vec<AudioDeviceRow>, inputs: Vec<AudioDeviceRow>) {
        let unchanged = {
            let mut out = self.inner.audio_outputs.borrow_mut();
            let mut inp = self.inner.audio_inputs.borrow_mut();
            let same = *out == outputs && *inp == inputs;
            if !same {
                *out = outputs;
                *inp = inputs;
            }
            same
        };
        if !unchanged {
            self.notify();
        }
        let output_id_changed = self.sync_audio_output_id(self.audio_output());
        let input_id_changed = self.sync_audio_input_id(self.audio_input());
        if output_id_changed || input_id_changed {
            self.persist();
        }
    }

    /// Real scanned networks, or an empty list when the host has none.
    #[must_use]
    pub fn wifi_networks(&self) -> Vec<WifiRow> {
        self.inner.wifi_networks.borrow().clone()
    }

    /// Replaces the scanned network list.
    pub fn set_wifi_networks(&self, networks: Vec<WifiRow>) {
        if *self.inner.wifi_networks.borrow() == networks {
            return;
        }
        *self.inner.wifi_networks.borrow_mut() = networks;
        self.notify();
    }

    /// Network interface statuses reported by the host, if any.
    #[must_use]
    pub fn network_devices(&self) -> Vec<NetworkDeviceStatus> {
        self.inner.network_devices.borrow().clone()
    }

    /// Replaces the network interface list.
    pub fn set_network_devices(&self, devices: Vec<NetworkDeviceStatus>) {
        if *self.inner.network_devices.borrow() == devices {
            return;
        }
        *self.inner.network_devices.borrow_mut() = devices;
        self.notify();
    }

    /// Whether BlueZ reports a Bluetooth adapter.
    #[must_use]
    pub fn bt_available(&self) -> bool {
        self.inner.bt_available.get()
    }

    /// Whether the primary Bluetooth adapter is powered.
    #[must_use]
    pub fn bt_powered(&self) -> bool {
        self.inner.bt_powered.get()
    }

    /// Paired/connected Bluetooth devices reported by BlueZ.
    #[must_use]
    pub fn bt_devices(&self) -> Vec<BluetoothQuickDevice> {
        self.inner.bt_devices.borrow().clone()
    }

    /// Replaces the Bluetooth snapshot, notifying only on a real change.
    ///
    /// An absent adapter always clears power and devices so a mock run or a
    /// machine without BlueZ hardware never looks Bluetooth-capable.
    pub fn set_bluetooth_state(
        &self,
        available: bool,
        powered: bool,
        devices: Vec<BluetoothQuickDevice>,
    ) -> bool {
        let powered = available && powered;
        let devices = if available { devices } else { Vec::new() };
        let unchanged = {
            let current = self.inner.bt_devices.borrow();
            self.inner.bt_available.get() == available
                && self.inner.bt_powered.get() == powered
                && *current == devices
        };
        if unchanged {
            return false;
        }
        self.inner.bt_available.set(available);
        self.inner.bt_powered.set(powered);
        *self.inner.bt_devices.borrow_mut() = devices;
        self.notify();
        self.persist();
        true
    }

    /// Updates only the adapter power shown by the UI.
    ///
    /// Ignored when no adapter exists; the D-Bus backend confirms the real
    /// state with a following [`Self::set_bluetooth_state`].
    pub fn set_bluetooth_powered(&self, enabled: bool) -> bool {
        if !self.bt_available() || self.inner.bt_powered.replace(enabled) == enabled {
            return false;
        }
        self.notify();
        self.persist();
        true
    }

    /// The current media state.
    #[must_use]
    pub fn media(&self) -> MediaState {
        self.inner.media.borrow().clone()
    }

    /// Replaces the media state from an MPRIS update.
    pub fn set_media(&self, media: MediaState) {
        if *self.inner.media.borrow() == media {
            return;
        }
        *self.inner.media.borrow_mut() = media;
        self.notify();
    }

    /// Per-application playback rows shared by the panel, the island and the
    /// tray popover they open.
    #[must_use]
    pub fn apps(&self) -> Vec<AppVolume> {
        self.inner.apps.borrow().rows().to_vec()
    }

    /// The application mixer as one value, for callers that need the stream
    /// indexes behind a row.
    #[must_use]
    pub fn app_mixer(&self) -> AppMixer {
        self.inner.apps.borrow().clone()
    }

    /// Replaces the application mixer from a host read.
    ///
    /// Notifies only when a row visibly changed, so an idle poll that reports
    /// the same playback does not repaint every surface.
    pub fn set_app_mixer(&self, mixer: AppMixer) {
        if !self.inner.apps.borrow_mut().replace_rows(mixer.rows().to_vec()) {
            return;
        }
        self.notify();
    }

    /// Replaces the application rows, keeping the mixer's deduplication.
    pub fn set_apps(&self, rows: Vec<AppVolume>) {
        if !self.inner.apps.borrow_mut().replace_rows(rows) {
            return;
        }
        self.notify();
    }

    /// One application's row, if it is still playing.
    #[must_use]
    pub fn app(&self, app_name: &str) -> Option<AppVolume> {
        self.inner.apps.borrow().find_ignoring_case(app_name).cloned()
    }

    /// Sets one row's level optimistically while the host write is in flight.
    ///
    /// The next host read is still the truth; this keeps the slider and the
    /// percentage from snapping back between the drag and the read-back.
    pub fn set_app_percent(&self, app_name: &str, percent: u8) {
        let rows = {
            let mixer = self.inner.apps.borrow();
            let mut rows = mixer.rows().to_vec();
            let Some(row) = rows
                .iter_mut()
                .find(|row| row.app_name.eq_ignore_ascii_case(app_name))
            else {
                return;
            };
            let percent = percent.min(100);
            if row.percent == percent {
                return;
            }
            row.percent = percent;
            rows
        };
        self.set_apps(rows);
    }

    /// Sets one row's mute flag optimistically while the write is in flight.
    pub fn set_app_muted(&self, app_name: &str, muted: bool) {
        let rows = {
            let mixer = self.inner.apps.borrow();
            let mut rows = mixer.rows().to_vec();
            let Some(row) = rows
                .iter_mut()
                .find(|row| row.app_name.eq_ignore_ascii_case(app_name))
            else {
                return;
            };
            if row.muted == muted {
                return;
            }
            row.muted = muted;
            rows
        };
        self.set_apps(rows);
    }

    /// Adopts a host volume without echoing it back as a write.
    ///
    /// A probe result must not re-trigger the command that produced it, so this
    /// bypasses the "volume changed" notification path used by user input.
    pub fn adopt_host_volume(&self, percent: f64) {
        let clamped = percent.clamp(0.0, 100.0);
        if (self.inner.volume.get() - clamped).abs() < f64::EPSILON {
            return;
        }
        self.inner.volume.set(clamped);
        self.notify();
        self.persist();
    }

    /// Adopts a host mute state without echoing it back.
    pub fn adopt_host_mute(&self, muted: bool) {
        if self.inner.muted.replace(muted) == muted {
            return;
        }
        self.notify();
        self.persist();
    }

    #[must_use]
    pub fn wifi(&self) -> bool {
        self.inner.wifi.get()
    }

    #[must_use]
    pub fn wifi_network(&self) -> String {
        self.inner.wifi_network.borrow().clone()
    }

    #[must_use]
    pub fn dnd(&self) -> bool {
        self.inner.dnd.get()
    }

    #[must_use]
    pub fn night_light(&self) -> bool {
        self.inner.night_light.get()
    }

    #[must_use]
    pub fn audio_output(&self) -> usize {
        self.inner.audio_output.get()
    }

    #[must_use]
    pub fn audio_input(&self) -> usize {
        self.inner.audio_input.get()
    }

    /// Backend id of the selected output device, empty when unknown.
    #[must_use]
    pub fn audio_output_id(&self) -> String {
        self.inner.audio_output_id.borrow().clone()
    }

    /// Backend id of the selected input device, empty when unknown.
    #[must_use]
    pub fn audio_input_id(&self) -> String {
        self.inner.audio_input_id.borrow().clone()
    }

    /// Enables immediate persistence of every toggle to `path`.
    ///
    /// Kept opt-in so in-memory models in unit tests never touch the user's
    /// config; the real shell enables it after startup restore.
    pub fn enable_persistence(&self, path: PathBuf) {
        *self.inner.persist_path.borrow_mut() = Some(path);
    }

    #[must_use]
    pub fn power_mode(&self) -> PowerMode {
        self.inner.power_mode.get()
    }

    /// Sets volume (clamped `0.0..=100.0`) and notifies listeners on change.
    pub fn set_volume(&self, value: f64) -> bool {
        let clamped = value.clamp(0.0, 100.0);
        if (self.inner.volume.get() - clamped).abs() < f64::EPSILON {
            return false;
        }
        self.inner.volume.set(clamped);
        self.notify();
        self.persist();
        true
    }

    pub fn set_muted(&self, muted: bool) {
        if self.inner.muted.replace(muted) == muted {
            return;
        }
        self.notify();
        self.persist();
    }

    /// Adjusts volume by `delta` and returns the new percentage.
    pub fn step_volume(&self, delta: f64) -> Option<u8> {
        let next = (self.inner.volume.get() + delta).clamp(0.0, 100.0);
        if self.set_volume(next) {
            Some(self.volume_percent())
        } else {
            None
        }
    }

    /// Icon name matching the current volume level.
    #[must_use]
    pub fn volume_icon(&self) -> &'static str {
        if self.is_muted() {
            "audio-volume-muted-symbolic"
        } else {
            volume_icon_for(self.volume_percent())
        }
    }

    /// Sets brightness (clamped `0.0..=100.0`) and notifies listeners on change.
    pub fn set_brightness(&self, value: f64) {
        let clamped = value.clamp(0.0, 100.0);
        if (self.inner.brightness.get() - clamped).abs() < f64::EPSILON {
            return;
        }
        self.inner.brightness.set(clamped);
        self.notify();
        self.persist();
    }

    pub fn set_wifi(&self, enabled: bool) {
        if self.inner.wifi.replace(enabled) == enabled {
            return;
        }
        self.notify();
        self.persist();
    }

    pub fn set_wifi_network(&self, ssid: impl Into<String>) {
        let ssid = ssid.into();
        if *self.inner.wifi_network.borrow() == ssid {
            return;
        }
        *self.inner.wifi_network.borrow_mut() = ssid;
        self.notify();
    }

    pub fn set_dnd(&self, enabled: bool) {
        if self.inner.dnd.replace(enabled) == enabled {
            return;
        }
        self.notify();
        self.persist();
    }

    pub fn set_night_light(&self, enabled: bool) {
        if self.inner.night_light.replace(enabled) == enabled {
            return;
        }
        self.notify();
        self.persist();
    }

    /// Whether the controller trigger is enabled.
    #[must_use]
    pub fn osk_controller(&self) -> bool {
        self.inner.osk_controller.get()
    }

    /// Enables or disables the controller trigger.
    pub fn set_osk_controller(&self, enabled: bool) {
        if self.inner.osk_controller.replace(enabled) == enabled {
            return;
        }
        self.notify();
        self.persist();
    }

    /// The gamepad button bound to the controller trigger.
    #[must_use]
    pub fn osk_controller_button(&self) -> OskGamepadButton {
        self.inner.osk_controller_button.get()
    }

    /// Rebind the controller trigger button.
    pub fn set_osk_controller_button(&self, button: OskGamepadButton) {
        if self.inner.osk_controller_button.replace(button) == button {
            return;
        }
        self.notify();
        self.persist();
    }

    /// Whether the mouse trigger is enabled.
    #[must_use]
    pub fn osk_mouse(&self) -> bool {
        self.inner.osk_mouse.get()
    }

    /// Enables or disables the mouse trigger.
    pub fn set_osk_mouse(&self, enabled: bool) {
        if self.inner.osk_mouse.replace(enabled) == enabled {
            return;
        }
        self.notify();
        self.persist();
    }

    /// The mouse button bound to the panel indicator trigger.
    #[must_use]
    pub fn osk_mouse_button(&self) -> OskMouseButton {
        self.inner.osk_mouse_button.get()
    }

    /// Rebind the mouse trigger button.
    pub fn set_osk_mouse_button(&self, button: OskMouseButton) {
        if self.inner.osk_mouse_button.replace(button) == button {
            return;
        }
        self.notify();
        self.persist();
    }

    /// Whether the tablet trigger is enabled.
    #[must_use]
    pub fn osk_tablet(&self) -> bool {
        self.inner.osk_tablet.get()
    }

    /// Enables or disables the tablet trigger.
    pub fn set_osk_tablet(&self, enabled: bool) {
        if self.inner.osk_tablet.replace(enabled) == enabled {
            return;
        }
        self.notify();
        self.persist();
    }

    /// The pen barrel button bound to the tablet trigger.
    #[must_use]
    pub fn osk_tablet_button(&self) -> OskTabletButton {
        self.inner.osk_tablet_button.get()
    }

    /// Rebind the tablet trigger button.
    pub fn set_osk_tablet_button(&self, button: OskTabletButton) {
        if self.inner.osk_tablet_button.replace(button) == button {
            return;
        }
        self.notify();
        self.persist();
    }

    pub fn set_audio_output(&self, index: usize) {
        let index_changed = self.inner.audio_output.replace(index) != index;
        let id_changed = self.sync_audio_output_id(index);
        if index_changed {
            self.notify();
        }
        if index_changed || id_changed {
            self.persist();
        }
    }

    pub fn set_audio_input(&self, index: usize) {
        let index_changed = self.inner.audio_input.replace(index) != index;
        let id_changed = self.sync_audio_input_id(index);
        if index_changed {
            self.notify();
        }
        if index_changed || id_changed {
            self.persist();
        }
    }

    /// Restores the output selection together with its persisted device id.
    pub(crate) fn restore_audio_output(&self, index: usize, id: &str) {
        let index_changed = self.inner.audio_output.replace(index) != index;
        let id_changed = {
            let mut slot = self.inner.audio_output_id.borrow_mut();
            if slot.as_str() == id {
                false
            } else {
                *slot = id.to_string();
                true
            }
        };
        if index_changed {
            self.notify();
        }
        if index_changed || id_changed {
            self.persist();
        }
    }

    /// Restores the input selection together with its persisted device id.
    pub(crate) fn restore_audio_input(&self, index: usize, id: &str) {
        let index_changed = self.inner.audio_input.replace(index) != index;
        let id_changed = {
            let mut slot = self.inner.audio_input_id.borrow_mut();
            if slot.as_str() == id {
                false
            } else {
                *slot = id.to_string();
                true
            }
        };
        if index_changed {
            self.notify();
        }
        if index_changed || id_changed {
            self.persist();
        }
    }

    pub fn set_power_mode(&self, mode: PowerMode) {
        if self.inner.power_mode.replace(mode) == mode {
            return;
        }
        self.notify();
        self.persist();
    }

    pub fn connect_changed(&self, listener: impl Fn() + 'static) {
        self.inner.listeners.borrow_mut().push(Rc::new(listener));
    }

    #[must_use]
    pub fn downgrade(&self) -> WeakQuickState {
        WeakQuickState(Rc::downgrade(&self.inner))
    }

    fn sync_audio_output_id(&self, index: usize) -> bool {
        let rows = self.inner.audio_outputs.borrow();
        if rows.is_empty() {
            return false;
        }
        let id = rows.get(index).map(|row| row.id.clone()).unwrap_or_default();
        drop(rows);
        let mut slot = self.inner.audio_output_id.borrow_mut();
        if *slot == id {
            false
        } else {
            *slot = id;
            true
        }
    }

    fn sync_audio_input_id(&self, index: usize) -> bool {
        let rows = self.inner.audio_inputs.borrow();
        if rows.is_empty() {
            return false;
        }
        let id = rows.get(index).map(|row| row.id.clone()).unwrap_or_default();
        drop(rows);
        let mut slot = self.inner.audio_input_id.borrow_mut();
        if *slot == id {
            false
        } else {
            *slot = id;
            true
        }
    }

    fn persist(&self) {
        let path = self.inner.persist_path.borrow().clone();
        let Some(path) = path else {
            return;
        };
        let snapshot = quick_persist::snapshot(self);
        if let Err(error) = quick_persist::save(&path, &snapshot) {
            eprintln!("delima-shell: saving quick.conf: {error}");
        }
    }

    fn notify(&self) {
        if self.inner.notifying.get() {
            self.inner.pending_notify.set(true);
            return;
        }
        self.inner.notifying.set(true);
        loop {
            self.inner.pending_notify.set(false);
            let listeners = self.inner.listeners.borrow().clone();
            for listener in listeners {
                listener();
            }
            if !self.inner.pending_notify.get() {
                break;
            }
        }
        self.inner.notifying.set(false);
    }
}

/// Non-owning handle for listeners.
#[derive(Clone)]
pub struct WeakQuickState(Weak<QuickInner>);

impl WeakQuickState {
    #[must_use]
    pub fn upgrade(&self) -> Option<QuickState> {
        self.0.upgrade().map(|inner| QuickState { inner })
    }
}

/// Whether the machine has a real system battery (laptop/handheld), as opposed
/// to an AC-only desktop. Peripheral device batteries (mice, keyboards) do
/// not count.
/// Whether the machine has a real system battery, probing `root`.
#[must_use]
pub fn has_hardware_battery_at(root: &std::path::Path) -> bool {
    let Ok(entries) = std::fs::read_dir(root) else {
        return false;
    };
    entries.filter_map(Result::ok).any(|entry| {
        let path = entry.path();
        std::fs::read_to_string(path.join("type"))
            .map(|kind| kind.trim() == "Battery")
            .unwrap_or(false)
            && std::fs::read_to_string(path.join("scope"))
                .map(|scope| !scope.trim().eq_ignore_ascii_case("Device"))
                .unwrap_or(true)
    })
}

/// Whether the machine has a real system battery (laptop/handheld), as opposed
/// to an AC-only desktop. Peripheral device batteries (mice, keyboards) do
/// not count. Probes the default sysfs path.
#[must_use]
pub fn has_hardware_battery() -> bool {
    has_hardware_battery_at(std::path::Path::new("/sys/class/power_supply"))
}

/// Maps a `0..=100` percentage to a symbolic speaker icon name.
#[must_use]
pub fn volume_icon_for(percent: u8) -> &'static str {
    match percent {
        0 => "audio-volume-muted-symbolic",
        1..=33 => "audio-volume-low-symbolic",
        34..=66 => "audio-volume-medium-symbolic",
        _ => "audio-volume-high-symbolic",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn scratch(name: &str) -> PathBuf {
        let base =
            std::env::temp_dir().join(format!("delima-quick-state-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        base
    }

    fn supply(root: &std::path::Path, name: &str, files: &[(&str, &str)]) {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        for (file, contents) in files {
            std::fs::write(dir.join(file), contents).unwrap();
        }
    }

    #[test]
    fn battery_probe_ignores_ac_only_desktops_and_peripherals() {
        let root = scratch("ac-only");
        supply(&root, "AC", &[("type", "Mains\n")]);
        assert!(!has_hardware_battery_at(&root));

        supply(
            &root,
            "hidpp_battery_0",
            &[("type", "Battery\n"), ("scope", "Device\n")],
        );
        assert!(!has_hardware_battery_at(&root));

        supply(
            &root,
            "BAT0",
            &[("type", "Battery\n"), ("scope", "System\n")],
        );
        assert!(has_hardware_battery_at(&root));

        assert!(!has_hardware_battery_at(&root.join("missing")));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn volume_clamps_and_steps() {
        let state = QuickState::new();
        assert_eq!(state.volume_percent(), 72);

        assert_eq!(state.step_volume(5.0), Some(77));
        assert_eq!(state.step_volume(50.0), Some(100));
        // Already at max: no-op.
        assert_eq!(state.step_volume(5.0), None);

        assert_eq!(state.step_volume(-120.0), Some(0));
        assert_eq!(state.step_volume(-5.0), None);
    }

    #[test]
    fn changing_volume_while_muted_keeps_the_mute_and_the_level() {
        let state = QuickState::new();
        state.set_muted(true);
        assert!(state.is_muted());
        assert_eq!(state.volume_percent(), 72);

        assert!(state.set_volume(40.0));
        assert!(state.is_muted(), "a volume write must not unmute the sink");
        assert_eq!(state.volume_percent(), 40);

        assert_eq!(state.step_volume(5.0), Some(45));
        assert!(state.is_muted());
        assert_eq!(state.volume_percent(), 45);
        assert_eq!(state.volume_icon(), "audio-volume-muted-symbolic");
    }

    #[test]
    fn rapid_mute_toggles_end_on_the_requested_state() {
        let state = QuickState::new();
        for muted in [true, false, true, false, true] {
            state.set_muted(muted);
            assert_eq!(state.is_muted(), muted);
            assert_eq!(
                state.volume_percent(),
                72,
                "mute changes never rewrite the level"
            );
        }
    }

    #[test]
    fn switching_output_devices_keeps_the_mute_and_level() {
        let state = QuickState::new();
        state.set_muted(true);
        state.set_volume(33.0);
        state.set_audio_output(1);
        assert_eq!(state.audio_output(), 1);
        assert!(state.is_muted(), "a device switch is not an unmute");
        assert_eq!(state.volume_percent(), 33);
    }

    #[test]
    fn application_rows_are_shared_and_notify_once_per_visible_change() {
        let state = QuickState::new();
        let hits = Rc::new(Cell::new(0));
        let counter = hits.clone();
        state.connect_changed(move || counter.set(counter.get() + 1));

        state.set_apps(delima_system::audio::mock_app_streams());
        assert_eq!(state.apps().len(), 2);
        assert_eq!(hits.get(), 1);
        // An identical host read is silent, so a poll never repaints.
        state.set_apps(delima_system::audio::mock_app_streams());
        assert_eq!(hits.get(), 1);
        // The shared row is what the popover and Settings both read.
        assert_eq!(
            state.app("orbit radio").map(|row| row.percent),
            Some(45)
        );
        assert_eq!(state.app_mixer().find("Prism Player").map(|row| row.percent), Some(72));

        // A per-app level write touches only that row.
        state.set_app_percent("Orbit Radio", 20);
        assert_eq!(hits.get(), 2);
        assert_eq!(state.app("Prism Player").map(|row| row.percent), Some(72));
        assert_eq!(state.volume_percent(), 72, "the master volume is separate");

        state.set_app_muted("Orbit Radio", true);
        assert_eq!(hits.get(), 3);
        assert!(state.app("Orbit Radio").expect("row").muted);
        assert!(!state.app("Prism Player").expect("row").muted);
        assert!(!state.is_muted(), "an app mute never mutes the master sink");
    }

    #[test]
    fn volume_icon_tracks_thresholds() {
        assert_eq!(volume_icon_for(0), "audio-volume-muted-symbolic");
        assert_eq!(volume_icon_for(1), "audio-volume-low-symbolic");
        assert_eq!(volume_icon_for(33), "audio-volume-low-symbolic");
        assert_eq!(volume_icon_for(34), "audio-volume-medium-symbolic");
        assert_eq!(volume_icon_for(66), "audio-volume-medium-symbolic");
        assert_eq!(volume_icon_for(67), "audio-volume-high-symbolic");
        assert_eq!(volume_icon_for(100), "audio-volume-high-symbolic");
    }

    #[test]
    fn notifies_only_on_actual_changes() {
        let state = QuickState::new();
        let hits = Rc::new(Cell::new(0));
        let hits_clone = hits.clone();
        state.connect_changed(move || hits_clone.set(hits_clone.get() + 1));

        state.set_wifi(true);
        assert_eq!(hits.get(), 0);
        state.set_wifi(false);
        assert_eq!(hits.get(), 1);
        state.set_dnd(true);
        assert_eq!(hits.get(), 2);
        state.set_brightness(40.0);
        assert_eq!(hits.get(), 3);
    }

    #[test]
    fn brightness_availability_tracks_the_probe_and_notifies_once() {
        let state = QuickState::new();
        assert!(state.brightness_available(), "the default assumes a panel");
        let hits = Rc::new(Cell::new(0));
        let counter = hits.clone();
        state.connect_changed(move || counter.set(counter.get() + 1));

        state.set_brightness_available(false);
        assert!(!state.brightness_available());
        assert_eq!(hits.get(), 1);
        state.set_brightness_available(false);
        assert_eq!(hits.get(), 1, "an unchanged probe result is silent");
    }

    #[test]
    fn host_volume_is_adopted_without_a_write_echo() {
        let state = QuickState::new();
        let hits = Rc::new(Cell::new(0));
        let counter = hits.clone();
        state.connect_changed(move || counter.set(counter.get() + 1));

        state.adopt_host_volume(41.0);
        assert_eq!(state.volume_percent(), 41);
        assert_eq!(hits.get(), 1);
        state.adopt_host_volume(41.0);
        assert_eq!(hits.get(), 1, "the same probe value is silent");

        state.adopt_host_mute(true);
        assert!(state.is_muted());
        assert_eq!(hits.get(), 2);
        state.adopt_host_mute(true);
        assert_eq!(hits.get(), 2);
    }

    #[test]
    fn media_state_reports_an_idle_widget_without_a_player() {
        let state = QuickState::new();
        let idle = state.media();
        assert!(!idle.active());
        assert_eq!(idle.title_or_idle(), "Media Playback");
        assert_eq!(idle.subtitle_or_idle(), "No active player");
        assert_eq!(idle.icon_name(), "media-playback-start-symbolic");

        state.set_media(MediaState {
            player: "spotify".into(),
            title: "Midnight City".into(),
            subtitle: "M83".into(),
            playing: true,
        });
        let playing = state.media();
        assert!(playing.active());
        assert_eq!(playing.title_or_idle(), "Midnight City");
        assert_eq!(playing.subtitle_or_idle(), "M83");
        assert_eq!(playing.icon_name(), "media-playback-pause-symbolic");
    }

    #[test]
    fn device_and_network_lists_replace_atomically() {
        let state = QuickState::new();
        assert!(state.audio_outputs().is_empty());
        state.set_audio_devices(
            vec![AudioDeviceRow {
                id: "42".into(),
                name: "Speakers".into(),
            }],
            vec![AudioDeviceRow {
                id: "50".into(),
                name: "Microphone".into(),
            }],
        );
        assert_eq!(state.audio_outputs()[0].name, "Speakers");
        assert_eq!(state.audio_inputs()[0].id, "50");

        state.set_wifi_networks(vec![WifiRow {
            ssid: "Lab".into(),
            signal: 90,
            secured: true,
            security: "WPA2".into(),
            band: "5 GHz".into(),
            connected: true,
        }]);
        assert_eq!(state.wifi_networks().len(), 1);
        assert_eq!(state.wifi_networks()[0].ssid, "Lab");
        assert_eq!(state.wifi_networks()[0].band, "5 GHz");

        state.set_network_devices(delima_system::network::mock_device_statuses());
        assert_eq!(state.network_devices().len(), 2);
    }

    #[test]
    fn bluetooth_state_starts_absent_and_notifies_only_on_real_changes() {
        let state = QuickState::new();
        assert!(!state.bt_available());
        assert!(!state.bt_powered());
        assert!(state.bt_devices().is_empty());

        let hits = Rc::new(Cell::new(0));
        let counter = hits.clone();
        state.connect_changed(move || counter.set(counter.get() + 1));

        let device = BluetoothQuickDevice {
            path: "/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF".into(),
            address: "AA:BB:CC:DD:EE:FF".into(),
            name: "Headphones".into(),
            connected: true,
            paired: true,
            battery_percentage: Some(78),
            icon: "audio-headset-symbolic".into(),
        };

        assert!(state.set_bluetooth_state(true, true, vec![device.clone()]));
        assert_eq!(hits.get(), 1);
        assert!(state.bt_available());
        assert!(state.bt_powered());
        assert_eq!(state.bt_devices(), vec![device.clone()]);

        // Same snapshot is silent.
        assert!(!state.set_bluetooth_state(true, true, vec![device.clone()]));
        assert_eq!(hits.get(), 1);

        // Power toggle updates once and is silent when already there.
        assert!(state.set_bluetooth_powered(false));
        assert!(!state.bt_powered());
        assert_eq!(hits.get(), 2);
        assert!(!state.set_bluetooth_powered(false));
        assert_eq!(hits.get(), 2);

        // Removing the adapter clears power and devices even if a stale
        // snapshot still claims them.
        assert!(state.set_bluetooth_state(false, true, vec![device.clone()]));
        assert_eq!(hits.get(), 3);
        assert!(!state.bt_available());
        assert!(!state.bt_powered());
        assert!(state.bt_devices().is_empty());

        // An unavailable adapter cannot be powered on from the UI.
        assert!(!state.set_bluetooth_powered(true));
        assert!(!state.bt_powered());
        assert_eq!(hits.get(), 3);
    }

    #[test]
    fn bluetooth_device_rows_map_bluez_fields() {
        let snapshot = delima_system::bluetooth::mock_snapshot();
        let devices: Vec<BluetoothQuickDevice> = snapshot
            .paired_devices()
            .into_iter()
            .map(BluetoothQuickDevice::from_device)
            .collect();
        assert!(!devices.is_empty());
        assert!(devices[0].paired);
        assert!(devices.iter().all(|device| !device.path.is_empty()));
        assert!(devices.iter().all(|device| !device.icon.is_empty()));
    }

    #[test]
    fn osk_triggers_default_off_and_persistable_setters_notify() {
        let state = QuickState::new();
        assert!(!state.osk_controller());
        assert_eq!(state.osk_controller_button(), OskGamepadButton::Select);
        assert!(!state.osk_mouse());
        assert_eq!(state.osk_mouse_button(), OskMouseButton::Middle);
        assert!(!state.osk_tablet());
        assert_eq!(state.osk_tablet_button(), OskTabletButton::Barrel1);

        let hits = Rc::new(Cell::new(0));
        let counter = hits.clone();
        state.connect_changed(move || counter.set(counter.get() + 1));

        state.set_osk_controller(true);
        state.set_osk_controller_button(OskGamepadButton::Start);
        state.set_osk_mouse(true);
        state.set_osk_mouse_button(OskMouseButton::Right);
        state.set_osk_tablet(true);
        state.set_osk_tablet_button(OskTabletButton::Barrel2);
        assert_eq!(hits.get(), 6);
        assert!(state.osk_controller());
        assert_eq!(state.osk_controller_button(), OskGamepadButton::Start);
        assert!(state.osk_mouse());
        assert_eq!(state.osk_mouse_button(), OskMouseButton::Right);
        assert!(state.osk_tablet());
        assert_eq!(state.osk_tablet_button(), OskTabletButton::Barrel2);

        // Same value is silent.
        state.set_osk_controller(true);
        state.set_osk_controller_button(OskGamepadButton::Start);
        assert_eq!(hits.get(), 6);
    }

    #[test]
    fn reentrant_and_rapid_toggles_never_panic_or_loop() {
        let state = QuickState::new();
        let state_copy = state.clone();
        let calls = Rc::new(Cell::new(0));
        let calls_copy = calls.clone();
        state.connect_changed(move || {
            calls_copy.set(calls_copy.get() + 1);
            // Re-entrant write inside a listener must not panic on RefCell.
            if calls_copy.get() == 1 {
                state_copy.set_muted(true);
            }
        });
        for i in 0..20 {
            state.set_wifi(i % 2 == 0);
        }
        assert!(calls.get() >= 20);
        assert!(state.is_muted());
    }
}
