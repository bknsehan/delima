//! Client for the PolicyKit authentication helper.
//!
//! On systems where `/usr/lib/polkit-1/polkit-agent-helper-1` is not setuid
//! root (Arch polkit 128 with the socket-activated helper), the agent talks to
//! `/run/polkit/agent-helper.socket`. The wire protocol is
//!
//! 1. The agent writes `<username>\n<cookie>\n` to the socket.
//! 2. The helper runs PAM and writes lines of the form
//!    `PAM_PROMPT_ECHO_OFF <g_strescape text>`, `PAM_PROMPT_ECHO_ON <text>`,
//!    `PAM_ERROR_MSG <text>`, `PAM_TEXT_INFO <text>`, `SUCCESS` or `FAILURE`.
//! 3. Each prompt is answered by writing the response plus `\n` to the same
//!    socket. The helper itself reports `AuthenticationAgentResponse2` to the
//!    PolicyKit daemon; `SUCCESS` only confirms that happened.
//!
//! This module is GTK-free and testable over an arbitrary [`UnixStream`],
//! including an in-process `UnixStream::pair()`.

use std::fmt;
use std::io::{self, BufRead, BufReader, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};

/// Path of the socket-activated helper socket.
pub const HELPER_SOCKET: &str = "/run/polkit/agent-helper.socket";

/// D-Bus error returned on `BeginAuthentication` when the user cancels.
pub const ERROR_CANCELLED: &str = "org.freedesktop.PolicyKit1.Error.Cancelled";

/// D-Bus error returned on `BeginAuthentication` when authentication cannot
/// continue (for example the helper socket is unavailable).
pub const ERROR_FAILED: &str = "org.freedesktop.PolicyKit1.Error.Failed";

/// A password/response string that zeros its bytes on drop.
///
/// The buffer is a `Vec<u8>` so [`Drop`] can wipe it in safe Rust; `String`
/// offers no safe way to overwrite its contents. `Debug` never prints it.
pub struct SecretString {
    bytes: Vec<u8>,
}

impl SecretString {
    /// Takes ownership of `bytes` without copying.
    #[must_use]
    pub fn new(bytes: Vec<u8>) -> Self {
        Self { bytes }
    }

    /// Copies `text` into a secret buffer.
    #[must_use]
    pub fn from_text(text: &str) -> Self {
        Self {
            bytes: text.as_bytes().to_vec(),
        }
    }

    /// The secret bytes, for writing to the helper socket.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Whether a response has any characters.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    /// Overwrites every byte with zero.
    pub fn zeroize(&mut self) {
        self.bytes.fill(0);
    }

    /// Whether every byte has been zeroed.
    #[must_use]
    pub fn is_zeroized(&self) -> bool {
        self.bytes.iter().all(|byte| *byte == 0)
    }
}

impl Drop for SecretString {
    fn drop(&mut self) {
        self.zeroize();
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("SecretString([REDACTED])")
    }
}

/// A parsed line from the helper.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum HelperEvent {
    /// PAM asked a question whose response must not be echoed.
    PromptEchoOff(String),
    /// PAM asked a question whose response may be shown.
    PromptEchoOn(String),
    /// PAM reported an error (for example a wrong password).
    ErrorMsg(String),
    /// PAM reported informational text.
    TextInfo(String),
    /// The helper authenticated the identity and notified polkitd.
    Success,
    /// The helper could not authenticate the identity.
    Failure,
}

impl HelperEvent {
    /// Whether the helper is done after this event.
    #[must_use]
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Success | Self::Failure)
    }
}

/// Emulates GLib's `g_strescape` escaping used by the helper for line payloads.
#[must_use]
pub fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for &byte in text.as_bytes() {
        match byte {
            b'\x08' => out.push_str("\\b"),
            b'\x0c' => out.push_str("\\f"),
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            b'\t' => out.push_str("\\t"),
            b'\x0b' => out.push_str("\\v"),
            b'\\' => out.push_str("\\\\"),
            b'"' => out.push_str("\\\""),
            0x20..=0x7e => out.push(byte as char),
            other => {
                out.push('\\');
                out.push(char::from(b'0' + ((other >> 6) & 0x07)));
                out.push(char::from(b'0' + ((other >> 3) & 0x07)));
                out.push(char::from(b'0' + (other & 0x07)));
            }
        }
    }
    out
}

/// Emulates GLib's `g_strcompress` unescaping used by the agent session.
#[must_use]
pub fn unescape(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte != b'\\' {
            out.push(byte);
            index += 1;
            continue;
        }
        index += 1;
        let Some(&escaped) = bytes.get(index) else {
            break;
        };
        match escaped {
            b'b' => {
                out.push(0x08);
                index += 1;
            }
            b'f' => {
                out.push(0x0c);
                index += 1;
            }
            b'n' => {
                out.push(b'\n');
                index += 1;
            }
            b'r' => {
                out.push(b'\r');
                index += 1;
            }
            b't' => {
                out.push(b'\t');
                index += 1;
            }
            b'v' => {
                out.push(0x0b);
                index += 1;
            }
            b'\\' => {
                out.push(b'\\');
                index += 1;
            }
            b'"' => {
                out.push(b'"');
                index += 1;
            }
            b'0'..=b'7' => {
                let mut value = 0u32;
                let mut digits = 0;
                while digits < 3 {
                    match bytes.get(index) {
                        Some(&digit @ b'0'..=b'7') => {
                            value = value * 8 + u32::from(digit - b'0');
                            index += 1;
                            digits += 1;
                        }
                        _ => break,
                    }
                }
                out.push((value & 0xff) as u8);
            }
            other => {
                out.push(other);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn payload(text: &str, token: &str) -> Option<String> {
    if text == token {
        return Some(String::new());
    }
    text.strip_prefix(token)
        .and_then(|rest| rest.strip_prefix(' '))
        .map(str::to_string)
}

/// Parses one helper output line (including its trailing newline).
pub fn parse_line(line: &str) -> Result<HelperEvent, String> {
    let line = line.strip_suffix('\n').unwrap_or(line);
    let unescaped = unescape(line);
    if let Some(text) = payload(&unescaped, "PAM_PROMPT_ECHO_OFF") {
        return Ok(HelperEvent::PromptEchoOff(text));
    }
    if let Some(text) = payload(&unescaped, "PAM_PROMPT_ECHO_ON") {
        return Ok(HelperEvent::PromptEchoOn(text));
    }
    if let Some(text) = payload(&unescaped, "PAM_ERROR_MSG") {
        return Ok(HelperEvent::ErrorMsg(text));
    }
    if let Some(text) = payload(&unescaped, "PAM_TEXT_INFO") {
        return Ok(HelperEvent::TextInfo(text));
    }
    if unescaped.starts_with("SUCCESS") {
        return Ok(HelperEvent::Success);
    }
    if unescaped.starts_with("FAILURE") {
        return Ok(HelperEvent::Failure);
    }
    Err("unrecognized response from polkit authentication helper".to_string())
}

/// An active helper conversation.
///
/// Dropping or [`cancel`](Self::cancel) shuts the socket down and joins the
/// reader thread, so the helper sees EOF and exits.
pub struct HelperSession {
    writer: UnixStream,
    cancelled: Arc<AtomicBool>,
    reader: Option<JoinHandle<()>>,
}

impl HelperSession {
    /// Connects to the system helper socket and starts a conversation for
    /// `username` and `cookie`.
    pub fn connect(
        username: &str,
        cookie: &str,
        on_event: impl Fn(HelperEvent) + Send + 'static,
    ) -> io::Result<Self> {
        Self::connect_path(Path::new(HELPER_SOCKET), username, cookie, on_event)
    }

    /// Connects to an explicit helper socket path.
    pub fn connect_path(
        path: &Path,
        username: &str,
        cookie: &str,
        on_event: impl Fn(HelperEvent) + Send + 'static,
    ) -> io::Result<Self> {
        let stream = UnixStream::connect(path)?;
        Self::start(stream, username, cookie, on_event)
    }

    /// Starts a conversation over an already-connected stream.
    ///
    /// Sends the identity username and cookie lines required by
    /// `polkit-agent-helper-1 --socket-activated`, then reads helper output on
    /// a background thread. The callback receives each parsed event; after a
    /// terminal event (`SUCCESS`/`FAILURE`) no further events are delivered.
    pub fn start(
        stream: UnixStream,
        username: &str,
        cookie: &str,
        on_event: impl Fn(HelperEvent) + Send + 'static,
    ) -> io::Result<Self> {
        let mut writer = stream.try_clone()?;
        writer.write_all(username.as_bytes())?;
        writer.write_all(b"\n")?;
        writer.write_all(cookie.as_bytes())?;
        writer.write_all(b"\n")?;
        writer.flush()?;

        let cancelled = Arc::new(AtomicBool::new(false));
        let reader_cancelled = Arc::clone(&cancelled);
        let reader = thread::Builder::new()
            .name("delima-polkit-helper-reader".to_string())
            .spawn(move || {
                let mut reader = BufReader::new(stream);
                let mut line = String::new();
                loop {
                    line.clear();
                    match reader.read_line(&mut line) {
                        Ok(0) => {
                            if !reader_cancelled.load(Ordering::SeqCst) {
                                on_event(HelperEvent::Failure);
                            }
                            break;
                        }
                        Ok(_) => match parse_line(&line) {
                            Ok(event) => {
                                let terminal = event.is_terminal();
                                on_event(event);
                                if terminal {
                                    break;
                                }
                            }
                            Err(_) => {
                                if !reader_cancelled.load(Ordering::SeqCst) {
                                    on_event(HelperEvent::Failure);
                                }
                                break;
                            }
                        },
                        Err(_) => {
                            if !reader_cancelled.load(Ordering::SeqCst) {
                                on_event(HelperEvent::Failure);
                            }
                            break;
                        }
                    }
                }
            })?;

        Ok(Self {
            writer,
            cancelled,
            reader: Some(reader),
        })
    }

    /// Writes `secret` as one response line, then zeroizes `secret`
    /// immediately, whether or not the write succeeded.
    pub fn respond(&self, secret: &mut SecretString) -> io::Result<()> {
        let mut writer = &self.writer;
        let result = writer
            .write_all(secret.as_bytes())
            .and_then(|()| writer.write_all(b"\n"))
            .and_then(|()| writer.flush());
        secret.zeroize();
        result
    }

    /// Aborts the conversation: shuts the socket down so the helper sees EOF
    /// and exits, and waits for the reader thread to finish.
    pub fn cancel(&mut self) {
        self.cancelled.store(true, Ordering::SeqCst);
        let _ = self.writer.shutdown(Shutdown::Both);
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

impl Drop for HelperSession {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
    use std::time::Duration;

    fn recv(rx: &Receiver<HelperEvent>) -> HelperEvent {
        rx.recv_timeout(Duration::from_secs(2))
            .expect("helper event within timeout")
    }

    fn read_line(reader: &mut impl BufRead) -> String {
        let mut line = String::new();
        reader.read_line(&mut line).expect("read line");
        line
    }

    #[test]
    fn escape_unescape_roundtrips_control_quotes_and_unicode() {
        for text in [
            "Password:",
            "Quote: \"hi\" and \\slash",
            "line1\nline2\ttab\r\rcarriage",
            "Ωμέγα — 日本語",
            "",
        ] {
            let escaped = escape(text);
            assert!(escaped.is_ascii(), "helper escapes non-ASCII: {escaped:?}");
            assert_eq!(unescape(&escaped), text);
        }
    }

    #[test]
    fn parse_line_matches_helper_protocol() {
        assert_eq!(
            parse_line("PAM_PROMPT_ECHO_OFF Password: \n"),
            Ok(HelperEvent::PromptEchoOff("Password: ".to_string()))
        );
        assert_eq!(
            parse_line("PAM_PROMPT_ECHO_ON Username:\n"),
            Ok(HelperEvent::PromptEchoOn("Username:".to_string()))
        );
        assert_eq!(
            parse_line("PAM_ERROR_MSG Sorry, try again\n"),
            Ok(HelperEvent::ErrorMsg("Sorry, try again".to_string()))
        );
        assert_eq!(
            parse_line("PAM_TEXT_INFO Account locked\n"),
            Ok(HelperEvent::TextInfo("Account locked".to_string()))
        );
        assert_eq!(parse_line("SUCCESS\n"), Ok(HelperEvent::Success));
        assert_eq!(parse_line("FAILURE\n"), Ok(HelperEvent::Failure));
        assert_eq!(
            parse_line("PAM_PROMPT_ECHO_OFF Line\\nBreak\n"),
            Ok(HelperEvent::PromptEchoOff("Line\nBreak".to_string()))
        );
        assert!(parse_line("something unexpected\n").is_err());
        assert!(parse_line("").is_err());
    }

    #[test]
    fn secret_string_redacts_and_zeroizes() {
        let mut secret = SecretString::from_text("hunter2");
        assert_eq!(format!("{secret:?}"), "SecretString([REDACTED])");
        assert_eq!(secret.as_bytes(), b"hunter2");
        secret.zeroize();
        assert!(secret.is_zeroized());
    }

    #[test]
    fn helper_conversation_prompts_responds_and_succeeds() {
        let (client, server) = UnixStream::pair().expect("socket pair");
        let (tx, rx) = mpsc::channel();
        let session = HelperSession::start(client, "alice", "cookie-42", move |event| {
            let _ = tx.send(event);
        })
        .expect("start helper session");

        let mut reader = BufReader::new(&server);
        assert_eq!(read_line(&mut reader), "alice\n");
        assert_eq!(read_line(&mut reader), "cookie-42\n");

        let mut writer = &server;
        writer
            .write_all(b"PAM_PROMPT_ECHO_OFF Password: \n")
            .unwrap();
        writer.flush().unwrap();
        assert_eq!(
            recv(&rx),
            HelperEvent::PromptEchoOff("Password: ".to_string())
        );

        let mut secret = SecretString::from_text("s3cr3t");
        session.respond(&mut secret).expect("write password");
        assert!(secret.is_zeroized(), "respond must zeroize immediately");
        assert_eq!(read_line(&mut reader), "s3cr3t\n");

        writer
            .write_all(b"PAM_ERROR_MSG Sorry, try again\n")
            .unwrap();
        writer.flush().unwrap();
        assert_eq!(
            recv(&rx),
            HelperEvent::ErrorMsg("Sorry, try again".to_string())
        );

        writer.write_all(b"SUCCESS\n").unwrap();
        writer.flush().unwrap();
        assert_eq!(recv(&rx), HelperEvent::Success);
    }

    #[test]
    fn helper_echo_on_prompt_roundtrip_and_failure_is_terminal() {
        let (client, server) = UnixStream::pair().expect("socket pair");
        let (tx, rx) = mpsc::channel();
        let session = HelperSession::start(client, "bob", "cookie-x", move |event| {
            let _ = tx.send(event);
        })
        .expect("start");

        let mut reader = BufReader::new(&server);
        assert_eq!(read_line(&mut reader), "bob\n");
        assert_eq!(read_line(&mut reader), "cookie-x\n");

        let mut writer = &server;
        writer.write_all(b"PAM_PROMPT_ECHO_ON OTP: \n").unwrap();
        writer.flush().unwrap();
        assert_eq!(recv(&rx), HelperEvent::PromptEchoOn("OTP: ".to_string()));
        assert!(
            session
                .respond(&mut SecretString::from_text("123456"))
                .is_ok()
        );
        assert_eq!(read_line(&mut reader), "123456\n");

        writer.write_all(b"FAILURE\n").unwrap();
        writer.flush().unwrap();
        assert_eq!(recv(&rx), HelperEvent::Failure);
        // The reader stops after the terminal line, so no trailing event is
        // delivered when the helper exits.
        assert_eq!(
            rx.recv_timeout(Duration::from_millis(80)),
            Err(RecvTimeoutError::Disconnected)
        );
    }

    #[test]
    fn cancel_aborts_stream_without_delivering_events() {
        let (client, server) = UnixStream::pair().expect("socket pair");
        let (tx, rx) = mpsc::channel();
        let mut session = HelperSession::start(client, "carol", "cookie-c", move |event| {
            let _ = tx.send(event);
        })
        .expect("start");

        let mut reader = BufReader::new(&server);
        assert_eq!(read_line(&mut reader), "carol\n");
        assert_eq!(read_line(&mut reader), "cookie-c\n");

        session.cancel();
        let mut writer = &server;
        let _ = writer.write_all(b"PAM_PROMPT_ECHO_OFF Password: \n");
        let _ = writer.flush();
        assert_eq!(
            rx.recv_timeout(Duration::from_millis(80)),
            Err(RecvTimeoutError::Disconnected)
        );
        // The helper side observes EOF after the agent shuts the socket down.
        assert_eq!(read_line(&mut reader), "");
    }

    #[test]
    fn unexpected_eof_reports_failure() {
        let (client, server) = UnixStream::pair().expect("socket pair");
        let (tx, rx) = mpsc::channel();
        let session = HelperSession::start(client, "dave", "cookie-d", move |event| {
            let _ = tx.send(event);
        })
        .expect("start");
        let mut reader = BufReader::new(&server);
        assert_eq!(read_line(&mut reader), "dave\n");
        assert_eq!(read_line(&mut reader), "cookie-d\n");
        drop(server);
        assert_eq!(recv(&rx), HelperEvent::Failure);
        drop(session);
    }

    #[test]
    fn connect_path_uses_the_requested_socket() {
        use std::os::unix::net::UnixListener;
        let dir = std::env::temp_dir();
        let path = dir.join(format!(
            "delima-polkit-helper-test-{}-{}.sock",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let listener = UnixListener::bind(&path).expect("bind mock helper");
        let helper = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut credentials = String::new();
            reader.read_line(&mut credentials).unwrap();
            credentials.push_str(&read_line(&mut reader));
            stream
                .write_all(b"PAM_PROMPT_ECHO_OFF Password: \n")
                .unwrap();
            stream.flush().unwrap();
            credentials
        });
        let (tx, rx) = mpsc::channel();
        let session = HelperSession::connect_path(&path, "erin", "cookie-e", move |event| {
            let _ = tx.send(event);
        })
        .expect("connect mock helper");
        assert_eq!(
            recv(&rx),
            HelperEvent::PromptEchoOff("Password: ".to_string())
        );
        drop(session);
        let _ = helper.join();
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn responding_without_helper_socket_connection_fails() {
        let path =
            std::env::temp_dir().join(format!("delima-polkit-missing-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let result = HelperSession::connect_path(&path, "user", "cookie", |_| {});
        assert!(result.is_err());
    }
}
