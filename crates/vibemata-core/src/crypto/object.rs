//! Encrypted objects: one per note, attachment, folder or settings file.
//!
//! ```text
//! offset  length  field
//! 0       6       magic "VMNOBJ"
//! 6       2       format version, u16 LE (1)
//! 8       16      object ID
//! 24      24      nonce of the wrapped file key
//! 48      48      file key, sealed with the vault's key-wrapping key (AAD: bytes 0..24)
//! 96      24      nonce of the metadata block
//! 120     4072    metadata (4056 bytes), sealed with the file key (AAD: bytes 0..24)
//! 4192    …       content, padded with Padmé and sealed with STREAM (AAD: bytes 0..24)
//! ```
//!
//! The authoritative description is `docs/encrypted-vault-format.md`.

use zeroize::Zeroizing;

use super::id::{ID_LEN, ObjectId};
use super::keys::VaultKeys;
use super::padme::padme;
use super::stream::{NONCE_PREFIX_LEN, open_stream, sealed_len, seal_stream};
use super::{CryptoError, KEY_LEN, NONCE_LEN, OsRandom, Random, TAG_LEN, malformed, open, open_key, random_array, random_key, seal};

const MAGIC: &[u8; 6] = b"VMNOBJ";
const VERSION: u16 = 1;
const PREFIX_LEN: usize = MAGIC.len() + 2 + ID_LEN;
const WRAPPED_KEY_LEN: usize = NONCE_LEN + KEY_LEN + TAG_LEN;
const META_BLOCK_LEN: usize = 4096;
const META_PLAIN_LEN: usize = META_BLOCK_LEN - NONCE_LEN - TAG_LEN;
/// Length of everything before the content: the part read to learn an object's name and place.
pub const HEADER_LEN: usize = PREFIX_LEN + WRAPPED_KEY_LEN + META_BLOCK_LEN;
/// Longest name, in bytes of UTF-8.
pub const MAX_NAME_LEN: usize = 255;

// Offsets in the metadata plaintext.
const M_KIND: usize = 0;
const M_FLAGS: usize = 1;
const M_NAME_LEN: usize = 2;
const M_PARENT: usize = 4;
const M_CONTENT_LEN: usize = M_PARENT + ID_LEN;
const M_NONCE_PREFIX: usize = M_CONTENT_LEN + 8;
const M_NAME: usize = M_NONCE_PREFIX + NONCE_PREFIX_LEN;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ObjectKind {
    Note,
    Attachment,
    Folder,
    /// The vault's settings (`link_style`, `attachment_folder`). Has an empty name
    /// and the top folder as parent.
    Settings,
}

impl ObjectKind {
    pub(crate) fn to_byte(self) -> u8 {
        match self {
            Self::Note => 1,
            Self::Attachment => 2,
            Self::Folder => 3,
            Self::Settings => 4,
        }
    }

    pub(crate) fn from_byte(byte: u8) -> Option<Self> {
        Some(match byte {
            1 => Self::Note,
            2 => Self::Attachment,
            3 => Self::Folder,
            4 => Self::Settings,
            _ => return None,
        })
    }
}

/// What the encrypted metadata block says about an object.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Metadata {
    pub kind: ObjectKind,
    /// [`ObjectId::ROOT`] for objects in the vault's top folder.
    pub parent: ObjectId,
    /// The file or folder name, without any path.
    pub name: String,
}

impl Metadata {
    fn check(&self, content_len: u64) -> Result<(), CryptoError> {
        let name = self.name.as_str();
        if self.kind == ObjectKind::Settings {
            if !name.is_empty() || !self.parent.is_root() {
                return Err(malformed("the settings object must have no name and sit in the top folder"));
            }
        } else if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\0']) {
            return Err(malformed("an object has an invalid name"));
        }
        if name.len() > MAX_NAME_LEN {
            return Err(malformed("an object's name is longer than 255 bytes"));
        }
        if self.kind == ObjectKind::Folder && content_len != 0 {
            return Err(malformed("a folder object has content"));
        }
        padme(content_len).and_then(sealed_len).ok_or_else(|| malformed("an object's content is too large"))?;
        Ok(())
    }
}

/// The plaintext of a metadata block: the metadata, plus what ties it to the content.
struct MetaBlock {
    metadata: Metadata,
    content_len: u64,
    nonce_prefix: [u8; NONCE_PREFIX_LEN],
}

impl MetaBlock {
    fn encode(&self) -> Result<Zeroizing<Vec<u8>>, CryptoError> {
        self.metadata.check(self.content_len)?;
        let name = self.metadata.name.as_bytes();
        let mut out = Zeroizing::new(vec![0u8; META_PLAIN_LEN]);
        out[M_KIND] = self.metadata.kind.to_byte();
        out[M_FLAGS] = 0;
        out[M_NAME_LEN..M_PARENT].copy_from_slice(&(name.len() as u16).to_le_bytes());
        out[M_PARENT..M_CONTENT_LEN].copy_from_slice(self.metadata.parent.as_bytes());
        out[M_CONTENT_LEN..M_NONCE_PREFIX].copy_from_slice(&self.content_len.to_le_bytes());
        out[M_NONCE_PREFIX..M_NAME].copy_from_slice(&self.nonce_prefix);
        out[M_NAME..M_NAME + name.len()].copy_from_slice(name);
        Ok(out)
    }

    /// Parses a decrypted metadata block. Only the encoding [`MetaBlock::encode`]
    /// produces is accepted: unknown kinds, flags or non-zero padding are refused.
    fn decode(plain: &[u8]) -> Result<Self, CryptoError> {
        if plain.len() != META_PLAIN_LEN {
            return Err(malformed("an object's metadata block has the wrong length"));
        }
        let kind = ObjectKind::from_byte(plain[M_KIND]).ok_or_else(|| malformed("an object has an unknown kind"))?;
        if plain[M_FLAGS] != 0 {
            return Err(malformed("an object has unknown flags"));
        }
        let name_len = usize::from(u16::from_le_bytes([plain[M_NAME_LEN], plain[M_NAME_LEN + 1]]));
        if name_len > MAX_NAME_LEN {
            return Err(malformed("an object's name is longer than 255 bytes"));
        }
        let name_end = M_NAME + name_len;
        if plain[name_end..].iter().any(|&b| b != 0) {
            return Err(malformed("an object's metadata block has non-zero padding"));
        }
        let name = std::str::from_utf8(&plain[M_NAME..name_end])
            .map_err(|_| malformed("an object's name is not valid UTF-8"))?
            .to_string();
        let parent = ObjectId::from_bytes(plain[M_PARENT..M_CONTENT_LEN].try_into().expect("16 bytes"));
        let content_len = u64::from_le_bytes(plain[M_CONTENT_LEN..M_NONCE_PREFIX].try_into().expect("8 bytes"));
        let nonce_prefix = plain[M_NONCE_PREFIX..M_NAME].try_into().expect("19 bytes");
        let metadata = Metadata { kind, parent, name };
        metadata.check(content_len)?;
        Ok(Self { metadata, content_len, nonce_prefix })
    }
}

fn prefix(id: ObjectId) -> [u8; PREFIX_LEN] {
    let mut out = [0u8; PREFIX_LEN];
    out[..MAGIC.len()].copy_from_slice(MAGIC);
    out[MAGIC.len()..MAGIC.len() + 2].copy_from_slice(&VERSION.to_le_bytes());
    out[MAGIC.len() + 2..].copy_from_slice(id.as_bytes());
    out
}

/// Encrypts a whole object: header and content.
pub fn seal_object(keys: &VaultKeys, id: ObjectId, metadata: &Metadata, content: &[u8]) -> Result<Vec<u8>, CryptoError> {
    seal_object_with(keys, id, metadata, content, &mut OsRandom)
}

pub(crate) fn seal_object_with(
    keys: &VaultKeys,
    id: ObjectId,
    metadata: &Metadata,
    content: &[u8],
    rng: &mut dyn Random,
) -> Result<Vec<u8>, CryptoError> {
    if id.is_root() {
        return Err(malformed("the top folder has no object"));
    }
    let content_len = content.len() as u64;
    metadata.check(content_len)?;
    // Random draws, in this order: file key, STREAM nonce prefix, then those of `seal_header`.
    let file_key = random_key(rng)?;
    let nonce_prefix: [u8; NONCE_PREFIX_LEN] = random_array(rng)?;
    let block = MetaBlock { metadata: metadata.clone(), content_len, nonce_prefix };
    let mut out = seal_header(keys, id, &file_key, &block, rng)?;

    let padded_len = padme(content_len).ok_or_else(|| malformed("the content is too large"))?;
    let mut padded = Zeroizing::new(content.to_vec());
    padded.resize(usize::try_from(padded_len).map_err(|_| malformed("the content is too large"))?, 0);
    out.extend_from_slice(&seal_stream(&file_key, &nonce_prefix, &prefix(id), &padded)?);
    Ok(out)
}

/// Seals the prefix, wrapped file key and metadata block: the first [`HEADER_LEN`] bytes.
/// Random draws, in this order: the wrap nonce, then the metadata nonce.
fn seal_header(
    keys: &VaultKeys,
    id: ObjectId,
    file_key: &[u8; KEY_LEN],
    block: &MetaBlock,
    rng: &mut dyn Random,
) -> Result<Vec<u8>, CryptoError> {
    let aad = prefix(id);
    let wrap_nonce: [u8; NONCE_LEN] = random_array(rng)?;
    let meta_nonce: [u8; NONCE_LEN] = random_array(rng)?;
    let mut out = Vec::with_capacity(HEADER_LEN);
    out.extend_from_slice(&aad);
    out.extend_from_slice(&wrap_nonce);
    out.extend_from_slice(&seal(keys.wrap_key(), &wrap_nonce, &aad, file_key)?);
    out.extend_from_slice(&meta_nonce);
    out.extend_from_slice(&seal(file_key, &meta_nonce, &aad, &block.encode()?)?);
    debug_assert_eq!(out.len(), HEADER_LEN);
    Ok(out)
}

/// A decrypted object header: the object's metadata and the key to its content.
pub struct ObjectHeader {
    id: ObjectId,
    metadata: Metadata,
    content_len: u64,
    nonce_prefix: [u8; NONCE_PREFIX_LEN],
    file_key: Zeroizing<[u8; KEY_LEN]>,
}

impl std::fmt::Debug for ObjectHeader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ObjectHeader")
            .field("id", &self.id)
            .field("metadata", &self.metadata)
            .field("content_len", &self.content_len)
            .finish_non_exhaustive()
    }
}

impl ObjectHeader {
    /// Decrypts the first [`HEADER_LEN`] bytes of an object. `expected_id` comes from the
    /// object's file name; an object whose header names another ID is refused, so an
    /// object copied under another name is detected.
    pub fn open(keys: &VaultKeys, expected_id: ObjectId, object: &[u8]) -> Result<Self, CryptoError> {
        let head = object.get(..HEADER_LEN).ok_or_else(|| malformed("the object is shorter than its header"))?;
        if head[..MAGIC.len()] != *MAGIC {
            return Err(malformed("the file is not a Vibemata object"));
        }
        let version = u16::from_le_bytes([head[MAGIC.len()], head[MAGIC.len() + 1]]);
        if version != VERSION {
            return Err(malformed(format!("the object has the unknown format version {version}")));
        }
        let aad = prefix(expected_id);
        if head[..PREFIX_LEN] != aad {
            return Err(malformed("the object's ID does not match its file name"));
        }
        const WRAPPED: usize = PREFIX_LEN + NONCE_LEN;
        const META_NONCE: usize = WRAPPED + KEY_LEN + TAG_LEN;
        const SEALED_META: usize = META_NONCE + NONCE_LEN;
        let wrap_nonce: [u8; NONCE_LEN] = head[PREFIX_LEN..WRAPPED].try_into().expect("24 bytes");
        let meta_nonce: [u8; NONCE_LEN] = head[META_NONCE..SEALED_META].try_into().expect("24 bytes");

        let file_key = open_key(keys.wrap_key(), &wrap_nonce, &aad, &head[WRAPPED..META_NONCE])?;
        let plain = Zeroizing::new(open(&file_key, &meta_nonce, &aad, &head[SEALED_META..])?);
        let block = MetaBlock::decode(&plain)?;
        if block.metadata.parent == expected_id {
            return Err(malformed("an object is its own parent"));
        }
        Ok(Self {
            id: expected_id,
            metadata: block.metadata,
            content_len: block.content_len,
            nonce_prefix: block.nonce_prefix,
            file_key,
        })
    }

    pub fn id(&self) -> ObjectId {
        self.id
    }

    pub fn metadata(&self) -> &Metadata {
        &self.metadata
    }

    /// Length of the content before padding.
    pub fn content_len(&self) -> u64 {
        self.content_len
    }

    /// The length the whole object file must have.
    pub fn object_len(&self) -> u64 {
        // `MetaBlock::decode` checked that this does not overflow.
        let sealed = padme(self.content_len).and_then(sealed_len).unwrap_or(u64::MAX);
        sealed.saturating_add(HEADER_LEN as u64)
    }

    /// Decrypts the content of the whole object file `object`, whose header this is.
    pub fn open_content(&self, object: &[u8]) -> Result<Vec<u8>, CryptoError> {
        if object.len() as u64 != self.object_len() {
            return Err(malformed("the object's length does not match its content length"));
        }
        let mut plain = open_stream(&self.file_key, &self.nonce_prefix, &prefix(self.id), &object[HEADER_LEN..])?;
        let content_len = usize::try_from(self.content_len).map_err(|_| malformed("the content is too large"))?;
        if plain.get(content_len..).is_none_or(|padding| padding.iter().any(|&b| b != 0)) {
            return Err(malformed("the object's padding is not zero"));
        }
        plain.truncate(content_len);
        Ok(plain)
    }

    /// A new header for a rename or move: the content, and so every byte after
    /// [`HEADER_LEN`], stays as it is.
    pub fn reseal(&self, keys: &VaultKeys, parent: ObjectId, name: &str) -> Result<Vec<u8>, CryptoError> {
        self.reseal_with(keys, parent, name, &mut OsRandom)
    }

    fn reseal_with(&self, keys: &VaultKeys, parent: ObjectId, name: &str, rng: &mut dyn Random) -> Result<Vec<u8>, CryptoError> {
        if parent == self.id {
            return Err(malformed("an object cannot be its own parent"));
        }
        let metadata = Metadata { kind: self.metadata.kind, parent, name: name.to_string() };
        let block = MetaBlock { metadata, content_len: self.content_len, nonce_prefix: self.nonce_prefix };
        seal_header(keys, self.id, &self.file_key, &block, rng)
    }
}

#[cfg(feature = "fuzzing")]
pub(crate) mod fuzzing {
    /// Parses `plain` as a decrypted metadata block; it is padded or cut to the block size.
    pub fn decode_metadata(plain: &[u8]) {
        let mut block = vec![0u8; super::META_PLAIN_LEN];
        let len = plain.len().min(block.len());
        block[..len].copy_from_slice(&plain[..len]);
        let _ = super::MetaBlock::decode(&block);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::keys::MasterKey;
    use crate::crypto::test_rng::CountingRandom;

    fn keys() -> VaultKeys {
        MasterKey::from_bytes([3; KEY_LEN]).vault_keys()
    }

    fn note(name: &str) -> Metadata {
        Metadata { kind: ObjectKind::Note, parent: ObjectId::ROOT, name: name.to_string() }
    }

    fn id() -> ObjectId {
        ObjectId::from_bytes([5; ID_LEN])
    }

    #[test]
    fn round_trips_header_and_content() {
        let keys = keys();
        for len in [0usize, 1, 9, 1000, 64 * 1024, 200_000] {
            let content: Vec<u8> = (0..len).map(|i| (i % 7) as u8 + b'a').collect();
            let object = seal_object(&keys, id(), &note("Hello.md"), &content).unwrap();
            let header = ObjectHeader::open(&keys, id(), &object).unwrap();
            assert_eq!(header.metadata(), &note("Hello.md"));
            assert_eq!(header.content_len(), len as u64);
            assert_eq!(header.object_len(), object.len() as u64);
            assert_eq!(header.open_content(&object).unwrap(), content, "len {len}");
        }
    }

    #[test]
    fn opening_needs_only_the_header() {
        let keys = keys();
        let object = seal_object(&keys, id(), &note("a.md"), &[b'x'; 100_000]).unwrap();
        let header = ObjectHeader::open(&keys, id(), &object[..HEADER_LEN]).unwrap();
        assert_eq!(header.metadata().name, "a.md");
        assert!(ObjectHeader::open(&keys, id(), &object[..HEADER_LEN - 1]).is_err());
    }

    #[test]
    fn reseal_changes_only_the_header() {
        let keys = keys();
        let folder = ObjectId::from_bytes([9; ID_LEN]);
        let object = seal_object(&keys, id(), &note("old.md"), b"body").unwrap();
        let header = ObjectHeader::open(&keys, id(), &object).unwrap();
        let new_head = header.reseal(&keys, folder, "new.md").unwrap();
        assert_eq!(new_head.len(), HEADER_LEN);

        let mut renamed = new_head;
        renamed.extend_from_slice(&object[HEADER_LEN..]);
        let header = ObjectHeader::open(&keys, id(), &renamed).unwrap();
        assert_eq!(header.metadata(), &Metadata { parent: folder, ..note("new.md") });
        assert_eq!(header.open_content(&renamed).unwrap(), b"body");
        assert!(header.reseal(&keys, id(), "self.md").is_err());
    }

    #[test]
    fn an_old_header_does_not_open_new_content() {
        let keys = keys();
        let v1 = seal_object(&keys, id(), &note("a.md"), b"first").unwrap();
        let v2 = seal_object(&keys, id(), &note("a.md"), b"other").unwrap();
        let mut mixed = v1[..HEADER_LEN].to_vec();
        mixed.extend_from_slice(&v2[HEADER_LEN..]);
        let header = ObjectHeader::open(&keys, id(), &mixed).unwrap();
        assert!(header.open_content(&mixed).is_err());
    }

    #[test]
    fn refuses_an_object_under_another_name_or_key() {
        let keys = keys();
        let object = seal_object(&keys, id(), &note("a.md"), b"x").unwrap();
        let other = ObjectId::from_bytes([6; ID_LEN]);
        assert!(matches!(ObjectHeader::open(&keys, other, &object), Err(CryptoError::Malformed(_))));
        let wrong = MasterKey::from_bytes([4; KEY_LEN]).vault_keys();
        assert!(matches!(ObjectHeader::open(&wrong, id(), &object), Err(CryptoError::Decrypt)));
    }

    #[test]
    fn detects_any_flipped_byte() {
        let keys = keys();
        let object = seal_object(&keys, id(), &note("a.md"), &[b'x'; 70_000]).unwrap();
        // One position in each region: prefix, wrap nonce, wrapped key, metadata nonce,
        // metadata, first and last content segment.
        for at in [3, 30, 60, 100, 2000, HEADER_LEN + 10, object.len() - 1] {
            let mut damaged = object.clone();
            damaged[at] ^= 1;
            let result = ObjectHeader::open(&keys, id(), &damaged).and_then(|h| h.open_content(&damaged));
            assert!(result.is_err(), "flip at {at} went unnoticed");
        }
        let mut longer = object.clone();
        longer.push(0);
        let header = ObjectHeader::open(&keys, id(), &longer).unwrap();
        assert!(header.open_content(&longer).is_err());
    }

    #[test]
    fn refuses_invalid_metadata() {
        let keys = keys();
        let folder = Metadata { kind: ObjectKind::Folder, ..note("Projects") };
        assert!(seal_object(&keys, id(), &folder, b"").is_ok());
        assert!(seal_object(&keys, id(), &folder, b"content").is_err());
        let settings = Metadata { kind: ObjectKind::Settings, parent: ObjectId::ROOT, name: String::new() };
        assert!(seal_object(&keys, id(), &settings, b"link_style = \"wiki\"").is_ok());
        assert!(seal_object(&keys, id(), &Metadata { name: "s".into(), ..settings }, b"").is_err());
        for name in ["", ".", "..", "a/b", "nul\0", &"x".repeat(256)] {
            assert!(seal_object(&keys, id(), &note(name), b"").is_err(), "{name:?}");
        }
        assert!(seal_object(&keys, id(), &note(&"é".repeat(127)), b"").is_ok());
        assert!(seal_object(&keys, ObjectId::ROOT, &note("a.md"), b"").is_err());
    }

    #[test]
    fn metadata_decoding_is_strict() {
        let block = MetaBlock { metadata: note("a.md"), content_len: 3, nonce_prefix: [1; NONCE_PREFIX_LEN] };
        let plain = block.encode().unwrap();
        assert!(MetaBlock::decode(&plain).is_ok());
        for (at, value) in [(M_KIND, 0), (M_KIND, 5), (M_FLAGS, 1), (M_NAME_LEN, 0xff), (M_NAME + 10, 1), (META_PLAIN_LEN - 1, 1)] {
            let mut bad = plain.clone();
            bad[at] = value;
            assert!(MetaBlock::decode(&bad).is_err(), "byte {at} = {value}");
        }
        let mut not_utf8 = plain.clone();
        not_utf8[M_NAME] = 0xff;
        assert!(MetaBlock::decode(&not_utf8).is_err());
        assert!(MetaBlock::decode(&plain[1..]).is_err());
    }

    #[test]
    fn sealing_is_deterministic_given_the_random_source() {
        let keys = keys();
        let a = seal_object_with(&keys, id(), &note("a.md"), b"x", &mut CountingRandom::new()).unwrap();
        let b = seal_object_with(&keys, id(), &note("a.md"), b"x", &mut CountingRandom::new()).unwrap();
        assert_eq!(a, b);
    }
}
