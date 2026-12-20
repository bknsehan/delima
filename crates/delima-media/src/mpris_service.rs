//! MPRIS2 D-Bus service for `delima-media`.
//!
//! The service exports both MPRIS interfaces on `/org/mpris/MediaPlayer2`
//! under the bus name `org.mpris.MediaPlayer2.delima_media`, so DELIMA Shell's
//! side panel and quick settings drive the player without any polling.
//!
//! Everything that decides property values, metadata or method dispatch is a
//! pure function over plain values so it can be tested without a session bus.
//! [`MprisService::start`] degrades silently to `None` when the session bus is
//! absent.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use delima_system::mpris;
use gtk::gio;
use gtk::gio::prelude::*;
use gtk::glib;
use gtk::glib::variant::ObjectPath;

use crate::player::{PlaybackStatus, PlayerState, MAX_SPEED, MIN_SPEED};
use crate::playlist::{Playlist, RepeatMode};

/// Interface `org.mpris.MediaPlayer2`.
pub const ROOT_INTERFACE: &str = "org.mpris.MediaPlayer2";
/// Well-known MPRIS bus name owned by this player.
pub const BUS_NAME: &str = "org.mpris.MediaPlayer2.delima_media";
/// Track id used when nothing is loaded.
pub const NO_TRACK_PATH: &str = "/org/mpris/MediaPlayer2/TrackList/NoTrack";
/// Human-readable identity reported on the root interface.
pub const IDENTITY: &str = "Media Player";
/// Desktop entry name reported on the root interface.
pub const DESKTOP_ENTRY: &str = "delima-media";
/// MIME types advertised on the root interface.
pub const SUPPORTED_MIME_TYPES: &[&str] = &[
    "video/mp4",
    "video/x-matroska",
    "video/webm",
    "audio/mpeg",
    "audio/flac",
    "audio/ogg",
    "audio/wav",
    "audio/mp4",
];
/// URI schemes advertised on the root interface.
pub const SUPPORTED_URI_SCHEMES: &[&str] = &["file"];

/// Introspection XML for both exported MPRIS interfaces.
pub const MPRIS_XML: &str = r#"<node>
  <interface name="org.mpris.MediaPlayer2">
    <method name="Raise"/>
    <method name="Quit"/>
    <property name="CanQuit" type="b" access="read"/>
    <property name="CanRaise" type="b" access="read"/>
    <property name="HasTrackList" type="b" access="read"/>
    <property name="Identity" type="s" access="read"/>
    <property name="DesktopEntry" type="s" access="read"/>
    <property name="SupportedUriSchemes" type="as" access="read"/>
    <property name="SupportedMimeTypes" type="as" access="read"/>
  </interface>
  <interface name="org.mpris.MediaPlayer2.Player">
    <method name="Next"/>
    <method name="Previous"/>
    <method name="Pause"/>
    <method name="PlayPause"/>
    <method name="Stop"/>
    <method name="Play"/>
    <method name="Seek">
      <arg name="Offset" type="x" direction="in"/>
    </method>
    <method name="SetPosition">
      <arg name="TrackId" type="o" direction="in"/>
      <arg name="Position" type="x" direction="in"/>
    </method>
    <signal name="Seeked">
      <arg name="Position" type="x"/>
    </signal>
    <property name="PlaybackStatus" type="s" access="read"/>
    <property name="LoopStatus" type="s" access="readwrite"/>
    <property name="Rate" type="d" access="readwrite"/>
    <property name="Shuffle" type="b" access="readwrite"/>
    <property name="Metadata" type="a{sv}" access="read"/>
    <property name="Volume" type="d" access="readwrite"/>
    <property name="Position" type="x" access="read"/>
    <property name="MinimumRate" type="d" access="read"/>
    <property name="MaximumRate" type="d" access="read"/>
    <property name="CanGoNext" type="b" access="read"/>
    <property name="CanGoPrevious" type="b" access="read"/>
    <property name="CanPlay" type="b" access="read"/>
    <property name="CanPause" type="b" access="read"/>
    <property name="CanSeek" type="b" access="read"/>
    <property name="CanControl" type="b" access="read"/>
  </interface>
</node>"#;

/// Object path for the track at `index` in the queue.
///
/// The element starts with a letter so the path is valid for every index.
#[must_use]
pub fn track_path(index: usize) -> String {
    format!("/io/delima/MediaPlayer2/Track/track{index}")
}

/// MPRIS spelling of a playback status.
#[must_use]
pub fn playback_status_name(status: mpris::PlaybackStatus) -> &'static str {
    match status {
        mpris::PlaybackStatus::Playing => "Playing",
        mpris::PlaybackStatus::Paused => "Paused",
        mpris::PlaybackStatus::Stopped => "Stopped",
    }
}

/// Converts the player model status into the MPRIS status enum.
#[must_use]
pub fn to_mpris_status(status: PlaybackStatus) -> mpris::PlaybackStatus {
    mpris::PlaybackStatus::parse(status.as_mpris())
}

/// Metadata of the currently loaded track.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TrackInfo {
    /// `mpris:trackid` object path.
    pub track_id: String,
    /// `xesam:title`.
    pub title: String,
    /// `xesam:artist` entries.
    pub artists: Vec<String>,
    /// `xesam:album`, omitted when absent or empty.
    pub album: Option<String>,
    /// `mpris:length` in microseconds.
    pub length_us: i64,
}

impl Default for TrackInfo {
    fn default() -> Self {
        Self::no_track()
    }
}

impl TrackInfo {
    /// Metadata for "no current track".
    #[must_use]
    pub fn no_track() -> Self {
        Self {
            track_id: NO_TRACK_PATH.to_string(),
            title: String::new(),
            artists: Vec::new(),
            album: None,
            length_us: 0,
        }
    }

    /// Metadata for the track at `index`.
    #[must_use]
    pub fn for_track(index: usize, title: impl Into<String>, length_us: i64) -> Self {
        Self {
            track_id: track_path(index),
            title: title.into(),
            artists: Vec::new(),
            album: None,
            length_us: length_us.max(0),
        }
    }

    /// Whether this describes a real track rather than the no-track sentinel.
    #[must_use]
    pub fn is_no_track(&self) -> bool {
        self.track_id == NO_TRACK_PATH
    }

    /// Builds the MPRIS `Metadata` property (`a{sv}`).
    #[must_use]
    pub fn metadata_variant(&self) -> glib::Variant {
        let track_id = ObjectPath::try_from(self.track_id.clone()).unwrap_or_else(|_| {
            ObjectPath::try_from(NO_TRACK_PATH.to_string())
                .expect("NO_TRACK_PATH is a valid D-Bus object path")
        });
        let dict = glib::VariantDict::new(None);
        dict.insert("mpris:trackid", track_id);
        dict.insert("mpris:length", self.length_us.max(0));
        if !self.title.is_empty() {
            dict.insert("xesam:title", self.title.clone());
        }
        if !self.artists.is_empty() {
            dict.insert("xesam:artist", self.artists.clone());
        }
        if let Some(album) = self.album.as_deref()
            && !album.is_empty()
        {
            dict.insert("xesam:album", album.to_string());
        }
        dict.end()
    }
}

/// Snapshot of everything the MPRIS interfaces expose.
#[derive(Clone, Debug, PartialEq)]
pub struct MprisState {
    /// `PlaybackStatus`.
    pub playback: mpris::PlaybackStatus,
    /// `LoopStatus`.
    pub loop_status: RepeatMode,
    /// `Rate`.
    pub rate: f64,
    /// `Shuffle`.
    pub shuffle: bool,
    /// `Volume`, with mute folded to zero.
    pub volume: f64,
    /// `Position` in microseconds.
    pub position_us: i64,
    /// `CanGoNext`.
    pub can_go_next: bool,
    /// `CanGoPrevious`.
    pub can_go_previous: bool,
    /// `CanPlay`.
    pub can_play: bool,
    /// `CanPause`.
    pub can_pause: bool,
    /// `CanSeek`.
    pub can_seek: bool,
    /// `Metadata`.
    pub track: TrackInfo,
}

impl Default for MprisState {
    fn default() -> Self {
        Self {
            playback: mpris::PlaybackStatus::Stopped,
            loop_status: RepeatMode::Off,
            rate: 1.0,
            shuffle: false,
            volume: 1.0,
            position_us: 0,
            can_go_next: false,
            can_go_previous: false,
            can_play: false,
            can_pause: false,
            can_seek: false,
            track: TrackInfo::no_track(),
        }
    }
}

impl MprisState {
    /// Converts the queue and player models into the MPRIS snapshot.
    #[must_use]
    pub fn from_playback(playlist: &Playlist, player: &PlayerState, track: TrackInfo) -> Self {
        let has_tracks = !playlist.is_empty();
        Self {
            playback: to_mpris_status(player.status()),
            loop_status: playlist.repeat(),
            rate: player.speed(),
            shuffle: playlist.shuffle(),
            volume: player.effective_volume(),
            position_us: player.position_ms().max(0) * 1000,
            can_go_next: playlist.can_go_next(),
            can_go_previous: playlist.can_go_previous(),
            can_play: has_tracks,
            can_pause: has_tracks,
            can_seek: player.seekable() && player.duration_ms() > 0,
            track,
        }
    }

    /// Reads a property on the root `org.mpris.MediaPlayer2` interface.
    #[must_use]
    pub fn root_property(name: &str) -> Option<glib::Variant> {
        Some(match name {
            "CanQuit" => true.to_variant(),
            "CanRaise" => true.to_variant(),
            "HasTrackList" => false.to_variant(),
            "Identity" => IDENTITY.to_variant(),
            "DesktopEntry" => DESKTOP_ENTRY.to_variant(),
            "SupportedUriSchemes" => SUPPORTED_URI_SCHEMES.to_variant(),
            "SupportedMimeTypes" => SUPPORTED_MIME_TYPES.to_variant(),
            _ => return None,
        })
    }

    /// Reads a property on `interface`.
    #[must_use]
    pub fn property(&self, interface: &str, name: &str) -> Option<glib::Variant> {
        if interface == ROOT_INTERFACE {
            return Self::root_property(name);
        }
        if interface != mpris::PLAYER_INTERFACE {
            return None;
        }
        Some(match name {
            "PlaybackStatus" => playback_status_name(self.playback).to_variant(),
            "LoopStatus" => self.loop_status.mpris().to_variant(),
            "Rate" => self.rate.to_variant(),
            "Shuffle" => self.shuffle.to_variant(),
            "Metadata" => self.track.metadata_variant(),
            "Volume" => self.volume.to_variant(),
            "Position" => self.position_us.to_variant(),
            "MinimumRate" => MIN_SPEED.to_variant(),
            "MaximumRate" => MAX_SPEED.to_variant(),
            "CanGoNext" => self.can_go_next.to_variant(),
            "CanGoPrevious" => self.can_go_previous.to_variant(),
            "CanPlay" => self.can_play.to_variant(),
            "CanPause" => self.can_pause.to_variant(),
            "CanSeek" => self.can_seek.to_variant(),
            "CanControl" => true.to_variant(),
            _ => return None,
        })
    }

    /// Builds the `a{sv}` dictionary emitted in `PropertiesChanged`.
    #[must_use]
    pub fn changed_properties(&self) -> glib::Variant {
        let dict = glib::VariantDict::new(None);
        dict.insert("PlaybackStatus", playback_status_name(self.playback));
        dict.insert("LoopStatus", self.loop_status.mpris());
        dict.insert("Rate", self.rate);
        dict.insert("Shuffle", self.shuffle);
        dict.insert("Metadata", self.track.metadata_variant());
        dict.insert("Volume", self.volume);
        dict.insert("CanGoNext", self.can_go_next);
        dict.insert("CanGoPrevious", self.can_go_previous);
        dict.insert("CanPlay", self.can_play);
        dict.insert("CanPause", self.can_pause);
        dict.insert("CanSeek", self.can_seek);
        dict.end()
    }

    /// Full `PropertiesChanged` signal payload: `(sa{sv}as)`.
    #[must_use]
    pub fn properties_changed_params(&self) -> glib::Variant {
        glib::Variant::tuple_from_iter([
            mpris::PLAYER_INTERFACE.to_variant(),
            self.changed_properties(),
            Vec::<String>::new().to_variant(),
        ])
    }
}

/// Action requested by a D-Bus client.
#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    /// Start or resume playback.
    Play,
    /// Pause playback.
    Pause,
    /// Toggle play/pause.
    PlayPause,
    /// Stop playback and rewind.
    Stop,
    /// Advance to the next track.
    Next,
    /// Return to the previous track.
    Previous,
    /// Seek by a relative offset in microseconds.
    Seek(i64),
    /// Seek to an absolute position when the track id still matches.
    SetPosition {
        /// Track object path supplied by the client.
        track_id: String,
        /// Absolute position in microseconds.
        position_us: i64,
    },
    /// Set output volume (`0.0..=1.0`).
    SetVolume(f64),
    /// Set playback speed.
    SetRate(f64),
    /// Enable or disable shuffle.
    SetShuffle(bool),
    /// Set loop mode.
    SetLoopStatus(RepeatMode),
    /// Present the player window.
    Raise,
    /// Quit the player.
    Quit,
}

/// Dispatches a method call on `org.mpris.MediaPlayer2.Player`.
pub fn player_action(method: &str, params: &glib::Variant) -> Result<Action, String> {
    match method {
        "Play" => Ok(Action::Play),
        "Pause" => Ok(Action::Pause),
        "PlayPause" => Ok(Action::PlayPause),
        "Stop" => Ok(Action::Stop),
        "Next" => Ok(Action::Next),
        "Previous" => Ok(Action::Previous),
        "Seek" => {
            let offset = params
                .child_value(0)
                .get::<i64>()
                .ok_or_else(|| "Seek expects an int64 microsecond offset".to_string())?;
            Ok(Action::Seek(offset))
        }
        "SetPosition" => {
            let track_id = params
                .child_value(0)
                .get::<ObjectPath>()
                .map(|path| path.to_string())
                .ok_or_else(|| "SetPosition expects an object path track id".to_string())?;
            let position_us = params
                .child_value(1)
                .get::<i64>()
                .ok_or_else(|| "SetPosition expects an int64 microsecond position".to_string())?;
            Ok(Action::SetPosition {
                track_id,
                position_us,
            })
        }
        other => Err(format!("{other} is not implemented")),
    }
}

/// Dispatches a method call on `org.mpris.MediaPlayer2`.
pub fn root_action(method: &str) -> Result<Action, String> {
    match method {
        "Raise" => Ok(Action::Raise),
        "Quit" => Ok(Action::Quit),
        other => Err(format!("{other} is not implemented")),
    }
}

/// Converts a writable property assignment into an action.
pub fn apply_property_change(name: &str, value: &glib::Variant) -> Option<Action> {
    match name {
        "Volume" => value.get::<f64>().map(Action::SetVolume),
        "Rate" => value.get::<f64>().map(Action::SetRate),
        "Shuffle" => value.get::<bool>().map(Action::SetShuffle),
        "LoopStatus" => value
            .get::<String>()
            .and_then(|status| RepeatMode::from_mpris(&status))
            .map(Action::SetLoopStatus),
        _ => None,
    }
}

/// Running MPRIS2 service on the session bus.
///
/// Dropping it unregisters the exported objects and releases the well-known
/// bus name.
pub struct MprisService {
    connection: gio::DBusConnection,
    /// Kept alive: the interface descriptions borrow it.
    _node: gio::DBusNodeInfo,
    registrations: Vec<gio::RegistrationId>,
    owner: Option<gio::OwnerId>,
    state: Rc<RefCell<MprisState>>,
    name_lost: Rc<Cell<bool>>,
}

impl MprisService {
    /// Connects to the session bus and exports the MPRIS2 interfaces.
    ///
    /// Returns `None` silently when no session bus is available or when the
    /// object cannot be registered.
    pub fn start(on_action: impl Fn(Action) + 'static) -> Option<Self> {
        let connection = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE).ok()?;
        Self::from_connection(&connection, on_action)
    }

    /// Exports the MPRIS2 interfaces on an existing connection.
    pub fn from_connection(
        connection: &gio::DBusConnection,
        on_action: impl Fn(Action) + 'static,
    ) -> Option<Self> {
        let node = gio::DBusNodeInfo::for_xml(MPRIS_XML).ok()?;
        let root_interface = node.lookup_interface(ROOT_INTERFACE)?;
        let player_interface = node.lookup_interface(mpris::PLAYER_INTERFACE)?;

        let state = Rc::new(RefCell::new(MprisState::default()));
        let on_action: Rc<dyn Fn(Action)> = Rc::new(on_action);

        let registrations = Vec::new();
        let mut service = Self {
            connection: connection.clone(),
            _node: node,
            registrations,
            owner: None,
            state,
            name_lost: Rc::new(Cell::new(false)),
        };

        // Root interface: Raise / Quit and static identity properties.
        let root_state = Rc::clone(&service.state);
        let root_callback = Rc::clone(&on_action);
        let root_registration = service
            .connection
            .register_object(mpris::OBJECT_PATH, &root_interface)
            .method_call(move |_connection, _sender, _path, _interface, method, _params, invocation| {
                match root_action(method) {
                    Ok(action) => {
                        invocation.return_value(None);
                        root_callback(action);
                    }
                    Err(message) => {
                        invocation.return_error(gio::IOErrorEnum::NotSupported, &message);
                    }
                }
            })
            .property(move |_connection, _sender, _path, interface, name| {
                root_state
                    .borrow()
                    .property(interface, name)
                    .unwrap_or_else(|| "".to_variant())
            })
            .build()
            .ok()?;
        service.registrations.push(root_registration);

        // Player interface: transport methods, properties and writes.
        let player_prop_state = Rc::clone(&service.state);
        let player_method_action = Rc::clone(&on_action);
        let player_set_action = Rc::clone(&on_action);
        let player_registration = service
            .connection
            .register_object(mpris::OBJECT_PATH, &player_interface)
            .method_call(move |_connection, _sender, _path, _interface, method, params, invocation| {
                match player_action(method, &params) {
                    Ok(action) => {
                        invocation.return_value(None);
                        player_method_action(action);
                    }
                    Err(message) => {
                        invocation.return_error(gio::IOErrorEnum::NotSupported, &message);
                    }
                }
            })
            .property(move |_connection, _sender, _path, interface, name| {
                player_prop_state
                    .borrow()
                    .property(interface, name)
                    .unwrap_or_else(|| "".to_variant())
            })
            .set_property(move |_connection, _sender, _path, _interface, name, value| {
                match apply_property_change(name, &value) {
                    Some(action) => {
                        player_set_action(action);
                        true
                    }
                    None => false,
                }
            })
            .build();
        let player_registration = match player_registration {
            Ok(registration) => registration,
            Err(_) => {
                if let Some(registration) = service.registrations.pop() {
                    let _ = service.connection.unregister_object(registration);
                }
                return None;
            }
        };
        service.registrations.push(player_registration);

        // Objects are exported before the name is requested, so a client that
        // sees the name appear finds both interfaces already present.
        let lost = Rc::clone(&service.name_lost);
        let owner = gio::bus_own_name_on_connection(
            &service.connection,
            BUS_NAME,
            gio::BusNameOwnerFlags::ALLOW_REPLACEMENT | gio::BusNameOwnerFlags::DO_NOT_QUEUE,
            |_connection, _name| {},
            move |_connection, _name| lost.set(true),
        );
        service.owner = Some(owner);
        Some(service)
    }

    /// Replaces the exposed state and emits `PropertiesChanged`.
    pub fn update(&self, state: MprisState) {
        *self.state.borrow_mut() = state;
        self.emit_properties_changed();
    }

    /// Updates the polled position without emitting a signal.
    pub fn update_position(&self, position_us: i64) {
        self.state.borrow_mut().position_us = position_us.max(0);
    }

    /// Returns the last published state.
    #[must_use]
    pub fn state(&self) -> MprisState {
        self.state.borrow().clone()
    }

    /// Whether another process owns the well-known MPRIS name.
    #[must_use]
    pub fn name_lost(&self) -> bool {
        self.name_lost.get()
    }

    /// Emits `PropertiesChanged` for the player interface.
    pub fn emit_properties_changed(&self) {
        let params = self.state.borrow().properties_changed_params();
        let _ = self.connection.emit_signal(
            None,
            mpris::OBJECT_PATH,
            mpris::PROPERTIES_INTERFACE,
            mpris::PROPERTIES_CHANGED,
            Some(&params),
        );
    }

    /// Emits `Seeked` with the new position in microseconds.
    pub fn emit_seeked(&self, position_us: i64) {
        let _ = self.connection.emit_signal(
            None,
            mpris::OBJECT_PATH,
            mpris::PLAYER_INTERFACE,
            "Seeked",
            Some(&(position_us.max(0),).to_variant()),
        );
    }
}

impl Drop for MprisService {
    fn drop(&mut self) {
        if let Some(owner) = self.owner.take() {
            gio::bus_unown_name(owner);
        }
        for registration in self.registrations.drain(..) {
            let _ = self.connection.unregister_object(registration);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn xml_exposes_both_interfaces_with_required_members() {
        let node = gio::DBusNodeInfo::for_xml(MPRIS_XML).expect("valid MPRIS XML");
        let root = node
            .lookup_interface(ROOT_INTERFACE)
            .expect("root interface");
        for method in ["Raise", "Quit"] {
            assert!(root.lookup_method(method).is_some(), "missing root {method}");
        }
        for property in [
            "CanQuit",
            "CanRaise",
            "HasTrackList",
            "Identity",
            "DesktopEntry",
            "SupportedUriSchemes",
            "SupportedMimeTypes",
        ] {
            assert!(
                root.lookup_property(property).is_some(),
                "missing root property {property}"
            );
        }

        let player = node
            .lookup_interface(mpris::PLAYER_INTERFACE)
            .expect("player interface");
        for method in [
            "Play",
            "Pause",
            "PlayPause",
            "Stop",
            "Next",
            "Previous",
            "Seek",
            "SetPosition",
        ] {
            assert!(
                player.lookup_method(method).is_some(),
                "missing player method {method}"
            );
        }
        for property in [
            "PlaybackStatus",
            "Metadata",
            "CanGoNext",
            "CanGoPrevious",
            "CanPlay",
            "CanPause",
            "CanSeek",
            "LoopStatus",
            "Shuffle",
            "Rate",
            "Volume",
            "Position",
            "MinimumRate",
            "MaximumRate",
            "CanControl",
        ] {
            assert!(
                player.lookup_property(property).is_some(),
                "missing player property {property}"
            );
        }
        assert!(player.lookup_signal("Seeked").is_some());
    }

    #[test]
    fn track_metadata_variant_carries_required_keys() {
        let mut track = TrackInfo::for_track(3, "Midnight City", 245_000_000);
        track.artists = vec!["M83".to_string()];
        track.album = Some("Hurry Up, We're Dreaming".to_string());
        let metadata = track.metadata_variant();
        assert_eq!(metadata.type_().as_str(), "a{sv}");
        let dict = glib::VariantDict::new(Some(&metadata));
        let track_id = dict
            .lookup_value("mpris:trackid", None)
            .and_then(|value| value.get::<ObjectPath>())
            .expect("track id");
        assert_eq!(track_id.as_str(), track_path(3));
        assert_eq!(dict.lookup::<String>("xesam:title").ok().flatten().as_deref(), Some("Midnight City"));
        assert_eq!(dict.lookup::<Vec<String>>("xesam:artist").ok().flatten(), Some(vec!["M83".to_string()]));
        assert_eq!(dict.lookup::<String>("xesam:album").ok().flatten().as_deref(), Some("Hurry Up, We're Dreaming"));
        assert_eq!(dict.lookup::<i64>("mpris:length").ok().flatten(), Some(245_000_000));

        let empty = TrackInfo::no_track().metadata_variant();
        let empty_dict = glib::VariantDict::new(Some(&empty));
        let no_track = empty_dict
            .lookup_value("mpris:trackid", None)
            .and_then(|value| value.get::<ObjectPath>())
            .expect("no-track id");
        assert_eq!(no_track.as_str(), NO_TRACK_PATH);
        assert!(empty_dict.lookup::<String>("xesam:title").ok().flatten().is_none());
    }

    #[test]
    fn state_conversion_reflects_queue_and_player_models() {
        let mut playlist = Playlist::with_seed(11);
        playlist.push(PathBuf::from("/music/a.mp3"));
        playlist.push(PathBuf::from("/music/b.mp4"));
        playlist.set_current(1);
        playlist.set_repeat(RepeatMode::All);
        playlist.set_shuffle(true);

        let mut player = PlayerState::new();
        player.play();
        player.prepared(true, true, 125_000);
        player.seek_to(30_000);
        player.set_speed(1.5);
        player.set_volume(0.8);

        let track = TrackInfo::for_track(1, "b", player.duration_ms() * 1000);
        let state = MprisState::from_playback(&playlist, &player, track);

        assert_eq!(state.playback, mpris::PlaybackStatus::Playing);
        assert_eq!(state.loop_status, RepeatMode::All);
        assert!(state.shuffle);
        assert_eq!(state.rate, 1.5);
        assert_eq!(state.volume, 0.8);
        assert_eq!(state.position_us, 30_000_000);
        assert!(state.can_go_next);
        assert!(state.can_go_previous);
        assert!(state.can_play);
        assert!(state.can_pause);
        assert!(state.can_seek);

        let status = state
            .property(mpris::PLAYER_INTERFACE, "PlaybackStatus")
            .expect("status")
            .get::<String>()
            .expect("string status");
        assert_eq!(status, "Playing");
        assert_eq!(
            state
                .property(mpris::PLAYER_INTERFACE, "LoopStatus")
                .and_then(|value| value.get::<String>())
                .as_deref(),
            Some("Playlist")
        );
        assert_eq!(
            state
                .property(mpris::PLAYER_INTERFACE, "Rate")
                .and_then(|value| value.get::<f64>()),
            Some(1.5)
        );
        assert_eq!(
            state
                .property(mpris::PLAYER_INTERFACE, "MinimumRate")
                .and_then(|value| value.get::<f64>()),
            Some(MIN_SPEED)
        );
        assert_eq!(
            state
                .property(mpris::PLAYER_INTERFACE, "MaximumRate")
                .and_then(|value| value.get::<f64>()),
            Some(MAX_SPEED)
        );

        let muted = {
            let mut muted_player = player.clone();
            muted_player.set_muted(true);
            MprisState::from_playback(&playlist, &muted_player, state.track.clone())
        };
        assert_eq!(muted.volume, 0.0);
    }

    #[test]
    fn root_properties_and_properties_changed_payload_shape() {
        assert_eq!(
            MprisState::root_property("Identity")
                .and_then(|value| value.get::<String>())
                .as_deref(),
            Some(IDENTITY)
        );
        assert_eq!(
            MprisState::root_property("DesktopEntry")
                .and_then(|value| value.get::<String>())
                .as_deref(),
            Some(DESKTOP_ENTRY)
        );
        let mime_types = MprisState::root_property("SupportedMimeTypes")
            .and_then(|value| value.get::<Vec<String>>())
            .expect("mime list");
        for required in [
            "video/mp4",
            "video/x-matroska",
            "video/webm",
            "audio/mpeg",
            "audio/flac",
            "audio/ogg",
            "audio/wav",
            "audio/mp4",
        ] {
            assert!(mime_types.iter().any(|mime| mime == required));
        }
        assert_eq!(
            MprisState::root_property("SupportedUriSchemes")
                .and_then(|value| value.get::<Vec<String>>()),
            Some(vec!["file".to_string()])
        );

        let state = MprisState {
            playback: mpris::PlaybackStatus::Paused,
            track: TrackInfo::for_track(0, "Track", 60_000_000),
            ..MprisState::default()
        };
        let params = state.properties_changed_params();
        assert_eq!(params.type_().as_str(), "(sa{sv}as)");
        let interface = params.child_value(0).get::<String>().expect("interface");
        assert_eq!(interface, mpris::PLAYER_INTERFACE);
        let changed = params.child_value(1);
        assert_eq!(changed.type_().as_str(), "a{sv}");
        let dict = glib::VariantDict::new(Some(&changed));
        assert_eq!(
            dict.lookup::<String>("PlaybackStatus").ok().flatten().as_deref(),
            Some("Paused")
        );
        let metadata = dict
            .lookup_value("Metadata", None)
            .expect("metadata present");
        assert_eq!(metadata.type_().as_str(), "a{sv}");
    }

    #[test]
    fn player_methods_and_property_writes_decode_to_actions() {
        assert_eq!(
            player_action("Play", &().to_variant()),
            Ok(Action::Play)
        );
        assert_eq!(
            player_action("PlayPause", &().to_variant()),
            Ok(Action::PlayPause)
        );
        assert_eq!(
            player_action("Stop", &().to_variant()),
            Ok(Action::Stop)
        );
        assert_eq!(
            player_action("Next", &().to_variant()),
            Ok(Action::Next)
        );
        assert_eq!(
            player_action("Previous", &().to_variant()),
            Ok(Action::Previous)
        );
        assert_eq!(
            player_action("Pause", &().to_variant()),
            Ok(Action::Pause)
        );
        assert_eq!(
            player_action("Seek", &(5_000_000_i64,).to_variant()),
            Ok(Action::Seek(5_000_000))
        );
        let track_id = ObjectPath::try_from(track_path(1)).expect("valid track path");
        assert_eq!(
            player_action(
                "SetPosition",
                &(track_id, 12_000_000_i64).to_variant()
            ),
            Ok(Action::SetPosition {
                track_id: track_path(1),
                position_us: 12_000_000,
            })
        );
        assert!(player_action("Bogus", &().to_variant()).is_err());
        assert!(player_action("Seek", &("bad",).to_variant()).is_err());
        assert!(player_action("SetPosition", &("bad", 1_i64).to_variant()).is_err());

        assert_eq!(root_action("Raise"), Ok(Action::Raise));
        assert_eq!(root_action("Quit"), Ok(Action::Quit));
        assert!(root_action("Bogus").is_err());

        assert_eq!(
            apply_property_change("Volume", &0.5_f64.to_variant()),
            Some(Action::SetVolume(0.5))
        );
        assert_eq!(
            apply_property_change("Rate", &1.25_f64.to_variant()),
            Some(Action::SetRate(1.25))
        );
        assert_eq!(
            apply_property_change("Shuffle", &true.to_variant()),
            Some(Action::SetShuffle(true))
        );
        assert_eq!(
            apply_property_change("LoopStatus", &"Track".to_variant()),
            Some(Action::SetLoopStatus(RepeatMode::One))
        );
        assert_eq!(
            apply_property_change("LoopStatus", &"Bad".to_variant()),
            None
        );
        assert_eq!(
            apply_property_change("PlaybackStatus", &"Playing".to_variant()),
            None
        );
    }

    #[test]
    fn playback_status_conversion_matches_mpris_enum() {
        for status in [
            PlaybackStatus::Stopped,
            PlaybackStatus::Playing,
            PlaybackStatus::Paused,
        ] {
            let mpris_status = to_mpris_status(status);
            assert_eq!(playback_status_name(mpris_status), status.as_mpris());
            assert_eq!(mpris::PlaybackStatus::parse(status.as_mpris()), mpris_status);
        }
    }
}
