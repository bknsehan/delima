//! Playback model: transport state, timestamps, speed and volume clamping.
//!
//! GTK only supplies the media stream; every rule that can be decided from
//! plain values lives here so it is unit-testable without a display or sink.

/// Selectable playback speeds, slowest first.
pub const SPEED_STEPS: [f64; 5] = [0.5, 1.0, 1.25, 1.5, 2.0];
/// Lowest accepted playback speed.
pub const MIN_SPEED: f64 = 0.5;
/// Highest accepted playback speed.
pub const MAX_SPEED: f64 = 2.0;
/// Lowest accepted volume.
pub const MIN_VOLUME: f64 = 0.0;
/// Highest accepted volume.
pub const MAX_VOLUME: f64 = 1.0;

/// Transport state exposed by the player and MPRIS.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PlaybackStatus {
    /// Nothing is playing.
    #[default]
    Stopped,
    /// Playback is advancing.
    Playing,
    /// Playback is paused at the current position.
    Paused,
}

impl PlaybackStatus {
    /// MPRIS `PlaybackStatus` spelling.
    #[must_use]
    pub fn as_mpris(self) -> &'static str {
        match self {
            Self::Playing => "Playing",
            Self::Paused => "Paused",
            Self::Stopped => "Stopped",
        }
    }

    /// Parses an MPRIS `PlaybackStatus` value.
    #[must_use]
    pub fn parse(value: &str) -> Self {
        match value.trim() {
            "Playing" => Self::Playing,
            "Paused" => Self::Paused,
            _ => Self::Stopped,
        }
    }

    /// Whether playback is currently advancing.
    #[must_use]
    pub fn playing(self) -> bool {
        self == Self::Playing
    }
}

/// Clamps a playback speed to the supported range; non-finite values become 1×.
#[must_use]
pub fn clamp_speed(speed: f64) -> f64 {
    if !speed.is_finite() {
        return 1.0;
    }
    speed.clamp(MIN_SPEED, MAX_SPEED)
}

/// Formats a speed as a compact selector label (`0.5x`, `1x`, `1.25x`, `2x`).
#[must_use]
pub fn speed_label(speed: f64) -> String {
    let speed = clamp_speed(speed);
    if (speed.fract()).abs() < 1e-9 {
        format!("{}x", speed as i64)
    } else {
        let text = format!("{speed:.2}");
        let trimmed = text.trim_end_matches('0').trim_end_matches('.');
        format!("{trimmed}x")
    }
}

/// Index of the selector step closest to `speed`.
#[must_use]
pub fn speed_index(speed: f64) -> usize {
    let speed = clamp_speed(speed);
    SPEED_STEPS
        .iter()
        .enumerate()
        .min_by(|(_, a), (_, b)| {
            (*a - speed)
                .abs()
                .partial_cmp(&(*b - speed).abs())
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .map(|(index, _)| index)
        .unwrap_or(0)
}

/// Selector step at `index`, clamped to the table bounds.
#[must_use]
pub fn speed_from_index(index: usize) -> f64 {
    SPEED_STEPS
        .get(index)
        .copied()
        .unwrap_or(SPEED_STEPS[0])
}

/// Clamps volume to `0.0..=1.0`; non-finite values become 0.
#[must_use]
pub fn clamp_volume(volume: f64) -> f64 {
    if !volume.is_finite() {
        return MIN_VOLUME;
    }
    volume.clamp(MIN_VOLUME, MAX_VOLUME)
}

/// Formats milliseconds as tabular `mm:ss`; negative or unknown values show `00:00`.
#[must_use]
pub fn format_timestamp(ms: i64) -> String {
    let seconds = ms.max(0) / 1000;
    format!("{:02}:{:02}", seconds / 60, seconds % 60)
}

/// Formats the transport clock as `mm:ss / mm:ss`.
#[must_use]
pub fn format_time_pair(position_ms: i64, duration_ms: i64) -> String {
    format!(
        "{} / {}",
        format_timestamp(position_ms),
        format_timestamp(duration_ms)
    )
}

/// Full playback state shared between the window, MPRIS and tests.
#[derive(Clone, Debug, PartialEq)]
pub struct PlayerState {
    status: PlaybackStatus,
    speed: f64,
    volume: f64,
    muted: bool,
    position_ms: i64,
    duration_ms: i64,
    has_video: bool,
    seekable: bool,
    error: Option<String>,
}

impl Default for PlayerState {
    fn default() -> Self {
        Self {
            status: PlaybackStatus::Stopped,
            speed: 1.0,
            volume: 1.0,
            muted: false,
            position_ms: 0,
            duration_ms: 0,
            has_video: false,
            seekable: false,
            error: None,
        }
    }
}

impl PlayerState {
    /// Fresh state with default speed, full volume and no error.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Current transport status.
    #[must_use]
    pub fn status(&self) -> PlaybackStatus {
        self.status
    }

    /// Whether playback is advancing.
    #[must_use]
    pub fn is_playing(&self) -> bool {
        self.status == PlaybackStatus::Playing
    }

    /// Current playback speed.
    #[must_use]
    pub fn speed(&self) -> f64 {
        self.speed
    }

    /// Current volume before mute.
    #[must_use]
    pub fn volume(&self) -> f64 {
        self.volume
    }

    /// Whether audio is muted.
    #[must_use]
    pub fn muted(&self) -> bool {
        self.muted
    }

    /// Volume actually heard, accounting for mute.
    #[must_use]
    pub fn effective_volume(&self) -> f64 {
        if self.muted { 0.0 } else { self.volume }
    }

    /// Current position in milliseconds.
    #[must_use]
    pub fn position_ms(&self) -> i64 {
        self.position_ms
    }

    /// Known duration in milliseconds, or 0 when unknown.
    #[must_use]
    pub fn duration_ms(&self) -> i64 {
        self.duration_ms
    }

    /// Whether the stream reports video.
    #[must_use]
    pub fn has_video(&self) -> bool {
        self.has_video
    }

    /// Whether the stream can seek.
    #[must_use]
    pub fn seekable(&self) -> bool {
        self.seekable
    }

    /// Decode error message, if the current track failed.
    #[must_use]
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Resets per-track fields, keeping user speed, volume and mute settings.
    pub fn begin_track(&mut self) {
        self.status = PlaybackStatus::Stopped;
        self.position_ms = 0;
        self.duration_ms = 0;
        self.has_video = false;
        self.seekable = false;
        self.error = None;
    }

    /// Marks the stream as playing.
    pub fn play(&mut self) {
        self.error = None;
        self.status = PlaybackStatus::Playing;
    }

    /// Marks the stream as paused.
    pub fn pause(&mut self) {
        if self.error.is_none() {
            self.status = PlaybackStatus::Paused;
        }
    }

    /// Stops playback and rewinds to the start.
    pub fn stop(&mut self) {
        self.status = PlaybackStatus::Stopped;
        self.position_ms = 0;
    }

    /// Toggles play/pause, returning the resulting status.
    pub fn toggle_play_pause(&mut self) -> PlaybackStatus {
        match self.status {
            PlaybackStatus::Playing => {
                self.pause();
            }
            PlaybackStatus::Paused | PlaybackStatus::Stopped => {
                self.play();
            }
        }
        self.status
    }

    /// Applies prepared stream properties from the media backend.
    pub fn prepared(&mut self, has_video: bool, seekable: bool, duration_ms: i64) {
        self.has_video = has_video;
        self.seekable = seekable;
        if duration_ms > 0 {
            self.duration_ms = duration_ms;
        }
        if self.position_ms > self.duration_ms && self.duration_ms > 0 {
            self.position_ms = self.duration_ms;
        }
        self.error = None;
    }

    /// Updates stream capabilities without touching the position.
    pub fn set_stream_properties(&mut self, has_video: bool, seekable: bool) {
        self.has_video = has_video;
        self.seekable = seekable;
    }

    /// Updates the known duration from the stream.
    pub fn set_duration(&mut self, duration_ms: i64) {
        if duration_ms > 0 {
            self.duration_ms = duration_ms;
            if self.position_ms > duration_ms {
                self.position_ms = duration_ms;
            }
        }
    }

    /// Updates the current position from the stream, clamped to the duration.
    pub fn set_position(&mut self, position_ms: i64) {
        let upper = if self.duration_ms > 0 {
            self.duration_ms
        } else {
            i64::MAX
        };
        self.position_ms = position_ms.clamp(0, upper);
    }

    /// Seeks to an absolute position and returns the clamped value.
    pub fn seek_to(&mut self, position_ms: i64) -> i64 {
        self.set_position(position_ms);
        self.position_ms
    }

    /// Seeks relative to the current position and returns the new position.
    pub fn seek_by(&mut self, delta_ms: i64) -> i64 {
        self.seek_to(self.position_ms.saturating_add(delta_ms))
    }

    /// Sets playback speed, clamped to the supported range.
    pub fn set_speed(&mut self, speed: f64) {
        self.speed = clamp_speed(speed);
    }

    /// Sets volume, clamped to `0.0..=1.0`.
    pub fn set_volume(&mut self, volume: f64) {
        self.volume = clamp_volume(volume);
    }

    /// Sets the muted flag.
    pub fn set_muted(&mut self, muted: bool) {
        self.muted = muted;
    }

    /// Flips mute and returns the new state.
    pub fn toggle_muted(&mut self) -> bool {
        self.muted = !self.muted;
        self.muted
    }

    /// Enters the decode-error state.
    pub fn fail(&mut self, message: impl Into<String>) {
        self.error = Some(message.into());
        self.status = PlaybackStatus::Stopped;
    }

    /// Clears a previous decode error.
    pub fn clear_error(&mut self) {
        self.error = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps_render_tabular_mm_ss() {
        assert_eq!(format_timestamp(-25), "00:00");
        assert_eq!(format_timestamp(0), "00:00");
        assert_eq!(format_timestamp(999), "00:00");
        assert_eq!(format_timestamp(1000), "00:01");
        assert_eq!(format_timestamp(83_000), "01:23");
        assert_eq!(format_timestamp(600_000), "10:00");
        assert_eq!(format_timestamp(3_600_000), "60:00");
        assert_eq!(format_time_pair(83_000, 245_000), "01:23 / 04:05");
        assert_eq!(format_time_pair(-1, 0), "00:00 / 00:00");
    }

    #[test]
    fn speed_clamps_and_formats_selector_labels() {
        assert_eq!(clamp_speed(0.1), MIN_SPEED);
        assert_eq!(clamp_speed(5.0), MAX_SPEED);
        assert_eq!(clamp_speed(f64::NAN), 1.0);
        assert_eq!(clamp_speed(f64::INFINITY), 1.0);
        assert_eq!(clamp_speed(1.25), 1.25);

        assert_eq!(speed_label(0.5), "0.5x");
        assert_eq!(speed_label(1.0), "1x");
        assert_eq!(speed_label(1.25), "1.25x");
        assert_eq!(speed_label(1.5), "1.5x");
        assert_eq!(speed_label(2.0), "2x");
        assert_eq!(speed_label(10.0), "2x");

        for (index, speed) in SPEED_STEPS.iter().enumerate() {
            assert_eq!(speed_index(*speed), index);
            assert_eq!(speed_from_index(index), *speed);
        }
        assert_eq!(speed_index(10.0), SPEED_STEPS.len() - 1);
        assert_eq!(speed_from_index(99), SPEED_STEPS[0]);
    }

    #[test]
    fn volume_clamps_and_mute_affects_effective_volume() {
        assert_eq!(clamp_volume(-1.0), 0.0);
        assert_eq!(clamp_volume(2.0), 1.0);
        assert_eq!(clamp_volume(f64::NAN), 0.0);
        let mut state = PlayerState::new();
        state.set_volume(0.4);
        assert_eq!(state.effective_volume(), 0.4);
        assert!(state.toggle_muted());
        assert_eq!(state.effective_volume(), 0.0);
        assert_eq!(state.volume(), 0.4);
        state.set_muted(false);
        assert_eq!(state.effective_volume(), 0.4);
    }

    #[test]
    fn transport_transitions_and_seek_clamping() {
        let mut state = PlayerState::new();
        state.set_speed(10.0);
        assert_eq!(state.speed(), 2.0);

        state.begin_track();
        state.play();
        assert_eq!(state.status(), PlaybackStatus::Playing);
        state.prepared(true, true, 120_000);
        assert!(state.has_video());
        assert!(state.seekable());
        assert_eq!(state.duration_ms(), 120_000);

        assert_eq!(state.seek_to(-500), 0);
        assert_eq!(state.seek_to(30_000), 30_000);
        assert_eq!(state.seek_by(95_000), 120_000);
        assert_eq!(state.seek_by(-15_000), 105_000);

        state.set_position(2_000);
        state.pause();
        assert_eq!(state.status(), PlaybackStatus::Paused);
        assert_eq!(state.position_ms(), 2_000);
        assert_eq!(state.toggle_play_pause(), PlaybackStatus::Playing);
        state.stop();
        assert_eq!(state.status(), PlaybackStatus::Stopped);
        assert_eq!(state.position_ms(), 0);
        // Speed and volume survive track changes.
        assert_eq!(state.speed(), 2.0);
        assert_eq!(state.volume(), 1.0);
    }

    #[test]
    fn errors_are_reported_and_cleared_for_the_next_track() {
        let mut state = PlayerState::new();
        state.begin_track();
        state.play();
        state.fail("no decoder for this stream");
        assert_eq!(state.status(), PlaybackStatus::Stopped);
        assert_eq!(state.error(), Some("no decoder for this stream"));
        state.pause();
        assert_eq!(state.status(), PlaybackStatus::Stopped);

        state.begin_track();
        assert_eq!(state.error(), None);
        state.play();
        assert_eq!(state.status(), PlaybackStatus::Playing);
    }

    #[test]
    fn playback_status_round_trips_mpris_spellings() {
        for status in [
            PlaybackStatus::Stopped,
            PlaybackStatus::Playing,
            PlaybackStatus::Paused,
        ] {
            assert_eq!(PlaybackStatus::parse(status.as_mpris()), status);
        }
        assert_eq!(PlaybackStatus::parse("nonsense"), PlaybackStatus::Stopped);
        assert!(PlaybackStatus::Playing.playing());
        assert!(!PlaybackStatus::Paused.playing());
    }
}
