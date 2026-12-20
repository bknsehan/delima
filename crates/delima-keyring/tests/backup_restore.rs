//! Backup/restore foundation tests for the staged DELIMA Keyring implementation.
//!
//! Every vault, backup and passphrase is synthetic and lives inside a `tempdir`. The
//! tests never touch the real keyring directory, session bus, PAM config, or user files.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use delima_keyring::backup::{self, BackupError, ConflictPolicy};
use delima_keyring::crypto::{self, BACKUP_MAGIC, CryptoError, ENVELOPE_HEADER_LEN, KdfParams};
use delima_keyring::vault::{DEFAULT_COLLECTION, Vault};
use tempfile::{TempDir, tempdir};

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

fn insert(
    vault: &mut Vault,
    collection: &str,
    label: &str,
    attrs: &[(&str, &str)],
    secret: &[u8],
) -> String {
    vault
        .state_mut()
        .unwrap()
        .insert_item(
            collection,
            label,
            attrs_to_map(attrs),
            secret.to_vec(),
            "text/plain",
        )
        .unwrap()
}

fn attrs_to_map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    attrs(pairs)
}

fn item_secret<'a>(vault: &'a Vault, collection: &str, label: &str) -> &'a [u8] {
    let state = vault.state().unwrap();
    let collection = state.collection(collection).expect("collection");
    let item = collection
        .items
        .values()
        .find(|item| item.label == label)
        .expect("item");
    item.secret.expose()
}

fn dir_names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn temp_entries_with_prefix(dir: &Path, prefix: &str) -> Vec<String> {
    dir_names(dir)
        .into_iter()
        .filter(|name| name.starts_with(prefix))
        .collect()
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

struct TestEnv {
    _work: TempDir,
    home: PathBuf,
    xdg: PathBuf,
    config: PathBuf,
}

impl TestEnv {
    fn new() -> Self {
        let work = tempdir().unwrap();
        let home = work.path().join("home");
        let xdg = work.path().join("xdg");
        let config = work.path().join("config");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&xdg).unwrap();
        fs::create_dir_all(&config).unwrap();
        Self {
            _work: work,
            home,
            xdg,
            config,
        }
    }

    fn apply(&self, command: &mut Command) {
        command
            .env("HOME", &self.home)
            .env("XDG_DATA_HOME", &self.xdg)
            .env("XDG_CONFIG_HOME", &self.config)
            .env_remove("DELIMA_KEYRING_DIR")
            .env_remove("DELIMA_KEYRING_PASSPHRASE")
            .env_remove("DELIMA_KEYRING_NEW_PASSPHRASE")
            .env_remove("DELIMA_KEYRING_BACKUP_PASSPHRASE");
    }

    fn path(&self, name: &str) -> PathBuf {
        self._work.path().join(name)
    }
}

fn cli_command(env: &TestEnv, vault: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_delima-keyring"));
    command.arg("--vault-dir").arg(vault).args(args);
    env.apply(&mut command);
    command
}

fn run_cli(
    env: &TestEnv,
    vault: &Path,
    args: &[&str],
    vars: &[(&str, &str)],
    stdin: Option<&str>,
) -> Output {
    let mut command = cli_command(env, vault, args);
    for (key, value) in vars {
        command.env(key, value);
    }
    command
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().expect("spawn delima-keyring");
    if let Some(text) = stdin {
        child
            .stdin
            .take()
            .expect("CLI stdin")
            .write_all(text.as_bytes())
            .expect("write CLI stdin");
    }
    child.wait_with_output().expect("wait for CLI")
}

/// Run the CLI with passphrase bytes handed over on inherited file descriptors, never in
/// argv or the environment.
fn run_cli_with_fds(
    env: &TestEnv,
    vault: &Path,
    args: &[&str],
    fd_inputs: &[(i32, &[u8])],
) -> Output {
    let mut command = cli_command(env, vault, args);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let inputs: Vec<(i32, Vec<u8>)> = fd_inputs
        .iter()
        .map(|(fd, data)| (*fd, data.to_vec()))
        .collect();
    pam_delima_keyring::test_support::run_with_fds(command, &inputs)
        .expect("run delima-keyring with fds")
}

// ---------------------------------------------------------------------------
// Shared preview/commit rules, skip-existing preservation, explicit overwrite/replace
// ---------------------------------------------------------------------------

#[test]
fn preview_and_commit_share_rules_and_skip_preserves_target_state() {
    let root = tempdir().unwrap();
    let source_dir = root.path().join("source");
    let backup_path = root.path().join("rules.cherrykey");
    let backup_pass = b"backup-pass";

    {
        let mut source = create_vault(&source_dir, b"source-master");
        {
            let state = source.state_mut().unwrap();
            let login = state.collections.get_mut(DEFAULT_COLLECTION).unwrap();
            login.label = "Source Login".to_string();
            login.locked = false;
            login.created = 1000;
            login.modified = 1001;
        }
        insert(
            &mut source,
            DEFAULT_COLLECTION,
            "shared",
            &[("application", "chromium")],
            b"source-shared",
        );
        insert(
            &mut source,
            DEFAULT_COLLECTION,
            "source-new",
            &[("application", "new")],
            b"source-new",
        );
        {
            let state = source.state_mut().unwrap();
            let work = state.create_collection("work", "Source Work").unwrap();
            let collection = state.collections.get_mut(&work).unwrap();
            collection.locked = true;
            collection.created = 2000;
            collection.modified = 2001;
            state
                .aliases
                .insert("extra".to_string(), "login".to_string());
            state.aliases.insert("workalias".to_string(), work.clone());
        }
        insert(
            &mut source,
            "work",
            "work-new",
            &[("work", "new")],
            b"work-new",
        );
        source.save().unwrap();
        backup::export_to_file(&source, backup_pass, &backup_path, false).unwrap();
    }

    let policies = [
        (ConflictPolicy::SkipExisting, "skip"),
        (ConflictPolicy::Overwrite, "overwrite"),
        (ConflictPolicy::Replace, "replace"),
    ];
    for (policy, tag) in policies {
        let target_dir = root.path().join(format!("target-{tag}"));
        let mut target = create_vault(&target_dir, b"target-master");
        {
            let state = target.state_mut().unwrap();
            let login = state.collections.get_mut(DEFAULT_COLLECTION).unwrap();
            login.label = "Target Login".to_string();
            login.locked = true;
            login.created = 3000;
            login.modified = 3001;
            state
                .aliases
                .insert("workalias".to_string(), "login".to_string());
        }
        let shared_id = insert(
            &mut target,
            DEFAULT_COLLECTION,
            "shared",
            &[("application", "chromium")],
            b"target-shared",
        );
        insert(
            &mut target,
            DEFAULT_COLLECTION,
            "keep",
            &[("application", "keep")],
            b"keep",
        );
        {
            let state = target.state_mut().unwrap();
            let work = state.create_collection("work", "Target Work").unwrap();
            let collection = state.collections.get_mut(&work).unwrap();
            collection.locked = false;
            collection.created = 4000;
            collection.modified = 4001;
        }
        insert(
            &mut target,
            "work",
            "keep-work",
            &[("work", "keep")],
            b"keep-work",
        );
        target.save().unwrap();
        let before_bytes = fs::read(Vault::vault_path(&target_dir)).unwrap();
        let before_names = dir_names(&target_dir);

        let preview_report =
            backup::preview_into_vault(&target, &backup_path, backup_pass, policy).unwrap();
        assert_eq!(
            fs::read(Vault::vault_path(&target_dir)).unwrap(),
            before_bytes,
            "{tag}: preview must not rewrite the target vault"
        );
        assert_eq!(
            dir_names(&target_dir),
            before_names,
            "{tag}: preview must not create or remove files in the target directory"
        );
        assert_eq!(
            preview_report,
            backup::preview_into_vault(&target, &backup_path, backup_pass, policy).unwrap(),
            "{tag}: preview must be repeatable"
        );

        let commit_report =
            backup::load_into_vault(&mut target, &backup_path, backup_pass, policy).unwrap();
        assert_eq!(
            preview_report, commit_report,
            "{tag}: preview and commit reports must match"
        );

        match policy {
            ConflictPolicy::SkipExisting => {
                assert_eq!(preview_report.collections_existing, 2);
                assert_eq!(preview_report.collections_created, 0);
                assert_eq!(preview_report.items_inserted, 2);
                assert_eq!(preview_report.items_skipped, 1);
                assert_eq!(preview_report.items_updated, 0);
                assert_eq!(preview_report.items_replaced, 0);
                assert_eq!(preview_report.items_conflicted, 1);
                assert_eq!(preview_report.aliases_added, 1);

                let state = target.state().unwrap();
                let login = state.collection(DEFAULT_COLLECTION).unwrap();
                assert_eq!(login.label, "Target Login");
                assert!(login.locked, "skip must preserve target lock state");
                assert_eq!(login.created, 3000);
                let work = state.collection("work").unwrap();
                assert_eq!(work.label, "Target Work");
                assert!(!work.locked);
                assert_eq!(work.created, 4000);
                assert_eq!(
                    state.aliases.get("workalias").map(String::as_str),
                    Some("login"),
                    "skip must preserve existing aliases"
                );
                assert_eq!(
                    state.aliases.get("extra").map(String::as_str),
                    Some("login")
                );
                assert_eq!(
                    state
                        .item(DEFAULT_COLLECTION, &shared_id)
                        .unwrap()
                        .secret
                        .expose(),
                    b"target-shared"
                );
                assert_eq!(item_secret(&target, DEFAULT_COLLECTION, "keep"), b"keep");
                assert_eq!(item_secret(&target, "work", "keep-work"), b"keep-work");
                assert_eq!(
                    item_secret(&target, DEFAULT_COLLECTION, "source-new"),
                    b"source-new"
                );
                assert_eq!(item_secret(&target, "work", "work-new"), b"work-new");
            }
            ConflictPolicy::Overwrite => {
                assert_eq!(preview_report.collections_existing, 2);
                assert_eq!(preview_report.items_inserted, 2);
                assert_eq!(preview_report.items_updated, 1);
                assert_eq!(preview_report.items_skipped, 0);
                assert_eq!(preview_report.items_replaced, 0);
                assert_eq!(preview_report.items_conflicted, 1);
                let state = target.state().unwrap();
                let login = state.collection(DEFAULT_COLLECTION).unwrap();
                assert_eq!(login.label, "Source Login");
                assert!(!login.locked);
                let work = state.collection("work").unwrap();
                assert_eq!(work.label, "Source Work");
                assert!(work.locked);
                assert_eq!(
                    state
                        .item(DEFAULT_COLLECTION, &shared_id)
                        .unwrap()
                        .secret
                        .expose(),
                    b"source-shared",
                    "overwrite keeps the existing item id but replaces the secret"
                );
                assert_eq!(item_secret(&target, DEFAULT_COLLECTION, "keep"), b"keep");
                assert_eq!(item_secret(&target, "work", "keep-work"), b"keep-work");
                assert_eq!(item_secret(&target, "work", "work-new"), b"work-new");
            }
            ConflictPolicy::Replace => {
                assert_eq!(preview_report.collections_existing, 2);
                assert_eq!(preview_report.items_inserted, 3);
                assert_eq!(preview_report.items_updated, 0);
                assert_eq!(preview_report.items_skipped, 0);
                assert_eq!(preview_report.items_replaced, 3);
                assert_eq!(preview_report.items_conflicted, 3);
                let state = target.state().unwrap();
                let login = state.collection(DEFAULT_COLLECTION).unwrap();
                assert_eq!(login.label, "Source Login");
                assert!(!login.locked);
                assert_eq!(
                    login.items.len(),
                    2,
                    "replace clears target-only items in replaced collections"
                );
                assert!(login.items.values().all(|item| item.label != "keep"));
                let work = state.collection("work").unwrap();
                assert_eq!(work.label, "Source Work");
                assert!(work.locked);
                assert_eq!(work.items.len(), 1);
                assert!(work.items.values().all(|item| item.label == "work-new"));
                assert_eq!(
                    state.aliases.get("workalias").map(String::as_str),
                    Some("login"),
                    "even replace preserves existing aliases"
                );
                assert_eq!(
                    state.aliases.get("extra").map(String::as_str),
                    Some("login")
                );
            }
        }

        // Reopen from disk to prove the commit was persisted.
        let reopened = Vault::open(&target_dir, b"target-master").unwrap();
        match policy {
            ConflictPolicy::SkipExisting => {
                assert_eq!(
                    item_secret(&reopened, DEFAULT_COLLECTION, "shared"),
                    b"target-shared"
                );
                assert_eq!(item_secret(&reopened, DEFAULT_COLLECTION, "keep"), b"keep");
            }
            ConflictPolicy::Overwrite => {
                assert_eq!(
                    item_secret(&reopened, DEFAULT_COLLECTION, "shared"),
                    b"source-shared"
                );
                assert_eq!(item_secret(&reopened, DEFAULT_COLLECTION, "keep"), b"keep");
            }
            ConflictPolicy::Replace => {
                assert_eq!(
                    item_secret(&reopened, DEFAULT_COLLECTION, "shared"),
                    b"source-shared"
                );
                assert_eq!(
                    reopened
                        .state()
                        .unwrap()
                        .collection(DEFAULT_COLLECTION)
                        .unwrap()
                        .items
                        .len(),
                    2
                );
            }
        }
    }
}

// ---------------------------------------------------------------------------
// CLI restore-to-empty, populated target, repeated merge, preview summary counts
// ---------------------------------------------------------------------------

#[test]
fn cli_restore_to_empty_populated_repeated_merges_and_preview_summary() {
    let env = TestEnv::new();
    let source = env.path("source-vault");
    let target_empty = env.path("target-empty");
    let target_populated = env.path("target-populated");
    let backup_path = env.path("cli-backup.cherrykey");
    let backup_str = backup_path.to_str().unwrap();

    let pass_a = "source-master-pass";
    let pass_b = "empty-target-pass";
    let pass_c = "populated-target-pass";
    let backup_pass = "backup-cli-pass";
    let source_secret_a = "source-secret-alpha-77";
    let source_secret_b = "source-secret-beta-88";
    let target_secret = "target-secret-keep-99";

    assert_success(
        &run_cli(
            &env,
            &source,
            &["init"],
            &[("DELIMA_KEYRING_PASSPHRASE", pass_a)],
            None,
        ),
        "init source",
    );
    assert_success(
        &run_cli(
            &env,
            &source,
            &[
                "store",
                "--label",
                "Chrome Safe Storage",
                "--attribute",
                "application=chromium",
                "--attribute",
                "xdg:schema=chrome_libsecret_os_crypt_password_v2",
            ],
            &[("DELIMA_KEYRING_PASSPHRASE", pass_a)],
            Some(&format!("{source_secret_a}\n")),
        ),
        "store source A",
    );
    assert_success(
        &run_cli(
            &env,
            &source,
            &[
                "store",
                "--label",
                "Second",
                "--attribute",
                "service=second",
            ],
            &[("DELIMA_KEYRING_PASSPHRASE", pass_a)],
            Some(&format!("{source_secret_b}\n")),
        ),
        "store source B",
    );
    assert_success(
        &run_cli(
            &env,
            &source,
            &["export", "--output", backup_str],
            &[
                ("DELIMA_KEYRING_PASSPHRASE", pass_a),
                ("DELIMA_KEYRING_BACKUP_PASSPHRASE", backup_pass),
            ],
            None,
        ),
        "export source",
    );

    // Restore into a fresh vault (empty target).
    assert_success(
        &run_cli(
            &env,
            &target_empty,
            &["init"],
            &[("DELIMA_KEYRING_PASSPHRASE", pass_b)],
            None,
        ),
        "init empty target",
    );
    let before_bytes = fs::read(Vault::vault_path(&target_empty)).unwrap();
    let before_names = dir_names(&target_empty);
    let preview = run_cli(
        &env,
        &target_empty,
        &["preview", "--input", backup_str],
        &[
            ("DELIMA_KEYRING_PASSPHRASE", pass_b),
            ("DELIMA_KEYRING_BACKUP_PASSPHRASE", backup_pass),
        ],
        None,
    );
    assert_success(&preview, "preview into empty target");
    let preview_text = String::from_utf8_lossy(&preview.stdout);
    assert!(
        preview_text.contains("policy skip-existing"),
        "{preview_text}"
    );
    assert!(preview_text.contains("inserted=2"), "{preview_text}");
    assert!(preview_text.contains("conflicts=0"), "{preview_text}");
    assert!(
        !preview_text.contains(source_secret_a) && !preview_text.contains(source_secret_b),
        "preview summary must expose counts, not secret values: {preview_text}"
    );
    assert_eq!(
        fs::read(Vault::vault_path(&target_empty)).unwrap(),
        before_bytes,
        "preview must not mutate the target vault"
    );
    assert_eq!(dir_names(&target_empty), before_names);
    let loaded = run_cli(
        &env,
        &target_empty,
        &["load", "--input", backup_str],
        &[
            ("DELIMA_KEYRING_PASSPHRASE", pass_b),
            ("DELIMA_KEYRING_BACKUP_PASSPHRASE", backup_pass),
        ],
        None,
    );
    assert_success(&loaded, "load into empty target");
    let loaded_text = String::from_utf8_lossy(&loaded.stdout);
    assert!(
        loaded_text.contains("policy skip-existing"),
        "{loaded_text}"
    );
    assert!(
        loaded_text.contains("inserted=2") && loaded_text.contains("conflicts=0"),
        "{loaded_text}"
    );
    let search = run_cli(
        &env,
        &target_empty,
        &[
            "search",
            "--attribute",
            "application=chromium",
            "--show-secrets",
        ],
        &[("DELIMA_KEYRING_PASSPHRASE", pass_b)],
        None,
    );
    assert_success(&search, "search restored empty target");
    assert!(
        String::from_utf8_lossy(&search.stdout).contains(source_secret_a),
        "restored secret must be readable"
    );

    // Restore into a populated vault and repeat the merge twice.
    assert_success(
        &run_cli(
            &env,
            &target_populated,
            &["init"],
            &[("DELIMA_KEYRING_PASSPHRASE", pass_c)],
            None,
        ),
        "init populated target",
    );
    assert_success(
        &run_cli(
            &env,
            &target_populated,
            &[
                "store",
                "--label",
                "Chrome Safe Storage",
                "--attribute",
                "application=chromium",
                "--attribute",
                "xdg:schema=chrome_libsecret_os_crypt_password_v2",
            ],
            &[("DELIMA_KEYRING_PASSPHRASE", pass_c)],
            Some(&format!("{target_secret}\n")),
        ),
        "store populated target",
    );
    let preview_populated = run_cli(
        &env,
        &target_populated,
        &["preview", "--input", backup_str],
        &[
            ("DELIMA_KEYRING_PASSPHRASE", pass_c),
            ("DELIMA_KEYRING_BACKUP_PASSPHRASE", backup_pass),
        ],
        None,
    );
    assert_success(&preview_populated, "preview populated");
    let text = String::from_utf8_lossy(&preview_populated.stdout);
    assert!(
        text.contains("skipped=1") && text.contains("inserted=1") && text.contains("conflicts=1"),
        "{text}"
    );
    let first_merge = run_cli(
        &env,
        &target_populated,
        &["load", "--input", backup_str],
        &[
            ("DELIMA_KEYRING_PASSPHRASE", pass_c),
            ("DELIMA_KEYRING_BACKUP_PASSPHRASE", backup_pass),
        ],
        None,
    );
    assert_success(&first_merge, "first merge");
    let first_text = String::from_utf8_lossy(&first_merge.stdout);
    assert!(
        first_text.contains("skipped=1")
            && first_text.contains("inserted=1")
            && first_text.contains("conflicts=1"),
        "{first_text}"
    );
    let conflict_search = run_cli(
        &env,
        &target_populated,
        &[
            "search",
            "--attribute",
            "application=chromium",
            "--show-secrets",
        ],
        &[("DELIMA_KEYRING_PASSPHRASE", pass_c)],
        None,
    );
    assert_success(&conflict_search, "search conflict secret");
    let conflict_text = String::from_utf8_lossy(&conflict_search.stdout);
    assert!(conflict_text.contains(target_secret), "{conflict_text}");
    assert!(!conflict_text.contains(source_secret_a), "{conflict_text}");

    let second_preview = run_cli(
        &env,
        &target_populated,
        &["preview", "--input", backup_str],
        &[
            ("DELIMA_KEYRING_PASSPHRASE", pass_c),
            ("DELIMA_KEYRING_BACKUP_PASSPHRASE", backup_pass),
        ],
        None,
    );
    assert_success(&second_preview, "second preview");
    let second_preview_text = String::from_utf8_lossy(&second_preview.stdout);
    assert!(
        second_preview_text.contains("skipped=2")
            && second_preview_text.contains("inserted=0")
            && second_preview_text.contains("conflicts=2"),
        "{second_preview_text}"
    );
    let second_merge = run_cli(
        &env,
        &target_populated,
        &["load", "--input", backup_str],
        &[
            ("DELIMA_KEYRING_PASSPHRASE", pass_c),
            ("DELIMA_KEYRING_BACKUP_PASSPHRASE", backup_pass),
        ],
        None,
    );
    assert_success(&second_merge, "second merge");
    let second_merge_text = String::from_utf8_lossy(&second_merge.stdout);
    assert!(
        second_merge_text.contains("skipped=2")
            && second_merge_text.contains("inserted=0")
            && second_merge_text.contains("conflicts=2"),
        "{second_merge_text}"
    );
    let list = run_cli(
        &env,
        &target_populated,
        &["list"],
        &[("DELIMA_KEYRING_PASSPHRASE", pass_c)],
        None,
    );
    assert_success(&list, "list after repeated merge");
    let list_text = String::from_utf8_lossy(&list.stdout);
    assert!(
        list_text.matches("  item ").count() == 2,
        "repeated merges must not duplicate items:\n{list_text}"
    );
}

// ---------------------------------------------------------------------------
// Input bounds, tamper/truncation, collisions, permissions, failed-save rollback
// ---------------------------------------------------------------------------

fn assert_import_rejected_unchanged(
    vault: &mut Vault,
    path: &Path,
    pass: &[u8],
    vault_path: &Path,
    before_bytes: &[u8],
) {
    let result = backup::load_into_vault(vault, path, pass, ConflictPolicy::SkipExisting);
    assert!(result.is_err(), "import should have been rejected");
    assert_eq!(
        fs::read(vault_path).unwrap(),
        before_bytes,
        "rejected import must not change the target vault bytes"
    );
    let state = vault.state().unwrap();
    assert_eq!(
        state.collection(DEFAULT_COLLECTION).unwrap().items.len(),
        1,
        "rejected import must not mutate target state"
    );
    assert_eq!(item_secret(vault, DEFAULT_COLLECTION, "keep"), b"keep");
}

#[test]
fn backup_rejects_bad_inputs_before_kdf_and_export_is_collision_safe() {
    let root = tempdir().unwrap();
    let source_dir = root.path().join("source");
    let backup_path = root.path().join("valid.cherrykey");
    let backup_pass = b"backup-pass";

    {
        let mut source = create_vault(&source_dir, b"source-master");
        insert(
            &mut source,
            DEFAULT_COLLECTION,
            "Source",
            &[("app", "source")],
            b"source-secret",
        );
        source.save().unwrap();
        backup::export_to_file(&source, backup_pass, &backup_path, false).unwrap();
    }
    let raw = fs::read(&backup_path).unwrap();
    assert!(raw.starts_with(BACKUP_MAGIC));
    assert_eq!(&raw[0..8], b"CHRYKBK\0");
    assert_eq!(raw[8], 1, "envelope version stays 1");
    let (_, declared_len) =
        crypto::parse_envelope_prefix(&raw[..ENVELOPE_HEADER_LEN], BACKUP_MAGIC).unwrap();
    assert_eq!(declared_len, raw.len());

    let target_dir = root.path().join("target");
    let mut target = create_vault(&target_dir, b"target-master");
    insert(
        &mut target,
        DEFAULT_COLLECTION,
        "keep",
        &[("application", "keep")],
        b"keep",
    );
    target.save().unwrap();
    let target_path = Vault::vault_path(&target_dir);
    let target_before = fs::read(&target_path).unwrap();

    // Wrong passphrase on a valid file.
    assert_import_rejected_unchanged(
        &mut target,
        &backup_path,
        b"wrong-backup-pass",
        &target_path,
        &target_before,
    );

    // Tampered authentication tag.
    let tampered_path = root.path().join("tampered.cherrykey");
    let mut tampered = raw.clone();
    *tampered.last_mut().unwrap() ^= 0x01;
    fs::write(&tampered_path, &tampered).unwrap();
    assert_import_rejected_unchanged(
        &mut target,
        &tampered_path,
        backup_pass,
        &target_path,
        &target_before,
    );
    assert!(
        matches!(
            backup::read_payload(&tampered_path, backup_pass),
            Err(BackupError::Crypto(CryptoError::Decrypt))
        ),
        "wrong tag must be an authentication failure"
    );

    // Truncated header, truncated body, trailing bytes, empty file.
    let cases: [(&str, Vec<u8>); 4] = [
        ("trunc-header", raw[..20].to_vec()),
        ("trunc-body", raw[..raw.len() - 1].to_vec()),
        ("trailing", {
            let mut bytes = raw.clone();
            bytes.extend_from_slice(b"junk");
            bytes
        }),
        ("empty", Vec::new()),
    ];
    for (name, bytes) in cases {
        let path = root.path().join(format!("{name}.cherrykey"));
        fs::write(&path, &bytes).unwrap();
        assert!(
            backup::read_payload(&path, backup_pass).is_err(),
            "{name} must be rejected"
        );
        assert_import_rejected_unchanged(
            &mut target,
            &path,
            backup_pass,
            &target_path,
            &target_before,
        );
    }

    // Header declares a length that does not match the file length.
    let mismatch_path = root.path().join("length-mismatch.cherrykey");
    let mut mismatch = raw.clone();
    mismatch[62..70].copy_from_slice(&0u64.to_le_bytes());
    fs::write(&mismatch_path, &mismatch).unwrap();
    assert_import_rejected_unchanged(
        &mut target,
        &mismatch_path,
        backup_pass,
        &target_path,
        &target_before,
    );

    // Sparse oversized file: rejected from metadata and header bounds, no big read.
    let sparse_path = root.path().join("sparse.cherrykey");
    let sparse_file = File::create(&sparse_path).unwrap();
    sparse_file.set_len(1024 * 1024 * 1024).unwrap();
    assert!(matches!(
        backup::read_payload(&sparse_path, backup_pass),
        Err(BackupError::Crypto(CryptoError::TooLarge))
    ));

    // Hostile KDF header (valid generic Argon2 range but above the import ceiling) must
    // be rejected as InvalidKdfParams before deriving a key or attempting AEAD.
    let hostile_path = root.path().join("hostile-kdf.cherrykey");
    let mut hostile = raw.clone();
    hostile[10..14].copy_from_slice(&300_000u32.to_le_bytes());
    fs::write(&hostile_path, &hostile).unwrap();
    let started = std::time::Instant::now();
    let hostile_err = backup::read_payload(&hostile_path, backup_pass).unwrap_err();
    assert!(
        matches!(
            hostile_err,
            BackupError::Crypto(CryptoError::InvalidKdfParams)
        ),
        "unexpected hostile-KDF error: {hostile_err:?}"
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(2),
        "hostile KDF must be rejected before expensive work"
    );
    assert_import_rejected_unchanged(
        &mut target,
        &hostile_path,
        backup_pass,
        &target_path,
        &target_before,
    );

    // Authenticated context and payload identifiers are strict.
    let wrong_aad = crypto::seal_with_passphrase(
        backup_pass,
        br#"{"format":"cherry-keyring-backup","version":1,"created":0,"collections":[]}"#,
        b"cherry-keyring/backup/v2",
        BACKUP_MAGIC,
        &KdfParams {
            m_cost: 8 * 1024,
            t_cost: 1,
            p_cost: 1,
        },
    )
    .unwrap();
    assert!(matches!(
        backup::decrypt_payload(&wrong_aad, backup_pass),
        Err(BackupError::Crypto(CryptoError::Decrypt))
    ));
    let wrong_version = crypto::seal_with_passphrase(
        backup_pass,
        br#"{"format":"cherry-keyring-backup","version":2,"created":0,"collections":[]}"#,
        b"cherry-keyring/backup/v1",
        BACKUP_MAGIC,
        &KdfParams {
            m_cost: 8 * 1024,
            t_cost: 1,
            p_cost: 1,
        },
    )
    .unwrap();
    assert!(matches!(
        backup::decrypt_payload(&wrong_version, backup_pass),
        Err(BackupError::UnsupportedVersion(2))
    ));
    let wrong_format = crypto::seal_with_passphrase(
        backup_pass,
        br#"{"format":"delima-keyring-backup","version":1,"created":0,"collections":[]}"#,
        b"cherry-keyring/backup/v1",
        BACKUP_MAGIC,
        &KdfParams {
            m_cost: 8 * 1024,
            t_cost: 1,
            p_cost: 1,
        },
    )
    .unwrap();
    assert!(matches!(
        backup::decrypt_payload(&wrong_format, backup_pass),
        Err(BackupError::UnsupportedFormat(_))
    ));

    // Export collision: existing destination is untouched and mode is not widened.
    let source = Vault::open(&source_dir, b"source-master").unwrap();
    let collision = root.path().join("collision.cherrykey");
    fs::write(&collision, b"sentinel").unwrap();
    fs::set_permissions(&collision, fs::Permissions::from_mode(0o644)).unwrap();
    let err = backup::export_to_file(&source, backup_pass, &collision, false).unwrap_err();
    assert!(
        matches!(
            err,
            BackupError::Vault(delima_keyring::vault::VaultError::AlreadyExists(_))
        ),
        "unexpected collision error: {err:?}"
    );
    assert_eq!(fs::read(&collision).unwrap(), b"sentinel");
    assert_eq!(
        fs::metadata(&collision).unwrap().permissions().mode() & 0o777,
        0o644
    );
    assert!(
        temp_entries_with_prefix(root.path(), "collision.cherrykey.tmp.").is_empty(),
        "failed export must remove its temporary sibling"
    );

    backup::export_to_file(&source, backup_pass, &collision, true).unwrap();
    assert_eq!(
        fs::metadata(&collision).unwrap().permissions().mode() & 0o777,
        0o600,
        "overwritten export must be owner-private"
    );
    assert!(temp_entries_with_prefix(root.path(), "collision.cherrykey.tmp.").is_empty());
    backup::read_payload(&collision, backup_pass).unwrap();

    // Two concurrent no-overwrite exports to the same fresh destination: exactly one
    // wins atomically, the other observes a collision, and the file stays valid.
    let race_path = root.path().join("race.cherrykey");
    let results: Vec<_> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..2)
            .map(|_| {
                let source_dir = &source_dir;
                let race_path = &race_path;
                scope.spawn(move || {
                    let vault = Vault::open(source_dir, b"source-master").unwrap();
                    backup::export_to_file(&vault, backup_pass, race_path, false)
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect()
    });
    assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
    assert_eq!(results.iter().filter(|result| result.is_err()).count(), 1);
    assert!(
        temp_entries_with_prefix(root.path(), "race.cherrykey.tmp.").is_empty(),
        "both racers must clean up temporary siblings"
    );
    backup::read_payload(&race_path, backup_pass).unwrap();

    // Failed save rollback and retry: a read-only vault directory makes the atomic write
    // fail; disk and in-memory state must both keep the existing secret, and cleanup of a
    // leftover interrupted `.tmp` followed by a retry must succeed without losing it.
    let fail_dir = root.path().join("fail-target");
    {
        let mut vault = create_vault(&fail_dir, b"fail-master");
        insert(
            &mut vault,
            DEFAULT_COLLECTION,
            "keep",
            &[("application", "keep")],
            b"keep",
        );
        vault.save().unwrap();
    }
    let fail_vault_path = Vault::vault_path(&fail_dir);
    let fail_before = fs::read(&fail_vault_path).unwrap();
    let mut fail_vault = Vault::open(&fail_dir, b"fail-master").unwrap();
    fs::set_permissions(&fail_dir, fs::Permissions::from_mode(0o500)).unwrap();
    let save_error = backup::load_into_vault(
        &mut fail_vault,
        &backup_path,
        backup_pass,
        ConflictPolicy::SkipExisting,
    )
    .unwrap_err();
    assert!(
        matches!(
            save_error,
            BackupError::Vault(delima_keyring::vault::VaultError::Io(_))
        ),
        "unexpected failed-save error: {save_error:?}"
    );
    assert_eq!(fs::read(&fail_vault_path).unwrap(), fail_before);
    assert_eq!(
        fail_vault
            .state()
            .unwrap()
            .collection(DEFAULT_COLLECTION)
            .unwrap()
            .items
            .len(),
        1,
        "failed save must keep the old in-memory state"
    );
    assert_eq!(
        item_secret(&fail_vault, DEFAULT_COLLECTION, "keep"),
        b"keep"
    );
    fs::set_permissions(&fail_dir, fs::Permissions::from_mode(0o700)).unwrap();

    let leftover_tmp = fail_dir.join("vault.ckv.tmp");
    fs::write(&leftover_tmp, b"interrupted-write").unwrap();
    {
        let reopened = Vault::open(&fail_dir, b"fail-master").unwrap();
        assert!(!leftover_tmp.exists(), "open must clean a leftover .tmp");
        assert_eq!(item_secret(&reopened, DEFAULT_COLLECTION, "keep"), b"keep");
    }
    let retry = backup::load_into_vault(
        &mut fail_vault,
        &backup_path,
        backup_pass,
        ConflictPolicy::SkipExisting,
    )
    .unwrap();
    assert_eq!(retry.items_inserted, 1);
    let reopened = Vault::open(&fail_dir, b"fail-master").unwrap();
    assert_eq!(
        reopened
            .state()
            .unwrap()
            .collection(DEFAULT_COLLECTION)
            .unwrap()
            .items
            .len(),
        2
    );
    assert_eq!(item_secret(&reopened, DEFAULT_COLLECTION, "keep"), b"keep");
    assert_eq!(
        item_secret(&reopened, DEFAULT_COLLECTION, "Source"),
        b"source-secret"
    );
    assert_eq!(
        fs::metadata(&fail_dir).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        fs::metadata(&fail_vault_path).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

// ---------------------------------------------------------------------------
// Concurrent CLI writers + restore
// ---------------------------------------------------------------------------

#[test]
fn conflicting_cli_writers_and_restore_preserve_existing_secrets() {
    let env = TestEnv::new();
    let source_dir = env.path("concurrent-source");
    let target = env.path("concurrent-target");
    let backup_path = env.path("concurrent.cherrykey");
    let backup_str = backup_path.to_str().unwrap();
    let pass = "concurrent-master-pass";
    let backup_pass = "concurrent-backup-pass";

    {
        let mut source = create_vault(&source_dir, b"source-master");
        insert(
            &mut source,
            DEFAULT_COLLECTION,
            "Backup Item",
            &[("application", "backup")],
            b"from-backup",
        );
        source.save().unwrap();
        backup::export_to_file(&source, backup_pass.as_bytes(), &backup_path, false).unwrap();
    }

    assert_success(
        &run_cli(
            &env,
            &target,
            &["init"],
            &[("DELIMA_KEYRING_PASSPHRASE", pass)],
            None,
        ),
        "init concurrent target",
    );
    assert_success(
        &run_cli(
            &env,
            &target,
            &[
                "store",
                "--label",
                "Base",
                "--attribute",
                "application=base",
            ],
            &[("DELIMA_KEYRING_PASSPHRASE", pass)],
            Some("base-secret\n"),
        ),
        "store base secret",
    );

    let mut children = Vec::new();
    for index in 0..4u32 {
        let mut command = Command::new(env!("CARGO_BIN_EXE_delima-keyring"));
        command.arg("--vault-dir").arg(&target).args([
            "store",
            "--label",
            &format!("Concurrent {index}"),
            "--attribute",
            "application=concurrent",
            "--attribute",
            &format!("index={index}"),
        ]);
        env.apply(&mut command);
        command
            .env("DELIMA_KEYRING_PASSPHRASE", pass)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().expect("spawn concurrent store");
        child
            .stdin
            .take()
            .expect("store stdin")
            .write_all(format!("store-secret-{index}\n").as_bytes())
            .expect("write store secret");
        children.push((format!("store {index}"), child));
    }

    let mut load_command = Command::new(env!("CARGO_BIN_EXE_delima-keyring"));
    load_command
        .arg("--vault-dir")
        .arg(&target)
        .args(["load", "--input", backup_str]);
    env.apply(&mut load_command);
    load_command
        .env("DELIMA_KEYRING_PASSPHRASE", pass)
        .env("DELIMA_KEYRING_BACKUP_PASSPHRASE", backup_pass)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let load_child = load_command.spawn().expect("spawn concurrent load");
    children.push(("concurrent load".to_string(), load_child));

    for (label, child) in children {
        let output = child.wait_with_output().expect("wait concurrent writer");
        assert!(
            output.status.success(),
            "{label} failed: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let base = run_cli(
        &env,
        &target,
        &[
            "search",
            "--attribute",
            "application=base",
            "--show-secrets",
        ],
        &[("DELIMA_KEYRING_PASSPHRASE", pass)],
        None,
    );
    assert_success(&base, "search base secret");
    assert!(String::from_utf8_lossy(&base.stdout).contains("base-secret"));

    let restored = run_cli(
        &env,
        &target,
        &[
            "search",
            "--attribute",
            "application=backup",
            "--show-secrets",
        ],
        &[("DELIMA_KEYRING_PASSPHRASE", pass)],
        None,
    );
    assert_success(&restored, "search restored concurrent secret");
    assert!(String::from_utf8_lossy(&restored.stdout).contains("from-backup"));

    let concurrent = run_cli(
        &env,
        &target,
        &[
            "search",
            "--attribute",
            "application=concurrent",
            "--show-secrets",
        ],
        &[("DELIMA_KEYRING_PASSPHRASE", pass)],
        None,
    );
    assert_success(&concurrent, "search concurrent store secrets");
    let concurrent_text = String::from_utf8_lossy(&concurrent.stdout);
    for index in 0..4u32 {
        assert!(
            concurrent_text.contains(&format!("store-secret-{index}")),
            "missing concurrent writer {index}: {concurrent_text}"
        );
    }

    let list = run_cli(
        &env,
        &target,
        &["list"],
        &[("DELIMA_KEYRING_PASSPHRASE", pass)],
        None,
    );
    assert_success(&list, "list concurrent target");
    assert_eq!(
        String::from_utf8_lossy(&list.stdout)
            .matches("  item ")
            .count(),
        6,
        "base + backup + four concurrent stores must all survive"
    );
}

// ---------------------------------------------------------------------------
// Protected fd passphrase flow and preview redaction
// ---------------------------------------------------------------------------

#[test]
fn protected_fd_passphrase_flow_and_preview_redaction() {
    let env = TestEnv::new();
    let source_dir = env.path("fd-source");
    let backup_path = env.path("fd.cherrykey");
    let target = env.path("fd-target");
    let backup_str = backup_path.to_str().unwrap();
    let vault_pass = "fd-vault-pass-xyz";
    let backup_pass = "fd-backup-pass-xyz";
    let secret = "fd-secret-value-123";

    {
        let mut source = create_vault(&source_dir, b"source-master");
        insert(
            &mut source,
            DEFAULT_COLLECTION,
            "FD Item",
            &[("application", "fd")],
            secret.as_bytes(),
        );
        source.save().unwrap();
        backup::export_to_file(&source, backup_pass.as_bytes(), &backup_path, false).unwrap();
    }
    let vault_input = format!("{vault_pass}\n");
    let backup_input = format!("{backup_pass}\n");

    let init = run_cli_with_fds(
        &env,
        &target,
        &["init", "--passphrase-fd", "10"],
        &[(10, vault_input.as_bytes())],
    );
    assert_success(&init, "init with passphrase fd");
    let init_output = format!(
        "{}{}",
        String::from_utf8_lossy(&init.stdout),
        String::from_utf8_lossy(&init.stderr)
    );
    assert!(!init_output.contains(vault_pass));
    assert!(!init_output.contains(secret));

    let before_bytes = fs::read(Vault::vault_path(&target)).unwrap();
    let preview = run_cli_with_fds(
        &env,
        &target,
        &[
            "preview",
            "--input",
            backup_str,
            "--passphrase-fd",
            "10",
            "--backup-passphrase-fd",
            "11",
        ],
        &[(10, vault_input.as_bytes()), (11, backup_input.as_bytes())],
    );
    assert_success(&preview, "preview with passphrase fds");
    let preview_text = format!(
        "{}{}",
        String::from_utf8_lossy(&preview.stdout),
        String::from_utf8_lossy(&preview.stderr)
    );
    assert!(
        preview_text.contains("policy skip-existing"),
        "{preview_text}"
    );
    assert!(preview_text.contains("conflicts=0"), "{preview_text}");
    assert!(preview_text.contains("inserted=1"), "{preview_text}");
    assert!(!preview_text.contains(secret), "{preview_text}");
    assert!(!preview_text.contains(vault_pass), "{preview_text}");
    assert!(!preview_text.contains(backup_pass), "{preview_text}");
    assert_eq!(fs::read(Vault::vault_path(&target)).unwrap(), before_bytes);

    let load = run_cli_with_fds(
        &env,
        &target,
        &[
            "load",
            "--input",
            backup_str,
            "--passphrase-fd",
            "10",
            "--backup-passphrase-fd",
            "11",
        ],
        &[(10, vault_input.as_bytes()), (11, backup_input.as_bytes())],
    );
    assert_success(&load, "load with passphrase fds");
    let load_text = format!(
        "{}{}",
        String::from_utf8_lossy(&load.stdout),
        String::from_utf8_lossy(&load.stderr)
    );
    assert!(!load_text.contains(secret), "{load_text}");
    assert!(!load_text.contains(vault_pass), "{load_text}");
    assert!(!load_text.contains(backup_pass), "{load_text}");

    let reopened = Vault::open(&target, vault_pass.as_bytes()).unwrap();
    assert_eq!(
        item_secret(&reopened, DEFAULT_COLLECTION, "FD Item"),
        secret.as_bytes()
    );
    assert_eq!(
        fs::metadata(&target).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        fs::metadata(&backup_path).unwrap().permissions().mode() & 0o777,
        0o600
    );
}
