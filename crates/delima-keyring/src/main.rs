//! `delima-keyring` CLI.
//!
//! Every command requires an isolated vault directory via `--vault-dir` or
//! `DELIMA_KEYRING_DIR`; the default `$XDG_DATA_HOME/delima-keyring/vault`,
//! `$XDG_DATA_HOME/keyrings`, and legacy `$XDG_DATA_HOME/cherry-keyring/vault` are refused
//! unless `--production` or `--allow-default-dir` is passed explicitly.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::io::{self, IsTerminal, Read, Write};
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, anyhow, bail};
use clap::{Args, Parser, Subcommand};
use zeroize::Zeroizing;

use delima_keyring::backup::{self, ConflictPolicy};
use delima_keyring::passphrase::{
    compat_var, read_fd_bytes, read_tty_passphrase, trim_secret_newline,
};
use delima_keyring::vault::{self, Vault, VaultError, VaultLock};

#[derive(Parser)]
#[command(
    name = "delima-keyring",
    version,
    about = "Encrypted Secret Service vault (DELIMA)"
)]
struct Cli {
    /// Vault directory. Required outside production mode; the default keyring directory
    /// is refused without --production or --allow-default-dir.
    #[arg(long, global = true, env = "DELIMA_KEYRING_DIR", value_name = "PATH")]
    vault_dir: Option<PathBuf>,

    /// Explicitly allow the default keyring directory (escape hatch; off by default).
    #[arg(long, global = true)]
    allow_default_dir: bool,

    /// Use production defaults (`$XDG_DATA_HOME/delima-keyring/vault`), migrating the
    /// legacy `cherry-keyring` vault on first start.
    #[arg(long, global = true)]
    production: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Create a new encrypted vault with the default `login` collection.
    Init {
        #[command(flatten)]
        pass: PassOpts,
    },
    /// Mark collections unlocked and persist the flags.
    Unlock {
        #[command(flatten)]
        pass: PassOpts,
        #[arg(long = "collection")]
        collections: Vec<String>,
    },
    /// Mark collections locked and persist the flags.
    Lock {
        #[command(flatten)]
        pass: PassOpts,
        #[arg(long = "collection")]
        collections: Vec<String>,
    },
    /// Re-encrypt the vault under a new master passphrase.
    ChangePassword {
        #[command(flatten)]
        pass: PassOpts,
        #[command(flatten)]
        new_pass: NewPassOpts,
    },
    /// List collections and items (secrets are redacted by default).
    List {
        #[command(flatten)]
        pass: PassOpts,
        #[arg(long)]
        show_secrets: bool,
    },
    /// Store an item. Attributes are exact-match index keys (`key=value`).
    Store {
        #[command(flatten)]
        pass: PassOpts,
        #[arg(long, default_value = "login")]
        collection: String,
        #[arg(long)]
        label: String,
        #[arg(long = "attribute", value_parser = parse_attribute, value_name = "KEY=VALUE")]
        attributes: Vec<(String, String)>,
        #[arg(long, default_value = "text/plain")]
        content_type: String,
        #[arg(long, value_name = "FD")]
        secret_fd: Option<i32>,
        #[arg(long, value_name = "FILE")]
        secret_file: Option<PathBuf>,
        /// Replace an item with identical attributes instead of adding a duplicate.
        #[arg(long)]
        replace: bool,
    },
    /// Search by exact attribute subset (as libsecret requires).
    Search {
        #[command(flatten)]
        pass: PassOpts,
        #[arg(long)]
        collection: Option<String>,
        #[arg(long = "attribute", value_parser = parse_attribute, value_name = "KEY=VALUE")]
        attributes: Vec<(String, String)>,
        #[arg(long)]
        show_secrets: bool,
    },
    /// Delete by item id, or by label/attribute subset.
    Delete {
        #[command(flatten)]
        pass: PassOpts,
        #[arg(long)]
        collection: Option<String>,
        #[arg(long)]
        id: Option<String>,
        #[arg(long)]
        label: Option<String>,
        #[arg(long = "attribute", value_parser = parse_attribute, value_name = "KEY=VALUE")]
        attributes: Vec<(String, String)>,
    },
    /// Export all collections to an independently-encrypted `.cherrykey` file.
    Export {
        #[command(flatten)]
        pass: PassOpts,
        #[arg(long, short)]
        output: PathBuf,
        #[arg(long)]
        force: bool,
        #[command(flatten)]
        backup_pass: BackupPassOpts,
    },
    /// Preview a `.cherrykey` import: validate and report counts/conflicts without writing.
    #[command(visible_alias = "preview-import")]
    Preview {
        #[command(flatten)]
        pass: PassOpts,
        #[arg(long, short)]
        input: PathBuf,
        #[arg(long, default_value = "skip-existing")]
        conflict_policy: String,
        #[command(flatten)]
        backup_pass: BackupPassOpts,
    },
    /// Import a `.cherrykey` file into this vault (may use a different master passphrase).
    Load {
        #[command(flatten)]
        pass: PassOpts,
        #[arg(long, short)]
        input: PathBuf,
        #[arg(long, default_value = "skip-existing")]
        conflict_policy: String,
        #[command(flatten)]
        backup_pass: BackupPassOpts,
    },
    /// Show vault metadata; also lists collections when a passphrase is supplied.
    Status {
        #[command(flatten)]
        pass: PassOpts,
    },
}

#[derive(Args, Clone, Debug, Default)]
struct PassOpts {
    #[arg(long, value_name = "FD")]
    passphrase_fd: Option<i32>,
    #[arg(long, value_name = "VAR")]
    passphrase_env: Option<String>,
    #[arg(long, value_name = "FILE")]
    passphrase_file: Option<PathBuf>,
}

#[derive(Args, Clone, Debug, Default)]
struct NewPassOpts {
    #[arg(long, value_name = "FD")]
    new_passphrase_fd: Option<i32>,
    #[arg(long, value_name = "VAR")]
    new_passphrase_env: Option<String>,
    #[arg(long, value_name = "FILE")]
    new_passphrase_file: Option<PathBuf>,
}

#[derive(Args, Clone, Debug, Default)]
struct BackupPassOpts {
    #[arg(long, value_name = "FD")]
    backup_passphrase_fd: Option<i32>,
    #[arg(long, value_name = "VAR")]
    backup_passphrase_env: Option<String>,
    #[arg(long, value_name = "FILE")]
    backup_passphrase_file: Option<PathBuf>,
}

fn parse_attribute(raw: &str) -> std::result::Result<(String, String), String> {
    let (key, value) = raw
        .split_once('=')
        .ok_or_else(|| format!("attribute '{raw}' must be KEY=VALUE"))?;
    if key.is_empty() {
        return Err("attribute key must not be empty".to_string());
    }
    Ok((key.to_string(), value.to_string()))
}

fn read_passphrase(
    fd: Option<i32>,
    env_var: Option<&str>,
    file: Option<&Path>,
    fallback_env: &str,
    legacy_env: &str,
    prompt: &str,
    stdin_fallback: bool,
) -> Result<Option<Zeroizing<String>>> {
    if let Some(fd) = fd {
        return Ok(Some(delima_keyring::passphrase::read_fd_passphrase(fd)?));
    }
    if let Some(var) = env_var {
        return Ok(Some(delima_keyring::passphrase::read_env_passphrase(var)?));
    }
    if let Some(file) = file {
        return Ok(Some(delima_keyring::passphrase::read_file_passphrase(
            file,
        )?));
    }
    match compat_var(fallback_env, legacy_env) {
        Ok(Some(value)) => return Ok(Some(Zeroizing::new(value))),
        Ok(None) => {}
        Err(_) => bail!("environment variable {fallback_env} is not valid UTF-8"),
    }
    if !stdin_fallback {
        return Ok(None);
    }
    if io::stdin().is_terminal() {
        // Production-facing interactive path: read from the controlling terminal with
        // echo disabled; never echo, log, or pass the passphrase through argv/env.
        return Ok(Some(read_tty_passphrase(prompt)?));
    }
    eprint!("{prompt}");
    io::stderr().flush()?;
    let mut line = Zeroizing::new(String::new());
    io::stdin().read_line(&mut line)?;
    if line.is_empty() {
        bail!("no passphrase supplied");
    }
    let trimmed = line.trim_end_matches(['\n', '\r']).to_string();
    Ok(Some(Zeroizing::new(trimmed)))
}

fn required_passphrase(opts: &PassOpts, prompt: &str) -> Result<Zeroizing<String>> {
    read_passphrase(
        opts.passphrase_fd,
        opts.passphrase_env.as_deref(),
        opts.passphrase_file.as_deref(),
        "DELIMA_KEYRING_PASSPHRASE",
        "CHERRY_KEYRING_PASSPHRASE",
        prompt,
        true,
    )?
    .ok_or_else(|| anyhow!("passphrase required"))
}

fn required_new_passphrase(opts: &NewPassOpts) -> Result<Zeroizing<String>> {
    read_passphrase(
        opts.new_passphrase_fd,
        opts.new_passphrase_env.as_deref(),
        opts.new_passphrase_file.as_deref(),
        "DELIMA_KEYRING_NEW_PASSPHRASE",
        "CHERRY_KEYRING_NEW_PASSPHRASE",
        "New vault passphrase: ",
        true,
    )?
    .ok_or_else(|| anyhow!("new passphrase required"))
}

fn required_backup_passphrase(opts: &BackupPassOpts) -> Result<Zeroizing<String>> {
    read_passphrase(
        opts.backup_passphrase_fd,
        opts.backup_passphrase_env.as_deref(),
        opts.backup_passphrase_file.as_deref(),
        "DELIMA_KEYRING_BACKUP_PASSPHRASE",
        "CHERRY_KEYRING_BACKUP_PASSPHRASE",
        "Backup passphrase: ",
        true,
    )?
    .ok_or_else(|| anyhow!("backup passphrase required"))
}

fn read_vault_secret(fd: Option<i32>, file: Option<&Path>) -> Result<Vec<u8>> {
    match (fd, file) {
        (Some(_), Some(_)) => bail!("use either --secret-fd or --secret-file, not both"),
        (Some(fd), None) => Ok(read_fd_bytes(fd)?),
        (None, Some(file)) => Ok(std::fs::read(file)?),
        (None, None) => {
            let mut buf = Vec::new();
            io::stdin().lock().read_to_end(&mut buf)?;
            Ok(trim_secret_newline(buf))
        }
    }
}

/// The vault plus the directory writer lock held for the whole CLI command, so the CLI
/// and daemon serialize read-modify-write cycles.
struct LockedVault {
    vault: Vault,
    _lock: Option<VaultLock>,
}

impl Deref for LockedVault {
    type Target = Vault;
    fn deref(&self) -> &Self::Target {
        &self.vault
    }
}

impl DerefMut for LockedVault {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.vault
    }
}

fn acquire_existing_lock(dir: &Path) -> Result<Option<VaultLock>> {
    if dir.exists() {
        Ok(Some(VaultLock::acquire_existing(dir)?))
    } else {
        Ok(None)
    }
}

fn open_vault(dir: &Path, opts: &PassOpts) -> Result<LockedVault> {
    let pass = required_passphrase(opts, "Vault passphrase: ")?;
    let lock = acquire_existing_lock(dir)?;
    let vault = Vault::open(dir, pass.as_bytes())?;
    Ok(LockedVault { vault, _lock: lock })
}

fn open_vault_readonly(dir: &Path, opts: &PassOpts) -> Result<LockedVault> {
    let pass = required_passphrase(opts, "Vault passphrase: ")?;
    let lock = acquire_existing_lock(dir)?;
    let vault = Vault::open_readonly(dir, pass.as_bytes())?;
    Ok(LockedVault { vault, _lock: lock })
}

fn resolve_or_create_collection(vault: &mut Vault, requested: &str) -> Result<String> {
    if let Some(name) = vault.state()?.resolve_name(requested) {
        return Ok(name);
    }
    Ok(vault
        .state_mut()?
        .ensure_collection(requested, Some(requested)))
}

fn selected_collections(vault: &Vault, requested: &[String]) -> Result<Vec<String>> {
    let state = vault.state()?;
    if requested.is_empty() {
        return Ok(state.collections.keys().cloned().collect());
    }
    requested
        .iter()
        .map(|name| {
            state
                .resolve_name(name)
                .ok_or_else(|| anyhow!("collection '{name}' does not exist"))
        })
        .collect()
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    let vault_dir = match cli.vault_dir.clone() {
        Some(dir) => Some(dir),
        None => match compat_var("DELIMA_KEYRING_DIR", "CHERRY_KEYRING_DIR") {
            Ok(Some(value)) if !value.is_empty() => Some(PathBuf::from(value)),
            Ok(Some(_)) | Ok(None) => None,
            Err(_) => bail!("DELIMA_KEYRING_DIR is not valid UTF-8"),
        },
    };
    let dir = vault::resolve_vault_dir_with_mode(
        vault_dir.as_deref(),
        cli.allow_default_dir,
        cli.production,
    )?;

    match cli.command {
        Command::Init { pass } => {
            if Vault::is_initialized(&dir) {
                bail!("vault already exists at {}", dir.display());
            }
            let passphrase = required_passphrase(&pass, "New vault passphrase: ")?;
            if passphrase.is_empty() {
                bail!("refusing an empty master passphrase");
            }
            vault::ensure_private_dir(&dir)?;
            let _lock = VaultLock::acquire_create(&dir)?;
            if Vault::is_initialized(&dir) {
                bail!("vault already exists at {}", dir.display());
            }
            let vault = Vault::create(&dir, passphrase.as_bytes())?;
            println!("initialized vault at {}", vault.path().display());
        }
        Command::Unlock { pass, collections } => {
            let mut vault = open_vault(&dir, &pass)?;
            let names = selected_collections(&vault, &collections)?;
            for name in &names {
                vault.state_mut()?.set_collection_locked(name, false);
            }
            vault.save()?;
            println!(
                "unlocked {} collection(s): {}",
                names.len(),
                names.join(", ")
            );
        }
        Command::Lock { pass, collections } => {
            let mut vault = open_vault(&dir, &pass)?;
            let names = selected_collections(&vault, &collections)?;
            for name in &names {
                vault.state_mut()?.set_collection_locked(name, true);
            }
            vault.save()?;
            println!("locked {} collection(s): {}", names.len(), names.join(", "));
        }
        Command::ChangePassword { pass, new_pass } => {
            let mut vault = open_vault(&dir, &pass)?;
            let new = required_new_passphrase(&new_pass)?;
            if new.is_empty() {
                bail!("refusing an empty master passphrase");
            }
            vault.change_passphrase(new.as_bytes())?;
            println!("master passphrase changed");
        }
        Command::List { pass, show_secrets } => {
            let vault = open_vault(&dir, &pass)?;
            let state = vault.state()?;
            println!("vault: {}", vault.path().display());
            for (name, collection) in &state.collections {
                println!(
                    "collection {name}  label={:?}  locked={}  items={}",
                    collection.label,
                    collection.locked,
                    collection.items.len()
                );
                for item in collection.items.values() {
                    println!(
                        "  item {}  label={:?}  content_type={}  attributes={}",
                        item.id,
                        item.label,
                        item.content_type,
                        format_attributes(&item.attributes)
                    );
                    if show_secrets {
                        println!(
                            "    secret={:?}",
                            String::from_utf8_lossy(item.secret.expose())
                        );
                    }
                }
            }
        }
        Command::Store {
            pass,
            collection,
            label,
            attributes,
            content_type,
            secret_fd,
            secret_file,
            replace,
        } => {
            let mut vault = open_vault(&dir, &pass)?;
            let attributes = attributes.into_iter().collect::<BTreeMap<_, _>>();
            let secret = read_vault_secret(secret_fd, secret_file.as_deref())?;
            let name = resolve_or_create_collection(&mut vault, &collection)?;
            let (id, updated) = if replace {
                let (id, updated) = vault.state_mut()?.upsert_item(
                    &name,
                    &label,
                    attributes,
                    secret,
                    &content_type,
                )?;
                (id, updated)
            } else {
                let id = vault.state_mut()?.insert_item(
                    &name,
                    &label,
                    attributes,
                    secret,
                    &content_type,
                )?;
                (id, false)
            };
            vault.save()?;
            if updated {
                println!("replaced item {id} in collection {name}");
            } else {
                println!("stored item {id} in collection {name}");
            }
        }
        Command::Search {
            pass,
            collection,
            attributes,
            show_secrets,
        } => {
            let vault = open_vault(&dir, &pass)?;
            let state = vault.state()?;
            let only = match collection {
                Some(name) => Some(
                    state
                        .resolve_name(&name)
                        .ok_or_else(|| anyhow!("collection '{name}' does not exist"))?,
                ),
                None => None,
            };
            let query = attributes.into_iter().collect::<BTreeMap<_, _>>();
            let (unlocked, locked) = state.search(&query, only.as_deref());
            for (bucket, matches) in [("unlocked", &unlocked), ("locked", &locked)] {
                for item_ref in matches {
                    let item = state
                        .item(&item_ref.collection, &item_ref.item_id)
                        .ok_or_else(|| anyhow!("item vanished during search"))?;
                    println!(
                        "{}\t{}\t{}\t{}\t{}",
                        bucket,
                        item_ref.collection,
                        item.id,
                        item.label,
                        format_attributes(&item.attributes)
                    );
                    if show_secrets {
                        println!(
                            "  secret={:?}",
                            String::from_utf8_lossy(item.secret.expose())
                        );
                    }
                }
            }
        }
        Command::Delete {
            pass,
            collection,
            id,
            label,
            attributes,
        } => {
            let mut vault = open_vault(&dir, &pass)?;
            let query = attributes.into_iter().collect::<BTreeMap<_, _>>();
            if let Some(id) = id {
                let name = match collection {
                    Some(name) => vault
                        .state()?
                        .resolve_name(&name)
                        .ok_or_else(|| anyhow!("collection '{name}' does not exist"))?,
                    None => vault
                        .state()?
                        .resolve_name("login")
                        .unwrap_or_else(|| "login".to_string()),
                };
                if !vault.state_mut()?.delete_item(&name, &id) {
                    bail!("item '{id}' not found in collection '{name}'");
                }
                vault.save()?;
                println!("deleted item {id} from collection {name}");
            } else {
                if label.is_none() && query.is_empty() {
                    bail!("specify --id, or --label/--attribute criteria");
                }
                let only = match collection {
                    Some(name) => Some(
                        vault
                            .state()?
                            .resolve_name(&name)
                            .ok_or_else(|| anyhow!("collection '{name}' does not exist"))?,
                    ),
                    None => None,
                };
                let mut deleted = 0usize;
                let state = vault.state_mut()?;
                for (name, target) in state.collections.iter_mut() {
                    if let Some(only) = &only {
                        if only != name {
                            continue;
                        }
                    }
                    let ids: Vec<String> = target
                        .items
                        .values()
                        .filter(|item| {
                            item.matches_attributes(&query)
                                && label.as_ref().is_none_or(|l| &item.label == l)
                        })
                        .map(|item| item.id.clone())
                        .collect();
                    deleted += ids.len();
                    for id in ids {
                        target.items.remove(&id);
                    }
                    if deleted > 0 {
                        target.modified = delima_keyring::vault::now_secs();
                    }
                }
                if deleted == 0 {
                    bail!("no matching items");
                }
                vault.save()?;
                println!("deleted {deleted} matching item(s)");
            }
        }
        Command::Export {
            pass,
            output,
            force,
            backup_pass,
        } => {
            let vault = open_vault(&dir, &pass)?;
            let backup_passphrase = required_backup_passphrase(&backup_pass)?;
            backup::export_to_file(&vault, backup_passphrase.as_bytes(), &output, force)
                .with_context(|| format!("exporting to {}", output.display()))?;
            println!(
                "exported vault {} to {}",
                vault.path().display(),
                output.display()
            );
        }
        Command::Preview {
            pass,
            input,
            conflict_policy,
            backup_pass,
        } => {
            let vault = open_vault_readonly(&dir, &pass)?;
            let policy: ConflictPolicy = conflict_policy
                .parse()
                .map_err(|e: String| anyhow!("invalid --conflict-policy: {e}"))?;
            let backup_passphrase = required_backup_passphrase(&backup_pass)?;
            let report =
                backup::preview_into_vault(&vault, &input, backup_passphrase.as_bytes(), policy)
                    .with_context(|| format!("previewing {}", input.display()))?;
            println!(
                "preview {} against {} using policy {} (no changes written): {report}",
                input.display(),
                vault.path().display(),
                policy
            );
        }
        Command::Load {
            pass,
            input,
            conflict_policy,
            backup_pass,
        } => {
            let mut vault = open_vault(&dir, &pass)?;
            let policy: ConflictPolicy = conflict_policy
                .parse()
                .map_err(|e: String| anyhow!("invalid --conflict-policy: {e}"))?;
            let backup_passphrase = required_backup_passphrase(&backup_pass)?;
            let report =
                backup::load_into_vault(&mut vault, &input, backup_passphrase.as_bytes(), policy)
                    .with_context(|| format!("loading {}", input.display()))?;
            println!(
                "loaded {} into {} using policy {}: {report}",
                input.display(),
                vault.path().display(),
                policy
            );
        }
        Command::Status { pass } => {
            let status = Vault::status(&dir)?;
            println!("vault: {}", status.path.display());
            if !status.exists {
                println!("state: not initialized");
                return Ok(());
            }
            println!("state: on disk ({})", status.size);
            if let Some(modified) = status.modified {
                println!("modified: {modified} (unix seconds)");
            }
            if let Some(header) = &status.header {
                println!(
                    "kdf: argon2id m={} t={} p={} salt={}B",
                    header.params.m_cost,
                    header.params.t_cost,
                    header.params.p_cost,
                    header.salt.len()
                );
            }
            match read_passphrase(
                pass.passphrase_fd,
                pass.passphrase_env.as_deref(),
                pass.passphrase_file.as_deref(),
                "DELIMA_KEYRING_PASSPHRASE",
                "CHERRY_KEYRING_PASSPHRASE",
                "",
                false,
            )? {
                Some(passphrase) => {
                    let _lock = acquire_existing_lock(&dir)?;
                    match Vault::open(&dir, passphrase.as_bytes()) {
                        Ok(vault) => {
                            let state = vault.state()?;
                            for (name, collection) in &state.collections {
                                println!(
                                    "collection {name}  label={:?}  locked={}  items={}",
                                    collection.label,
                                    collection.locked,
                                    collection.items.len()
                                );
                            }
                        }
                        Err(VaultError::Crypto(err)) => {
                            println!("unlock: failed ({err})");
                        }
                        Err(err) => return Err(err.into()),
                    }
                }
                None => println!("unlock: not attempted (no passphrase source supplied)"),
            }
        }
    }
    Ok(())
}

fn format_attributes(attributes: &BTreeMap<String, String>) -> String {
    attributes
        .iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect::<Vec<_>>()
        .join(",")
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("delima-keyring: {error:#}");
            ExitCode::FAILURE
        }
    }
}
