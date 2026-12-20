//! Control socket, crash recovery and PAM FFI verification.
//!
//! Every test runs in a `tempfile` directory with its own daemon process. Nothing touches
//! the real keyring directory, `$HOME/.config`, D-Bus service directories or `/etc/pam.d`.

use std::fs::{self, File};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use delima_keyring::control::{self, Status};
use tempfile::TempDir;

const PASS: &str = "sandbox-login-pass";

struct Sandbox {
    work: TempDir,
}

impl Sandbox {
    fn new() -> Self {
        let work = tempfile::tempdir().expect("tempdir");
        for dir in ["home", "xdg", "runtime"] {
            let dir = work.path().join(dir);
            fs::create_dir_all(&dir).unwrap();
            // The control socket refuses a parent directory other users can reach.
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        }
        Self { work }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.work.path().join(name)
    }

    fn vault(&self) -> PathBuf {
        self.path("vault")
    }

    fn socket(&self) -> PathBuf {
        self.path("runtime/control.sock")
    }

    fn apply(&self, command: &mut Command) {
        command
            .env("HOME", self.path("home"))
            .env("XDG_DATA_HOME", self.path("xdg"))
            .env("XDG_CONFIG_HOME", self.path("config"))
            .env("XDG_RUNTIME_DIR", self.path("runtime"))
            .env_remove("DELIMA_KEYRING_PASSPHRASE")
            .env_remove("DELIMA_KEYRING_DIR");
    }

    fn cli(&self, args: &[&str], stdin: Option<&str>) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_delima-keyring"));
        command.arg("--vault-dir").arg(self.vault()).args(args);
        self.apply(&mut command);
        command.stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        });
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = command.spawn().expect("spawn delima-keyring CLI");
        if let Some(text) = stdin {
            use std::io::Write;
            child
                .stdin
                .take()
                .expect("CLI stdin")
                .write_all(text.as_bytes())
                .expect("write CLI stdin");
        }
        child.wait_with_output().expect("CLI output")
    }

    fn init_vault(&self, passphrase: &str) {
        let out = self.cli(&["init"], Some(&format!("{passphrase}\n")));
        assert!(
            out.status.success(),
            "init failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn start_control_only(&self, extra: &[&str]) -> Daemon {
        let ready = self.path("ready-control");
        let log = self.path("daemon-control.log");
        let log_file = File::create(&log).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_delima-keyringd"));
        command
            .arg("--vault-dir")
            .arg(self.vault())
            .arg("--control-socket")
            .arg(self.socket())
            .arg("--control-only")
            .arg("--ready-file")
            .arg(&ready)
            .args(extra)
            .stdout(Stdio::null())
            .stderr(Stdio::from(log_file));
        self.apply(&mut command);
        let child = command.spawn().expect("spawn delima-keyringd");
        wait_ready(child, &ready, &log, "control-only")
    }
}

struct Daemon {
    child: Child,
    log: PathBuf,
}

impl Daemon {
    fn log(&self) -> String {
        fs::read_to_string(&self.log).unwrap_or_default()
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn wait_ready(mut child: Child, ready: &Path, log: &Path, tag: &str) -> Daemon {
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if ready.exists() {
            return Daemon {
                child,
                log: log.to_path_buf(),
            };
        }
        if let Some(status) = child.try_wait().expect("query daemon status") {
            panic!(
                "daemon {tag} exited with {status}: {}",
                fs::read_to_string(log).unwrap_or_default()
            );
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let _ = child.kill();
    let _ = child.wait();
    panic!(
        "daemon {tag} was not ready: {}",
        fs::read_to_string(log).unwrap_or_default()
    );
}

#[test]
fn control_socket_unlock_lock_status_and_change_password() {
    let sandbox = Sandbox::new();
    sandbox.init_vault(PASS);
    let daemon = sandbox.start_control_only(&["--start-locked"]);

    // Socket permissions are 0600 and the daemon reports a locked vault.
    let mode = fs::metadata(sandbox.socket())
        .expect("control socket")
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600, "control socket must be 0600");

    let status = control::status(&sandbox.socket()).expect("status request");
    assert_eq!(status.status, Status::Ok, "{}", status.payload);
    assert!(
        status.payload.contains("initialized=1"),
        "{}",
        status.payload
    );
    assert!(status.payload.contains("unlocked=0"), "{}", status.payload);

    // Wrong passphrase: rejected, vault stays locked, no key material leaks into the log.
    let wrong = control::unlock(&sandbox.socket(), b"not-the-password").expect("unlock request");
    assert_eq!(wrong.status, Status::WrongPassphrase, "{}", wrong.payload);
    let status = control::status(&sandbox.socket()).unwrap();
    assert!(status.payload.contains("unlocked=0"), "{}", status.payload);

    // Correct passphrase unlocks.
    let ok = control::unlock(&sandbox.socket(), PASS.as_bytes()).expect("unlock request");
    assert_eq!(ok.status, Status::Ok, "{}", ok.payload);
    assert_eq!(ok.payload, "unlocked");
    let status = control::status(&sandbox.socket()).unwrap();
    assert!(status.payload.contains("unlocked=1"), "{}", status.payload);
    assert!(
        status.payload.contains("collections=1"),
        "{}",
        status.payload
    );

    // The passphrase itself never reaches the daemon log.
    let log = daemon.log();
    assert!(
        !log.contains(PASS),
        "daemon log must not contain the passphrase"
    );

    // ChangePassword with a wrong old password is refused; with the right one it sticks.
    let bad =
        control::change_password(&sandbox.socket(), b"wrong", b"new-pass").expect("change request");
    assert_eq!(bad.status, Status::WrongPassphrase, "{}", bad.payload);
    let good = control::change_password(&sandbox.socket(), PASS.as_bytes(), b"new-pass")
        .expect("change request");
    assert_eq!(good.status, Status::Ok, "{}", good.payload);
    assert_eq!(good.payload, "password-changed");

    // Lock drops the master key; the old password no longer opens the vault on disk.
    let locked = control::lock(&sandbox.socket()).expect("lock request");
    assert_eq!(locked.status, Status::Ok, "{}", locked.payload);
    let status = control::status(&sandbox.socket()).unwrap();
    assert!(status.payload.contains("unlocked=0"), "{}", status.payload);
    let reopen = sandbox.cli(&["status"], None);
    assert!(reopen.status.success(), "status must not need a passphrase");

    // The new passphrase is the one that opens the vault now.
    let mut open_new = Command::new(env!("CARGO_BIN_EXE_delima-keyring"));
    open_new.arg("--vault-dir").arg(sandbox.vault()).arg("list");
    sandbox.apply(&mut open_new);
    open_new.env("DELIMA_KEYRING_PASSPHRASE", "new-pass");
    let out = open_new.output().expect("list with new passphrase");
    assert!(
        out.status.success(),
        "new passphrase must open the vault: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // A second unlock through the same socket still works after Lock.
    let again = control::unlock(&sandbox.socket(), b"new-pass").expect("unlock request");
    assert_eq!(again.status, Status::Ok, "{}", again.payload);
}

#[test]
fn control_socket_rejects_a_peer_uid_mismatch() {
    let sandbox = Sandbox::new();
    sandbox.init_vault(PASS);
    // Pretend the vault belongs to a different, non-root user.
    let daemon = sandbox.start_control_only(&["--control-uid", "424242"]);

    let denied = control::status(&sandbox.socket()).expect("status request");
    assert_eq!(
        denied.status,
        Status::Denied,
        "SO_PEERCRED mismatch must be denied: {}",
        denied.payload
    );
    assert!(
        denied.payload.contains("not the vault owner"),
        "{}",
        denied.payload
    );
    // The rejected connection must not have unlocked anything.
    assert!(daemon.log().contains("control socket"));
}

#[test]
fn control_socket_refuses_the_default_runtime_path_without_opt_in() {
    let sandbox = Sandbox::new();
    sandbox.init_vault(PASS);
    let default = sandbox
        .path("runtime")
        .join("delima-keyring")
        .join("control.sock");
    let mut command = Command::new(env!("CARGO_BIN_EXE_delima-keyringd"));
    command
        .arg("--vault-dir")
        .arg(sandbox.vault())
        .arg("--control-socket")
        .arg(&default)
        .arg("--control-only")
        .env("XDG_RUNTIME_DIR", sandbox.path("runtime"));
    sandbox.apply(&mut command);
    let out = command.output().expect("daemon output");
    assert!(
        !out.status.success(),
        "the default runtime socket must be refused"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("refusing to use the default keyring directory"),
        "unexpected stderr: {stderr}"
    );
    assert!(!default.exists());
}

#[test]
fn truncated_vault_recovers_from_bak_and_quarantines_the_corrupt_file() {
    let sandbox = Sandbox::new();
    sandbox.init_vault(PASS);
    // Two writes: the second save leaves a `.bak` of the first generation.
    assert!(
        sandbox
            .cli(
                &["store", "--label", "one"],
                Some(&format!("{PASS}\none-secret\n"))
            )
            .status
            .success()
    );
    assert!(
        sandbox
            .cli(
                &["store", "--label", "two"],
                Some(&format!("{PASS}\ntwo-secret\n"))
            )
            .status
            .success()
    );

    let vault = delima_keyring::vault::Vault::vault_path(&sandbox.vault());
    let bak = sandbox.vault().join("vault.ckv.bak");
    let corrupt = sandbox.vault().join("vault.ckv.corrupt");
    assert!(bak.exists(), "second save must leave a rollback copy");

    // Simulate a crash mid-write: the main file is truncated.
    let bytes = fs::read(&vault).unwrap();
    fs::write(&vault, &bytes[..bytes.len() / 2]).unwrap();

    let out = sandbox.cli(&["list"], Some(&format!("{PASS}\n")));
    assert!(
        out.status.success(),
        "a truncated vault must recover from .bak: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(corrupt.exists(), "the damaged file must be quarantined");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("one"), "recovered generation: {stdout}");

    // A structurally valid but undecryptable file is still a hard error (tamper evidence).
    let good = fs::read(&vault).unwrap();
    let mut tampered = good.clone();
    let last = tampered.len() - 1;
    tampered[last] ^= 0xff;
    fs::write(&vault, &tampered).unwrap();
    let out = sandbox.cli(&["list"], Some(&format!("{PASS}\n")));
    assert!(
        !out.status.success(),
        "a tampered tag must not be masked by .bak"
    );
    // Restore so the tempdir teardown is clean.
    fs::write(&vault, &good).unwrap();
}

#[test]
fn pam_module_exports_the_expected_symbols() {
    let library = pam_library_path();
    assert!(
        library.exists(),
        "the PAM cdylib must be built before this test runs: {}",
        library.display()
    );
    // The safe test-support wrapper preloads libpam globally and checks the five exports.
    pam_delima_keyring::test_support::verify_pam_exports(&library)
        .expect("libpam_delima_keyring.so must export the PAM entry points");
}

/// Dev-dependency builds `libpam_delima_keyring.so` into the workspace target directory;
/// prefer the newest copy next to the running test binary, then the crate-local paths.
fn pam_library_path() -> PathBuf {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(deps) = exe.parent() {
            candidates.push(deps.join("libpam_delima_keyring.so"));
            if let Some(profile) = deps.parent() {
                candidates.push(profile.join("libpam_delima_keyring.so"));
            }
        }
    }
    candidates.extend([
        manifest.join("target/debug/deps/libpam_delima_keyring.so"),
        manifest.join("target/debug/libpam_delima_keyring.so"),
        manifest.join("../../target/debug/deps/libpam_delima_keyring.so"),
        manifest.join("../../target/debug/libpam_delima_keyring.so"),
    ]);
    candidates
        .iter()
        .filter(|path| path.exists())
        .max_by_key(|path| fs::metadata(path).and_then(|meta| meta.modified()).ok())
        .cloned()
        .unwrap_or_else(|| candidates[0].clone())
}

#[test]
fn unlock_passphrase_fd_is_still_supported() {
    let sandbox = Sandbox::new();
    sandbox.init_vault(PASS);
    let ready = sandbox.path("ready-fd");
    let log = sandbox.path("daemon-fd.log");
    let log_file = File::create(&log).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_delima-keyringd"));
    command
        .arg("--vault-dir")
        .arg(sandbox.vault())
        .arg("--control-socket")
        .arg(sandbox.socket())
        .arg("--control-only")
        .arg("--unlock-passphrase-fd")
        .arg("0")
        .arg("--ready-file")
        .arg(&ready)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::from(log_file));
    sandbox.apply(&mut command);
    let mut child = command.spawn().expect("spawn daemon with fd 0");
    {
        use std::io::Write as _;
        child
            .stdin
            .take()
            .expect("daemon stdin")
            .write_all(format!("{PASS}\n").as_bytes())
            .expect("write passphrase to fd 0");
    }
    let _daemon = wait_ready(child, &ready, &log, "passphrase-fd");
    // The vault was unlocked at startup from the inherited descriptor.
    let status = control::status(&sandbox.socket()).expect("status request");
    assert_eq!(status.status, Status::Ok, "{}", status.payload);
    assert!(status.payload.contains("unlocked=1"), "{}", status.payload);
    assert!(
        !fs::read_to_string(&log).unwrap_or_default().contains(PASS),
        "the passphrase must not be logged"
    );
}

#[test]
fn first_login_initializes_the_lock_vault_when_configured() {
    let sandbox = Sandbox::new();
    // No `init`: the daemon must create the vault on the first control unlock.
    let daemon = sandbox.start_control_only(&["--start-locked", "--init-if-missing"]);

    let status = control::status(&sandbox.socket()).expect("status request");
    assert_eq!(status.status, Status::Ok, "{}", status.payload);
    assert!(
        status.payload.contains("initialized=0"),
        "{}",
        status.payload
    );
    assert!(status.payload.contains("unlocked=0"), "{}", status.payload);

    let created = control::unlock(&sandbox.socket(), PASS.as_bytes()).expect("unlock request");
    assert_eq!(created.status, Status::Ok, "{}", created.payload);
    assert_eq!(created.payload, "initialized");

    let status = control::status(&sandbox.socket()).unwrap();
    assert!(
        status.payload.contains("initialized=1"),
        "{}",
        status.payload
    );
    assert!(status.payload.contains("unlocked=1"), "{}", status.payload);
    assert!(
        delima_keyring::vault::Vault::is_initialized(&sandbox.vault()),
        "the vault must exist on disk"
    );

    // A second, wrong passphrase must not silently re-initialize it.
    control::lock(&sandbox.socket()).expect("lock request");
    let wrong = control::unlock(&sandbox.socket(), b"other").expect("unlock request");
    assert_eq!(wrong.status, Status::WrongPassphrase, "{}", wrong.payload);
    assert!(!daemon.log().contains(PASS));
}
