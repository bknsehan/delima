//! Pure-Rust `greetd` JSON IPC client and testable `MockGreetd` backend.
//!
//! Framing follows the official `greetd` specification: a 4-byte native-endian
//! `u32` payload length followed by a UTF-8 JSON object. Incoming frames larger
//! than [`MAX_FRAME_BYTES`] (1 MiB) or zero-length frames are rejected cleanly.

use std::fmt;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;

/// Environment variable naming the live `greetd` UNIX socket.
pub const GREETD_SOCK_ENV: &str = "GREETD_SOCK";

/// Maximum accepted incoming IPC payload size (1 MiB).
pub const MAX_FRAME_BYTES: usize = 1024 * 1024;

/// Outgoing `greetd` IPC requests.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Request {
    CreateSession { username: String },
    PostAuthMessageResponse { response: Option<String> },
    StartSession { cmd: Vec<String>, env: Vec<String> },
    CancelSession,
}

/// Prompt / notice category inside `Response::AuthMessage`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AuthMessageType {
    Visible,
    Secret,
    Info,
    Error,
}

impl AuthMessageType {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "visible" => Some(Self::Visible),
            "secret" => Some(Self::Secret),
            "info" => Some(Self::Info),
            "error" => Some(Self::Error),
            _ => None,
        }
    }
}

/// Error category inside `Response::Error`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ErrorType {
    AuthError,
    Error,
}

impl ErrorType {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "auth_error" => Some(Self::AuthError),
            "error" => Some(Self::Error),
            _ => None,
        }
    }
}

/// Incoming `greetd` IPC responses.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Response {
    Success,
    Error {
        error_type: ErrorType,
        description: String,
    },
    AuthMessage {
        auth_message_type: AuthMessageType,
        auth_message: String,
    },
}

/// Errors produced by `greetd` IPC transport or framing.
#[derive(Debug)]
pub enum GreetdError {
    MissingSocketEnv,
    Io(io::Error),
    FrameTooLarge(usize),
    EmptyFrame,
    InvalidUtf8,
    Protocol(String),
}

impl fmt::Display for GreetdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingSocketEnv => write!(f, "{GREETD_SOCK_ENV} is not set"),
            Self::Io(err) => write!(f, "greetd IPC I/O error: {err}"),
            Self::FrameTooLarge(size) => {
                write!(
                    f,
                    "greetd frame size {size} exceeds {MAX_FRAME_BYTES} bytes"
                )
            }
            Self::EmptyFrame => write!(f, "greetd frame header had length 0"),
            Self::InvalidUtf8 => write!(f, "greetd payload was not valid UTF-8"),
            Self::Protocol(msg) => write!(f, "greetd protocol error: {msg}"),
        }
    }
}

impl std::error::Error for GreetdError {}

impl From<io::Error> for GreetdError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

/// Transport abstraction for `greetd` IPC so UI and tests share one state machine.
pub trait GreetdBackend: Send {
    fn send(&mut self, request: &Request) -> Result<Response, GreetdError>;
}

/// Live `greetd` client backed by `UnixStream`.
pub struct UnixGreetd {
    stream: UnixStream,
}

impl UnixGreetd {
    /// Connects to `$GREETD_SOCK`.
    pub fn connect_env() -> Result<Self, GreetdError> {
        let sock = std::env::var_os(GREETD_SOCK_ENV).ok_or(GreetdError::MissingSocketEnv)?;
        if sock.is_empty() {
            return Err(GreetdError::MissingSocketEnv);
        }
        Self::connect(Path::new(&sock))
    }

    /// Connects to an explicit UNIX socket path.
    pub fn connect(path: &Path) -> Result<Self, GreetdError> {
        let stream = UnixStream::connect(path)?;
        Ok(Self { stream })
    }

    /// Wraps an existing `UnixStream` (useful with `UnixStream::pair()` in tests).
    #[must_use]
    pub fn from_stream(stream: UnixStream) -> Self {
        Self { stream }
    }
}

impl GreetdBackend for UnixGreetd {
    fn send(&mut self, request: &Request) -> Result<Response, GreetdError> {
        write_message(&mut self.stream, request)?;
        read_message(&mut self.stream)
    }
}

/// Preview and unit-test `greetd` backend.
#[derive(Debug, Clone)]
pub struct MockGreetd {
    mode: MockMode,
    session_user: Option<String>,
    step: MockStep,
}

#[derive(Debug, Clone)]
enum MockMode {
    /// Interactive preview mode: rejects `"wrong"` or empty input; `"mfa"` / `"2fa"`
    /// exercises multi-step PAM (`Info` -> `Secret` -> `Visible`).
    Preview,
    /// Strict credential verifier for unit tests.
    Strict {
        expected_user: String,
        expected_password: String,
        info_banner: Option<String>,
        otp_code: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
enum MockStep {
    Idle,
    AwaitingInfoAck,
    AwaitingPassword,
    AwaitingOtp,
    Authenticated,
}

impl Default for MockGreetd {
    fn default() -> Self {
        Self::preview()
    }
}

impl MockGreetd {
    /// Creates an interactive preview backend.
    #[must_use]
    pub fn preview() -> Self {
        Self {
            mode: MockMode::Preview,
            session_user: None,
            step: MockStep::Idle,
        }
    }

    /// Creates a strict single-factor backend for unit tests.
    #[must_use]
    pub fn strict(expected_user: impl Into<String>, expected_password: impl Into<String>) -> Self {
        Self {
            mode: MockMode::Strict {
                expected_user: expected_user.into(),
                expected_password: expected_password.into(),
                info_banner: None,
                otp_code: None,
            },
            session_user: None,
            step: MockStep::Idle,
        }
    }

    /// Creates a multi-step PAM backend for unit tests (`Info` -> `Secret` -> `Visible` OTP).
    #[must_use]
    pub fn multi_step(
        expected_user: impl Into<String>,
        expected_password: impl Into<String>,
        info_banner: Option<String>,
        otp_code: Option<String>,
    ) -> Self {
        Self {
            mode: MockMode::Strict {
                expected_user: expected_user.into(),
                expected_password: expected_password.into(),
                info_banner,
                otp_code,
            },
            session_user: None,
            step: MockStep::Idle,
        }
    }
}

impl GreetdBackend for MockGreetd {
    fn send(&mut self, request: &Request) -> Result<Response, GreetdError> {
        match request {
            Request::CreateSession { username } => {
                if username.trim().is_empty() {
                    return Ok(Response::Error {
                        error_type: ErrorType::Error,
                        description: "Username cannot be empty".to_string(),
                    });
                }
                self.session_user = Some(username.clone());
                match &self.mode {
                    MockMode::Preview => {
                        if username.eq_ignore_ascii_case("mfa")
                            || username.eq_ignore_ascii_case("2fa")
                        {
                            self.step = MockStep::AwaitingInfoAck;
                            Ok(Response::AuthMessage {
                                auth_message_type: AuthMessageType::Info,
                                auth_message: "Multi-factor preview check enabled".to_string(),
                            })
                        } else {
                            self.step = MockStep::AwaitingPassword;
                            Ok(Response::AuthMessage {
                                auth_message_type: AuthMessageType::Secret,
                                auth_message: "Password:".to_string(),
                            })
                        }
                    }
                    MockMode::Strict { info_banner, .. } => {
                        if let Some(banner) = info_banner {
                            self.step = MockStep::AwaitingInfoAck;
                            Ok(Response::AuthMessage {
                                auth_message_type: AuthMessageType::Info,
                                auth_message: banner.clone(),
                            })
                        } else {
                            self.step = MockStep::AwaitingPassword;
                            Ok(Response::AuthMessage {
                                auth_message_type: AuthMessageType::Secret,
                                auth_message: "Password:".to_string(),
                            })
                        }
                    }
                }
            }
            Request::PostAuthMessageResponse { response } => match self.step {
                MockStep::AwaitingInfoAck => {
                    self.step = MockStep::AwaitingPassword;
                    Ok(Response::AuthMessage {
                        auth_message_type: AuthMessageType::Secret,
                        auth_message: "Password:".to_string(),
                    })
                }
                MockStep::AwaitingPassword => {
                    let entered = response.as_deref().unwrap_or("");
                    let user = self.session_user.as_deref().unwrap_or("");
                    match &self.mode {
                        MockMode::Preview => {
                            if entered.is_empty() || entered == "wrong" {
                                self.step = MockStep::Idle;
                                self.session_user = None;
                                Ok(Response::Error {
                                    error_type: ErrorType::AuthError,
                                    description: "Authentication failed (preview: enter any password except 'wrong')".to_string(),
                                })
                            } else if user.eq_ignore_ascii_case("mfa")
                                || user.eq_ignore_ascii_case("2fa")
                            {
                                self.step = MockStep::AwaitingOtp;
                                Ok(Response::AuthMessage {
                                    auth_message_type: AuthMessageType::Visible,
                                    auth_message: "One-time code (enter 123456):".to_string(),
                                })
                            } else {
                                self.step = MockStep::Authenticated;
                                Ok(Response::Success)
                            }
                        }
                        MockMode::Strict {
                            expected_user,
                            expected_password,
                            otp_code,
                            ..
                        } => {
                            if user == expected_user && entered == expected_password {
                                if otp_code.is_some() {
                                    self.step = MockStep::AwaitingOtp;
                                    Ok(Response::AuthMessage {
                                        auth_message_type: AuthMessageType::Visible,
                                        auth_message: "Verification code:".to_string(),
                                    })
                                } else {
                                    self.step = MockStep::Authenticated;
                                    Ok(Response::Success)
                                }
                            } else {
                                self.step = MockStep::Idle;
                                self.session_user = None;
                                Ok(Response::Error {
                                    error_type: ErrorType::AuthError,
                                    description: "Invalid username or password".to_string(),
                                })
                            }
                        }
                    }
                }
                MockStep::AwaitingOtp => {
                    let entered = response.as_deref().unwrap_or("").trim();
                    let expected = match &self.mode {
                        MockMode::Preview => "123456",
                        MockMode::Strict { otp_code, .. } => otp_code.as_deref().unwrap_or(""),
                    };
                    if entered == expected {
                        self.step = MockStep::Authenticated;
                        Ok(Response::Success)
                    } else {
                        self.step = MockStep::Idle;
                        self.session_user = None;
                        Ok(Response::Error {
                            error_type: ErrorType::AuthError,
                            description: "Invalid verification code".to_string(),
                        })
                    }
                }
                MockStep::Idle | MockStep::Authenticated => Ok(Response::Error {
                    error_type: ErrorType::Error,
                    description: "No authentication prompt is pending".to_string(),
                }),
            },
            Request::StartSession { cmd, .. } => {
                if self.step != MockStep::Authenticated {
                    return Ok(Response::Error {
                        error_type: ErrorType::Error,
                        description: "Session has not been authenticated".to_string(),
                    });
                }
                if cmd.is_empty() {
                    return Ok(Response::Error {
                        error_type: ErrorType::Error,
                        description: "Empty session command".to_string(),
                    });
                }
                Ok(Response::Success)
            }
            Request::CancelSession => {
                self.session_user = None;
                self.step = MockStep::Idle;
                Ok(Response::Success)
            }
        }
    }
}

/// Serializes and writes one length-prefixed `Request` frame.
pub fn write_message(writer: &mut impl Write, request: &Request) -> Result<(), GreetdError> {
    let json = encode_request(request);
    let len = u32::try_from(json.len()).map_err(|_| GreetdError::FrameTooLarge(json.len()))?;
    writer.write_all(&len.to_ne_bytes())?;
    writer.write_all(json.as_bytes())?;
    writer.flush()?;
    Ok(())
}

/// Reads and parses one length-prefixed `Response` frame with a 1 MiB guard.
pub fn read_message(reader: &mut impl Read) -> Result<Response, GreetdError> {
    let mut header = [0u8; 4];
    reader.read_exact(&mut header)?;
    let len = u32::from_ne_bytes(header) as usize;
    if len == 0 {
        return Err(GreetdError::EmptyFrame);
    }
    if len > MAX_FRAME_BYTES {
        return Err(GreetdError::FrameTooLarge(len));
    }
    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload)?;
    decode_response(&payload)
}

/// Serializes a [`Request`] to its `greetd` JSON representation.
#[must_use]
pub fn encode_request(request: &Request) -> String {
    match request {
        Request::CreateSession { username } => {
            format!(
                r#"{{"type":"create_session","username":{}}}"#,
                json_string(username)
            )
        }
        Request::PostAuthMessageResponse { response } => match response {
            Some(value) => format!(
                r#"{{"type":"post_auth_message_response","response":{}}}"#,
                json_string(value)
            ),
            None => r#"{"type":"post_auth_message_response","response":null}"#.to_string(),
        },
        Request::StartSession { cmd, env } => {
            format!(
                r#"{{"type":"start_session","cmd":{},"env":{}}}"#,
                json_string_array(cmd),
                json_string_array(env)
            )
        }
        Request::CancelSession => r#"{"type":"cancel_session"}"#.to_string(),
    }
}

/// Parses a UTF-8 JSON payload into a [`Response`].
pub fn decode_response(bytes: &[u8]) -> Result<Response, GreetdError> {
    let text = std::str::from_utf8(bytes).map_err(|_| GreetdError::InvalidUtf8)?;
    parse_response_json(text)
}

fn json_string_array(items: &[String]) -> String {
    let mut out = String::from("[");
    for (idx, item) in items.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        out.push_str(&json_string(item));
    }
    out.push(']');
    out
}

fn json_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str(r#"\""#),
            '\\' => out.push_str(r#"\\"#),
            '\u{08}' => out.push_str(r#"\b"#),
            '\u{0c}' => out.push_str(r#"\f"#),
            '\n' => out.push_str(r#"\n"#),
            '\r' => out.push_str(r#"\r"#),
            '\t' => out.push_str(r#"\t"#),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn parse_response_json(text: &str) -> Result<Response, GreetdError> {
    let mut parser = JsonParser::new(text);
    parser.skip_ws();
    parser.expect_byte(b'{')?;
    parser.skip_ws();

    let mut msg_type: Option<String> = None;
    let mut error_type: Option<String> = None;
    let mut description: Option<String> = None;
    let mut auth_message_type: Option<String> = None;
    let mut auth_message: Option<String> = None;

    if parser.peek_byte() != Some(b'}') {
        loop {
            parser.skip_ws();
            let key = parser.parse_string()?;
            parser.skip_ws();
            parser.expect_byte(b':')?;
            parser.skip_ws();
            match key.as_str() {
                "type" => msg_type = parser.parse_nullable_string()?,
                "error_type" => error_type = parser.parse_nullable_string()?,
                "description" => description = parser.parse_nullable_string()?,
                "auth_message_type" => auth_message_type = parser.parse_nullable_string()?,
                "auth_message" => auth_message = parser.parse_nullable_string()?,
                _ => parser.skip_value()?,
            }
            parser.skip_ws();
            match parser.peek_byte() {
                Some(b',') => {
                    parser.advance(1);
                }
                Some(b'}') => break,
                _ => {
                    return Err(GreetdError::Protocol(
                        "expected ',' or '}' in response object".to_string(),
                    ));
                }
            }
        }
    }
    parser.expect_byte(b'}')?;
    parser.skip_ws();
    if !parser.is_eof() {
        return Err(GreetdError::Protocol(
            "trailing characters after response object".to_string(),
        ));
    }

    let kind = msg_type
        .as_deref()
        .ok_or_else(|| GreetdError::Protocol("missing 'type' field".to_string()))?;

    match kind {
        "success" => Ok(Response::Success),
        "error" => {
            let kind = error_type
                .as_deref()
                .and_then(ErrorType::parse)
                .ok_or_else(|| {
                    GreetdError::Protocol("missing or invalid 'error_type'".to_string())
                })?;
            Ok(Response::Error {
                error_type: kind,
                description: description.unwrap_or_default(),
            })
        }
        "auth_message" => {
            let kind = auth_message_type
                .as_deref()
                .and_then(AuthMessageType::parse)
                .ok_or_else(|| {
                    GreetdError::Protocol("missing or invalid 'auth_message_type'".to_string())
                })?;
            Ok(Response::AuthMessage {
                auth_message_type: kind,
                auth_message: auth_message.unwrap_or_default(),
            })
        }
        other => Err(GreetdError::Protocol(format!(
            "unknown greetd response type '{other}'"
        ))),
    }
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            bytes: input.as_bytes(),
            pos: 0,
        }
    }

    fn is_eof(&self) -> bool {
        self.pos >= self.bytes.len()
    }

    fn peek_byte(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn advance(&mut self, n: usize) {
        self.pos = self.pos.saturating_add(n);
    }

    fn skip_ws(&mut self) {
        while let Some(b) = self.peek_byte() {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn expect_byte(&mut self, expected: u8) -> Result<(), GreetdError> {
        if self.peek_byte() == Some(expected) {
            self.pos += 1;
            Ok(())
        } else {
            Err(GreetdError::Protocol(format!(
                "expected '{}' at byte {}",
                expected as char, self.pos
            )))
        }
    }

    fn parse_nullable_string(&mut self) -> Result<Option<String>, GreetdError> {
        if self.bytes[self.pos..].starts_with(b"null") {
            self.pos += 4;
            Ok(None)
        } else {
            self.parse_string().map(Some)
        }
    }

    fn parse_string(&mut self) -> Result<String, GreetdError> {
        self.expect_byte(b'"')?;
        let mut out = String::new();
        while let Some(b) = self.peek_byte() {
            match b {
                b'"' => {
                    self.pos += 1;
                    return Ok(out);
                }
                b'\\' => {
                    self.pos += 1;
                    let esc = self.peek_byte().ok_or_else(|| {
                        GreetdError::Protocol("unterminated escape sequence".to_string())
                    })?;
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{08}'),
                        b'f' => out.push('\u{0c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let code = self.parse_hex4()?;
                            if (0xD800..=0xDBFF).contains(&code) {
                                if !self.bytes[self.pos..].starts_with(b"\\u") {
                                    return Err(GreetdError::Protocol(
                                        "unpaired high surrogate in JSON string".to_string(),
                                    ));
                                }
                                self.pos += 2;
                                let low = self.parse_hex4()?;
                                if !(0xDC00..=0xDFFF).contains(&low) {
                                    return Err(GreetdError::Protocol(
                                        "invalid low surrogate in JSON string".to_string(),
                                    ));
                                }
                                let combined = 0x10000
                                    + (((u32::from(code) - 0xD800) << 10)
                                        | (u32::from(low) - 0xDC00));
                                let ch = char::from_u32(combined).ok_or_else(|| {
                                    GreetdError::Protocol("invalid unicode scalar".to_string())
                                })?;
                                out.push(ch);
                            } else {
                                let ch = char::from_u32(u32::from(code)).ok_or_else(|| {
                                    GreetdError::Protocol("invalid unicode scalar".to_string())
                                })?;
                                out.push(ch);
                            }
                        }
                        _ => {
                            return Err(GreetdError::Protocol(format!(
                                "invalid JSON escape '\\{}'",
                                esc as char
                            )));
                        }
                    }
                }
                byte if byte < 0x20 => {
                    return Err(GreetdError::Protocol(
                        "unescaped control character in JSON string".to_string(),
                    ));
                }
                _ => {
                    let rest = std::str::from_utf8(&self.bytes[self.pos..])
                        .map_err(|_| GreetdError::InvalidUtf8)?;
                    let ch = rest.chars().next().ok_or_else(|| {
                        GreetdError::Protocol("unexpected end of JSON string".to_string())
                    })?;
                    out.push(ch);
                    self.pos += ch.len_utf8();
                }
            }
        }
        Err(GreetdError::Protocol(
            "unterminated JSON string".to_string(),
        ))
    }

    fn parse_hex4(&mut self) -> Result<u16, GreetdError> {
        let slice = self
            .bytes
            .get(self.pos..self.pos + 4)
            .ok_or_else(|| GreetdError::Protocol("truncated \\uXXXX escape".to_string()))?;
        let s = std::str::from_utf8(slice).map_err(|_| GreetdError::InvalidUtf8)?;
        let val = u16::from_str_radix(s, 16)
            .map_err(|_| GreetdError::Protocol("invalid hex in \\uXXXX escape".to_string()))?;
        self.pos += 4;
        Ok(val)
    }

    fn skip_value(&mut self) -> Result<(), GreetdError> {
        self.skip_ws();
        match self.peek_byte() {
            Some(b'"') => {
                let _ = self.parse_string()?;
                Ok(())
            }
            Some(b'{') => {
                self.pos += 1;
                self.skip_ws();
                if self.peek_byte() == Some(b'}') {
                    self.pos += 1;
                    return Ok(());
                }
                loop {
                    self.skip_ws();
                    let _ = self.parse_string()?;
                    self.skip_ws();
                    self.expect_byte(b':')?;
                    self.skip_value()?;
                    self.skip_ws();
                    match self.peek_byte() {
                        Some(b',') => self.pos += 1,
                        Some(b'}') => {
                            self.pos += 1;
                            return Ok(());
                        }
                        _ => {
                            return Err(GreetdError::Protocol(
                                "malformed nested object".to_string(),
                            ));
                        }
                    }
                }
            }
            Some(b'[') => {
                self.pos += 1;
                self.skip_ws();
                if self.peek_byte() == Some(b']') {
                    self.pos += 1;
                    return Ok(());
                }
                loop {
                    self.skip_value()?;
                    self.skip_ws();
                    match self.peek_byte() {
                        Some(b',') => self.pos += 1,
                        Some(b']') => {
                            self.pos += 1;
                            return Ok(());
                        }
                        _ => {
                            return Err(GreetdError::Protocol(
                                "malformed nested array".to_string(),
                            ));
                        }
                    }
                }
            }
            Some(b't') if self.bytes[self.pos..].starts_with(b"true") => {
                self.pos += 4;
                Ok(())
            }
            Some(b'f') if self.bytes[self.pos..].starts_with(b"false") => {
                self.pos += 5;
                Ok(())
            }
            Some(b'n') if self.bytes[self.pos..].starts_with(b"null") => {
                self.pos += 4;
                Ok(())
            }
            Some(b'-' | b'0'..=b'9') => {
                while let Some(b) = self.peek_byte() {
                    if matches!(b, b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9') {
                        self.pos += 1;
                    } else {
                        break;
                    }
                }
                Ok(())
            }
            _ => Err(GreetdError::Protocol(
                "unexpected token in JSON value".to_string(),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn encodes_all_requests_with_escaping() {
        assert_eq!(
            encode_request(&Request::CreateSession {
                username: "alice".into(),
            }),
            r#"{"type":"create_session","username":"alice"}"#
        );
        assert_eq!(
            encode_request(&Request::PostAuthMessageResponse {
                response: Some("p\"a\\s\ns".into()),
            }),
            r#"{"type":"post_auth_message_response","response":"p\"a\\s\ns"}"#
        );
        assert_eq!(
            encode_request(&Request::PostAuthMessageResponse { response: None }),
            r#"{"type":"post_auth_message_response","response":null}"#
        );
        assert_eq!(
            encode_request(&Request::StartSession {
                cmd: vec!["delima-session".into(), "--flag".into()],
                env: vec!["XDG_SESSION_TYPE=wayland".into()],
            }),
            r#"{"type":"start_session","cmd":["delima-session","--flag"],"env":["XDG_SESSION_TYPE=wayland"]}"#
        );
        assert_eq!(
            encode_request(&Request::CancelSession),
            r#"{"type":"cancel_session"}"#
        );
    }

    #[test]
    fn decodes_all_response_variants_and_escapes() {
        assert_eq!(
            decode_response(br#"{"type":"success"}"#).unwrap(),
            Response::Success
        );
        assert_eq!(
            decode_response(
                br#"{"type":"error","error_type":"auth_error","description":"Bad \"pass\"\u0021","extra":[1,{"a":true}]}"#
            )
            .unwrap(),
            Response::Error {
                error_type: ErrorType::AuthError,
                description: r#"Bad "pass"!"#.to_string(),
            }
        );
        assert_eq!(
            decode_response(
                br#"{"type":"auth_message","auth_message_type":"secret","auth_message":"Password:"}"#
            )
            .unwrap(),
            Response::AuthMessage {
                auth_message_type: AuthMessageType::Secret,
                auth_message: "Password:".to_string(),
            }
        );
    }

    #[test]
    fn framing_rejects_oversized_empty_and_corrupt_frames() {
        let mut empty = Cursor::new(0u32.to_ne_bytes());
        assert!(matches!(
            read_message(&mut empty),
            Err(GreetdError::EmptyFrame)
        ));

        let too_big = u32::try_from(MAX_FRAME_BYTES + 1).unwrap();
        let mut oversized = Cursor::new(too_big.to_ne_bytes());
        assert!(matches!(
            read_message(&mut oversized),
            Err(GreetdError::FrameTooLarge(_))
        ));

        let mut bad_json = Vec::new();
        let payload = b"{not-json";
        bad_json.extend_from_slice(&(payload.len() as u32).to_ne_bytes());
        bad_json.extend_from_slice(payload);
        assert!(matches!(
            read_message(&mut Cursor::new(bad_json)),
            Err(GreetdError::Protocol(_))
        ));
    }

    #[test]
    fn unix_greetd_roundtrip_over_socket_pair() {
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        let handle = std::thread::spawn(move || {
            let mut len_buf = [0u8; 4];
            server_stream.read_exact(&mut len_buf).unwrap();
            let len = u32::from_ne_bytes(len_buf) as usize;
            let mut req_buf = vec![0u8; len];
            server_stream.read_exact(&mut req_buf).unwrap();
            let req_text = std::str::from_utf8(&req_buf).unwrap();
            assert!(req_text.contains("create_session"));

            let resp = br#"{"type":"auth_message","auth_message_type":"secret","auth_message":"Password:"}"#;
            server_stream
                .write_all(&(resp.len() as u32).to_ne_bytes())
                .unwrap();
            server_stream.write_all(resp).unwrap();
            server_stream.flush().unwrap();
        });

        let mut client = UnixGreetd::from_stream(client_stream);
        let resp = client
            .send(&Request::CreateSession {
                username: "alice".into(),
            })
            .unwrap();
        assert_eq!(
            resp,
            Response::AuthMessage {
                auth_message_type: AuthMessageType::Secret,
                auth_message: "Password:".into(),
            }
        );
        handle.join().unwrap();
    }

    #[test]
    fn mock_greetd_supports_retry_multistep_and_cancel() {
        let mut mock = MockGreetd::multi_step(
            "alice",
            "hunter2",
            Some("Welcome to DELIMA".into()),
            Some("998877".into()),
        );

        // Step 1: create_session -> Info
        assert_eq!(
            mock.send(&Request::CreateSession {
                username: "alice".into()
            })
            .unwrap(),
            Response::AuthMessage {
                auth_message_type: AuthMessageType::Info,
                auth_message: "Welcome to DELIMA".into(),
            }
        );
        // Step 2: ack info -> Secret
        assert_eq!(
            mock.send(&Request::PostAuthMessageResponse { response: None })
                .unwrap(),
            Response::AuthMessage {
                auth_message_type: AuthMessageType::Secret,
                auth_message: "Password:".into(),
            }
        );
        // Wrong password fails cleanly.
        assert!(matches!(
            mock.send(&Request::PostAuthMessageResponse {
                response: Some("wrong".into())
            })
            .unwrap(),
            Response::Error {
                error_type: ErrorType::AuthError,
                ..
            }
        ));

        // Retry with right password -> Visible OTP -> Success -> StartSession
        let _ = mock
            .send(&Request::CreateSession {
                username: "alice".into(),
            })
            .unwrap();
        let _ = mock
            .send(&Request::PostAuthMessageResponse { response: None })
            .unwrap();
        assert_eq!(
            mock.send(&Request::PostAuthMessageResponse {
                response: Some("hunter2".into())
            })
            .unwrap(),
            Response::AuthMessage {
                auth_message_type: AuthMessageType::Visible,
                auth_message: "Verification code:".into(),
            }
        );
        assert_eq!(
            mock.send(&Request::PostAuthMessageResponse {
                response: Some("998877".into())
            })
            .unwrap(),
            Response::Success
        );
        assert_eq!(
            mock.send(&Request::StartSession {
                cmd: vec!["delima-session".into()],
                env: vec!["XDG_SESSION_TYPE=wayland".into()],
            })
            .unwrap(),
            Response::Success
        );

        // Cancel resets cleanly.
        assert_eq!(
            mock.send(&Request::CancelSession).unwrap(),
            Response::Success
        );
    }
}
