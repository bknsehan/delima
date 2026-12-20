//! Encrypted vault: collections, items, atomic persistence and recovery.
//!
//! Everything on disk is a single sealed envelope (see [`crate::crypto`]). The plaintext
//! state is JSON only in memory. Secrets are wrapped in [`SecretBytes`] and zeroized on
//! drop; derived keys are wrapped in `Zeroizing`.
//!
//! Persistence protocol for `vault.ckv`:
//! 1. write `vault.ckv.tmp` (created with mode `0600`, chmod before the first byte is written),
//! 2. `fsync` the temporary file,
//! 3. copy the current vault to `vault.ckv.bak` (rollback safeguard) and fsync it,
//! 4. `rename(vault.ckv.tmp, vault.ckv)` — atomic on POSIX,
//! 5. `fsync` the directory.
//!
//! If the main file has disappeared, opening falls back to `.bak`. A structurally damaged
//! main file (truncated, bad magic, length field mismatch — the shapes a crash leaves
//! behind) is quarantined as `vault.ckv.corrupt` and `.bak` is promoted. A structurally
//! valid envelope that fails AEAD authentication is still a hard error: that is a wrong
//! passphrase or tampered ciphertext, and `.bak` must not mask it.

use std::collections::BTreeMap;
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use rustix::fs::{FlockOperation, flock};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use thiserror::Error;
use zeroize::Zeroizing;

use crate::crypto::{
    self, CryptoError, EnvelopeHeader, KdfParams, NONCE_LEN, SALT_LEN, VAULT_MAGIC,
};

pub const VAULT_FILE: &str = "vault.ckv";
pub const DEFAULT_COLLECTION: &str = "login";
pub const DEFAULT_COLLECTION_LABEL: &str = "Login";
pub const DEFAULT_ALIAS: &str = "default";
pub const DEFAULT_CONTENT_TYPE: &str = "text/plain";
const VAULT_AAD: &[u8] = b"cherry-keyring/vault/v1";
const STATE_FORMAT: &str = "cherry-keyring-vault";
const STATE_VERSION: u32 = 1;

#[derive(Debug, Error)]
pub enum VaultError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("cryptographic error: {0}")]
    Crypto(#[from] CryptoError),
    #[error("vault payload is not valid JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("vault is not initialized in {0}")]
    NotInitialized(PathBuf),
    #[error("vault already exists in {0}")]
    AlreadyExists(PathBuf),
    #[error("vault is locked (no master key in memory)")]
    Locked,
    #[error("control socket is already in use: {0}")]
    SocketInUse(PathBuf),
    #[error("vault was re-encrypted externally; restart the process with the new passphrase")]
    ReEncryptedExternally,
    #[error("collection '{0}' does not exist")]
    CollectionNotFound(String),
    #[error("item '{0}' does not exist")]
    ItemNotFound(String),
    #[error("invalid item label/attributes")]
    InvalidItem,
    #[error(
        "refusing to use the default keyring directory {0}; pass --vault-dir <path> or set DELIMA_KEYRING_DIR (or --production for the default path)"
    )]
    DefaultDirRefused(String),
}

pub type Result<T, E = VaultError> = std::result::Result<T, E>;

/// Secret bytes with redacted `Debug`, base64 JSON encoding and zeroization on drop.
#[derive(Default)]
pub struct SecretBytes(Zeroizing<Vec<u8>>);

impl SecretBytes {
    pub fn new(bytes: Vec<u8>) -> Self {
        Self(Zeroizing::new(bytes))
    }

    pub fn expose(&self) -> &[u8] {
        &self.0
    }

    pub fn to_vec(&self) -> Vec<u8> {
        self.0.to_vec()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl Clone for SecretBytes {
    fn clone(&self) -> Self {
        Self(Zeroizing::new(self.0.to_vec()))
    }
}

impl std::fmt::Debug for SecretBytes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "SecretBytes(<{} bytes redacted>)", self.0.len())
    }
}

impl Serialize for SecretBytes {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(&BASE64.encode(&self.0[..]))
    }
}

impl<'de> Deserialize<'de> for SecretBytes {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let encoded = String::deserialize(deserializer)?;
        let bytes = BASE64
            .decode(encoded.as_bytes())
            .map_err(serde::de::Error::custom)?;
        Ok(Self::new(bytes))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Item {
    pub id: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub attributes: BTreeMap<String, String>,
    pub secret: SecretBytes,
    #[serde(default = "default_content_type")]
    pub content_type: String,
    pub created: u64,
    pub modified: u64,
}

impl Item {
    pub fn matches_attributes(&self, query: &BTreeMap<String, String>) -> bool {
        query
            .iter()
            .all(|(key, value)| self.attributes.get(key) == Some(value))
    }

    pub fn attributes_equal(&self, other: &BTreeMap<String, String>) -> bool {
        &self.attributes == other
    }
}

/// Input for [`VaultState::insert_item_with_secret`], allowing imports to preserve
/// timestamps without a seven-argument call.
pub struct NewItem {
    pub label: String,
    pub attributes: BTreeMap<String, String>,
    pub secret: SecretBytes,
    pub content_type: String,
    pub created: u64,
    pub modified: u64,
}

impl NewItem {
    pub fn new(
        label: &str,
        attributes: BTreeMap<String, String>,
        secret: SecretBytes,
        content_type: &str,
    ) -> Self {
        let now = now_secs();
        Self {
            label: label.to_string(),
            attributes,
            secret,
            content_type: content_type.to_string(),
            created: now,
            modified: now,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Collection {
    pub name: String,
    pub label: String,
    #[serde(default)]
    pub locked: bool,
    pub created: u64,
    pub modified: u64,
    #[serde(default)]
    pub items: BTreeMap<String, Item>,
}

impl Collection {
    fn new(name: String, label: String) -> Self {
        let now = now_secs();
        Self {
            name,
            label,
            locked: false,
            created: now,
            modified: now,
            items: BTreeMap::new(),
        }
    }

    pub fn find_matching(
        &self,
        label: &str,
        attributes: &BTreeMap<String, String>,
    ) -> Option<&str> {
        self.items
            .values()
            .find(|item| item.label == label && item.attributes_equal(attributes))
            .map(|item| item.id.as_str())
    }

    pub fn find_by_attributes(&self, attributes: &BTreeMap<String, String>) -> Option<&str> {
        self.items
            .values()
            .find(|item| item.attributes_equal(attributes))
            .map(|item| item.id.as_str())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ItemRef {
    pub collection: String,
    pub item_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VaultState {
    #[serde(default = "state_format")]
    pub format: String,
    #[serde(default = "state_version")]
    pub version: u32,
    pub collections: BTreeMap<String, Collection>,
    #[serde(default)]
    pub aliases: BTreeMap<String, String>,
}

fn state_format() -> String {
    STATE_FORMAT.to_string()
}

fn state_version() -> u32 {
    STATE_VERSION
}

fn default_content_type() -> String {
    DEFAULT_CONTENT_TYPE.to_string()
}

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Produce a D-Bus-object-path-safe / CLI-safe collection identifier.
pub fn sanitize_collection_name(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(64));
    for ch in raw.chars().take(64) {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push('_');
        }
    }
    let trimmed = out.trim_matches('_');
    if trimmed.is_empty() {
        "collection".to_string()
    } else {
        trimmed.to_string()
    }
}

fn generate_id() -> Result<String> {
    let bytes: [u8; 16] = crypto::random_bytes()?;
    let mut out = String::with_capacity(32);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    Ok(out)
}

impl VaultState {
    pub fn new() -> Self {
        let mut collections = BTreeMap::new();
        let login = Collection::new(
            DEFAULT_COLLECTION.to_string(),
            DEFAULT_COLLECTION_LABEL.to_string(),
        );
        collections.insert(login.name.clone(), login);
        let mut aliases = BTreeMap::new();
        aliases.insert(DEFAULT_ALIAS.to_string(), DEFAULT_COLLECTION.to_string());
        Self {
            format: STATE_FORMAT.to_string(),
            version: STATE_VERSION,
            collections,
            aliases,
        }
    }

    /// Repair invariants after loading older or hand-edited state.
    pub fn normalize(&mut self) {
        self.format = STATE_FORMAT.to_string();
        self.version = STATE_VERSION;
        self.collections
            .entry(DEFAULT_COLLECTION.to_string())
            .or_insert_with(|| {
                Collection::new(
                    DEFAULT_COLLECTION.to_string(),
                    DEFAULT_COLLECTION_LABEL.to_string(),
                )
            });
        self.aliases
            .entry(DEFAULT_ALIAS.to_string())
            .or_insert_with(|| DEFAULT_COLLECTION.to_string());
        self.aliases
            .retain(|_, target| self.collections.contains_key(target));
    }

    /// Resolve a literal collection name or an alias (`default` → `login`).
    pub fn resolve_name(&self, name_or_alias: &str) -> Option<String> {
        if self.collections.contains_key(name_or_alias) {
            return Some(name_or_alias.to_string());
        }
        self.aliases
            .get(name_or_alias)
            .filter(|target| self.collections.contains_key(*target))
            .cloned()
    }

    pub fn collection(&self, name: &str) -> Option<&Collection> {
        self.collections.get(name)
    }

    pub fn collection_mut(&mut self, name: &str) -> Result<&mut Collection> {
        self.collections
            .get_mut(name)
            .ok_or_else(|| VaultError::CollectionNotFound(name.to_string()))
    }

    /// Create a collection if missing. Returns the sanitized identifier.
    pub fn ensure_collection(&mut self, raw_name: &str, label: Option<&str>) -> String {
        let name = self
            .resolve_name(raw_name)
            .unwrap_or_else(|| sanitize_collection_name(raw_name));
        if !self.collections.contains_key(&name) {
            let mut collection =
                Collection::new(name.clone(), label.unwrap_or(raw_name).to_string());
            collection.label = label.unwrap_or(raw_name).to_string();
            self.collections.insert(name.clone(), collection);
        }
        name
    }

    pub fn create_collection(&mut self, raw_name: &str, label: &str) -> Result<String> {
        let base = sanitize_collection_name(raw_name);
        let mut name = base.clone();
        let mut counter = 2u32;
        while self.collections.contains_key(&name) {
            name = format!("{base}_{counter}");
            counter += 1;
        }
        self.collections.insert(
            name.clone(),
            Collection::new(name.clone(), label.to_string()),
        );
        Ok(name)
    }

    pub fn delete_collection(&mut self, name: &str) -> bool {
        let removed = self.collections.remove(name).is_some();
        if removed {
            self.aliases.retain(|_, target| target != name);
        }
        removed
    }

    /// Insert an item, returning its generated id.
    pub fn insert_item(
        &mut self,
        collection: &str,
        label: &str,
        attributes: BTreeMap<String, String>,
        secret: Vec<u8>,
        content_type: &str,
    ) -> Result<String> {
        self.insert_item_with_secret(
            collection,
            NewItem::new(label, attributes, SecretBytes::new(secret), content_type),
        )
    }

    /// Insert an item from already-wrapped secret bytes, preserving imported timestamps.
    pub fn insert_item_with_secret(
        &mut self,
        collection: &str,
        new_item: NewItem,
    ) -> Result<String> {
        let now = now_secs();
        let id = generate_id()?;
        let item = Item {
            id: id.clone(),
            label: new_item.label,
            attributes: new_item.attributes,
            secret: new_item.secret,
            content_type: if new_item.content_type.is_empty() {
                default_content_type()
            } else {
                new_item.content_type
            },
            created: new_item.created,
            modified: new_item.modified,
        };
        let collection = self.collection_mut(collection)?;
        collection.items.insert(id.clone(), item);
        collection.modified = now;
        Ok(id)
    }

    /// Replace the item whose attributes match exactly (`CreateItem(replace=true)`).
    /// Returns `(id, was_updated)`.
    pub fn upsert_item(
        &mut self,
        collection_name: &str,
        label: &str,
        attributes: BTreeMap<String, String>,
        secret: Vec<u8>,
        content_type: &str,
    ) -> Result<(String, bool)> {
        let now = now_secs();
        let existing = self
            .collection(collection_name)
            .ok_or_else(|| VaultError::CollectionNotFound(collection_name.to_string()))?
            .find_by_attributes(&attributes)
            .map(str::to_string);
        let Some(id) = existing else {
            let id = self.insert_item(collection_name, label, attributes, secret, content_type)?;
            return Ok((id, false));
        };
        let collection = self.collection_mut(collection_name)?;
        let item = collection
            .items
            .get_mut(&id)
            .ok_or_else(|| VaultError::ItemNotFound(id.clone()))?;
        item.label = label.to_string();
        item.attributes = attributes;
        item.secret = SecretBytes::new(secret);
        item.content_type = if content_type.is_empty() {
            default_content_type()
        } else {
            content_type.to_string()
        };
        item.modified = now;
        collection.modified = now;
        Ok((id, true))
    }

    pub fn delete_item(&mut self, collection: &str, item_id: &str) -> bool {
        let now = now_secs();
        if let Some(collection) = self.collections.get_mut(collection) {
            if collection.items.remove(item_id).is_some() {
                collection.modified = now;
                return true;
            }
        }
        false
    }

    /// Delete every item matching an exact attribute subset. Returns the deleted count.
    pub fn delete_matching(
        &mut self,
        only_collection: Option<&str>,
        query: &BTreeMap<String, String>,
    ) -> usize {
        let now = now_secs();
        let mut deleted = 0;
        for (name, collection) in self.collections.iter_mut() {
            if let Some(only) = only_collection {
                if only != name {
                    continue;
                }
            }
            let ids: Vec<String> = collection
                .items
                .values()
                .filter(|item| item.matches_attributes(query))
                .map(|item| item.id.clone())
                .collect();
            for id in ids {
                collection.items.remove(&id);
                deleted += 1;
            }
            if deleted > 0 {
                collection.modified = now;
            }
        }
        deleted
    }

    /// Exact attribute-subset search. Returns `(unlocked, locked)` item references.
    pub fn search(
        &self,
        query: &BTreeMap<String, String>,
        only_collection: Option<&str>,
    ) -> (Vec<ItemRef>, Vec<ItemRef>) {
        let mut unlocked = Vec::new();
        let mut locked = Vec::new();
        for (name, collection) in &self.collections {
            if let Some(only) = only_collection {
                if only != name {
                    continue;
                }
            }
            for item in collection.items.values() {
                if item.matches_attributes(query) {
                    let item_ref = ItemRef {
                        collection: name.clone(),
                        item_id: item.id.clone(),
                    };
                    if collection.locked {
                        locked.push(item_ref);
                    } else {
                        unlocked.push(item_ref);
                    }
                }
            }
        }
        (unlocked, locked)
    }

    pub fn item(&self, collection: &str, item_id: &str) -> Option<&Item> {
        self.collections
            .get(collection)
            .and_then(|c| c.items.get(item_id))
    }

    pub fn item_mut(&mut self, collection: &str, item_id: &str) -> Option<&mut Item> {
        self.collections
            .get_mut(collection)
            .and_then(|c| c.items.get_mut(item_id))
    }

    pub fn set_collection_locked(&mut self, name: &str, locked: bool) -> bool {
        let now = now_secs();
        if let Some(collection) = self.collections.get_mut(name) {
            collection.locked = locked;
            collection.modified = now;
            true
        } else {
            false
        }
    }

    pub fn item_refs(&self, collection: &str) -> Vec<ItemRef> {
        self.collections
            .get(collection)
            .map(|collection| {
                collection
                    .items
                    .values()
                    .map(|item| ItemRef {
                        collection: collection.name.clone(),
                        item_id: item.id.clone(),
                    })
                    .collect()
            })
            .unwrap_or_default()
    }
}

impl Default for VaultState {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug)]
pub struct VaultStatus {
    pub path: PathBuf,
    pub exists: bool,
    pub size: u64,
    pub modified: Option<u64>,
    pub header: Option<EnvelopeHeader>,
}

/// Exclusive advisory writer lock on the vault directory itself.
///
/// `flock` on the directory inode serializes daemon and CLI read-modify-write cycles
/// without creating a lock-file artifact inside the vault directory. The lock is released
/// when this guard drops (or on process death), so interrupted writers cannot wedge it.
pub struct VaultLock {
    _dir: File,
}

impl VaultLock {
    /// Lock an existing vault directory. Fails if the directory does not exist.
    pub fn acquire_existing(dir: &Path) -> Result<Self> {
        let file = File::open(dir)?;
        flock(&file, FlockOperation::LockExclusive).map_err(std::io::Error::from)?;
        Ok(Self { _dir: file })
    }

    /// Create the owner-private directory if needed, then take the exclusive lock.
    pub fn acquire_create(dir: &Path) -> Result<Self> {
        ensure_private_dir(dir)?;
        Self::acquire_existing(dir)
    }
}

/// Create the vault directory and enforce owner-only permissions.
pub fn ensure_private_dir(dir: &Path) -> Result<()> {
    fs::create_dir_all(dir)?;
    let mode = fs::metadata(dir)?.permissions().mode() & 0o777;
    if mode != 0o700 {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// The on-disk vault directory plus its in-memory unlocked state.
pub struct Vault {
    dir: PathBuf,
    path: PathBuf,
    salt: [u8; SALT_LEN],
    params: KdfParams,
    key: Option<Zeroizing<[u8; crypto::KEY_LEN]>>,
    state: Option<VaultState>,
}

impl Vault {
    pub fn vault_path(dir: &Path) -> PathBuf {
        dir.join(VAULT_FILE)
    }

    pub fn is_initialized(dir: &Path) -> bool {
        Self::vault_path(dir).exists() || backup_path(&Self::vault_path(dir)).exists()
    }

    /// Create a brand-new vault with default KDF parameters.
    pub fn create(dir: &Path, passphrase: &[u8]) -> Result<Self> {
        Self::create_with_params(dir, passphrase, KdfParams::default())
    }

    pub fn create_with_params(dir: &Path, passphrase: &[u8], params: KdfParams) -> Result<Self> {
        ensure_private_dir(dir)?;
        let path = Self::vault_path(dir);
        if path.exists() || backup_path(&path).exists() {
            return Err(VaultError::AlreadyExists(dir.to_path_buf()));
        }
        let salt: [u8; SALT_LEN] = crypto::random_bytes()?;
        let key = crypto::derive_key(passphrase, &salt, &params)?;
        let state = VaultState::new();
        let mut vault = Self {
            dir: dir.to_path_buf(),
            path,
            salt,
            params,
            key: Some(key),
            state: Some(state),
        };
        vault.save()?;
        Ok(vault)
    }

    /// Open and unlock an existing vault.
    pub fn open(dir: &Path, passphrase: &[u8]) -> Result<Self> {
        let path = Self::vault_path(dir);
        let (bytes, recovered) = read_with_backup(&path)?;
        let parsed = crypto::parse_envelope(&bytes, VAULT_MAGIC)?;
        let key = crypto::derive_key(passphrase, &parsed.header.salt, &parsed.header.params)?;
        let plaintext = crypto::open(
            &key[..],
            &parsed.header.nonce,
            &parsed.ciphertext,
            VAULT_AAD,
        )?;
        let mut state: VaultState = serde_json::from_slice(&plaintext)?;
        state.normalize();
        let mut vault = Self {
            dir: dir.to_path_buf(),
            path,
            salt: parsed.header.salt,
            params: parsed.header.params,
            key: Some(key),
            state: Some(state),
        };
        if recovered {
            // `.bak` was the only survivor: promote it back to the main file atomically.
            vault.save()?;
        } else {
            let _ = fs::remove_file(tmp_path(&vault.path));
        }
        Ok(vault)
    }

    /// Open an existing vault for read-only inspection (preview). This never cleans up a
    /// leftover `.tmp`, promotes `.bak`, quarantines damage, or writes anything.
    pub fn open_readonly(dir: &Path, passphrase: &[u8]) -> Result<Self> {
        let path = Self::vault_path(dir);
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let bak = backup_path(&path);
                if bak.exists() {
                    fs::read(&bak)?
                } else {
                    return Err(VaultError::NotInitialized(dir.to_path_buf()));
                }
            }
            Err(error) => return Err(error.into()),
        };
        let parsed = crypto::parse_envelope(&bytes, VAULT_MAGIC)?;
        let key = crypto::derive_key(passphrase, &parsed.header.salt, &parsed.header.params)?;
        let plaintext = crypto::open(
            &key[..],
            &parsed.header.nonce,
            &parsed.ciphertext,
            VAULT_AAD,
        )?;
        let mut state: VaultState = serde_json::from_slice(&plaintext)?;
        state.normalize();
        Ok(Self {
            dir: dir.to_path_buf(),
            path,
            salt: parsed.header.salt,
            params: parsed.header.params,
            key: Some(key),
            state: Some(state),
        })
    }

    /// A handle for a directory that has no vault yet. Used by `--start-locked` daemons
    /// that wait for PAM to create the vault on first login.
    pub fn uninitialized(dir: &Path) -> Self {
        Self {
            dir: dir.to_path_buf(),
            path: Self::vault_path(dir),
            salt: [0u8; SALT_LEN],
            params: KdfParams::default(),
            key: None,
            state: None,
        }
    }

    /// Open the vault's metadata without a passphrase: no key, no plaintext state.
    ///
    /// This is how `delima-keyringd --start-locked` serves a session that PAM will unlock
    /// later through the control socket.
    pub fn open_locked(dir: &Path) -> Result<Self> {
        let path = Self::vault_path(dir);
        let (bytes, _) = read_with_backup(&path)?;
        let header = crypto::parse_envelope_header(&bytes, VAULT_MAGIC)?;
        Ok(Self {
            dir: dir.to_path_buf(),
            path,
            salt: header.salt,
            params: header.params,
            key: None,
            state: None,
        })
    }

    /// Check a passphrase against the on-disk envelope without mutating any state.
    ///
    /// `Ok(false)` means "authenticated decryption failed" (wrong passphrase); structural
    /// or I/O problems are returned as errors.
    pub fn verify_passphrase(dir: &Path, passphrase: &[u8]) -> Result<bool> {
        let (bytes, _) = read_with_backup(&Self::vault_path(dir))?;
        match crypto::open_with_passphrase(passphrase, &bytes, VAULT_AAD, VAULT_MAGIC) {
            Ok(_) => Ok(true),
            Err(CryptoError::Decrypt) => Ok(false),
            Err(error) => Err(VaultError::Crypto(error)),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn kdf_params(&self) -> KdfParams {
        self.params
    }

    pub fn is_unlocked(&self) -> bool {
        self.state.is_some() && self.key.is_some()
    }

    pub fn state(&self) -> Result<&VaultState> {
        self.state.as_ref().ok_or(VaultError::Locked)
    }

    pub fn state_mut(&mut self) -> Result<&mut VaultState> {
        self.state.as_mut().ok_or(VaultError::Locked)
    }

    /// Drop the in-memory master key and plaintext state. Persist first if needed.
    pub fn lock(&mut self) {
        self.state = None;
        self.key = None;
    }

    /// Unlock a previously locked vault using its passphrase.
    pub fn unlock(&mut self, passphrase: &[u8]) -> Result<()> {
        if self.state.is_some() {
            return Ok(());
        }
        let (bytes, recovered) = read_with_backup(&self.path)?;
        let parsed = crypto::parse_envelope(&bytes, VAULT_MAGIC)?;
        let key = crypto::derive_key(passphrase, &parsed.header.salt, &parsed.header.params)?;
        let plaintext = crypto::open(
            &key[..],
            &parsed.header.nonce,
            &parsed.ciphertext,
            VAULT_AAD,
        )?;
        let mut state: VaultState = serde_json::from_slice(&plaintext)?;
        state.normalize();
        self.salt = parsed.header.salt;
        self.params = parsed.header.params;
        self.key = Some(key);
        self.state = Some(state);
        if recovered {
            self.save()?;
        }
        Ok(())
    }

    fn encrypt_and_write(&self, state: &VaultState) -> Result<()> {
        let key = self.key.as_ref().ok_or(VaultError::Locked)?;
        let nonce: [u8; NONCE_LEN] = crypto::random_bytes()?;
        let json = Zeroizing::new(serde_json::to_vec(state)?);
        let ciphertext = crypto::seal(&key[..], &nonce, &json, VAULT_AAD)?;
        let bytes =
            crypto::build_envelope(VAULT_MAGIC, &self.params, &self.salt, &nonce, &ciphertext)?;
        atomic_write(&self.path, &bytes, true)?;
        Ok(())
    }

    /// Encrypt and persist the current state atomically.
    pub fn save(&mut self) -> Result<()> {
        let state = self.state.as_ref().ok_or(VaultError::Locked)?;
        self.encrypt_and_write(state)
    }

    /// Persist a prepared replacement state atomically, swapping it into memory only after
    /// the on-disk write succeeds. A failed save leaves both disk and memory unchanged.
    pub fn commit_state(&mut self, state: VaultState) -> Result<()> {
        self.encrypt_and_write(&state)?;
        self.state = Some(state);
        Ok(())
    }

    /// Re-read the vault from disk when another process (e.g. the CLI) modified it.
    /// The master key is reused; an external `change-password` is reported rather than
    /// guessed at.
    pub fn reload(&mut self) -> Result<()> {
        if self.state.is_none() {
            return Ok(());
        }
        let (bytes, recovered) = read_with_backup(&self.path).map_err(|e| match e {
            VaultError::NotInitialized(_) => VaultError::NotInitialized(self.dir.clone()),
            other => other,
        })?;
        let parsed = crypto::parse_envelope(&bytes, VAULT_MAGIC)?;
        if parsed.header.salt != self.salt || parsed.header.params != self.params {
            return Err(VaultError::ReEncryptedExternally);
        }
        let key = self.key.as_ref().ok_or(VaultError::Locked)?;
        let plaintext = crypto::open(
            &key[..],
            &parsed.header.nonce,
            &parsed.ciphertext,
            VAULT_AAD,
        )?;
        let mut state: VaultState = serde_json::from_slice(&plaintext)?;
        state.normalize();
        self.state = Some(state);
        if recovered {
            self.save()?;
        }
        Ok(())
    }

    /// Re-encrypt the vault under a new master passphrase.
    pub fn change_passphrase(&mut self, new_passphrase: &[u8]) -> Result<()> {
        if self.state.is_none() {
            return Err(VaultError::Locked);
        }
        let salt: [u8; SALT_LEN] = crypto::random_bytes()?;
        let key = crypto::derive_key(new_passphrase, &salt, &self.params)?;
        self.salt = salt;
        self.key = Some(key);
        self.save()
    }

    /// Read header metadata without a passphrase.
    pub fn status(dir: &Path) -> Result<VaultStatus> {
        let path = Self::vault_path(dir);
        let read_path = if path.exists() {
            Some(path.clone())
        } else {
            let bak = backup_path(&path);
            if bak.exists() { Some(bak) } else { None }
        };
        let Some(read_path) = read_path else {
            return Ok(VaultStatus {
                path,
                exists: false,
                size: 0,
                modified: None,
                header: None,
            });
        };
        let bytes = fs::read(&read_path)?;
        let header = crypto::parse_envelope_header(&bytes, VAULT_MAGIC)?;
        let meta = fs::metadata(&read_path)?;
        Ok(VaultStatus {
            path,
            exists: true,
            size: meta.len(),
            modified: meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs()),
            header: Some(header),
        })
    }
}

/// Subdirectory under the XDG data home used by DELIMA's keyring.
pub const VAULT_DIR_NAME: &str = "delima-keyring";
/// Legacy prototype directory name, read once and migrated on first production start.
pub const LEGACY_VAULT_DIR_NAME: &str = "cherry-keyring";

fn data_home_dir() -> Option<PathBuf> {
    if let Some(xdg) = env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(xdg));
    }
    env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share"))
}

/// Default production vault path: `$XDG_DATA_HOME/delima-keyring/vault`.
pub fn default_vault_dir() -> Option<PathBuf> {
    data_home_dir().map(|home| home.join(VAULT_DIR_NAME).join("vault"))
}

/// Legacy prototype vault path: `$XDG_DATA_HOME/cherry-keyring/vault`.
pub fn legacy_vault_dir() -> Option<PathBuf> {
    data_home_dir().map(|home| home.join(LEGACY_VAULT_DIR_NAME).join("vault"))
}

/// Old gnome-keyring directory protected by the R&D isolation lock.
fn gnome_keyring_dir() -> Option<PathBuf> {
    data_home_dir().map(|home| home.join("keyrings"))
}

fn normalized(path: &Path) -> PathBuf {
    fs::canonicalize(path)
        .unwrap_or_else(|_| std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf()))
}

fn overlaps(a: &Path, b: &Path) -> bool {
    let a = normalized(a);
    let b = normalized(b);
    a == b || a.starts_with(&b) || b.starts_with(&a)
}

/// Resolve an explicit isolated vault directory. Tests and the CLI keep the R&D safety
/// lock: the default vault path, the legacy path, and `$XDG_DATA_HOME/keyrings` are
/// refused unless `allow_default` is set.
pub fn resolve_vault_dir(explicit: Option<&Path>, allow_default: bool) -> Result<PathBuf> {
    resolve_vault_dir_with_mode(explicit, allow_default, false)
}

/// Resolve the vault directory with an explicit production mode.
///
/// In production mode an omitted path resolves to `$XDG_DATA_HOME/delima-keyring/vault`
/// and an older `$XDG_DATA_HOME/cherry-keyring/vault` is migrated to it on first start.
/// Without production mode the isolated-directory policy stays in force.
pub fn resolve_vault_dir_with_mode(
    explicit: Option<&Path>,
    allow_default: bool,
    production: bool,
) -> Result<PathBuf> {
    if production {
        if let Some(dir) = explicit {
            return Ok(dir.to_path_buf());
        }
        return default_or_migrated_vault_dir();
    }
    let Some(dir) = explicit else {
        let default = default_vault_dir()
            .or_else(legacy_vault_dir)
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "~/.local/share/delima-keyring/vault".to_string());
        return Err(VaultError::DefaultDirRefused(default));
    };
    if !allow_default {
        for protected in [
            default_vault_dir(),
            legacy_vault_dir(),
            gnome_keyring_dir(),
        ]
        .into_iter()
        .flatten()
        {
            if overlaps(dir, &protected) {
                return Err(VaultError::DefaultDirRefused(protected.display().to_string()));
            }
        }
    }
    Ok(dir.to_path_buf())
}

fn default_or_migrated_vault_dir() -> Result<PathBuf> {
    let default = default_vault_dir().ok_or_else(|| {
        VaultError::DefaultDirRefused("~/.local/share/delima-keyring/vault".to_string())
    })?;
    if !default.exists() {
        if let Some(legacy) = legacy_vault_dir() {
            if legacy.exists() {
                if let Some(parent) = default.parent() {
                    ensure_private_dir(parent)?;
                }
                fs::rename(&legacy, &default)?;
            }
        }
    }
    Ok(default)
}

fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

fn parent_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

fn tmp_path(path: &Path) -> PathBuf {
    sibling(path, ".tmp")
}

fn backup_path(path: &Path) -> PathBuf {
    sibling(path, ".bak")
}

/// Path of a quarantined structurally-damaged main file.
fn quarantine_path(path: &Path) -> PathBuf {
    sibling(path, ".corrupt")
}

fn read_with_backup(path: &Path) -> Result<(Vec<u8>, bool)> {
    if path.exists() {
        let bytes = fs::read(path)?;
        if crypto::parse_envelope(&bytes, VAULT_MAGIC).is_ok() {
            return Ok((bytes, false));
        }
        // Structural damage only (truncated / bad magic / length mismatch): quarantine it
        // and fall back to the rollback copy. An authenticated-but-undecryptable envelope
        // is *not* structural and is handled by the caller.
        let bak = backup_path(path);
        if bak.exists() {
            let backup = fs::read(&bak)?;
            if crypto::parse_envelope(&backup, VAULT_MAGIC).is_ok() {
                let _ = fs::remove_file(quarantine_path(path));
                fs::rename(path, quarantine_path(path))?;
                return Ok((backup, true));
            }
        }
        return Ok((bytes, false));
    }
    let bak = backup_path(path);
    if bak.exists() {
        return Ok((fs::read(&bak)?, true));
    }
    Err(VaultError::NotInitialized(
        path.parent().unwrap_or(Path::new(".")).to_path_buf(),
    ))
}

/// Write bytes to a sibling temp file with `0600` set at creation, fsync, optionally save
/// a rollback copy, then rename into place and fsync the directory.
pub fn atomic_write(path: &Path, bytes: &[u8], keep_backup: bool) -> std::io::Result<()> {
    let parent = parent_dir(path);
    let tmp = tmp_path(path);
    let result = (|| -> std::io::Result<()> {
        let mut options = OpenOptions::new();
        options.write(true).create(true).truncate(true).mode(0o600);
        let mut file = options.open(&tmp)?;
        // `mode` only applies at creation and is masked by umask; enforce 0600 before any
        // secret-bearing ciphertext is written.
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);

        if keep_backup && path.exists() {
            let bak = backup_path(path);
            fs::copy(path, &bak)?;
            fs::set_permissions(&bak, fs::Permissions::from_mode(0o600))?;
            File::open(&bak)?.sync_all()?;
        }

        fs::rename(&tmp, path)?;
        // Fsync the directory so the rename is durable.
        File::open(parent)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// Name for a fresh temporary sibling, unique per writer so concurrent exports cannot
/// clobber each other's staging file.
fn unique_tmp_path(path: &Path) -> Result<PathBuf> {
    let bytes: [u8; 8] = crypto::random_bytes()?;
    let mut suffix = String::from(".tmp.");
    for byte in bytes {
        suffix.push_str(&format!("{byte:02x}"));
    }
    Ok(sibling(path, &suffix))
}

/// Write a standalone private file (used by `.cherrykey` export), atomically and `0600`.
///
/// With `overwrite == false` the destination is claimed atomically with `hard_link`, so a
/// racing writer can never replace an existing file after an existence check.
pub fn write_private_file(path: &Path, bytes: &[u8], overwrite: bool) -> Result<()> {
    let destination_exists = match fs::symlink_metadata(path) {
        Ok(_) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(VaultError::Io(error)),
    };
    if destination_exists && !overwrite {
        return Err(VaultError::AlreadyExists(path.to_path_buf()));
    }

    let mut created = None;
    for _ in 0..8 {
        let candidate = unique_tmp_path(path)?;
        let mut options = OpenOptions::new();
        options.write(true).create_new(true).mode(0o600);
        match options.open(&candidate) {
            Ok(mut file) => {
                let written = (|| -> std::io::Result<()> {
                    file.set_permissions(fs::Permissions::from_mode(0o600))?;
                    file.write_all(bytes)?;
                    file.sync_all()?;
                    Ok(())
                })();
                drop(file);
                if let Err(error) = written {
                    let _ = fs::remove_file(&candidate);
                    return Err(VaultError::Io(error));
                }
                created = Some(candidate);
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(VaultError::Io(error)),
        }
    }
    let tmp = created.ok_or_else(|| {
        VaultError::Io(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "could not allocate a unique temporary file name",
        ))
    })?;

    let parent = parent_dir(path);
    let result = (|| -> Result<()> {
        if overwrite {
            if let Err(error) = fs::rename(&tmp, path) {
                let _ = fs::remove_file(&tmp);
                return Err(VaultError::Io(error));
            }
        } else {
            match fs::hard_link(&tmp, path) {
                Ok(()) => {
                    let _ = fs::remove_file(&tmp);
                }
                Err(error) => {
                    let _ = fs::remove_file(&tmp);
                    if error.kind() == std::io::ErrorKind::AlreadyExists {
                        return Err(VaultError::AlreadyExists(path.to_path_buf()));
                    }
                    return Err(VaultError::Io(error));
                }
            }
        }
        // Fsync the directory so the link/rename is durable.
        File::open(parent)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// Read a file into memory, used for `.cherrykey` load.
pub fn read_private_file(path: &Path) -> Result<Vec<u8>> {
    Ok(fs::read(path)?)
}
