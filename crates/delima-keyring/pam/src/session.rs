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
const SPAWN_TIMEOUT: Duration = Duration::from_secs(10);
/// How long to keep polling when another session component (systemd user unit, D-Bus
/// activation, `delima-session`) wins the control socket just after our spawn attempt.
const UNLOCK_GRACE: Duration = Duration::from_secs(3);
/// Poll interval while waiting for the session daemon.
const POLL_INTERVAL: Duration = Duration::from_millis(25);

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
        let runtime = self.runtime_dir();
        let current = runtime.join("delima-keyring").join("control.sock");
        let legacy = runtime.join("cherry-keyring").join("control.sock");
        if !current.exists() && legacy.exists() {
            return legacy;
        }
        current
    }

    /// The target user's runtime directory. PAM's process environment is imported by
    /// greetd, but `pam_systemd` publishes `XDG_RUNTIME_DIR` through the PAM environment
    /// only, so it can be absent or belong to root here. Trust it only when the target
    /// user owns it; otherwise derive the standard path from the resolved uid.
    pub fn runtime_dir(&self) -> PathBuf {
        match nonempty_env("XDG_RUNTIME_DIR").map(PathBuf::from) {
            Some(dir) if path_owned_by(&dir, self.uid) => dir,
            _ => PathBuf::from(format!("/run/user/{}", self.uid)),
        }
    }

    /// The user session bus to hand to a daemon spawned from PAM.
    ///
    /// An explicit address is used only when its socket belongs to the target user, so a
    /// root or system-bus address inherited by greetd can never make the daemon claim
    /// `org.freedesktop.secrets` on the wrong bus. Otherwise the per-user bus socket is
    /// used when it exists (`pam_systemd` creates it before this module runs).
    fn bus_address(&self, runtime: &Path) -> Option<String> {
        select_bus_address(
            self.uid,
            runtime,
            nonempty_env("DBUS_SESSION_BUS_ADDRESS"),
        )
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

/// Whether `path` exists and is owned by `uid`.
fn path_owned_by(path: &Path, uid: u32) -> bool {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path)
        .map(|metadata| metadata.uid() == uid)
        .unwrap_or(false)
}

/// Pick the user bus address for a PAM-spawned daemon. See [`TargetUser::bus_address`].
fn select_bus_address(uid: u32, runtime: &Path, explicit: Option<String>) -> Option<String> {
    if let Some(address) = explicit {
        if unix_socket_path(&address).is_some_and(|path| path_owned_by(&path, uid)) {
            return Some(address);
        }
    }
    let bus = runtime.join("bus");
    bus.exists().then(|| format!("unix:path={}", bus.display()))
}

/// Extract the filesystem path from a `unix:path=...` D-Bus address.
fn unix_socket_path(address: &str) -> Option<PathBuf> {
    let transport = address.strip_prefix("unix:")?;
    transport
        .split(',')
        .find_map(|field| field.strip_prefix("path="))
        .map(PathBuf::from)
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
    let runtime = user.runtime_dir();
    let bus = user.bus_address(&runtime);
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
        .env("XDG_RUNTIME_DIR", &runtime)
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
            // A concurrent daemon (systemd user unit, D-Bus activation, delima-session)
            // may have won the socket or the bus name. Treat our child's exit as
            // "unavailable" and let the caller poll for the winner rather than
            // reporting a wrong passphrase the daemon never evaluated.
            Ok(Some(_status)) => return Some(4),
            Ok(None) => {}
            Err(_) => return None,
        }
        std::thread::sleep(POLL_INTERVAL);
    }
    None
}

/// Map a control-socket status byte to a final session outcome. Transient statuses
/// (denied while credentials settle, failed while another writer holds the vault) are
/// not final: the caller may retry against the daemon that wins the socket.
fn classify(status: u8, spawned: bool) -> Option<SessionOutcome> {
    match status {
        STATUS_OK => Some(SessionOutcome::Unlocked { spawned }),
        STATUS_WRONG_PASSPHRASE => Some(SessionOutcome::Rejected),
        _ => None,
    }
}

/// Unlock `user`'s vault for the session. Never logs or returns secret material.
pub fn unlock_for_user(name: &str, passphrase: &[u8]) -> SessionOutcome {
    let Some(user) = resolve_user(name) else {
        return SessionOutcome::NoUser;
    };
    let socket = user.control_socket();
    if let Some(status) = try_existing_daemon(&user, &socket, passphrase) {
        if let Some(outcome) = classify(status, false) {
            return outcome;
        }
    }
    if let Some(status) = spawn_daemon(&user, &socket, passphrase) {
        if let Some(outcome) = classify(status, true) {
            return outcome;
        }
    }
    // We lost the startup race or the daemon that answered was still settling. The
    // winner (systemd unit, D-Bus activation, or delima-session) may bind the socket a
    // few hundred milliseconds later; retry instead of leaving the vault locked until
    // the next login.
    let deadline = Instant::now() + UNLOCK_GRACE;
    loop {
        if let Some(status) = try_existing_daemon(&user, &socket, passphrase) {
            if let Some(outcome) = classify(status, false) {
                return outcome;
            }
        }
        if Instant::now() >= deadline {
            return SessionOutcome::SocketUnavailable;
        }
        std::thread::sleep(POLL_INTERVAL);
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn scratch(name: &str) -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock after epoch")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "delima-pam-{name}-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir(&path).expect("create scratch dir");
        path
    }

    #[test]
    fn bus_address_uses_the_user_runtime_bus() {
        let dir = scratch("bus");
        let bus = dir.join("bus");
        std::fs::write(&bus, b"").unwrap();
        use std::os::unix::fs::MetadataExt;
        let uid = std::fs::metadata(&dir).unwrap().uid();
        assert_eq!(
            select_bus_address(uid, &dir, None),
            Some(format!("unix:path={}", bus.display()))
        );
        // A foreign explicit address is ignored in favour of the owned runtime bus.
        assert_eq!(
            select_bus_address(uid, &dir, Some("unix:path=/does/not/exist".to_string())),
            Some(format!("unix:path={}", bus.display()))
        );
        // An explicit address owned by the target user is preserved verbatim.
        let explicit = format!("unix:path={}", bus.display());
        assert_eq!(
            select_bus_address(uid, &dir, Some(explicit.clone())),
            Some(explicit)
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn missing_runtime_bus_falls_back_to_control_only() {
        let dir = scratch("no-bus");
        use std::os::unix::fs::MetadataExt;
        let uid = std::fs::metadata(&dir).unwrap().uid();
        assert_eq!(select_bus_address(uid, &dir, None), None);
        std::fs::remove_dir_all(dir).unwrap();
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
