//! Blind / real-client sandbox: private dbus-daemon + real `secret-tool` (libsecret).
//!
//! This test never touches the user's real session bus, `$HOME/.local/share/keyrings`,
//! D-Bus service directory or `/etc/pam.d`. Every path lives inside a temporary directory
//! and every bus is a private `dbus-daemon --session --nofork`.

use std::fs::{self, File};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Output, Stdio};
use std::time::{Duration, Instant};

use delima_keyring::control;
use tempfile::TempDir;

const DBUS_DAEMON: &str = "/usr/bin/dbus-daemon";
const SECRET_TOOL: &str = "/usr/bin/secret-tool";
const SECRET: &str = "chrome-safe-storage-secret-42";
const BACKUP_PASS: &str = "backup-secret-999";
const PASS_A: &str = "os-pass-alpha";
const PASS_B: &str = "os-pass-beta";

struct PrivateBus {
    address: String,
    child: Child,
    _stdout: BufReader<ChildStdout>,
}

impl PrivateBus {
    fn start() -> Self {
        let mut child = Command::new(DBUS_DAEMON)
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
        assert!(
            address.starts_with("unix:"),
            "unexpected dbus-daemon address: {address:?}"
        );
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

struct Daemon {
    child: Child,
    log: PathBuf,
}

impl Daemon {
    fn stop(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Env {
    work: TempDir,
    home: PathBuf,
    xdg: PathBuf,
}

impl Env {
    fn new() -> Self {
        let work = tempfile::tempdir().expect("tempdir");
        let home = work.path().join("home");
        let xdg = work.path().join("xdg");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&xdg).unwrap();
        Self { work, home, xdg }
    }

    fn apply(&self, command: &mut Command) {
        command
            .env("HOME", &self.home)
            .env("XDG_DATA_HOME", &self.xdg)
            .env("XDG_CONFIG_HOME", self.work.path().join("config"));
    }

    fn path(&self, name: &str) -> PathBuf {
        self.work.path().join(name)
    }
}

fn start_daemon(env: &Env, bus: &PrivateBus, vault: &Path, passphrase: &str, tag: &str) -> Daemon {
    let ready = env.path(&format!("ready-{tag}"));
    let log = env.path(&format!("daemon-{tag}.log"));
    let log_file = File::create(&log).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_delima-keyringd"));
    command
        .args([
            "--vault-dir",
            vault.to_str().unwrap(),
            "--ready-file",
            ready.to_str().unwrap(),
        ])
        .env("DBUS_SESSION_BUS_ADDRESS", &bus.address)
        .env("DELIMA_KEYRING_PASSPHRASE", passphrase)
        .stdout(Stdio::null())
        .stderr(Stdio::from(log_file));
    env.apply(&mut command);
    let mut child = command.spawn().expect("spawn delima-keyringd");

    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if ready.exists() {
            return Daemon { child, log };
        }
        if let Some(status) = child.try_wait().expect("query daemon status") {
            panic!(
                "daemon {tag} exited with {status}: {}",
                fs::read_to_string(&log).unwrap_or_default()
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();
    panic!(
        "daemon {tag} was not ready in time: {}",
        fs::read_to_string(&log).unwrap_or_default()
    );
}

fn cli(env: &Env, vault: &Path, args: &[&str], vars: &[(&str, &str)]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_delima-keyring"));
    command.arg("--vault-dir").arg(vault).args(args);
    for (key, value) in vars {
        command.env(key, value);
    }
    env.apply(&mut command);
    command.output().expect("run delima-keyring CLI")
}

fn secret_tool(env: &Env, bus: &PrivateBus, args: &[&str], stdin: Option<&[u8]>) -> Output {
    let mut command = Command::new(SECRET_TOOL);
    command
        .args(args)
        .env("DBUS_SESSION_BUS_ADDRESS", &bus.address)
        .env("DELIMA_KEYRING_DIR", env.path("never-used"))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    env.apply(&mut command);
    if stdin.is_some() {
        command.stdin(Stdio::piped());
    } else {
        command.stdin(Stdio::null());
    }
    let mut child = command.spawn().expect("spawn secret-tool");
    if let Some(bytes) = stdin {
        child
            .stdin
            .take()
            .expect("secret-tool stdin")
            .write_all(bytes)
            .expect("write secret to secret-tool");
    }
    child.wait_with_output().expect("secret-tool output")
}

fn assert_success(output: &Output, label: &str) {
    assert!(
        output.status.success(),
        "{label} failed: status={}\nstdout={}\nstderr={}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn only_the_bus_name_owner_binds_the_control_socket() {
    assert!(
        Path::new(DBUS_DAEMON).exists(),
        "{DBUS_DAEMON} is required for the sandbox test"
    );
    let env = Env::new();
    let vault = env.path("vault-race");
    let init = cli(
        &env,
        &vault,
        &["init"],
        &[("DELIMA_KEYRING_PASSPHRASE", PASS_A)],
    );
    assert_success(&init, "init race vault");

    let runtime = env.path("runtime");
    fs::create_dir_all(&runtime).unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).unwrap();
    let socket = runtime.join("control.sock");
    let bus = PrivateBus::start();

    let start = |_tag: &str, ready: &Path, log: &Path| {
        let log_file = File::create(log).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_delima-keyringd"));
        command
            .args([
                "--vault-dir",
                vault.to_str().unwrap(),
                "--start-locked",
                "--control-socket",
                socket.to_str().unwrap(),
                "--ready-file",
                ready.to_str().unwrap(),
            ])
            .env("DBUS_SESSION_BUS_ADDRESS", &bus.address)
            .env_remove("DELIMA_KEYRING_PASSPHRASE")
            .stdout(Stdio::null())
            .stderr(Stdio::from(log_file));
        env.apply(&mut command);
        command.spawn().expect("spawn delima-keyringd")
    };

    let ready_a = env.path("ready-race-a");
    let log_a = env.path("daemon-race-a.log");
    let mut child_a = start("a", &ready_a, &log_a);
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline && !ready_a.exists() {
        if let Some(status) = child_a.try_wait().expect("query daemon a") {
            panic!(
                "daemon a exited with {status}: {}",
                fs::read_to_string(&log_a).unwrap_or_default()
            );
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(ready_a.exists(), "daemon a must become ready");
    assert!(socket.exists(), "daemon a must bind the control socket");

    // A second daemon on the same bus and socket must lose the bus name and exit
    // cleanly without touching the socket. Before the ordering fix it bound the
    // socket first and failed with "control socket is already in use", which made
    // the login-time startup race split ownership between two processes.
    let ready_b = env.path("ready-race-b");
    let log_b = env.path("daemon-race-b.log");
    let mut child_b = start("b", &ready_b, &log_b);
    let deadline = Instant::now() + Duration::from_secs(15);
    let status = loop {
        if let Some(status) = child_b.try_wait().expect("query daemon b") {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "daemon b must exit instead of waiting for the socket"
        );
        std::thread::sleep(Duration::from_millis(25));
    };
    assert!(
        status.success(),
        "daemon b must exit cleanly: {status}: {}",
        fs::read_to_string(&log_b).unwrap_or_default()
    );
    assert!(!ready_b.exists(), "daemon b must not claim readiness");
    assert!(
        !fs::read_to_string(&log_b)
            .unwrap_or_default()
            .contains("control socket"),
        "daemon b must not bind the control socket: {}",
        fs::read_to_string(&log_b).unwrap_or_default()
    );
    assert!(
        fs::read_to_string(&log_b)
            .unwrap_or_default()
            .contains("already owned"),
        "daemon b must report the bus-name owner: {}",
        fs::read_to_string(&log_b).unwrap_or_default()
    );

    // The owner still serves the control socket and the vault stays locked until PAM.
    let status = control::status(&socket).expect("status from the bus owner");
    assert!(
        status.payload.contains("initialized=1 unlocked=0"),
        "{}",
        status.payload
    );
    let _ = child_a.kill();
    let _ = child_a.wait();
}

#[test]
fn sandbox_secret_tool_store_export_wipe_load_clear() {
    assert!(
        Path::new(DBUS_DAEMON).exists(),
        "{DBUS_DAEMON} is required for the sandbox test"
    );
    assert!(
        Path::new(SECRET_TOOL).exists(),
        "{SECRET_TOOL} (libsecret) is required for the sandbox test"
    );

    let env = Env::new();
    let recovery = env.path("recovery.cherrykey");
    let vault_a = env.path("vault-a");
    let vault_b = env.path("vault-b");

    let bus_a = PrivateBus::start();
    let init_a = cli(
        &env,
        &vault_a,
        &["init"],
        &[("DELIMA_KEYRING_PASSPHRASE", PASS_A)],
    );
    assert_success(&init_a, "init vault A");
    let daemon_a = start_daemon(&env, &bus_a, &vault_a, PASS_A, "a");

    let store = secret_tool(
        &env,
        &bus_a,
        &[
            "store",
            "--label=Chrome Safe Storage",
            "xdg:schema",
            "chrome_libsecret_os_crypt_password_v2",
            "application",
            "chromium",
        ],
        Some(format!("{SECRET}\n").as_bytes()),
    );
    assert_success(&store, "secret-tool store");

    // keyring-rs reads a single item, unlike libsecret's bulk GetSecrets.
    {
        use delima_keyring::dbus_service::{DBusSecret, SERVICE_PATH};
        use zbus::blocking::{Proxy, connection::Builder};
        use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

        let conn = Builder::address(bus_a.address.as_str())
            .unwrap()
            .build()
            .unwrap();
        let name = "org.freedesktop.secrets";
        let service =
            Proxy::new(&conn, name, SERVICE_PATH, "org.freedesktop.Secret.Service").unwrap();
        let (_, session): (OwnedValue, OwnedObjectPath) = service
            .call("OpenSession", &("plain", Value::from("")))
            .unwrap();
        let query = std::collections::HashMap::from([("application", "chromium")]);
        let (items, _): (Vec<OwnedObjectPath>, Vec<OwnedObjectPath>) =
            service.call("SearchItems", &(query,)).unwrap();
        // Go keyring clients search a collection and expect exactly one array.
        let collection = Proxy::new(
            &conn,
            name,
            "/org/freedesktop/secrets/collection/login",
            "org.freedesktop.Secret.Collection",
        )
        .unwrap();
        for (app, expected) in [("chromium", items.as_slice()), ("missing", &[][..])] {
            let query = std::collections::HashMap::from([("application", app)]);
            let reply = collection.call_method("SearchItems", &(query,)).unwrap();
            assert_eq!(reply.body().signature().to_string(), "ao");
            let paths: Vec<OwnedObjectPath> = reply.body().deserialize().unwrap();
            assert_eq!(paths, expected);
        }

        let item = Proxy::new(&conn, name, &items[0], "org.freedesktop.Secret.Item").unwrap();
        let reply = item.call_method("GetSecret", &session).unwrap();
        assert_eq!(reply.body().signature().to_string(), "(oayays)");
        let (secret,): (DBusSecret,) = reply.body().deserialize().unwrap();
        assert_eq!(secret.session, session);
        assert_eq!(secret.value, format!("{SECRET}\n").as_bytes());
    }

    let lookup = secret_tool(&env, &bus_a, &["lookup", "application", "chromium"], None);
    assert_success(&lookup, "secret-tool lookup");
    assert_eq!(
        String::from_utf8_lossy(&lookup.stdout).trim_end_matches(['\n', '\r']),
        SECRET,
        "libsecret lookup must return the exact stored secret"
    );

    let export = cli(
        &env,
        &vault_a,
        &["export", "--output", recovery.to_str().unwrap()],
        &[
            ("DELIMA_KEYRING_PASSPHRASE", PASS_A),
            ("DELIMA_KEYRING_BACKUP_PASSPHRASE", BACKUP_PASS),
        ],
    );
    assert_success(&export, "export portable backup");
    assert!(recovery.exists(), "backup file must exist");
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(
        fs::metadata(&recovery).unwrap().permissions().mode() & 0o777,
        0o600,
        "backup file must be 0600"
    );

    let log_a = fs::read_to_string(daemon_a.log.clone()).unwrap_or_default();
    daemon_a.stop();
    assert!(
        log_a.contains("dh-ietf1024-sha256-aes128-cbc-pkcs7"),
        "libsecret must have negotiated the DH session, log:\n{log_a}"
    );
    drop(bus_a);
    fs::remove_dir_all(&vault_a).expect("wipe vault A");
    assert!(!vault_a.exists());

    let bus_b = PrivateBus::start();
    let init_b = cli(
        &env,
        &vault_b,
        &["init"],
        &[("DELIMA_KEYRING_PASSPHRASE", PASS_B)],
    );
    assert_success(&init_b, "init vault B");
    let daemon_b = start_daemon(&env, &bus_b, &vault_b, PASS_B, "b");

    let load = cli(
        &env,
        &vault_b,
        &[
            "load",
            "--input",
            recovery.to_str().unwrap(),
            "--conflict-policy",
            "overwrite",
        ],
        &[
            ("DELIMA_KEYRING_PASSPHRASE", PASS_B),
            ("DELIMA_KEYRING_BACKUP_PASSPHRASE", BACKUP_PASS),
        ],
    );
    assert_success(&load, "load portable backup into vault B");

    let lookup_b = secret_tool(&env, &bus_b, &["lookup", "application", "chromium"], None);
    assert_success(&lookup_b, "secret-tool lookup after recovery");
    assert_eq!(
        String::from_utf8_lossy(&lookup_b.stdout).trim_end_matches(['\n', '\r']),
        SECRET,
        "recovered key must still decrypt through libsecret on a different vault/bus"
    );

    let clear = secret_tool(&env, &bus_b, &["clear", "application", "chromium"], None);
    assert_success(&clear, "secret-tool clear");
    let after_clear = secret_tool(&env, &bus_b, &["lookup", "application", "chromium"], None);
    assert!(
        String::from_utf8_lossy(&after_clear.stdout)
            .trim()
            .is_empty(),
        "lookup after clear must return nothing, got: {:?}",
        String::from_utf8_lossy(&after_clear.stdout)
    );

    let log_b = fs::read_to_string(daemon_b.log.clone()).unwrap_or_default();
    daemon_b.stop();
    assert!(
        log_b.contains("dh-ietf1024-sha256-aes128-cbc-pkcs7"),
        "vault B must also use the DH session, log:\n{log_b}"
    );

    // The backup file contains the encrypted payload, never the plaintext secret.
    let backup_bytes = fs::read(&recovery).unwrap();
    assert!(
        !backup_bytes
            .windows(SECRET.len())
            .any(|window| window == SECRET.as_bytes()),
        "the .cherrykey file must not contain plaintext secrets"
    );
    assert!(
        !env.home.join(".local/share/keyrings").exists(),
        "sandbox must never create the real keyring directory"
    );
}

#[test]
fn sandbox_concurrent_daemon_and_cli_writers_preserve_secrets() {
    use delima_keyring::crypto::KdfParams;
    use std::collections::BTreeMap;

    assert!(
        Path::new(DBUS_DAEMON).exists(),
        "{DBUS_DAEMON} is required for the sandbox test"
    );
    assert!(
        Path::new(SECRET_TOOL).exists(),
        "{SECRET_TOOL} (libsecret) is required for the sandbox test"
    );

    let env = Env::new();
    let source_dir = env.path("source-concurrent");
    let vault = env.path("vault-concurrent");
    let backup_path = env.path("concurrent.cherrykey");
    let backup_str = backup_path.to_str().unwrap();

    {
        let params = KdfParams {
            m_cost: 8 * 1024,
            t_cost: 1,
            p_cost: 1,
        };
        let mut source =
            delima_keyring::vault::Vault::create_with_params(&source_dir, b"source-master", params)
                .expect("create source vault");
        let attrs = BTreeMap::from([("application".to_string(), "loaded".to_string())]);
        source
            .state_mut()
            .unwrap()
            .insert_item(
                "login",
                "Backup Item",
                attrs,
                b"loaded-secret".to_vec(),
                "text/plain",
            )
            .unwrap();
        source.save().unwrap();
        delima_keyring::backup::export_to_file(
            &source,
            BACKUP_PASS.as_bytes(),
            &backup_path,
            false,
        )
        .unwrap();
    }

    let init = cli(
        &env,
        &vault,
        &["init"],
        &[("DELIMA_KEYRING_PASSPHRASE", PASS_A)],
    );
    assert_success(&init, "init concurrent vault");
    let bus = PrivateBus::start();
    let daemon = start_daemon(&env, &bus, &vault, PASS_A, "concurrent");

    let base = secret_tool(
        &env,
        &bus,
        &["store", "--label=Base", "application", "base"],
        Some(b"base-secret\n"),
    );
    assert_success(&base, "store base secret through daemon");

    // Race a daemon-side CreateItem against a CLI restore into the same vault.
    let mut daemon_command = Command::new(SECRET_TOOL);
    daemon_command
        .args(["store", "--label=Daemon Item", "application", "daemon"])
        .env("DBUS_SESSION_BUS_ADDRESS", &bus.address)
        .env("DELIMA_KEYRING_DIR", env.path("never-used"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    env.apply(&mut daemon_command);
    let mut daemon_child = daemon_command.spawn().expect("spawn secret-tool store");
    daemon_child
        .stdin
        .take()
        .expect("secret-tool stdin")
        .write_all(b"daemon-secret\n")
        .expect("write daemon secret");

    let mut load_command = Command::new(env!("CARGO_BIN_EXE_delima-keyring"));
    load_command
        .arg("--vault-dir")
        .arg(&vault)
        .args(["load", "--input", backup_str])
        .env("DELIMA_KEYRING_PASSPHRASE", PASS_A)
        .env("DELIMA_KEYRING_BACKUP_PASSPHRASE", BACKUP_PASS)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    env.apply(&mut load_command);
    // Re-apply passphrase vars after env.apply (which only adjusts HOME/XDG in this file).
    load_command
        .env("DELIMA_KEYRING_PASSPHRASE", PASS_A)
        .env("DELIMA_KEYRING_BACKUP_PASSPHRASE", BACKUP_PASS);
    let load_child = load_command.spawn().expect("spawn CLI load");

    let daemon_output = daemon_child
        .wait_with_output()
        .expect("wait concurrent secret-tool store");
    assert_success(&daemon_output, "concurrent secret-tool store");
    let load_output = load_child.wait_with_output().expect("wait CLI load");
    assert_success(&load_output, "concurrent CLI load");

    for (attr, expected) in [
        ("base", "base-secret"),
        ("loaded", "loaded-secret"),
        ("daemon", "daemon-secret"),
    ] {
        let lookup = secret_tool(&env, &bus, &["lookup", "application", attr], None);
        assert_success(&lookup, "lookup concurrent secret");
        assert_eq!(
            String::from_utf8_lossy(&lookup.stdout).trim_end_matches(['\n', '\r']),
            expected,
            "secret for application={attr} must survive the concurrent writers"
        );
    }

    let log = fs::read_to_string(daemon.log.clone()).unwrap_or_default();
    for secret in ["base-secret", "loaded-secret", "daemon-secret", PASS_A] {
        assert!(
            !log.contains(secret),
            "daemon log must not contain secrets or passphrases: {log}"
        );
    }
    daemon.stop();
    drop(bus);
    assert!(
        !env.home.join(".local/share/keyrings").exists(),
        "sandbox must never create the real keyring directory"
    );
}
