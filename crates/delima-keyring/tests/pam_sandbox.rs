//! PAM sandbox: prove `pam_delima_keyring.so` unlocks a vault end-to-end without touching
//! `/etc/pam.d`, the real `$HOME`, or a system D-Bus service directory.
//!
//! Two layers are exercised, in one sequential test so the process environment can be
//! pointed at the sandbox safely:
//!
//! 1. **harness** — a C shim supplies `pam_*` symbols backed by globals, so the real
//!    `pam_sm_authenticate` / `pam_sm_open_session` / `pam_sm_close_session` code runs
//!    against a private control socket and a temp vault.
//! 2. **real PAM** — a generated `pam.d` service in the temp dir is started with
//!    `pam_start_confdir`, so libpam itself drives the module.
//!
//! Nothing here writes outside the tempdir.

use std::ffi::{CString, c_int, c_void};
use std::fs::{self, File};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use delima_keyring::control;
use tempfile::TempDir;

const PASS: &str = "pam-sandbox-pass-1";
const NEW_PASS: &str = "pam-sandbox-pass-2";
const PAM_UPDATE_AUTHTOK: c_int = 0x0020;
const SECRET: &str = "pam-unlocked-secret-9";
const PAM_SUCCESS: c_int = 0;
const PAM_IGNORE: c_int = 25;

// ---------------------------------------------------------------------------
// C shim: fake `pam_*` implementation with process-global harness state
// ---------------------------------------------------------------------------

const SHIM_SOURCE: &str = r#"
#include <stddef.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

typedef struct pam_handle pam_handle_t;
typedef void (*pam_cleanup_fn)(pam_handle_t *, void *, int);

struct item {
    char *name;
    void *data;
    pam_cleanup_fn cleanup;
};

#define MAX_ITEMS 8
static struct item items[MAX_ITEMS];
static int item_count;
static const char *g_user = "nobody";
static char *g_user_owned;
static char *g_authtok;
static char *g_oldauthtok;
static int g_log_count;
static int g_cleanup_count;

void delima_harness_reset(void) {
    for (int i = 0; i < item_count; i++) {
        if (items[i].cleanup) {
            items[i].cleanup(NULL, items[i].data, 0);
            g_cleanup_count++;
        }
        free(items[i].name);
    }
    item_count = 0;
    free(g_authtok);
    g_authtok = NULL;
    free(g_oldauthtok);
    g_oldauthtok = NULL;
    g_log_count = 0;
}

void delima_harness_set_user(const char *user) {
    free(g_user_owned);
    g_user_owned = user ? strdup(user) : NULL;
    g_user = g_user_owned ? g_user_owned : "nobody";
}

void delima_harness_set_authtok(const char *token) {
    free(g_authtok);
    g_authtok = token ? strdup(token) : NULL;
}

void delima_harness_set_old_authtok(const char *token) {
    free(g_oldauthtok);
    g_oldauthtok = token ? strdup(token) : NULL;
}

int delima_harness_log_count(void) { return g_log_count; }
int delima_harness_cleanup_count(void) { return g_cleanup_count; }

int pam_get_item(const pam_handle_t *pamh, int type, const void **item) {
    (void)pamh;
    if (!item) return 4;
    switch (type) {
    case 2: *item = g_user; return 0;          /* PAM_USER */
    case 6: *item = g_authtok; return 0;       /* PAM_AUTHTOK */
    default: *item = NULL; return 0;
    }
}

int pam_set_data(pam_handle_t *pamh, const char *name, void *data, pam_cleanup_fn cleanup) {
    (void)pamh;
    if (!name) return 4;
    for (int i = 0; i < item_count; i++) {
        if (strcmp(items[i].name, name) == 0) {
            if (items[i].cleanup) {
                items[i].cleanup(NULL, items[i].data, 0);
                g_cleanup_count++;
            }
            items[i].data = data;
            items[i].cleanup = cleanup;
            return 0;
        }
    }
    if (item_count == MAX_ITEMS) return 5;
    items[item_count].name = strdup(name);
    items[item_count].data = data;
    items[item_count].cleanup = cleanup;
    item_count++;
    return 0;
}

int pam_get_data(const pam_handle_t *pamh, const char *name, const void **data) {
    (void)pamh;
    if (!name || !data) return 4;
    for (int i = 0; i < item_count; i++) {
        if (strcmp(items[i].name, name) == 0) {
            *data = items[i].data;
            return 0;
        }
    }
    return 18; /* PAM_NO_MODULE_DATA */
}

int pam_get_authtok(pam_handle_t *pamh, int item, const char **authtok, const char *prompt) {
    (void)pamh; (void)prompt;
    if (!authtok) return 4;
    if (item == 6 && g_authtok) { *authtok = g_authtok; return 0; }
    if (item == 7 && g_oldauthtok) { *authtok = g_oldauthtok; return 0; }
    return 20; /* PAM_AUTHTOK_ERR */
}

int pam_get_user(pam_handle_t *pamh, const char **user, const char *prompt) {
    (void)pamh; (void)prompt;
    if (!user) return 4;
    *user = g_user;
    return 0;
}

static char g_last_log[512];
const char *delima_harness_last_log(void) { return g_last_log; }

void pam_syslog(const pam_handle_t *pamh, int priority, const char *fmt, ...) {
    (void)pamh; (void)priority; (void)fmt;
    va_list ap;
    __builtin_va_start(ap, fmt);
    const char *text = __builtin_va_arg(ap, const char *);
    __builtin_va_end(ap);
    if (text) {
        strncpy(g_last_log, text, sizeof(g_last_log) - 1);
        g_last_log[sizeof(g_last_log) - 1] = 0;
    }
    g_log_count++;
}
"#;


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

fn build_shim(dir: &Path) -> PathBuf {
    fs::create_dir_all(dir).unwrap();
    let source = dir.join("pamshim.c");
    let library = dir.join("libpamshim.so");
    fs::write(&source, SHIM_SOURCE).unwrap();
    let compiler = std::env::var("CC").unwrap_or_else(|_| "cc".to_string());
    let output = Command::new(compiler)
        .args(["-shared", "-fPIC", "-O0", "-o"])
        .arg(&library)
        .arg(&source)
        .output()
        .expect("run cc");
    assert!(
        output.status.success(),
        "cannot build the PAM shim: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    library
}


// ---------------------------------------------------------------------------
// Sandbox
// ---------------------------------------------------------------------------

struct Sandbox {
    work: TempDir,
}

impl Sandbox {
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

    fn socket(&self) -> PathBuf {
        self.path("runtime/control.sock")
    }

    fn apply(&self, command: &mut Command) {
        command
            .env("HOME", self.path("home"))
            .env("XDG_DATA_HOME", self.path("xdg"))
            .env("XDG_CONFIG_HOME", self.path("config"))
            .env("XDG_RUNTIME_DIR", self.path("runtime"))
            .env("DELIMA_KEYRING_PAM_SOCKET", self.socket())
            .env("DELIMA_KEYRING_PAM_VAULT_DIR", self.vault())
            .env("DELIMA_KEYRINGD", env!("CARGO_BIN_EXE_delima-keyringd"))
            .env_remove("DELIMA_KEYRING_PASSPHRASE")
            .env_remove("DELIMA_KEYRING_DIR")
            .env_remove("DBUS_SESSION_BUS_ADDRESS");
    }

    /// Mirror `apply` into this process so the in-process PAM module sees the sandbox.
    fn install_env(&self) {
        use pam_delima_keyring::test_support::{remove_env_var, set_env_var};
        // The deliberately single-test binary owns the process environment during setup.
        set_env_var("HOME", &self.path("home").display().to_string());
        set_env_var("XDG_DATA_HOME", &self.path("xdg").display().to_string());
        set_env_var("XDG_CONFIG_HOME", &self.path("config").display().to_string());
        set_env_var("XDG_RUNTIME_DIR", &self.path("runtime").display().to_string());
        set_env_var(
            "DELIMA_KEYRING_PAM_SOCKET",
            &self.socket().display().to_string(),
        );
        set_env_var(
            "DELIMA_KEYRING_PAM_VAULT_DIR",
            &self.vault().display().to_string(),
        );
        set_env_var(
            "DELIMA_KEYRINGD",
            env!("CARGO_BIN_EXE_delima-keyringd"),
        );
        remove_env_var("DELIMA_KEYRING_PASSPHRASE");
        remove_env_var("DELIMA_KEYRING_DIR");
        remove_env_var("DBUS_SESSION_BUS_ADDRESS");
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
            use std::io::Write as _;
            child
                .stdin
                .take()
                .expect("CLI stdin")
                .write_all(text.as_bytes())
                .unwrap();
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

fn start_locked_daemon(sandbox: &Sandbox) -> Daemon {
    let ready = sandbox.path("ready-pam");
    let _ = fs::remove_file(&ready);
    let log = sandbox.path("daemon-pam.log");
    let log_file = File::create(&log).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_delima-keyringd"));
    command
        .arg("--vault-dir")
        .arg(sandbox.vault())
        .arg("--control-socket")
        .arg(sandbox.socket())
        .arg("--control-only")
        .arg("--start-locked")
        .arg("--ready-file")
        .arg(&ready)
        .stdout(Stdio::null())
        .stderr(Stdio::from(log_file));
    sandbox.apply(&mut command);
    let mut child = command.spawn().expect("spawn daemon");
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

/// Kill any daemon this sandbox spawned (the PAM module starts one detached).
fn kill_spawned_daemons(sandbox: &Sandbox) {
    let needle = sandbox.socket().display().to_string();
    for entry in fs::read_dir("/proc").unwrap().flatten() {
        let name = entry.file_name();
        let Some(pid) = name
            .to_str()
            .filter(|name| name.bytes().all(|byte| byte.is_ascii_digit()))
        else {
            continue;
        };
        let Ok(cmdline) = fs::read(format!("/proc/{pid}/cmdline")) else {
            continue;
        };
        if String::from_utf8_lossy(&cmdline).contains(&needle) {
            // SIGTERM via `kill(1)` keeps this test free of a libc dependency.
            let _ = Command::new("kill").arg("-TERM").arg(pid).status();
        }
    }
}

fn assert_status(sandbox: &Sandbox, expected: &str) {
    let status = control::status(&sandbox.socket()).expect("status request");
    assert!(
        status.payload.contains(expected),
        "expected {expected:?} in {:?}",
        status.payload
    );
}

// ---------------------------------------------------------------------------
// The test
// ---------------------------------------------------------------------------

#[test]
fn pam_sandbox_end_to_end() {
    let sandbox = Sandbox::new();
    let init = sandbox.cli(&["init"], Some(&format!("{PASS}\n")));
    assert!(
        init.status.success(),
        "init: {}",
        String::from_utf8_lossy(&init.stderr)
    );
    let store = sandbox.cli(
        &[
            "store",
            "--label",
            "PAM Item",
            "--attribute",
            "application=pam-test",
        ],
        Some(&format!("{PASS}\n{SECRET}\n")),
    );
    assert!(
        store.status.success(),
        "store: {}",
        String::from_utf8_lossy(&store.stderr)
    );

    sandbox.install_env();
    let shim_path = build_shim(&sandbox.path("shim"));
    let harness =
        pam_delima_keyring::test_support::Harness::load(&shim_path, &pam_library_path())
            .expect("load PAM harness");
    let user =
        CString::new(std::env::var("USER").unwrap_or_else(|_| "nobody".to_string())).unwrap();
    let user_name = user.to_string_lossy().into_owned();
    let handle = std::ptr::NonNull::<c_void>::dangling().as_ptr();

    // --- 1. silent unlock through an already-running daemon -----------------
    let daemon = start_locked_daemon(&sandbox);
    harness.reset();
    harness.set_user(&user_name);
    harness.set_authtok(Some(PASS));
    let auth = harness.authenticate(handle);
    assert_eq!(
        auth, PAM_SUCCESS,
        "pam_sm_authenticate must accept PAM_AUTHTOK"
    );
    let opened = harness.open_session(handle);
    assert_eq!(
        opened, PAM_SUCCESS,
        "pam_sm_open_session must unlock the vault"
    );
    assert_status(&sandbox, "unlocked=1");

    // The item is still there, proving this is the same vault.
    let list = sandbox.cli(&["list", "--show-secrets"], Some(&format!("{PASS}\n")));
    assert!(list.status.success());
    assert!(
        String::from_utf8_lossy(&list.stdout).contains(SECRET),
        "the stored secret must survive the PAM unlock"
    );

    // Closing the session locks the vault and runs the zeroizing cleanup.
    let closed = harness.close_session(handle);
    assert_eq!(closed, PAM_SUCCESS, "pam_sm_close_session must succeed");
    assert_status(&sandbox, "unlocked=0");
    let cleanups = harness.cleanup_count();
    assert!(cleanups > 0, "the module data cleanup callback must run");

    // --- 2. wrong password: PAM_IGNORE, vault stays locked ------------------
    harness.reset();
    harness.set_user(&user_name);
    harness.set_authtok(Some("definitely-wrong"));
    assert_eq!(
        harness.authenticate(handle),
        PAM_SUCCESS
    );
    assert_eq!(
        harness.open_session(handle),
        PAM_IGNORE,
        "a wrong password must be PAM_IGNORE, not a hard session failure"
    );
    assert_status(&sandbox, "unlocked=0");
    assert!(
        harness.log_count() > 0,
        "the module must log a secret-free warning"
    );

    // --- 3. no authtok: nothing happens ------------------------------------
    harness.reset();
    harness.set_user(&user_name);
    harness.set_authtok(None);
    assert_eq!(
        harness.authenticate(handle),
        PAM_IGNORE,
        "no token means PAM_IGNORE"
    );
    assert_eq!(
        harness.open_session(handle),
        PAM_IGNORE
    );
    assert_status(&sandbox, "unlocked=0");
    drop(daemon);

    // --- 4. no daemon: the module spawns one and feeds it on stdin ---------
    harness.reset();
    harness.set_user(&user_name);
    harness.set_authtok(Some(PASS));
    assert_eq!(
        harness.authenticate(handle),
        PAM_SUCCESS
    );
    assert_eq!(
        harness.open_session(handle),
        PAM_SUCCESS,
        "the module must start a daemon and unlock through it"
    );
    assert!(
        sandbox.socket().exists(),
        "the spawned daemon must bind the socket"
    );
    assert_status(&sandbox, "unlocked=1");

    // The passphrase must never appear in any delima-keyringd argv.
    let mut found = false;
    for entry in fs::read_dir("/proc").unwrap().flatten() {
        let name = entry.file_name();
        let Some(pid) = name
            .to_str()
            .filter(|name| name.bytes().all(|byte| byte.is_ascii_digit()))
        else {
            continue;
        };
        let Ok(cmdline) = fs::read(format!("/proc/{pid}/cmdline")) else {
            continue;
        };
        let text = String::from_utf8_lossy(&cmdline);
        if text.contains("delima-keyringd") {
            found = true;
            assert!(
                !text.contains(PASS),
                "the passphrase must never appear in argv: {text}"
            );
        }
    }
    assert!(found, "a delima-keyringd process must exist");

    // --- 4b. a session daemon that appears just after the PAM spawn attempt
    // is still unlocked, instead of PAM giving up in the startup race that
    // systemd user units and delima-session create on logout/login. ---------
    kill_spawned_daemons(&sandbox);
    let clean = Instant::now() + Duration::from_secs(5);
    while control::status(&sandbox.socket()).is_ok() && Instant::now() < clean {
        std::thread::sleep(Duration::from_millis(25));
    }
    pam_delima_keyring::test_support::set_env_var("DELIMA_KEYRINGD", "/bin/false");
    harness.reset();
    harness.set_user(&user_name);
    harness.set_authtok(Some(PASS));
    assert_eq!(harness.authenticate(handle), PAM_SUCCESS);
    let (daemon_tx, daemon_rx) = std::sync::mpsc::channel();
    let raced_daemon = std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(Duration::from_millis(200));
            daemon_tx.send(start_locked_daemon(&sandbox)).unwrap();
        });
        let opened = harness.open_session(handle);
        assert_eq!(
            opened, PAM_SUCCESS,
            "PAM must wait for a daemon that starts moments after its own spawn failed"
        );
        let daemon = daemon_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("delayed daemon");
        assert_status(&sandbox, "unlocked=1");
        daemon
    });
    pam_delima_keyring::test_support::set_env_var(
        "DELIMA_KEYRINGD",
        env!("CARGO_BIN_EXE_delima-keyringd"),
    );

    // --- 5. pam_sm_chauthtok rotates the vault password --------------------
    harness.reset();
    harness.set_user(&user_name);
    harness.set_old_authtok(PASS);
    harness.set_authtok(Some(NEW_PASS));
    // The preliminary phase is a no-op so other modules can run their checks first.
    assert_eq!(
        harness.chauthtok(handle, 0),
        PAM_IGNORE,
        "the PRELIM phase must not touch the vault"
    );
    let update = harness.chauthtok(handle, PAM_UPDATE_AUTHTOK);
    let logs = harness.log_count();
    let last = harness.last_log();
    assert_eq!(
        update, PAM_SUCCESS,
        "pam_sm_chauthtok must rotate the vault password (module logged {logs} warning(s), last: {last})"
    );
    // The new password now opens the vault on disk; the old one does not.
    let mut reopen = Command::new(env!("CARGO_BIN_EXE_delima-keyring"));
    reopen.arg("--vault-dir").arg(sandbox.vault()).arg("list");
    sandbox.apply(&mut reopen);
    reopen.env("DELIMA_KEYRING_PASSPHRASE", NEW_PASS);
    let out = reopen.output().expect("list with the new password");
    assert!(
        out.status.success(),
        "the new password must open the vault: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let mut stale = Command::new(env!("CARGO_BIN_EXE_delima-keyring"));
    stale.arg("--vault-dir").arg(sandbox.vault()).arg("list");
    sandbox.apply(&mut stale);
    stale.env("DELIMA_KEYRING_PASSPHRASE", PASS);
    assert!(
        !stale
            .output()
            .expect("list with the old password")
            .status
            .success(),
        "the old password must no longer open the vault"
    );
    kill_spawned_daemons(&sandbox);
    drop(raced_daemon);

    // --- 6. real libpam stack in a temporary pam.d --------------------------
    // `pam_sm_chauthtok` rotated the vault password, so the real stack must present it.
    real_pam_stack(&sandbox, &user, NEW_PASS);
}

fn real_pam_stack(sandbox: &Sandbox, user: &CString, password: &str) {
    if !Path::new("/usr/include/security/pam_appl.h").exists()
        || !Path::new("/usr/lib/libpam.so.0").exists()
    {
        eprintln!("skipping the real-PAM layer: libpam development files are not installed");
        return;
    }
    let daemon = start_locked_daemon(sandbox);

    let confdir = sandbox.path("pam.d");
    fs::create_dir_all(&confdir).unwrap();
    let module = pam_library_path();
    fs::write(
        confdir.join("cherry-test"),
        format!(
            "auth required {module}\naccount required pam_permit.so\nsession required {module}\n",
            module = module.display()
        ),
    )
    .unwrap();
    fs::set_permissions(
        confdir.join("cherry-test"),
        fs::Permissions::from_mode(0o644),
    )
    .unwrap();

    let source = sandbox.path("harness.c");
    let harness = sandbox.path("pam_harness");
    fs::write(
        &source,
        format!(
            r#"
#include <security/pam_appl.h>
#include <stdio.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static int conv(int n, const struct pam_message **msg, struct pam_response **resp, void *data) {{
    const char *token = (const char *)data;
    struct pam_response *out = calloc((size_t)n, sizeof(*out));
    if (!out) return PAM_BUF_ERR;
    for (int i = 0; i < n; i++) {{
        if (msg[i]->msg_style == PAM_PROMPT_ECHO_OFF) {{
            out[i].resp = strdup(token);
        }}
    }}
    *resp = out;
    return PAM_SUCCESS;
}}

int main(void) {{
    struct pam_conv conv_s = {{ conv, (void *)"{password}" }};
    pam_handle_t *h = NULL;
    int rc = pam_start_confdir("cherry-test", "{user}", &conv_s, "{confdir}", &h);
    if (rc != PAM_SUCCESS) {{ fprintf(stderr, "pam_start_confdir=%d\n", rc); return 10; }}
    rc = pam_authenticate(h, 0);
    if (rc != PAM_SUCCESS) {{ fprintf(stderr, "pam_authenticate=%d\n", rc); pam_end(h, rc); return 11; }}
    rc = pam_open_session(h, 0);
    if (rc != PAM_SUCCESS) {{ fprintf(stderr, "pam_open_session=%d\n", rc); pam_end(h, rc); return 12; }}
    printf("opened\n");
    fflush(stdout);
    rc = pam_close_session(h, 0);
    pam_end(h, rc);
    return 0;
}}
"#,
            user = user.to_string_lossy(),
            password = password,
            confdir = confdir.display()
        ),
    )
    .unwrap();

    let compile = Command::new("cc")
        .arg("-o")
        .arg(&harness)
        .arg(&source)
        .arg("-lpam")
        .output()
        .expect("run cc");
    assert!(
        compile.status.success(),
        "cc failed: {}",
        String::from_utf8_lossy(&compile.stderr)
    );

    let mut command = Command::new(&harness);
    sandbox.apply(&mut command);
    let output = command.output().expect("run the PAM harness");
    assert!(
        output.status.success(),
        "real PAM stack failed: status={} stdout={} stderr={}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("opened"),
        "the session must have opened"
    );
    // The daemon saw a real unlock and then the module's lock request.
    let log = fs::read_to_string(&daemon.log).unwrap_or_default();
    assert!(
        log.contains("control unlock: vault unlocked"),
        "the real PAM stack must have unlocked the daemon's vault: {log}"
    );
    assert!(
        log.contains("control lock: vault locked"),
        "pam_close_session must have locked the vault: {log}"
    );
    assert!(
        !log.contains(PASS),
        "the daemon log must never contain the passphrase: {log}"
    );
    // `pam_close_session` ran the module's lock path.
    assert_status(sandbox, "unlocked=0");
}
