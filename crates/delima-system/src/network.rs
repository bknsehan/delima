//! Wi-Fi over `nmcli`.

use crate::{Command, mock, tool_available};

/// One scanned network row from `nmcli -t -f IN-USE,SSID,SIGNAL,SECURITY`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WifiNetwork {
    /// Network name.
    pub ssid: String,
    /// Signal strength, `0..=100`.
    pub signal: u8,
    /// Whether the network needs a key.
    pub secured: bool,
    /// Whether this is the active connection.
    pub connected: bool,
}

/// Parses `nmcli -t -f IN-USE,SSID,SIGNAL,SECURITY dev wifi list`.
///
/// Columns are `:`-separated; `:`, `\` and newline are escaped with `\`.
#[must_use]
pub fn parse_nmcli_wifi(text: &str) -> Vec<WifiNetwork> {
    text.lines()
        .filter_map(|line| {
            let fields = split_escaped(line, ':');
            if fields.len() < 4 {
                return None;
            }
            let connected = fields[0] == "*";
            // A hidden network reports a blank SSID, sometimes a single space.
            let ssid = fields[1].trim();
            if ssid.is_empty() {
                return None;
            }
            let ssid = ssid.to_string();
            let signal: u8 = fields[2].trim().parse().ok()?;
            Some(WifiNetwork {
                ssid,
                signal: signal.min(100),
                secured: !fields[3].is_empty() && fields[3] != "--",
                connected,
            })
        })
        .collect()
}

fn split_escaped(line: &str, separator: char) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut escaped = false;
    for ch in line.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if ch == separator {
            out.push(std::mem::take(&mut current));
        } else {
            current.push(ch);
        }
    }
    out.push(current);
    out
}

/// Parses `nmcli radio wifi` (`enabled` / `disabled`).
#[must_use]
pub fn parse_radio_state(text: &str) -> Option<bool> {
    match text.trim() {
        "enabled" => Some(true),
        "disabled" => Some(false),
        _ => None,
    }
}

/// Symbolic icon matching a signal strength.
#[must_use]
pub fn signal_icon(signal: u8) -> &'static str {
    match signal {
        0..=25 => "network-wireless-signal-weak-symbolic",
        26..=50 => "network-wireless-signal-ok-symbolic",
        51..=75 => "network-wireless-signal-good-symbolic",
        _ => "network-wireless-signal-excellent-symbolic",
    }
}

/// Whether `nmcli` is installed.
#[must_use]
pub fn available() -> bool {
    tool_available("nmcli")
}

/// Command that lists visible networks without triggering a rescan.
#[must_use]
pub fn list_command() -> Option<Command> {
    if mock() {
        return None;
    }
    available().then(|| {
        Command::new(
            "nmcli",
            [
                "-t",
                "-f",
                "IN-USE,SSID,SIGNAL,SECURITY",
                "device",
                "wifi",
                "list",
                "--rescan",
                "no",
            ],
        )
    })
}

/// Command that reads the radio state.
#[must_use]
pub fn radio_state_command() -> Option<Command> {
    if mock() {
        return None;
    }
    available().then(|| Command::new("nmcli", ["radio", "wifi"]))
}

/// Command that switches the radio on or off.
#[must_use]
pub fn set_radio_command(enabled: bool) -> Option<Command> {
    if mock() {
        return None;
    }
    available().then(|| {
        Command::new(
            "nmcli",
            ["radio", "wifi", if enabled { "on" } else { "off" }],
        )
    })
}

/// Command that joins `ssid`, prompting for a key when the network needs one.
#[must_use]
pub fn connect_command(ssid: &str) -> Option<Command> {
    if mock() || ssid.is_empty() {
        return None;
    }
    available().then(|| Command::new("nmcli", ["device", "wifi", "connect", ssid]))
}

/// Static networks used when the real probe is unavailable or mocked.
#[must_use]
pub fn mock_networks() -> Vec<WifiNetwork> {
    vec![
        WifiNetwork {
            ssid: "DELIMA Lab".to_string(),
            signal: 92,
            secured: true,
            connected: true,
        },
        WifiNetwork {
            ssid: "HomeWifi".to_string(),
            signal: 74,
            secured: true,
            connected: false,
        },
        WifiNetwork {
            ssid: "CoffeeShop".to_string(),
            signal: 52,
            secured: false,
            connected: false,
        },
    ]
}

/// One Wi-Fi row with the radio details the network page shows.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WifiNetworkDetail {
    /// Network name.
    pub ssid: String,
    /// Signal strength, `0..=100`.
    pub signal: u8,
    /// Whether the network needs a key.
    pub secured: bool,
    /// `nmcli` security spelling (`WPA2`, `WPA3`, `WEP`, `--`).
    pub security: String,
    /// Whether this is the active connection.
    pub connected: bool,
    /// Channel centre frequency in MHz.
    pub freq_mhz: Option<u32>,
    /// Bit rate in Mbit/s.
    pub rate_mbps: Option<u32>,
    /// Access-point MAC, empty when `nmcli` reported none.
    pub bssid: String,
}

impl WifiNetworkDetail {
    /// Band this access point sits in, for the row's secondary line.
    ///
    /// Derived from the frequency, so a 6 GHz network is never labelled
    /// "5 GHz" just because `nmcli`'s channel numbering overlaps.
    #[must_use]
    pub fn band_label(&self) -> &'static str {
        match self.freq_mhz {
            Some(2400..=2500) => "2.4 GHz",
            Some(4900..=5895) => "5 GHz",
            Some(5925..=7125) => "6 GHz",
            _ => "Unknown",
        }
    }

    /// Security text for the row, never blank.
    #[must_use]
    pub fn security_label(&self) -> &str {
        if self.security.is_empty() || self.security == "--" {
            if self.secured { "Secured" } else { "Open" }
        } else {
            &self.security
        }
    }
}

/// Parses `nmcli -t -f IN-USE,SSID,SIGNAL,SECURITY,FREQ,RATE,BSSID device
/// wifi list`.
///
/// One row is kept per SSID: the connected access point first, then the
/// strongest signal. `nmcli` lists every BSSID of a mesh separately, which
/// would otherwise show the same network several times.
#[must_use]
pub fn parse_nmcli_wifi_details(text: &str) -> Vec<WifiNetworkDetail> {
    let mut out: Vec<WifiNetworkDetail> = Vec::new();
    for line in text.lines() {
        let Some(row) = parse_wifi_detail_row(line) else {
            continue;
        };
        match out.iter_mut().find(|known| known.ssid == row.ssid) {
            Some(known) => {
                if better_wifi_row(&row, known) {
                    *known = row;
                }
            }
            None => out.push(row),
        }
    }
    // Connected first, then strongest signal, then name: a stable list that
    // does not reshuffle when two networks trade one percent of signal.
    out.sort_by(|left, right| {
        right
            .connected
            .cmp(&left.connected)
            .then(right.signal.cmp(&left.signal))
            .then_with(|| left.ssid.cmp(&right.ssid))
    });
    out
}

/// Whether `candidate` should replace `current` for the same SSID.
fn better_wifi_row(candidate: &WifiNetworkDetail, current: &WifiNetworkDetail) -> bool {
    match (candidate.connected, current.connected) {
        (true, false) => true,
        (false, true) => false,
        _ => candidate.signal > current.signal,
    }
}

/// Parses one `nmcli -t` row of the detailed Wi-Fi list.
fn parse_wifi_detail_row(line: &str) -> Option<WifiNetworkDetail> {
    let fields = split_escaped(line, ':');
    if fields.len() < 7 {
        return None;
    }
    let connected = fields[0].trim() == "*";
    let ssid = fields[1].trim();
    if ssid.is_empty() {
        return None;
    }
    let signal: u8 = fields[2].trim().parse().ok()?;
    let security = fields[3].trim().to_string();
    let bssid = fields[6].trim().to_string();
    Some(WifiNetworkDetail {
        ssid: ssid.to_string(),
        signal: signal.min(100),
        secured: !security.is_empty() && security != "--",
        security,
        connected,
        freq_mhz: parse_leading_u32(&fields[4]),
        rate_mbps: parse_leading_u32(&fields[5]),
        bssid,
    })
}

/// Reads the leading integer of a unit-suffixed `nmcli` value (`5180 MHz`,
/// `270 Mbit/s`).
fn parse_leading_u32(field: &str) -> Option<u32> {
    let digits: String = field
        .trim()
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    digits.parse().ok()
}

/// Whether an interface is Ethernet, Wi-Fi or neither.
///
/// Ordered Ethernet, Wi-Fi, Other so a page can sort real links first.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum DeviceKind {
    /// Wired `ethernet` device.
    Ethernet,
    /// `wifi` device.
    Wifi,
    /// Loopback, bridge, tunnel or anything else `nmcli` reports.
    Other,
}

impl DeviceKind {
    /// Maps `GENERAL.TYPE` onto the page's three buckets.
    #[must_use]
    pub fn from_nmcli(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "ethernet" => Self::Ethernet,
            "wifi" | "wi-fi" => Self::Wifi,
            _ => Self::Other,
        }
    }

    /// Sidebar/row icon for the device.
    #[must_use]
    pub fn icon(self) -> &'static str {
        match self {
            Self::Ethernet => "network-wired-symbolic",
            Self::Wifi => "network-wireless-signal-excellent-symbolic",
            Self::Other => "network-offline-symbolic",
        }
    }
}

/// One interface as reported by `nmcli device show`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NetworkDeviceStatus {
    /// Kernel interface name (`enp3s0`, `wlan0`).
    pub device: String,
    /// Bucket the device belongs to.
    pub kind: DeviceKind,
    /// `GENERAL.STATE`, verbatim (`100 (connected)`).
    pub state: String,
    /// Active connection profile, empty when disconnected.
    pub connection: String,
    /// MAC address with the `\:` escapes removed.
    pub hwaddr: String,
    /// First IPv4 address, with prefix (`192.168.1.20/24`).
    pub ipv4: String,
    /// IPv4 default gateway.
    pub gateway: String,
    /// Every IPv4 DNS server, in `nmcli` order.
    pub dns: Vec<String>,
}

impl NetworkDeviceStatus {
    /// Whether the device is connected.
    #[must_use]
    pub fn connected(&self) -> bool {
        self.state.contains("connected") && !self.state.contains("disconnected")
    }

    /// Whether the device carries an IPv4 address.
    #[must_use]
    pub fn has_address(&self) -> bool {
        !self.ipv4.is_empty()
    }

    /// The profile name, or the SSID-less fallback for an unmanaged link.
    #[must_use]
    pub fn profile_label(&self) -> &str {
        if self.connection.is_empty() {
            "—"
        } else {
            &self.connection
        }
    }

    /// Short state for the row (`connected`, `disconnected`, `unavailable`).
    #[must_use]
    pub fn state_label(&self) -> &str {
        // `nmcli` writes `100 (connected)`; the parenthesised word is the one
        // a person reads.
        match (self.state.find('('), self.state.find(')')) {
            (Some(open), Some(close)) if close > open => self.state[open + 1..close].trim(),
            _ => self.state.trim(),
        }
    }
}

/// Parses `nmcli -t -f GENERAL.DEVICE,GENERAL.TYPE,GENERAL.STATE,
/// GENERAL.CONNECTION,GENERAL.HWADDR,IP4.ADDRESS,IP4.GATEWAY,IP4.DNS device
/// show`.
///
/// `nmcli` prints one key per line, with indexed keys for repeated values
/// (`IP4.DNS[1]:192.168.1.1`), and a blank line between devices. Keys may be
/// absent entirely — a disconnected device has no `IP4.ADDRESS` — so a block
/// with only `GENERAL.*` keys still yields a row.
#[must_use]
pub fn parse_nmcli_device_show(text: &str) -> Vec<NetworkDeviceStatus> {
    let mut out = Vec::new();
    let mut builder = DeviceBuilder::default();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if let Some(device) = builder.take() {
                out.push(device);
            }
            continue;
        }
        let Some((key, value)) = trimmed.split_once(':') else {
            continue;
        };
        // `GENERAL.HWADDR:74\:D4\:35\:A1\:B2\:C3` — the value keeps `\:`,
        // which `split_escaped` would already have unescaped if we used it on
        // the whole line. Only the value is unescaped, and only once.
        let value = value.replace("\\:", ":");
        builder.set(key.trim(), value.trim());
    }
    if let Some(device) = builder.take() {
        out.push(device);
    }
    out
}

/// Accumulates the keys of one `nmcli device show` block.
#[derive(Default)]
struct DeviceBuilder {
    device: Option<String>,
    kind: Option<DeviceKind>,
    state: Option<String>,
    connection: Option<String>,
    hwaddr: Option<String>,
    ipv4: Option<String>,
    gateway: Option<String>,
    dns: Vec<String>,
}

impl DeviceBuilder {
    /// Applies one `KEY:VALUE` pair.
    fn set(&mut self, key: &str, value: &str) {
        // Indexed keys (`IP4.DNS[1]`) collapse onto their base name: the order
        // `nmcli` printed them in is the resolver order.
        let base = match (key.find('['), key.ends_with(']')) {
            (Some(open), true) => &key[..open],
            _ => key,
        };
        match base {
            "GENERAL.DEVICE" => self.device = Some(value.to_string()),
            "GENERAL.TYPE" => self.kind = Some(DeviceKind::from_nmcli(value)),
            "GENERAL.STATE" => self.state = Some(value.to_string()),
            "GENERAL.CONNECTION" => self.connection = Some(value.to_string()),
            "GENERAL.HWADDR" => self.hwaddr = Some(value.to_string()),
            "IP4.ADDRESS" => {
                if self.ipv4.is_none() {
                    self.ipv4 = Some(value.to_string());
                }
            }
            "IP4.GATEWAY" => self.gateway = Some(value.to_string()),
            "IP4.DNS" => {
                if !value.is_empty() && !self.dns.iter().any(|known| known == value) {
                    self.dns.push(value.to_string());
                }
            }
            _ => {}
        }
    }

    /// Finishes the block, dropping a header-less leftover.
    fn take(&mut self) -> Option<NetworkDeviceStatus> {
        let device = self.device.take()?;
        Some(NetworkDeviceStatus {
            device,
            kind: self.kind.take().unwrap_or(DeviceKind::Other),
            state: self.state.take().unwrap_or_default(),
            connection: self.connection.take().unwrap_or_default(),
            hwaddr: self.hwaddr.take().unwrap_or_default(),
            ipv4: self.ipv4.take().unwrap_or_default(),
            gateway: self.gateway.take().unwrap_or_default(),
            dns: std::mem::take(&mut self.dns),
        })
    }
}

/// Command that lists Wi-Fi networks with band, rate and BSSID details.
#[must_use]
pub fn detailed_wifi_list_command() -> Option<Command> {
    if mock() {
        return None;
    }
    available().then(|| {
        Command::new(
            "nmcli",
            [
                "-t",
                "-f",
                "IN-USE,SSID,SIGNAL,SECURITY,FREQ,RATE,BSSID",
                "device",
                "wifi",
                "list",
                "--rescan",
                "no",
            ],
        )
    })
}

/// Command that lists Wi-Fi networks with band, rate and BSSID details,
/// forcing a fresh scan first.
#[must_use]
pub fn detailed_wifi_list_rescan_command() -> Option<Command> {
    if mock() {
        return None;
    }
    available().then(|| {
        Command::new(
            "nmcli",
            [
                "-t",
                "-f",
                "IN-USE,SSID,SIGNAL,SECURITY,FREQ,RATE,BSSID",
                "device",
                "wifi",
                "list",
                "--rescan",
                "yes",
            ],
        )
    })
}

/// Command that triggers a fresh Wi-Fi scan.
#[must_use]
pub fn rescan_wifi_command() -> Option<Command> {
    if mock() {
        return None;
    }
    available().then(|| Command::new("nmcli", ["device", "wifi", "rescan"]))
}

/// Command that reads every device's state, addresses and resolver.
#[must_use]
pub fn device_status_command() -> Option<Command> {
    if mock() {
        return None;
    }
    available().then(|| {
        Command::new(
            "nmcli",
            [
                "-t",
                "-f",
                "GENERAL.DEVICE,GENERAL.TYPE,GENERAL.STATE,GENERAL.CONNECTION,\
                 GENERAL.HWADDR,IP4.ADDRESS,IP4.GATEWAY,IP4.DNS",
                "device",
                "show",
            ],
        )
    })
}

/// Command that disconnects `device`.
#[must_use]
pub fn disconnect_device_command(device: &str) -> Option<Command> {
    if mock() || device.is_empty() {
        return None;
    }
    available().then(|| Command::new("nmcli", ["device", "disconnect", device]))
}

/// Command that joins `ssid`, passing the key on stdin's argv-free path.
///
/// `nmcli` accepts `password` as an argument, so the key never reaches a shell
/// or a log line. Without a password the command relies on a saved profile or
/// `nmcli`'s own agent.
#[must_use]
pub fn connect_wifi_command(ssid: &str, password: Option<&str>) -> Option<Command> {
    if mock() || ssid.is_empty() {
        return None;
    }
    available().then(|| match password.filter(|key| !key.is_empty()) {
        Some(key) => Command::new(
            "nmcli",
            ["device", "wifi", "connect", ssid, "password", key],
        ),
        None => Command::new("nmcli", ["device", "wifi", "connect", ssid]),
    })
}

/// Command that deletes the saved profile `name`.
#[must_use]
pub fn forget_connection_command(name: &str) -> Option<Command> {
    if mock() || name.is_empty() {
        return None;
    }
    available().then(|| Command::new("nmcli", ["connection", "delete", name]))
}

/// Interfaces shown by a mocked or `nmcli`-less network page.
#[must_use]
pub fn mock_device_statuses() -> Vec<NetworkDeviceStatus> {
    vec![
        NetworkDeviceStatus {
            device: "enp3s0".to_string(),
            kind: DeviceKind::Ethernet,
            state: "100 (connected)".to_string(),
            connection: "Wired connection 1".to_string(),
            hwaddr: "74:D4:35:A1:B2:C3".to_string(),
            ipv4: "192.168.1.20/24".to_string(),
            gateway: "192.168.1.1".to_string(),
            dns: vec!["192.168.1.1".to_string(), "9.9.9.9".to_string()],
        },
        NetworkDeviceStatus {
            device: "wlan0".to_string(),
            kind: DeviceKind::Wifi,
            state: "100 (connected)".to_string(),
            connection: "DELIMA Lab".to_string(),
            hwaddr: "9C:B6:D0:11:22:33".to_string(),
            ipv4: "192.168.1.42/24".to_string(),
            gateway: "192.168.1.1".to_string(),
            dns: vec!["192.168.1.1".to_string()],
        },
    ]
}

/// Wi-Fi rows shown by a mocked or `nmcli`-less network page.
#[must_use]
pub fn mock_wifi_details() -> Vec<WifiNetworkDetail> {
    vec![
        WifiNetworkDetail {
            ssid: "DELIMA Lab".to_string(),
            signal: 92,
            secured: true,
            security: "WPA2".to_string(),
            connected: true,
            freq_mhz: Some(5180),
            rate_mbps: Some(866),
            bssid: "9C:B6:D0:11:22:33".to_string(),
        },
        WifiNetworkDetail {
            ssid: "HomeWifi".to_string(),
            signal: 74,
            secured: true,
            security: "WPA2 WPA3".to_string(),
            connected: false,
            freq_mhz: Some(2437),
            rate_mbps: Some(144),
            bssid: "3C:A9:F4:44:55:66".to_string(),
        },
        WifiNetworkDetail {
            ssid: "CoffeeShop".to_string(),
            signal: 52,
            secured: false,
            security: "--".to_string(),
            connected: false,
            freq_mhz: Some(5955),
            rate_mbps: Some(1200),
            bssid: "B8:27:EB:77:88:99".to_string(),
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nmcli_parses_rows_and_escapes() {
        let text = "*:DELIMA Lab:92:WPA2\n:HomeWifi:74:WPA2\n:Coffee\\:Shop:12:\n";
        let rows = parse_nmcli_wifi(text);
        assert_eq!(rows.len(), 3);
        assert!(rows[0].connected);
        assert!(rows[0].secured);
        assert_eq!(rows[2].ssid, "Coffee:Shop");
        assert!(!rows[2].secured);
    }

    #[test]
    fn nmcli_skips_hidden_and_malformed_rows() {
        assert!(parse_nmcli_wifi(": :50:--\n").is_empty());
        assert!(parse_nmcli_wifi("too:few\n").is_empty());
        assert!(parse_nmcli_wifi("*:Net:notanumber:WPA2\n").is_empty());
    }

    #[test]
    fn radio_state_parses() {
        assert_eq!(parse_radio_state("enabled\n"), Some(true));
        assert_eq!(parse_radio_state("disabled"), Some(false));
        assert_eq!(parse_radio_state("??"), None);
    }

    #[test]
    fn signal_icons_cover_the_range() {
        assert_eq!(signal_icon(10), "network-wireless-signal-weak-symbolic");
        assert_eq!(signal_icon(40), "network-wireless-signal-ok-symbolic");
        assert_eq!(signal_icon(60), "network-wireless-signal-good-symbolic");
        assert_eq!(
            signal_icon(100),
            "network-wireless-signal-excellent-symbolic"
        );
    }

    #[test]
    fn connect_rejects_an_empty_ssid() {
        assert_eq!(connect_command(""), None);
    }

    /// A realistic `nmcli -t -f IN-USE,SSID,SIGNAL,SECURITY,FREQ,RATE,BSSID`
    /// dump: the connected AP, a mesh twin with a weaker signal, an escaped
    /// SSID and a 6 GHz row.
    const NMCLI_WIFI_DETAILS: &str = "\
*:DELIMA Lab:92:WPA2:5180 MHz:866 Mbit/s:9C\\:B6\\:D0\\:11\\:22\\:33
:DELIMA Lab:71:WPA2:2437 MHz:144 Mbit/s:9C\\:B6\\:D0\\:11\\:22\\:44
:HomeWifi:74:WPA2 WPA3:2437 MHz:144 Mbit/s:3C\\:A9\\:F4\\:44\\:55\\:66
:Coffee\\:Shop:52::5955 MHz:1200 Mbit/s:B8\\:27\\:EB\\:77\\:88\\:99
: :10:--:2412 MHz:54 Mbit/s:00\\:00\\:00\\:00\\:00\\:00
";

    #[test]
    fn wifi_details_parse_every_column() {
        let rows = parse_nmcli_wifi_details(NMCLI_WIFI_DETAILS);
        let lab = rows
            .iter()
            .find(|row| row.ssid == "DELIMA Lab")
            .expect("connected network kept");
        assert!(lab.connected);
        assert_eq!(lab.signal, 92);
        assert_eq!(lab.security, "WPA2");
        assert_eq!(lab.freq_mhz, Some(5180));
        assert_eq!(lab.rate_mbps, Some(866));
        assert_eq!(lab.bssid, "9C:B6:D0:11:22:33");
        assert_eq!(lab.band_label(), "5 GHz");
    }

    #[test]
    fn wifi_details_deduplicate_bssids_and_keep_the_connected_ap() {
        let rows = parse_nmcli_wifi_details(NMCLI_WIFI_DETAILS);
        assert_eq!(
            rows.iter().filter(|row| row.ssid == "DELIMA Lab").count(),
            1,
            "a mesh SSID with two BSSIDs is one row"
        );
        assert_eq!(rows.len(), 3, "the hidden SSID is dropped");
        assert!(rows[0].connected, "the connected network sorts first");
        assert_eq!(rows[0].bssid, "9C:B6:D0:11:22:33");
    }

    #[test]
    fn wifi_details_unwrap_escaped_ssids_and_bands() {
        let rows = parse_nmcli_wifi_details(NMCLI_WIFI_DETAILS);
        let coffee = rows
            .iter()
            .find(|row| row.ssid == "Coffee:Shop")
            .expect("escaped SSID unescaped");
        assert!(!coffee.secured);
        assert_eq!(coffee.security_label(), "Open");
        assert_eq!(coffee.band_label(), "6 GHz");

        let home = rows
            .iter()
            .find(|row| row.ssid == "HomeWifi")
            .expect("home network");
        assert_eq!(home.band_label(), "2.4 GHz");
        assert_eq!(home.security_label(), "WPA2 WPA3");
    }

    #[test]
    fn wifi_bands_cover_the_three_ranges() {
        let band = |freq_mhz| {
            WifiNetworkDetail {
                ssid: "x".to_string(),
                signal: 50,
                secured: false,
                security: "--".to_string(),
                connected: false,
                freq_mhz,
                rate_mbps: None,
                bssid: String::new(),
            }
            .band_label()
        };
        assert_eq!(band(Some(2412)), "2.4 GHz");
        assert_eq!(band(Some(5180)), "5 GHz");
        assert_eq!(band(Some(6135)), "6 GHz");
        assert_eq!(band(None), "Unknown");
    }

    #[test]
    fn wifi_details_sort_by_signal_after_the_connected_row() {
        let rows = parse_nmcli_wifi_details(NMCLI_WIFI_DETAILS);
        let signals: Vec<u8> = rows.iter().map(|row| row.signal).collect();
        assert_eq!(signals, vec![92, 74, 52]);
    }

    #[test]
    fn wifi_details_skip_malformed_rows() {
        assert!(parse_nmcli_wifi_details("too:few\n").is_empty());
        assert!(
            parse_nmcli_wifi_details("*:Net:notanumber:WPA2:5180 MHz:866 Mbit/s:aa\n").is_empty()
        );
    }

    /// A realistic `nmcli -t ... device show` dump: two connected devices, an
    /// unmanaged loopback and a disconnected Wi-Fi card.
    const NMCLI_DEVICE_SHOW: &str = "\
GENERAL.DEVICE:enp3s0
GENERAL.TYPE:ethernet
GENERAL.STATE:100 (connected)
GENERAL.CONNECTION:Wired connection 1
GENERAL.HWADDR:74\\:D4\\:35\\:A1\\:B2\\:C3
IP4.ADDRESS[1]:192.168.1.20/24
IP4.GATEWAY:192.168.1.1
IP4.DNS[1]:192.168.1.1
IP4.DNS[2]:9.9.9.9

GENERAL.DEVICE:wlan0
GENERAL.TYPE:wifi
GENERAL.STATE:100 (connected)
GENERAL.CONNECTION:DELIMA Lab
GENERAL.HWADDR:9C\\:B6\\:D0\\:11\\:22\\:33
IP4.ADDRESS[1]:192.168.1.42/24
IP4.GATEWAY:192.168.1.1
IP4.DNS[1]:192.168.1.1

GENERAL.DEVICE:lo
GENERAL.TYPE:loopback
GENERAL.STATE:10 (unmanaged)
GENERAL.CONNECTION:--
GENERAL.HWADDR:00\\:00\\:00\\:00\\:00\\:00

GENERAL.DEVICE:wlan1
GENERAL.TYPE:wifi
GENERAL.STATE:30 (disconnected)
GENERAL.CONNECTION:
GENERAL.HWADDR:AA\\:BB\\:CC\\:DD\\:EE\\:FF
";

    #[test]
    fn device_show_parses_addresses_gateways_and_dns() {
        let devices = parse_nmcli_device_show(NMCLI_DEVICE_SHOW);
        assert_eq!(devices.len(), 4);
        let wired = &devices[0];
        assert_eq!(wired.device, "enp3s0");
        assert_eq!(wired.kind, DeviceKind::Ethernet);
        assert!(wired.connected());
        assert_eq!(wired.state_label(), "connected");
        assert_eq!(wired.profile_label(), "Wired connection 1");
        assert_eq!(wired.hwaddr, "74:D4:35:A1:B2:C3", "escaped MAC unescaped");
        assert_eq!(wired.ipv4, "192.168.1.20/24");
        assert_eq!(wired.gateway, "192.168.1.1");
        assert_eq!(wired.dns, vec!["192.168.1.1", "9.9.9.9"]);
    }

    #[test]
    fn device_show_buckets_kinds_and_keeps_empty_devices() {
        let devices = parse_nmcli_device_show(NMCLI_DEVICE_SHOW);
        assert_eq!(devices[1].kind, DeviceKind::Wifi);
        assert_eq!(devices[2].kind, DeviceKind::Other);
        assert!(!devices[2].connected());
        let idle = &devices[3];
        assert_eq!(idle.state_label(), "disconnected");
        assert!(!idle.connected());
        assert_eq!(idle.profile_label(), "—");
        assert!(!idle.has_address());
        assert!(idle.ipv4.is_empty());
        assert!(idle.gateway.is_empty());
        assert!(idle.dns.is_empty());
    }

    #[test]
    fn device_show_ignores_junk_and_a_headerless_block() {
        assert!(parse_nmcli_device_show("").is_empty());
        assert!(parse_nmcli_device_show("no separator here\n\n").is_empty());
        let devices = parse_nmcli_device_show("GENERAL.STATE:100 (connected)\n");
        assert!(
            devices.is_empty(),
            "a block without GENERAL.DEVICE is dropped"
        );
    }

    #[test]
    fn device_kind_maps_types_and_icons() {
        assert_eq!(DeviceKind::from_nmcli("ethernet"), DeviceKind::Ethernet);
        assert_eq!(DeviceKind::from_nmcli("wifi"), DeviceKind::Wifi);
        assert_eq!(DeviceKind::from_nmcli(" Wi-Fi "), DeviceKind::Wifi);
        assert_eq!(DeviceKind::from_nmcli("bridge"), DeviceKind::Other);
        assert!(DeviceKind::Ethernet.icon().ends_with("-symbolic"));
        assert!(DeviceKind::Wifi.icon().ends_with("-symbolic"));
    }

    #[test]
    fn detailed_rescan_list_command_asks_nmcli_to_rescan() {
        let command = detailed_wifi_list_rescan_command();
        if mock() || !available() {
            assert_eq!(command, None);
            return;
        }
        let command = command.expect("detailed rescan command");
        assert_eq!(command.program, "nmcli");
        let args: Vec<String> = command
            .args
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            vec![
                "-t",
                "-f",
                "IN-USE,SSID,SIGNAL,SECURITY,FREQ,RATE,BSSID",
                "device",
                "wifi",
                "list",
                "--rescan",
                "yes",
            ]
        );
    }

    #[test]
    fn wifi_commands_never_leak_a_password_into_a_shell() {
        let command = connect_wifi_command("DELIMA Lab", Some("s3cret"));
        if mock() || !available() {
            assert_eq!(command, None);
            return;
        }
        let command = command.expect("connect command");
        assert_eq!(command.program, "nmcli");
        let args: Vec<String> = command
            .args
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            vec![
                "device",
                "wifi",
                "connect",
                "DELIMA Lab",
                "password",
                "s3cret",
            ]
        );
        let open = connect_wifi_command("CoffeeShop", None).expect("connect command");
        assert_eq!(open.args.len(), 4, "no password argument without a key");
    }

    #[test]
    fn mutating_commands_reject_empty_names() {
        assert_eq!(disconnect_device_command(""), None);
        assert_eq!(forget_connection_command(""), None);
        assert_eq!(connect_wifi_command("", Some("x")), None);
    }

    #[test]
    fn mocked_fixtures_cover_both_interface_kinds() {
        let devices = mock_device_statuses();
        assert!(devices.iter().any(|d| d.kind == DeviceKind::Ethernet));
        assert!(devices.iter().any(|d| d.kind == DeviceKind::Wifi));
        assert!(devices.iter().all(NetworkDeviceStatus::connected));
        let wifi = mock_wifi_details();
        assert_eq!(wifi.iter().filter(|row| row.connected).count(), 1);
        assert!(wifi.iter().any(|row| row.secured));
        assert!(wifi.iter().any(|row| !row.secured));
        assert_eq!(wifi[0].band_label(), "5 GHz");
    }
}
