//! Real-client prompt hook: `secret-tool` (libsecret) unlocks a *locked* collection through
//! `org.freedesktop.Secret.Prompt` and a `--prompt-cmd` hook, then reads the secret.
//!
//! Private `dbus-daemon` only; no system paths are touched.

use std::fs::{self, File};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Output, Stdio};
use std::time::{Duration, Instant};

use tempfile::TempDir;

const DBUS_DAEMON: &str = "/usr/bin/dbus-daemon";
const SECRET_TOOL: &str = "/usr/bin/secret-tool";
const PASS: &str = "os-login-pass-alpha";
const SECRET: &str = "prompt-unlock-secret-77";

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
            "unexpected address {address:?}"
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

struct Env {
    work: TempDir,
}

impl Env {
    fn new() -> Self {
        let work = tempfile::tempdir().expect("tempdir");
        for dir in ["home", "xdg", "config", "runtime", "bin"] {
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
        let mut child = command.spawn().expect("spawn CLI");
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

fn start_daemon(env: &Env, bus: &PrivateBus, prompt_cmd: Option<&str>) -> Daemon {
    let ready = env.path("ready-dbus");
    let log = env.path("daemon-dbus.log");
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
    if let Some(cmd) = prompt_cmd {
        command.arg("--prompt-cmd").arg(cmd);
    }
    env.apply(&mut command);
    // `apply` clears DELIMA_KEYRING_PASSPHRASE, so set it again afterwards.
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

fn secret_tool(env: &Env, bus: &PrivateBus, args: &[&str], stdin: Option<&[u8]>) -> Output {
    let mut command = Command::new(SECRET_TOOL);
    command
        .args(args)
        .env("DBUS_SESSION_BUS_ADDRESS", &bus.address)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    env.apply(&mut command);
    command.stdin(if stdin.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    let mut child = command.spawn().expect("spawn secret-tool");
    if let Some(bytes) = stdin {
        child
            .stdin
            .take()
            .expect("secret-tool stdin")
            .write_all(bytes)
            .expect("write secret");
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

/// Write a prompt script that echoes `passphrase`, logging the request metadata it saw.
fn prompt_script(env: &Env, name: &str, passphrase: &str) -> String {
    let script = env.path(&format!("bin/{name}.sh"));
    let log = env.path(&format!("prompt-{name}.log"));
    let body = format!(
        "#!/bin/sh\nprintf '%s|%s|%s|%s\\n' \"$DELIMA_KEYRING_PROMPT_ID\" \"$DELIMA_KEYRING_PROMPT_ACTION\" \"$DELIMA_KEYRING_PROMPT_COLLECTION\" \"$DELIMA_KEYRING_PROMPT_LABEL\" >> {log}\nprintf '%s\\n' '{passphrase}'\n",
        log = log.display()
    );
    fs::write(&script, body).unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    script.display().to_string()
}

fn lock_login_collection(env: &Env) {
    let out = env.cli(
        &["lock", "--collection", "login"],
        Some(&format!("{PASS}\n")),
    );
    assert_success(&out, "lock login collection");
}

#[test]
fn prompt_hook_unlocks_a_locked_collection_for_secret_tool() {
    assert!(Path::new(DBUS_DAEMON).exists(), "{DBUS_DAEMON} required");
    assert!(Path::new(SECRET_TOOL).exists(), "{SECRET_TOOL} required");

    let env = Env::new();
    let bus = PrivateBus::start();
    let init = env.cli(&["init"], Some(&format!("{PASS}\n")));
    assert_success(&init, "init vault");

    let script = prompt_script(&env, "good", PASS);
    let daemon = start_daemon(&env, &bus, Some(&script));

    // Store an item while the collection is unlocked, then lock it behind the daemon's back.
    let store = secret_tool(
        &env,
        &bus,
        &[
            "store",
            "--label",
            "Prompt Target",
            "application",
            "prompt-test",
        ],
        Some(SECRET.as_bytes()),
    );
    assert_success(&store, "secret-tool store");
    lock_login_collection(&env);

    // The collection really is locked now.
    let locked = env.cli(&["list"], Some(&format!("{PASS}\n")));
    assert_success(&locked, "list while locked");
    assert!(
        String::from_utf8_lossy(&locked.stdout).contains("locked=true"),
        "collection must be locked: {}",
        String::from_utf8_lossy(&locked.stdout)
    );
    assert!(
        !env.path("prompt-good.log").exists(),
        "locking must not have triggered a prompt"
    );

    // Now the prompt-backed lookup. libsecret calls Unlock, gets a prompt object, calls
    // Prompt.Prompt, and waits for Completed(false, [<collection>]).
    let lookup = secret_tool(&env, &bus, &["lookup", "application", "prompt-test"], None);
    assert_success(&lookup, "prompt-backed secret-tool lookup");
    assert_eq!(
        String::from_utf8_lossy(&lookup.stdout).trim_end(),
        SECRET,
        "the prompt unlock must return the exact stored secret"
    );

    // The hook saw the collection label and the unlock action, and never the secret.
    let prompt_log = fs::read_to_string(env.path("prompt-good.log")).expect("prompt log");
    let first = prompt_log.lines().next().expect("prompt invocation");
    let fields: Vec<&str> = first.split('|').collect();
    assert_eq!(fields.len(), 4, "unexpected prompt log line: {first}");
    assert_eq!(fields[1], "unlock", "action: {first}");
    assert_eq!(fields[2], "login", "collection: {first}");
    assert_eq!(fields[3], "Login", "label: {first}");
    assert!(
        !prompt_log.contains(SECRET),
        "the hook never sees the secret"
    );

    // The collection is unlocked now, so the same lookup works without another prompt.
    let second_lookup = secret_tool(&env, &bus, &["lookup", "application", "prompt-test"], None);
    assert_success(&second_lookup, "second lookup");
    assert_eq!(
        fs::read_to_string(env.path("prompt-good.log"))
            .unwrap()
            .lines()
            .count(),
        1
    );

    let log = fs::read_to_string(&daemon.log).unwrap_or_default();
    assert!(
        !log.contains(PASS),
        "daemon log must not contain the passphrase"
    );
    assert!(
        log.contains("dh-ietf1024-sha256-aes128-cbc-pkcs7"),
        "libsecret must negotiate DH: {log}"
    );
}

#[test]
fn wrong_password_prompt_retries_cleanly() {
    assert!(Path::new(DBUS_DAEMON).exists(), "{DBUS_DAEMON} required");
    assert!(Path::new(SECRET_TOOL).exists(), "{SECRET_TOOL} required");

    let env = Env::new();
    let bus = PrivateBus::start();
    assert_success(
        &env.cli(&["init"], Some(&format!("{PASS}\n"))),
        "init vault",
    );

    // First invocation returns a wrong password, every later one the real one.
    let script = env.path("bin/flaky.sh");
    let counter = env.path("prompt-counter");
    let body = format!(
        "#!/bin/sh\nn=$(cat {counter} 2>/dev/null || echo 0)\nn=$((n+1))\necho $n > {counter}\nif [ \"$n\" -eq 1 ]; then printf 'wrong-pass\\n'; else printf '{PASS}\\n'; fi\n",
        counter = counter.display()
    );
    fs::write(&script, body).unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

    let daemon = start_daemon(&env, &bus, Some(&script.display().to_string()));

    assert_success(
        &secret_tool(
            &env,
            &bus,
            &[
                "store",
                "--label",
                "Retry Target",
                "application",
                "retry-test",
            ],
            Some(SECRET.as_bytes()),
        ),
        "secret-tool store",
    );
    lock_login_collection(&env);

    // Wrong password: the client gets a dismissal, not a hang, and the collection stays locked.
    let first = secret_tool(&env, &bus, &["lookup", "application", "retry-test"], None);
    assert!(
        !first.status.success(),
        "a wrong prompt password must not unlock the collection"
    );
    assert_eq!(
        fs::read_to_string(&counter).unwrap().trim(),
        "1",
        "the hook ran exactly once"
    );

    // Retry with the corrected password succeeds.
    let second = secret_tool(&env, &bus, &["lookup", "application", "retry-test"], None);
    if !second.status.success() {
        panic!(
            "retry lookup failed: {}\ndaemon log:\n{}\ncounter={:?}\nstderr={}",
            second.status,
            fs::read_to_string(&daemon.log).unwrap_or_default(),
            fs::read_to_string(&counter).ok(),
            String::from_utf8_lossy(&second.stderr)
        );
    }
    assert_eq!(String::from_utf8_lossy(&second.stdout).trim_end(), SECRET);
    assert_eq!(fs::read_to_string(&counter).unwrap().trim(), "2");

    let log = fs::read_to_string(&daemon.log).unwrap_or_default();
    assert!(
        log.contains("wrong passphrase") || log.contains("did not complete"),
        "the daemon must report the dismissal: {log}"
    );
    assert!(!log.contains(PASS));
}

#[test]
fn missing_prompt_hook_yields_a_clean_cancellation() {
    assert!(Path::new(DBUS_DAEMON).exists(), "{DBUS_DAEMON} required");
    assert!(Path::new(SECRET_TOOL).exists(), "{SECRET_TOOL} required");

    let env = Env::new();
    let bus = PrivateBus::start();
    assert_success(
        &env.cli(&["init"], Some(&format!("{PASS}\n"))),
        "init vault",
    );
    let _daemon = start_daemon(&env, &bus, None);

    assert_success(
        &secret_tool(
            &env,
            &bus,
            &["store", "--label", "No Hook", "application", "nohook-test"],
            Some(SECRET.as_bytes()),
        ),
        "secret-tool store",
    );
    lock_login_collection(&env);

    let started = Instant::now();
    let lookup = secret_tool(&env, &bus, &["lookup", "application", "nohook-test"], None);
    assert!(!lookup.status.success());
    assert!(
        started.elapsed() < Duration::from_secs(15),
        "a missing hook must dismiss promptly, not hang"
    );
}

#[test]
fn create_item_on_a_locked_collection_uses_the_prompt() {
    assert!(Path::new(DBUS_DAEMON).exists(), "{DBUS_DAEMON} required");
    assert!(Path::new(SECRET_TOOL).exists(), "{SECRET_TOOL} required");

    let env = Env::new();
    let bus = PrivateBus::start();
    assert_success(
        &env.cli(&["init"], Some(&format!("{PASS}\n"))),
        "init vault",
    );
    let script = prompt_script(&env, "create", PASS);
    let _daemon = start_daemon(&env, &bus, Some(&script));

    // Lock the collection first: `CreateItem` now needs an interactive unlock.
    lock_login_collection(&env);

    let store = secret_tool(
        &env,
        &bus,
        &[
            "store",
            "--label",
            "Locked Write",
            "application",
            "create-test",
        ],
        Some(SECRET.as_bytes()),
    );
    assert_success(&store, "store into a locked collection");

    // The prompt ran for the create path, not just for Unlock.
    let prompt_log = fs::read_to_string(env.path("prompt-create.log")).expect("prompt log");
    let fields: Vec<&str> = prompt_log.lines().next().unwrap().split('|').collect();
    assert_eq!(fields[1], "create-item", "action: {prompt_log}");
    assert_eq!(fields[2], "login", "collection: {prompt_log}");

    // The deferred insert actually happened and the collection is unlocked.
    let lookup = secret_tool(&env, &bus, &["lookup", "application", "create-test"], None);
    assert_success(&lookup, "lookup after deferred create");
    assert_eq!(String::from_utf8_lossy(&lookup.stdout).trim_end(), SECRET);
}
