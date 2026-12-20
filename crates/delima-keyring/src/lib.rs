//! DELIMA Secret Service (`org.freedesktop.secrets`) daemon, encrypted vault,
//! portable backup format and PAM bridge.
//!
//! The crate is 100% safe Rust (`#![forbid(unsafe_code)]`); the only `unsafe` FFI lives
//! in the independent `pam/` package (`pam_delima_keyring.so`).
//!
//! Modules:
//! - [`crypto`]: audited primitives and the versioned sealed envelope.
//! - [`vault`]: Argon2id + XChaCha20-Poly1305 encrypted vault with atomic persistence.
//! - [`backup`]: `.cherrykey` portable encrypted backup (`export` / `load`).
//! - [`dh`]: FreeDesktop `dh-ietf1024-sha256-aes128-cbc-pkcs7` session crypto.
//! - [`dbus_service`]: zbus implementation of `org.freedesktop.Secret.*`.
//! - [`portal`]: `org.freedesktop.impl.portal.Secret` per-application secret storage.
//! - [`control`]: authenticated UNIX control socket (unlock / change-password / lock / status).
//! - [`prompt`]: pluggable interactive prompt hook used by `org.freedesktop.Secret.Prompt`.
//!
//! Vault and backup on-disk formats keep the legacy `CHRY*` magics and
//! `cherry-keyring/*` AAD strings so existing vaults and `.cherrykey` backups stay
//! readable across the product rename.

#![forbid(unsafe_code)]

pub mod backup;
pub mod control;
pub mod crypto;
pub mod dbus_service;
pub mod dh;
pub mod passphrase;
pub mod portal;
pub mod prompt;
pub mod vault;
