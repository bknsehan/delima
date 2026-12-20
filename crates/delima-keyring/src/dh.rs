//! FreeDesktop Secret Service session encryption.
//!
//! Implements the two session algorithms in the spec:
//! - `plain`
//! - `dh-ietf1024-sha256-aes128-cbc-pkcs7`
//!
//! For the DH algorithm, the 1024-bit MODP Group 2 prime from RFC 2409 §6.2 with `g = 2`
//! is used. Public keys are unsigned big-endian byte strings. The shared secret is
//! left-padded to the 128-byte group width (libsecret/gnome-keyring do the same), then
//! HKDF-SHA256 with a NULL salt and empty info derives the 16-byte AES key. Secrets are
//! AES-128-CBC with PKCS#7 padding; the 16-byte IV travels in `Secret.parameters`.
//!
//! `num-bigint`, `sha2`, `hkdf`, `aes` and `cbc` provide all arithmetic and primitives.

use aes::Aes128;
use aes::cipher::{BlockDecryptMut, BlockEncryptMut, KeyIvInit, block_padding::Pkcs7};
use num_bigint::BigUint;
use sha2::Sha256;
use thiserror::Error;
use zeroize::Zeroizing;

use crate::crypto::{CryptoError, random_bytes};

pub const PLAIN_ALGORITHM: &str = "plain";
pub const DH_ALGORITHM: &str = "dh-ietf1024-sha256-aes128-cbc-pkcs7";
pub const DH_GROUP_BYTES: usize = 128;
pub const AES_KEY_LEN: usize = 16;
pub const AES_IV_LEN: usize = 16;

type Aes128CbcEnc = cbc::Encryptor<Aes128>;
type Aes128CbcDec = cbc::Decryptor<Aes128>;

// RFC 2409 §6.2, 1024-bit MODP Group 2 ("Second Oakley Group").
const GROUP_2_PRIME: [u8; DH_GROUP_BYTES] = [
    0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xC9, 0x0F, 0xDA, 0xA2, 0x21, 0x68, 0xC2, 0x34,
    0xC4, 0xC6, 0x62, 0x8B, 0x80, 0xDC, 0x1C, 0xD1, 0x29, 0x02, 0x4E, 0x08, 0x8A, 0x67, 0xCC, 0x74,
    0x02, 0x0B, 0xBE, 0xA6, 0x3B, 0x13, 0x9B, 0x22, 0x51, 0x4A, 0x08, 0x79, 0x8E, 0x34, 0x04, 0xDD,
    0xEF, 0x95, 0x19, 0xB3, 0xCD, 0x3A, 0x43, 0x1B, 0x30, 0x2B, 0x0A, 0x6D, 0xF2, 0x5F, 0x14, 0x37,
    0x4F, 0xE1, 0x35, 0x6D, 0x6D, 0x51, 0xC2, 0x45, 0xE4, 0x85, 0xB5, 0x76, 0x62, 0x5E, 0x7E, 0xC6,
    0xF4, 0x4C, 0x42, 0xE9, 0xA6, 0x37, 0xED, 0x6B, 0x0B, 0xFF, 0x5C, 0xB6, 0xF4, 0x06, 0xB7, 0xED,
    0xEE, 0x38, 0x6B, 0xFB, 0x5A, 0x89, 0x9F, 0xA5, 0xAE, 0x9F, 0x24, 0x11, 0x7C, 0x4B, 0x1F, 0xE6,
    0x49, 0x28, 0x66, 0x51, 0xEC, 0xE6, 0x53, 0x81, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
];

#[derive(Debug, Error)]
pub enum DhError {
    #[error("cryptographic error: {0}")]
    Crypto(#[from] CryptoError),
    #[error("invalid peer public key")]
    InvalidPublicKey,
    #[error("AES key/IV initialization failed")]
    AesInit,
    #[error("AES-CBC decryption failed (bad IV, padding, or key)")]
    AesDecrypt,
    #[error("AES-CBC encryption failed")]
    AesEncrypt,
    #[error("invalid IV length")]
    InvalidIv,
    #[error("HKDF expansion failed")]
    Hkdf,
}

fn prime() -> BigUint {
    BigUint::from_bytes_be(&GROUP_2_PRIME)
}

fn fixed_width(value: &BigUint, width: usize) -> Vec<u8> {
    let bytes = value.to_bytes_be();
    if bytes.len() >= width {
        bytes[bytes.len() - width..].to_vec()
    } else {
        let mut out = vec![0u8; width - bytes.len()];
        out.extend_from_slice(&bytes);
        out
    }
}

/// Ephemeral server-side DH key pair for one D-Bus session.
pub struct DhKeyPair {
    private: BigUint,
    public: Vec<u8>,
}

impl DhKeyPair {
    pub fn generate() -> Result<Self, DhError> {
        let p = prime();
        let modulus = &p - BigUint::from(2u32);
        let random: [u8; DH_GROUP_BYTES] = random_bytes()?;
        let mut private = BigUint::from_bytes_be(&random) % &modulus;
        private += BigUint::from(2u32);
        let public = BigUint::from(2u32).modpow(&private, &p);
        Ok(Self {
            private,
            public: fixed_width(&public, DH_GROUP_BYTES),
        })
    }

    /// Server public key, fixed 128 bytes, big-endian.
    pub fn public_bytes(&self) -> &[u8] {
        &self.public
    }

    /// Derive the 16-byte AES key from the client's public key. The shared secret is
    /// normalized to the 128-byte group width before HKDF, matching libsecret.
    pub fn derive_session_key(
        &self,
        peer_public: &[u8],
    ) -> Result<Zeroizing<[u8; AES_KEY_LEN]>, DhError> {
        if peer_public.is_empty() || peer_public.len() > 256 {
            return Err(DhError::InvalidPublicKey);
        }
        let p = prime();
        let peer = BigUint::from_bytes_be(peer_public);
        if peer <= BigUint::from(1u32) || peer >= &p - BigUint::from(1u32) {
            return Err(DhError::InvalidPublicKey);
        }
        let shared = peer.modpow(&self.private, &p);
        let shared_bytes = Zeroizing::new(fixed_width(&shared, DH_GROUP_BYTES));
        let mut key = Zeroizing::new([0u8; AES_KEY_LEN]);
        let hkdf = hkdf::Hkdf::<Sha256>::new(None, &shared_bytes);
        hkdf.expand(&[], &mut key[..]).map_err(|_| DhError::Hkdf)?;
        Ok(key)
    }
}

/// AES-128-CBC + PKCS#7 encryption with a fresh random IV. Returns `(iv, ciphertext)`.
pub fn encrypt_secret(
    key: &[u8; AES_KEY_LEN],
    plaintext: &[u8],
) -> Result<([u8; AES_IV_LEN], Vec<u8>), DhError> {
    let iv: [u8; AES_IV_LEN] = random_bytes()?;
    let cipher = Aes128CbcEnc::new_from_slices(key, &iv).map_err(|_| DhError::AesInit)?;
    let ciphertext = cipher.encrypt_padded_vec_mut::<Pkcs7>(plaintext);
    Ok((iv, ciphertext))
}

/// AES-128-CBC + PKCS#7 decryption.
pub fn decrypt_secret(
    key: &[u8; AES_KEY_LEN],
    iv: &[u8],
    ciphertext: &[u8],
) -> Result<Zeroizing<Vec<u8>>, DhError> {
    if iv.len() != AES_IV_LEN {
        return Err(DhError::InvalidIv);
    }
    if ciphertext.is_empty() || ciphertext.len() % 16 != 0 {
        return Err(DhError::AesDecrypt);
    }
    let cipher = Aes128CbcDec::new_from_slices(key, iv).map_err(|_| DhError::AesInit)?;
    cipher
        .decrypt_padded_vec_mut::<Pkcs7>(ciphertext)
        .map(Zeroizing::new)
        .map_err(|_| DhError::AesDecrypt)
}

/// Convenience for tests and callers that need a full handshake without D-Bus.
pub fn derive_shared_key(
    own: &DhKeyPair,
    peer_public: &[u8],
) -> Result<Zeroizing<[u8; AES_KEY_LEN]>, DhError> {
    own.derive_session_key(peer_public)
}
