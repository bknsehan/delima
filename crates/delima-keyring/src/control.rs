//! Authenticated UNIX control socket for the daemon.
//!
//! `delima-keyringd --control-socket <path>` listens on a private UNIX socket that a PAM
//! module (or a test harness) uses to unlock the `login` vault without ever putting a
//! passphrase on a command line.
//!
//! Security properties:
//!
//! - the socket is created `0600` inside a `0700` parent directory, and the parent is
//!   checked after `bind` so a pre-existing permissive directory cannot widen it;
//! - every connection is authenticated with `SO_PEERCRED`: the caller's effective UID must
//!   be the daemon's own UID (the vault owner) or root, which PAM uses to hand a session
//!   over before dropping privileges;
//! - frames are magic-tagged, versioned and length-prefixed, with a hard size cap;
//! - passphrase buffers are `Zeroizing<Vec<u8>>` and never logged or echoed.
//!
//! The protocol is little-endian and binary (see [`Request`] / [`Response`]).
//!
//! ```text
//! request : "CKQ1" | op:u8 | len:u32 | payload[len]
//! response: "CKR1" | status:u8 | len:u32 | payload[len]
//! ```

use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use zeroize::Zeroizing;

use crate::vault::VaultError;

pub const REQUEST_MAGIC: [u8; 4] = *b"CKQ1";
pub const RESPONSE_MAGIC: [u8; 4] = *b"CKR1";
pub const PROTOCOL_VERSION: u8 = 1;
/// Upper bound for a single frame payload (a passphrase is never this large).
pub const MAX_FRAME: usize = 16 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Op {
    UnlockOrInit = 1,
    ChangePassword = 2,
    Lock = 3,
    Status = 4,
}

impl Op {
    fn from_u8(value: u8) -> Option<Self> {
        match value {
            1 => Some(Self::UnlockOrInit),
            2 => Some(Self::ChangePassword),
            3 => Some(Self::Lock),
            4 => Some(Self::Status),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Status {
    Ok = 0,
    Denied = 1,
    BadRequest = 2,
    WrongPassphrase = 3,
    Locked = 4,
    Failed = 5,
}

impl Status {
    fn from_u8(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Ok),
            1 => Some(Self::Denied),
            2 => Some(Self::BadRequest),
            3 => Some(Self::WrongPassphrase),
            4 => Some(Self::Locked),
            5 => Some(Self::Failed),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Denied => "denied",
            Self::BadRequest => "bad-request",
            Self::WrongPassphrase => "wrong-passphrase",
            Self::Locked => "locked",
            Self::Failed => "failed",
        }
    }
}

/// Decoded request. Passphrase payloads zeroize when dropped.
#[derive(Debug)]
pub enum Request {
    UnlockOrInit(Zeroizing<Vec<u8>>),
    ChangePassword {
        old: Zeroizing<Vec<u8>>,
        new: Zeroizing<Vec<u8>>,
    },
    Lock,
    Status,
}

impl Request {
    pub fn op(&self) -> Op {
        match self {
            Self::UnlockOrInit(_) => Op::UnlockOrInit,
            Self::ChangePassword { .. } => Op::ChangePassword,
            Self::Lock => Op::Lock,
            Self::Status => Op::Status,
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut payload = Vec::new();
        match self {
            Self::UnlockOrInit(passphrase) => put_bytes(&mut payload, passphrase),
            Self::ChangePassword { old, new } => {
                put_bytes(&mut payload, old);
                put_bytes(&mut payload, new);
            }
            Self::Lock | Self::Status => {}
        }
        let mut out = Vec::with_capacity(9 + payload.len());
        out.extend_from_slice(&REQUEST_MAGIC);
        out.push(self.op() as u8);
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&payload);
        out
    }

    pub fn decode(frame: &[u8]) -> Result<Self, FrameError> {
        let (op, payload) = split_frame(frame, &REQUEST_MAGIC)?;
        let op = Op::from_u8(op).ok_or(FrameError::UnknownOp(op))?;
        let mut cursor = Cursor::new(payload);
        let request = match op {
            Op::UnlockOrInit => Self::UnlockOrInit(cursor.take_bytes()?),
            Op::ChangePassword => Self::ChangePassword {
                old: cursor.take_bytes()?,
                new: cursor.take_bytes()?,
            },
            Op::Lock => Self::Lock,
            Op::Status => Self::Status,
        };
        cursor.finish()?;
        Ok(request)
    }
}

/// A successful response payload is a short human-readable line; failures carry a message.
#[derive(Debug)]
pub struct Response {
    pub status: Status,
    pub payload: String,
}

impl Response {
    pub fn ok(payload: impl Into<String>) -> Self {
        Self {
            status: Status::Ok,
            payload: payload.into(),
        }
    }

    pub fn error(status: Status, payload: impl Into<String>) -> Self {
        Self {
            status,
            payload: payload.into(),
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let payload = self.payload.as_bytes();
        let mut out = Vec::with_capacity(9 + payload.len());
        out.extend_from_slice(&RESPONSE_MAGIC);
        out.push(self.status as u8);
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(payload);
        out
    }

    pub fn decode(frame: &[u8]) -> Result<Self, FrameError> {
        let (status, payload) = split_frame(frame, &RESPONSE_MAGIC)?;
        let status = Status::from_u8(status).ok_or(FrameError::UnknownStatus(status))?;
        let payload = std::str::from_utf8(payload)
            .map_err(|_| FrameError::Malformed("payload is not UTF-8".to_string()))?
            .to_string();
        Ok(Self { status, payload })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum FrameError {
    #[error("frame is truncated")]
    Truncated,
    #[error("frame magic does not match")]
    BadMagic,
    #[error("frame payload is too large")]
    TooLarge,
    #[error("unknown operation {0}")]
    UnknownOp(u8),
    #[error("unknown status {0}")]
    UnknownStatus(u8),
    #[error("malformed frame: {0}")]
    Malformed(String),
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
}

fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(bytes);
}

fn split_frame<'a>(frame: &'a [u8], magic: &[u8; 4]) -> Result<(u8, &'a [u8]), FrameError> {
    if frame.len() < 9 {
        return Err(FrameError::Truncated);
    }
    if &frame[..4] != magic {
        return Err(FrameError::BadMagic);
    }
    let code = frame[4];
    let len = u32::from_le_bytes([frame[5], frame[6], frame[7], frame[8]]) as usize;
    if len > MAX_FRAME {
        return Err(FrameError::TooLarge);
    }
    let payload = &frame[9..];
    if payload.len() != len {
        return Err(FrameError::Malformed(format!(
            "length field says {len} bytes, frame carries {}",
            payload.len()
        )));
    }
    Ok((code, payload))
}

struct Cursor<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Cursor<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, at: 0 }
    }

    fn take_bytes(&mut self) -> Result<Zeroizing<Vec<u8>>, FrameError> {
        let len = self.take_u32()? as usize;
        if len > MAX_FRAME || self.at + len > self.bytes.len() {
            return Err(FrameError::Malformed(
                "field length out of range".to_string(),
            ));
        }
        let out = Zeroizing::new(self.bytes[self.at..self.at + len].to_vec());
        self.at += len;
        Ok(out)
    }

    fn take_u32(&mut self) -> Result<u32, FrameError> {
        if self.at + 4 > self.bytes.len() {
            return Err(FrameError::Truncated);
        }
        let value = u32::from_le_bytes([
            self.bytes[self.at],
            self.bytes[self.at + 1],
            self.bytes[self.at + 2],
            self.bytes[self.at + 3],
        ]);
        self.at += 4;
        Ok(value)
    }

    fn finish(&self) -> Result<(), FrameError> {
        if self.at == self.bytes.len() {
            Ok(())
        } else {
            Err(FrameError::Malformed(
                "trailing bytes in payload".to_string(),
            ))
        }
    }
}

// ---------------------------------------------------------------------------
// Server side
// ---------------------------------------------------------------------------

/// What a control request did, so the daemon can log it without secrets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnlockOutcome {
    /// An existing vault was unlocked with the supplied passphrase.
    Unlocked,
    /// No vault existed and one was created (`--init-if-missing` semantics).
    Initialized,
    /// The vault was already unlocked; the passphrase was verified first.
    AlreadyUnlocked,
}

impl UnlockOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unlocked => "unlocked",
            Self::Initialized => "initialized",
            Self::AlreadyUnlocked => "already-unlocked",
        }
    }
}

/// Snapshot reported by `Status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ControlStatus {
    pub initialized: bool,
    pub unlocked: bool,
    pub collections: usize,
    pub locked_collections: usize,
}

impl ControlStatus {
    pub fn encode(&self) -> String {
        format!(
            "initialized={} unlocked={} collections={} locked={}",
            u8::from(self.initialized),
            u8::from(self.unlocked),
            self.collections,
            self.locked_collections
        )
    }
}

/// The vault operations a control socket can drive. Implemented by the daemon state so the
/// socket and D-Bus share one vault and one master key.
pub trait ControlVault: Send + Sync {
    /// Unlock the `login` vault, or initialize it when `init_if_missing` is set and no
    /// vault exists. The implementation must clear the passphrase buffer itself only if it
    /// owns it; callers zeroize the frame buffer.
    fn unlock_or_init(&self, passphrase: &[u8]) -> Result<UnlockOutcome, VaultError>;

    fn change_password(&self, old: &[u8], new: &[u8]) -> Result<(), VaultError>;

    /// Drop the in-memory master key and plaintext state.
    fn lock(&self) -> Result<(), VaultError>;

    fn status(&self) -> Result<ControlStatus, VaultError>;
}

/// Resolve the control socket path with the same safety lock as the vault directory:
/// an explicit path is required, and the platform default runtime paths are refused
/// unless the caller passed `--allow-default-dir`.
pub fn resolve_control_socket(
    explicit: Option<&Path>,
    allow_default: bool,
) -> Result<PathBuf, VaultError> {
    resolve_control_socket_with_mode(explicit, allow_default, false)
}

/// Resolve the control socket with an explicit production mode. Production permits an
/// omitted path (defaulting to `$XDG_RUNTIME_DIR/delima-keyring/control.sock`).
pub fn resolve_control_socket_with_mode(
    explicit: Option<&Path>,
    allow_default: bool,
    production: bool,
) -> Result<PathBuf, VaultError> {
    if production {
        return match explicit {
            Some(path) => Ok(path.to_path_buf()),
            None => default_control_socket().ok_or_else(|| {
                VaultError::DefaultDirRefused(
                    "$XDG_RUNTIME_DIR/delima-keyring/control.sock".to_string(),
                )
            }),
        };
    }
    let Some(path) = explicit else {
        let default = default_control_socket()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "$XDG_RUNTIME_DIR/delima-keyring/control.sock".to_string());
        return Err(VaultError::DefaultDirRefused(default));
    };
    if !allow_default {
        for default in [default_control_socket(), legacy_control_socket()]
            .into_iter()
            .flatten()
        {
            if same_path(path, &default) {
                return Err(VaultError::DefaultDirRefused(default.display().to_string()));
            }
        }
    }
    Ok(path.to_path_buf())
}

fn runtime_dir() -> PathBuf {
    match std::env::var_os("XDG_RUNTIME_DIR").filter(|value| !value.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => PathBuf::from(format!("/run/user/{}", rustix::process::getuid().as_raw())),
    }
}

/// Default production control socket.
pub fn default_control_socket() -> Option<PathBuf> {
    Some(runtime_dir().join("delima-keyring").join("control.sock"))
}

/// Legacy prototype control socket, still recognized for migration/fallback.
pub fn legacy_control_socket() -> Option<PathBuf> {
    Some(runtime_dir().join("cherry-keyring").join("control.sock"))
}

fn same_path(a: &Path, b: &Path) -> bool {
    let normalize = |path: &Path| {
        std::fs::canonicalize(path)
            .unwrap_or_else(|_| std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf()))
    };
    normalize(a) == normalize(b)
}

/// A bound control socket plus its accept loop.
pub struct ControlServer {
    path: PathBuf,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl ControlServer {
    /// Bind `path` with `0600` and spawn the accept loop.
    ///
    /// `allowed_uid` is the vault owner; root (uid 0) is always accepted because PAM runs
    /// as root before dropping to the user.
    pub fn bind(
        path: &Path,
        allowed_uid: u32,
        handler: Arc<dyn ControlVault>,
    ) -> Result<Self, VaultError> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                if !parent.exists() {
                    std::fs::create_dir_all(parent)?;
                    std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
                }
                // Never re-mode an existing directory (it may be a shared runtime dir);
                // refuse it when other users could reach the socket instead.
                let mode = std::fs::metadata(parent)?.permissions().mode() & 0o777;
                if mode & 0o077 != 0 {
                    return Err(VaultError::Io(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!(
                            "control socket directory {} is accessible by other users (mode {mode:o})",
                            parent.display()
                        ),
                    )));
                }
            }
        }
        if path.exists() {
            // A stale socket from a crashed daemon is fine to replace, but a live one is not.
            match UnixStream::connect(path) {
                Ok(_) => return Err(VaultError::SocketInUse(path.to_path_buf())),
                Err(_) => {
                    std::fs::remove_file(path)?;
                }
            }
        }
        let listener = UnixListener::bind(path)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        listener.set_nonblocking(false)?;
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = stop.clone();
        let thread_path = path.to_path_buf();
        let thread = std::thread::Builder::new()
            .name("delima-control".to_string())
            .spawn(move || {
                for stream in listener.incoming() {
                    if thread_stop.load(Ordering::Relaxed) {
                        break;
                    }
                    match stream {
                        Ok(stream) => {
                            let _ = handle_connection(stream, allowed_uid, handler.as_ref());
                        }
                        Err(error) => {
                            if thread_stop.load(Ordering::Relaxed) {
                                break;
                            }
                            eprintln!("delima-keyringd: control accept failed: {error}");
                        }
                    }
                }
                let _ = std::fs::remove_file(&thread_path);
            })
            .map_err(VaultError::Io)?;
        Ok(Self {
            path: path.to_path_buf(),
            stop,
            thread: Some(thread),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Stop the accept loop and remove the socket file.
    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // Wake the blocking `accept` with one throwaway connection.
        let _ = UnixStream::connect(&self.path);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        let _ = std::fs::remove_file(&self.path);
    }
}

impl Drop for ControlServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    let cred = rustix::net::sockopt::socket_peercred(stream)?;
    Ok(cred.uid.as_raw())
}

fn handle_connection(
    mut stream: UnixStream,
    allowed_uid: u32,
    handler: &dyn ControlVault,
) -> io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
    stream.set_write_timeout(Some(Duration::from_secs(30)))?;
    let uid = peer_uid(&stream)?;
    if uid != allowed_uid && uid != 0 {
        let response = Response::error(
            Status::Denied,
            format!("peer uid {uid} is not the vault owner ({allowed_uid})"),
        );
        let _ = stream.write_all(&response.encode());
        return Ok(());
    }

    let frame = match read_frame(&mut stream) {
        Ok(frame) => frame,
        Err(error) => {
            let response = Response::error(Status::BadRequest, error.to_string());
            let _ = stream.write_all(&response.encode());
            return Ok(());
        }
    };
    let response = match Request::decode(&frame) {
        Ok(request) => dispatch(request, handler),
        Err(error) => Response::error(Status::BadRequest, error.to_string()),
    };
    stream.write_all(&response.encode())
}

fn read_frame(stream: &mut UnixStream) -> Result<Vec<u8>, FrameError> {
    let mut header = [0u8; 9];
    stream.read_exact(&mut header)?;
    if header[..4] != REQUEST_MAGIC {
        return Err(FrameError::BadMagic);
    }
    let len = u32::from_le_bytes([header[5], header[6], header[7], header[8]]) as usize;
    if len > MAX_FRAME {
        return Err(FrameError::TooLarge);
    }
    let mut frame = Vec::with_capacity(9 + len);
    frame.extend_from_slice(&header);
    frame.resize(9 + len, 0);
    stream.read_exact(&mut frame[9..])?;
    Ok(frame)
}

fn dispatch(request: Request, handler: &dyn ControlVault) -> Response {
    match request {
        Request::UnlockOrInit(passphrase) => match handler.unlock_or_init(&passphrase) {
            Ok(outcome) => Response::ok(outcome.as_str()),
            Err(VaultError::Crypto(crate::crypto::CryptoError::Decrypt)) => {
                Response::error(Status::WrongPassphrase, "wrong passphrase")
            }
            Err(error) => Response::error(Status::Failed, error.to_string()),
        },
        Request::ChangePassword { old, new } => match handler.change_password(&old, &new) {
            Ok(()) => Response::ok("password-changed"),
            Err(VaultError::Crypto(crate::crypto::CryptoError::Decrypt)) => {
                Response::error(Status::WrongPassphrase, "wrong old passphrase")
            }
            Err(VaultError::Locked) => Response::error(Status::Locked, "vault is locked"),
            Err(error) => Response::error(Status::Failed, error.to_string()),
        },
        Request::Lock => match handler.lock() {
            Ok(()) => Response::ok("locked"),
            Err(error) => Response::error(Status::Failed, error.to_string()),
        },
        Request::Status => match handler.status() {
            Ok(status) => Response::ok(status.encode()),
            Err(error) => Response::error(Status::Failed, error.to_string()),
        },
    }
}

// ---------------------------------------------------------------------------
// Client side
// ---------------------------------------------------------------------------

/// Send one request and decode the response. Used by the PAM module's tests and by
/// operators debugging the socket with a small Rust helper.
pub fn request(socket: &Path, request: &Request) -> Result<Response, FrameError> {
    let mut stream = UnixStream::connect(socket)?;
    stream.set_read_timeout(Some(Duration::from_secs(60)))?;
    stream.set_write_timeout(Some(Duration::from_secs(60)))?;
    stream.write_all(&request.encode())?;
    stream.flush()?;
    let mut header = [0u8; 9];
    stream.read_exact(&mut header)?;
    if header[..4] != RESPONSE_MAGIC {
        return Err(FrameError::BadMagic);
    }
    let len = u32::from_le_bytes([header[5], header[6], header[7], header[8]]) as usize;
    if len > MAX_FRAME {
        return Err(FrameError::TooLarge);
    }
    let mut frame = Vec::with_capacity(9 + len);
    frame.extend_from_slice(&header);
    frame.resize(9 + len, 0);
    stream.read_exact(&mut frame[9..])?;
    Response::decode(&frame)
}

/// Convenience wrapper used by tests and the PAM harness.
pub fn unlock(socket: &Path, passphrase: &[u8]) -> Result<Response, FrameError> {
    request(
        socket,
        &Request::UnlockOrInit(Zeroizing::new(passphrase.to_vec())),
    )
}

pub fn status(socket: &Path) -> Result<Response, FrameError> {
    request(socket, &Request::Status)
}

pub fn lock(socket: &Path) -> Result<Response, FrameError> {
    request(socket, &Request::Lock)
}

pub fn change_password(socket: &Path, old: &[u8], new: &[u8]) -> Result<Response, FrameError> {
    request(
        socket,
        &Request::ChangePassword {
            old: Zeroizing::new(old.to_vec()),
            new: Zeroizing::new(new.to_vec()),
        },
    )
}

/// Re-exported so callers can build a `Status` payload without reaching into `vault`.
pub fn resolve_socket(explicit: Option<&Path>, allow_default: bool) -> Result<PathBuf, VaultError> {
    resolve_control_socket(explicit, allow_default)
}

/// Default runtime path (`$XDG_RUNTIME_DIR/delima-keyring/control.sock`), exposed so the
/// daemon can report it in errors.
pub fn runtime_socket_path() -> Option<PathBuf> {
    default_control_socket()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_roundtrip_and_rejects_malformed() {
        let request = Request::UnlockOrInit(Zeroizing::new(b"pass".to_vec()));
        let encoded = request.encode();
        let decoded = Request::decode(&encoded).unwrap();
        match decoded {
            Request::UnlockOrInit(pass) => assert_eq!(&pass[..], b"pass"),
            other => panic!("unexpected request {other:?}"),
        }

        let change = Request::ChangePassword {
            old: Zeroizing::new(b"old".to_vec()),
            new: Zeroizing::new(b"new".to_vec()),
        };
        match Request::decode(&change.encode()).unwrap() {
            Request::ChangePassword { old, new } => {
                assert_eq!(&old[..], b"old");
                assert_eq!(&new[..], b"new");
            }
            other => panic!("unexpected request {other:?}"),
        }

        let mut truncated = encoded.clone();
        truncated.pop();
        assert!(matches!(
            Request::decode(&truncated),
            Err(FrameError::Malformed(_))
        ));

        let mut oversized = encoded.clone();
        oversized[5..9].copy_from_slice(&(MAX_FRAME as u32 + 1).to_le_bytes());
        assert!(matches!(
            Request::decode(&oversized),
            Err(FrameError::TooLarge)
        ));

        let mut bad_magic = encoded.clone();
        bad_magic[0] = b'X';
        assert!(matches!(
            Request::decode(&bad_magic),
            Err(FrameError::BadMagic)
        ));

        let response = Response::ok("unlocked");
        let decoded = Response::decode(&response.encode()).unwrap();
        assert_eq!(decoded.status, Status::Ok);
        assert_eq!(decoded.payload, "unlocked");
    }

    #[test]
    fn control_socket_path_is_refused_by_default() {
        assert!(resolve_control_socket(None, false).is_err());
        assert!(resolve_control_socket(None, true).is_err());
        let custom = Path::new("/tmp/delima-keyring-test-control.sock");
        assert_eq!(resolve_control_socket(Some(custom), false).unwrap(), custom);
        if let Some(default) = runtime_socket_path() {
            assert!(resolve_control_socket(Some(&default), false).is_err());
            assert_eq!(
                resolve_control_socket(Some(&default), true).unwrap(),
                default
            );
        }
    }
}
