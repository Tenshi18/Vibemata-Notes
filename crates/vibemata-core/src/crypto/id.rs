//! Object IDs and the file names of objects in `objects/`.

use std::fmt;
use std::path::PathBuf;
use std::sync::LazyLock;

use data_encoding::{Encoding, Specification};

use super::{CryptoError, OsRandom, Random, random_array};

pub(crate) const ID_LEN: usize = 16;
/// Length of an encoded ID: 128 bits in base32.
const ENCODED_LEN: usize = 26;
const EXTENSION: &str = ".vmo";

/// RFC 4648 base32 in lowercase, without padding. Decoding is strict: uppercase
/// letters and non-zero trailing bits are refused, so every ID has exactly one spelling.
static BASE32_LOWER: LazyLock<Encoding> = LazyLock::new(|| {
    let mut spec = Specification::new();
    spec.symbols.push_str("abcdefghijklmnopqrstuvwxyz234567");
    spec.encoding().expect("valid base32 alphabet")
});

/// The random 128-bit name of an object. The vault's top folder has the all-zero ID
/// and no object of its own.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ObjectId([u8; ID_LEN]);

impl ObjectId {
    pub const ROOT: Self = Self([0; ID_LEN]);

    pub fn from_bytes(bytes: [u8; ID_LEN]) -> Self {
        Self(bytes)
    }

    pub fn as_bytes(&self) -> &[u8; ID_LEN] {
        &self.0
    }

    pub fn is_root(&self) -> bool {
        *self == Self::ROOT
    }

    /// A new random ID, never [`ObjectId::ROOT`].
    pub fn random() -> Result<Self, CryptoError> {
        Self::random_with(&mut OsRandom)
    }

    pub(crate) fn random_with(rng: &mut dyn Random) -> Result<Self, CryptoError> {
        loop {
            let id = Self(random_array(rng)?);
            if !id.is_root() {
                return Ok(id);
            }
        }
    }

    /// Parses the 26-character lowercase base32 form.
    pub fn parse(text: &str) -> Option<Self> {
        if text.len() != ENCODED_LEN {
            return None;
        }
        let bytes = BASE32_LOWER.decode(text.as_bytes()).ok()?;
        Some(Self(bytes.try_into().ok()?))
    }

    /// `<id>.vmo`
    pub fn file_name(&self) -> String {
        format!("{self}{EXTENSION}")
    }

    /// `objects/<first two characters>/<id>.vmo`, relative to the vault root.
    pub fn relative_path(&self) -> PathBuf {
        let name = self.to_string();
        ["objects", &name[..2], &self.file_name()].iter().collect()
    }
}

impl fmt::Display for ObjectId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&BASE32_LOWER.encode(&self.0))
    }
}

impl fmt::Debug for ObjectId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ObjectId({self})")
    }
}

/// What a file name in `objects/` refers to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObjectFileName {
    /// `<id>.vmo`
    Object(ObjectId),
    /// `<id>.sync-conflict-<YYYYMMDD>-<HHMMSS>-<device>.vmo`, a copy Syncthing kept
    /// when two devices changed the same object.
    ConflictCopy(ObjectId),
}

impl ObjectFileName {
    /// Recognizes the name of an object file; anything else (temporary files,
    /// stray files) gives `None`.
    pub fn parse(name: &str) -> Option<Self> {
        let stem = name.strip_suffix(EXTENSION)?;
        let id = ObjectId::parse(stem.get(..ENCODED_LEN)?)?;
        let rest = &stem[ENCODED_LEN..];
        if rest.is_empty() {
            return Some(Self::Object(id));
        }
        is_conflict_marker(rest).then_some(Self::ConflictCopy(id))
    }

    pub fn id(&self) -> ObjectId {
        match self {
            Self::Object(id) | Self::ConflictCopy(id) => *id,
        }
    }
}

/// `.sync-conflict-YYYYMMDD-HHMMSS-XXXXXXX`, where the last part is Syncthing's
/// short device ID (seven characters of uppercase base32).
fn is_conflict_marker(text: &str) -> bool {
    let Some(rest) = text.strip_prefix(".sync-conflict-") else {
        return false;
    };
    let bytes = rest.as_bytes();
    bytes.len() == 8 + 1 + 6 + 1 + 7
        && bytes[..8].iter().all(u8::is_ascii_digit)
        && bytes[8] == b'-'
        && bytes[9..15].iter().all(u8::is_ascii_digit)
        && bytes[15] == b'-'
        && bytes[16..].iter().all(|b| b.is_ascii_uppercase() || (b'2'..=b'7').contains(b))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::test_rng::CountingRandom;

    #[test]
    fn encodes_to_26_lowercase_characters_and_back() {
        let id = ObjectId::random_with(&mut CountingRandom::new()).unwrap();
        let text = id.to_string();
        assert_eq!(text.len(), 26);
        assert!(text.bytes().all(|b| b.is_ascii_lowercase() || (b'2'..=b'7').contains(&b)));
        assert_eq!(ObjectId::parse(&text), Some(id));
    }

    #[test]
    fn root_is_all_a() {
        assert_eq!(ObjectId::ROOT.to_string(), "a".repeat(26));
    }

    #[test]
    fn refuses_other_spellings() {
        let text = ObjectId::from_bytes([0xff; 16]).to_string();
        assert_eq!(text, "77777777777777777777777774");
        // Uppercase, wrong length, and non-zero trailing bits.
        assert_eq!(ObjectId::parse(&ObjectId::ROOT.to_string().to_uppercase()), None);
        assert_eq!(ObjectId::parse(&text[..25]), None);
        assert_eq!(ObjectId::parse("77777777777777777777777777"), None);
    }

    #[test]
    fn relative_path_uses_a_two_character_subfolder() {
        let id = ObjectId::from_bytes([0xff; 16]);
        assert_eq!(id.relative_path(), PathBuf::from("objects/77/77777777777777777777777774.vmo"));
    }

    #[test]
    fn recognizes_objects_and_conflict_copies() {
        let id = ObjectId::from_bytes([7; 16]);
        assert_eq!(ObjectFileName::parse(&id.file_name()), Some(ObjectFileName::Object(id)));
        let copy = format!("{id}.sync-conflict-20261214-093015-ABCD2EF.vmo");
        assert_eq!(ObjectFileName::parse(&copy), Some(ObjectFileName::ConflictCopy(id)));
        for other in [
            format!("{id}.vmo.tmp"),
            format!("{id}.sync-conflict-2026121-093015-ABCD2EF.vmo"),
            format!("{id}.sync-conflict-20261214-093015-abcd2ef.vmo"),
            format!("{id}x.vmo"),
            "short.vmo".to_string(),
            "é".repeat(20),
        ] {
            assert_eq!(ObjectFileName::parse(&other), None, "{other}");
        }
    }
}
