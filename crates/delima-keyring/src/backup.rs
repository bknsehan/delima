//! Portable encrypted backup (`.cherrykey`) for `Export` / `Load`.
//!
//! The backup is independent of the vault passphrase: it is sealed with a separate
//! Argon2id-derived key from a user-supplied backup passphrase. The payload contains no
//! plaintext on disk, only the sealed envelope (magic `CHRYKBK\0`, version 1).
//!
//! Import is transactional from the caller's perspective: decryption and structural
//! validation happen before the target vault is touched, the accepted mutations are
//! applied to a cloned state, and the target is saved once at the end. A wrong backup
//! passphrase, a tampered byte, or a failed save leaves the target vault unchanged.
//!
//! Compatibility contract: the v1 magic, envelope version, KDF id, AAD
//! (`b"cherry-keyring/backup/v1"`), payload format (`cherry-keyring-backup`) and payload
//! version are intentionally unchanged across the product rename.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::crypto::{
    self, BACKUP_MAGIC, CryptoError, ENVELOPE_HEADER_LEN, KdfParams, MAX_CIPHERTEXT,
};
use crate::vault::{
    Collection, NewItem, SecretBytes, Vault, VaultError, sanitize_collection_name,
    write_private_file,
};

const BACKUP_FORMAT: &str = "cherry-keyring-backup";
const BACKUP_VERSION: u32 = 1;
const BACKUP_AAD: &[u8] = b"cherry-keyring/backup/v1";

/// Largest envelope accepted from an import path. Kept in lockstep with the envelope
/// parser's ciphertext cap.
const MAX_BACKUP_FILE_BYTES: u64 = (ENVELOPE_HEADER_LEN + MAX_CIPHERTEXT) as u64;
/// Import-side KDF ceilings checked before deriving a key. The original legacy exporter
/// always writes the 32 MiB / 3 / 1 default, so existing v1 backups stay compatible while
/// a hostile header cannot force gigabytes of Argon2 memory or excessive CPU.
const MAX_IMPORT_M_COST_KIB: u32 = 256 * 1024;
const MAX_IMPORT_T_COST: u32 = 16;
const MAX_IMPORT_P_COST: u32 = 8;

pub type Result<T, E = BackupError> = std::result::Result<T, E>;

#[derive(Debug, Error)]
pub enum BackupError {
    #[error(transparent)]
    Vault(#[from] VaultError),
    #[error("backup decryption failed (wrong backup passphrase or tampered data): {0}")]
    Crypto(#[from] CryptoError),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("backup payload is not valid JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("unsupported backup format: {0}")]
    UnsupportedFormat(String),
    #[error("unsupported backup version: {0}")]
    UnsupportedVersion(u32),
    #[error("invalid backup payload: {0}")]
    InvalidPayload(String),
}

/// Policy for items whose `(collection, label, attributes)` already exist in the target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConflictPolicy {
    /// Leave the target item and existing collection metadata/lock state untouched and
    /// skip the matching backup item. This is the default.
    SkipExisting,
    /// Replace the secret/content type of the matching target item.
    Overwrite,
    /// Replace the entire contents of each collection present in the backup.
    Replace,
}

impl std::str::FromStr for ConflictPolicy {
    type Err = String;

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        match value {
            "skip-existing" | "skip" | "skip_existing" => Ok(Self::SkipExisting),
            "overwrite" => Ok(Self::Overwrite),
            "replace" => Ok(Self::Replace),
            other => Err(format!(
                "unknown conflict policy '{other}' (expected skip-existing, overwrite, or replace)"
            )),
        }
    }
}

impl std::fmt::Display for ConflictPolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::SkipExisting => "skip-existing",
            Self::Overwrite => "overwrite",
            Self::Replace => "replace",
        })
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct BackupPayload {
    pub format: String,
    pub version: u32,
    pub created: u64,
    pub collections: Vec<BackupCollection>,
    #[serde(default)]
    pub aliases: BTreeMap<String, String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct BackupCollection {
    pub name: String,
    pub label: String,
    #[serde(default)]
    pub locked: bool,
    pub created: u64,
    pub modified: u64,
    #[serde(default)]
    pub items: Vec<BackupItem>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct BackupItem {
    pub label: String,
    #[serde(default)]
    pub attributes: BTreeMap<String, String>,
    pub secret: SecretBytes,
    #[serde(default = "default_content_type")]
    pub content_type: String,
    #[serde(default)]
    pub created: u64,
    #[serde(default)]
    pub modified: u64,
}

fn default_content_type() -> String {
    crate::vault::DEFAULT_CONTENT_TYPE.to_string()
}

/// Counts produced identically by a preview and by the matching commit. Only counts are
/// stored here; no secret value ever flows into this report or its `Display` form.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ImportReport {
    pub collections_created: usize,
    pub collections_existing: usize,
    pub items_inserted: usize,
    pub items_updated: usize,
    pub items_skipped: usize,
    pub items_replaced: usize,
    pub items_conflicted: usize,
    pub aliases_added: usize,
}

impl std::fmt::Display for ImportReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "collections_created={} collections_existing={} inserted={} updated={} skipped={} replaced={} conflicts={} aliases_added={}",
            self.collections_created,
            self.collections_existing,
            self.items_inserted,
            self.items_updated,
            self.items_skipped,
            self.items_replaced,
            self.items_conflicted,
            self.aliases_added
        )
    }
}

fn build_payload(vault: &Vault) -> Result<BackupPayload> {
    let state = vault.state()?;
    let collections = state
        .collections
        .values()
        .map(|collection| BackupCollection {
            name: collection.name.clone(),
            label: collection.label.clone(),
            locked: collection.locked,
            created: collection.created,
            modified: collection.modified,
            items: collection
                .items
                .values()
                .map(|item| BackupItem {
                    label: item.label.clone(),
                    attributes: item.attributes.clone(),
                    secret: item.secret.clone(),
                    content_type: item.content_type.clone(),
                    created: item.created,
                    modified: item.modified,
                })
                .collect(),
        })
        .collect();
    Ok(BackupPayload {
        format: BACKUP_FORMAT.to_string(),
        version: BACKUP_VERSION,
        created: now_secs(),
        collections,
        aliases: state.aliases.clone(),
    })
}

/// Serialize the unlocked vault and encrypt it with the independent backup passphrase.
/// The returned bytes are the complete `.cherrykey` file.
pub fn export(vault: &Vault, backup_passphrase: &[u8]) -> Result<Vec<u8>> {
    let payload = build_payload(vault)?;
    let json = zeroize::Zeroizing::new(serde_json::to_vec(&payload)?);
    let sealed = crypto::seal_with_passphrase(
        backup_passphrase,
        &json,
        BACKUP_AAD,
        BACKUP_MAGIC,
        &KdfParams::default(),
    )?;
    Ok(sealed)
}

/// Encrypt and write a `.cherrykey` file with mode `0600` atomically.
pub fn export_to_file(
    vault: &Vault,
    backup_passphrase: &[u8],
    output: &Path,
    overwrite: bool,
) -> Result<()> {
    // Fail before the KDF/encryption work when the destination is already occupied.
    if !overwrite {
        match std::fs::symlink_metadata(output) {
            Ok(_) => {
                return Err(VaultError::AlreadyExists(output.to_path_buf()).into());
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(VaultError::Io(error).into()),
        }
    }
    let sealed = export(vault, backup_passphrase)?;
    write_private_file(output, &sealed, overwrite)?;
    Ok(())
}

fn validate_import_kdf(params: &KdfParams) -> Result<()> {
    params.validate()?;
    if params.m_cost > MAX_IMPORT_M_COST_KIB
        || params.t_cost > MAX_IMPORT_T_COST
        || params.p_cost > MAX_IMPORT_P_COST
    {
        return Err(BackupError::Crypto(CryptoError::InvalidKdfParams));
    }
    Ok(())
}

/// Read a backup file with a hard size bound and validate its header prefix (magic,
/// version, exact declared length, and import KDF ceilings) before allocating the
/// ciphertext buffer or performing any key derivation.
fn read_backup_file(path: &Path) -> Result<Vec<u8>> {
    let mut file = File::open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(BackupError::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            "backup path is not a regular file",
        )));
    }
    let file_len = meta.len();
    if file_len < ENVELOPE_HEADER_LEN as u64 {
        return Err(BackupError::Crypto(CryptoError::Truncated));
    }
    if file_len > MAX_BACKUP_FILE_BYTES {
        return Err(BackupError::Crypto(CryptoError::TooLarge));
    }

    let mut header = [0u8; ENVELOPE_HEADER_LEN];
    read_exact_truncated(&mut file, &mut header)?;
    let (parsed_header, total_len) = crypto::parse_envelope_prefix(&header, BACKUP_MAGIC)?;
    if total_len as u64 != file_len {
        return Err(BackupError::Crypto(CryptoError::LengthMismatch));
    }
    validate_import_kdf(&parsed_header.params)?;

    let mut bytes = Vec::with_capacity(total_len);
    bytes.extend_from_slice(&header);
    bytes.resize(total_len, 0);
    read_exact_truncated(&mut file, &mut bytes[ENVELOPE_HEADER_LEN..])?;
    let mut extra = [0u8; 1];
    if file.read(&mut extra)? != 0 {
        return Err(BackupError::Crypto(CryptoError::LengthMismatch));
    }
    Ok(bytes)
}

fn read_exact_truncated(file: &mut File, buf: &mut [u8]) -> Result<()> {
    file.read_exact(buf).map_err(|error| {
        if error.kind() == io::ErrorKind::UnexpectedEof {
            BackupError::Crypto(CryptoError::Truncated)
        } else {
            BackupError::Io(error)
        }
    })
}

/// Decrypt and parse a `.cherrykey` file without touching any vault. Header fields,
/// exact declared length, and import KDF ceilings are validated before any ciphertext
/// allocation or key derivation.
pub fn decrypt_payload(bytes: &[u8], backup_passphrase: &[u8]) -> Result<BackupPayload> {
    let (header, total_len) = crypto::parse_envelope_prefix(bytes, BACKUP_MAGIC)?;
    if bytes.len() != total_len {
        return Err(BackupError::Crypto(CryptoError::LengthMismatch));
    }
    validate_import_kdf(&header.params)?;
    let key = crypto::derive_key(backup_passphrase, &header.salt, &header.params)?;
    let plaintext = crypto::open(
        &key[..],
        &header.nonce,
        &bytes[ENVELOPE_HEADER_LEN..],
        BACKUP_AAD,
    )?;
    let payload: BackupPayload = serde_json::from_slice(&plaintext)?;
    validate_payload(&payload)?;
    Ok(payload)
}

pub fn read_payload(path: &Path, backup_passphrase: &[u8]) -> Result<BackupPayload> {
    let bytes = read_backup_file(path)?;
    decrypt_payload(&bytes, backup_passphrase)
}

fn validate_payload(payload: &BackupPayload) -> Result<()> {
    if payload.format != BACKUP_FORMAT {
        return Err(BackupError::UnsupportedFormat(payload.format.clone()));
    }
    if payload.version != BACKUP_VERSION {
        return Err(BackupError::UnsupportedVersion(payload.version));
    }
    let mut names = BTreeSet::new();
    for collection in &payload.collections {
        if collection.name.is_empty() {
            return Err(BackupError::InvalidPayload(
                "collection name must not be empty".to_string(),
            ));
        }
        if sanitize_collection_name(&collection.name) != collection.name {
            return Err(BackupError::InvalidPayload(format!(
                "collection name '{}' is not a valid vault identifier",
                collection.name
            )));
        }
        if !names.insert(collection.name.clone()) {
            return Err(BackupError::InvalidPayload(format!(
                "duplicate collection '{}' in backup",
                collection.name
            )));
        }
    }
    for alias in payload.aliases.keys() {
        if alias.is_empty() {
            return Err(BackupError::InvalidPayload(
                "alias name must not be empty".to_string(),
            ));
        }
    }
    Ok(())
}

/// Mutate a state copy according to `policy`. Preview and commit both route through this
/// single function so their decisions and counts cannot drift.
fn apply_state(
    state: &mut crate::vault::VaultState,
    payload: BackupPayload,
    policy: ConflictPolicy,
) -> Result<ImportReport> {
    let mut report = ImportReport::default();
    for backup_collection in payload.collections {
        let name = backup_collection.name.clone();
        let existed = state.collections.contains_key(&name);
        if !existed {
            state.collections.insert(
                name.clone(),
                Collection {
                    name: name.clone(),
                    label: backup_collection.label.clone(),
                    locked: backup_collection.locked,
                    created: backup_collection.created,
                    modified: backup_collection.modified,
                    items: BTreeMap::new(),
                },
            );
            report.collections_created += 1;
        } else {
            report.collections_existing += 1;
            // Skip existing is explicitly non-destructive for collection metadata and
            // lock state; only new missing items may be added below.
            if matches!(policy, ConflictPolicy::Overwrite | ConflictPolicy::Replace) {
                if let Some(target) = state.collections.get_mut(&name) {
                    target.label = backup_collection.label.clone();
                    target.locked = backup_collection.locked;
                }
            }
        }

        if policy == ConflictPolicy::Replace {
            if let Some(target) = state.collections.get_mut(&name) {
                let removed = target.items.len();
                target.items.clear();
                if removed > 0 {
                    target.modified = now_secs();
                }
                report.items_replaced += removed;
                report.items_conflicted += removed;
            }
        }

        for backup_item in backup_collection.items {
            let existing = if policy == ConflictPolicy::Replace {
                None
            } else {
                state
                    .collections
                    .get(&name)
                    .and_then(|collection| {
                        collection.find_matching(&backup_item.label, &backup_item.attributes)
                    })
                    .map(str::to_string)
            };

            match (policy, existing) {
                (ConflictPolicy::SkipExisting, Some(_)) => {
                    report.items_skipped += 1;
                    report.items_conflicted += 1;
                }
                (ConflictPolicy::Overwrite, Some(id)) => {
                    let now = now_secs();
                    let updated = if let Some(item) = state.item_mut(&name, &id) {
                        item.secret = backup_item.secret;
                        item.content_type = if backup_item.content_type.is_empty() {
                            default_content_type()
                        } else {
                            backup_item.content_type
                        };
                        item.modified = now;
                        true
                    } else {
                        false
                    };
                    if updated {
                        if let Some(collection) = state.collections.get_mut(&name) {
                            collection.modified = now;
                        }
                        report.items_updated += 1;
                        report.items_conflicted += 1;
                    }
                }
                _ => {
                    state.insert_item_with_secret(
                        &name,
                        NewItem {
                            label: backup_item.label,
                            attributes: backup_item.attributes,
                            secret: backup_item.secret,
                            content_type: backup_item.content_type,
                            created: if backup_item.created == 0 {
                                now_secs()
                            } else {
                                backup_item.created
                            },
                            modified: if backup_item.modified == 0 {
                                now_secs()
                            } else {
                                backup_item.modified
                            },
                        },
                    )?;
                    report.items_inserted += 1;
                }
            }
        }
    }

    // Aliases are advisory: fill only missing aliases whose target exists. Existing
    // aliases are never rewritten, including under skip-existing.
    for (alias, target) in payload.aliases {
        if !state.aliases.contains_key(&alias) && state.collections.contains_key(&target) {
            state.aliases.insert(alias, target);
            report.aliases_added += 1;
        }
    }
    Ok(report)
}

fn plan_import(
    vault: &Vault,
    payload: BackupPayload,
    policy: ConflictPolicy,
) -> Result<(crate::vault::VaultState, ImportReport)> {
    validate_payload(&payload)?;
    let mut next = vault.state()?.clone();
    let report = apply_state(&mut next, payload, policy)?;
    Ok((next, report))
}

/// Validate and plan a payload against `vault` without mutating the vault or disk.
pub fn preview(
    vault: &Vault,
    payload: BackupPayload,
    policy: ConflictPolicy,
) -> Result<ImportReport> {
    let (_next, report) = plan_import(vault, payload, policy)?;
    Ok(report)
}

/// Preview a `.cherrykey` file against an unlocked read-only vault snapshot.
pub fn preview_into_vault(
    vault: &Vault,
    input: &Path,
    backup_passphrase: &[u8],
    policy: ConflictPolicy,
) -> Result<ImportReport> {
    let payload = read_payload(input, backup_passphrase)?;
    preview(vault, payload, policy)
}

/// Apply a decrypted backup to an unlocked vault and persist it once.
///
/// The mutation is prepared on a clone of the current state and committed only after the
/// atomic vault write succeeds, so a failed save leaves both memory and disk unchanged.
pub fn apply(
    vault: &mut Vault,
    payload: BackupPayload,
    policy: ConflictPolicy,
) -> Result<ImportReport> {
    let (next, report) = plan_import(vault, payload, policy)?;
    vault.commit_state(next)?;
    Ok(report)
}

/// Convenience: decrypt a `.cherrykey` and import it into an unlocked vault.
pub fn load_into_vault(
    vault: &mut Vault,
    input: &Path,
    backup_passphrase: &[u8],
    policy: ConflictPolicy,
) -> Result<ImportReport> {
    let payload = read_payload(input, backup_passphrase)?;
    apply(vault, payload, policy)
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}
