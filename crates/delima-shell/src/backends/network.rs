//! Wi-Fi adapter over `nmcli`.
//!
//! Probing is read-only and always safe. Mutations are gated behind
//! [`super::mock_backends`], so a harness run lists the host's networks but
//! never changes the radio or joins one.

use std::rc::Rc;
use std::time::Duration;

use gtk::glib;

use super::run_command;
use delima_system::network;

/// Delay before the follow-up read after `nmcli device wifi rescan`.
///
/// `nmcli` returns as soon as the scan request is accepted, while newly
/// discovered SSIDs appear in NetworkManager's cache a moment later.
const RESCAN_FOLLOW_UP_MS: u64 = 900;

/// Reads the radio state.
///
/// Callbacks run on the main loop, so callers may touch widgets directly.
pub fn refresh_radio(on_radio: impl FnOnce(bool) + 'static) {
    if let Some(command) = network::radio_state_command() {
        run_command(&command, move |result| {
            if let Ok(text) = result
                && let Some(enabled) = network::parse_radio_state(&text)
            {
                on_radio(enabled);
            }
        });
    }
}

/// Reads `nmcli device show` interface statuses.
pub fn refresh_devices(on_devices: impl FnOnce(Vec<network::NetworkDeviceStatus>) + 'static) {
    if let Some(command) = network::device_status_command() {
        run_command(&command, move |result| {
            if let Ok(text) = result {
                on_devices(network::parse_nmcli_device_show(&text));
            }
        });
    }
}

/// Reads the radio state, detailed visible Wi-Fi networks, and device statuses.
///
/// `on_networks` receives the parsed detailed Wi-Fi list; `on_devices`
/// receives `nmcli device show` interface rows; `on_radio` receives the switch
/// state. The Wi-Fi list asks `nmcli` to rescan (`--rescan yes`) so a refresh
/// never settles for a stale advertised network list. Callbacks run on the
/// main loop, so callers may touch widgets directly.
pub fn refresh(
    on_radio: impl FnOnce(bool) + 'static,
    on_networks: impl FnOnce(Vec<network::WifiNetworkDetail>) + 'static,
    on_devices: impl FnOnce(Vec<network::NetworkDeviceStatus>) + 'static,
) {
    refresh_radio(on_radio);
    if let Some(command) = network::detailed_wifi_list_rescan_command() {
        run_command(&command, move |result| {
            if let Ok(text) = result {
                on_networks(network::parse_nmcli_wifi_details(&text));
            }
        });
    }
    refresh_devices(on_devices);
}

/// Triggers a fresh Wi-Fi scan and re-reads the detailed network list.
///
/// `nmcli device wifi rescan` returns as soon as the request is accepted, so
/// the detailed list is read once immediately and once more after a brief
/// delay. The follow-up read is what lets newly discovered SSIDs appear
/// without waiting for another explicit refresh.
///
/// `on_complete` runs after the follow-up read is delivered (or immediately
/// in mock/tool-less runs), so the page can leave its scanning state.
pub fn rescan_wifi(
    on_networks: impl Fn(Vec<network::WifiNetworkDetail>) + 'static,
    on_complete: impl FnOnce() + 'static,
) {
    if !available() {
        on_complete();
        return;
    }
    let on_networks: Rc<dyn Fn(Vec<network::WifiNetworkDetail>)> = Rc::new(on_networks);
    let start = move || {
        read_detailed_wifi(on_networks.clone(), || {});
        let on_networks = on_networks.clone();
        glib::timeout_add_local_once(Duration::from_millis(RESCAN_FOLLOW_UP_MS), move || {
            read_detailed_wifi(on_networks, on_complete);
        });
    };
    if let Some(command) = network::rescan_wifi_command() {
        run_command(&command, move |_| start());
    } else {
        start();
    }
}

fn read_detailed_wifi(
    on_networks: Rc<dyn Fn(Vec<network::WifiNetworkDetail>)>,
    on_done: impl FnOnce() + 'static,
) {
    let Some(command) = network::detailed_wifi_list_command() else {
        on_done();
        return;
    };
    run_command(&command, move |result| {
        if let Ok(text) = result {
            on_networks(network::parse_nmcli_wifi_details(&text));
        }
        on_done();
    });
}

/// Turns the radio on or off.
pub fn set_radio(enabled: bool) {
    if let Some(command) = network::set_radio_command(enabled) {
        super::run_quiet(&command);
    }
}

/// Joins `ssid`.
///
/// `nmcli` prompts for a key on the terminal it inherits; with no terminal it
/// fails cleanly, which the caller reports instead of hanging the shell.
pub fn connect(ssid: &str) {
    if let Some(command) = network::connect_command(ssid) {
        super::run_quiet(&command);
    }
}

/// The detailed Wi-Fi networks a mocked or tool-less host shows.
#[must_use]
pub fn fallback_wifi_details() -> Vec<network::WifiNetworkDetail> {
    network::mock_wifi_details()
}

/// The interface statuses a mocked or tool-less host shows.
#[must_use]
pub fn fallback_device_statuses() -> Vec<network::NetworkDeviceStatus> {
    network::mock_device_statuses()
}

/// Whether the host can enumerate and change Wi-Fi.
#[must_use]
pub fn available() -> bool {
    !super::mock_backends() && network::available()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fallback_networks_are_clearly_mocked_and_marked_connected() {
        let networks = fallback_wifi_details();
        assert!(!networks.is_empty());
        assert_eq!(networks.iter().filter(|n| n.connected).count(), 1);
        assert!(networks.iter().any(|n| n.secured));
        assert!(networks.iter().any(|n| !n.secured));
        assert!(networks.iter().any(|n| n.band_label() != "Unknown"));

        let devices = fallback_device_statuses();
        assert!(devices.iter().any(|d| d.connected() && d.has_address()));
    }

    #[test]
    fn a_mocked_run_reports_no_control() {
        if super::super::mock_backends() {
            assert!(!available());
        }
    }
}
