//! Minimal but real `org.freedesktop.secrets` daemon over zbus.
//!
//! The daemon opens one encrypted vault at startup (passphrase from fd, env, file or
//! stdin) and exports the standard Service / Collection / Item / Session / Prompt
//! interfaces. It deliberately does not implement the ObjectManager interface: libsecret
//! and Chromium use `Service.Collections`, `ReadAlias`, `SearchItems` and the per-object
//! properties instead.
//!
//! Session encryption supports both `plain` and
//! `dh-ietf1024-sha256-aes128-cbc-pkcs7`; see [`crate::dh`] for the exact derivation.
//! External CLI writes are noticed because the vault is reloaded from disk at the start of
//! every method (the master key stays in memory).

use std::collections::{BTreeMap, HashMap};
use std::io::Write as _;
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use serde::{Deserialize, Serialize};
use zbus::fdo;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{OwnedFd as ZOwnedFd, OwnedObjectPath, OwnedValue, Type, Value};
use zbus::{Connection, ObjectServer};
use zeroize::Zeroizing;

use crate::dh::{
    AES_KEY_LEN, DH_ALGORITHM, DhKeyPair, PLAIN_ALGORITHM, decrypt_secret, encrypt_secret,
};
use crate::prompt::{PromptAction, PromptError, PromptHook, PromptRequest, PromptResult};
use crate::vault::{ItemRef, Vault, VaultError, VaultLock};

pub const SERVICE_PATH: &str = "/org/freedesktop/secrets";
pub const SERVICE_IFACE: &str = "org.freedesktop.Secret.Service";
pub const COLLECTION_IFACE: &str = "org.freedesktop.Secret.Collection";
pub const ITEM_IFACE: &str = "org.freedesktop.Secret.Item";
pub const SESSION_IFACE: &str = "org.freedesktop.Secret.Session";
pub const PROMPT_IFACE: &str = "org.freedesktop.Secret.Prompt";
pub const PROMPT_PATH: &str = "/org/freedesktop/secrets/prompt/0";

/// The `(oayays)` Secret struct exactly as the spec defines it.
#[derive(Debug, Serialize, Deserialize, Type)]
pub struct DBusSecret {
    pub session: OwnedObjectPath,
    pub parameters: Vec<u8>,
    pub value: Vec<u8>,
    pub content_type: String,
}

#[derive(Clone)]
enum SessionCipher {
    Plain,
    Dh(Zeroizing<[u8; AES_KEY_LEN]>),
}

pub struct DaemonState {
    vault: Vault,
    sessions: HashMap<String, SessionCipher>,
    next_session: u64,
    /// Create the `login` vault on first successful unlock, instead of failing.
    init_on_first_unlock: bool,
    prompt: Arc<PromptBackend>,
}

impl DaemonState {
    fn refresh(&mut self) -> fdo::Result<()> {
        self.vault.reload().map_err(fdo_err)
    }

    fn refresh_quiet(&mut self) {
        let _ = self.vault.reload();
    }

    fn is_unlocked(&self) -> bool {
        self.vault.is_unlocked()
    }

    fn prompt_backend(&self) -> Arc<PromptBackend> {
        self.prompt.clone()
    }

    /// Run an operation against the vault while holding the daemon lock.
    pub fn with_vault<T>(
        &mut self,
        f: impl FnOnce(&mut Vault) -> Result<T, VaultError>,
    ) -> Result<T, VaultError> {
        f(&mut self.vault)
    }

    pub fn vault_is_unlocked(&self) -> bool {
        self.vault.is_unlocked()
    }

    /// Swap in a freshly created or newly opened vault.
    pub fn replace_vault(&mut self, vault: Vault) {
        self.vault = vault;
    }

    /// Unlock a locked daemon vault, dropping stale per-session keys.
    pub fn unlock_vault(&mut self, passphrase: &[u8]) -> Result<(), VaultError> {
        self.vault.unlock(passphrase)?;
        self.sessions.clear();
        Ok(())
    }

    /// Reload from disk; a locked vault has nothing to reload.
    pub fn refresh_vault(&mut self) {
        if self.vault.is_unlocked() {
            let _ = self.vault.reload();
        }
    }

    /// `(unlocked, collections, locked_collections)`; a locked daemon reports zeros.
    pub fn collection_stats(&mut self) -> Result<(bool, usize, usize), VaultError> {
        if !self.vault.is_unlocked() {
            return Ok((false, 0, 0));
        }
        let state = self.vault.state()?;
        Ok((
            true,
            state.collections.len(),
            state.collections.values().filter(|c| c.locked).count(),
        ))
    }
}

/// Interactive prompt plumbing shared by every interface.
///
/// The hook itself lives behind an `Arc` so a single `--prompt-cmd` (or test callback)
/// serves all prompt objects. `in_flight` guards against two concurrent prompts for the
/// same collection, which would otherwise interleave dialog windows.
#[derive(Clone)]
pub struct PromptBackend {
    hook: Option<Arc<dyn PromptHook>>,
    in_flight: Arc<Mutex<Option<String>>>,
    next_id: Arc<AtomicU64>,
}

impl PromptBackend {
    pub fn disabled() -> Self {
        Self {
            hook: None,
            in_flight: Arc::new(Mutex::new(None)),
            next_id: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn new(hook: Arc<dyn PromptHook>) -> Self {
        Self {
            hook: Some(hook),
            in_flight: Arc::new(Mutex::new(None)),
            next_id: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.hook.is_some()
    }

    fn allocate(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Run the hook for `collection`, serialized against other prompts for the same one.
    fn run(
        &self,
        id: u64,
        action: PromptAction,
        label: &str,
        collection: &str,
    ) -> Option<PromptResult> {
        let hook = self.hook.as_ref()?;
        {
            let mut guard = self.in_flight.lock().ok()?;
            if guard.as_deref() == Some(collection) {
                return Some(Err(PromptError::Failed(
                    "a prompt for this collection is already open".to_string(),
                )));
            }
            *guard = Some(collection.to_string());
        }
        let request = PromptRequest {
            id,
            action,
            label: label.to_string(),
            collection: collection.to_string(),
        };
        let result = hook.prompt(&request);
        if let Ok(mut guard) = self.in_flight.lock() {
            *guard = None;
        }
        Some(result)
    }
}

fn prompt_path(id: u64) -> fdo::Result<OwnedObjectPath> {
    object_path(format!("{SERVICE_PATH}/prompt/{id}"))
}

fn fdo_err(error: impl std::fmt::Display) -> fdo::Error {
    fdo::Error::Failed(error.to_string())
}

impl From<VaultError> for fdo::Error {
    fn from(error: VaultError) -> Self {
        fdo::Error::Failed(error.to_string())
    }
}

/// Daemon state guard that holds both the in-process mutex and the vault directory's
/// exclusive advisory writer lock. The flock serializes read-modify-write cycles with a
/// concurrent CLI process; it is released when the guard drops.
pub struct StateGuard<'a> {
    inner: MutexGuard<'a, DaemonState>,
    _vault_lock: VaultLock,
}

impl Deref for StateGuard<'_> {
    type Target = DaemonState;
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl DerefMut for StateGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.inner
    }
}

pub fn lock_daemon_state(state: &Arc<Mutex<DaemonState>>) -> Result<StateGuard<'_>, VaultError> {
    let inner = state
        .lock()
        .map_err(|_| VaultError::Io(std::io::Error::other("daemon state is poisoned")))?;
    let dir = inner.vault.dir().to_path_buf();
    let vault_lock = VaultLock::acquire_create(&dir)?;
    Ok(StateGuard {
        inner,
        _vault_lock: vault_lock,
    })
}

fn lock_state(state: &Arc<Mutex<DaemonState>>) -> fdo::Result<StateGuard<'_>> {
    lock_daemon_state(state).map_err(Into::into)
}

fn object_path(path: String) -> fdo::Result<OwnedObjectPath> {
    path.try_into()
        .map_err(|e| fdo::Error::Failed(format!("invalid object path: {e}")))
}

fn service_path() -> OwnedObjectPath {
    object_path(SERVICE_PATH.to_string()).expect("static service path")
}

fn no_prompt() -> fdo::Result<OwnedObjectPath> {
    object_path("/".to_string())
}

fn collection_path(name: &str) -> fdo::Result<OwnedObjectPath> {
    object_path(format!("{SERVICE_PATH}/collection/{name}"))
}

fn alias_path(alias: &str) -> fdo::Result<OwnedObjectPath> {
    object_path(format!(
        "{SERVICE_PATH}/aliases/{}",
        crate::vault::sanitize_collection_name(alias)
    ))
}

fn item_path(collection: &str, id: &str) -> fdo::Result<OwnedObjectPath> {
    object_path(format!("{SERVICE_PATH}/collection/{collection}/{id}"))
}

fn session_path(id: u64) -> fdo::Result<OwnedObjectPath> {
    object_path(format!("{SERVICE_PATH}/session/s{id}"))
}

fn parse_collection_path(path: &str) -> Option<String> {
    let rest = path
        .strip_prefix(SERVICE_PATH)?
        .strip_prefix("/collection/")?;
    if rest.is_empty() || rest.contains('/') {
        return None;
    }
    Some(rest.to_string())
}

fn parse_item_path(path: &str) -> Option<(String, String)> {
    let rest = path
        .strip_prefix(SERVICE_PATH)?
        .strip_prefix("/collection/")?;
    let (collection, item) = rest.split_once('/')?;
    if collection.is_empty() || item.is_empty() || item.contains('/') {
        return None;
    }
    Some((collection.to_string(), item.to_string()))
}

fn prop<'a>(props: &'a HashMap<String, Value<'_>>, name: &str) -> Option<&'a Value<'a>> {
    let full = format!("org.freedesktop.Secret.{name}");
    let short = format!("org.freedesktop.Secret.Item.{name}");
    let collection = format!("org.freedesktop.Secret.Collection.{name}");
    props
        .get(&full)
        .or_else(|| props.get(&short))
        .or_else(|| props.get(&collection))
        .or_else(|| props.get(name))
}

fn prop_string(props: &HashMap<String, Value<'_>>, name: &str) -> Option<String> {
    let value = prop(props, name)?;
    value.downcast_ref::<String>().ok()
}

fn prop_attributes(
    props: &HashMap<String, Value<'_>>,
    name: &str,
) -> fdo::Result<BTreeMap<String, String>> {
    let Some(value) = prop(props, name) else {
        return Ok(BTreeMap::new());
    };
    let value = value
        .try_clone()
        .map_err(|e| fdo::Error::InvalidArgs(e.to_string()))?;
    let map: HashMap<String, String> = value
        .downcast()
        .map_err(|e| fdo::Error::InvalidArgs(format!("{name} must be a{{ss}}: {e}")))?;
    Ok(map.into_iter().collect())
}

fn seal_for_session(
    cipher: &SessionCipher,
    session: &OwnedObjectPath,
    plaintext: &[u8],
    content_type: &str,
) -> fdo::Result<DBusSecret> {
    match cipher {
        SessionCipher::Plain => Ok(DBusSecret {
            session: session.clone(),
            parameters: Vec::new(),
            value: plaintext.to_vec(),
            content_type: content_type.to_string(),
        }),
        SessionCipher::Dh(key) => {
            let (iv, value) = encrypt_secret(key, plaintext).map_err(fdo_err)?;
            Ok(DBusSecret {
                session: session.clone(),
                parameters: iv.to_vec(),
                value,
                content_type: content_type.to_string(),
            })
        }
    }
}

fn open_from_session(
    cipher: &SessionCipher,
    secret: &DBusSecret,
) -> fdo::Result<Zeroizing<Vec<u8>>> {
    match cipher {
        SessionCipher::Plain => Ok(Zeroizing::new(secret.value.clone())),
        SessionCipher::Dh(key) => {
            decrypt_secret(key, &secret.parameters, &secret.value).map_err(fdo_err)
        }
    }
}

async fn ensure_alias_object(
    server: &ObjectServer,
    daemon: &Arc<Mutex<DaemonState>>,
    alias: &str,
    target: &str,
) -> fdo::Result<OwnedObjectPath> {
    let path = alias_path(alias)?;
    server
        .at(
            path.clone(),
            CollectionIface {
                daemon: daemon.clone(),
                name: target.to_string(),
            },
        )
        .await
        .map_err(fdo_err)?;
    Ok(path)
}

async fn ensure_collection_object(
    server: &ObjectServer,
    daemon: &Arc<Mutex<DaemonState>>,
    name: &str,
) -> fdo::Result<OwnedObjectPath> {
    let path = collection_path(name)?;
    server
        .at(
            path.clone(),
            CollectionIface {
                daemon: daemon.clone(),
                name: name.to_string(),
            },
        )
        .await
        .map_err(fdo_err)?;
    // `secret-tool --collection=NAME` resolves `/aliases/NAME`, so expose every
    // collection name as an implicit alias. Explicit aliases registered earlier win.
    ensure_alias_object(server, daemon, name, name).await?;
    Ok(path)
}

async fn ensure_item_object(
    server: &ObjectServer,
    daemon: &Arc<Mutex<DaemonState>>,
    collection: &str,
    item_id: &str,
) -> fdo::Result<OwnedObjectPath> {
    let _ = ensure_collection_object(server, daemon, collection).await?;
    let path = item_path(collection, item_id)?;
    server
        .at(
            path.clone(),
            ItemIface {
                daemon: daemon.clone(),
                collection: collection.to_string(),
                item_id: item_id.to_string(),
            },
        )
        .await
        .map_err(fdo_err)?;
    Ok(path)
}

fn collect_item_paths(refs: &[ItemRef]) -> fdo::Result<Vec<OwnedObjectPath>> {
    refs.iter()
        .map(|item| item_path(&item.collection, &item.item_id))
        .collect()
}

fn collection_timestamp(
    iface: &CollectionIface,
    pick: impl Fn(&crate::vault::Collection) -> u64,
) -> u64 {
    let Ok(mut guard) = lock_daemon_state(&iface.daemon) else {
        return 0;
    };
    guard.refresh_quiet();
    guard
        .vault
        .state()
        .ok()
        .and_then(|state| state.collections.get(&iface.name))
        .map(pick)
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// org.freedesktop.Secret.Service
// ---------------------------------------------------------------------------

pub struct ServiceIface {
    daemon: Arc<Mutex<DaemonState>>,
}

/// What a prompt object will do when its `Prompt` method is called.
pub enum PromptKind {
    /// Unlock the listed collections (they are currently locked) and report back the
    /// object paths the caller asked for, as the spec requires.
    Unlock {
        collections: Vec<String>,
        objects: Vec<OwnedObjectPath>,
    },
    /// Create an item after unlocking its collection.
    DeferredCreate {
        collection: String,
        label: String,
        attributes: BTreeMap<String, String>,
        secret: Zeroizing<Vec<u8>>,
        content_type: String,
        replace: bool,
    },
    /// No interactive backend is configured.
    Unavailable { reason: String },
}

fn empty_object_paths() -> Value<'static> {
    Value::from(Vec::<OwnedObjectPath>::new())
}

fn object_paths(paths: Vec<OwnedObjectPath>) -> Value<'static> {
    Value::from(paths)
}

#[zbus::interface(name = "org.freedesktop.Secret.Service")]
impl ServiceIface {
    #[zbus(property)]
    fn collections(&self) -> Vec<OwnedObjectPath> {
        let Ok(mut guard) = lock_daemon_state(&self.daemon) else {
            return Vec::new();
        };
        guard.refresh_quiet();
        guard
            .vault
            .state()
            .map(|state| {
                state
                    .collections
                    .keys()
                    .filter_map(|name| collection_path(name).ok())
                    .collect()
            })
            .unwrap_or_default()
    }

    async fn open_session(
        &self,
        algorithm: String,
        input: Value<'_>,
        #[zbus(object_server)] server: &ObjectServer,
    ) -> fdo::Result<(OwnedValue, OwnedObjectPath)> {
        let (cipher, output) = match algorithm.as_str() {
            PLAIN_ALGORITHM => {
                let _ = input;
                (SessionCipher::Plain, Value::from(String::new()))
            }
            DH_ALGORITHM => {
                let peer: Vec<u8> = input.downcast().map_err(|e| {
                    fdo::Error::InvalidArgs(format!("DH public key must be ay: {e}"))
                })?;
                let pair = DhKeyPair::generate().map_err(fdo_err)?;
                let key = pair.derive_session_key(&peer).map_err(fdo_err)?;
                (
                    SessionCipher::Dh(key),
                    Value::from(pair.public_bytes().to_vec()),
                )
            }
            other => {
                return Err(fdo::Error::NotSupported(format!(
                    "unsupported session algorithm '{other}'"
                )));
            }
        };
        let output = output
            .try_to_owned()
            .map_err(|e| fdo::Error::Failed(format!("encoding session output: {e}")))?;
        let path = {
            let mut guard = lock_state(&self.daemon)?;
            guard.next_session += 1;
            let id = guard.next_session;
            let path = session_path(id)?;
            guard.sessions.insert(path.to_string(), cipher);
            path
        };
        server
            .at(
                path.clone(),
                SessionIface {
                    daemon: self.daemon.clone(),
                    path: path.to_string(),
                },
            )
            .await
            .map_err(fdo_err)?;
        eprintln!("delima-keyringd: OpenSession algorithm={algorithm} session={path}");
        Ok((output, path))
    }

    async fn create_collection(
        &self,
        properties: HashMap<String, Value<'_>>,
        alias: String,
        #[zbus(connection)] connection: &Connection,
        #[zbus(object_server)] server: &ObjectServer,
    ) -> fdo::Result<(OwnedObjectPath, OwnedObjectPath)> {
        let label = prop_string(&properties, "Label")
            .filter(|label| !label.is_empty())
            .unwrap_or_else(|| "Collection".to_string());
        let name = {
            let mut guard = lock_state(&self.daemon)?;
            guard.refresh()?;
            let name = {
                let state = guard.vault.state_mut()?;
                let name = state.create_collection(&label, &label)?;
                if !alias.is_empty() {
                    state.aliases.insert(alias.clone(), name.clone());
                }
                name
            };
            guard.vault.save()?;
            name
        };
        let path = ensure_collection_object(server, &self.daemon, &name).await?;
        if !alias.is_empty() {
            ensure_alias_object(server, &self.daemon, &alias, &name).await?;
        }
        let emitter = SignalEmitter::new(connection, service_path()).map_err(fdo_err)?;
        emitter
            .collection_created(path.clone())
            .await
            .map_err(fdo_err)?;
        Ok((path, no_prompt()?))
    }

    async fn search_items(
        &self,
        attributes: HashMap<String, String>,
        #[zbus(object_server)] server: &ObjectServer,
    ) -> fdo::Result<(Vec<OwnedObjectPath>, Vec<OwnedObjectPath>)> {
        let query: BTreeMap<String, String> = attributes.into_iter().collect();
        let (unlocked, locked) = {
            let mut guard = lock_state(&self.daemon)?;
            guard.refresh()?;
            guard.vault.state()?.search(&query, None)
        };
        for item in &unlocked {
            ensure_item_object(server, &self.daemon, &item.collection, &item.item_id).await?;
        }
        for item in &locked {
            ensure_item_object(server, &self.daemon, &item.collection, &item.item_id).await?;
        }
        Ok((collect_item_paths(&unlocked)?, collect_item_paths(&locked)?))
    }

    /// `Unlock` never unlocks by itself: a locked collection yields a prompt object, and
    /// the prompt's `Prompt` call asks the configured hook for the master passphrase.
    async fn unlock(
        &self,
        objects: Vec<OwnedObjectPath>,
        #[zbus(object_server)] server: &ObjectServer,
    ) -> fdo::Result<(Vec<OwnedObjectPath>, OwnedObjectPath)> {
        let (already_unlocked, locked) = self.classify(&objects)?;
        if locked.is_empty() {
            return Ok((already_unlocked, no_prompt()?));
        }
        let label = self.label_for(&locked[0])?;
        let path = self
            .spawn_prompt(
                server,
                PromptKind::Unlock {
                    collections: locked.clone(),
                    objects,
                },
                label,
            )
            .await?;
        Ok((already_unlocked, path))
    }

    async fn lock(
        &self,
        objects: Vec<OwnedObjectPath>,
        #[zbus(connection)] connection: &Connection,
    ) -> fdo::Result<(Vec<OwnedObjectPath>, OwnedObjectPath)> {
        let mut locked = Vec::new();
        let mut changed = Vec::new();
        {
            let mut guard = lock_state(&self.daemon)?;
            guard.refresh()?;
            let state = guard.vault.state_mut()?;
            for object in &objects {
                let target = object.as_str();
                let name = if let Some(name) = parse_collection_path(target) {
                    state.collections.contains_key(&name).then_some(name)
                } else if let Some((name, id)) = parse_item_path(target) {
                    state.item(&name, &id).is_some().then_some(name)
                } else {
                    None
                };
                if let Some(name) = name {
                    state.set_collection_locked(&name, true);
                    locked.push(object.clone());
                    changed.push(collection_path(&name)?);
                }
            }
            guard.vault.save()?;
        }
        let emitter = SignalEmitter::new(connection, service_path()).map_err(fdo_err)?;
        for path in changed {
            emitter.collection_changed(path).await.map_err(fdo_err)?;
        }
        Ok((locked, no_prompt()?))
    }

    async fn get_secrets(
        &self,
        items: Vec<OwnedObjectPath>,
        session: OwnedObjectPath,
    ) -> fdo::Result<HashMap<OwnedObjectPath, DBusSecret>> {
        let mut guard = lock_state(&self.daemon)?;
        guard.refresh()?;
        let cipher = guard
            .sessions
            .get(session.as_str())
            .cloned()
            .ok_or_else(|| fdo::Error::Failed("unknown session".to_string()))?;
        let state = guard.vault.state()?;
        let mut secrets = HashMap::new();
        for path in items {
            let Some((collection, id)) = parse_item_path(path.as_str()) else {
                continue;
            };
            let Some(item) = state.item(&collection, &id) else {
                continue;
            };
            if state
                .collection(&collection)
                .map(|c| c.locked)
                .unwrap_or(true)
            {
                continue;
            }
            let secret =
                seal_for_session(&cipher, &session, item.secret.expose(), &item.content_type)?;
            secrets.insert(path, secret);
        }
        Ok(secrets)
    }

    async fn read_alias(
        &self,
        name: String,
        #[zbus(object_server)] server: &ObjectServer,
    ) -> fdo::Result<OwnedObjectPath> {
        let target = {
            let mut guard = lock_state(&self.daemon)?;
            guard.refresh()?;
            let state = guard.vault.state()?;
            state
                .aliases
                .get(&name)
                .filter(|target| state.collections.contains_key(*target))
                .cloned()
        };
        match target {
            Some(collection) => ensure_collection_object(server, &self.daemon, &collection).await,
            None => no_prompt(),
        }
    }

    async fn set_alias(
        &self,
        name: String,
        collection: OwnedObjectPath,
        #[zbus(object_server)] server: &ObjectServer,
    ) -> fdo::Result<()> {
        let mut target = None;
        {
            let mut guard = lock_state(&self.daemon)?;
            guard.refresh()?;
            if collection.as_str() == "/" {
                guard.vault.state_mut()?.aliases.remove(&name);
            } else {
                let path = parse_collection_path(collection.as_str())
                    .ok_or_else(|| fdo::Error::InvalidArgs("not a collection path".to_string()))?;
                if !guard.vault.state()?.collections.contains_key(&path) {
                    return Err(fdo::Error::Failed(format!(
                        "collection '{path}' does not exist"
                    )));
                }
                guard
                    .vault
                    .state_mut()?
                    .aliases
                    .insert(name.clone(), path.clone());
                target = Some(path);
            }
            guard.vault.save()?;
        }
        if let Some(target) = target {
            ensure_alias_object(server, &self.daemon, &name, &target).await?;
        }
        Ok(())
    }

    #[zbus(signal)]
    async fn collection_created(
        emitter: &SignalEmitter<'_>,
        collection: OwnedObjectPath,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn collection_deleted(
        emitter: &SignalEmitter<'_>,
        collection: OwnedObjectPath,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn collection_changed(
        emitter: &SignalEmitter<'_>,
        collection: OwnedObjectPath,
    ) -> zbus::Result<()>;
}

impl ServiceIface {
    /// Split the requested objects into "already unlocked" and "needs a prompt".
    fn classify(
        &self,
        objects: &[OwnedObjectPath],
    ) -> fdo::Result<(Vec<OwnedObjectPath>, Vec<String>)> {
        let mut guard = lock_state(&self.daemon)?;
        guard.refresh()?;
        if !guard.is_unlocked() {
            return Err(fdo::Error::Failed(
                "the vault is locked; unlock it through the control socket first".to_string(),
            ));
        }
        let state = guard.vault.state()?;
        let mut ready = Vec::new();
        let mut locked = Vec::new();
        for object in objects {
            let target = object.as_str();
            let (name, known) = if let Some(name) = parse_collection_path(target) {
                let known = state.collections.contains_key(&name);
                (name, known)
            } else if let Some((name, id)) = parse_item_path(target) {
                let known = state.item(&name, &id).is_some();
                (name, known)
            } else {
                continue;
            };
            if !known {
                continue;
            }
            let is_locked = state
                .collection(&name)
                .map(|collection| collection.locked)
                .unwrap_or(true);
            if is_locked {
                if !locked.contains(&name) {
                    locked.push(name);
                }
            } else {
                ready.push(object.clone());
            }
        }
        Ok((ready, locked))
    }

    fn label_for(&self, collection: &str) -> fdo::Result<String> {
        let mut guard = lock_state(&self.daemon)?;
        guard.refresh_quiet();
        Ok(guard
            .vault
            .state()
            .ok()
            .and_then(|state| state.collection(collection))
            .map(|collection| collection.label.clone())
            .unwrap_or_else(|| collection.to_string()))
    }

    /// Create a prompt object and return its path. The client then calls `Prompt.Prompt`.
    async fn spawn_prompt(
        &self,
        server: &ObjectServer,
        kind: PromptKind,
        label: String,
    ) -> fdo::Result<OwnedObjectPath> {
        let backend = {
            let guard = lock_state(&self.daemon)?;
            guard.prompt_backend()
        };
        let id = backend.allocate();
        let path = prompt_path(id)?;
        server
            .at(
                path.clone(),
                PromptIface::new(self.daemon.clone(), backend, id, label, kind),
            )
            .await
            .map_err(fdo_err)?;
        Ok(path)
    }
}

// ---------------------------------------------------------------------------
// org.freedesktop.Secret.Collection
// ---------------------------------------------------------------------------

pub struct CollectionIface {
    daemon: Arc<Mutex<DaemonState>>,
    name: String,
}

#[zbus::interface(name = "org.freedesktop.Secret.Collection")]
impl CollectionIface {
    #[zbus(property)]
    fn items(&self) -> Vec<OwnedObjectPath> {
        let Ok(mut guard) = lock_daemon_state(&self.daemon) else {
            return Vec::new();
        };
        guard.refresh_quiet();
        guard
            .vault
            .state()
            .ok()
            .and_then(|state| state.collections.get(&self.name))
            .map(|collection| {
                collection
                    .items
                    .values()
                    .filter_map(|item| item_path(&self.name, &item.id).ok())
                    .collect()
            })
            .unwrap_or_default()
    }

    #[zbus(property)]
    fn label(&self) -> String {
        let Ok(mut guard) = lock_daemon_state(&self.daemon) else {
            return String::new();
        };
        guard.refresh_quiet();
        guard
            .vault
            .state()
            .ok()
            .and_then(|state| state.collections.get(&self.name))
            .map(|collection| collection.label.clone())
            .unwrap_or_default()
    }

    #[zbus(property)]
    fn set_label(&mut self, label: String) -> fdo::Result<()> {
        let mut guard = lock_state(&self.daemon)?;
        guard.refresh()?;
        let collection = guard
            .vault
            .state_mut()?
            .collections
            .get_mut(&self.name)
            .ok_or_else(|| fdo::Error::Failed("collection does not exist".to_string()))?;
        collection.label = label;
        collection.modified = crate::vault::now_secs();
        guard.vault.save()?;
        Ok(())
    }

    #[zbus(property)]
    fn locked(&self) -> bool {
        let Ok(mut guard) = lock_daemon_state(&self.daemon) else {
            return true;
        };
        guard.refresh_quiet();
        guard
            .vault
            .state()
            .ok()
            .and_then(|state| state.collections.get(&self.name))
            .map(|collection| collection.locked)
            .unwrap_or(true)
    }

    #[zbus(property)]
    fn created(&self) -> u64 {
        collection_timestamp(self, |collection| collection.created)
    }

    #[zbus(property)]
    fn modified(&self) -> u64 {
        collection_timestamp(self, |collection| collection.modified)
    }

    async fn delete(
        &self,
        #[zbus(connection)] connection: &Connection,
    ) -> fdo::Result<OwnedObjectPath> {
        {
            let mut guard = lock_state(&self.daemon)?;
            guard.refresh()?;
            if !guard.vault.state_mut()?.delete_collection(&self.name) {
                return Err(fdo::Error::Failed(format!(
                    "collection '{}' does not exist",
                    self.name
                )));
            }
            guard.vault.save()?;
        }
        let path = collection_path(&self.name)?;
        let emitter = SignalEmitter::new(connection, service_path()).map_err(fdo_err)?;
        emitter.collection_deleted(path).await.map_err(fdo_err)?;
        no_prompt()
    }

    async fn search_items(
        &self,
        attributes: HashMap<String, String>,
        #[zbus(object_server)] server: &ObjectServer,
    ) -> fdo::Result<(Vec<OwnedObjectPath>, Vec<OwnedObjectPath>)> {
        let query: BTreeMap<String, String> = attributes.into_iter().collect();
        let (unlocked, locked) = {
            let mut guard = lock_state(&self.daemon)?;
            guard.refresh()?;
            guard.vault.state()?.search(&query, Some(&self.name))
        };
        for item in &unlocked {
            ensure_item_object(server, &self.daemon, &item.collection, &item.item_id).await?;
        }
        for item in &locked {
            ensure_item_object(server, &self.daemon, &item.collection, &item.item_id).await?;
        }
        Ok((collect_item_paths(&unlocked)?, collect_item_paths(&locked)?))
    }

    async fn create_item(
        &self,
        properties: HashMap<String, Value<'_>>,
        secret: DBusSecret,
        replace: bool,
        #[zbus(connection)] connection: &Connection,
        #[zbus(object_server)] server: &ObjectServer,
    ) -> fdo::Result<(OwnedObjectPath, OwnedObjectPath)> {
        let cipher = {
            let guard = lock_state(&self.daemon)?;
            guard
                .sessions
                .get(secret.session.as_str())
                .cloned()
                .ok_or_else(|| fdo::Error::Failed("unknown session".to_string()))?
        };
        let plaintext = open_from_session(&cipher, &secret)?;
        let label = prop_string(&properties, "Label").unwrap_or_default();
        let attributes = prop_attributes(&properties, "Attributes")?;
        let content_type = if secret.content_type.is_empty() {
            crate::vault::DEFAULT_CONTENT_TYPE.to_string()
        } else {
            secret.content_type.clone()
        };

        // A locked collection cannot accept a write: unlock through the prompt first and
        // defer the insert until the prompt completes.
        let (locked, label_for_prompt) = {
            let mut guard = lock_state(&self.daemon)?;
            guard.refresh()?;
            let state = guard.vault.state()?;
            let collection = state.collection(&self.name).ok_or_else(|| {
                fdo::Error::Failed(format!("collection '{}' does not exist", self.name))
            })?;
            (collection.locked, collection.label.clone())
        };
        if locked {
            let backend = {
                let guard = lock_state(&self.daemon)?;
                guard.prompt_backend()
            };
            let id = backend.allocate();
            let path = prompt_path(id)?;
            server
                .at(
                    path.clone(),
                    PromptIface::new(
                        self.daemon.clone(),
                        backend,
                        id,
                        label_for_prompt,
                        PromptKind::DeferredCreate {
                            collection: self.name.clone(),
                            label,
                            attributes,
                            secret: plaintext,
                            content_type,
                            replace,
                        },
                    ),
                )
                .await
                .map_err(fdo_err)?;
            return Ok((no_prompt()?, path));
        }

        let (item_id, updated) = {
            let mut guard = lock_state(&self.daemon)?;
            guard.refresh()?;
            if !guard.vault.state()?.collections.contains_key(&self.name) {
                return Err(fdo::Error::Failed(format!(
                    "collection '{}' does not exist",
                    self.name
                )));
            }
            let result = if replace {
                guard.vault.state_mut()?.upsert_item(
                    &self.name,
                    &label,
                    attributes,
                    plaintext.to_vec(),
                    &content_type,
                )?
            } else {
                let id = guard.vault.state_mut()?.insert_item(
                    &self.name,
                    &label,
                    attributes,
                    plaintext.to_vec(),
                    &content_type,
                )?;
                (id, false)
            };
            guard.vault.save()?;
            result
        };

        let path = ensure_item_object(server, &self.daemon, &self.name, &item_id).await?;
        let emitter =
            SignalEmitter::new(connection, collection_path(&self.name)?).map_err(fdo_err)?;
        if updated {
            emitter.item_changed(path.clone()).await.map_err(fdo_err)?;
        } else {
            emitter.item_created(path.clone()).await.map_err(fdo_err)?;
        }
        Ok((path, no_prompt()?))
    }

    #[zbus(signal)]
    async fn item_created(emitter: &SignalEmitter<'_>, item: OwnedObjectPath) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn item_deleted(emitter: &SignalEmitter<'_>, item: OwnedObjectPath) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn item_changed(emitter: &SignalEmitter<'_>, item: OwnedObjectPath) -> zbus::Result<()>;
}

// ---------------------------------------------------------------------------
// org.freedesktop.Secret.Item
// ---------------------------------------------------------------------------

pub struct ItemIface {
    daemon: Arc<Mutex<DaemonState>>,
    collection: String,
    item_id: String,
}

impl ItemIface {
    fn with_item<T>(&self, pick: impl FnOnce(&crate::vault::Item) -> T, fallback: T) -> T {
        let Ok(mut guard) = lock_daemon_state(&self.daemon) else {
            return fallback;
        };
        guard.refresh_quiet();
        guard
            .vault
            .state()
            .ok()
            .and_then(|state| state.item(&self.collection, &self.item_id))
            .map(pick)
            .unwrap_or(fallback)
    }
}

#[zbus::interface(name = "org.freedesktop.Secret.Item")]
impl ItemIface {
    #[zbus(property)]
    fn locked(&self) -> bool {
        let Ok(mut guard) = lock_daemon_state(&self.daemon) else {
            return true;
        };
        guard.refresh_quiet();
        guard
            .vault
            .state()
            .ok()
            .and_then(|state| state.collection(&self.collection))
            .map(|collection| collection.locked)
            .unwrap_or(true)
    }

    #[zbus(property)]
    fn attributes(&self) -> HashMap<String, String> {
        self.with_item(
            |item| item.attributes.clone().into_iter().collect(),
            HashMap::new(),
        )
    }

    #[zbus(property)]
    fn set_attributes(&mut self, attributes: HashMap<String, String>) -> fdo::Result<()> {
        let mut guard = lock_state(&self.daemon)?;
        guard.refresh()?;
        let item = guard
            .vault
            .state_mut()?
            .item_mut(&self.collection, &self.item_id)
            .ok_or_else(|| fdo::Error::Failed("item does not exist".to_string()))?;
        item.attributes = attributes.into_iter().collect();
        item.modified = crate::vault::now_secs();
        guard.vault.save()?;
        Ok(())
    }

    #[zbus(property)]
    fn label(&self) -> String {
        self.with_item(|item| item.label.clone(), String::new())
    }

    #[zbus(property)]
    fn set_label(&mut self, label: String) -> fdo::Result<()> {
        let mut guard = lock_state(&self.daemon)?;
        guard.refresh()?;
        let item = guard
            .vault
            .state_mut()?
            .item_mut(&self.collection, &self.item_id)
            .ok_or_else(|| fdo::Error::Failed("item does not exist".to_string()))?;
        item.label = label;
        item.modified = crate::vault::now_secs();
        guard.vault.save()?;
        Ok(())
    }

    #[zbus(property, name = "Type")]
    fn item_type(&self) -> String {
        "org.freedesktop.Secret.Generic".to_string()
    }

    #[zbus(property)]
    fn created(&self) -> u64 {
        self.with_item(|item| item.created, 0)
    }

    #[zbus(property)]
    fn modified(&self) -> u64 {
        self.with_item(|item| item.modified, 0)
    }

    async fn delete(
        &self,
        #[zbus(connection)] connection: &Connection,
    ) -> fdo::Result<OwnedObjectPath> {
        {
            let mut guard = lock_state(&self.daemon)?;
            guard.refresh()?;
            if !guard
                .vault
                .state_mut()?
                .delete_item(&self.collection, &self.item_id)
            {
                return Err(fdo::Error::Failed("item does not exist".to_string()));
            }
            guard.vault.save()?;
        }
        let path = item_path(&self.collection, &self.item_id)?;
        let emitter =
            SignalEmitter::new(connection, collection_path(&self.collection)?).map_err(fdo_err)?;
        emitter.item_deleted(path).await.map_err(fdo_err)?;
        no_prompt()
    }

    // zbus flattens the outer tuple into reply arguments. Keep Secret as one struct.
    async fn get_secret(&self, session: OwnedObjectPath) -> fdo::Result<(DBusSecret,)> {
        let mut guard = lock_state(&self.daemon)?;
        guard.refresh()?;
        let cipher = guard
            .sessions
            .get(session.as_str())
            .cloned()
            .ok_or_else(|| fdo::Error::Failed("unknown session".to_string()))?;
        let state = guard.vault.state()?;
        let collection = state
            .collection(&self.collection)
            .ok_or_else(|| fdo::Error::Failed("collection does not exist".to_string()))?;
        if collection.locked {
            return Err(fdo::Error::AccessDenied("collection is locked".to_string()));
        }
        let item = state
            .item(&self.collection, &self.item_id)
            .ok_or_else(|| fdo::Error::Failed("item does not exist".to_string()))?;
        seal_for_session(&cipher, &session, item.secret.expose(), &item.content_type)
            .map(|secret| (secret,))
    }

    async fn set_secret(
        &self,
        secret: DBusSecret,
        #[zbus(connection)] connection: &Connection,
    ) -> fdo::Result<()> {
        let cipher = {
            let guard = lock_state(&self.daemon)?;
            guard
                .sessions
                .get(secret.session.as_str())
                .cloned()
                .ok_or_else(|| fdo::Error::Failed("unknown session".to_string()))?
        };
        let plaintext = open_from_session(&cipher, &secret)?;
        let content_type = if secret.content_type.is_empty() {
            crate::vault::DEFAULT_CONTENT_TYPE.to_string()
        } else {
            secret.content_type.clone()
        };
        {
            let mut guard = lock_state(&self.daemon)?;
            guard.refresh()?;
            let item = guard
                .vault
                .state_mut()?
                .item_mut(&self.collection, &self.item_id)
                .ok_or_else(|| fdo::Error::Failed("item does not exist".to_string()))?;
            item.secret = crate::vault::SecretBytes::new(plaintext.to_vec());
            item.content_type = content_type;
            item.modified = crate::vault::now_secs();
            guard.vault.save()?;
        }
        let path = item_path(&self.collection, &self.item_id)?;
        let emitter =
            SignalEmitter::new(connection, collection_path(&self.collection)?).map_err(fdo_err)?;
        emitter.item_changed(path).await.map_err(fdo_err)?;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// org.freedesktop.Secret.Session
// ---------------------------------------------------------------------------

pub struct SessionIface {
    daemon: Arc<Mutex<DaemonState>>,
    path: String,
}

#[zbus::interface(name = "org.freedesktop.Secret.Session")]
impl SessionIface {
    async fn close(&self) -> fdo::Result<()> {
        let mut guard = lock_state(&self.daemon)?;
        guard.sessions.remove(&self.path);
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// org.freedesktop.Secret.Prompt
// ---------------------------------------------------------------------------

/// Mutable state of one prompt object: the deferred work plus a cancellation flag.
pub struct PromptSlot {
    kind: Mutex<Option<PromptKind>>,
    dismissed: AtomicBool,
}

pub struct PromptIface {
    daemon: Arc<Mutex<DaemonState>>,
    backend: Arc<PromptBackend>,
    id: u64,
    label: String,
    slot: Arc<PromptSlot>,
}

impl PromptIface {
    fn new(
        daemon: Arc<Mutex<DaemonState>>,
        backend: Arc<PromptBackend>,
        id: u64,
        label: String,
        kind: PromptKind,
    ) -> Self {
        Self {
            daemon,
            backend,
            id,
            label,
            slot: Arc::new(PromptSlot {
                kind: Mutex::new(Some(kind)),
                dismissed: AtomicBool::new(false),
            }),
        }
    }

    fn unavailable(
        daemon: Arc<Mutex<DaemonState>>,
        backend: Arc<PromptBackend>,
        reason: &str,
    ) -> Self {
        Self::new(
            daemon,
            backend,
            0,
            String::new(),
            PromptKind::Unavailable {
                reason: reason.to_string(),
            },
        )
    }
}

/// Why a prompt could not complete.
enum PromptFailure {
    Dismissed(String),
    Failed(String),
}

impl PromptFailure {
    fn message(&self) -> String {
        match self {
            Self::Dismissed(reason) | Self::Failed(reason) => reason.clone(),
        }
    }
}

/// Ask the hook for the passphrase and unlock the vault. Runs on a worker thread.
fn unlock_with_hook(
    daemon: &Arc<Mutex<DaemonState>>,
    backend: &PromptBackend,
    id: u64,
    label: &str,
    action: PromptAction,
    collections: &[String],
) -> Result<(), PromptFailure> {
    if collections.is_empty() {
        return Ok(());
    }
    let collection = collections[0].clone();
    let Some(result) = backend.run(id, action, label, &collection) else {
        return Err(PromptFailure::Dismissed(
            "no interactive prompt backend is configured; supply --prompt-cmd".to_string(),
        ));
    };
    let passphrase = match result {
        Ok(passphrase) => passphrase,
        Err(PromptError::Cancelled) => {
            return Err(PromptFailure::Dismissed("prompt was dismissed".to_string()));
        }
        Err(PromptError::Failed(reason)) => return Err(PromptFailure::Failed(reason)),
    };

    let mut guard =
        lock_daemon_state(daemon).map_err(|error| PromptFailure::Failed(error.to_string()))?;
    if !guard.is_unlocked() {
        let initialized = Vault::is_initialized(guard.vault.dir());
        if !initialized {
            if !guard.init_on_first_unlock {
                return Err(PromptFailure::Failed(
                    "vault is not initialized; start the daemon with --init-if-missing".to_string(),
                ));
            }
            let dir = guard.vault.dir().to_path_buf();
            let created = Vault::create(&dir, &passphrase)
                .map_err(|e| PromptFailure::Failed(e.to_string()))?;
            guard.vault = created;
        } else if guard.vault.unlock(&passphrase).is_err() {
            return Err(PromptFailure::Dismissed("wrong passphrase".to_string()));
        }
    } else if !Vault::verify_passphrase(guard.vault.dir(), &passphrase)
        .map_err(|e| PromptFailure::Failed(e.to_string()))?
    {
        return Err(PromptFailure::Dismissed("wrong passphrase".to_string()));
    }

    guard
        .refresh()
        .map_err(|e| PromptFailure::Failed(e.to_string()))?;
    {
        let state = guard
            .vault
            .state_mut()
            .map_err(|e| PromptFailure::Failed(e.to_string()))?;
        for name in collections {
            if state.collections.contains_key(name) {
                state.set_collection_locked(name, false);
            }
        }
    }
    guard
        .vault
        .save()
        .map_err(|e| PromptFailure::Failed(e.to_string()))?;
    Ok(())
}

/// Keep only the requested objects whose collection is now unlocked.
fn unlocked_paths(
    daemon: &Arc<Mutex<DaemonState>>,
    objects: &[OwnedObjectPath],
) -> Vec<OwnedObjectPath> {
    let Ok(mut guard) = lock_daemon_state(daemon) else {
        return Vec::new();
    };
    guard.refresh_vault();
    let Ok(state) = guard.vault.state() else {
        return Vec::new();
    };
    objects
        .iter()
        .filter(|object| {
            let name = parse_collection_path(object.as_str())
                .or_else(|| parse_item_path(object.as_str()).map(|(collection, _)| collection));
            name.and_then(|name| state.collection(&name))
                .map(|collection| !collection.locked)
                .unwrap_or(false)
        })
        .cloned()
        .collect()
}

/// Insert an item after its collection was unlocked. Runs on a worker thread.
fn deferred_create(
    daemon: &Arc<Mutex<DaemonState>>,
    collection: &str,
    label: &str,
    attributes: BTreeMap<String, String>,
    secret: &[u8],
    content_type: &str,
    replace: bool,
) -> Result<OwnedObjectPath, PromptFailure> {
    let mut guard =
        lock_daemon_state(daemon).map_err(|error| PromptFailure::Failed(error.to_string()))?;
    guard
        .refresh()
        .map_err(|e| PromptFailure::Failed(e.to_string()))?;
    let item_id = {
        let state = guard
            .vault
            .state_mut()
            .map_err(|e| PromptFailure::Failed(e.to_string()))?;
        if !state.collections.contains_key(collection) {
            return Err(PromptFailure::Failed(format!(
                "collection '{collection}' does not exist"
            )));
        }
        if replace {
            state
                .upsert_item(collection, label, attributes, secret.to_vec(), content_type)
                .map(|(id, _)| id)
        } else {
            state.insert_item(collection, label, attributes, secret.to_vec(), content_type)
        }
        .map_err(|e| PromptFailure::Failed(e.to_string()))?
    };
    guard
        .vault
        .save()
        .map_err(|e| PromptFailure::Failed(e.to_string()))?;
    item_path(collection, &item_id).map_err(|e| PromptFailure::Failed(e.to_string()))
}

#[zbus::interface(name = "org.freedesktop.Secret.Prompt")]
impl PromptIface {
    /// Start the interactive prompt and return immediately. Completion is delivered with
    /// the `Completed(dismissed, result)` signal, as the Secret Service spec requires.
    async fn prompt(
        &self,
        _window_id: String,
        #[zbus(connection)] connection: &Connection,
    ) -> fdo::Result<()> {
        let Some(kind) = self
            .slot
            .kind
            .lock()
            .map_err(|_| fdo::Error::Failed("prompt state is poisoned".to_string()))?
            .take()
        else {
            return Ok(());
        };
        if self.slot.dismissed.load(Ordering::SeqCst) {
            return Ok(());
        }
        let daemon = self.daemon.clone();
        let backend = self.backend.clone();
        let slot = self.slot.clone();
        let label = self.label.clone();
        let id = self.id;
        let path = prompt_path(id)?;
        let runner = connection.clone();
        let task_connection = connection.clone();
        runner
            .executor()
            .spawn(
                async move {
                    let connection = task_connection;
                    let server = connection.object_server();
                    let emitter = match SignalEmitter::new(&connection, path.clone()) {
                        Ok(emitter) => emitter,
                        Err(error) => {
                            eprintln!(
                                "delima-keyringd: cannot build emitter for prompt {id}: {error}"
                            );
                            return;
                        }
                    };
                    let (tx, rx) = async_channel::bounded(1);
                    let worker = std::thread::Builder::new()
                        .name("delima-prompt".to_string())
                        .spawn(move || {
                            let outcome = run_prompt_kind(&daemon, &backend, id, &label, kind);
                            let _ = tx.send_blocking(outcome);
                        });
                    let outcome = match worker {
                        Ok(_) => rx.recv().await.ok(),
                        Err(error) => Some(Err(PromptFailure::Failed(format!(
                            "cannot start prompt worker: {error}"
                        )))),
                    };
                    if slot.dismissed.load(Ordering::SeqCst) {
                        let _ = server.remove::<PromptIface, _>(path).await;
                        return;
                    }
                    let (dismissed, result) = match outcome {
                        Some(Ok(value)) => (false, value),
                        Some(Err(failure)) => {
                            eprintln!(
                                "delima-keyringd: prompt {id} did not complete: {}",
                                failure.message()
                            );
                            (true, empty_object_paths())
                        }
                        None => (true, empty_object_paths()),
                    };
                    if let Err(error) = emitter.completed(dismissed, result).await {
                        eprintln!(
                            "delima-keyringd: cannot emit Completed for prompt {id}: {error}"
                        );
                    }
                    let _ = server.remove::<PromptIface, _>(path).await;
                },
                "delima-prompt-task",
            )
            .detach();
        Ok(())
    }

    /// Cancel the prompt. The worker notices the flag and emits nothing; a `Completed`
    /// signal that already raced out is allowed by the spec.
    async fn dismiss(&self) -> fdo::Result<()> {
        self.slot.dismissed.store(true, Ordering::SeqCst);
        if let Ok(mut guard) = self.slot.kind.lock() {
            *guard = None;
        }
        Ok(())
    }

    #[zbus(signal)]
    async fn completed(
        emitter: &SignalEmitter<'_>,
        dismissed: bool,
        result: Value<'_>,
    ) -> zbus::Result<()>;
}

fn run_prompt_kind(
    daemon: &Arc<Mutex<DaemonState>>,
    backend: &PromptBackend,
    id: u64,
    label: &str,
    kind: PromptKind,
) -> Result<Value<'static>, PromptFailure> {
    match kind {
        PromptKind::Unlock {
            collections,
            objects,
        } => {
            unlock_with_hook(
                daemon,
                backend,
                id,
                label,
                PromptAction::Unlock,
                &collections,
            )?;
            Ok(object_paths(unlocked_paths(daemon, &objects)))
        }
        PromptKind::DeferredCreate {
            collection,
            label,
            attributes,
            secret,
            content_type,
            replace,
        } => {
            unlock_with_hook(
                daemon,
                backend,
                id,
                &label,
                PromptAction::CreateItem,
                std::slice::from_ref(&collection),
            )?;
            let path = deferred_create(
                daemon,
                &collection,
                &label,
                attributes,
                &secret,
                &content_type,
                replace,
            )?;
            Ok(Value::from(path))
        }
        PromptKind::Unavailable { reason } => Err(PromptFailure::Dismissed(reason)),
    }
}

// ---------------------------------------------------------------------------
// org.freedesktop.impl.portal.Secret
// ---------------------------------------------------------------------------

/// Portal backend object used by xdg-desktop-portal to hand out per-application secrets.
pub struct PortalSecretIface {
    daemon: Arc<Mutex<DaemonState>>,
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Secret")]
impl PortalSecretIface {
    /// `RetrieveSecret(handle, app_id, fd, options) -> (response, results)`.
    ///
    /// Writes the stable per-application master secret to `fd`. The vault must be
    /// unlocked; locked or failed requests return portal response code `2` and no secret.
    #[zbus(name = "RetrieveSecret")]
    fn retrieve_secret(
        &self,
        _handle: OwnedObjectPath,
        app_id: String,
        fd: ZOwnedFd,
        _options: HashMap<String, OwnedValue>,
    ) -> (u32, HashMap<String, OwnedValue>) {
        use crate::portal::{
            RESPONSE_FAILED, RESPONSE_SUCCESS, retrieve_or_create_secret,
        };

        let empty = HashMap::new();
        let secret = {
            let mut guard = match lock_daemon_state(&self.daemon) {
                Ok(guard) => guard,
                Err(error) => {
                    eprintln!("delima-keyringd: portal RetrieveSecret state error: {error}");
                    return (RESPONSE_FAILED, empty);
                }
            };
            if !guard.is_unlocked() {
                eprintln!("delima-keyringd: portal RetrieveSecret refused: vault is locked");
                return (RESPONSE_FAILED, empty);
            }
            if let Err(error) = guard.refresh() {
                eprintln!("delima-keyringd: portal RetrieveSecret refresh failed: {error}");
                return (RESPONSE_FAILED, empty);
            }
            match guard.with_vault(|vault| retrieve_or_create_secret(vault, &app_id)) {
                Ok(secret) => secret,
                Err(error) => {
                    eprintln!(
                        "delima-keyringd: portal RetrieveSecret failed for app {app_id}: {error}"
                    );
                    return (RESPONSE_FAILED, empty);
                }
            }
        };
        let std_fd: std::os::fd::OwnedFd = fd.into();
        let mut file = std::fs::File::from(std_fd);
        if let Err(error) = file
            .write_all(secret.expose())
            .and_then(|()| file.flush())
        {
            eprintln!(
                "delima-keyringd: portal RetrieveSecret fd write failed for app {app_id}: {error}"
            );
            return (RESPONSE_FAILED, empty);
        }
        (RESPONSE_SUCCESS, HashMap::new())
    }

    #[zbus(property)]
    fn version(&self) -> u32 {
        1
    }
}

// ---------------------------------------------------------------------------
// Daemon bootstrap
// ---------------------------------------------------------------------------

/// Build the daemon state and attach every interface to `connection`.
pub async fn attach(connection: &Connection, state: Arc<Mutex<DaemonState>>) -> zbus::Result<()> {
    let server = connection.object_server();
    let collection_names: Vec<String> = {
        let guard =
            lock_daemon_state(&state).map_err(|error| zbus::Error::Failure(error.to_string()))?;
        // A daemon started with `--start-locked` has no plaintext state yet; the objects
        // appear when the control socket unlocks the vault and `attach` runs again.
        guard
            .vault
            .state()
            .map(|vault| vault.collections.keys().cloned().collect())
            .unwrap_or_default()
    };
    let aliases: Vec<(String, String)> = {
        let guard =
            lock_daemon_state(&state).map_err(|error| zbus::Error::Failure(error.to_string()))?;
        guard
            .vault
            .state()
            .map(|vault| {
                vault
                    .aliases
                    .iter()
                    .filter(|(_, target)| vault.collections.contains_key(*target))
                    .map(|(alias, target)| (alias.clone(), target.clone()))
                    .collect()
            })
            .unwrap_or_default()
    };
    for (alias, target) in &aliases {
        let path = alias_path(alias).map_err(|e| zbus::Error::Failure(e.to_string()))?;
        server
            .at(
                path,
                CollectionIface {
                    daemon: state.clone(),
                    name: target.clone(),
                },
            )
            .await?;
    }
    for name in &collection_names {
        ensure_collection_object(server, &state, name)
            .await
            .map_err(|e| zbus::Error::Failure(e.to_string()))?;
        let item_ids: Vec<String> = {
            let guard = lock_daemon_state(&state)
                .map_err(|error| zbus::Error::Failure(error.to_string()))?;
            guard
                .vault
                .state()
                .ok()
                .and_then(|vault| vault.collection(name))
                .map(|collection| collection.items.keys().cloned().collect())
                .unwrap_or_default()
        };
        for item_id in item_ids {
            let path =
                item_path(name, &item_id).map_err(|e| zbus::Error::Failure(e.to_string()))?;
            server
                .at(
                    path,
                    ItemIface {
                        daemon: state.clone(),
                        collection: name.clone(),
                        item_id,
                    },
                )
                .await?;
        }
    }
    Ok(())
}

/// Register the static objects (service + a legacy `/prompt/0` cancellation stub).
pub fn serve_static(
    builder: zbus::connection::Builder<'static>,
    state: Arc<Mutex<DaemonState>>,
) -> zbus::Result<zbus::connection::Builder<'static>> {
    let backend = {
        let guard =
            lock_daemon_state(&state).map_err(|error| zbus::Error::Failure(error.to_string()))?;
        guard.prompt_backend()
    };
    let portal_path = object_path(crate::portal::PORTAL_PATH.to_string())
        .map_err(|error| zbus::Error::Failure(error.to_string()))?;
    builder
        .serve_at(
            service_path(),
            ServiceIface {
                daemon: state.clone(),
            },
        )?
        .serve_at(
            PROMPT_PATH,
            PromptIface::unavailable(
                state.clone(),
                backend,
                "this prompt object is a placeholder; use the prompt returned by Unlock/CreateItem",
            ),
        )?
        .serve_at(
            portal_path,
            PortalSecretIface {
                daemon: state.clone(),
            },
        )
}

/// Create the shared daemon state from a vault (unlocked or locked) with no prompt backend.
pub fn state_from_vault(vault: Vault) -> Arc<Mutex<DaemonState>> {
    state_with_prompt(vault, Arc::new(PromptBackend::disabled()), false)
}

/// Create the shared daemon state with an explicit prompt backend.
pub fn state_with_prompt(
    vault: Vault,
    prompt: Arc<PromptBackend>,
    init_on_first_unlock: bool,
) -> Arc<Mutex<DaemonState>> {
    Arc::new(Mutex::new(DaemonState {
        vault,
        sessions: HashMap::new(),
        next_session: 0,
        init_on_first_unlock,
        prompt,
    }))
}
