//! `org.freedesktop.impl.portal.Secret.RetrieveSecret` integration test over a private
//! `dbus-daemon`, passing a real Unix socket fd. No system paths are touched.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Output, Stdio};
use std::time::{Duration, Instant};

use delima_keyring::portal::{
    PORTAL_PATH, PORTAL_SECRET_APP_ATTR, PORTAL_SECRET_IFACE, PORTAL_SECRET_LEN,
    PORTAL_SECRET_SCHEMA, RESPONSE_SUCCESS, secret_attributes,
};
use delima_keyring::vault::{DEFAULT_COLLECTION, Vault};
use tempfile::TempDir;
use zbus::zvariant::{OwnedFd as ZOwnedFd, OwnedObjectPath, OwnedValue};

const PASS: &str = "portal-vault-pass";

struct PrivateBus {
    address: String,
    child: Child,
    _stdout: BufReader<ChildStdout>,
}

impl PrivateBus {
    fn start() -> Self {
        let mut child = Command::new("/usr/bin/dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn dbus-daemon");
        let stdout = child.stdout.take().expect("dbus-daemon stdout");
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        reader.read_line(&mut line).expect("read dbus address");
        let address = line.trim().to_string();
        assert!(address.starts_with("unix:"), "unexpected address {address:?}");
        Self {
            address,
            child,
            _stdout: reader,
        }
    }
}

impl Drop for PrivateBus {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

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

    fn vault(&self) -> PathBuf {
        self.path("vault")
    }

    fn apply(&self, command: &mut Command) {
        command
            .env("HOME", self.path("home"))
            .env("XDG_DATA_HOME", self.path("xdg"))
            .env("XDG_CONFIG_HOME", self.path("config"))
            .env("XDG_RUNTIME_DIR", self.path("runtime"))
            .env_remove("DELIMA_KEYRING_PASSPHRASE")
            .env_remove("DELIMA_KEYRING_DIR")
            .env_remove("CHERRY_KEYRING_PASSPHRASE")
            .env_remove("CHERRY_KEYRING_DIR");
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
        let mut child = command.spawn().expect("spawn delima-keyring");
        if let Some(text) = stdin {
            child
                .stdin
                .take()
                .expect("CLI stdin")
                .write_all(text.as_bytes())
                .expect("write CLI stdin");
        }
        child.wait_with_output().expect("CLI output")
    }
}

struct Daemon {
    child: Child,
    log: PathBuf,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start_daemon(env: &Env, bus: &PrivateBus) -> Daemon {
    let ready = env.path("ready-portal");
    let log = env.path("daemon-portal.log");
    let log_file = File::create(&log).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_delima-keyringd"));
    command
        .arg("--vault-dir")
        .arg(env.vault())
        .arg("--ready-file")
        .arg(&ready)
        .env("DBUS_SESSION_BUS_ADDRESS", &bus.address)
        .env("DELIMA_KEYRING_PASSPHRASE", PASS)
        .stdout(Stdio::null())
        .stderr(Stdio::from(log_file));
    env.apply(&mut command);
    command.env("DELIMA_KEYRING_PASSPHRASE", PASS);
    let mut child = command.spawn().expect("spawn delima-keyringd");
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if ready.exists() {
            return Daemon { child, log };
        }
        if let Some(status) = child.try_wait().expect("query daemon") {
            panic!(
                "daemon exited with {status}: {}",
                fs::read_to_string(&log).unwrap_or_default()
            );
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let _ = child.kill();
    let _ = child.wait();
    panic!(
        "daemon not ready: {}",
        fs::read_to_string(&log).unwrap_or_default()
    );
}

/// Call `RetrieveSecret` with a real fd and return `(response, secret bytes)`.
fn retrieve_secret(bus: &PrivateBus, app_id: &str) -> (u32, Vec<u8>) {
    let (mut read_end, write_end) = UnixStream::pair().expect("socketpair");
    read_end
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let owned: std::os::fd::OwnedFd = write_end.into();
    let fd = ZOwnedFd::from(owned);
    let handle = OwnedObjectPath::try_from("/org/freedesktop/portal/request/1").unwrap();
    let options: HashMap<String, OwnedValue> = HashMap::new();

    let (response, results): (u32, HashMap<String, OwnedValue>) = async_io::block_on(async {
        let connection = zbus::connection::Builder::address(bus.address.as_str())
            .expect("builder")
            .build()
            .await
            .expect("connect to private bus");
        let reply = connection
            .call_method(
                Some("org.freedesktop.secrets"),
                PORTAL_PATH,
                Some(PORTAL_SECRET_IFACE),
                "RetrieveSecret",
                &(handle, app_id, fd, options),
            )
            .await
            .expect("RetrieveSecret call");
        reply
            .body()
            .deserialize()
            .expect("RetrieveSecret reply body")
    });

    let mut secret = Vec::new();
    if response == RESPONSE_SUCCESS {
        read_end
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        read_end
            .read_to_end(&mut secret)
            .expect("read secret from fd");
    }
    assert!(results.is_empty(), "results should be an empty vardict");
    (response, secret)
}

#[test]
fn retrieve_secret_is_stable_per_app_and_persisted() {
    assert!(Path::new("/usr/bin/dbus-daemon").exists());
    let env = Env::new();
    let bus = PrivateBus::start();
    let init = env.cli(&["init"], Some(&format!("{PASS}\n")));
    assert!(
        init.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );
    let daemon = start_daemon(&env, &bus);

    // First call generates and persists a 64-byte secret.
    let (response, first) = retrieve_secret(&bus, "org.example.SandboxApp");
    assert_eq!(response, RESPONSE_SUCCESS);
    assert_eq!(first.len(), PORTAL_SECRET_LEN);

    // Repeated call returns the exact same secret.
    let (response, second) = retrieve_secret(&bus, "org.example.SandboxApp");
    assert_eq!(response, RESPONSE_SUCCESS);
    assert_eq!(second, first);

    // Another app gets an independent secret.
    let (response, other_app) = retrieve_secret(&bus, "org.example.OtherApp");
    assert_eq!(response, RESPONSE_SUCCESS);
    assert_eq!(other_app.len(), PORTAL_SECRET_LEN);
    assert_ne!(other_app, first);

    // The persisted item is a normal keyring entry with deterministic attributes.
    let vault = Vault::open(&env.vault(), PASS.as_bytes()).expect("open vault");
    let state = vault.state().expect("unlocked state");
    let collection = state.collection(DEFAULT_COLLECTION).expect("login collection");
    let stored = collection
        .items
        .values()
        .find(|item| item.attributes == secret_attributes("org.example.SandboxApp"))
        .expect("portal item persisted in login collection");
    assert_eq!(stored.secret.expose(), first.as_slice());
    assert_eq!(
        stored.attributes.get("xdg:schema").map(String::as_str),
        Some(PORTAL_SECRET_SCHEMA)
    );
    assert_eq!(
        stored.attributes.get(PORTAL_SECRET_APP_ATTR).map(String::as_str),
        Some("org.example.SandboxApp")
    );

    let log = fs::read_to_string(&daemon.log).unwrap_or_default();
    assert!(!log.contains(PASS), "daemon log must not contain passphrase");
}
