//! Audited cryptographic building blocks and the on-disk sealed envelope.
//!
//! No primitive is implemented here: Argon2id (via `argon2`), XChaCha20-Poly1305
//! (via `chacha20poly1305`), randomness (via `getrandom`) and zeroization (via
//! `zeroize`) are all delegated to well-reviewed crates.
//!
//! The envelope is a small, explicit binary header followed by the AEAD ciphertext:
//!
//! ```text
//! offset  size  field
//! 0       8     magic (different for vault and backup)
//! 8       1     envelope version (1)
//! 9       1     KDF id (1 = Argon2id)
//! 10      4     Argon2 m_cost, KiB (u32 LE)
//! 14      4     Argon2 t_cost (u32 LE)
//! 18      4     Argon2 p_cost (u32 LE)
//! 22      16    Argon2 salt
//! 38      24    XChaCha20 nonce
//! 62      8     ciphertext length (u64 LE)
//! 70      ..    ciphertext (tag included)
//! ```
//!
//! The AAD is a fixed, domain-separating constant chosen by the caller; it is not
//! persisted and must match exactly on open.

use argon2::{Algorithm, Argon2, Params, Version};
use chacha20poly1305::{
    XChaCha20Poly1305,
    aead::{Aead, KeyInit, Payload},
};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use zeroize::Zeroizing;

pub const MAGIC_LEN: usize = 8;
// Legacy magics are intentionally unchanged so existing DELIMA/CHERRY vaults and
// `.cherrykey` backups keep opening; only the product/package names were renamed.
pub const VAULT_MAGIC: &[u8; 8] = b"CHRYKVT\0";
pub const BACKUP_MAGIC: &[u8; 8] = b"CHRYKBK\0";
pub const ENVELOPE_VERSION: u8 = 1;
pub const KDF_ARGON2ID: u8 = 1;
pub const SALT_LEN: usize = 16;
pub const NONCE_LEN: usize = 24;
pub const KEY_LEN: usize = 32;

pub const ENVELOPE_HEADER_LEN: usize = MAGIC_LEN + 1 + 1 + 4 + 4 + 4 + SALT_LEN + NONCE_LEN + 8;
/// Defence in depth: refuse absurd ciphertext lengths before doing any work.
pub const MAX_CIPHERTEXT: usize = 256 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum CryptoError {
    #[error("randomness source failed: {0}")]
    Randomness(String),
    #[error("invalid KDF parameters")]
    InvalidKdfParams,
    #[error("key derivation failed")]
    KeyDerivation,
    #[error("unsupported envelope magic")]
    BadMagic,
    #[error("unsupported envelope version")]
    UnsupportedVersion,
    #[error("unsupported key derivation function")]
    UnsupportedKdf,
    #[error("truncated envelope")]
    Truncated,
    #[error("envelope length field does not match payload")]
    LengthMismatch,
    #[error("ciphertext is too large")]
    TooLarge,
    #[error("encryption failed")]
    Encrypt,
    #[error("decryption failed (wrong passphrase or tampered ciphertext)")]
    Decrypt,
}

/// Argon2id parameters. Persisted in the envelope header so old vaults stay readable if
/// defaults change.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KdfParams {
    pub m_cost: u32,
    pub t_cost: u32,
    pub p_cost: u32,
}

impl Default for KdfParams {
    fn default() -> Self {
        // 32 MiB, 3 passes, 1 lane: comfortably above OWASP's 19 MiB baseline while
        // keeping daemon startup and the test suite fast.
        Self {
            m_cost: 32 * 1024,
            t_cost: 3,
            p_cost: 1,
        }
    }
}

impl KdfParams {
    pub fn validate(&self) -> Result<(), CryptoError> {
        if !(8..=1_048_576).contains(&self.m_cost)
            || !(1..=64).contains(&self.t_cost)
            || !(1..=16).contains(&self.p_cost)
        {
            return Err(CryptoError::InvalidKdfParams);
        }
        Params::new(self.m_cost, self.t_cost, self.p_cost, Some(KEY_LEN))
            .map_err(|_| CryptoError::InvalidKdfParams)?;
        Ok(())
    }

    fn argon2(&self) -> Result<Argon2<'static>, CryptoError> {
        self.validate()?;
        let params = Params::new(self.m_cost, self.t_cost, self.p_cost, Some(KEY_LEN))
            .map_err(|_| CryptoError::InvalidKdfParams)?;
        Ok(Argon2::new(Algorithm::Argon2id, Version::V0x13, params))
    }
}

/// Derive a 32-byte master key from a passphrase. The returned buffer zeroizes on drop.
pub fn derive_key(
    passphrase: &[u8],
    salt: &[u8],
    params: &KdfParams,
) -> Result<Zeroizing<[u8; KEY_LEN]>, CryptoError> {
    if salt.len() < 8 {
        return Err(CryptoError::InvalidKdfParams);
    }
    let argon = params.argon2()?;
    let mut key = Zeroizing::new([0u8; KEY_LEN]);
    argon
        .hash_password_into(passphrase, salt, &mut key[..])
        .map_err(|_| CryptoError::KeyDerivation)?;
    Ok(key)
}

/// Fill a fixed-size array from the OS CSPRNG.
pub fn random_bytes<const N: usize>() -> Result<[u8; N], CryptoError> {
    let mut buf = [0u8; N];
    getrandom::fill(&mut buf).map_err(|e| CryptoError::Randomness(e.to_string()))?;
    Ok(buf)
}

/// XChaCha20-Poly1305 seal. The caller owns nonce uniqueness (we generate it randomly).
pub fn seal(
    key: &[u8],
    nonce: &[u8; NONCE_LEN],
    plaintext: &[u8],
    aad: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    let cipher = XChaCha20Poly1305::new_from_slice(key).map_err(|_| CryptoError::Encrypt)?;
    cipher
        .encrypt(
            nonce.into(),
            Payload {
                msg: plaintext,
                aad,
            },
        )
        .map_err(|_| CryptoError::Encrypt)
}

/// XChaCha20-Poly1305 open. Plaintext is zeroized when the returned buffer drops.
pub fn open(
    key: &[u8],
    nonce: &[u8; NONCE_LEN],
    ciphertext: &[u8],
    aad: &[u8],
) -> Result<Zeroizing<Vec<u8>>, CryptoError> {
    let cipher = XChaCha20Poly1305::new_from_slice(key).map_err(|_| CryptoError::Decrypt)?;
    cipher
        .decrypt(
            nonce.into(),
            Payload {
                msg: ciphertext,
                aad,
            },
        )
        .map(Zeroizing::new)
        .map_err(|_| CryptoError::Decrypt)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EnvelopeHeader {
    pub params: KdfParams,
    pub salt: [u8; SALT_LEN],
    pub nonce: [u8; NONCE_LEN],
    pub ciphertext_len: usize,
}

#[derive(Debug)]
pub struct ParsedEnvelope {
    pub header: EnvelopeHeader,
    pub ciphertext: Vec<u8>,
}

/// Construct the sealed envelope bytes. `nonce` must be unique for this key.
pub fn build_envelope(
    magic: &[u8; MAGIC_LEN],
    params: &KdfParams,
    salt: &[u8; SALT_LEN],
    nonce: &[u8; NONCE_LEN],
    ciphertext: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    params.validate()?;
    if ciphertext.len() > MAX_CIPHERTEXT {
        return Err(CryptoError::TooLarge);
    }
    let mut out = Vec::with_capacity(ENVELOPE_HEADER_LEN + ciphertext.len());
    out.extend_from_slice(magic);
    out.push(ENVELOPE_VERSION);
    out.push(KDF_ARGON2ID);
    out.extend_from_slice(&params.m_cost.to_le_bytes());
    out.extend_from_slice(&params.t_cost.to_le_bytes());
    out.extend_from_slice(&params.p_cost.to_le_bytes());
    out.extend_from_slice(salt);
    out.extend_from_slice(nonce);
    out.extend_from_slice(&(ciphertext.len() as u64).to_le_bytes());
    out.extend_from_slice(ciphertext);
    Ok(out)
}

fn read_u32(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

/// Validate the fixed-size header prefix and return the parsed header plus the exact total
/// envelope length it declares. This performs no ciphertext allocation and no KDF work, so
/// file readers can reject bad magic, versions, lengths and KDF bounds up front.
pub fn parse_envelope_prefix(
    bytes: &[u8],
    magic: &[u8; MAGIC_LEN],
) -> Result<(EnvelopeHeader, usize), CryptoError> {
    if bytes.len() < ENVELOPE_HEADER_LEN {
        return Err(CryptoError::Truncated);
    }
    if &bytes[..MAGIC_LEN] != magic {
        return Err(CryptoError::BadMagic);
    }
    if bytes[MAGIC_LEN] != ENVELOPE_VERSION {
        return Err(CryptoError::UnsupportedVersion);
    }
    if bytes[MAGIC_LEN + 1] != KDF_ARGON2ID {
        return Err(CryptoError::UnsupportedKdf);
    }
    let params = KdfParams {
        m_cost: read_u32(bytes, 10),
        t_cost: read_u32(bytes, 14),
        p_cost: read_u32(bytes, 18),
    };
    params.validate()?;

    let mut salt = [0u8; SALT_LEN];
    salt.copy_from_slice(&bytes[22..22 + SALT_LEN]);
    let mut nonce = [0u8; NONCE_LEN];
    nonce.copy_from_slice(&bytes[22 + SALT_LEN..22 + SALT_LEN + NONCE_LEN]);
    let len_at = 22 + SALT_LEN + NONCE_LEN;
    let ct_len_u64 = u64::from_le_bytes([
        bytes[len_at],
        bytes[len_at + 1],
        bytes[len_at + 2],
        bytes[len_at + 3],
        bytes[len_at + 4],
        bytes[len_at + 5],
        bytes[len_at + 6],
        bytes[len_at + 7],
    ]);
    if ct_len_u64 > MAX_CIPHERTEXT as u64 {
        return Err(CryptoError::TooLarge);
    }
    let ct_len = ct_len_u64 as usize;
    let total = ENVELOPE_HEADER_LEN
        .checked_add(ct_len)
        .ok_or(CryptoError::TooLarge)?;
    Ok((
        EnvelopeHeader {
            params,
            salt,
            nonce,
            ciphertext_len: ct_len,
        },
        total,
    ))
}

/// Parse and validate a sealed envelope. Rejects truncation, trailing bytes, unknown
/// versions and out-of-range KDF parameters before any expensive operation.
pub fn parse_envelope(
    bytes: &[u8],
    magic: &[u8; MAGIC_LEN],
) -> Result<ParsedEnvelope, CryptoError> {
    let (header, total) = parse_envelope_prefix(bytes, magic)?;
    if bytes.len() != total {
        return Err(CryptoError::LengthMismatch);
    }
    Ok(ParsedEnvelope {
        header,
        ciphertext: bytes[ENVELOPE_HEADER_LEN..].to_vec(),
    })
}

/// Parse only the header (used by `status`); the full payload still has to be structurally
/// valid, but no key derivation or AEAD work is performed.
pub fn parse_envelope_header(
    bytes: &[u8],
    magic: &[u8; MAGIC_LEN],
) -> Result<EnvelopeHeader, CryptoError> {
    Ok(parse_envelope(bytes, magic)?.header)
}

/// Encrypt a payload with a fresh random salt, nonce and the given KDF parameters.
pub fn seal_with_passphrase(
    passphrase: &[u8],
    plaintext: &[u8],
    aad: &[u8],
    magic: &[u8; MAGIC_LEN],
    params: &KdfParams,
) -> Result<Vec<u8>, CryptoError> {
    let salt: [u8; SALT_LEN] = random_bytes()?;
    let nonce: [u8; NONCE_LEN] = random_bytes()?;
    let key = derive_key(passphrase, &salt, params)?;
    let ciphertext = seal(&key[..], &nonce, plaintext, aad)?;
    build_envelope(magic, params, &salt, &nonce, &ciphertext)
}

/// Decrypt an envelope with a passphrase. Returns the plaintext (zeroizing) and the
/// authenticated header.
pub fn open_with_passphrase(
    passphrase: &[u8],
    bytes: &[u8],
    aad: &[u8],
    magic: &[u8; MAGIC_LEN],
) -> Result<(Zeroizing<Vec<u8>>, EnvelopeHeader), CryptoError> {
    let parsed = parse_envelope(bytes, magic)?;
    let key = derive_key(passphrase, &parsed.header.salt, &parsed.header.params)?;
    let plaintext = open(&key[..], &parsed.header.nonce, &parsed.ciphertext, aad)?;
    Ok((plaintext, parsed.header))
}
