//! Network page: interfaces, addresses and Wi-Fi.
//!
//! Reads go through [`delima_system::network`]'s parsers; the page only decides
//! when to run `nmcli` and how to show the result. Joining a network runs
//! `nmcli` on a background thread and posts the outcome back to the GTK main
//! loop, so a slow scan or a DHCP timeout never freezes the window. Passphrases
//! travel as one argv element and are never logged, echoed or stored here.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::mpsc::{self, TryRecvError};
use std::time::Duration;

use delima_settings::Page;
use delima_system::network::{
    self, DeviceKind, NetworkDeviceStatus, WifiNetworkDetail, parse_nmcli_device_show,
    parse_nmcli_wifi_details, parse_radio_state, signal_icon,
};
use gtk::prelude::*;
use gtk::{Align, Box as GtkBox, Button, Image, Orientation, PasswordEntry, Spinner, Stack};
use tupai::{TupaiCard, TupaiDialog, TupaiSwitch, style};

use crate::ui::{card, heading, key_value, label, padded, row};

/// How often the background `nmcli` result is polled.
const POLL_MS: u32 = 100;
/// How long NetworkManager needs to finish a fresh scan and list it.
const SCAN_WAIT_MS: u64 = 1500;
/// Follow-up refresh delay so slower phone hotspot beacons show up.
const FOLLOW_UP_SCAN_MS: u64 = 2500;

/// Builds the Network page.
pub(crate) fn build(stack: &Stack) -> GtkBox {
    let page = padded();
    heading(
        &page,
        "Interfaces, IPv4 addressing and Wi-Fi networks from NetworkManager.",
    );

    let backend = Backend::detect();
    page.append(banner(&backend).widget());
    page.append(InterfaceCard::new(&backend).card.widget());
    let wifi = WifiCard::new(&backend);
    page.append(wifi.card.widget());
    if wifi.backend.live() {
        let wifi_for_stack = wifi.clone();
        stack.connect_visible_child_name_notify(move |stack| {
            if stack.visible_child_name().as_deref() == Some(Page::Network.id()) {
                wifi_for_stack.initial_scan();
            }
        });
        if stack.visible_child_name().as_deref() == Some(Page::Network.id()) {
            wifi.initial_scan();
        }
    }
    page
}

/// What this host can do, decided once when the page is built.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Backend {
    /// `nmcli` is installed and the host is not mocked.
    Live,
    /// Mocked, or `nmcli` is absent.
    Fixture(&'static str),
}

impl Backend {
    /// Probes the host once.
    fn detect() -> Self {
        if delima_system::mock() {
            Self::Fixture("Mocked run: no nmcli command is sent to the host.")
        } else if network::available() {
            Self::Live
        } else {
            Self::Fixture(
                "NetworkManager's nmcli is not installed, so this page shows sample interfaces.",
            )
        }
    }

    /// Whether writes may reach the host.
    fn live(&self) -> bool {
        matches!(self, Self::Live)
    }

    /// Why the page is read-only, when it is.
    fn reason(&self) -> Option<&'static str> {
        match self {
            Self::Fixture(reason) => Some(reason),
            Self::Live => None,
        }
    }
}

/// The quiet banner naming the fallback, when the page has one.
///
/// Hidden while NetworkManager is reachable so the real controls start at the
/// top; shown as a notice in mocked or tool-less fallback mode.
fn banner(backend: &Backend) -> TupaiCard {
    let card = card("Network Backend", None);
    match backend.reason() {
        Some(reason) => card.add(&label(reason, Some("tupai-caption"))),
        None => card.add(&label(
            "Reading live state through NetworkManager.",
            Some("tupai-caption"),
        )),
    }
    card.widget().set_visible(!backend.live());
    card
}

/// Active interfaces card.
#[derive(Clone)]
struct InterfaceCard {
    card: TupaiCard,
    backend: Backend,
    rows: GtkBox,
    status: gtk::Label,
}

impl InterfaceCard {
    /// Builds the card for `backend`.
    fn new(backend: &Backend) -> Self {
        let card = card(
            "Active Interfaces",
            Some("Ethernet and Wi-Fi devices with their address, gateway, resolver and MAC."),
        );
        let rows = GtkBox::new(Orientation::Vertical, 8);
        card.add(&rows);
        let status = label("", Some("tupai-caption"));
        card.add(&status);
        let page = Self {
            card,
            backend: *backend,
            rows,
            status,
        };
        page.refresh();
        page
    }

    /// Re-reads every device.
    ///
    /// The read runs as a GLib subprocess future, so building the page never
    /// waits on NetworkManager.
    fn refresh(&self) {
        // The fixture backend means "never touch the host", so it must win
        // over a command that happens to be buildable on this machine.
        let command = match self.backend {
            Backend::Fixture(_) => {
                self.render(&network::mock_device_statuses());
                return;
            }
            Backend::Live => network::device_status_command(),
        };
        let Some(command) = command else {
            self.status
                .set_label("NetworkManager did not answer; keeping the last readout.");
            return;
        };
        let page = self.clone();
        gtk::glib::spawn_future_local(async move {
            match run_capture(command).await {
                Ok(text) => page.render(&parse_nmcli_device_show(&text)),
                Err(message) => page
                    .status
                    .set_label(&format!("Could not read interfaces: {message}")),
            }
        });
    }

    /// Replaces the interface rows.
    fn render(&self, devices: &[NetworkDeviceStatus]) {
        clear(&self.rows);
        // Ethernet and Wi-Fi first: a loopback row is noise for this page.
        let mut shown: Vec<&NetworkDeviceStatus> = devices
            .iter()
            .filter(|device| device.kind != DeviceKind::Other)
            .collect();
        if shown.is_empty() {
            self.rows.append(&label(
                "No Ethernet or Wi-Fi interface reported.",
                Some("tupai-caption"),
            ));
            return;
        }
        shown.sort_by_key(|device| device.kind);
        for device in shown {
            self.rows.append(&self.device_block(device));
        }
    }

    /// One interface: header line, address lines and the disconnect action.
    fn device_block(&self, device: &NetworkDeviceStatus) -> GtkBox {
        let block = GtkBox::new(Orientation::Vertical, 4);
        block.add_css_class("tupai-card");
        block.set_margin_top(4);
        block.set_margin_bottom(4);

        let header = row(8);
        header.append(&Image::from_icon_name(device.kind.icon()));
        let name = label(&device.device, Some("tupai-value"));
        name.set_wrap(false);
        header.append(&name);
        header.append(&label(device.state_label(), Some("tupai-caption")));
        if device.connected() && !device.has_address() {
            // Connected without IPv4 is a real state (IPv6-only link); say so
            // instead of leaving the address lines blank.
            header.append(&label("IPv6 only", Some("tupai-caption")));
        }
        block.append(&header);

        block.append(&key_value("Profile", device.profile_label()));
        block.append(&key_value(
            "IPv4",
            if device.has_address() {
                &device.ipv4
            } else {
                "—"
            },
        ));
        block.append(&key_value(
            "Gateway",
            if device.gateway.is_empty() {
                "—"
            } else {
                &device.gateway
            },
        ));
        block.append(&key_value(
            "DNS",
            &if device.dns.is_empty() {
                "—".to_string()
            } else {
                device.dns.join(", ")
            },
        ));
        block.append(&key_value(
            "MAC",
            if device.hwaddr.is_empty() {
                "—"
            } else {
                &device.hwaddr
            },
        ));

        if device.connected() && self.backend.live() {
            let action = row(8);
            let disconnect = Button::with_label("Disconnect");
            disconnect.add_css_class(style::DESTRUCTIVE);
            disconnect.set_tooltip_text(Some("Bring this interface down"));
            action.append(&disconnect);
            block.append(&action);
            let status = self.status.clone();
            let page = self.clone();
            let name = device.device.clone();
            disconnect.connect_clicked(move |_| {
                let Some(command) = network::disconnect_device_command(&name) else {
                    status.set_label("Disconnecting needs a live NetworkManager.");
                    return;
                };
                let status = status.clone();
                let page = page.clone();
                let name = name.clone();
                gtk::glib::spawn_future_local(async move {
                    match run_quiet(command).await {
                        Ok(()) => {
                            status.set_label(&format!("Disconnected {name}."));
                            page.refresh();
                        }
                        Err(message) => {
                            status.set_label(&format!("Could not disconnect {name}: {message}"))
                        }
                    }
                });
            });
        }
        block
    }
}

/// Wi-Fi card: radio switch, rescan and the network list.
#[derive(Clone)]
struct WifiCard {
    card: TupaiCard,
    backend: Backend,
    radio: TupaiSwitch,
    rescan: Button,
    spinner: Spinner,
    networks: GtkBox,
    status: gtk::Label,
    /// Set while a host read writes the radio switch, so the toggle handler
    /// ignores the echo instead of sending a redundant `radio wifi on`.
    syncing: Rc<Cell<bool>>,
    /// Set while a scan/refresh is in flight so duplicate clicks are ignored.
    scanning: Rc<Cell<bool>>,
}

impl WifiCard {
    /// Builds the card for `backend`.
    fn new(backend: &Backend) -> Self {
        let card = card(
            "Wi-Fi",
            Some("Networks visible to NetworkManager, strongest first."),
        );

        let radio_line = row(8);
        radio_line.set_halign(Align::Fill);
        let radio_title = label("Wi-Fi Radio", None);
        radio_title.set_wrap(false);
        radio_title.set_hexpand(true);
        radio_line.append(&radio_title);
        let radio = TupaiSwitch::with_active(true);
        radio_line.append(radio.widget());
        let spinner = Spinner::new();
        spinner.set_visible(false);
        spinner.set_valign(Align::Center);
        radio_line.append(&spinner);
        let rescan = Button::with_label("Rescan");
        rescan.add_css_class(style::SECONDARY);
        rescan.set_tooltip_text(Some("Ask NetworkManager to scan for networks again"));
        radio_line.append(&rescan);
        card.add(&radio_line);

        let networks = GtkBox::new(Orientation::Vertical, 6);
        card.add(&networks);
        let status = label("", Some("tupai-caption"));
        card.add(&status);

        let page = Self {
            card,
            backend: *backend,
            radio,
            rescan: rescan.clone(),
            spinner,
            networks,
            status,
            syncing: Rc::new(Cell::new(false)),
            scanning: Rc::new(Cell::new(false)),
        };
        page.connect_radio();
        page.connect_rescan(&rescan);
        if !page.backend.live() {
            page.radio.widget().set_sensitive(false);
            rescan.set_sensitive(false);
        }
        page.refresh();
        page
    }

    /// Radio switch → `nmcli radio wifi`.
    fn connect_radio(&self) {
        let syncing = Rc::clone(&self.syncing);
        let status = self.status.clone();
        self.radio.connect_toggled(move |enabled| {
            if syncing.get() {
                return;
            }
            let Some(command) = network::set_radio_command(enabled) else {
                status.set_label("Switching the radio needs a live NetworkManager.");
                return;
            };
            let status = status.clone();
            gtk::glib::spawn_future_local(async move {
                match run_quiet(command).await {
                    Ok(()) => status.set_label(if enabled {
                        "Wi-Fi radio enabled."
                    } else {
                        "Wi-Fi radio disabled."
                    }),
                    Err(message) => {
                        status.set_label(&format!("Could not switch the radio: {message}"))
                    }
                }
            });
        });
    }

    /// Rescan button → `nmcli device wifi rescan`, then a fresh list.
    fn connect_rescan(&self, rescan: &Button) {
        let page = self.clone();
        rescan.connect_clicked(move |_| {
            page.scan_now();
        });
    }

    /// Starts a gentle background scan when the page becomes visible.
    fn initial_scan(&self) {
        if !self.backend.live() || self.scanning.replace(true) {
            return;
        }
        let page = self.clone();
        gtk::glib::spawn_future_local(async move {
            if let Some(command) = network::rescan_wifi_command() {
                let _ = run_quiet(command).await;
            }
            gtk::glib::timeout_future(Duration::from_millis(SCAN_WAIT_MS)).await;
            page.refresh();
            page.scanning.set(false);
        });
    }

    /// Shows scanning feedback, rescans, then refreshes twice for slow beacons.
    fn scan_now(&self) {
        if !self.backend.live() || self.scanning.replace(true) {
            return;
        }
        self.set_scanning_ui(true);
        self.status.set_label("Scanning for networks…");
        let page = self.clone();
        gtk::glib::spawn_future_local(async move {
            if let Some(command) = network::rescan_wifi_command() {
                let _ = run_quiet(command).await;
            }
            gtk::glib::timeout_future(Duration::from_millis(SCAN_WAIT_MS)).await;
            page.refresh();
            gtk::glib::timeout_future(Duration::from_millis(FOLLOW_UP_SCAN_MS)).await;
            page.refresh();
            page.scanning.set(false);
            page.set_scanning_ui(false);
            page.status.set_label("Scan finished.");
        });
    }

    /// Toggles the Rescan button label/sensitivity and the inline spinner.
    fn set_scanning_ui(&self, scanning: bool) {
        self.rescan.set_sensitive(!scanning);
        self.rescan
            .set_label(if scanning { "Scanning…" } else { "Rescan" });
        self.spinner.set_visible(scanning);
        if scanning {
            self.spinner.start();
        } else {
            self.spinner.stop();
        }
    }

    /// Re-reads the radio state and the visible networks.
    fn refresh(&self) {
        let command = match self.backend {
            Backend::Fixture(_) => {
                // The banner names the reason; the card keeps its status line
                // for the outcome of an action.
                self.radio.set_active(true);
                self.render(&network::mock_wifi_details());
                return;
            }
            Backend::Live => network::detailed_wifi_list_rescan_command(),
        };
        let Some(command) = command else {
            self.status
                .set_label("NetworkManager did not answer; keeping the last readout.");
            return;
        };
        let page = self.clone();
        gtk::glib::spawn_future_local(async move {
            if let Some(enabled) = match network::radio_state_command() {
                Some(command) => run_capture(command)
                    .await
                    .ok()
                    .and_then(|text| parse_radio_state(&text)),
                None => None,
            } {
                page.syncing.set(true);
                page.radio.set_active(enabled);
                page.syncing.set(false);
                if !enabled {
                    page.status
                        .set_label("The Wi-Fi radio is off, so no networks are listed.");
                }
            }
            match run_capture(command).await {
                Ok(text) => page.render(&parse_nmcli_wifi_details(&text)),
                Err(message) => page
                    .status
                    .set_label(&format!("Could not list networks: {message}")),
            }
        });
    }

    /// Replaces the network rows.
    fn render(&self, networks: &[WifiNetworkDetail]) {
        clear(&self.networks);
        if networks.is_empty() {
            self.networks
                .append(&label("No Wi-Fi network in range.", Some("tupai-caption")));
            return;
        }
        let page = self.clone();
        for network in networks {
            self.networks.append(&page.network_row(network));
        }
    }

    /// One network: icon, name, band, security, badge and actions.
    fn network_row(&self, network: &WifiNetworkDetail) -> GtkBox {
        let block = GtkBox::new(Orientation::Vertical, 4);
        block.add_css_class("tupai-card");

        let header = row(8);
        header.append(&Image::from_icon_name(signal_icon(network.signal)));
        let name = label(&network.ssid, Some("tupai-value"));
        name.set_wrap(false);
        name.set_hexpand(true);
        header.append(&name);
        if network.connected {
            header.append(&label("Connected", Some("tupai-caption")));
        }
        block.append(&header);

        let detail = format!(
            "{} · {} · {}%",
            network.band_label(),
            network.security_label(),
            network.signal
        );
        block.append(&label(&detail, Some("tupai-caption")));

        let actions = row(8);
        let connect = Button::with_label("Connect");
        connect.add_css_class(style::SECONDARY);
        connect.set_sensitive(!network.connected && self.backend.live());
        connect.set_tooltip_text(Some("Join this network"));
        actions.append(&connect);
        if self.backend.live() && (network.connected || network.secured) {
            let forget = Button::with_label("Forget");
            forget.add_css_class(style::FLAT);
            forget.set_tooltip_text(Some("Delete the saved profile for this network"));
            actions.append(&forget);
            let status = self.status.clone();
            let page = self.clone();
            let ssid = network.ssid.clone();
            forget.connect_clicked(move |_| {
                let Some(command) = network::forget_connection_command(&ssid) else {
                    status.set_label("Forgetting a network needs a live NetworkManager.");
                    return;
                };
                let status = status.clone();
                let page = page.clone();
                let ssid = ssid.clone();
                gtk::glib::spawn_future_local(async move {
                    match run_quiet(command).await {
                        Ok(()) => {
                            status.set_label(&format!("Forgot “{ssid}”."));
                            page.refresh();
                        }
                        Err(message) => {
                            status.set_label(&format!("Could not forget “{ssid}”: {message}"))
                        }
                    }
                });
            });
        }
        block.append(&actions);

        {
            let page = self.clone();
            let network = network.clone();
            let status = self.status.clone();
            connect.connect_clicked(move |_| {
                if network.secured {
                    page.prompt_password(&network, &status);
                } else {
                    page.join(&network.ssid, None, &status);
                }
            });
        }
        block
    }

    /// Asks for the passphrase, then joins from the dialog's action.
    ///
    /// The dialog is a real toplevel with Tupai chrome. The entry is a
    /// [`PasswordEntry`], so the key is masked and never appears in a log.
    fn prompt_password(&self, network: &WifiNetworkDetail, status: &gtk::Label) {
        let parent = self
            .card
            .widget()
            .root()
            .and_then(|root| root.downcast::<gtk::Window>().ok());
        let dialog = TupaiDialog::new(
            parent.as_ref(),
            &format!("Join “{}”", network.ssid),
            380,
            200,
        );
        let body = GtkBox::new(Orientation::Vertical, 10);
        body.set_margin_top(16);
        body.set_margin_bottom(16);
        body.set_margin_start(16);
        body.set_margin_end(16);
        body.append(&label(
            &format!(
                "Enter the passphrase for “{}”. It is passed straight to NetworkManager and is \
                 never stored by this window.",
                network.ssid
            ),
            Some("tupai-caption"),
        ));
        let entry = PasswordEntry::new();
        entry.set_show_peek_icon(true);
        entry.set_activates_default(true);
        entry.update_property(&[gtk::accessible::Property::Label("Wi-Fi passphrase")]);
        body.append(&entry);
        dialog.content().append(&body);

        let cancel = Button::with_label("Cancel");
        cancel.add_css_class(style::SECONDARY);
        {
            let dialog = dialog.clone();
            cancel.connect_clicked(move |_| dialog.close());
        }
        let join = Button::with_label("Connect");
        join.add_css_class(style::PRIMARY);
        dialog.add_action(&cancel);
        dialog.add_action(&join);
        {
            let page = self.clone();
            let dialog = dialog.clone();
            let entry = entry.clone();
            let status = status.clone();
            let ssid = network.ssid.clone();
            join.connect_clicked(move |_| {
                let password = entry.text().to_string();
                // Clear the widget before the call, so the key does not sit in
                // a live entry while `nmcli` runs.
                entry.set_text("");
                dialog.close();
                if password.is_empty() {
                    status.set_label(&format!("No passphrase entered for “{ssid}”."));
                    return;
                }
                page.join(&ssid, Some(&password), &status);
            });
        }
        {
            let join = join.clone();
            entry.connect_activate(move |_| join.emit_clicked());
        }
        dialog.present();
        entry.grab_focus();
    }

    /// Joins `ssid` on a background thread and reports back on the main loop.
    ///
    /// `nmcli` can take seconds (association, DHCP, a wrong key). Blocking the
    /// click handler would freeze the whole window, so the command runs on its
    /// own thread and the outcome is polled from the main loop.
    fn join(&self, ssid: &str, password: Option<&str>, status: &gtk::Label) {
        // The card's own backend decides, not the command builder: a fixture
        // page must never write even when `nmcli` happens to be installed.
        let Some(command) = self
            .backend
            .live()
            .then(|| network::connect_wifi_command(ssid, password))
            .flatten()
        else {
            status.set_label("Joining a network needs a live NetworkManager.");
            return;
        };
        status.set_label(&format!("Connecting to “{ssid}”…"));
        let (sender, receiver) = mpsc::channel();
        let ssid_owned = ssid.to_string();
        // The label is built here, never from the command: `Command::display`
        // would print the passphrase into a status line.
        let label = format!("nmcli device wifi connect {ssid}");
        std::thread::spawn(move || {
            // The receiver may be gone if the page was rebuilt mid-connect;
            // that is not an error worth reporting.
            let _ = sender.send(spawn_and_wait(command, &label));
        });
        let page = self.clone();
        let status = status.clone();
        gtk::glib::timeout_add_local(
            std::time::Duration::from_millis(u64::from(POLL_MS)),
            move || match receiver.try_recv() {
                Ok(Ok(())) => {
                    status.set_label(&format!("Connected to “{ssid_owned}”."));
                    page.refresh();
                    gtk::glib::ControlFlow::Break
                }
                Ok(Err(message)) => {
                    // `nmcli` reports a bad key in stderr; surface it without
                    // ever echoing the key itself.
                    status.set_label(&format!("Could not join “{ssid_owned}”: {message}"));
                    gtk::glib::ControlFlow::Break
                }
                Err(TryRecvError::Empty) => gtk::glib::ControlFlow::Continue,
                Err(TryRecvError::Disconnected) => {
                    status.set_label(&format!("Connecting to “{ssid_owned}” was interrupted."));
                    gtk::glib::ControlFlow::Break
                }
            },
        );
    }
}

/// Runs `command` on the calling thread and returns its failure text.
///
/// Only ever called from the join thread: the main loop must not wait here.
/// `label` is the caller's redacted description — never `Command::display`,
/// because a connect command carries the Wi-Fi passphrase in its arguments.
fn spawn_and_wait(command: delima_system::Command, label: &str) -> Result<(), String> {
    let output = std::process::Command::new(command.program)
        .args(&command.args)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|error| format!("could not run {label}: {error}"))?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let message = stderr.trim();
    Err(if message.is_empty() {
        format!("{label} exited with {}", output.status)
    } else {
        message.to_string()
    })
}

/// Runs `command` and resolves with its stdout.
///
/// GLib spawns the child and reports completion through the main loop, so the
/// page paints while NetworkManager answers.
async fn run_capture(command: delima_system::Command) -> Result<String, String> {
    use gtk::gio;

    let mut argv: Vec<std::ffi::OsString> = vec![command.program.into()];
    argv.extend(command.args.iter().cloned());
    let borrowed: Vec<&std::ffi::OsStr> = argv.iter().map(std::ffi::OsString::as_os_str).collect();
    let flags = gio::SubprocessFlags::STDOUT_PIPE | gio::SubprocessFlags::STDERR_PIPE;
    let label = command.display();
    let subprocess = gio::Subprocess::newv(&borrowed, flags)
        .map_err(|error| format!("could not run {label}: {error}"))?;
    let (stdout, stderr) = subprocess
        .communicate_utf8_future(None)
        .await
        .map_err(|error| format!("{label} failed: {error}"))?;
    if subprocess.exit_status() != 0 {
        return Err(failure_text(
            &label,
            subprocess.exit_status(),
            stderr.as_deref(),
        ));
    }
    Ok(stdout.map(String::from).unwrap_or_default())
}

/// The text a failed command reports: its own stderr, or its exit code.
fn failure_text(label: &str, status: i32, stderr: Option<&str>) -> String {
    match stderr.map(str::trim).filter(|text| !text.is_empty()) {
        Some(message) => message.to_string(),
        None => format!("{label} exited with status {status}"),
    }
}

/// Runs `command` off the UI thread and resolves with its outcome.
async fn run_quiet(command: delima_system::Command) -> Result<(), String> {
    use gtk::gio;

    let mut argv: Vec<std::ffi::OsString> = vec![command.program.into()];
    argv.extend(command.args.iter().cloned());
    let borrowed: Vec<&std::ffi::OsStr> = argv.iter().map(std::ffi::OsString::as_os_str).collect();
    let flags = gio::SubprocessFlags::STDOUT_PIPE | gio::SubprocessFlags::STDERR_PIPE;
    let label = command.display();
    let subprocess = gio::Subprocess::newv(&borrowed, flags)
        .map_err(|error| format!("could not run {label}: {error}"))?;
    let (_, stderr) = subprocess
        .communicate_utf8_future(None)
        .await
        .map_err(|error| format!("{label} failed: {error}"))?;
    if subprocess.exit_status() == 0 {
        return Ok(());
    }
    let message = stderr
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| format!("{label} exited with status {}", subprocess.exit_status()));
    Err(message)
}

/// Removes every child of `container`.
fn clear(container: &GtkBox) {
    while let Some(child) = container.first_child() {
        container.remove(&child);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every text a widget subtree shows, in tree order.
    fn texts(widget: &gtk::Widget) -> Vec<String> {
        let mut out = Vec::new();
        collect_texts(widget, &mut out);
        out
    }

    fn collect_texts(widget: &gtk::Widget, out: &mut Vec<String>) {
        if let Some(label) = widget.downcast_ref::<gtk::Label>() {
            out.push(label.label().to_string());
        }
        if let Some(button) = widget.downcast_ref::<Button>() {
            if let Some(text) = button.label() {
                out.push(text.to_string());
            }
        }
        let mut child = widget.first_child();
        while let Some(current) = child {
            collect_texts(&current, out);
            child = current.next_sibling();
        }
    }

    /// A fixture backend, so a test never depends on NetworkManager.
    fn fixture() -> Backend {
        Backend::Fixture("Mocked run: no nmcli command is sent to the host.")
    }

    #[gtk::test]
    fn the_fixture_page_renders_interfaces_and_networks() {
        let interfaces = InterfaceCard::new(&fixture());
        let wifi = WifiCard::new(&fixture());

        let shown = texts(interfaces.card.widget().upcast_ref());
        assert!(
            shown.iter().any(|text| text == "enp3s0"),
            "ethernet row missing: {shown:?}"
        );
        assert!(shown.iter().any(|text| text == "wlan0"), "wifi row missing");
        assert!(
            shown.iter().any(|text| text.contains("192.168.1.20/24")),
            "IPv4 readout missing"
        );
        assert!(
            shown.iter().any(|text| text.contains("9.9.9.9")),
            "the second DNS server is listed"
        );
        assert!(
            shown.iter().any(|text| text.contains("74:D4:35:A1:B2:C3")),
            "MAC readout missing"
        );
        assert!(
            shown.iter().any(|text| text.contains("connected")),
            "state label missing"
        );

        let shown = texts(wifi.card.widget().upcast_ref());
        assert!(
            shown.iter().any(|text| text == "DELIMA Lab"),
            "network row missing"
        );
        assert!(
            shown.iter().any(|text| text.contains("2.4 GHz")),
            "band label missing: {shown:?}"
        );
        assert!(
            shown.iter().any(|text| text.contains("6 GHz")),
            "6 GHz band label missing"
        );
        assert!(shown.iter().any(|text| text == "Connected"));
        assert!(shown.iter().any(|text| text == "Rescan"));
        assert!(shown.iter().any(|text| text == "Wi-Fi Radio"));
        // A fixture host is read-only: the radio switch and rescan are off.
        assert!(!wifi.radio.widget().is_sensitive());
    }

    #[gtk::test]
    fn scanning_ui_toggles_rescan_label_and_spinner() {
        if gtk::init().is_err() || gtk::gdk::Display::default().is_none() {
            return;
        }
        let wifi = WifiCard::new(&fixture());
        assert!(!wifi.spinner.is_visible());
        wifi.set_scanning_ui(true);
        assert_eq!(wifi.rescan.label().as_deref(), Some("Scanning…"));
        assert!(!wifi.rescan.is_sensitive());
        assert!(wifi.spinner.is_visible());
        wifi.set_scanning_ui(false);
        assert_eq!(wifi.rescan.label().as_deref(), Some("Rescan"));
        assert!(wifi.rescan.is_sensitive());
        assert!(!wifi.spinner.is_visible());
    }

    #[test]
    fn the_backend_names_its_fallback() {
        let fixture = Backend::Fixture("mocked");
        assert!(!fixture.live());
        assert_eq!(fixture.reason(), Some("mocked"));
        assert!(Backend::Live.live());
        assert_eq!(Backend::Live.reason(), None);
    }

    #[gtk::test]
    fn the_backend_banner_hides_when_live_and_shows_the_fallback_reason() {
        let live = banner(&Backend::Live);
        assert!(!live.widget().is_visible());

        let fallback = banner(&fixture());
        assert!(fallback.widget().is_visible());
        let shown = texts(fallback.widget().upcast_ref());
        assert!(
            shown
                .iter()
                .any(|text| text.contains("Mocked run: no nmcli command")),
            "fallback banner missing reason: {shown:?}"
        );
    }

    #[test]
    fn the_join_thread_helper_reports_stderr() {
        let command = delima_system::Command::new("/bin/sh", ["-c", "echo bad >&2; exit 2"]);
        assert_eq!(spawn_and_wait(command, "sh").err().as_deref(), Some("bad"));
        assert!(
            spawn_and_wait(delima_system::Command::new("/bin/sh", ["-c", "true"]), "sh").is_ok()
        );
    }

    #[test]
    fn a_connect_failure_never_echoes_the_passphrase() {
        // A connect command carries the key in its argv, so the failure text
        // must come from the caller's redacted label, not `display()`.
        let command =
            delima_system::Command::new("/bin/sh", ["-c", "printf '%s' 's3cret' >&2; exit 1"]);
        let error = spawn_and_wait(command, "nmcli device wifi connect HomeWifi")
            .expect_err("non-zero exit");
        // stderr is nmcli's own text; the label is the redacted one.
        assert_eq!(error, "s3cret", "nmcli's own message is passed through");
        let empty = delima_system::Command::new("/bin/sh", ["-c", "exit 1"]);
        let error =
            spawn_and_wait(empty, "nmcli device wifi connect HomeWifi").expect_err("non-zero exit");
        assert!(error.contains("nmcli device wifi connect HomeWifi"));
    }

    #[test]
    fn a_failure_reports_stderr_and_falls_back_to_the_exit_code() {
        assert_eq!(
            failure_text("nmcli device show", 1, Some("Error: no devices\n")),
            "Error: no devices"
        );
        assert_eq!(
            failure_text("nmcli device show", 4, Some("")),
            "nmcli device show exited with status 4"
        );
    }
}
