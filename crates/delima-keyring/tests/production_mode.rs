//! Production default paths and legacy `cherry-keyring` vault migration.

use std::fs::{self, File};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use delima_keyring::control::{self, Status};
use tempfile::TempDir;

const PASS: &str = "production-migration-pass";

struct Env {
    work: TempDir,
}

impl Env {
    fn new() -> Self {
        let work = tempfile::tempdir().expect("tempdir");
        for dir in ["home", "xdg", "config", "runtime"] {
            let dir = work.path().join(dir);
            fs::create_dir_all(&dir).unwrap();
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        }
        Self { work }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.work.path().join(name)
    }

    fn xdg(&self) -> PathBuf {
        self.path("xdg")
    }

    fn runtime(&self) -> PathBuf {
        self.path("runtime")
    }

    fn new_vault(&self) -> PathBuf {
        self.xdg().join("delima-keyring").join("vault")
    }

    fn legacy_vault(&self) -> PathBuf {
        self.xdg().join("cherry-keyring").join("vault")
    }

    fn apply(&self, command: &mut Command) {
        command
            .env("HOME", self.path("home"))
            .env("XDG_DATA_HOME", self.xdg())
            .env("XDG_CONFIG_HOME", self.path("config"))
            .env("XDG_RUNTIME_DIR", self.runtime())
            .env_remove("DELIMA_KEYRING_PASSPHRASE")
            .env_remove("DELIMA_KEYRING_DIR")
            .env_remove("CHERRY_KEYRING_PASSPHRASE")
            .env_remove("CHERRY_KEYRING_DIR")
            .env_remove("DBUS_SESSION_BUS_ADDRESS");
    }

    fn init_legacy_vault(&self) {
        fs::create_dir_all(self.legacy_vault().parent().unwrap()).unwrap();
        fs::set_permissions(
            self.legacy_vault().parent().unwrap(),
            fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_delima-keyring"));
        command
            .arg("--allow-default-dir")
            .arg("--vault-dir")
            .arg(self.legacy_vault())
            .arg("init");
        self.apply(&mut command);
        command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = command.spawn().expect("spawn CLI init");
        child
            .stdin
            .take()
            .expect("CLI stdin")
            .write_all(format!("{PASS}\n").as_bytes())
            .unwrap();
        let out = child.wait_with_output().expect("init output");
        assert!(
            out.status.success(),
            "legacy init failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(self.legacy_vault().join("vault.ckv").exists());
    }
}

struct Daemon {
    child: Child,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn wait_ready(mut child: Child, ready: &Path, log: &Path) -> Daemon {
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if ready.exists() {
            return Daemon { child };
        }
        if let Some(status) = child.try_wait().expect("query daemon") {
            panic!(
                "daemon exited with {status}: {}",
                fs::read_to_string(log).unwrap_or_default()
            );
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let _ = child.kill();
    let _ = child.wait();
    panic!(
        "daemon not ready: {}",
        fs::read_to_string(log).unwrap_or_default()
    );
}

#[test]
fn production_daemon_uses_default_paths_and_migrates_legacy_vault() {
    let env = Env::new();
    env.init_legacy_vault();

    let ready = env.path("ready-production");
    let log = env.path("daemon-production.log");
    let log_file = File::create(&log).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_delima-keyringd"));
    command
        .arg("--production")
        .arg("--start-locked")
        .arg("--control-only")
        .arg("--ready-file")
        .arg(&ready)
        .stdout(Stdio::null())
        .stderr(Stdio::from(log_file));
    env.apply(&mut command);
    let child = command.spawn().expect("spawn production daemon");
    let _daemon = wait_ready(child, &ready, &log);

    // Legacy cherry-keyring vault was migrated to the new default path.
    assert!(env.new_vault().join("vault.ckv").exists());
    assert!(
        !env.legacy_vault().exists(),
        "legacy vault directory must be moved, not copied"
    );

    // Default production control socket is under delima-keyring/, not cherry-keyring/.
    let socket = env
        .runtime()
        .join("delima-keyring")
        .join("control.sock");
    assert!(socket.exists(), "default production socket must be bound");
    let response = control::unlock(&socket, PASS.as_bytes()).expect("unlock request");
    assert_eq!(response.status, Status::Ok, "{}", response.payload);
    assert_eq!(response.payload, "unlocked");
    let status = control::status(&socket).expect("status request");
    assert!(status.payload.contains("unlocked=1"), "{}", status.payload);
    assert!(
        !fs::read_to_string(&log).unwrap_or_default().contains(PASS),
        "daemon log must not contain the passphrase"
    );
}

#[test]
fn production_cli_resolves_and_migrates_default_vault() {
    let env = Env::new();
    env.init_legacy_vault();

    let mut command = Command::new(env!("CARGO_BIN_EXE_delima-keyring"));
    command.arg("--production").arg("status");
    env.apply(&mut command);
    let out = command.output().expect("CLI production status");
    assert!(
        out.status.success(),
        "production status failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains(&env.new_vault().display().to_string()),
        "status must report the new default vault: {stdout}"
    );
    assert!(env.new_vault().join("vault.ckv").exists());
    assert!(!env.legacy_vault().exists());
}

#[test]
fn production_mode_is_required_for_default_paths() {
    let env = Env::new();
    let mut command = Command::new(env!("CARGO_BIN_EXE_delima-keyring"));
    command.arg("status");
    env.apply(&mut command);
    let out = command.output().expect("CLI status without production");
    assert!(
        !out.status.success(),
        "omitting --vault-dir without --production must fail"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("refusing to use the default keyring directory"),
        "unexpected stderr: {stderr}"
    );
}
