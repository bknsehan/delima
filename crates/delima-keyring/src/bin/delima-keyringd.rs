//! `delima-keyringd` — FreeDesktop Secret Service (`org.freedesktop.secrets`) daemon.
//!
//! Two unlock paths exist:
//!
//! - startup (`--unlock-passphrase-fd` and friends, or an interactive stdin prompt), and
//! - the authenticated control socket (`--control-socket`), which PAM uses to hand over the
//!   login passphrase after `pam_sm_authenticate` captured it.
//!
//! `--production` enables the default paths (`$XDG_DATA_HOME/delima-keyring/vault` with
//! legacy `cherry-keyring` migration, and `$XDG_RUNTIME_DIR/delima-keyring/control.sock`)
//! and the Tupai `delima-keyring-prompt` dialog unless `--prompt-cmd` overrides it.

#![forbid(unsafe_code)]

use std::io::{self, BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail};
use clap::Parser;
use zeroize::Zeroizing;

use delima_keyring::control::{self, ControlStatus, ControlVault, UnlockOutcome};
use delima_keyring::dbus_service::{self, PromptBackend};
use delima_keyring::passphrase::{
    compat_var, read_env_passphrase, read_fd_passphrase, read_file_passphrase,
    read_tty_passphrase,
};
use delima_keyring::prompt::CommandPromptHook;
use delima_keyring::vault::{self, Vault, VaultError, VaultLock};

#[derive(Parser, Debug)]
#[command(
    name = "delima-keyringd",
    version,
    about = "DELIMA org.freedesktop.secrets and Secret portal daemon"
)]
struct Args {
    /// Vault directory. Required unless DELIMA_KEYRING_DIR is set or --production.
    #[arg(long, env = "DELIMA_KEYRING_DIR", value_name = "PATH")]
    vault_dir: Option<PathBuf>,

    /// Explicitly allow the default keyring directory (off by default).
    #[arg(long)]
    allow_default_dir: bool,

    /// Production service mode: default vault/control paths, legacy vault migration,
    /// default Tupai prompt dialog, and the org.freedesktop.impl.portal.Secret backend.
    #[arg(long)]
    production: bool,

    /// Disable the default production prompt dialog (non-production tests/policy).
    #[arg(long)]
    no_prompt: bool,

    /// Read the unlock passphrase from an inherited file descriptor.
    #[arg(long, value_name = "FD")]
    unlock_passphrase_fd: Option<i32>,

    /// Read the unlock passphrase from this environment variable.
    #[arg(long, value_name = "VAR")]
    unlock_passphrase_env: Option<String>,

    /// Read the unlock passphrase from this file.
    #[arg(long, value_name = "FILE")]
    unlock_passphrase_file: Option<PathBuf>,

    /// Create the vault if it does not exist yet.
    #[arg(long)]
    init_if_missing: bool,

    /// Serve a locked vault and wait for the control socket to unlock it (PAM session mode).
    #[arg(long)]
    start_locked: bool,

    /// Listen on this UNIX socket for authenticated unlock/lock/change-password requests.
    #[arg(long, value_name = "PATH")]
    control_socket: Option<PathBuf>,

    /// UID allowed to use the control socket (defaults to the daemon's own UID).
    #[arg(long, value_name = "UID")]
    control_uid: Option<u32>,

    /// Run an external prompt program for interactive unlock (`sh -c <cmd>`).
    /// In production mode defaults to `delima-keyring-prompt`.
    #[arg(long, value_name = "CMD")]
    prompt_cmd: Option<String>,

    /// Touch this file once the bus name, service object and initial objects are ready.
    #[arg(long, value_name = "FILE")]
    ready_file: Option<PathBuf>,

    /// Override the D-Bus address (defaults to DBUS_SESSION_BUS_ADDRESS).
    #[arg(long, value_name = "ADDRESS")]
    bus_address: Option<String>,

    /// Keep running without a D-Bus connection (control-socket-only mode).
    #[arg(long)]
    control_only: bool,
}

fn read_passphrase(args: &Args) -> Result<Option<Zeroizing<String>>> {
    if let Some(fd) = args.unlock_passphrase_fd {
        return Ok(Some(read_fd_passphrase(fd)?));
    }
    if let Some(var) = args.unlock_passphrase_env.as_deref() {
        return Ok(Some(read_env_passphrase(var)?));
    }
    if let Some(file) = args.unlock_passphrase_file.as_deref() {
        return Ok(Some(read_file_passphrase(file)?));
    }
    match compat_var("DELIMA_KEYRING_PASSPHRASE", "CHERRY_KEYRING_PASSPHRASE") {
        Ok(Some(value)) => return Ok(Some(Zeroizing::new(value))),
        Ok(None) => {}
        Err(_) => bail!("DELIMA_KEYRING_PASSPHRASE is not valid UTF-8"),
    }
    if args.start_locked || args.control_only {
        return Ok(None);
    }
    if io::stdin().is_terminal() {
        // Production-facing interactive path: no echo, not in argv/env/logs.
        let passphrase = read_tty_passphrase("Vault passphrase: ")?;
        if passphrase.is_empty() {
            bail!("no unlock passphrase supplied");
        }
        return Ok(Some(passphrase));
    }
    eprint!("Vault passphrase: ");
    io::stderr().flush()?;
    let mut line = Zeroizing::new(String::new());
    io::stdin().lock().read_line(&mut line)?;
    if line.is_empty() {
        bail!("no unlock passphrase supplied");
    }
    let trimmed = line.trim_end_matches(['\n', '\r']).to_string();
    Ok(Some(Zeroizing::new(trimmed)))
}

/// Adapter exposing the daemon's vault to the control socket.
struct ControlBridge {
    state: Arc<Mutex<dbus_service::DaemonState>>,
    dir: PathBuf,
    init_if_missing: bool,
    /// Pinged after a successful unlock so the D-Bus side can publish new objects.
    reattach: async_channel::Sender<()>,
}

impl ControlBridge {
    fn with_vault<T>(
        &self,
        f: impl FnOnce(&mut Vault) -> Result<T, VaultError>,
    ) -> Result<T, VaultError> {
        let mut guard = dbus_service::lock_daemon_state(&self.state)?;
        guard.with_vault(f)
    }
}

impl ControlVault for ControlBridge {
    fn unlock_or_init(&self, passphrase: &[u8]) -> Result<UnlockOutcome, VaultError> {
        let mut guard = dbus_service::lock_daemon_state(&self.state)?;
        if guard.vault_is_unlocked() {
            if Vault::verify_passphrase(&self.dir, passphrase)? {
                return Ok(UnlockOutcome::AlreadyUnlocked);
            }
            return Err(VaultError::Crypto(
                delima_keyring::crypto::CryptoError::Decrypt,
            ));
        }
        if !Vault::is_initialized(&self.dir) {
            if !self.init_if_missing {
                return Err(VaultError::NotInitialized(self.dir.clone()));
            }
            let created = Vault::create(&self.dir, passphrase)?;
            guard.replace_vault(created);
            eprintln!("delima-keyringd: control unlock: initialized a new vault");
            self.reattach.try_send(()).ok();
            return Ok(UnlockOutcome::Initialized);
        }
        guard.unlock_vault(passphrase)?;
        eprintln!("delima-keyringd: control unlock: vault unlocked");
        self.reattach.try_send(()).ok();
        Ok(UnlockOutcome::Unlocked)
    }

    fn change_password(&self, old: &[u8], new: &[u8]) -> Result<(), VaultError> {
        let mut guard = dbus_service::lock_daemon_state(&self.state)?;
        if !Vault::is_initialized(&self.dir) {
            return Err(VaultError::NotInitialized(self.dir.clone()));
        }
        if !Vault::verify_passphrase(&self.dir, old)? {
            return Err(VaultError::Crypto(
                delima_keyring::crypto::CryptoError::Decrypt,
            ));
        }
        guard.with_vault(|vault| {
            if !vault.is_unlocked() {
                vault.unlock(old)?;
            }
            vault.change_passphrase(new)
        })
    }

    fn lock(&self) -> Result<(), VaultError> {
        self.with_vault(|vault| {
            vault.lock();
            Ok(())
        })?;
        eprintln!("delima-keyringd: control lock: vault locked");
        Ok(())
    }

    fn status(&self) -> Result<ControlStatus, VaultError> {
        let mut guard = dbus_service::lock_daemon_state(&self.state)?;
        let initialized = Vault::is_initialized(&self.dir);
        guard.refresh_vault();
        let (unlocked, collections, locked_collections) = guard.collection_stats()?;
        Ok(ControlStatus {
            initialized,
            unlocked,
            collections,
            locked_collections,
        })
    }
}

fn build_state(
    args: &Args,
    dir: &Path,
    prompt: Arc<PromptBackend>,
) -> Result<Arc<Mutex<dbus_service::DaemonState>>> {
    let passphrase = read_passphrase(args)?;
    // Hold the directory writer lock across initial open/create so a concurrent CLI
    // cannot interleave with daemon startup recovery.
    let _startup_lock = VaultLock::acquire_create(dir)
        .with_context(|| format!("locking vault directory {}", dir.display()))?;
    let vault = match passphrase {
        Some(passphrase) => {
            if !Vault::is_initialized(dir) {
                if !args.init_if_missing {
                    bail!(
                        "vault is not initialized in {}; use --init-if-missing or `delima-keyring init`",
                        dir.display()
                    );
                }
                Vault::create(dir, passphrase.as_bytes())
                    .with_context(|| format!("initializing vault in {}", dir.display()))?
            } else {
                Vault::open(dir, passphrase.as_bytes())
                    .with_context(|| format!("opening vault in {}", dir.display()))?
            }
        }
        None => {
            if Vault::is_initialized(dir) {
                Vault::open_locked(dir)
                    .with_context(|| format!("reading vault metadata in {}", dir.display()))?
            } else {
                Vault::uninitialized(dir)
            }
        }
    };
    Ok(dbus_service::state_with_prompt(
        vault,
        prompt,
        args.init_if_missing,
    ))
}

/// Bind the control socket after the daemon has secured its role on the bus.
///
/// The bus name is the single ownership point: a daemon that loses it exits before
/// binding the socket, so PAM, the systemd user unit, D-Bus activation and
/// `delima-session` cannot split `org.freedesktop.secrets` and the control socket
/// between two processes.
fn bind_control(
    path: &Path,
    control_uid: Option<u32>,
    state: Arc<Mutex<dbus_service::DaemonState>>,
    dir: &Path,
    init_if_missing: bool,
    reattach: async_channel::Sender<()>,
) -> Result<control::ControlServer> {
    let uid = control_uid.unwrap_or_else(|| rustix::process::getuid().as_raw());
    let bridge = Arc::new(ControlBridge {
        state,
        dir: dir.to_path_buf(),
        init_if_missing,
        reattach,
    });
    let server = control::ControlServer::bind(path, uid, bridge)
        .with_context(|| format!("binding control socket {}", path.display()))?;
    eprintln!(
        "delima-keyringd: control socket {} (allowed uid {uid})",
        path.display()
    );
    Ok(server)
}

fn env_truthy(name: &str) -> bool {
    matches!(
        std::env::var(name).ok().as_deref().map(str::trim),
        Some("1" | "true" | "TRUE" | "yes" | "YES")
    )
}

async fn run(args: Args) -> Result<()> {
    let production = args.production || env_truthy("DELIMA_KEYRING_PRODUCTION");
    let vault_dir = match args.vault_dir.clone() {
        Some(dir) => Some(dir),
        None => match compat_var("DELIMA_KEYRING_DIR", "CHERRY_KEYRING_DIR") {
            Ok(Some(value)) if !value.is_empty() => Some(PathBuf::from(value)),
            Ok(Some(_)) | Ok(None) => None,
            Err(_) => bail!("DELIMA_KEYRING_DIR is not valid UTF-8"),
        },
    };
    let dir = vault::resolve_vault_dir_with_mode(
        vault_dir.as_deref(),
        args.allow_default_dir,
        production,
    )?;
    let prompt_command = match args.prompt_cmd.as_deref() {
        Some(command) => Some(command.to_string()),
        None if production && !args.no_prompt => Some("delima-keyring-prompt".to_string()),
        None => None,
    };
    let prompt_backend = match prompt_command {
        Some(command) => Arc::new(PromptBackend::new(Arc::new(
            CommandPromptHook::new(command).with_vault_dir(dir.clone()),
        ))),
        None => Arc::new(PromptBackend::disabled()),
    };
    let state = build_state(&args, &dir, prompt_backend)?;
    let (reattach_tx, reattach_rx) = async_channel::bounded(4);

    let control_path = if args.control_socket.is_some() || production {
        Some(control::resolve_control_socket_with_mode(
            args.control_socket.as_deref(),
            args.allow_default_dir,
            production,
        )?)
    } else {
        None
    };
    if args.control_only {
        let Some(path) = control_path.as_deref() else {
            bail!("--control-only requires --control-socket");
        };
        let _control = bind_control(
            path,
            args.control_uid,
            state.clone(),
            &dir,
            args.init_if_missing,
            reattach_tx.clone(),
        )?;
        if let Some(ready_file) = args.ready_file.as_deref() {
            std::fs::write(ready_file, b"ready\n")
                .with_context(|| format!("writing ready file {}", ready_file.display()))?;
        }
        eprintln!("delima-keyringd: control-only mode; no D-Bus connection");
        std::future::pending::<()>().await;
        return Ok(());
    }

    let mut builder = match args.bus_address.as_deref() {
        Some(address) => zbus::connection::Builder::address(address)?,
        None => zbus::connection::Builder::session()?,
    };
    // zbus defaults to `AllowReplacement | ReplaceExisting | DoNotQueue`. With those
    // defaults a second daemon (systemd unit, D-Bus activation, delima-session) takes
    // the name away from the daemon that already owns the PAM control socket, and when
    // the usurper loses the socket race it exits and leaves the name unowned. The
    // session then has a live keyring with no Secret Service. Keep DoNotQueue, drop the
    // replacement flags, and let `build()` fail with `NameTaken` for the loser.
    builder = builder
        .allow_name_replacements(false)
        .replace_existing_names(false)
        .name("org.freedesktop.secrets")?;
    builder = dbus_service::serve_static(builder, state.clone())?;
    let connection = match builder.build().await {
        Ok(connection) => connection,
        Err(zbus::Error::NameTaken) => {
            // Another session component already runs the service. Exiting cleanly keeps
            // the systemd unit from restarting in a loop and leaves the winner's control
            // socket in place for PAM to unlock.
            eprintln!(
                "delima-keyringd: org.freedesktop.secrets is already owned; leaving it to that daemon"
            );
            return Ok(());
        }
        Err(error) => {
            return Err(error)
                .context("connecting to the session bus and requesting org.freedesktop.secrets");
        }
    };
    dbus_service::attach(&connection, state.clone())
        .await
        .context("registering collection/item objects")?;

    let control = match control_path.as_deref() {
        Some(path) => Some(bind_control(
            path,
            args.control_uid,
            state.clone(),
            &dir,
            args.init_if_missing,
            reattach_tx,
        )?),
        None => None,
    };

    if let Some(ready_file) = args.ready_file.as_deref() {
        std::fs::write(ready_file, b"ready\n")
            .with_context(|| format!("writing ready file {}", ready_file.display()))?;
    }
    eprintln!(
        "delima-keyringd: serving org.freedesktop.secrets on {} (vault {})",
        connection
            .unique_name()
            .map(|name| name.as_str().to_string())
            .unwrap_or_else(|| "<no unique name>".to_string()),
        dir.display()
    );
    // A daemon started with `--start-locked` publishes its objects only after the control
    // socket unlocks the vault, so re-attach whenever that happens.
    let reattach_state = state.clone();
    let reattach_connection = connection.clone();
    connection
        .executor()
        .spawn(
            async move {
                while reattach_rx.recv().await.is_ok() {
                    if let Err(error) =
                        dbus_service::attach(&reattach_connection, reattach_state.clone()).await
                    {
                        eprintln!("delima-keyringd: cannot publish objects after unlock: {error}");
                    } else {
                        eprintln!("delima-keyringd: vault unlocked through the control socket");
                    }
                }
            },
            "delima-reattach",
        )
        .detach();

    let _keep_alive = control;
    std::future::pending::<()>().await;
    Ok(())
}

fn main() -> ExitCode {
    let args = Args::parse();
    match async_io::block_on(run(args)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("delima-keyringd: {error:#}");
            ExitCode::FAILURE
        }
    }
}
