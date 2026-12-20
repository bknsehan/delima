//! MPRIS2 media control over `gio::DBusConnection`.
//!
//! Everything is event-driven: the player list is resolved once with
//! `ListNames`, metadata arrives through `PropertiesChanged`, and transport
//! buttons send async method calls. No timer, no polling.

use std::cell::RefCell;
use std::rc::Rc;

use gtk::gio;
use gtk::glib;
use gtk::prelude::*;

use delima_system::mpris;

/// Live handle to the session bus and the metadata subscription.
///
/// Dropping it removes the signal subscription, so a torn-down shell stops
/// receiving player updates.
pub struct Runtime {
    connection: gio::DBusConnection,
    /// Held to keep the match rule installed; dropping unsubscribes.
    _subscription: gio::SignalSubscription,
    /// Players seen on the bus, in discovery order.
    players: Rc<RefCell<Vec<String>>>,
}

impl Runtime {
    /// Connects to the session bus and starts following MPRIS players.
    ///
    /// `on_change` runs on the main loop whenever a player reports a property
    /// change; it receives the newest state, or `None` when no player is left.
    pub fn start(on_change: impl Fn(Option<mpris::MediaInfo>) + 'static) -> Option<Self> {
        let connection = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE).ok()?;
        let players: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));

        // `PropertiesChanged` is emitted on the player's own object path with
        // the interface in argument 0; subscribing without an object path
        // catches every player in one match rule.
        let on_change = Rc::new(on_change);
        let watched = players.clone();
        let subscription = connection.subscribe_to_signal(
            None,
            Some(mpris::PROPERTIES_INTERFACE),
            Some(mpris::PROPERTIES_CHANGED),
            None,
            None,
            gio::DBusSignalFlags::NONE,
            move |signal| {
                if signal.parameters.n_children() < 2 {
                    return;
                }
                let interface: Option<String> = signal.parameters.child_value(0).get();
                if interface.as_deref() != Some(mpris::PLAYER_INTERFACE) {
                    return;
                }
                let Some(sender) = mpris::player_name(signal.sender_name) else {
                    return;
                };
                // A signal names the sender, so a player is already known
                // unless it started after the initial name scan.
                if !watched.borrow().iter().any(|known| known == sender) {
                    watched.borrow_mut().push(sender.to_string());
                }
                let changed = signal.parameters.child_value(1);
                let player = watched
                    .borrow()
                    .iter()
                    .find(|known| known.as_str() == sender)
                    .cloned()
                    .unwrap_or_else(|| sender.to_string());
                let Some(media) = media_from_properties(&player, &changed, None) else {
                    return;
                };
                on_change(Some(media));
            },
        );

        let runtime = Self {
            connection,
            _subscription: subscription,
            players,
        };
        runtime.discover();
        Some(runtime)
    }

    /// Resolves the players currently on the bus.
    ///
    /// Only the name list is needed: each player's metadata arrives from its
    /// own `PropertiesChanged` signal, or from the explicit query the view
    /// issues once it has a player to follow.
    fn discover(&self) {
        let players = self.players.clone();
        self.connection.call(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "ListNames",
            None,
            Some(glib::VariantTy::new("(as)").expect("valid type")),
            gio::DBusCallFlags::NONE,
            -1,
            gio::Cancellable::NONE,
            move |result| {
                let Ok(reply) = result else {
                    return;
                };
                let Some(names) = reply.child_value(0).get::<Vec<String>>() else {
                    return;
                };
                let found: Vec<String> = names
                    .iter()
                    .filter_map(|name| mpris::player_name(name).map(str::to_string))
                    .collect();
                *players.borrow_mut() = found;
            },
        );
    }

    /// Asks one player for its current `PlaybackStatus` and `Metadata`.
    pub fn query_player(&self, player: &str, on_media: impl FnOnce(mpris::MediaInfo) + 'static) {
        let bus_name = format!("{}{player}", mpris::BUS_PREFIX);
        let player = player.to_string();
        // `GetAll` lives on the standard Properties interface; sending it to
        // the player interface is answered with `UnknownMethod`, which is what
        // a real player does too.
        self.connection.call(
            Some(&bus_name),
            mpris::OBJECT_PATH,
            mpris::PROPERTIES_INTERFACE,
            "GetAll",
            Some(&(mpris::PLAYER_INTERFACE,).to_variant()),
            Some(glib::VariantTy::new("(a{sv})").expect("valid type")),
            gio::DBusCallFlags::NO_AUTO_START,
            -1,
            gio::Cancellable::NONE,
            move |result| {
                let Ok(reply) = result else {
                    return;
                };
                let properties = reply.child_value(0);
                if let Some(media) = media_from_properties(&player, &properties, None) {
                    on_media(media);
                }
            },
        );
    }

    /// Sends a transport action to `player`.
    pub fn send(&self, player: &str, action: mpris::Transport) {
        let bus_name = format!("{}{player}", mpris::BUS_PREFIX);
        self.connection.call(
            Some(&bus_name),
            mpris::OBJECT_PATH,
            mpris::PLAYER_INTERFACE,
            action.method(),
            None,
            None,
            gio::DBusCallFlags::NO_AUTO_START,
            -1,
            gio::Cancellable::NONE,
            |_| {},
        );
    }

    /// The players discovered so far.
    #[must_use]
    pub fn players(&self) -> Vec<String> {
        self.players.borrow().clone()
    }
}

/// Reads MPRIS properties into [`mpris::MediaInfo`].
///
/// `override_status` carries a value from a `PropertiesChanged` payload that
/// omits the unchanged keys; `None` falls back to the metadata dictionary.
fn media_from_properties(
    player: &str,
    properties: &glib::Variant,
    override_status: Option<&str>,
) -> Option<mpris::MediaInfo> {
    let dict = glib::VariantDict::new(Some(properties));
    // `lookup::<Variant>` would ask for an inner `v` that `lookup_value` has
    // already unwrapped, so a nested dictionary must be read as a value.
    let metadata: Option<glib::Variant> = dict.lookup_value("Metadata", None);
    let status: Option<String> = dict.lookup("PlaybackStatus").ok().flatten();
    let title = metadata.as_ref().and_then(|meta| {
        glib::VariantDict::new(Some(meta))
            .lookup::<String>("xesam:title")
            .ok()
            .flatten()
    });
    let artists = metadata
        .as_ref()
        .and_then(|meta| {
            glib::VariantDict::new(Some(meta))
                .lookup::<Vec<String>>("xesam:artist")
                .ok()
                .flatten()
        })
        .unwrap_or_default();
    let album = metadata.as_ref().and_then(|meta| {
        glib::VariantDict::new(Some(meta))
            .lookup::<String>("xesam:album")
            .ok()
            .flatten()
    });
    let status = override_status
        .map(str::to_string)
        .or(status)
        .unwrap_or_else(|| "Stopped".to_string());
    mpris::build_media(
        &format!("{}{player}", mpris::BUS_PREFIX),
        title.as_deref(),
        &artists,
        album.as_deref(),
        &status,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A player's `GetAll` reply shape: `a{sv}`.
    ///
    /// `VariantDict::insert` wraps each entry in the `v` D-Bus requires, which
    /// is exactly what a player sends, so the fixture uses it directly.
    fn properties(status: &str, title: &str) -> glib::Variant {
        let metadata = glib::VariantDict::new(None);
        metadata.insert("xesam:title", title);
        metadata.insert("xesam:artist", vec!["M83".to_string()]);
        let dict = glib::VariantDict::new(None);
        dict.insert("PlaybackStatus", status);
        dict.insert("Metadata", metadata.end());
        dict.end()
    }

    #[test]
    fn metadata_is_read_from_a_get_all_reply() {
        let reply = properties("Playing", "Midnight City");
        let media = media_from_properties("spotify", &reply, None).expect("media");
        assert_eq!(media.player, "spotify");
        assert_eq!(media.title, "Midnight City");
        assert_eq!(media.artist, "M83");
        assert!(media.status.playing());
    }

    #[test]
    fn a_paused_player_reports_paused() {
        let reply = properties("Paused", "Track");
        let media = media_from_properties("vlc", &reply, None).expect("media");
        assert_eq!(media.status, mpris::PlaybackStatus::Paused);
        assert_eq!(media.status.icon_name(), "media-playback-start-symbolic");
    }

    /// `GetAll` is answered by the Properties interface, not the player.
    ///
    /// The bus routes a call by its interface name, so asking the daemon's own
    /// name with the player interface is rejected with `UnknownInterface`,
    /// while the Properties interface answers. That is exactly the distinction
    /// the runtime depends on: a player-interface `GetAll` leaves the widget on
    /// "No active player" forever.
    #[gtk::test]
    fn get_all_is_answered_by_the_properties_interface() {
        // `gtk::init()` is process-global; another GTK test running in parallel
        // would race it and panic.
        let _gtk = crate::gtk_test_lock::lock();
        let Ok(connection) = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE)
        else {
            eprintln!("no session bus; skipping MPRIS interface test");
            return;
        };
        let reply = connection.call_sync(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            mpris::PROPERTIES_INTERFACE,
            "GetAll",
            Some(&("org.freedesktop.DBus",).to_variant()),
            Some(glib::VariantTy::new("(a{sv})").expect("valid type")),
            gio::DBusCallFlags::NONE,
            1000,
            gio::Cancellable::NONE,
        );
        assert!(
            reply.is_ok(),
            "the Properties interface must answer GetAll: {:?}",
            reply.err()
        );

        // The same call sent to a player interface is refused, which is what a
        // real player would answer to a mis-addressed GetAll.
        let wrong = connection.call_sync(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            mpris::PLAYER_INTERFACE,
            "GetAll",
            Some(&(mpris::PLAYER_INTERFACE,).to_variant()),
            Some(glib::VariantTy::new("(a{sv})").expect("valid type")),
            gio::DBusCallFlags::NONE,
            1000,
            gio::Cancellable::NONE,
        );
        let message = wrong.expect_err("the player interface has no GetAll");
        assert!(
            message.message().contains("UnknownInterface"),
            "expected an interface error, got {message}"
        );
    }

    #[test]
    fn a_missing_status_falls_back_to_stopped() {
        let dict = glib::VariantDict::new(None);
        dict.insert("Metadata", properties("Playing", "Track"));
        let media = media_from_properties("mpv", &dict.end(), None).expect("media");
        assert_eq!(media.status, mpris::PlaybackStatus::Stopped);
    }

    #[test]
    fn a_reply_without_metadata_still_names_the_player() {
        let dict = glib::VariantDict::new(None);
        dict.insert("PlaybackStatus", "Stopped");
        let media = media_from_properties("firefox", &dict.end(), None).expect("media");
        assert_eq!(media.player, "firefox");
        assert!(media.title.is_empty());
        assert!(!media.is_active());
        assert_eq!(
            media.subtitle(),
            "No active player",
            "no track means no subtitle"
        );
    }
}
