//! `org.freedesktop.impl.portal.Secret` storage.
//!
//! Sandboxed applications retrieve a per-application master secret through
//! xdg-desktop-portal. The secret is a random 64-byte value stored as a normal keyring item
//! in the default `login` collection with the deterministic attributes
//! `xdg:schema=org.freedesktop.portal.Secret` and `app-id=<app_id>`, so repeated calls from
//! the same application return the same bytes across daemon restarts.

use std::collections::BTreeMap;

use crate::crypto;
use crate::vault::{DEFAULT_COLLECTION, NewItem, SecretBytes, Vault, VaultError};

/// Object path where xdg-desktop-portal looks for portal backend interfaces.
pub const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
/// Backend interface name declared by `delima-keyring.portal`.
pub const PORTAL_SECRET_IFACE: &str = "org.freedesktop.impl.portal.Secret";
/// Attribute schema identifying portal master-secret items.
pub const PORTAL_SECRET_SCHEMA: &str = "org.freedesktop.portal.Secret";
/// Attribute key holding the sandboxed application id.
pub const PORTAL_SECRET_APP_ATTR: &str = "app-id";
/// Size of the generated per-application master secret.
pub const PORTAL_SECRET_LEN: usize = 64;

pub const RESPONSE_SUCCESS: u32 = 0;
pub const RESPONSE_CANCELLED: u32 = 1;
pub const RESPONSE_FAILED: u32 = 2;

/// Deterministic keyring attributes for an application's portal master secret.
pub fn secret_attributes(app_id: &str) -> BTreeMap<String, String> {
    let mut attributes = BTreeMap::new();
    attributes.insert("xdg:schema".to_string(), PORTAL_SECRET_SCHEMA.to_string());
    attributes.insert(PORTAL_SECRET_APP_ATTR.to_string(), app_id.to_string());
    attributes
}

/// Fetch an application's existing master secret, generating and persisting one on first
/// use. The vault must be unlocked.
pub fn retrieve_or_create_secret(vault: &mut Vault, app_id: &str) -> Result<SecretBytes, VaultError> {
    if app_id.is_empty() {
        return Err(VaultError::InvalidItem);
    }
    let attributes = secret_attributes(app_id);
    let existing = {
        let state = vault.state()?;
        state
            .collection(DEFAULT_COLLECTION)
            .and_then(|collection| collection.find_by_attributes(&attributes))
            .map(str::to_string)
    };
    if let Some(id) = existing {
        let state = vault.state()?;
        let item = state
            .item(DEFAULT_COLLECTION, &id)
            .ok_or_else(|| VaultError::ItemNotFound(id.clone()))?;
        return Ok(item.secret.clone());
    }

    let random: [u8; PORTAL_SECRET_LEN] = crypto::random_bytes()?;
    let secret = SecretBytes::new(random.to_vec());
    {
        let state = vault.state_mut()?;
        state.insert_item_with_secret(
            DEFAULT_COLLECTION,
            NewItem::new(app_id, attributes, secret.clone(), "application/octet-stream"),
        )?;
    }
    vault.save()?;
    Ok(secret)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::KdfParams;
    use crate::vault::DEFAULT_COLLECTION_LABEL;

    fn fast_params() -> KdfParams {
        KdfParams {
            m_cost: 8 * 1024,
            t_cost: 1,
            p_cost: 1,
        }
    }

    #[test]
    fn per_app_secret_is_stable_and_distinct_per_app() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vault");
        let mut vault = Vault::create_with_params(&path, b"pass", fast_params()).unwrap();

        let a1 = retrieve_or_create_secret(&mut vault, "org.example.AppA").unwrap();
        let a2 = retrieve_or_create_secret(&mut vault, "org.example.AppA").unwrap();
        let b1 = retrieve_or_create_secret(&mut vault, "org.example.AppB").unwrap();
        assert_eq!(a1.expose(), a2.expose());
        assert_eq!(a1.expose().len(), PORTAL_SECRET_LEN);
        assert_ne!(a1.expose(), b1.expose());

        // Reopen from disk: the secret is persisted, not regenerated.
        let mut reopened = Vault::open(&path, b"pass").unwrap();
        let reopened_a = retrieve_or_create_secret(&mut reopened, "org.example.AppA").unwrap();
        assert_eq!(reopened_a.expose(), a1.expose());

        let state = reopened.state().unwrap();
        let collection = state.collection(DEFAULT_COLLECTION).unwrap();
        assert_eq!(
            collection
                .items
                .values()
                .filter(|item| item.attributes == secret_attributes("org.example.AppA"))
                .count(),
            1
        );
        assert_eq!(
            collection.label,
            DEFAULT_COLLECTION_LABEL,
            "existing collection metadata must stay untouched"
        );
    }

    #[test]
    fn empty_app_id_is_rejected_and_locked_vault_fails() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vault");
        let mut vault = Vault::create_with_params(&path, b"pass", fast_params()).unwrap();
        assert!(retrieve_or_create_secret(&mut vault, "").is_err());
        vault.lock();
        let err = retrieve_or_create_secret(&mut vault, "org.example.AppA").unwrap_err();
        assert!(matches!(err, VaultError::Locked));
    }
}
