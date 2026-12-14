//! End-to-end encryption of vaults (ADR-0012).
//!
//! This module implements the byte formats of `docs/encrypted-vault-format.md`:
//! object IDs and file names, the wrapped keys in `keys.toml`, and the objects
//! themselves (wrapped file key, fixed-size metadata block, STREAM-encrypted content).
//! It knows nothing about folders, paths or the file system; the encrypted storage
//! backend behind `Vault` builds on it.
//!
//! Keys live in types that are zeroed when dropped, and are never printed by `Debug`.

use std::error::Error;
use std::fmt;

use chacha20poly1305::aead::{Aead, Key, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use zeroize::Zeroizing;

mod id;
mod keys;
mod local;
mod object;
mod padme;
mod stream;
#[cfg(test)]
mod vectors;

pub use id::{ObjectFileName, ObjectId};
pub use keys::{Argon2Settings, KeyFile, MasterKey, NewKeys, RecoveryKey, VaultKeys};
pub use local::LocalKey;
pub use object::{HEADER_LEN, MAX_NAME_LEN, Metadata, ObjectHeader, ObjectKind, seal_object};

/// The value of `encryption` in `.vibemata/vault.toml` for this format.
pub const ENCRYPTION_FORMAT: &str = "vmn-e2ee-1";

pub(crate) const KEY_LEN: usize = 32;
pub(crate) const NONCE_LEN: usize = 24;
pub(crate) const TAG_LEN: usize = 16;

#[derive(Debug)]
pub enum CryptoError {
    /// Data failed authentication: it was damaged, altered, or encrypted with another key.
    Decrypt,
    /// The passphrase or recovery key does not open this vault.
    WrongKey,
    /// The data does not follow the format; the text says what is wrong.
    Malformed(String),
    /// The operating system could not provide random bytes.
    Random(getrandom::Error),
    /// Argon2id refused its settings.
    KeyDerivation(argon2::Error),
}

impl fmt::Display for CryptoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Decrypt => f.write_str("the data is damaged or was altered"),
            Self::WrongKey => f.write_str("the passphrase or recovery key is wrong"),
            Self::Malformed(reason) => f.write_str(reason),
            Self::Random(e) => write!(f, "cannot get random bytes from the system: {e}"),
            Self::KeyDerivation(e) => write!(f, "cannot derive the key from the passphrase: {e}"),
        }
    }
}

impl Error for CryptoError {}

pub(crate) fn malformed(reason: impl Into<String>) -> CryptoError {
    CryptoError::Malformed(reason.into())
}

/// A source of random bytes. Production code uses [`OsRandom`]; tests use a
/// predictable source so that the test vectors in the specification can be reproduced.
pub(crate) trait Random {
    fn fill(&mut self, buf: &mut [u8]) -> Result<(), CryptoError>;
}

pub(crate) struct OsRandom;

impl Random for OsRandom {
    fn fill(&mut self, buf: &mut [u8]) -> Result<(), CryptoError> {
        getrandom::fill(buf).map_err(CryptoError::Random)
    }
}

pub(crate) fn random_array<const N: usize>(rng: &mut dyn Random) -> Result<[u8; N], CryptoError> {
    let mut out = [0u8; N];
    rng.fill(&mut out)?;
    Ok(out)
}

pub(crate) fn random_key(rng: &mut dyn Random) -> Result<Zeroizing<[u8; KEY_LEN]>, CryptoError> {
    let mut key = Zeroizing::new([0u8; KEY_LEN]);
    rng.fill(&mut key[..])?;
    Ok(key)
}

fn cipher(key: &[u8; KEY_LEN]) -> XChaCha20Poly1305 {
    XChaCha20Poly1305::new(&Key::<XChaCha20Poly1305>::from(*key))
}

/// XChaCha20-Poly1305 encryption; the result is the ciphertext followed by the 16-byte tag.
pub(crate) fn seal(key: &[u8; KEY_LEN], nonce: &[u8; NONCE_LEN], aad: &[u8], msg: &[u8]) -> Result<Vec<u8>, CryptoError> {
    cipher(key)
        .encrypt(&XNonce::from(*nonce), Payload { msg, aad })
        .map_err(|_| malformed("the data is too large to encrypt"))
}

/// Reverses [`seal`]. Fails with [`CryptoError::Decrypt`] if anything does not authenticate.
pub(crate) fn open(key: &[u8; KEY_LEN], nonce: &[u8; NONCE_LEN], aad: &[u8], sealed: &[u8]) -> Result<Vec<u8>, CryptoError> {
    cipher(key)
        .decrypt(&XNonce::from(*nonce), Payload { msg: sealed, aad })
        .map_err(|_| CryptoError::Decrypt)
}

/// Like [`open`] for a sealed 32-byte key: the plaintext goes straight into zeroed-on-drop memory.
pub(crate) fn open_key(
    key: &[u8; KEY_LEN],
    nonce: &[u8; NONCE_LEN],
    aad: &[u8],
    sealed: &[u8],
) -> Result<Zeroizing<[u8; KEY_LEN]>, CryptoError> {
    let plain = Zeroizing::new(open(key, nonce, aad, sealed)?);
    let mut out = Zeroizing::new([0u8; KEY_LEN]);
    if plain.len() != KEY_LEN {
        return Err(malformed("a wrapped key has the wrong length"));
    }
    out.copy_from_slice(&plain);
    Ok(out)
}

/// Helpers for the fuzz targets in `fuzz/`, which can reach only public items.
#[cfg(feature = "fuzzing")]
pub mod fuzzing {
    pub use super::keys::fuzzing::fixed_keys;
    pub use super::object::fuzzing::decode_metadata;
}

#[cfg(test)]
pub(crate) mod test_rng {
    use super::{CryptoError, Random};

    /// Yields the bytes 0, 1, 2, …, 255, 0, 1, … in order, across calls.
    /// The test vectors in the specification are generated with this source.
    pub(crate) struct CountingRandom(u8);

    impl CountingRandom {
        pub(crate) fn new() -> Self {
            Self(0)
        }
    }

    impl Random for CountingRandom {
        fn fill(&mut self, buf: &mut [u8]) -> Result<(), CryptoError> {
            for byte in buf {
                *byte = self.0;
                self.0 = self.0.wrapping_add(1);
            }
            Ok(())
        }
    }
}
