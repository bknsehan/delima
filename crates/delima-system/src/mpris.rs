//! MPRIS2 media metadata: pure parsing plus the D-Bus names the shell talks to.
//!
//! The shell performs the D-Bus round trip through `gio`; everything that can
//! be decided from plain values lives here so it is unit-testable without a bus.

/// Interface every MPRIS2 player implements for transport control.
pub const PLAYER_INTERFACE: &str = "org.mpris.MediaPlayer2.Player";
/// Object path every MPRIS2 player exports.
pub const OBJECT_PATH: &str = "/org/mpris/MediaPlayer2";
/// Prefix of the well-known bus name each player owns.
pub const BUS_PREFIX: &str = "org.mpris.MediaPlayer2.";
/// Signal a player emits when `PlaybackStatus` or `Metadata` changes.
pub const PROPERTIES_CHANGED: &str = "PropertiesChanged";
/// Interface carrying `PropertiesChanged`.
pub const PROPERTIES_INTERFACE: &str = "org.freedesktop.DBus.Properties";

/// Playback state reported by a player.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PlaybackStatus {
    /// The player is stopped.
    #[default]
    Stopped,
    /// The player is playing.
    Playing,
    /// The player is paused.
    Paused,
}

impl PlaybackStatus {
    /// Parses the `PlaybackStatus` property value.
    #[must_use]
    pub fn parse(value: &str) -> Self {
        match value.trim() {
            "Playing" => Self::Playing,
            "Paused" => Self::Paused,
            _ => Self::Stopped,
        }
    }

    /// Whether audio is currently advancing.
    #[must_use]
    pub fn playing(self) -> bool {
        self == Self::Playing
    }

    /// Label for the transport button's tooltip.
    #[must_use]
    pub fn action_label(self) -> &'static str {
        if self.playing() { "Pause" } else { "Play" }
    }

    /// Symbolic icon for the transport button.
    #[must_use]
    pub fn icon_name(self) -> &'static str {
        if self.playing() {
            "media-playback-pause-symbolic"
        } else {
            "media-playback-start-symbolic"
        }
    }
}

/// Transport actions the shell can send.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Transport {
    /// Toggle play/pause.
    PlayPause,
    /// Skip forward.
    Next,
    /// Skip backward.
    Previous,
}

impl Transport {
    /// The MPRIS method name.
    #[must_use]
    pub fn method(self) -> &'static str {
        match self {
            Self::PlayPause => "PlayPause",
            Self::Next => "Next",
            Self::Previous => "Previous",
        }
    }
}

/// What the media widget shows.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct MediaInfo {
    /// Player bus name, without the `org.mpris.MediaPlayer2.` prefix.
    pub player: String,
    /// Track title, empty when the player reports none.
    pub title: String,
    /// Artists joined with `, `.
    pub artist: String,
    /// Album, empty when unknown.
    pub album: String,
    /// Playback state.
    pub status: PlaybackStatus,
}

impl MediaInfo {
    /// Whether this describes a real, presentable track.
    #[must_use]
    pub fn is_active(&self) -> bool {
        !self.player.is_empty() && !self.title.is_empty()
    }

    /// Secondary line: artist, falling back to album then to the player name.
    #[must_use]
    pub fn subtitle(&self) -> String {
        if !self.artist.is_empty() {
            self.artist.clone()
        } else if !self.album.is_empty() {
            self.album.clone()
        } else if self.is_active() {
            self.player.clone()
        } else {
            "No active player".to_string()
        }
    }
}

/// Strips the MPRIS prefix from a well-known bus name.
///
/// Returns `None` for names that are not MPRIS players, including the
/// un-prefixed interface name `org.mpris.MediaPlayer2` itself.
#[must_use]
pub fn player_name(bus_name: &str) -> Option<&str> {
    let suffix = bus_name.strip_prefix(BUS_PREFIX)?;
    (!suffix.is_empty() && !suffix.contains('.')).then_some(suffix)
}

/// Whether a bus name belongs to an MPRIS2 player instance.
#[must_use]
pub fn is_player(bus_name: &str) -> bool {
    player_name(bus_name).is_some()
}

/// Joins the `xesam:artist` list, which some players send as one entry.
#[must_use]
pub fn join_artists(artists: &[String]) -> String {
    artists
        .iter()
        .map(|artist| artist.trim())
        .filter(|artist| !artist.is_empty())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Builds the widget state from the raw property values.
///
/// MPRIS players are inconsistent: some send `xesam:title` with surrounding
/// whitespace, some report no metadata at all while stopped. A player with no
/// title still yields a `MediaInfo` so the widget can say which player exists
/// without pretending a track is playing.
#[must_use]
pub fn build_media(
    bus_name: &str,
    title: Option<&str>,
    artists: &[String],
    album: Option<&str>,
    status: &str,
) -> Option<MediaInfo> {
    let player = player_name(bus_name)?.to_string();
    Some(MediaInfo {
        player,
        title: title.map(str::trim).unwrap_or_default().to_string(),
        artist: join_artists(artists),
        album: album.map(str::trim).unwrap_or_default().to_string(),
        status: PlaybackStatus::parse(status),
    })
}

/// Chooses the player the widget should follow.
///
/// A playing player always wins; otherwise the first listed one does, so the
/// widget keeps showing a paused track instead of flickering to empty.
#[must_use]
pub fn pick_player(candidates: &[MediaInfo]) -> Option<&MediaInfo> {
    candidates
        .iter()
        .find(|info| info.status.playing() && info.is_active())
        .or_else(|| candidates.iter().find(|info| info.is_active()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bus_names_resolve_to_player_short_names() {
        assert_eq!(
            player_name("org.mpris.MediaPlayer2.spotify"),
            Some("spotify")
        );
        assert_eq!(
            player_name("org.mpris.MediaPlayer2.firefox.instance_1"),
            None,
            "instance suffixes are separate names; the widget shows the player"
        );
        assert_eq!(player_name("org.mpris.MediaPlayer2"), None);
        assert_eq!(player_name("org.freedesktop.DBus"), None);
        assert!(is_player("org.mpris.MediaPlayer2.vlc"));
        assert!(!is_player("org.freedesktop.Notifications"));
    }

    #[test]
    fn playback_status_parses_every_spelling() {
        assert_eq!(PlaybackStatus::parse("Playing"), PlaybackStatus::Playing);
        assert_eq!(PlaybackStatus::parse(" Paused\n"), PlaybackStatus::Paused);
        assert_eq!(PlaybackStatus::parse("Stopped"), PlaybackStatus::Stopped);
        assert_eq!(PlaybackStatus::parse("nonsense"), PlaybackStatus::Stopped);
        assert!(PlaybackStatus::Playing.playing());
        assert_eq!(
            PlaybackStatus::Playing.icon_name(),
            "media-playback-pause-symbolic"
        );
        assert_eq!(
            PlaybackStatus::Paused.icon_name(),
            "media-playback-start-symbolic"
        );
        assert_eq!(PlaybackStatus::Paused.action_label(), "Play");
    }

    #[test]
    fn transport_methods_match_the_mpris_interface() {
        assert_eq!(Transport::PlayPause.method(), "PlayPause");
        assert_eq!(Transport::Next.method(), "Next");
        assert_eq!(Transport::Previous.method(), "Previous");
    }

    #[test]
    fn metadata_trims_and_joins_artists() {
        let media = build_media(
            "org.mpris.MediaPlayer2.spotify",
            Some("  Midnight City  "),
            &["M83".to_string(), "  ".to_string()],
            Some("Hurry Up"),
            "Playing",
        )
        .expect("player");
        assert_eq!(media.title, "Midnight City");
        assert_eq!(media.artist, "M83");
        assert_eq!(media.subtitle(), "M83");
        assert!(media.is_active());
        assert!(media.status.playing());
    }

    #[test]
    fn subtitle_falls_back_to_album_then_player() {
        let album_only = build_media(
            "org.mpris.MediaPlayer2.vlc",
            Some("Track"),
            &[],
            Some("Record"),
            "Paused",
        )
        .expect("player");
        assert_eq!(album_only.subtitle(), "Record");

        let bare = build_media(
            "org.mpris.MediaPlayer2.vlc",
            Some("Track"),
            &[],
            None,
            "Paused",
        )
        .expect("player");
        assert_eq!(bare.subtitle(), "vlc");

        let empty = MediaInfo::default();
        assert_eq!(empty.subtitle(), "No active player");
        assert!(!empty.is_active());
    }

    #[test]
    fn a_non_player_bus_name_yields_nothing() {
        assert_eq!(
            build_media(
                "org.freedesktop.Notifications",
                Some("x"),
                &[],
                None,
                "Playing"
            ),
            None
        );
    }

    #[test]
    fn the_playing_player_wins_over_a_paused_one() {
        let paused = build_media(
            "org.mpris.MediaPlayer2.a",
            Some("Paused Track"),
            &[],
            None,
            "Paused",
        )
        .expect("player");
        let playing = build_media(
            "org.mpris.MediaPlayer2.b",
            Some("Live Track"),
            &[],
            None,
            "Playing",
        )
        .expect("player");
        let candidates = [paused.clone(), playing];
        let picked = pick_player(&candidates).expect("picked");
        assert_eq!(picked.title, "Live Track");

        // With nothing playing, the first listed track still shows.
        let paused_only = [paused];
        let picked = pick_player(&paused_only).expect("picked");
        assert_eq!(picked.title, "Paused Track");

        assert_eq!(pick_player(&[]), None);
    }
}
