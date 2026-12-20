//! Streaming observation of the escape sequences `alacritty_terminal` ignores:
//! `OSC 7` (current working directory) and `OSC 133` (shell prompt marks).
//!
//! The bytes are still fed to the terminal engine untouched; this scanner only
//! reads them on the way past, so a partially received sequence can never
//! corrupt the screen. State is kept across reads, because a single OSC may be
//! split over several PTY chunks.

use std::path::PathBuf;

/// One `OSC 133` mark.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PromptMark {
    /// `A`: a new prompt is starting.
    PromptStart,
    /// `B`: the user is typing a command.
    CommandStart,
    /// `C`: the command started producing output.
    OutputStart,
    /// `D`: the command finished, with its exit status when the shell sent one.
    Finished(Option<i32>),
}

/// What the scanner extracted from the byte stream.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum OscEvent {
    /// `OSC 7`: the shell changed directory.
    Cwd(PathBuf),
    /// `OSC 133`: a prompt mark.
    Prompt(PromptMark),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum State {
    Ground,
    Escape,
    Osc,
    /// Saw `ESC` inside an OSC: an immediate `\` terminates it.
    OscEscape,
}

/// Incremental scanner for `OSC 7` and `OSC 133`.
///
/// Bytes are only buffered while an OSC is open, and the buffer is capped: an
/// unterminated OSC (garbage, or a very long title) is dropped instead of
/// growing without bound.
#[derive(Debug)]
pub struct OscScanner {
    state: State,
    buffer: Vec<u8>,
    /// Offset inside the current chunk where the open OSC started.
    start: usize,
    events: Vec<(usize, OscEvent)>,
}

impl Default for OscScanner {
    fn default() -> Self {
        Self::new()
    }
}

impl OscScanner {
    /// Longest OSC payload that is still considered valid.
    pub const MAX_PAYLOAD: usize = 8192;

    /// Creates an idle scanner.
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: State::Ground,
            buffer: Vec::new(),
            start: 0,
            events: Vec::new(),
        }
    }

    /// Feeds a chunk of PTY output.
    ///
    /// Events are recorded with the byte offset of their terminator, which is
    /// what lets the caller feed the engine up to each mark in turn. A mark is
    /// only meaningful next to the cursor position it arrived at; collecting
    /// them after the whole chunk would place every prompt at the final line.
    pub fn scan(&mut self, bytes: &[u8]) {
        for (index, &byte) in bytes.iter().enumerate() {
            self.step(byte, index);
        }
    }

    /// Takes the events collected so far, with their byte offsets.
    pub fn drain(&mut self) -> Vec<(usize, OscEvent)> {
        std::mem::take(&mut self.events)
    }

    /// Takes just the events, dropping the offsets.
    pub fn drain_events(&mut self) -> Vec<OscEvent> {
        self.drain().into_iter().map(|(_, event)| event).collect()
    }

    fn step(&mut self, byte: u8, offset: usize) {
        const ESC: u8 = 0x1b;
        const BEL: u8 = 0x07;
        const C1_OSC: u8 = 0x9d;
        const C1_ST: u8 = 0x9c;

        match self.state {
            State::Ground => {
                if byte == ESC {
                    self.state = State::Escape;
                } else if byte == C1_OSC {
                    self.begin_osc(offset);
                }
            }
            State::Escape => {
                if byte == b']' {
                    self.begin_osc(offset);
                } else {
                    // Not an OSC (CSI, charset selection, ...): ignore it.
                    self.state = State::Ground;
                }
            }
            State::Osc => {
                if byte == BEL || byte == C1_ST {
                    self.finish_osc(offset);
                } else if byte == ESC {
                    self.state = State::OscEscape;
                } else {
                    self.push(byte);
                }
            }
            State::OscEscape => {
                if byte == b'\\' {
                    self.finish_osc(offset);
                } else {
                    // A bare ESC inside an OSC aborts it; the new byte may
                    // start another sequence, so re-examine it in ground state.
                    self.buffer.clear();
                    self.state = State::Ground;
                    self.step(byte, offset);
                }
            }
        }
    }

    fn begin_osc(&mut self, offset: usize) {
        self.buffer.clear();
        self.start = offset;
        self.state = State::Osc;
    }

    fn push(&mut self, byte: u8) {
        if self.buffer.len() < Self::MAX_PAYLOAD {
            self.buffer.push(byte);
        } else {
            // Give up on an oversized payload; the terminator still ends it.
            self.state = State::Osc;
        }
    }

    fn finish_osc(&mut self, offset: usize) {
        self.state = State::Ground;
        if let Some(event) = parse_osc(&self.buffer) {
            self.events.push((offset, event));
        }
        self.buffer.clear();
    }
}

/// Parses one complete OSC payload (the bytes between `ESC ]` and the
/// terminator).
fn parse_osc(payload: &[u8]) -> Option<OscEvent> {
    let (code, rest) = split_code(payload)?;
    match code {
        7 => parse_file_uri(std::str::from_utf8(rest).ok()?).map(OscEvent::Cwd),
        133 => parse_prompt_mark(rest).map(OscEvent::Prompt),
        _ => None,
    }
}

fn split_code(payload: &[u8]) -> Option<(u32, &[u8])> {
    let separator = payload.iter().position(|&byte| byte == b';')?;
    let code = std::str::from_utf8(&payload[..separator])
        .ok()?
        .trim()
        .parse()
        .ok()?;
    Some((code, &payload[separator + 1..]))
}

/// Parses the body of `OSC 133`, e.g. `A`, `B`, `C`, `D;0` or `A;aid=7`.
fn parse_prompt_mark(rest: &[u8]) -> Option<PromptMark> {
    let text = std::str::from_utf8(rest).ok()?.trim();
    let mut fields = text.split(';');
    let kind = fields.next()?.trim();
    match kind {
        "A" => Some(PromptMark::PromptStart),
        "B" => Some(PromptMark::CommandStart),
        "C" => Some(PromptMark::OutputStart),
        "D" => {
            let status = fields
                .next()
                .and_then(|value| value.trim().parse::<i32>().ok());
            Some(PromptMark::Finished(status))
        }
        _ => None,
    }
}

/// Converts an `OSC 7` payload (`file://host/path`) into a filesystem path.
///
/// `localhost` and an empty host both mean "this machine". Percent escapes are
/// decoded so a directory with spaces survives the round trip.
#[must_use]
pub fn parse_file_uri(uri: &str) -> Option<PathBuf> {
    let uri = uri.trim();
    let rest = uri.strip_prefix("file://")?;
    // The authority ends at the first `/`; everything after it is the path.
    let (host, path) = match rest.find('/') {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, ""),
    };
    if !host.is_empty() && !host.eq_ignore_ascii_case("localhost") {
        // A remote host's path is not reachable locally; keep the path only
        // when it is absolute, which is the common single-machine case.
        if !path.starts_with('/') {
            return None;
        }
    }
    if path.is_empty() {
        return None;
    }
    Some(PathBuf::from(percent_decode(path)?))
}

/// Decodes `%XX` escapes, rejecting malformed ones.
fn percent_decode(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' => {
                let high = hex_value(*bytes.get(index + 1)?)?;
                let low = hex_value(*bytes.get(index + 2)?)?;
                out.push(high << 4 | low);
                index += 3;
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Tracks `OSC 133` prompt starts so the user can jump between them.
///
/// A prompt is stored as a stamp: its line measured from the oldest scrollback
/// line (`line + history`). That value is stable while output scrolls, because
/// the cursor row decreases by exactly what the history grows. When the
/// scrollback is full the oldest lines are discarded instead, which no
/// observation can reveal; the newest stamp stays exact and the older ones are
/// trimmed once they fall outside the buffer, so a jump never targets a line
/// that no longer exists.
#[derive(Debug, Default)]
pub struct PromptTracker {
    prompts: Vec<i64>,
    /// Exit status of the most recently finished command.
    last_status: Option<i32>,
    /// A command is running (between `C` and `D`).
    running: bool,
}

impl PromptTracker {
    /// Creates an empty tracker.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Records a mark that arrived while the cursor was on `line` with
    /// `history` lines of scrollback.
    pub fn record(&mut self, mark: PromptMark, line: i32, history: usize) {
        match mark {
            PromptMark::PromptStart => {
                // Each stamp is exact when it is recorded, and stays exact
                // afterwards: scrolling moves the cursor row and the history
                // size by the same amount, so their sum is invariant.
                let stamp = i64::from(line) + history as i64;
                if self.prompts.last() != Some(&stamp) {
                    self.prompts.push(stamp);
                }
            }
            PromptMark::CommandStart => {
                // The prompt is done and the user is typing: nothing runs yet.
                // Treating `B` as "not running" keeps the indicator honest for
                // a shell that omits `D` on an empty command line.
                self.running = false;
            }
            PromptMark::OutputStart => self.running = true,
            PromptMark::Finished(status) => {
                self.running = false;
                self.last_status = status;
            }
        }
    }

    /// Drops prompts that scrolled out of the reachable buffer.
    ///
    /// Called from the session, which knows both the scrollback size and the
    /// viewport height; anything further up than the oldest reachable line can
    /// never be shown again.
    pub fn trim(&mut self, history: usize, screen_lines: usize) {
        let Some(newest) = self.prompts.last().copied() else {
            return;
        };
        let reachable = history as i64 + screen_lines as i64;
        self.prompts.retain(|stamp| newest - *stamp <= reachable);
    }

    /// Drops prompt positions after scrollback is purged.
    ///
    /// Keeps the running flag and last exit status: clearing the view does not
    /// finish an active command.
    pub fn clear_stamps(&mut self) {
        self.prompts.clear();
    }

    /// Stamps of every known prompt, oldest first.
    #[must_use]
    pub fn stamps(&self) -> &[i64] {
        &self.prompts
    }

    /// Exit status of the last finished command.
    #[must_use]
    pub fn last_status(&self) -> Option<i32> {
        self.last_status
    }

    /// Whether a command is currently producing output.
    #[must_use]
    pub fn is_running(&self) -> bool {
        self.running
    }

    /// The nearest prompt strictly above the current cursor stamp.
    #[must_use]
    pub fn previous(&self, cursor_stamp: i64) -> Option<i64> {
        self.prompts
            .iter()
            .rev()
            .copied()
            .find(|stamp| *stamp < cursor_stamp)
    }

    /// The nearest prompt strictly below the current cursor stamp.
    #[must_use]
    pub fn next(&self, cursor_stamp: i64) -> Option<i64> {
        self.prompts
            .iter()
            .copied()
            .find(|stamp| *stamp > cursor_stamp)
    }
}

/// Scroll delta that brings `stamp` to the top of the viewport.
///
/// `history` is the scrollback size and `offset` the current display offset
/// (0 = bottom). The result is the delta to hand to `Term::scroll_display`.
#[must_use]
pub fn scroll_delta_to_stamp(stamp: i64, history: usize, offset: usize) -> i32 {
    let line = stamp - history as i64;
    if line >= 0 {
        // Already on the live screen: nothing to scroll.
        return -(offset as i32);
    }
    let desired = (-line).clamp(0, history as i64) as i32;
    desired - offset as i32
}

/// Where a `Ctrl+Up`/`Ctrl+Down` jump should go.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PromptJump {
    /// Land on this prompt stamp.
    Stamp(i64),
    /// No prompt in that direction: return to the live screen.
    Bottom,
    /// Nothing to do.
    Stay,
}

/// Decides where a prompt jump goes.
///
/// The anchor is the viewport edge, not the cursor: a prompt that is already on
/// screen would otherwise be retargeted on every press and the jump would never
/// move. Anchoring on the top row means each `Ctrl+Up` lands on the next prompt
/// above what is visible, and each `Ctrl+Down` on the next one below.
#[must_use]
pub fn plan_prompt_jump(
    stamps: &[i64],
    top: i64,
    bottom: i64,
    offset: usize,
    forward: bool,
) -> PromptJump {
    if forward {
        match stamps.iter().copied().find(|stamp| *stamp > bottom) {
            Some(stamp) => PromptJump::Stamp(stamp),
            // Past the last prompt: return to the live screen.
            None if offset > 0 => PromptJump::Bottom,
            None => PromptJump::Stay,
        }
    } else {
        match stamps.iter().rev().copied().find(|stamp| *stamp < top) {
            Some(stamp) => PromptJump::Stamp(stamp),
            None => PromptJump::Stay,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scan(input: &[u8]) -> Vec<OscEvent> {
        let mut scanner = OscScanner::new();
        scanner.scan(input);
        scanner.drain_events()
    }

    fn offsets(input: &[u8]) -> Vec<(usize, OscEvent)> {
        let mut scanner = OscScanner::new();
        scanner.scan(input);
        scanner.drain()
    }

    #[test]
    fn parses_osc7_with_and_without_host() {
        assert_eq!(
            parse_file_uri("file:///home/user/project"),
            Some(PathBuf::from("/home/user/project"))
        );
        assert_eq!(
            parse_file_uri("file://localhost/tmp"),
            Some(PathBuf::from("/tmp"))
        );
        assert_eq!(
            parse_file_uri("file://myhost/var/log"),
            Some(PathBuf::from("/var/log"))
        );
        assert_eq!(parse_file_uri("/not/a/uri"), None);
        assert_eq!(parse_file_uri("file://"), None);
    }

    #[test]
    fn decodes_percent_escapes_in_paths() {
        assert_eq!(
            parse_file_uri("file:///home/user/My%20Docs/100%25"),
            Some(PathBuf::from("/home/user/My Docs/100%"))
        );
        assert_eq!(parse_file_uri("file:///bad%2"), None);
    }

    #[test]
    fn scanner_handles_bel_and_st_terminators() {
        assert_eq!(
            scan(b"\x1b]7;file:///tmp\x07"),
            vec![OscEvent::Cwd(PathBuf::from("/tmp"))]
        );
        assert_eq!(
            scan(b"\x1b]7;file:///srv\x1b\\"),
            vec![OscEvent::Cwd(PathBuf::from("/srv"))]
        );
    }

    #[test]
    fn scanner_reports_the_offset_of_each_terminator() {
        let events = offsets(b"ab\x1b]7;file:///tmp\x07cd\x1b]133;A\x07");
        assert_eq!(
            events,
            vec![
                (17, OscEvent::Cwd(PathBuf::from("/tmp"))),
                (27, OscEvent::Prompt(PromptMark::PromptStart)),
            ]
        );
    }

    #[test]
    fn scanner_survives_sequences_split_across_reads() {
        let mut scanner = OscScanner::new();
        scanner.scan(b"\x1b]13");
        assert!(scanner.drain_events().is_empty());
        scanner.scan(b"3;A\x07");
        assert_eq!(
            scanner.drain_events(),
            vec![OscEvent::Prompt(PromptMark::PromptStart)]
        );
    }

    #[test]
    fn scanner_ignores_unrelated_sequences() {
        assert!(scan(b"\x1b]0;title\x07").is_empty());
        assert!(scan(b"\x1b[1;31mred\x1b[0m").is_empty());
        assert!(scan(b"\x1b]133;Z\x07").is_empty());
    }

    #[test]
    fn scanner_parses_exit_status() {
        assert_eq!(
            scan(b"\x1b]133;D;130\x07"),
            vec![OscEvent::Prompt(PromptMark::Finished(Some(130)))]
        );
        assert_eq!(
            scan(b"\x1b]133;D\x07"),
            vec![OscEvent::Prompt(PromptMark::Finished(None))]
        );
    }

    #[test]
    fn scanner_accepts_parameterised_prompt_start() {
        assert_eq!(
            scan(b"\x1b]133;A;aid=7\x07"),
            vec![OscEvent::Prompt(PromptMark::PromptStart)]
        );
    }

    #[test]
    fn prompt_tracker_tracks_running_and_failure() {
        let mut tracker = PromptTracker::new();
        tracker.record(PromptMark::PromptStart, 0, 0);
        tracker.record(PromptMark::CommandStart, 0, 0);
        assert!(!tracker.is_running());
        tracker.record(PromptMark::OutputStart, 0, 0);
        assert!(tracker.is_running());
        tracker.record(PromptMark::Finished(Some(2)), 1, 0);
        assert!(!tracker.is_running());
        assert_eq!(tracker.last_status(), Some(2));
        // A new prompt line clears the running flag even without `D`.
        tracker.record(PromptMark::OutputStart, 2, 0);
        tracker.record(PromptMark::CommandStart, 2, 0);
        assert!(!tracker.is_running());
    }

    #[test]
    fn prompt_tracker_navigates_and_reports_state() {
        let mut tracker = PromptTracker::new();
        tracker.record(PromptMark::PromptStart, 0, 0);
        tracker.record(PromptMark::PromptStart, 5, 0);
        tracker.record(PromptMark::PromptStart, 10, 0);
        assert_eq!(tracker.stamps(), &[0, 5, 10]);
        assert_eq!(tracker.previous(10), Some(5));
        assert_eq!(tracker.previous(5), Some(0));
        assert_eq!(tracker.previous(0), None);
        assert_eq!(tracker.next(0), Some(5));
        assert_eq!(tracker.next(10), None);

        tracker.record(PromptMark::OutputStart, 0, 0);
        assert!(tracker.is_running());
        tracker.record(PromptMark::Finished(Some(1)), 3, 0);
        assert!(!tracker.is_running());
        assert_eq!(tracker.last_status(), Some(1));
    }

    #[test]
    fn prompt_tracker_deduplicates_repeated_starts() {
        let mut tracker = PromptTracker::new();
        tracker.record(PromptMark::PromptStart, 0, 4);
        tracker.record(PromptMark::PromptStart, 0, 4);
        assert_eq!(tracker.stamps(), &[4]);
    }

    #[test]
    fn prompt_stamps_track_content_as_scrollback_grows() {
        let mut tracker = PromptTracker::new();
        // A prompt on the first row, then ten more lines scrolled by, with the
        // cursor back on the last row.
        tracker.record(PromptMark::PromptStart, 0, 0);
        tracker.record(PromptMark::PromptStart, 11, 10);
        assert_eq!(tracker.stamps(), &[0, 21]);
        // The distance is what navigation uses, and it survived the scroll.
        assert_eq!(tracker.previous(21), Some(0));
    }

    #[test]
    fn prompt_tracker_trims_prompts_beyond_the_buffer() {
        let mut tracker = PromptTracker::new();
        tracker.record(PromptMark::PromptStart, 0, 0);
        tracker.record(PromptMark::PromptStart, 11, 100);
        // 111 lines above the newest, with 100 lines of scrollback and a
        // 24-row viewport: still reachable.
        tracker.trim(100, 24);
        assert_eq!(tracker.stamps(), &[0, 111]);
        // Once the viewport is gone from the window it can never be shown.
        tracker.trim(100, 4);
        assert_eq!(tracker.stamps(), &[111]);
        assert_eq!(tracker.previous(120), Some(111));
    }

    #[test]
    fn prompt_jumps_walk_in_both_directions() {
        let stamps = [10, 20, 30, 40];
        // Live screen showing rows 45..=69: the next prompt up is 40.
        assert_eq!(
            plan_prompt_jump(&stamps, 45, 69, 0, false),
            PromptJump::Stamp(40)
        );
        // After scrolling to it, the viewport is 40..=64, so the next press
        // continues at 30 instead of retargeting 40.
        assert_eq!(
            plan_prompt_jump(&stamps, 40, 64, 5, false),
            PromptJump::Stamp(30)
        );
        // Walking down uses the viewport bottom, then returns home.
        assert_eq!(
            plan_prompt_jump(&stamps, 10, 34, 35, true),
            PromptJump::Stamp(40)
        );
        assert_eq!(
            plan_prompt_jump(&stamps, 40, 64, 5, true),
            PromptJump::Bottom
        );
        // On the live screen with nothing below it, the view stays put.
        assert_eq!(plan_prompt_jump(&stamps, 45, 69, 0, true), PromptJump::Stay);
        assert_eq!(plan_prompt_jump(&[], 45, 69, 0, false), PromptJump::Stay);
    }

    #[test]
    fn scroll_delta_reaches_a_history_line() {
        // A prompt 40 lines above the bottom of the scrollback.
        assert_eq!(scroll_delta_to_stamp(60, 100, 0), 40);
        // Already scrolled there: no movement.
        assert_eq!(scroll_delta_to_stamp(60, 100, 40), 0);
        // A prompt on the live screen scrolls back to the bottom.
        assert_eq!(scroll_delta_to_stamp(100, 100, 40), -40);
    }
}
