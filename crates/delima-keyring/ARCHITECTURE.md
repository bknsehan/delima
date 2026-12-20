# cherry-keyring — Architecture (R&D prototype)

Standalone, Pure-Rust prototype of a FreeDesktop Secret Service
(`org.freedesktop.secrets`) daemon plus an encrypted portable backup format.
It is intentionally **outside** the CHERRY workspace and has no dependency on
`cherry/**`, its `Cargo.toml`, `Cargo.lock`, or `target/`.

## 1. Scope and status

| Component | Status |
|---|---|
| Encrypted vault, collections, items | Implemented |
| Argon2id + XChaCha20-Poly1305 envelope | Implemented |
| Atomic `.tmp` → `sync_all` → `rename` + `.bak` rollback | Implemented |
| `.cherrykey` export / load with independent passphrase | Implemented |
| `org.freedesktop.Secret.Service/Collection/Item/Session/Prompt` | Implemented over zbus |
| `plain` and `dh-ietf1024-sha256-aes128-cbc-pkcs7` sessions | Implemented; verified by real `secret-tool` |
| Interactive prompt backend | Implemented; `--prompt-cmd` / `PromptHook`, verified by real `secret-tool` |
| Control socket (`--control-socket`) | Implemented; `SO_PEERCRED`, binary frames, unlock/lock/change-password |
| `pam_cherry_keyring.so` | Implemented `cdylib`; verified against real libpam in a tempdir (see §8, §14) |
| `CeriseDialog` | Design only (see §11) |

Node: `cherry-keyring` is a **separate Cargo project** rooted at this directory;
`pam_cherry_keyring` is a workspace member of *that* project, not of `cherry`.
`cargo build` here writes only to `cherry-keyring/target/`.

## 2. Isolation and the R&D safety lock

- Every command and the daemon require an explicit vault directory:
  `--vault-dir <path>` or `CHERRY_KEYRING_DIR`.
- If neither is supplied, or if the path overlaps the real default
  (`$XDG_DATA_HOME/keyrings`, falling back to `$HOME/.local/share/keyrings`),
  the process refuses to run. `--allow-default-dir` is the conscious escape
  hatch and is off by default.
- Tests use only `tempfile` directories and private
  `dbus-daemon --session --nofork` instances. They never write the user's
  keyring directory, `dbus-1/services`, `$HOME/.config`, or `/etc/pam.d`.

## 3. Source layout

| File | Responsibility |
|---|---|
| `src/crypto.rs` | Argon2id KDF, XChaCha20-Poly1305 AEAD, versioned binary envelope |
| `src/vault.rs` | `Vault`, `VaultState`, collections/items, atomic persistence, recovery |
| `src/backup.rs` | `.cherrykey` payload, export/load, conflict policies |
| `src/dh.rs` | IETF 1024-bit MODP DH, HKDF-SHA256, AES-128-CBC/PKCS#7 |
| `src/dbus_service.rs` | zbus interfaces, paths, sessions, signals, prompt objects |
| `src/control.rs` | authenticated control socket: framing, `SO_PEERCRED`, unlock/lock/status |
| `src/prompt.rs` | `PromptHook` trait and the `--prompt-cmd` backend |
| `src/passphrase.rs` | fd/env/file/stdin passphrase plumbing (no `unsafe`) |
| `src/main.rs` | `cherry-keyring` CLI |
| `src/bin/cherry-keyringd.rs` | daemon bootstrap, bus-name acquisition, control socket |
| `pam_cherry_keyring/` | `cdylib` PAM module; the workspace's only `unsafe` |

Audited primitives only: `argon2`, `chacha20poly1305`, `zeroize`, `getrandom`,
`sha2`, `hkdf`, `aes`, `cbc`, `num-bigint`, plus `serde`/`serde_json` for the
plaintext *inside* the AEAD.

## 4. Vault format (`vault.ckv`)

### 4.1 Envelope

Fixed 70-byte header, all integers little-endian:

| Offset | Size | Field |
|---:|---:|---|
| 0 | 8 | magic `CHRYKVT\0` |
| 8 | 1 | envelope version = 1 |
| 9 | 1 | KDF id = 1 (Argon2id) |
| 10 | 4 | Argon2 `m_cost` (KiB) |
| 14 | 4 | Argon2 `t_cost` |
| 18 | 4 | Argon2 `p_cost` |
| 22 | 16 | Argon2 salt |
| 38 | 24 | XChaCha20 nonce |
| 62 | 8 | ciphertext length (u64) |
| 70 | n | ciphertext + Poly1305 tag |

Defaults: Argon2id v0x13, `m=32768 KiB`, `t=3`, `p=1`, 32-byte derived key.
Parsing validates magic, version, KDF id, KDF bounds, exact length (no
truncation, no trailing bytes) **before** Argon2 or AEAD work.

AAD is the constant `b"cherry-keyring/vault/v1"`. It is not stored; a mismatch
fails authentication.

### 4.2 Plaintext payload (JSON, memory only)

```json
{
  "format": "cherry-keyring-vault",
  "version": 1,
  "aliases": { "default": "login" },
  "collections": {
    "login": {
      "name": "login",
      "label": "Login",
      "locked": false,
      "created": 1760000000,
      "modified": 1760000000,
      "items": {
        "<hex id>": {
          "id": "<hex id>",
          "label": "Chrome Safe Storage",
          "attributes": {
            "xdg:schema": "chrome_libsecret_os_crypt_password_v2",
            "application": "chromium"
          },
          "secret": "<base64>",
          "content_type": "text/plain",
          "created": 1760000000,
          "modified": 1760000000
        }
      }
    }
  }
}
```

- Default collection: id `login`, label `Login`, alias `default`.
- Collection identifiers are sanitized to `[a-z0-9_]` because they become
  D-Bus object-path elements.
- Secrets are wrapped in `SecretBytes` (`Zeroizing<Vec<u8>>`, redacted `Debug`,
  base64 JSON representation). Imported/decrypted JSON buffers are
  `Zeroizing` as well.
- The derived master key lives in `Zeroizing<[u8; 32]>`; `Vault::lock()` drops
  both key and plaintext state.

### 4.3 Atomic write and recovery protocol

```mermaid
flowchart LR
  A[serialize state] --> B[encrypt<br/>fresh nonce]
  B --> C[create vault.ckv.tmp<br/>mode 0600, chmod before write]
  C --> D[write + fsync tmp]
  D --> E[copy current vault<br/>to vault.ckv.bak + fsync]
  E --> F[rename tmp -> vault.ckv]
  F --> G[fsync directory]
```

- `OpenOptions::mode(0o600)` applies at creation, and an explicit
  `set_permissions(0o600)` runs before the first ciphertext byte is written.
- Directory is created and chmod'ed `0700`.
- `vault.ckv.bak` is the previous generation. If `vault.ckv` is missing,
  `Vault::open` reads `.bak`, decrypts, and promotes it by saving again.
- A present but corrupt/truncated `vault.ckv` is an **error**; `.bak` is not
  used to mask tampering.
- A leftover `.tmp` is ignored and removed on successful open.
- The daemon reloads the vault from disk at the start of every D-Bus method so
  CLI imports (`cherry-keyring load`) are visible without restarting it. It
  reuses the in-memory master key; an external `change-password` (new salt) is
  reported as `ReEncryptedExternally` rather than guessed.

## 5. Portable backup (`.cherrykey`)

Same envelope, different domain separation:

- magic `CHRYKBK\0`, version 1
- AAD `b"cherry-keyring/backup/v1"`
- fresh random salt and nonce per export
- Argon2id parameters stored in the header
- encrypted with an **independent backup passphrase**

Plaintext payload:

```json
{
  "format": "cherry-keyring-backup",
  "version": 1,
  "created": 1760000000,
  "aliases": { "default": "login" },
  "collections": [{
    "name": "login",
    "label": "Login",
    "locked": false,
    "created": 1760000000,
    "modified": 1760000000,
    "items": [{
      "label": "Chrome Safe Storage",
      "attributes": { "application": "chromium" },
      "secret": "<base64>",
      "content_type": "text/plain",
      "created": 1760000000,
      "modified": 1760000000
    }]
  }]
}
```

`export` opens the target vault with its master passphrase, serializes all
collections, encrypts in memory, and writes the `.cherrykey` file atomically
with mode `0600` through a unique `0600` staging sibling, `fsync`, and atomic
claim (`hard_link` for no-overwrite collisions, `rename` only with explicit
`--force`). Plaintext JSON only exists in `Zeroizing` memory; no plaintext
secret is ever written. An existing destination is rejected before KDF work
and is never clobbered by a concurrent no-overwrite exporter.

`load` decrypts and **validates the whole payload before mutating the target**.
Wrong passphrase, tampered tag, bad magic/version, invalid collection names or
duplicate collections all leave the target vault byte-for-byte unchanged. The
target can have a completely different master passphrase and a different
machine. Items get fresh ids; attributes and labels are preserved.

The reader bounds the file from metadata and validates the fixed header prefix
(magic, version, exact declared length, and import Argon2 ceilings: `m <= 256
MiB`, `t <= 16`, `p <= 8`) before allocating ciphertext or deriving a key. The
original exporter's default `32 MiB / 3 / 1` remains fully compatible.

`preview` (alias `preview-import`) runs the same decrypt/validate/plan path as
`load` against a read-only vault snapshot and prints counts/conflicts without
writing the vault or directory. Preview and commit share one planner, so their
reports and decisions are identical. Preview output never contains secrets.

Conflict matching key: `(collection, label, attributes)`. `skip-existing` is
the default.

| Policy | Behavior |
|---|---|
| `skip-existing` | Leave an existing match untouched and preserve existing collection metadata, lock state, and aliases. Only missing items/collections are added; missing aliases are filled when their target exists. |
| `overwrite` | Replace secret + content type of the existing match, keep its id/creation time; update collection metadata/lock from the backup. Existing aliases are preserved; missing ones are filled. |
| `replace` | Explicitly clear each target collection that appears in the backup, then insert all backup items and restore collection metadata/lock. Existing aliases are preserved. |

`load` applies to a cloned state and swaps it in only after the atomic vault
write succeeds, so a failed save leaves disk and memory unchanged. Repeating a
merge is safe: matching items are skipped/overwritten/replaced by policy without
duplicating secrets.

## 6. D-Bus surface (`cherry-keyringd`)

Bus name `org.freedesktop.secrets`, service object
`/org/freedesktop/secrets`. Objects:

| Path | Interfaces |
|---|---|
| `/org/freedesktop/secrets` | `org.freedesktop.Secret.Service` |
| `/org/freedesktop/secrets/collection/<name>` | `org.freedesktop.Secret.Collection` |
| `/org/freedesktop/secrets/aliases/<alias>` | `Collection` forwarding to the aliased collection |
| `/org/freedesktop/secrets/collection/<name>/<id>` | `org.freedesktop.Secret.Item` |
| `/org/freedesktop/secrets/session/<id>` | `org.freedesktop.Secret.Session` |
| `/org/freedesktop/secrets/prompt/<n>` | `org.freedesktop.Secret.Prompt` (real, per-request) |

Service: `OpenSession`, `CreateCollection(properties, alias)`, `SearchItems`,
`Unlock`, `Lock`, `GetSecrets`, `ReadAlias`, `SetAlias`, `Collections`
property; `CollectionCreated/Deleted/Changed` signals.

Collection: `Delete`, `SearchItems`, `CreateItem(properties, secret, replace)`,
`Items`/`Label`/`Locked`/`Created`/`Modified`; `ItemCreated/Deleted/Changed`.

Item: `Delete`, `GetSecret`, `SetSecret`, `Locked`/`Attributes`/`Label`/`Type`/
`Created`/`Modified`.

Object registration is eager at startup for existing collections/items and
lazy (via `ObjectServer::at`) whenever a method returns a path that may have
appeared through an external CLI import. Alias objects are essential:
libsecret accesses `/org/freedesktop/secrets/aliases/default` directly in
addition to `ReadAlias`. Every collection name is also exposed as an implicit
alias (`/aliases/<name>`); an explicitly persisted alias with the same name
takes precedence.

`SearchItems` performs exact **attribute-subset** matching
(`query ⊆ item.attributes`), split into unlocked/locked buckets. A logically
locked collection still has readable metadata in the vault (see §12), so its
matching items are returned in the locked list. `Lock` sets the flag; `Unlock`
returns a prompt object and only clears the flag once the prompt hook supplies
the master passphrase (see §8).

## 7. Control socket (`src/control.rs`)

`cherry-keyringd --control-socket <path>` listens on a UNIX stream socket. It is the
only channel that can unlock a vault that started locked, which is what the PAM
bridge uses after login.

**Path policy.** A socket inside the keyring default directory
(`$XDG_RUNTIME_DIR/cherry-keyring/`, `/run/user/<uid>/cherry-keyring/`, or
`~/.local/share/keyrings/`) is refused unless it is named explicitly *and*
`--allow-default-dir` is passed. Sandbox tests always pass a tempdir path, so no
test can touch the real runtime directory.

**Authentication.** The listening socket is `chmod 0600` at bind time, its parent
directory is created `0700`, and every accepted connection is checked with
`SO_PEERCRED`:

1. the peer UID must equal `--control-uid` (default: the daemon's own UID),
2. when the daemon runs as root *and* asked for the target UID, the peer must be
   root (PAM handing the session off) or the target user.

A mismatch is answered with `Denied` and the connection is closed before any frame
is parsed.

**Framing.** Length-prefixed binary, no JSON, no field names on the wire:

```text
request:  "CKR1" | tag:u8 | len:u32-be | payload
response: "CKR1" | status:u8 | msg-len:u16-be | message
```

Frames are capped at 1 MiB. Request tags are `UnlockOrInit`, `ChangePassword`,
`Lock`, `Status`; the passphrase payloads are moved into `Zeroizing<Vec<u8>>`
immediately and dropped as soon as the KDF returns.

**Operations.**

| Request | Behaviour |
|---|---|
| `UnlockOrInit { passphrase }` | unlocks `login`; with `--init-if-missing` a missing vault is created first |
| `ChangePassword { old, new }` | verifies `old`, re-derives, re-encrypts, rotates the `.bak` |
| `Lock` | drops the master key and the per-session DH keys |
| `Status` | `initialized=…`, `unlocked=…`, `collections=…`, `locked=…` |

After a successful unlock the daemon re-runs object registration so a
`--start-locked` daemon publishes its collections and items. The startup
`--unlock-passphrase-fd` path is unchanged and still works alongside the socket.

## 8. Prompt hook and the PAM bridge

### `org.freedesktop.Secret.Prompt`

`Unlock` no longer mutates the vault. For each request it partitions the paths into
already-unlocked and locked, and when anything is locked it registers a fresh
`/org/freedesktop/secrets/prompt/<n>` object and returns it. `Prompt.Prompt` then
runs the configured hook on the connection executor, unlocks on success, and emits
`Completed`:

- `Completed(false, [<requested paths>])` after a valid passphrase,
- `Completed(true, [])` on cancel, wrong passphrase, missing hook, or a second
  concurrent prompt for the same collection,
- `Completed(true, [])` from `Dismiss` if the client races the hook.

`CreateItem` on a locked collection returns `(no-item, prompt)` and defers the
insert; the prompt completes with the new item path. `PromptAction` is a hint for
the UI (`unlock` / `create-item`); the secret never reaches the hook's environment,
which carries only the prompt id, action, collection id and label.

`--prompt-cmd <sh -c command>` runs an external program; it reads the passphrase
from stdout (one trailing newline is stripped, output capped at 4 KiB, any other
non-zero exit cancels). The same seam takes any `PromptHook`, including a test
callback or a future GTK4 dialog.

### `pam_cherry_keyring` (workspace member, `cdylib`)

`#![forbid(unsafe_code)]` on `cherry-keyring` and all its modules; every
`extern "C"`, every raw pointer and every `fork` lives in `pam_cherry_keyring/`.

| Entry point | Behaviour |
|---|---|
| `pam_sm_authenticate` | reads `PAM_AUTHTOK`, stores an owned copy via `pam_set_data` under a zeroizing cleanup callback; `PAM_IGNORE` when no token |
| `pam_sm_open_session` | resolves `PAM_USER` with `getpwnam_r`, connects to the user's control socket (dropping to `(uid, gid)` in a forked child when the module runs as root), else spawns `cherry-keyringd` as that user with `--unlock-passphrase-fd 0` and writes the passphrase to its stdin |
| `pam_sm_close_session` | sends `Lock`, returns `PAM_IGNORE` if no daemon answers |
| `pam_sm_setcred` | `PAM_IGNORE` |
| `pam_sm_chauthtok` | PRELIM is a no-op; on `PAM_UPDATE_AUTHTOK` sends `ChangePassword` and stores the new token |

The passphrase never appears in `argv`, the environment, or `/proc/<pid>/cmdline`:
the spawned daemon gets it on a pipe. Paths come from
`CHERRY_KEYRING_PAM_SOCKET` / `CHERRY_KEYRING_PAM_VAULT_DIR`, else
`$XDG_RUNTIME_DIR/cherry-keyring/control.sock` and
`<home>/.local/share/cherry-keyring/vault` (deliberately not
`~/.local/share/keyrings`). Every outcome is logged as a fixed, secret-free string.

## 9. Session encryption

### plain

`OpenSession("plain", "")` returns an empty variant and a session path.
`Secret.parameters` is empty and `value` is the raw secret.

### dh-ietf1024-sha256-aes128-cbc-pkcs7

- 1024-bit MODP Group 2 prime from RFC 2409 §6.2, generator 2.
- Server ephemeral private exponent from the OS CSPRNG; public key sent as a
  fixed 128-byte big-endian unsigned integer.
- Client public key accepted as arbitrary-length big-endian; rejected if
  empty or outside `(1, p-1)`.
- Shared secret `g^(ab) mod p`, left-padded to 128 bytes (libsecret/gnome-keyring
  normalize to the group width; this matters).
- `HKDF-SHA256(salt = NULL, info = empty) → 16-byte AES key`.
- `Secret.parameters` = 16-byte IV; `Secret.value` = AES-128-CBC/PKCS#7.
- Each session has its own key; `Session.Close` removes it from the daemon map.

Verified end-to-end by the real `/usr/bin/secret-tool` (libsecret), which
negotiates DH by default.

## 10. Crypto inventory and zeroization

| Concern | Crate |
|---|---|
| Password KDF | `argon2` (Argon2id v0x13) |
| AEAD | `chacha20poly1305` (XChaCha20-Poly1305) |
| Randomness | `getrandom` |
| Zeroization | `zeroize` (`Zeroizing`, `ZeroizeOnDrop` semantics) |
| DH exponentiation | `num-bigint` |
| HKDF | `hkdf` + `sha2` |
| Session cipher | `aes` + `cbc` (PKCS#7) |
| D-Bus | `zbus` (Pure Rust) |

Passphrases enter as `Zeroizing<String>`; derived keys as
`Zeroizing<[u8; 32]>` / `Zeroizing<[u8; 16]>`; decrypted vault/backup
plaintext as `Zeroizing<Vec<u8>>`; item secrets as `SecretBytes`.
`Debug` for `SecretBytes` is redacted.

Limitations: the process does not `mlock` pages or use a kernel keyring, so
swap/core-dump exposure is out of scope for this prototype. `num-bigint`
values are not explicitly zeroized (only the byte buffers we control are).

## 11. Graduation path: CeriseDialog + CHERRY integration

Stage 2 delivered the two hard seams: the PAM session bridge only has to fill
PAM's `pam_sm_*` entry points (see §8) and the prompt hook only has to answer a
`PromptHook` call. What remains is packaging:

### `CeriseDialog`

Implement `PromptHook` with a GTK4/Libadwaita dialog reading
`PromptRequest { id, action, label, collection }` and returning
`Zeroizing<Vec<u8>>`; pass it to `state_with_prompt` (or use it as the
`--prompt-cmd` target). No daemon change is needed: prompt objects, the
`Dismiss`/`Completed` lifecycle and the per-collection serialization already
exist.

### CHERRY integration

Move these crates into the CHERRY workspace (new member plus workspace
dependencies), add a D-Bus service/systemd user unit that starts
`cherry-keyringd` with the user's isolated vault path and `--control-socket`,
and install `libpam_cherry_keyring.so` with a `pam.d` line of
`session optional …` (so a missing daemon never blocks login). Point
`CHERRY_KEYRING_PAM_SOCKET` at the unit's socket. The vault and `.cherrykey`
formats do not change.

Production PAM policy still to decide: whether the module runs as root and drops
privileges per session (implemented, exercised by the sandbox only when the test
can switch UIDs) or is installed with `user_only`, and whether the daemon is
spawned by PAM or by the systemd user unit.

## 12. Threat model and explicit non-goals

- Per-collection `Locked` is a logical/UI gate, not separate cryptography:
  all collections are inside one file and one master key. It prevents
  accidental searches/reads while locked, not offline decryption.
- The daemon trusts same-user D-Bus peers; there is no peer-credential ACL,
  polkit check, or app-level access control. Production needs one.
- The control socket authenticates the peer UID only (`SO_PEERCRED`), not the
  executable. Any process running as the owner can unlock; that is the same
  authority as the D-Bus prompt hook.
- Single-writer assumption. The daemon reloads before each request, but two
  processes writing concurrently can race; there is no advisory lock.
- The prompt hook is configured per daemon; it is not policy-enforced, so a local
  client that can talk to the user's bus can summon it. Prompt completion is
  serialized per collection but not rate-limited.
- DH group 2 (1024-bit) is used only for libsecret wire compatibility; it is
  legacy-strength. Ephemeral keys give per-session separation.
- No `mlock`, no core-dump exclusion, best-effort zeroization only.
- The CLI accepts passphrases from fd/env/file/stdin for testability; only fd
  handoff is appropriate for production.

## 13. CLI reference

```text
cherry-keyring --vault-dir DIR init
cherry-keyring --vault-dir DIR store --label L --attribute k=v [--replace]
cherry-keyring --vault-dir DIR search --attribute k=v [--show-secrets]
cherry-keyring --vault-dir DIR list
cherry-keyring --vault-dir DIR delete --id ID
cherry-keyring --vault-dir DIR delete --label L --attribute k=v
cherry-keyring --vault-dir DIR lock|unlock [--collection NAME]
cherry-keyring --vault-dir DIR change-password
cherry-keyring --vault-dir DIR status
cherry-keyring --vault-dir DIR export --output recovery.cherrykey
cherry-keyring --vault-dir DIR preview --input recovery.cherrykey \
    [--conflict-policy skip-existing|overwrite|replace]
cherry-keyring --vault-dir DIR load --input recovery.cherrykey \
    [--conflict-policy skip-existing|overwrite|replace]
```

CLI commands hold an exclusive `flock` on the vault directory for their whole
read-modify-write cycle; the daemon takes the same lock for every state access
(and startup), so concurrent daemon/CLI writers serialize instead of losing
secrets. The lock is an inode lock on the directory itself, so it leaves no
lock-file artifact and is released automatically on process death.

Production-facing passphrase input uses an inherited pipe/file descriptor
(`--*-fd`) or an interactive `/dev/tty` read with echo disabled. Environment
variables and files remain available for test/legacy harnesses; passphrases are
never logged, echoed, placed in argv, or written to plaintext files by this
code.

Passphrase sources (also for the daemon's unlock):

```text
--passphrase-fd <fd> | --passphrase-env <VAR> | --passphrase-file <FILE> | stdin
CHERRY_KEYRING_PASSPHRASE          (vault / daemon)
CHERRY_KEYRING_NEW_PASSPHRASE      (change-password)
CHERRY_KEYRING_BACKUP_PASSPHRASE   (export/load)
```

Daemon:

```text
cherry-keyringd --vault-dir DIR [--init-if-missing] [--start-locked] \
  [--unlock-passphrase-fd FD | --unlock-passphrase-env VAR \
   | --unlock-passphrase-file FILE] [--ready-file FILE] [--bus-address ADDR] \
  [--control-socket PATH [--control-uid UID] [--allow-default-dir]] \
  [--control-only] [--prompt-cmd CMD]
```

`--control-only` runs without a bus (control-socket-only mode, used by sandbox
tests and by PAM when no session bus is up). `--start-locked` serves a locked
vault and waits for the control socket.

## 14. Verification

```sh
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt -- --check
```

`tests/core.rs` covers AEAD/KDF round-trips, wrong passphrases, tampered and
truncated ciphertext, `.tmp` cleanup, `.bak` recovery, `0600`/`0700` modes,
exact attribute-subset search, collection lock/unlock, DH + AES round-trip,
backup export/import across different master passphrases, and all three
conflict policies. `tests/backup_restore.rs` adds CHERRY-v1-compatible
preview/commit equivalence, skip-existing metadata/lock/alias preservation,
restore-to-empty/populated/repeated merges, wrong-passphrase/tamper/truncation/
oversize/hostile-KDF rejection before KDF, export collision/atomic no-clobber,
permissions, interrupted/failed-save rollback and retry, protected-fd
passphrases, and concurrent CLI/restore writer coverage; the secret-tool
sandbox also races a daemon `CreateItem` against a CLI restore.

`tests/secret_tool_sandbox.rs` starts two private `dbus-daemon` instances and
uses the real `/usr/bin/secret-tool`:

1. init vault A (`os-pass-alpha`), start the daemon;
2. `secret-tool store` a Chrome Safe Storage item over libsecret's real DH
   session, `lookup` and compare the exact secret;
3. `cherry-keyring export` with `backup-secret-999`;
4. stop daemon A, wipe vault A;
5. init vault B (`os-pass-beta`) on a fresh private bus, start the daemon,
   `cherry-keyring load` the `.cherrykey`;
6. `secret-tool lookup` still returns the exact secret;
7. `secret-tool clear` removes it cleanly.

Both daemon logs are asserted to contain
`dh-ietf1024-sha256-aes128-cbc-pkcs7`, proving libsecret did not fall back to
`plain`. All paths are temporary; the real `$HOME` keyring is untouched.

`tests/prompt_hook.rs` drives the same private-bus setup plus a `--prompt-cmd`
script and proves the interactive path end to end:

1. store an item, lock `login`, confirm `locked=true` from the CLI;
2. `secret-tool lookup` triggers `Unlock` on the locked collection, libsecret
   calls `Prompt.Prompt`, the hook is invoked with action `unlock` and label
   `Login`, and the exact secret comes back;
3. the same lookup without a second prompt succeeds because the collection is
   now unlocked;
4. a prompt script that returns a wrong password first yields a dismissal (the
   collection stays locked) and the retry with the right password succeeds;
5. `store` into a locked collection goes through `CreateItem` and the deferred
   insert lands in the vault;
6. with no `--prompt-cmd`, the lookup is dismissed promptly instead of hanging.

`tests/control_socket.rs` covers the socket policy: `0600` permissions, unlock /
lock / status / change-password, `SO_PEERCRED` UID mismatch → `Denied`, refusal of
the default runtime path without `--allow-default-dir`, the startup
`--unlock-passphrase-fd` path, `.bak` recovery from a truncated main file (the
damaged bytes are preserved as `vault.ckv.corrupt`), and `dlopen` verification of
the five `pam_sm_*` exports.

`tests/pam_sandbox.rs` runs the real module without touching `/etc/pam.d` or the
real `$HOME`:

- a C shim supplies `pam_*` symbols backed by globals, so the real
  `pam_sm_authenticate` / `pam_sm_open_session` / `pam_sm_close_session` /
  `pam_sm_chauthtok` run against a tempdir vault and a private control socket;
- assertions: silent unlock through a running daemon, `PAM_IGNORE` (never a hard
  failure) on a wrong or missing token, zeroizing cleanup on `pam_end`, a daemon
  spawned by the module when none is running, the passphrase absent from every
  `cherry-keyringd` `/proc/*/cmdline`, and a password rotation that leaves the old
  password unusable;
- a second layer starts libpam itself through `pam_start_confdir` with a generated
  `pam.d` service, so the module is proven against the real PAM dispatch.

## 15. Workspace isolation

This project has its own manifest and lockfile. It does not appear in
`cherry/Cargo.toml`, does not modify `cherry/Cargo.lock`, and never uses
`cherry/target/`. The verification report should state this explicitly after
each run.
