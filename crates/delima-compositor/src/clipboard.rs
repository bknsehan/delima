//! Clipboard history bridge: capture client selections and replay our own.
//!
//! [`SelectionHandler::new_selection`](smithay::wayland::selection::SelectionHandler)
//! only reports that a client advertised a selection; the shell needs the text
//! itself. So the compositor requests `text/plain;charset=utf-8` through a pipe
//! and reads that pipe from the event loop. Nothing blocks: the read end becomes
//! a calloop source, so an idle desktop pays nothing and a slow client never
//! stalls the compositor.
//!
//! Replays run the other way: the shell asks for a string to become the
//! clipboard, the compositor owns the selection itself
//! ([`send_selection`](smithay::wayland::selection::SelectionHandler::send_selection))
//! and serves it to whoever asks, so every Wayland client can paste it.

use std::io::Read;
use std::os::unix::io::OwnedFd;

use smithay::reexports::calloop::generic::Generic;
use smithay::reexports::calloop::{Interest, LoopHandle, Mode, PostAction, RegistrationToken};
use tracing::{debug, warn};

use crate::state::State;

/// Largest clipboard payload accepted into the history.
///
/// Bigger payloads (whole documents, encoded images) cost more to move over the
/// newline protocol than a history row is worth.
pub const MAX_CLIPBOARD_BYTES: usize = 64 * 1024;

/// Mime types the compositor requests and serves back, best first.
///
/// `text/plain;charset=utf-8` is what GTK, Qt, and terminals offer; the bare
/// `text/plain` spelling covers older clients. Preference matters: a client
/// advertising RFC-2047 `text/plain` beside a real UTF-8
/// `text/plain;charset=utf-8` must be asked for the latter, which needs no
/// decoding.
pub const CLIPBOARD_MIME_TYPES: [&str; 2] = ["text/plain;charset=utf-8", "text/plain"];

/// Whether `mime_type` is one of the text types a clipboard replay serves.
#[must_use]
pub fn supports_text_mime(mime_type: &str) -> bool {
    CLIPBOARD_MIME_TYPES
        .iter()
        .any(|supported| supported.eq_ignore_ascii_case(mime_type))
}

/// The text-bearing view of a client's selection offer.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ClipboardOffer {
    /// Mime types the source advertised, in its own order and spelling.
    pub mime_types: Vec<String>,
}

impl ClipboardOffer {
    /// The mime type to request, in the client's own spelling.
    #[must_use]
    pub fn preferred_text_mime(&self) -> Option<&str> {
        CLIPBOARD_MIME_TYPES.iter().find_map(|wanted| {
            self.mime_types
                .iter()
                .find(|offered| offered.eq_ignore_ascii_case(wanted))
                .map(String::as_str)
        })
    }
}

/// Decides whether a completed capture is usable, and returns its text.
///
/// Rejects empty, whitespace-only, non-UTF-8, and oversized payloads. Trailing
/// NUL padding (some toolkits add it) is trimmed; interior NULs are data.
#[must_use]
pub fn decode_capture(bytes: &[u8]) -> Option<String> {
    if bytes.is_empty() || bytes.len() > MAX_CLIPBOARD_BYTES {
        return None;
    }
    let text = std::str::from_utf8(bytes).ok()?;
    let trimmed = text.trim_end_matches('\0');
    if trimmed.trim().is_empty() {
        return None;
    }
    Some(trimmed.to_string())
}

/// What a chunk of captured bytes meant for its capture.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Chunk {
    /// Stored; keep reading.
    Stored,
    /// The payload passed [`MAX_CLIPBOARD_BYTES`] and was discarded.
    TooLarge,
    /// No capture is in flight; these bytes belong to a superseded source.
    Inactive,
}

/// Outcome of one drain attempt.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Pump {
    /// More bytes may still arrive; re-arm and wait.
    Pending,
    /// End of file seen before any data.
    ///
    /// Not final: the server closes its own copy of the write end before the
    /// client's duplicate arrives through `flush_clients`, so the socket is
    /// briefly at end-of-file even though the client is about to write. The
    /// caller keeps the socket and retries.
    Eof,
    /// The payload is complete (data followed by end of file).
    Complete,
}

/// One capture being read from a client's selection socket.
struct Capture {
    /// Bytes received so far.
    bytes: Vec<u8>,
}

/// Capture bookkeeping owned by [`State`].
#[derive(Default)]
pub struct ClipboardCapture {
    /// The single capture allowed in flight.
    ///
    /// A newer copy replaces the older one: the older data is stale by
    /// definition, and only one pipe may be live.
    current: Option<Capture>,
    /// Read half of the selection socket.
    ///
    /// Kept here rather than inside the loop source because calloop hands its
    /// callback a `NoIoDrop` wrapper whose accessors are `unsafe`, and this
    /// workspace forbids unsafe code. A duplicate is registered as the source,
    /// so every read is still driven by readiness.
    reader: Option<std::os::unix::net::UnixStream>,
    /// Loop registration for the wakeup duplicate.
    token: Option<RegistrationToken>,
    /// End-of-file wakeups retried for this capture.
    eofs: u32,
}

impl std::fmt::Debug for ClipboardCapture {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ClipboardCapture")
            .field("in_flight", &self.current.is_some())
            .finish()
    }
}

impl ClipboardCapture {
    /// Whether a capture is currently in flight.
    #[cfg(test)]
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.current.is_some()
    }

    /// Forgets the loop registration that just fired.
    ///
    /// Calloop removes a one-shot source after its callback returns, so the
    /// callback clears the token before re-arming instead of removing a stale
    /// handle.
    pub fn clear_token(&mut self) {
        self.token = None;
    }

    /// Drops the in-flight capture, releasing its loop registration.
    pub fn abandon(&mut self, handle: &LoopHandle<'static, State>) {
        if let Some(token) = self.token.take() {
            handle.remove(token);
        }
        self.current = None;
        self.reader = None;
        self.eofs = 0;
    }

    /// Starts a capture and registers `reader` with `handle`.
    ///
    /// Returns `false` when the socket could not be registered; the caller then
    /// has nothing to drain and must not expect the capture to finish.
    pub fn start(
        &mut self,
        handle: &LoopHandle<'static, State>,
        reader: std::os::unix::net::UnixStream,
        label: &str,
        generation: u64,
    ) -> bool {
        self.abandon(handle);
        if reader.set_nonblocking(true).is_err() {
            warn!("clipboard: cannot switch the selection socket to non-blocking");
            return false;
        }
        debug!(mime = %label, "clipboard: capture started");
        self.current = Some(Capture { bytes: Vec::new() });
        self.reader = Some(reader);
        self.arm(handle, None, generation)
    }

    /// Registers the socket with the loop for its next wakeup.
    ///
    /// `delay_ms` waits that long instead of waiting for readiness, which is
    /// what an end-of-file retry needs: the socket is readable *right now*
    /// (end-of-file is a readable condition), so re-arming it immediately
    /// would spin. Every registration carries `generation`, so a timer or
    /// readiness wakeup from a superseded owner is ignored.
    pub fn arm(
        &mut self,
        handle: &LoopHandle<'static, State>,
        delay_ms: Option<u64>,
        generation: u64,
    ) -> bool {
        if let Some(token) = self.token.take() {
            handle.remove(token);
        }
        if self.reader.is_none() {
            return false;
        }
        match delay_ms {
            Some(delay) => match handle.insert_source(
                smithay::reexports::calloop::timer::Timer::from_duration(
                    std::time::Duration::from_millis(delay),
                ),
                move |_, _, state: &mut State| {
                    state.service_clipboard_capture(generation);
                    smithay::reexports::calloop::timer::TimeoutAction::Drop
                },
            ) {
                Ok(token) => {
                    self.token = Some(token);
                    true
                }
                Err(error) => {
                    warn!(%error, "clipboard: cannot register the capture retry timer");
                    false
                }
            },
            None => {
                let Some(wake) = self
                    .reader
                    .as_ref()
                    .and_then(|reader| reader.try_clone().ok())
                else {
                    warn!("clipboard: cannot duplicate the selection socket");
                    return false;
                };
                match handle.insert_source(
                    // One-shot: each wakeup re-arms explicitly, so an
                    // end-of-file can be retried instead of ending the capture.
                    Generic::new(wake, Interest::READ, Mode::OneShot),
                    move |_, _, state: &mut State| {
                        state.service_clipboard_capture(generation);
                        Ok(PostAction::Remove)
                    },
                ) {
                    Ok(token) => {
                        self.token = Some(token);
                        true
                    }
                    Err(error) => {
                        warn!(%error, "clipboard: cannot register the selection socket");
                        false
                    }
                }
            }
        }
    }

    /// Appends bytes to the in-flight capture.
    pub fn push(&mut self, bytes: &[u8]) -> Chunk {
        let Some(capture) = self.current.as_mut() else {
            return Chunk::Inactive;
        };
        capture.bytes.extend_from_slice(bytes);
        if capture.bytes.len() > MAX_CLIPBOARD_BYTES {
            // Oversized: keep nothing, the payload is unusable either way.
            capture.bytes.clear();
            return Chunk::TooLarge;
        }
        Chunk::Stored
    }

    /// Reads whatever the client has written so far.
    pub fn pump(&mut self) -> Pump {
        let Some(mut reader) = self.reader.take() else {
            return Pump::Complete;
        };
        let mut chunk = [0_u8; 8192];
        let outcome = loop {
            match reader.read(&mut chunk) {
                Ok(0) => {
                    // Data and EOF may arrive in separate readiness callbacks.
                    // Only an empty transfer should enter the retry path.
                    if self.current.as_ref().is_some_and(|c| !c.bytes.is_empty()) {
                        break Pump::Complete;
                    }
                    self.eofs += 1;
                    break Pump::Eof;
                }
                Ok(count) => match self.push(&chunk[..count]) {
                    Chunk::Stored => continue,
                    Chunk::TooLarge | Chunk::Inactive => break Pump::Complete,
                },
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    break Pump::Pending;
                }
                Err(_) => break Pump::Complete,
            }
        };
        if !matches!(outcome, Pump::Complete) {
            self.reader = Some(reader);
        }
        outcome
    }

    /// End-of-file wakeups retried so far for the in-flight capture.
    #[must_use]
    pub fn eofs(&self) -> u32 {
        self.eofs
    }

    /// Takes the completed capture's bytes, ending the capture.
    pub fn take_bytes(&mut self, handle: &LoopHandle<'static, State>) -> Vec<u8> {
        let bytes = self
            .current
            .as_ref()
            .map(|capture| capture.bytes.clone())
            .unwrap_or_default();
        self.abandon(handle);
        bytes
    }
}

/// Serve an already captured copy without blocking the compositor if the
/// receiving application waits for the next frame before draining its pipe.
pub fn send_cached(text: &str, fd: OwnedFd, handle: Option<&LoopHandle<'static, State>>) {
    send_bytes(std::sync::Arc::from(text.as_bytes()), fd, handle);
}

/// Serve a binary clipboard payload without blocking on the receiving app.
pub fn send_bytes(bytes: std::sync::Arc<[u8]>, fd: OwnedFd, handle: Option<&LoopHandle<'static, State>>) {
    use smithay::reexports::rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
    use std::io::{ErrorKind, Write};
    let mut file = std::fs::File::from(fd);
    if let Err(error) =
        fcntl_getfl(&file).and_then(|flags| fcntl_setfl(&file, flags | OFlags::NONBLOCK))
    {
        warn!(%error, "clipboard: cannot configure transfer");
        return;
    }
    let offset = match file.write(&bytes) {
        Ok(n) if n == bytes.len() => return,
        Ok(n) => n,
        Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => 0,
        Err(_) => return,
    };
    let Some(handle) = handle else { return };
    let mut sent = offset;
    if let Err(error) = handle.insert_source(
        Generic::new(file, Interest::WRITE, Mode::Level),
        move |_, file, _| {
            match (&**file).write(&bytes[sent..]) {
                Ok(0) => return Ok(PostAction::Remove),
                Ok(n) => sent += n,
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {}
                Err(_) => return Ok(PostAction::Remove),
            }
            Ok(if sent == bytes.len() {
                PostAction::Remove
            } else {
                PostAction::Continue
            })
        },
    ) {
        warn!(%error, "clipboard: cannot resume transfer");
    }
}

#[cfg(test)]
/// Sends `text` to a client that requested our selection.
///
/// Returns the number of bytes delivered.
#[must_use]
pub fn serve_text(text: &str, writer: OwnedFd) -> usize {
    use std::io::Write;
    let mut file = std::fs::File::from(writer);
    match file.write_all(text.as_bytes()) {
        Ok(()) => text.len(),
        Err(error) => {
            warn!(%error, "clipboard: replay write failed");
            0
        }
    }
}

/// Creates the socket pair used to pull a selection out of a client.
///
/// A socket pair rather than a pipe: the read half must be non-blocking (and
/// duplicable for the loop's wakeup), which a pipe does not offer.
pub fn clipboard_pipe() -> std::io::Result<(std::os::unix::net::UnixStream, OwnedFd)> {
    let (reader, writer) = std::os::unix::net::UnixStream::pair()?;
    Ok((reader, OwnedFd::from(writer)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offer(mime_types: &[&str]) -> ClipboardOffer {
        ClipboardOffer {
            mime_types: mime_types.iter().map(|value| value.to_string()).collect(),
        }
    }

    #[test]
    fn prefers_utf8_text_and_keeps_the_clients_spelling() {
        assert_eq!(
            offer(&["text/plain", "TEXT/PLAIN;CHARSET=UTF-8"]).preferred_text_mime(),
            Some("TEXT/PLAIN;CHARSET=UTF-8")
        );
        assert_eq!(
            offer(&["text/plain"]).preferred_text_mime(),
            Some("text/plain")
        );
    }

    #[test]
    fn non_text_offers_are_left_to_the_client_transfer_path() {
        // File lists and images have no history entry, but the offer itself
        // (its full MIME list) is what gets forwarded to XWayland untouched.
        let mimes = [
            "text/uri-list",
            "x-special/gnome-copied-files",
            "application/vnd.portal.files",
            "image/png",
        ];
        let file_offer = offer(&mimes);
        assert_eq!(file_offer.preferred_text_mime(), None);
        assert_eq!(file_offer.mime_types, mimes);
    }

    #[test]
    fn ignores_offers_without_text() {
        assert_eq!(
            offer(&["image/png", "application/pdf"]).preferred_text_mime(),
            None
        );
        assert_eq!(offer(&[]).preferred_text_mime(), None);
        assert_eq!(
            offer(&["text/html", "text/plain;charset=utf-8"]).preferred_text_mime(),
            Some("text/plain;charset=utf-8")
        );
    }

    #[test]
    fn capture_rejects_empty_oversized_and_invalid_payloads() {
        assert_eq!(decode_capture(b""), None);
        assert_eq!(decode_capture(b"\0"), None);
        assert_eq!(decode_capture(b"   \n\t "), None);
        assert_eq!(decode_capture(&vec![b'a'; MAX_CLIPBOARD_BYTES + 1]), None);
        assert_eq!(decode_capture(&[0xff, 0xfe, 0x41]), None);
        assert_eq!(decode_capture(b"hello\nworld"), Some("hello\nworld".into()));
    }

    #[test]
    fn capture_trims_only_trailing_nul_padding() {
        assert_eq!(decode_capture(b"text\0\0\0"), Some("text".to_string()));
        assert_eq!(decode_capture("a\0b".as_bytes()), Some("a\0b".to_string()));
    }

    #[test]
    fn capture_accumulates_then_discards_an_oversized_payload() {
        let mut capture = ClipboardCapture::default();
        assert_eq!(capture.push(b"orphan bytes"), Chunk::Inactive);
        capture.current = Some(Capture { bytes: Vec::new() });
        assert_eq!(capture.push(b"small piece"), Chunk::Stored);
        assert_eq!(
            capture.push(&vec![b'x'; MAX_CLIPBOARD_BYTES]),
            Chunk::TooLarge
        );
        assert!(
            capture.current.is_some(),
            "the capture still owns its socket"
        );
        assert!(capture.is_active());
        assert!(capture.current.as_ref().is_some_and(|c| c.bytes.is_empty()));
    }

    #[test]
    fn text_mime_matching_is_case_insensitive_and_bounded() {
        assert!(supports_text_mime("text/plain"));
        assert!(supports_text_mime("TEXT/PLAIN;CHARSET=UTF-8"));
        assert!(!supports_text_mime("image/png"));
        assert!(!supports_text_mime("text/uri-list"));
    }

    #[test]
    fn eof_after_a_separate_data_wakeup_completes_immediately() {
        use std::io::Write;
        let (reader, writer) = clipboard_pipe().unwrap();
        reader.set_nonblocking(true).unwrap();
        let mut writer = std::fs::File::from(writer);
        let mut capture = ClipboardCapture {
            current: Some(Capture { bytes: Vec::new() }),
            reader: Some(reader),
            ..Default::default()
        };
        writer.write_all(b"latest").unwrap();
        assert_eq!(capture.pump(), Pump::Pending);
        drop(writer);
        assert_eq!(capture.pump(), Pump::Complete);
        assert_eq!(capture.current.unwrap().bytes, b"latest");
    }

    #[test]
    fn a_pipe_carries_text_between_the_two_ends() {
        // The two halves of `clipboard_pipe` really are connected, so a replay
        // served into the write end arrives at the reader.
        let (mut reader, writer) = clipboard_pipe().expect("socket pair");
        assert_eq!(serve_text("multi\nline ✓", writer), "multi\nline ✓".len());
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).expect("read");
        assert_eq!(decode_capture(&bytes).as_deref(), Some("multi\nline ✓"));
    }
}
