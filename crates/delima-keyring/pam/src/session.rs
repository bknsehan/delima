//! Session-side work: resolve the login user, reach (or start) `delima-keyringd`, and hand
//! over the passphrase over a private channel.
//!
//! Two paths exist, in order:
//!
//! 1. **connect** — a daemon is already listening on the user's control socket. When the
//!    module already runs as the target user (the normal `pam_unix`-less case and every
//!    sandbox test) the request is written directly; only when running as root does a
//!    forked helper drop to `(uid, gid)` first, and that child uses raw syscalls only.
//! 2. **spawn** — no socket. `delima-keyringd` is started as the target user with the
//!    passphrase written to its stdin (`--unlock-passphrase-fd 0`). The secret never
//!    appears in `argv`, the environment, or `/proc/<pid>/cmdline`; the pipe is closed by
//!    the parent as soon as the write completes.
//!
//! Configuration (all optional, all overridable for sandbox tests):
//!
//! | Variable | Meaning |
//! |---|---|
//! | `DELIMA_KEYRING_PAM_SOCKET` (legacy `CHERRY_KEYRING_PAM_SOCKET`) | control socket path |
//! | `DELIMA_KEYRING_PAM_VAULT_DIR` (legacy `CHERRY_KEYRING_PAM_VAULT_DIR`) | vault directory |
//! | `DELIMA_KEYRINGD` (legacy `CHERRY_KEYRINGD`) | daemon binary |
//! | `DBUS_SESSION_BUS_ADDRESS` | inherited by a spawned daemon; absent → `--control-only` |

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::io::Write;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use delima_keyring::control::Request;
use zeroize::Zeroizing;

/// How long to wait for a freshly spawned daemon to bind its control socket.
const SPAWN_TIMEOUT: Duration = Duration::from_secs(20);

/// Status byte returned by the daemon (`control::Status` discriminant).
const STATUS_OK: u8 = 0;
const STATUS_WRONG_PASSPHRASE: u8 = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionOutcome {
    /// The vault is unlocked (through an existing daemon or a freshly spawned one).
    Unlocked { spawned: bool },
    /// `getpwnam_r` found no such user.
    NoUser,
    /// No socket and no daemon could be started.
    SocketUnavailable,
    /// A daemon answered, but rejected the passphrase.
    Rejected,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetUser {
    pub name: String,
    pub uid: u32,
    pub gid: u32,
    pub home: PathBuf,
}

impl TargetUser {
    /// Control socket for this user: `DELIMA_KEYRING_PAM_SOCKET`, else
    /// `$XDG_RUNTIME_DIR/delima-keyring/control.sock`, else `/run/user/<uid>/...`.
    /// A still-running legacy `cherry-keyring/control.sock` is used as a fallback if the
    /// new socket does not exist.
    pub fn control_socket(&self) -> PathBuf {
        if let Some(explicit) = nonempty_env_compat(
            "DELIMA_KEYRING_PAM_SOCKET",
            "CHERRY_KEYRING_PAM_SOCKET",
        ) {
            return PathBuf::from(explicit);
        }
        let runtime = nonempty_env("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(format!("/run/user/{}", self.uid)));
        let current = runtime.join("delima-keyring").join("control.sock");
        let legacy = runtime.join("cherry-keyring").join("control.sock");
        if !current.exists() && legacy.exists() {
            return legacy;
        }
        current
    }

    /// Vault directory: explicit `DELIMA_KEYRING_PAM_VAULT_DIR`, else production default
    /// `<home>/.local/share/delima-keyring/vault`.
    pub fn vault_dir(&self) -> PathBuf {
        if let Some(explicit) = explicit_vault_dir() {
            return explicit;
        }
        self.home.join(".local/share/delima-keyring/vault")
    }

    /// Legacy prototype vault directory, used only for diagnostics on spawn failure.
    fn legacy_vault_dir(&self) -> PathBuf {
        self.home.join(".local/share/cherry-keyring/vault")
    }

    fn needs_privilege_drop(&self) -> bool {
        // SAFETY: `geteuid`/`getegid` are always safe to call.
        let (euid, egid) = unsafe { (libc::geteuid(), libc::getegid()) };
        euid != self.uid || egid != self.gid
    }
}

fn nonempty_env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

fn nonempty_env_compat(name: &str, legacy: &str) -> Option<String> {
    nonempty_env(name).or_else(|| nonempty_env(legacy))
}

fn explicit_vault_dir() -> Option<PathBuf> {
    nonempty_env_compat(
        "DELIMA_KEYRING_PAM_VAULT_DIR",
        "CHERRY_KEYRING_PAM_VAULT_DIR",
    )
    .map(PathBuf::from)
}

/// Look up a user with `getpwnam_r` (thread-safe, no static buffer reuse).
pub fn resolve_user(name: &str) -> Option<TargetUser> {
    let cname = CString::new(name).ok()?;
    let mut buf = vec![0 as c_char; 4096];
    // SAFETY: `passwd` is a plain-old-data struct that PAM/libc fill in; zeroing it is the
    // documented starting state for `getpwnam_r`.
    let mut passwd: libc::passwd = unsafe { std::mem::zeroed() };
    let mut result: *mut libc::passwd = std::ptr::null_mut();
    // SAFETY: all pointers are valid for the duration of the call; `buf` backs the strings
    // that `passwd` points into.
    let rc = unsafe {
        libc::getpwnam_r(
            cname.as_ptr(),
            &mut passwd,
            buf.as_mut_ptr(),
            buf.len(),
            &mut result,
        )
    };
    if rc != 0 || result.is_null() {
        return None;
    }
    // SAFETY: `passwd` points at NUL-terminated strings inside `buf` (or static strings).
    let home = unsafe { cstr_to_path(passwd.pw_dir) }?;
    Some(TargetUser {
        name: name.to_string(),
        uid: passwd.pw_uid,
        gid: passwd.pw_gid,
        home,
    })
}

/// # Safety
/// `ptr` must be null or a valid NUL-terminated C string.
unsafe fn cstr_to_path(ptr: *const c_char) -> Option<PathBuf> {
    if ptr.is_null() {
        return None;
    }
    // SAFETY: guaranteed by the caller.
    let bytes = unsafe { CStr::from_ptr(ptr) }.to_bytes();
    Some(PathBuf::from(String::from_utf8_lossy(bytes).into_owned()))
}

/// Drop to `(uid, gid)` with supplementary groups. Must run in a child process.
///
/// # Safety
/// Irreversibly changes the calling process's credentials; only call after `fork` or in
/// `pre_exec`.
unsafe fn drop_privileges(uid: u32, gid: u32, user: &CStr) -> std::io::Result<()> {
    // SAFETY: `geteuid`/`getegid` are safe to call.
    let (euid, egid) = unsafe { (libc::geteuid(), libc::getegid()) };
    if euid == uid && egid == gid {
        return Ok(());
    }
    if euid != 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "not root; cannot switch to the target user",
        ));
    }
    // SAFETY: `user` is a valid C string and this runs in a soon-to-exec child.
    if unsafe { libc::initgroups(user.as_ptr(), gid as libc::gid_t) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: single-threaded child after fork/pre_exec.
    if unsafe { libc::setgid(gid as libc::gid_t) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: as above.
    if unsafe { libc::setuid(uid as libc::uid_t) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Write one frame to the control socket and read back the status byte.
///
/// Uses raw syscalls only, so it is safe to call between `fork` and `_exit`.
fn send_frame_raw(socket_path: &CStr, frame: &[u8]) -> Option<u8> {
    // SAFETY: `sun_path` is a fixed array; we zero it and copy a NUL-terminated path.
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let bytes = socket_path.to_bytes();
    if bytes.len() >= addr.sun_path.len() {
        return None;
    }
    for (dst, src) in addr.sun_path.iter_mut().zip(bytes.iter()) {
        *dst = *src as c_char;
    }
    let addr_len = (std::mem::size_of::<libc::sa_family_t>() + bytes.len() + 1) as libc::socklen_t;
    // SAFETY: all calls operate on fds we own and valid buffers.
    unsafe {
        let fd = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
        if fd < 0 {
            return None;
        }
        let connected = libc::connect(fd, (&raw const addr).cast::<libc::sockaddr>(), addr_len);
        if connected != 0 {
            libc::close(fd);
            return None;
        }
        let mut written = 0usize;
        while written < frame.len() {
            let n = libc::write(
                fd,
                frame[written..].as_ptr().cast::<c_void>(),
                frame.len() - written,
            );
            if n <= 0 {
                libc::close(fd);
                return None;
            }
            written += n as usize;
        }
        let mut header = [0u8; 9];
        let mut got = 0usize;
        while got < header.len() {
            let n = libc::read(
                fd,
                header[got..].as_mut_ptr().cast::<c_void>(),
                header.len() - got,
            );
            if n <= 0 {
                libc::close(fd);
                return None;
            }
            got += n as usize;
        }
        libc::close(fd);
        if &header[..4] != b"CKR1" {
            return None;
        }
        Some(header[4])
    }
}

/// Run `body` in a forked child that has dropped to `(uid, gid)`, returning its status.
///
/// The child body must be async-signal-safe: only raw syscalls, no allocation.
fn in_child_as_user<F>(user: &TargetUser, body: F) -> Option<u8>
where
    F: FnOnce() -> Option<u8>,
{
    let cname = CString::new(user.name.as_str()).ok()?;
    let mut fds = [0 as c_int; 2];
    // SAFETY: `fds` is a valid two-element array.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return None;
    }
    let (read_fd, write_fd) = (fds[0], fds[1]);
    // SAFETY: the child only runs `body`, which is required to be async-signal-safe, and
    // then `_exit`s without unwinding or returning into the parent's stack.
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        // SAFETY: both fds belong to this process.
        unsafe {
            libc::close(read_fd);
            libc::close(write_fd);
        }
        return None;
    }
    if pid == 0 {
        // SAFETY: closes the read end in the child.
        unsafe { libc::close(read_fd) };
        let status = match unsafe { drop_privileges(user.uid, user.gid, &cname) } {
            Ok(()) => body().unwrap_or(255),
            Err(_) => 254,
        };
        let byte = [status];
        // SAFETY: `write_fd` is owned by the child.
        unsafe {
            libc::write(write_fd, byte.as_ptr().cast::<c_void>(), 1);
            libc::close(write_fd);
            libc::_exit(0);
        }
    }

    // Parent.
    // SAFETY: the parent only reads from `read_fd` and closes both ends.
    unsafe { libc::close(write_fd) };
    let mut byte = [0u8; 1];
    // SAFETY: `read_fd` is valid and `byte` has room for one byte.
    let got = unsafe { libc::read(read_fd, byte.as_mut_ptr().cast::<c_void>(), 1) };
    // SAFETY: `read_fd` is still owned here.
    unsafe { libc::close(read_fd) };
    let mut status = 0 as c_int;
    // SAFETY: `pid` is our child.
    unsafe { libc::waitpid(pid, &mut status, 0) };
    if got == 1 { Some(byte[0]) } else { None }
}

/// Send one request and return the daemon's status byte, dropping privileges if needed.
fn send_request(user: &TargetUser, socket: &Path, request: &Request) -> Option<u8> {
    let socket = CString::new(socket.as_os_str().as_encoded_bytes()).ok()?;
    let frame = Zeroizing::new(request.encode());
    if !user.needs_privilege_drop() {
        return send_frame_raw(&socket, &frame);
    }
    in_child_as_user(user, || send_frame_raw(&socket, &frame))
}

/// Try the existing-daemon path. `None` means "no daemon answered".
fn try_existing_daemon(user: &TargetUser, socket: &Path, passphrase: &[u8]) -> Option<u8> {
    if !socket.exists() {
        return None;
    }
    send_request(
        user,
        socket,
        &Request::UnlockOrInit(Zeroizing::new(passphrase.to_vec())),
    )
}

/// Start `delima-keyringd` as the target user with the passphrase on stdin.
fn spawn_daemon(user: &TargetUser, socket: &Path, passphrase: &[u8]) -> Option<u8> {
    let binary =
        nonempty_env_compat("DELIMA_KEYRINGD", "CHERRY_KEYRINGD")
            .unwrap_or_else(|| "delima-keyringd".to_string());
    let bus = nonempty_env("DBUS_SESSION_BUS_ADDRESS");
    let mut command = Command::new(&binary);
    command
        .arg("--production")
        .arg("--control-socket")
        .arg(socket)
        .arg("--control-uid")
        .arg(user.uid.to_string())
        .arg("--unlock-passphrase-fd")
        .arg("0")
        .arg("--init-if-missing")
        .env_clear()
        .env("HOME", &user.home)
        .env("USER", &user.name)
        .env("LOGNAME", &user.name)
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    // Explicit sandbox/override vault dirs are passed through; otherwise the daemon's
    // `--production` mode resolves `$XDG_DATA_HOME/delima-keyring/vault` and migrates an
    // existing legacy cherry-keyring vault.
    if let Some(explicit_vault) = explicit_vault_dir() {
        command.arg("--vault-dir").arg(explicit_vault);
    }
    match bus {
        Some(address) => {
            command.env("DBUS_SESSION_BUS_ADDRESS", address);
        }
        None => {
            command.arg("--control-only");
        }
    }
    if let Some(runtime) = nonempty_env("XDG_RUNTIME_DIR") {
        command.env("XDG_RUNTIME_DIR", runtime);
    }
    if let Some(data_home) = nonempty_env("XDG_DATA_HOME") {
        command.env("XDG_DATA_HOME", data_home);
    }
    if user.needs_privilege_drop() {
        let cname = CString::new(user.name.as_str()).ok()?;
        let (uid, gid) = (user.uid, user.gid);
        // SAFETY: the closure only calls async-signal-safe libc credential functions.
        unsafe {
            command.pre_exec(move || drop_privileges(uid, gid, &cname));
        }
    }
    let mut child = command.spawn().ok()?;
    {
        let mut stdin = child.stdin.take()?;
        let mut secret = Zeroizing::new(passphrase.to_vec());
        // A single line; the daemon trims the trailing newline.
        secret.push(b'\n');
        let _ = stdin.write_all(&secret);
        let _ = stdin.flush();
        // Dropping `stdin` closes the pipe, so the daemon's read reaches EOF.
    }

    let deadline = Instant::now() + SPAWN_TIMEOUT;
    while Instant::now() < deadline {
        if socket.exists() {
            if let Some(status) = try_existing_daemon(user, socket, passphrase) {
                return Some(status);
            }
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                // The daemon refused the vault (wrong passphrase) or could not start.
                let initialized = user.vault_dir().join("vault.ckv").exists()
                    || user.legacy_vault_dir().join("vault.ckv").exists();
                return Some(if status.success() {
                    4
                } else if initialized {
                    STATUS_WRONG_PASSPHRASE
                } else {
                    4
                });
            }
            Ok(None) => {}
            Err(_) => return None,
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    None
}

/// Unlock `user`'s vault for the session. Never logs or returns secret material.
pub fn unlock_for_user(name: &str, passphrase: &[u8]) -> SessionOutcome {
    let Some(user) = resolve_user(name) else {
        return SessionOutcome::NoUser;
    };
    let socket = user.control_socket();
    if let Some(status) = try_existing_daemon(&user, &socket, passphrase) {
        return match status {
            STATUS_OK => SessionOutcome::Unlocked { spawned: false },
            STATUS_WRONG_PASSPHRASE => SessionOutcome::Rejected,
            _ => SessionOutcome::SocketUnavailable,
        };
    }
    match spawn_daemon(&user, &socket, passphrase) {
        Some(STATUS_OK) => SessionOutcome::Unlocked { spawned: true },
        Some(STATUS_WRONG_PASSPHRASE) => SessionOutcome::Rejected,
        Some(_) | None => SessionOutcome::SocketUnavailable,
    }
}

/// Lock the vault again at session close.
pub fn lock_for_user(name: &str) -> Result<(), String> {
    let Some(user) = resolve_user(name) else {
        return Err("unknown user".to_string());
    };
    let socket = user.control_socket();
    match send_request(&user, &socket, &Request::Lock) {
        Some(STATUS_OK) | None => Ok(()),
        Some(_) => Err("the daemon refused the lock request".to_string()),
    }
}

/// Change the vault password at `pam_sm_chauthtok`.
pub fn change_password_for_user(name: &str, old: &[u8], new: &[u8]) -> Result<(), String> {
    let Some(user) = resolve_user(name) else {
        return Err("unknown user".to_string());
    };
    let socket = user.control_socket();
    let request = Request::ChangePassword {
        old: Zeroizing::new(old.to_vec()),
        new: Zeroizing::new(new.to_vec()),
    };
    match send_request(&user, &socket, &request) {
        Some(STATUS_OK) => Ok(()),
        Some(STATUS_WRONG_PASSPHRASE) => Err("wrong old passphrase".to_string()),
        _ => Err("the daemon could not change the password".to_string()),
    }
}
