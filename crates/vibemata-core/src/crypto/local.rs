//! Encryption of what a device keeps about an encrypted vault outside it: the index
//! snapshot, the object-tree snapshot and the workspace state (ADR-0012, "Local data
//! on trusted devices"). None of it can be read while the vault is locked.
//!
//! A sealed local file is
//! `"VMNLOC" ‖ u16 version (1) ‖ nonce (24) ‖ seal(local key, nonce, bytes 0..8 ‖ purpose, data)`.
//! The purpose (for example `"index"`) is authenticated, so one kind of file cannot
//! be passed off as another.

use std::fmt;
use std::sync::Arc;

use zeroize::Zeroizing;

use super::{CryptoError, KEY_LEN, NONCE_LEN, OsRandom, Random, malformed, open, random_array, seal};

const MAGIC: &[u8; 6] = b"VMNLOC";
const VERSION: u16 = 1;
const PREFIX_LEN: usize = MAGIC.len() + 2;

/// The key for local data of one encrypted vault. Cheap to clone: clones share the key.
#[derive(Clone)]
pub struct LocalKey(Arc<Zeroizing<[u8; KEY_LEN]>>);

impl LocalKey {
    pub(crate) fn new(key: Zeroizing<[u8; KEY_LEN]>) -> Self {
        Self(Arc::new(key))
    }

    /// Encrypts `data` for a local file whose kind is `purpose`.
    pub fn seal(&self, purpose: &str, data: &[u8]) -> Result<Vec<u8>, CryptoError> {
        self.seal_with(purpose, data, &mut OsRandom)
    }

    pub(crate) fn seal_with(&self, purpose: &str, data: &[u8], rng: &mut dyn Random) -> Result<Vec<u8>, CryptoError> {
        let nonce: [u8; NONCE_LEN] = random_array(rng)?;
        let mut out = Vec::with_capacity(PREFIX_LEN + NONCE_LEN + data.len() + super::TAG_LEN);
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&VERSION.to_le_bytes());
        let aad = [&out[..PREFIX_LEN], purpose.as_bytes()].concat();
        out.extend_from_slice(&nonce);
        out.extend_from_slice(&seal(&self.0, &nonce, &aad, data)?);
        Ok(out)
    }

    /// Reverses [`LocalKey::seal`]. Fails if the file is damaged, belongs to another
    /// vault, or was sealed for another purpose.
    pub fn open(&self, purpose: &str, sealed: &[u8]) -> Result<Vec<u8>, CryptoError> {
        let (prefix, rest) = sealed.split_at_checked(PREFIX_LEN).ok_or_else(|| malformed("the local file is cut off"))?;
        if &prefix[..MAGIC.len()] != MAGIC.as_slice() {
            return Err(malformed("the file is not a sealed local file"));
        }
        if prefix[MAGIC.len()..] != VERSION.to_le_bytes() {
            return Err(malformed("the local file has an unknown format version"));
        }
        let (nonce, body) = rest.split_first_chunk::<NONCE_LEN>().ok_or_else(|| malformed("the local file is cut off"))?;
        let aad = [prefix, purpose.as_bytes()].concat();
        open(&self.0, nonce, &aad, body)
    }
}

impl fmt::Debug for LocalKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("LocalKey(…)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(byte: u8) -> LocalKey {
        LocalKey::new(Zeroizing::new([byte; KEY_LEN]))
    }

    #[test]
    fn round_trips_and_binds_the_purpose_and_key() {
        let sealed = key(1).seal("index", b"data").unwrap();
        assert_eq!(key(1).open("index", &sealed).unwrap(), b"data");
        assert!(matches!(key(1).open("workspace", &sealed), Err(CryptoError::Decrypt)));
        assert!(matches!(key(2).open("index", &sealed), Err(CryptoError::Decrypt)));
    }

    #[test]
    fn refuses_damaged_files() {
        let sealed = key(1).seal("index", b"data").unwrap();
        for at in [0, 7, 10, sealed.len() - 1] {
            let mut damaged = sealed.clone();
            damaged[at] ^= 1;
            assert!(key(1).open("index", &damaged).is_err(), "flip at {at}");
        }
        assert!(key(1).open("index", &sealed[..20]).is_err());
        assert!(key(1).open("index", b"").is_err());
    }
}
