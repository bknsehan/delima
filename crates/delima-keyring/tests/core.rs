//! Core crypto / vault / backup / DH tests. Everything runs in temporary directories.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use delima_keyring::backup::{self, ConflictPolicy};
use delima_keyring::crypto::{self, BACKUP_MAGIC, KdfParams, NONCE_LEN, SALT_LEN, VAULT_MAGIC};
use delima_keyring::dh::{self, DhKeyPair};
use delima_keyring::vault::{DEFAULT_COLLECTION, SecretBytes, Vault, resolve_vault_dir};
use tempfile::tempdir;

fn fast_params() -> KdfParams {
    KdfParams {
        m_cost: 8 * 1024,
        t_cost: 1,
        p_cost: 1,
    }
}

fn attrs(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect()
}

fn create_vault(dir: &Path, passphrase: &[u8]) -> Vault {
    Vault::create_with_params(dir, passphrase, fast_params()).expect("create vault")
}

#[test]
fn crypto_aead_roundtrip_and_tamper() {
    let salt: [u8; SALT_LEN] = crypto::random_bytes().unwrap();
    let key = crypto::derive_key(b"passphrase", &salt, &fast_params()).unwrap();
    let nonce: [u8; NONCE_LEN] = crypto::random_bytes().unwrap();
    let ciphertext = crypto::seal(&key[..], &nonce, b"top secret", b"aad").unwrap();
    let plaintext = crypto::open(&key[..], &nonce, &ciphertext, b"aad").unwrap();
    assert_eq!(&plaintext[..], b"top secret");

    assert!(crypto::open(&key[..], &nonce, &ciphertext, b"wrong aad").is_err());
    let mut tampered = ciphertext.clone();
    tampered[0] ^= 0x01;
    assert!(crypto::open(&key[..], &nonce, &tampered, b"aad").is_err());
}

#[test]
fn envelope_rejects_wrong_magic_version_and_truncation() {
    let params = fast_params();
    let sealed =
        crypto::seal_with_passphrase(b"pw", b"payload", b"aad", VAULT_MAGIC, &params).unwrap();
    let header = crypto::parse_envelope_header(&sealed, VAULT_MAGIC).unwrap();
    assert_eq!(header.params, params);

    assert!(crypto::parse_envelope_header(&sealed, BACKUP_MAGIC).is_err());
    let mut bad_version = sealed.clone();
    bad_version[8] = 99;
    assert!(crypto::parse_envelope_header(&bad_version, VAULT_MAGIC).is_err());
    assert!(crypto::parse_envelope(&sealed[..sealed.len() - 1], VAULT_MAGIC).is_err());
    let mut trailing = sealed.clone();
    trailing.push(0);
    assert!(crypto::parse_envelope(&trailing, VAULT_MAGIC).is_err());

    let (opened, _) = crypto::open_with_passphrase(b"pw", &sealed, b"aad", VAULT_MAGIC).unwrap();
    assert_eq!(&opened[..], b"payload");
    assert!(crypto::open_with_passphrase(b"nope", &sealed, b"aad", VAULT_MAGIC).is_err());
    assert!(crypto::open_with_passphrase(b"pw", &sealed, b"other", VAULT_MAGIC).is_err());
}

#[test]
fn vault_roundtrip_permissions_and_no_plaintext_on_disk() {
    let dir = tempdir().unwrap();
    let vault_dir = dir.path().join("vault");
    let secret = b"chrome-safe-storage-secret-42";
    {
        let mut vault = create_vault(&vault_dir, b"alpha");
        vault
            .state_mut()
            .unwrap()
            .insert_item(
                DEFAULT_COLLECTION,
                "Chrome Safe Storage",
                attrs(&[
                    ("xdg:schema", "chrome_libsecret_os_crypt_password_v2"),
                    ("application", "chromium"),
                ]),
                secret.to_vec(),
                "text/plain",
            )
            .unwrap();
        vault.save().unwrap();
    }

    let path = Vault::vault_path(&vault_dir);
    let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "vault file must be 0600");
    let dir_mode = fs::metadata(&vault_dir).unwrap().permissions().mode() & 0o777;
    assert_eq!(dir_mode, 0o700, "vault directory must be 0700");

    let raw = fs::read(&path).unwrap();
    assert!(
        !raw.windows(secret.len()).any(|window| window == secret),
        "plaintext secret must not appear in the sealed file"
    );

    let vault = Vault::open(&vault_dir, b"alpha").unwrap();
    let item = vault
        .state()
        .unwrap()
        .collection(DEFAULT_COLLECTION)
        .unwrap()
        .items
        .values()
        .next()
        .unwrap();
    assert_eq!(item.secret.expose(), secret);
    assert_eq!(item.label, "Chrome Safe Storage");

    assert!(Vault::open(&vault_dir, b"wrong").is_err());
    assert_eq!(fs::read(&path).unwrap(), raw, "failed open must not mutate");

    // A tampered authentication tag is tamper evidence: it must fail even though `.bak`
    // exists, because the envelope parses and the AEAD rejects it.
    let mut tampered = raw.clone();
    let last = tampered.len() - 1;
    tampered[last] ^= 0x80;
    fs::write(&path, &tampered).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(
        Vault::open(&vault_dir, b"alpha").is_err(),
        "a bad AEAD tag must never be masked by .bak"
    );

    // Structural damage (truncated header, trailing junk) is what a crash leaves behind:
    // it is quarantined and `.bak` is promoted, so the vault stays usable.
    for mutate in [
        |bytes: &mut Vec<u8>| bytes.truncate(32),
        |bytes: &mut Vec<u8>| bytes.extend_from_slice(b"junk"),
    ] {
        let mut broken = raw.clone();
        mutate(&mut broken);
        fs::write(&path, &broken).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let recovered = Vault::open(&vault_dir, b"alpha")
            .expect("structural damage must recover from the rollback copy");
        // `.bak` is the previous generation: the vault before the last save.
        assert!(
            recovered
                .state()
                .unwrap()
                .collection(DEFAULT_COLLECTION)
                .is_some()
        );
        drop(recovered);
        assert_eq!(
            fs::read(vault_dir.join("vault.ckv.corrupt")).unwrap(),
            broken,
            "the damaged bytes must be preserved verbatim"
        );
    }
}

#[test]
fn vault_atomic_bak_recovery_and_tmp_cleanup() {
    let dir = tempdir().unwrap();
    let vault_dir = dir.path().join("vault");
    {
        let mut vault = create_vault(&vault_dir, b"alpha");
        let state = vault.state_mut().unwrap();
        state
            .insert_item(
                DEFAULT_COLLECTION,
                "one",
                BTreeMap::new(),
                b"one".to_vec(),
                "text/plain",
            )
            .unwrap();
        vault.save().unwrap();
        vault
            .state_mut()
            .unwrap()
            .insert_item(
                DEFAULT_COLLECTION,
                "two",
                BTreeMap::new(),
                b"two".to_vec(),
                "text/plain",
            )
            .unwrap();
        vault.save().unwrap();
    }
    let path = Vault::vault_path(&vault_dir);
    let tmp = vault_dir.join("vault.ckv.tmp");
    let bak = vault_dir.join("vault.ckv.bak");
    assert!(bak.exists(), "second save must leave a rollback copy");

    // A leftover .tmp is ignored and removed; the main file wins.
    fs::write(&tmp, b"garbage").unwrap();
    let vault = Vault::open(&vault_dir, b"alpha").unwrap();
    assert!(!tmp.exists(), "stale .tmp should be cleaned up");
    assert_eq!(
        vault
            .state()
            .unwrap()
            .collection(DEFAULT_COLLECTION)
            .unwrap()
            .items
            .len(),
        2
    );

    // Simulate loss of the main file: .bak is the rollback.
    fs::remove_file(&path).unwrap();
    let vault = Vault::open(&vault_dir, b"alpha").unwrap();
    assert!(path.exists(), "recovery must recreate the main file");
    let state = vault.state().unwrap();
    let labels: Vec<&str> = state
        .collection(DEFAULT_COLLECTION)
        .unwrap()
        .items
        .values()
        .map(|item| item.label.as_str())
        .collect();
    assert_eq!(labels, vec!["one"], "bak contains the previous generation");

    // A structurally damaged main file (what a crash leaves behind) is quarantined and
    // `.bak` is promoted; the damaged bytes are preserved next to it.
    fs::write(&path, b"corrupt").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    let recovered =
        Vault::open(&vault_dir, b"alpha").expect("structural damage recovers from .bak");
    assert_eq!(
        recovered
            .state()
            .unwrap()
            .collection(DEFAULT_COLLECTION)
            .unwrap()
            .items
            .len(),
        1
    );
    let quarantined = vault_dir.join("vault.ckv.corrupt");
    assert!(quarantined.exists(), "the damaged file must be preserved");
    assert_eq!(fs::read(&quarantined).unwrap(), b"corrupt");
    assert!(
        crypto::parse_envelope(&fs::read(&path).unwrap(), VAULT_MAGIC).is_ok(),
        "the promoted .bak must be a valid envelope"
    );
    drop(recovered);

    // A structurally valid but undecryptable envelope is tamper evidence, not damage:
    // `.bak` must not mask it.
    let good = fs::read(&path).unwrap();
    let mut tampered = good.clone();
    let last = tampered.len() - 1;
    tampered[last] ^= 0xff;
    fs::write(&path, &tampered).unwrap();
    assert!(
        Vault::open(&vault_dir, b"alpha").is_err(),
        "an authenticated-but-wrong envelope must be a hard error"
    );
    fs::write(&path, &good).unwrap();
}

#[test]
fn subset_attribute_search_and_collection_locking() {
    let dir = tempdir().unwrap();
    let vault_dir = dir.path().join("vault");
    let mut vault = create_vault(&vault_dir, b"alpha");
    let state = vault.state_mut().unwrap();
    state
        .insert_item(
            DEFAULT_COLLECTION,
            "Chrome Safe Storage",
            attrs(&[
                ("xdg:schema", "chrome_libsecret_os_crypt_password_v2"),
                ("application", "chromium"),
            ]),
            b"secret".to_vec(),
            "text/plain",
        )
        .unwrap();
    let work = state.create_collection("work", "Work").unwrap();
    state
        .insert_item(
            &work,
            "Database",
            attrs(&[("service", "db"), ("user", "alice")]),
            b"db-secret".to_vec(),
            "text/plain",
        )
        .unwrap();
    state.set_collection_locked(&work, true);

    let (unlocked, locked) = state.search(&attrs(&[("application", "chromium")]), None);
    assert_eq!(unlocked.len(), 1);
    assert!(locked.is_empty());
    let (unlocked, locked) = state.search(&attrs(&[("user", "alice")]), None);
    assert!(unlocked.is_empty());
    assert_eq!(locked.len(), 1);
    // Exact subset: the value must match, extra query keys must also match.
    assert!(
        state
            .search(
                &attrs(&[("application", "chromium"), ("missing", "x")]),
                None
            )
            .0
            .is_empty()
    );
    assert_eq!(state.search(&BTreeMap::new(), None).0.len(), 1);
    assert_eq!(state.search(&BTreeMap::new(), None).1.len(), 1);

    state.set_collection_locked(&work, false);
    vault.save().unwrap();
    let reopened = Vault::open(&vault_dir, b"alpha").unwrap();
    let state = reopened.state().unwrap();
    assert_eq!(
        state.resolve_name(DEFAULT_COLLECTION).as_deref(),
        Some("login")
    );
    assert_eq!(state.resolve_name("default").as_deref(), Some("login"));
    assert_eq!(state.search(&attrs(&[("user", "alice")]), None).0.len(), 1);
    assert!(!state.collection(&work).unwrap().locked);
}

#[test]
fn backup_roundtrip_into_vault_with_different_master_password() {
    let dir = tempdir().unwrap();
    let dir_a = dir.path().join("a");
    let dir_b = dir.path().join("b");
    let backup_path = dir.path().join("recovery.cherrykey");
    let backup_pass = b"backup-secret-999";
    let secret = b"chrome-safe-storage-secret-42";

    {
        let mut vault_a = create_vault(&dir_a, b"os-pass-alpha");
        vault_a
            .state_mut()
            .unwrap()
            .insert_item(
                DEFAULT_COLLECTION,
                "Chrome Safe Storage",
                attrs(&[
                    ("xdg:schema", "chrome_libsecret_os_crypt_password_v2"),
                    ("application", "chromium"),
                ]),
                secret.to_vec(),
                "text/plain",
            )
            .unwrap();
        vault_a.save().unwrap();
        backup::export_to_file(&vault_a, backup_pass, &backup_path, false).unwrap();
    }
    let mode = fs::metadata(&backup_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "backup must be 0600");
    let raw_backup = fs::read(&backup_path).unwrap();
    assert!(raw_backup.starts_with(BACKUP_MAGIC));
    assert!(
        !raw_backup
            .windows(secret.len())
            .any(|window| window == secret)
    );

    // Wrong backup passphrase and tampering fail without touching the target vault.
    let mut target = create_vault(&dir_b, b"os-pass-beta");
    let before = target
        .state()
        .unwrap()
        .collection(DEFAULT_COLLECTION)
        .unwrap()
        .items
        .len();
    assert!(
        backup::load_into_vault(
            &mut target,
            &backup_path,
            b"not-the-backup-pass",
            ConflictPolicy::Overwrite
        )
        .is_err()
    );
    assert_eq!(
        target
            .state()
            .unwrap()
            .collection(DEFAULT_COLLECTION)
            .unwrap()
            .items
            .len(),
        before
    );

    let tampered_path = dir.path().join("tampered.cherrykey");
    let mut tampered = raw_backup.clone();
    let last = tampered.len() - 1;
    tampered[last] ^= 0x40;
    fs::write(&tampered_path, &tampered).unwrap();
    assert!(
        backup::load_into_vault(
            &mut target,
            &tampered_path,
            backup_pass,
            ConflictPolicy::Overwrite
        )
        .is_err()
    );
    assert_eq!(
        target
            .state()
            .unwrap()
            .collection(DEFAULT_COLLECTION)
            .unwrap()
            .items
            .len(),
        before
    );

    let report = backup::load_into_vault(
        &mut target,
        &backup_path,
        backup_pass,
        ConflictPolicy::Overwrite,
    )
    .unwrap();
    assert_eq!(report.items_inserted, 1);

    // The target vault is still protected by its own (different) master passphrase.
    drop(target);
    let target = Vault::open(&dir_b, b"os-pass-beta").unwrap();
    let (unlocked, _) = target
        .state()
        .unwrap()
        .search(&attrs(&[("application", "chromium")]), None);
    assert_eq!(unlocked.len(), 1);
    let item = target
        .state()
        .unwrap()
        .item(&unlocked[0].collection, &unlocked[0].item_id)
        .unwrap();
    assert_eq!(item.secret.expose(), secret);
    assert!(Vault::open(&dir_b, b"os-pass-alpha").is_err());
}

#[test]
fn backup_conflict_policies() {
    let dir = tempdir().unwrap();
    let source_dir = dir.path().join("source");
    let backup_path = dir.path().join("conflict.cherrykey");
    let backup_pass = b"backup-pass";

    {
        let mut source = create_vault(&source_dir, b"source-master");
        source
            .state_mut()
            .unwrap()
            .insert_item(
                DEFAULT_COLLECTION,
                "Chrome Safe Storage",
                attrs(&[("application", "chromium")]),
                b"source-secret".to_vec(),
                "text/plain",
            )
            .unwrap();
        source.save().unwrap();
        backup::export_to_file(&source, backup_pass, &backup_path, false).unwrap();
    }

    let make_target = |tag: &str| -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempdir().unwrap();
        let vault_dir = dir.path().join(tag);
        let mut target = create_vault(&vault_dir, b"target-master");
        let state = target.state_mut().unwrap();
        state
            .insert_item(
                DEFAULT_COLLECTION,
                "Chrome Safe Storage",
                attrs(&[("application", "chromium")]),
                b"target-secret".to_vec(),
                "text/plain",
            )
            .unwrap();
        state
            .insert_item(
                DEFAULT_COLLECTION,
                "Extra",
                attrs(&[("extra", "yes")]),
                b"extra-secret".to_vec(),
                "text/plain",
            )
            .unwrap();
        target.save().unwrap();
        (dir, vault_dir)
    };

    let (_keep, vault_dir) = make_target("skip");
    let mut target = Vault::open(&vault_dir, b"target-master").unwrap();
    let report = backup::load_into_vault(
        &mut target,
        &backup_path,
        backup_pass,
        ConflictPolicy::SkipExisting,
    )
    .unwrap();
    assert_eq!(report.items_skipped, 1);
    let state = target.state().unwrap();
    let item = state
        .collection(DEFAULT_COLLECTION)
        .unwrap()
        .find_by_attributes(&attrs(&[("application", "chromium")]))
        .unwrap();
    assert_eq!(
        state
            .item(DEFAULT_COLLECTION, item)
            .unwrap()
            .secret
            .expose(),
        b"target-secret"
    );
    drop(target);

    let (_keep, vault_dir) = make_target("overwrite");
    let mut target = Vault::open(&vault_dir, b"target-master").unwrap();
    let report = backup::load_into_vault(
        &mut target,
        &backup_path,
        backup_pass,
        ConflictPolicy::Overwrite,
    )
    .unwrap();
    assert_eq!(report.items_updated, 1);
    let state = target.state().unwrap();
    let item = state
        .collection(DEFAULT_COLLECTION)
        .unwrap()
        .find_by_attributes(&attrs(&[("application", "chromium")]))
        .unwrap();
    assert_eq!(
        state
            .item(DEFAULT_COLLECTION, item)
            .unwrap()
            .secret
            .expose(),
        b"source-secret"
    );
    assert_eq!(
        state.collection(DEFAULT_COLLECTION).unwrap().items.len(),
        2,
        "overwrite keeps unrelated items"
    );
    drop(target);

    let (_keep, vault_dir) = make_target("replace");
    let mut target = Vault::open(&vault_dir, b"target-master").unwrap();
    let report = backup::load_into_vault(
        &mut target,
        &backup_path,
        backup_pass,
        ConflictPolicy::Replace,
    )
    .unwrap();
    assert_eq!(report.items_replaced, 2);
    assert_eq!(report.items_inserted, 1);
    let state = target.state().unwrap();
    assert_eq!(state.collection(DEFAULT_COLLECTION).unwrap().items.len(), 1);
}

#[test]
fn dh_ietf1024_handshake_and_aes_session_roundtrip() {
    let alice = DhKeyPair::generate().unwrap();
    let bob = DhKeyPair::generate().unwrap();
    assert_eq!(alice.public_bytes().len(), dh::DH_GROUP_BYTES);
    assert_eq!(bob.public_bytes().len(), dh::DH_GROUP_BYTES);

    let key_a = alice.derive_session_key(bob.public_bytes()).unwrap();
    let key_b = bob.derive_session_key(alice.public_bytes()).unwrap();
    assert_eq!(&key_a[..], &key_b[..]);

    for plaintext in [b"".as_slice(), b"x", b"exactly-16-bytes", &[0u8; 64]] {
        let (iv, ciphertext) = dh::encrypt_secret(&key_a, plaintext).unwrap();
        assert_eq!(iv.len(), 16);
        assert_eq!(ciphertext.len() % 16, 0);
        let decrypted = dh::decrypt_secret(&key_b, &iv, &ciphertext).unwrap();
        assert_eq!(&decrypted[..], plaintext);
    }

    let wrong = DhKeyPair::generate().unwrap();
    let wrong_key = wrong.derive_session_key(bob.public_bytes()).unwrap();
    let (iv, ciphertext) = dh::encrypt_secret(&key_a, b"secret").unwrap();
    assert!(dh::decrypt_secret(&wrong_key, &iv, &ciphertext).is_err());
    assert!(dh::decrypt_secret(&key_b, b"short", &ciphertext).is_err());
    assert!(dh::decrypt_secret(&key_b, &iv, &ciphertext[..4]).is_err());
    assert!(alice.derive_session_key(b"").is_err());
    assert!(alice.derive_session_key(&[0u8; 4]).is_err());
}

#[test]
fn default_keyring_directory_is_refused_without_explicit_opt_in() {
    assert!(
        resolve_vault_dir(None, false).is_err(),
        "omitting --vault-dir/DELIMA_KEYRING_DIR must fail"
    );
    let dir = tempdir().unwrap();
    let isolated = dir.path().join("isolated");
    assert!(resolve_vault_dir(Some(&isolated), false).is_ok());
    assert!(resolve_vault_dir(Some(&isolated), true).is_ok());
}

#[test]
fn secret_bytes_zeroizing_wrapper_roundtrips_json() {
    let original = SecretBytes::new(b"abc".to_vec());
    let json = serde_json::to_vec(&original).unwrap();
    assert!(!json.windows(3).any(|w| w == b"abc"));
    let decoded: SecretBytes = serde_json::from_slice(&json).unwrap();
    assert_eq!(decoded.expose(), b"abc");
    assert!(format!("{decoded:?}").contains("redacted"));
}
