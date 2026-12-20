//! Launch placeholder lifecycle for shell-initiated launches.
//!
//! The compositor renders the centered Tupai card and morphs it into the real
//! window; this module owns the launch attempt tokens, the 200 ms timing gate,
//! the timeout cleanup, and the early-map cancellation rules. Keeping the state
//! machine GTK-free makes every timing edge directly unit-testable.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use tupai::WindowAnimation;

/// Card dimensions shared with the compositor.
pub const CARD_WIDTH: i32 = 136;
/// Card height shared with the compositor.
pub const CARD_HEIGHT: i32 = 100;
/// Delay before a waiting launch shows its placeholder card.
pub const SHOW_DELAY: Duration = Duration::from_millis(200);
/// Maximum time a launch may wait without a mapped window.
pub const TIMEOUT: Duration = Duration::from_secs(12);
/// Card-to-window morph duration.
pub const MORPH_DURATION: Duration = Duration::from_millis(180);

/// Lifecycle phase of one launch attempt.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Phase {
    /// Still inside the 200 ms timing gate.
    Waiting,
    /// The gate elapsed and the card is on screen waiting for a window.
    Showing,
    /// The window mapped; the card is morphing/fading out.
    Morphing,
}

/// One tracked launch attempt.
#[derive(Clone, Debug)]
pub struct PendingLaunch {
    /// Unique launch token shared with the compositor.
    pub token: u64,
    /// Desktop entry id or program id.
    pub app_id: String,
    /// Human-readable app name.
    pub name: String,
    /// Icon hint sent to the compositor (temporary pixel path or icon name).
    pub icon: String,
    /// Temporary 72x72 RGBA icon file this launch owns, if any.
    pub icon_file: Option<PathBuf>,
    /// Target workspace (`1..=count`).
    pub workspace: usize,
    /// Launch start instant.
    pub started: Instant,
    /// Current lifecycle phase.
    pub phase: Phase,
    /// When the morph started, if mapped.
    pub morph_started: Option<Instant>,
}

impl PendingLaunch {
    /// Time since the launch attempt started.
    #[must_use]
    pub fn elapsed(&self, now: Instant) -> Duration {
        now.saturating_duration_since(self.started)
    }

    /// Whether the card should be visible at `now`.
    #[must_use]
    pub fn visible(&self, now: Instant) -> bool {
        self.phase != Phase::Waiting || self.elapsed(now) >= SHOW_DELAY
    }
}

/// Result of a window mapping for a launch token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MapOutcome {
    /// The window mapped before the 200 ms gate: no placeholder ever showed.
    CancelledBeforeShow(Option<PathBuf>),
    /// The placeholder was visible and now morphs into the window.
    Morphing {
        /// Morph duration (`0` when motion is off).
        duration: Duration,
    },
    /// Motion is off/reduced: the handoff is instant.
    Finished(Option<PathBuf>),
    /// The token was already gone (cancelled/timed out).
    Unknown,
}

/// Timer events the shell reacts to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// The 200 ms gate elapsed; the compositor may show the card.
    Show(u64),
    /// The launch waited too long; send `LaunchCancelled` and clean up.
    Timeout {
        /// Timed-out token.
        token: u64,
        /// Temporary icon file to unlink, if any.
        icon_file: Option<PathBuf>,
    },
    /// The morph finished and the token is fully retired.
    MorphFinished {
        /// Finished token.
        token: u64,
        /// Temporary icon file to unlink, if any.
        icon_file: Option<PathBuf>,
    },
}

/// Pure launch-attempt coordinator.
#[derive(Debug)]
pub struct LaunchPlaceholders {
    next_token: u64,
    entries: Vec<PendingLaunch>,
    animation: WindowAnimation,
    reduced_motion: bool,
}

impl LaunchPlaceholders {
    /// Creates an empty coordinator using the active animation policy.
    #[must_use]
    pub fn new(animation: WindowAnimation, reduced_motion: bool) -> Self {
        Self {
            next_token: 0,
            entries: Vec::new(),
            animation,
            reduced_motion,
        }
    }

    /// Updates the motion policy.
    pub fn set_motion(&mut self, animation: WindowAnimation, reduced_motion: bool) {
        self.animation = animation;
        self.reduced_motion = reduced_motion;
        if !self.motion_enabled() {
            // Motion was just disabled: any in-flight morph retires now.
            for entry in &mut self.entries {
                if entry.phase == Phase::Morphing {
                    entry.morph_started = Some(Instant::now());
                }
            }
        }
    }

    /// Whether motion is enabled (animation style is not `Off` and reduced
    /// motion is not requested).
    #[must_use]
    pub fn motion_enabled(&self) -> bool {
        self.animation.animates() && !self.reduced_motion
    }

    /// Allocates a token for a launch attempt starting at `now`.
    pub fn begin_at(
        &mut self,
        app_id: impl Into<String>,
        name: impl Into<String>,
        icon: impl Into<String>,
        workspace: usize,
        now: Instant,
    ) -> u64 {
        self.next_token = self.next_token.wrapping_add(1).max(1);
        let token = self.next_token;
        self.entries.push(PendingLaunch {
            token,
            app_id: app_id.into(),
            name: name.into(),
            icon: icon.into(),
            icon_file: None,
            workspace,
            started: now,
            phase: Phase::Waiting,
            morph_started: None,
        });
        token
    }

    /// Allocates a token starting at the current instant.
    pub fn begin(
        &mut self,
        app_id: impl Into<String>,
        name: impl Into<String>,
        icon: impl Into<String>,
        workspace: usize,
    ) -> u64 {
        self.begin_at(app_id, name, icon, workspace, Instant::now())
    }

    /// Records the temporary icon file and the icon hint sent to the compositor.
    pub fn set_icon(&mut self, token: u64, hint: String, icon_file: Option<PathBuf>) -> bool {
        let Some(entry) = self.entries.iter_mut().find(|entry| entry.token == token) else {
            return false;
        };
        entry.icon = hint;
        entry.icon_file = icon_file;
        true
    }

    /// Drops one launch attempt, returning it for temporary-file cleanup.
    pub fn cancel(&mut self, token: u64) -> Option<PendingLaunch> {
        let index = self
            .entries
            .iter()
            .position(|entry| entry.token == token)?;
        Some(self.entries.remove(index))
    }

    /// Removes every attempt matching `app_id`, returning them for cleanup.
    pub fn cancel_app(&mut self, app_id: &str) -> Vec<PendingLaunch> {
        let mut removed = Vec::new();
        self.entries.retain(|entry| {
            let matches = !app_id.trim().is_empty()
                && (entry.app_id.eq_ignore_ascii_case(app_id)
                    || delima_ipc::app_ids_match(&entry.app_id, app_id));
            if matches {
                removed.push(entry.clone());
                false
            } else {
                true
            }
        });
        removed
    }

    /// Handles the matching window committing its first fitted buffer.
    pub fn on_mapped(&mut self, token: u64, now: Instant) -> MapOutcome {
        let Some(index) = self
            .entries
            .iter()
            .position(|entry| entry.token == token)
        else {
            return MapOutcome::Unknown;
        };
        let elapsed = self.entries[index].elapsed(now);
        if elapsed < SHOW_DELAY {
            // Fast window: never flash a placeholder.
            let removed = self.entries.remove(index);
            return MapOutcome::CancelledBeforeShow(removed.icon_file);
        }
        if !self.motion_enabled() {
            let mut removed = self.entries.remove(index);
            return MapOutcome::Finished(removed.icon_file.take());
        }
        self.entries[index].phase = Phase::Morphing;
        self.entries[index].morph_started = Some(now);
        MapOutcome::Morphing {
            duration: MORPH_DURATION,
        }
    }

    /// Advances timers, emitting show/timeout/morph-finished events.
    pub fn tick(&mut self, now: Instant) -> Vec<Event> {
        let mut events = Vec::new();
        let motion_enabled = self.motion_enabled();
        let mut index = 0;
        while index < self.entries.len() {
            let entry = &mut self.entries[index];
            let elapsed = now.saturating_duration_since(entry.started);
            if elapsed >= TIMEOUT {
                let removed = self.entries.remove(index);
                events.push(Event::Timeout {
                    token: removed.token,
                    icon_file: removed.icon_file,
                });
                continue;
            }
            match entry.phase {
                Phase::Waiting => {
                    if elapsed >= SHOW_DELAY {
                        entry.phase = Phase::Showing;
                        events.push(Event::Show(entry.token));
                    }
                }
                Phase::Showing => {}
                Phase::Morphing => {
                    let duration = if motion_enabled {
                        MORPH_DURATION
                    } else {
                        Duration::ZERO
                    };
                    let finished = entry
                        .morph_started
                        .is_none_or(|started| now.saturating_duration_since(started) >= duration);
                    if finished {
                        let removed = self.entries.remove(index);
                        events.push(Event::MorphFinished {
                            token: removed.token,
                            icon_file: removed.icon_file,
                        });
                        continue;
                    }
                }
            }
            index += 1;
        }
        events
    }

    /// Earliest future deadline that needs a timer tick, or `None` at rest.
    #[must_use]
    pub fn next_deadline(&self, now: Instant) -> Option<Instant> {
        let mut earliest: Option<Instant> = None;
        let mut consider = |deadline: Instant| {
            earliest = Some(match earliest {
                Some(current) => current.min(deadline),
                None => deadline,
            });
        };
        for entry in &self.entries {
            match entry.phase {
                Phase::Waiting => {
                    let show = entry.started + SHOW_DELAY;
                    if show > now {
                        consider(show);
                    } else {
                        consider(now);
                    }
                    consider(entry.started + TIMEOUT);
                }
                Phase::Showing => consider(entry.started + TIMEOUT),
                Phase::Morphing => {
                    let duration = if self.motion_enabled() {
                        MORPH_DURATION
                    } else {
                        Duration::ZERO
                    };
                    let end = entry.morph_started.unwrap_or(entry.started) + duration;
                    consider(end.max(now));
                }
            }
        }
        earliest
    }

    /// Borrow all tracked attempts in creation order.
    #[must_use]
    pub fn entries(&self) -> &[PendingLaunch] {
        &self.entries
    }

    /// Look up one attempt by token.
    #[must_use]
    pub fn get(&self, token: u64) -> Option<&PendingLaunch> {
        self.entries.iter().find(|entry| entry.token == token)
    }

    /// Number of tracked attempts.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether no launch attempt is tracked.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn at(base: Instant, millis: u64) -> Instant {
        base + Duration::from_millis(millis)
    }

    #[test]
    fn placeholder_waits_for_the_200ms_gate() {
        let base = Instant::now();
        let mut state = LaunchPlaceholders::new(WindowAnimation::Smooth, false);
        let token = state.begin_at("firefox", "Firefox", "firefox", 1, base);
        assert!(!state.get(token).expect("tracked").visible(at(base, 199)));
        assert!(state.tick(at(base, 199)).is_empty());
        assert_eq!(state.get(token).expect("tracked").phase, Phase::Waiting);
        assert_eq!(state.tick(at(base, 200)), vec![Event::Show(token)]);
        assert_eq!(state.get(token).expect("tracked").phase, Phase::Showing);
        assert!(state.get(token).expect("tracked").visible(at(base, 200)));
    }

    #[test]
    fn an_early_map_cancels_the_placeholder_without_showing() {
        let base = Instant::now();
        let mut state = LaunchPlaceholders::new(WindowAnimation::Smooth, false);
        let token = state.begin_at("firefox", "Firefox", "firefox", 1, base);
        assert_eq!(
            state.on_mapped(token, at(base, 150)),
            MapOutcome::CancelledBeforeShow(None)
        );
        assert!(state.is_empty(), "the launch token is retired");
        assert!(state.tick(at(base, 500)).is_empty(), "no card was ever shown");
    }

    #[test]
    fn a_map_after_the_gate_starts_the_180ms_morph() {
        let base = Instant::now();
        let mut state = LaunchPlaceholders::new(WindowAnimation::Smooth, false);
        let token = state.begin_at("firefox", "Firefox", "firefox", 1, base);
        let _ = state.tick(at(base, 200));
        let outcome = state.on_mapped(token, at(base, 260));
        assert_eq!(
            outcome,
            MapOutcome::Morphing {
                duration: MORPH_DURATION
            }
        );
        assert!((150..=200).contains(&(MORPH_DURATION.as_millis() as u32)));
        assert_eq!(state.get(token).expect("morphing").phase, Phase::Morphing);
        assert!(state.tick(at(base, 439)).is_empty(), "179ms is not done");
        assert_eq!(
            state.tick(at(base, 440)),
            vec![Event::MorphFinished {
                token,
                icon_file: None
            }]
        );
        assert!(state.is_empty());
    }

    #[test]
    fn timeout_cleans_up_a_waiting_launch() {
        let base = Instant::now();
        let mut state = LaunchPlaceholders::new(WindowAnimation::Smooth, false);
        let token = state.begin_at("firefox", "Firefox", "firefox", 1, base);
        let _ = state.tick(at(base, 200));
        let events = state.tick(base + TIMEOUT);
        assert_eq!(
            events,
            vec![Event::Timeout {
                token,
                icon_file: None
            }]
        );
        assert!(state.is_empty());
        assert_eq!(state.next_deadline(base + TIMEOUT), None);
    }

    #[test]
    fn concurrent_launches_keep_independent_tokens() {
        let base = Instant::now();
        let mut state = LaunchPlaceholders::new(WindowAnimation::Smooth, false);
        let first = state.begin_at("firefox", "Firefox", "firefox", 1, base);
        let second = state.begin_at("nautilus", "Files", "folder", 2, at(base, 50));
        assert_ne!(first, second);
        assert_eq!(
            state.tick(at(base, 210)),
            vec![Event::Show(first)]
        );
        assert_eq!(
            state.tick(at(base, 250)),
            vec![Event::Show(second)]
        );
        // Mapping the first leaves the second visible and waiting.
        assert_eq!(
            state.on_mapped(first, at(base, 300)),
            MapOutcome::Morphing {
                duration: MORPH_DURATION
            }
        );
        assert_eq!(state.get(first).expect("first").phase, Phase::Morphing);
        assert_eq!(state.get(second).expect("second").phase, Phase::Showing);
        // Cancelling the second retires only its token.
        assert!(state.cancel(second).is_some());
        assert!(state.get(second).is_none());
        assert!(state.get(first).is_some());
    }

    #[test]
    fn animation_off_keeps_the_static_placeholder_but_skips_the_morph() {
        let base = Instant::now();
        let mut state = LaunchPlaceholders::new(WindowAnimation::Off, false);
        assert!(!state.motion_enabled());
        let token = state.begin_at("firefox", "Firefox", "firefox", 1, base);
        // The gate and timeout still apply; only pulsing/morph are disabled.
        assert_eq!(state.tick(at(base, 200)), vec![Event::Show(token)]);
        assert_eq!(state.get(token).expect("showing").phase, Phase::Showing);
        assert_eq!(
            state.on_mapped(token, at(base, 320)),
            MapOutcome::Finished(None)
        );
        assert!(state.is_empty());
        assert_eq!(state.next_deadline(at(base, 320)), None);
    }

    #[test]
    fn reduced_motion_behaves_like_animation_off() {
        let base = Instant::now();
        let mut state = LaunchPlaceholders::new(WindowAnimation::Bouncy, true);
        assert!(!state.motion_enabled());
        let token = state.begin_at("firefox", "Firefox", "firefox", 1, base);
        let _ = state.tick(at(base, 200));
        assert_eq!(
            state.on_mapped(token, at(base, 300)),
            MapOutcome::Finished(None)
        );
    }

    #[test]
    fn early_cancel_and_timeout_return_temp_icon_files_for_cleanup() {
        let base = Instant::now();
        let mut state = LaunchPlaceholders::new(WindowAnimation::Smooth, false);
        let token = state.begin_at("firefox", "Firefox", "firefox", 1, base);
        let file = PathBuf::from("/tmp/delima-launch-icon-test.rgba");
        assert!(state.set_icon(token, "firefox".into(), Some(file.clone())));
        assert_eq!(state.cancel(token).and_then(|entry| entry.icon_file), Some(file.clone()));

        let token = state.begin_at("firefox", "Firefox", "firefox", 1, base);
        assert!(state.set_icon(token, "firefox".into(), Some(file.clone())));
        let events = state.tick(base + TIMEOUT);
        assert_eq!(
            events,
            vec![Event::Timeout {
                token,
                icon_file: Some(file)
            }]
        );
    }

    #[test]
    fn next_deadline_tracks_the_gate_timeout_and_morph() {
        let base = Instant::now();
        let mut state = LaunchPlaceholders::new(WindowAnimation::Smooth, false);
        let token = state.begin_at("firefox", "Firefox", "firefox", 1, base);
        assert_eq!(state.next_deadline(base), Some(at(base, 200)));
        let _ = state.tick(at(base, 200));
        assert_eq!(state.next_deadline(at(base, 200)), Some(base + TIMEOUT));
        let _ = state.on_mapped(token, at(base, 300));
        assert_eq!(state.next_deadline(at(base, 300)), Some(at(base, 480)));
    }
}
