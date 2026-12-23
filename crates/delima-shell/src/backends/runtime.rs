//! Binds the system backends to the shared [`QuickState`].
//!
//! The widgets never call a backend directly. They mutate `QuickState` (which
//! is synchronous and unit-tested) and this runtime mirrors the change onto the
//! host, and folds host reports back into the state. That keeps one path per
//! control no matter which surface moved it: panel scroll, island scroll,
//! Quick Settings slider, tray page, or the settings app.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;
use delima_system::audio::{APP_WRITE_INTERVAL, VolumeWrites};

use crate::backends::{audio, backlight, bluetooth, mpris, network, power, sni};
use crate::quick_state::{MediaState, PowerMode, QuickState, WifiRow};

/// Converts an MPRIS report into the widget state.
fn media_state(media: &delima_system::mpris::MediaInfo) -> MediaState {
    MediaState {
        player: media.player.clone(),
        title: media.title.clone(),
        subtitle: media.subtitle(),
        playing: media.status.playing(),
    }
}

/// Owns the debouncers and MPRIS subscription for one shell process.
pub struct Runtime {
    quick: QuickState,
    /// Last volume written to the host, so a drag writes once per real change.
    volume: Rc<super::LastValue<u8>>,
    /// Last mute state written to the host.
    mute: Rc<super::LastValue<bool>>,
    /// Last power profile applied. Shared because the probe callback adopts
    /// the value the daemon reports.
    profile: Rc<super::LastValue<String>>,
    /// Last Wi-Fi radio state applied.
    radio: Rc<super::LastValue<bool>>,
    /// Brightness writer, absent when the machine has no panel.
    brightness: RefCell<Option<backlight::Controller>>,
    /// MPRIS handle, kept alive for the shell's lifetime.
    media: RefCell<Option<mpris::Runtime>>,
    /// `org.kde.StatusNotifierWatcher` service, when this shell serves SNI.
    sni: RefCell<Option<sni::Service>>,
    /// Live `org.bluez` signal subscriptions, kept alive for the shell.
    bluetooth_signals: Rc<RefCell<Option<bluetooth::SignalSubscription>>>,
    /// Coalesces BlueZ signal bursts into a single refresh.
    bluetooth_refresh: super::Debouncer,
    /// Coalesces a slider drag into one read-back once it settles.
    audio_refresh: super::Debouncer,
    writes: Rc<RefCell<VolumeWrites>>,
    playback: RefCell<Option<Rc<delima_system::playback::Playback>>>,
}

fn write_next(quick: QuickState, writes: Rc<RefCell<VolumeWrites>>, key: String) {
    gtk::glib::timeout_add_local_once(APP_WRITE_INTERVAL, move || {
        let Some(level) = writes.borrow_mut().take(&key) else { return };
        let next = quick.clone();
        let name = key.clone();
        audio::set_app_volume(&quick, &name, level, move || {
            if writes.borrow_mut().pending(&key) {
                write_next(next, writes, key);
            } else {
                audio::refresh_apps(&next);
            }
        });
    });
}

impl Runtime {
    /// Probes the host once and starts following media.
    ///
    /// Every call here is non-blocking: sysfs reads are local files and the
    /// D-Bus work is asynchronous. No subprocess runs on the UI thread.
    #[must_use]
    pub fn new(quick: QuickState) -> Rc<Self> {
        let backlight = backlight::State::probe();
        quick.set_brightness_available(backlight.present());
        if backlight.adjustable() {
            quick.set_brightness(backlight.percent());
        }
        let runtime = Rc::new(Self {
            quick: quick.clone(),
            volume: Rc::new(super::LastValue::new()),
            mute: Rc::new(super::LastValue::new()),
            profile: Rc::new(super::LastValue::new()),
            radio: Rc::new(super::LastValue::new()),
            brightness: RefCell::new(backlight::Controller::new(&backlight)),
            media: RefCell::new(None),
            sni: RefCell::new(None),
            bluetooth_signals: Rc::new(RefCell::new(None)),
            bluetooth_refresh: super::Debouncer::new(Duration::from_millis(120)),
            audio_refresh: super::Debouncer::new(Duration::from_millis(200)),
            writes: Default::default(),
            playback: Default::default(),
        });
        runtime.start_media();
        runtime.start_bluetooth_signals();
        runtime
    }

    /// Subscribes to `org.bluez` signals so adapter hotplug and power changes
    /// reach the panel icon and the tray page without polling.
    ///
    /// Mock runs never open the system bus.
    fn start_bluetooth_signals(self: &Rc<Self>) {
        if !bluetooth::available() {
            return;
        }
        let weak = Rc::downgrade(self);
        let slot = self.bluetooth_signals.clone();
        bluetooth::subscribe_signals(
            move || {
                if let Some(runtime) = weak.upgrade() {
                    runtime.queue_bluetooth_refresh();
                }
            },
            slot,
        );
    }

    /// Coalesces a burst of BlueZ signals into one BlueZ query.
    fn queue_bluetooth_refresh(&self) {
        let quick = self.quick.clone();
        self.bluetooth_refresh
            .call(move || bluetooth::refresh(quick));
    }

    /// Follows the session bus for MPRIS metadata, if it is reachable.
    fn start_media(self: &Rc<Self>) {
        let quick = self.quick.clone();
        let runtime = Rc::downgrade(self);
        let Some(handle) = mpris::Runtime::start(move |media| {
            quick.set_media(media.as_ref().map_or_else(MediaState::default, media_state));
            // A player that appeared after startup has no cached metadata, so
            // ask it once now that the bus told us it exists.
            if let Some(runtime) = runtime.upgrade() {
                runtime.query_first_player();
            }
        }) else {
            return;
        };
        let players = handle.players();
        if let Some(player) = players.first() {
            let quick = self.quick.clone();
            handle.query_player(player, move |media| quick.set_media(media_state(&media)));
        }
        *self.media.borrow_mut() = Some(handle);
    }

    /// Queries the first known player for its current metadata.
    fn query_first_player(&self) {
        let player = {
            let slot = self.media.borrow();
            slot.as_ref()
                .and_then(|handle| handle.players().first().cloned())
        };
        let Some(player) = player else {
            return;
        };
        let quick = self.quick.clone();
        if let Some(handle) = self.media.borrow().as_ref() {
            handle.query_player(&player, move |media| quick.set_media(media_state(&media)));
        }
    }

    /// Reads global volume, mute and devices. Playback streams subscribe separately.
    pub fn refresh_audio(&self) {
        audio::refresh(&self.quick, &self.volume, &self.mute);
        audio::refresh_devices(&self.quick);
    }

    /// Subscribe while the application mixer is visible. Keep the Pulse
    /// fallback separate so a late read cannot replace native node IDs.
    pub fn watch_apps(self: &Rc<Self>, fallback: impl FnOnce() + 'static) {
        if super::mock_backends() {
            fallback();
            return;
        }
        let (playback, updates) = delima_system::playback::Playback::connect();
        let playback = Rc::new(playback);
        let active = Rc::downgrade(&playback);
        self.playback.replace(Some(playback));
        let weak = Rc::downgrade(self);
        gtk::glib::spawn_future_local(async move {
            while let Ok(streams) = updates.recv().await {
                let Some(runtime) = weak.upgrade() else {
                    return;
                };
                if active.upgrade().is_none() {
                    return;
                }
                runtime
                    .quick
                    .set_apps(delima_system::audio::group_streams(&streams));
            }
            if active.upgrade().is_some()
                && let Some(runtime) = weak.upgrade()
            {
                runtime.stop_apps();
                runtime.quick.set_apps(Vec::new());
                fallback();
            }
        });
    }

    /// Stop a live subscription and invalidate outstanding fallback reads.
    pub fn stop_apps(&self) {
        self.playback.borrow_mut().take();
        audio::cancel_apps_refresh();
    }

    pub fn watching_apps(&self) -> bool {
        self.playback.borrow().is_some()
    }

    /// Reads only the per-application rows.
    ///
    /// Called when the Audio page opens and after an application write, so a
    /// restarted stream or an external mixer change is adopted without also
    /// re-probing every device.
    pub fn refresh_apps(&self) {
        audio::refresh_apps(&self.quick);
    }

    /// Applies one application's level to every stream it owns.
    ///
    /// Keep playback responsive throughout a drag with one writer per app.
    pub fn set_app_volume(&self, app_name: &str, percent: u8) {
        self.quick.set_app_percent(app_name, percent);
        if let Some(playback) = self.playback.borrow().as_ref() {
            playback.volume(app_name, percent);
            return;
        }
        let key = app_name.to_ascii_lowercase();
        if self.writes.borrow_mut().submit(&key, percent) {
            write_next(self.quick.clone(), self.writes.clone(), key);
        }
    }

    /// Applies one application's mute state to every stream it owns.
    pub fn set_app_mute(&self, app_name: &str, muted: bool) {
        self.quick.set_app_muted(app_name, muted);
        if let Some(playback) = self.playback.borrow().as_ref() {
            playback.mute(app_name, muted);
            return;
        }
        let refresh_quick = self.quick.clone();
        audio::set_app_mute(&self.quick, app_name, muted, move || {
            audio::refresh_apps(&refresh_quick);
        });
    }

    /// Applies a volume change made by any surface.
    ///
    /// A slider drag emits one value per pixel; the write is explicit and the
    /// read-back is debounced, so the default sink is checked once after the
    /// drag settles instead of spawning a probe per frame.
    pub fn set_volume(&self, percent: u8) {
        audio::set_volume(&self.quick, &self.volume, &self.mute, percent);
        self.queue_audio_refresh();
    }

    /// Coalesces rapid volume changes into one read of the default sink.
    fn queue_audio_refresh(&self) {
        let quick = self.quick.clone();
        let volume = self.volume.clone();
        let mute = self.mute.clone();
        self.audio_refresh
            .call(move || audio::refresh(&quick, &volume, &mute));
    }

    /// Applies the desired mute state from any surface.
    pub fn set_mute(&self, muted: bool) {
        audio::set_mute(&self.quick, &self.volume, &self.mute, muted);
    }

    /// Applies the desired microphone mute state.
    pub fn set_source_mute(&self, muted: bool, on_state: impl FnOnce(bool) + 'static) {
        audio::set_source_mute(muted, on_state);
    }

    /// Makes an output device the host default.
    pub fn set_default_sink(&self, id: &str) {
        audio::set_default_sink(&self.quick, &self.volume, &self.mute, id);
    }

    /// Makes an input device the host default.
    pub fn set_default_source(&self, id: &str) {
        audio::set_default_source(&self.quick, id);
    }

    /// Reports which profiles the daemon actually offers.
    ///
    /// `powerprofilesctl` omits `performance` on hardware that cannot sustain
    /// it, so the selector must not offer a mode the daemon will reject.
    pub fn probe_profiles(&self, on_profiles: impl FnOnce(Vec<String>) + 'static) {
        power::list_profiles(move |profiles| {
            on_profiles(profiles.into_iter().map(|profile| profile.mode).collect());
        });
    }

    /// Applies a power mode through `powerprofilesctl`.
    pub fn set_power_mode(&self, mode: PowerMode) {
        power::set_profile(&self.profile, power::profile_for_mode(mode));
    }

    /// Reads the host's active power profile.
    pub fn refresh_power(&self) {
        let quick = self.quick.clone();
        let last = self.profile.clone();
        power::refresh(move |profile| {
            if let Some(mode) = power::mode_for_profile(&profile) {
                quick.set_power_mode(mode);
            }
            // The daemon's answer is the baseline: switching to it again is a
            // no-op, not a second write.
            last.adopt(profile);
        });
    }

    /// Applies a Wi-Fi radio change.
    pub fn set_wifi(&self, enabled: bool) {
        if self.radio.take_change(enabled) {
            network::set_radio(enabled);
        }
    }

    /// Queries BlueZ for the adapter and paired devices.
    pub fn refresh_bluetooth(&self) {
        bluetooth::refresh(self.quick.clone());
    }

    /// Powers the primary Bluetooth adapter on or off.
    pub fn set_bluetooth_powered(&self, enabled: bool) {
        bluetooth::set_powered(self.quick.clone(), enabled);
    }

    /// Connects or disconnects one paired Bluetooth device.
    pub fn set_bluetooth_device(&self, path: &str, connect: bool) {
        bluetooth::set_device_connected(self.quick.clone(), path.to_string(), connect);
    }

    /// Joins a network.
    pub fn connect_wifi(&self, ssid: &str) {
        network::connect(ssid);
    }

    /// Rescans Wi-Fi and folds every list read into the shared state.
    ///
    /// `on_complete` runs after the follow-up list read so the tray page can
    /// drop its "Scanning..." placeholder.
    pub fn refresh_wifi(&self, on_complete: impl FnOnce() + 'static) {
        let radio_state = self.quick.clone();
        network::refresh_radio(move |enabled| radio_state.set_wifi(enabled));
        let devices_state = self.quick.clone();
        network::refresh_devices(move |devices| devices_state.set_network_devices(devices));
        let scanned = self.quick.clone();
        network::rescan_wifi(
            move |networks| {
                if let Some(active) = networks.iter().find(|net| net.connected) {
                    scanned.set_wifi_network(active.ssid.clone());
                }
                scanned.set_wifi_networks(networks.iter().map(WifiRow::from_detail).collect());
            },
            on_complete,
        );
    }

    /// Scans the host's networks, interface statuses and radio state.
    pub fn refresh_networks(&self) {
        let radio_state = self.quick.clone();
        let scanned = self.quick.clone();
        let devices_state = self.quick.clone();
        network::refresh(
            move |enabled| radio_state.set_wifi(enabled),
            move |networks| {
                if let Some(active) = networks.iter().find(|net| net.connected) {
                    scanned.set_wifi_network(active.ssid.clone());
                }
                scanned.set_wifi_networks(networks.iter().map(WifiRow::from_detail).collect());
            },
            move |devices| {
                devices_state.set_network_devices(devices);
            },
        );
    }

    /// Applies a brightness change, debounced.
    pub fn set_brightness(&self, percent: f64) {
        if let Some(controller) = self.brightness.borrow().as_ref() {
            controller.set_percent(percent);
        }
    }

    /// Starts the StatusNotifierWatcher and reports its live item list through
    /// `on_change`.
    pub fn start_tray_apps(&self, on_change: impl Fn(Vec<sni::Item>) + 'static) {
        if self.sni.borrow().is_some() {
            return;
        }
        let Some(service) = sni::Service::start(on_change) else {
            return;
        };
        *self.sni.borrow_mut() = Some(service);
    }

    /// Activates one Side Panel tray chip (`Activate`, or `ContextMenu` for
    /// menu-only items).
    pub fn activate_tray_item(&self, id: &str) {
        if let Some(service) = self.sni.borrow().as_ref() {
            service.activate(id, 0, 0);
        }
    }

    /// Opens the context menu of one Side Panel tray chip.
    ///
    /// `x`/`y` are the click position in the shell's root surface so an item
    /// that draws its own popup can anchor it to the tray icon.
    pub fn context_menu_tray_item(&self, id: &str, x: i32, y: i32) {
        if let Some(service) = self.sni.borrow().as_ref() {
            service.context_menu(id, x, y);
        }
    }

    /// Fetches the application-exported tray menu for `id`.
    ///
    /// `on_menu` receives `None` when the item has no `com.canonical.dbusmenu`
    /// menu, which is the cue to fall back to `ContextMenu`.
    pub fn request_tray_menu(&self, id: &str, on_menu: impl Fn(Option<sni::Menu>) + 'static) {
        if let Some(service) = self.sni.borrow().as_ref() {
            service.request_menu(id, on_menu);
        } else {
            on_menu(None);
        }
    }

    /// Sends one interaction back to an application-exported tray menu.
    pub fn tray_menu_event(&self, id: &str, item_id: i32, event: &str) {
        if let Some(service) = self.sni.borrow().as_ref() {
            service.send_menu_event(id, item_id, event);
        }
    }

    /// Sends an MPRIS transport action to the followed player.
    pub fn transport(&self, action: delima_system::mpris::Transport) {
        let media = self.quick.media();
        if media.player.is_empty() {
            return;
        }
        let slot = self.media.borrow();
        if let Some(handle) = slot.as_ref() {
            handle.send(&media.player, action);
        }
    }

    /// Re-reads everything the shell shows.
    pub fn refresh_all(&self) {
        self.refresh_audio();
        self.refresh_power();
        self.refresh_networks();
        self.refresh_bluetooth();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_runtime_hides_brightness_on_a_desktop_without_a_panel() {
        let state = QuickState::new();
        let probe =
            backlight::State::probe_at(std::path::Path::new("/nonexistent/backlight"), true);
        state.set_brightness_available(probe.present());
        assert!(!state.brightness_available());
    }

    #[gtk::test]
    fn every_writer_refuses_to_run_under_mock() {
        let _gtk = crate::gtk_test_lock::lock();
        if !crate::backends::mock_backends() {
            return;
        }
        let state = QuickState::new();
        let runtime = Runtime::new(state.clone());
        // These would otherwise touch the host; under mock they must be no-ops
        // that still leave the shared state coherent.
        runtime.set_volume(30);
        runtime.set_mute(true);
        runtime.set_wifi(false);
        runtime.set_power_mode(PowerMode::PowerSaver);
        runtime.set_brightness(20.0);
        runtime.set_bluetooth_powered(true);
        runtime.set_bluetooth_device("/org/bluez/hci0/dev_test", true);
        runtime.refresh_bluetooth();
        runtime.refresh_wifi(|| {});
        assert_eq!(
            state.volume_percent(),
            72,
            "the state is the UI's own model"
        );
        assert!(
            !state.bt_available(),
            "mock runs never invent a Bluetooth adapter"
        );
        assert!(!state.bt_powered());
        assert!(state.bt_devices().is_empty());
    }
}
