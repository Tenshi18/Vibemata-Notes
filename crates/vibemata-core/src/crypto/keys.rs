//! The master key, the keys derived from it, the recovery key, and `keys.toml`,
//! which holds the master key wrapped by the passphrase and by the recovery key.

use std::fmt;
use std::sync::LazyLock;

use argon2::{Algorithm, Argon2, Params, Version};
use data_encoding::{BASE32_NOPAD, Encoding, HEXLOWER};
use hkdf::Hkdf;
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use unicode_normalization::UnicodeNormalization;
use zeroize::Zeroizing;

use super::local::LocalKey;
use super::{CryptoError, KEY_LEN, NONCE_LEN, OsRandom, Random, malformed, open_key, random_array, random_key, seal};

/// The value of `format` in `keys.toml`.
const KEY_FILE_FORMAT: &str = "vmn-keys-1";
const SALT_LEN: usize = 16;
const WRAPPED_LEN: usize = KEY_LEN + super::TAG_LEN;

/// HKDF-SHA-256 `info` labels. The master key itself never encrypts anything.
const INFO_KEY_WRAP: &[u8] = b"vmn-e2ee-1 key-wrap";
const INFO_LOCAL: &[u8] = b"vmn-e2ee-1 local";
const INFO_RECOVERY: &[u8] = b"vmn-keys-1 recovery";

/// Associated data of the two wrapped copies of the master key.
const AAD_PASSPHRASE: &[u8] = b"vmn-keys-1 passphrase";
const AAD_RECOVERY: &[u8] = b"vmn-keys-1 recovery";

/// Bounds on Argon2id settings read from `keys.toml`. A damaged or hostile file must
/// not make a device allocate gigabytes or spin for minutes before reporting failure.
const MAX_MEMORY_KIB: u32 = 2 * 1024 * 1024;
const MAX_ITERATIONS: u32 = 64;
const MAX_PARALLELISM: u32 = 16;

fn hkdf_expand(ikm: &[u8; KEY_LEN], info: &[u8]) -> Zeroizing<[u8; KEY_LEN]> {
    let mut out = Zeroizing::new([0u8; KEY_LEN]);
    Hkdf::<Sha256>::new(None, ikm)
        .expand(info, &mut out[..])
        .expect("32 bytes is a valid HKDF-SHA-256 output length");
    out
}

/// The vault's 256-bit master key.
pub struct MasterKey(Zeroizing<[u8; KEY_LEN]>);

impl MasterKey {
    /// For an OS credential store only. Never persist these bytes in app state.
    pub fn for_keyring(&self) -> &[u8] {
        &self.0[..]
    }

    pub fn from_keyring(bytes: &[u8]) -> Option<Self> {
        let mut key = Zeroizing::new([0; KEY_LEN]);
        if bytes.len() != KEY_LEN {
            return None;
        }
        key.copy_from_slice(bytes);
        Some(Self(key))
    }

    /// Bind in-memory drafts to the same master key across a lock.
    pub fn session_id(&self) -> [u8; 32] {
        *hkdf_expand(&self.0, b"vmn-e2ee-1 session identity")
    }

    #[cfg(any(test, feature = "fuzzing"))]
    pub(crate) fn from_bytes(bytes: [u8; KEY_LEN]) -> Self {
        Self(Zeroizing::new(bytes))
    }

    /// The keys used for the vault's objects.
    pub fn vault_keys(&self) -> VaultKeys {
        VaultKeys { wrap: hkdf_expand(&self.0, INFO_KEY_WRAP), local: LocalKey::new(hkdf_expand(&self.0, INFO_LOCAL)) }
    }
}

impl fmt::Debug for MasterKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("MasterKey(…)")
    }
}

/// Keys derived from the master key, one for each purpose.
pub struct VaultKeys {
    wrap: Zeroizing<[u8; KEY_LEN]>,
    local: LocalKey,
}

impl VaultKeys {
    /// Encrypts what this device keeps about the vault outside it.
    pub fn local_key(&self) -> LocalKey {
        self.local.clone()
    }

    /// Wraps and unwraps the file key of each object.
    pub(crate) fn wrap_key(&self) -> &[u8; KEY_LEN] {
        &self.wrap
    }
}

impl fmt::Debug for VaultKeys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("VaultKeys(…)")
    }
}

/// 256 random bits that unlock the vault without the passphrase. Shown to the user once,
/// as 52 characters of RFC 4648 base32 in groups of four.
pub struct RecoveryKey(Zeroizing<[u8; KEY_LEN]>);

/// Accepts lowercase letters too; [`RecoveryKey::parse`] removes spaces and dashes first.
static BASE32_RECOVERY: LazyLock<Encoding> = LazyLock::new(|| {
    let mut spec = BASE32_NOPAD.specification();
    spec.translate.from.push_str("abcdefghijklmnopqrstuvwxyz");
    spec.translate.to.push_str("ABCDEFGHIJKLMNOPQRSTUVWXYZ");
    spec.encoding().expect("valid base32 translation")
});

impl RecoveryKey {
    /// Reads a key as the user typed it: case, spaces and dashes do not matter.
    pub fn parse(text: &str) -> Option<Self> {
        let compact: Zeroizing<String> =
            Zeroizing::new(text.chars().filter(|c| !c.is_whitespace() && *c != '-').collect());
        if compact.len() != 52 {
            return None;
        }
        let bytes = Zeroizing::new(BASE32_RECOVERY.decode(compact.as_bytes()).ok()?);
        let mut key = Zeroizing::new([0u8; KEY_LEN]);
        key.copy_from_slice(bytes.get(..KEY_LEN)?);
        (bytes.len() == KEY_LEN).then_some(Self(key))
    }

    /// `ABCD-EFGH-…`: 13 groups of 4 characters.
    pub fn display(&self) -> Zeroizing<String> {
        let plain = Zeroizing::new(BASE32_NOPAD.encode(self.0.as_ref()));
        let mut out = Zeroizing::new(String::with_capacity(64));
        for (i, c) in plain.chars().enumerate() {
            if i > 0 && i % 4 == 0 {
                out.push('-');
            }
            out.push(c);
        }
        out
    }

    fn wrapping_key(&self) -> Zeroizing<[u8; KEY_LEN]> {
        hkdf_expand(&self.0, INFO_RECOVERY)
    }
}

impl fmt::Debug for RecoveryKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RecoveryKey(…)")
    }
}

/// Argon2id cost settings for deriving the key that wraps the master key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Argon2Settings {
    pub memory_kib: u32,
    pub iterations: u32,
    pub parallelism: u32,
}

impl Argon2Settings {
    /// ADR-0012: 256 MiB and 3 passes, to be confirmed on a low-end Android device.
    pub const DEFAULT: Self = Self { memory_kib: 256 * 1024, iterations: 3, parallelism: 1 };

    fn check(&self) -> Result<(), CryptoError> {
        if self.memory_kib > MAX_MEMORY_KIB || self.iterations > MAX_ITERATIONS || self.parallelism > MAX_PARALLELISM {
            return Err(malformed("the passphrase settings in keys.toml are out of range"));
        }
        Ok(())
    }

    /// The associated data that binds the passphrase-wrapped key to these settings and salt.
    fn aad(&self, salt: &[u8; SALT_LEN]) -> Vec<u8> {
        let mut aad = AAD_PASSPHRASE.to_vec();
        for value in [0x13, self.memory_kib, self.iterations, self.parallelism] {
            aad.extend_from_slice(&value.to_le_bytes());
        }
        aad.extend_from_slice(salt);
        aad
    }

    fn derive(&self, passphrase: &str, salt: &[u8; SALT_LEN]) -> Result<Zeroizing<[u8; KEY_LEN]>, CryptoError> {
        self.check()?;
        let params = Params::new(self.memory_kib, self.iterations, self.parallelism, Some(KEY_LEN))
            .map_err(CryptoError::KeyDerivation)?;
        // NFC, so that the same passphrase typed on different systems gives the same bytes.
        let normalized: Zeroizing<String> = Zeroizing::new(passphrase.nfc().collect());
        let mut out = Zeroizing::new([0u8; KEY_LEN]);
        Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
            .hash_password_into(normalized.as_bytes(), salt, &mut out[..])
            .map_err(CryptoError::KeyDerivation)?;
        Ok(out)
    }
}

/// The contents of `.vibemata/keys.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyFile {
    passphrase: PassphraseSlot,
    recovery: WrappedKey,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PassphraseSlot {
    settings: Argon2Settings,
    salt: [u8; SALT_LEN],
    wrapped: WrappedKey,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct WrappedKey {
    nonce: [u8; NONCE_LEN],
    sealed: [u8; WRAPPED_LEN],
}

impl WrappedKey {
    fn seal(kek: &[u8; KEY_LEN], aad: &[u8], key: &[u8; KEY_LEN], rng: &mut dyn Random) -> Result<Self, CryptoError> {
        let nonce = random_array(rng)?;
        let sealed = seal(kek, &nonce, aad, key)?;
        let sealed = sealed.try_into().map_err(|_| malformed("unexpected wrapped key length"))?;
        Ok(Self { nonce, sealed })
    }

    fn open(&self, kek: &[u8; KEY_LEN], aad: &[u8]) -> Result<MasterKey, CryptoError> {
        match open_key(kek, &self.nonce, aad, &self.sealed) {
            Ok(key) => Ok(MasterKey(key)),
            Err(CryptoError::Decrypt) => Err(CryptoError::WrongKey),
            Err(e) => Err(e),
        }
    }
}

/// What [`KeyFile::create`] returns for a newly encrypted vault.
#[derive(Debug)]
pub struct NewKeys {
    pub key_file: KeyFile,
    pub master_key: MasterKey,
    /// Shown to the user once; it is not stored anywhere else.
    pub recovery_key: RecoveryKey,
}

impl KeyFile {
    /// Stable across passphrase changes. Identifies the public recovery slot.
    pub fn keyring_id(&self) -> String {
        use sha2::Digest;
        HEXLOWER.encode(&Sha256::digest(self.recovery.sealed))
    }

    pub fn strong_passphrase(text: &str) -> bool {
        let normalized = Zeroizing::new(text.nfc().collect::<String>());
        zxcvbn::zxcvbn(&normalized, &[]).score() == zxcvbn::Score::Four
    }

    /// A new master key and recovery key, with the master key wrapped by both.
    pub fn create(passphrase: &str, settings: Argon2Settings) -> Result<NewKeys, CryptoError> {
        Self::create_with(passphrase, settings, &mut OsRandom)
    }

    pub(crate) fn create_with(
        passphrase: &str,
        settings: Argon2Settings,
        rng: &mut dyn Random,
    ) -> Result<NewKeys, CryptoError> {
        let master_key = MasterKey(random_key(rng)?);
        let recovery_key = RecoveryKey(random_key(rng)?);
        let passphrase = PassphraseSlot::seal(&master_key, passphrase, settings, rng)?;
        let recovery = WrappedKey::seal(&recovery_key.wrapping_key(), AAD_RECOVERY, &master_key.0, rng)?;
        Ok(NewKeys { key_file: Self { passphrase, recovery }, master_key, recovery_key })
    }

    /// Fails with [`CryptoError::WrongKey`] if the passphrase does not open the vault.
    pub fn unlock_with_passphrase(&self, passphrase: &str) -> Result<MasterKey, CryptoError> {
        let slot = &self.passphrase;
        let kek = slot.settings.derive(passphrase, &slot.salt)?;
        slot.wrapped.open(&kek, &slot.settings.aad(&slot.salt))
    }

    /// Fails with [`CryptoError::WrongKey`] if the recovery key does not open the vault.
    pub fn unlock_with_recovery_key(&self, recovery_key: &RecoveryKey) -> Result<MasterKey, CryptoError> {
        self.recovery.open(&recovery_key.wrapping_key(), AAD_RECOVERY)
    }

    /// A key file whose passphrase is `new_passphrase`; the recovery key is unchanged.
    /// `master_key` must come from unlocking this key file.
    pub fn change_passphrase(
        &self,
        master_key: &MasterKey,
        new_passphrase: &str,
        settings: Argon2Settings,
    ) -> Result<Self, CryptoError> {
        let passphrase = PassphraseSlot::seal(master_key, new_passphrase, settings, &mut OsRandom)?;
        Ok(Self { passphrase, recovery: self.recovery.clone() })
    }

    /// Parses `keys.toml`.
    pub fn parse(text: &str) -> Result<Self, CryptoError> {
        let raw: RawKeyFile = toml::from_str(text).map_err(|e| malformed(format!("keys.toml is not valid: {e}")))?;
        if raw.format != KEY_FILE_FORMAT {
            return Err(malformed(format!("keys.toml has the unknown format \"{}\"", raw.format)));
        }
        let p = raw.passphrase;
        if p.algorithm != "argon2id" || p.version != 0x13 {
            return Err(malformed("keys.toml uses an unknown passphrase algorithm"));
        }
        let settings =
            Argon2Settings { memory_kib: p.memory_kib, iterations: p.iterations, parallelism: p.parallelism };
        settings.check()?;
        Ok(Self {
            passphrase: PassphraseSlot {
                settings,
                salt: decode_hex(&p.salt)?,
                wrapped: WrappedKey { nonce: decode_hex(&p.nonce)?, sealed: decode_hex(&p.wrapped_key)? },
            },
            recovery: WrappedKey {
                nonce: decode_hex(&raw.recovery.nonce)?,
                sealed: decode_hex(&raw.recovery.wrapped_key)?,
            },
        })
    }

    /// The text of `keys.toml`.
    pub fn to_toml(&self) -> String {
        let p = &self.passphrase;
        let raw = RawKeyFile {
            format: KEY_FILE_FORMAT.to_string(),
            passphrase: RawPassphrase {
                algorithm: "argon2id".to_string(),
                version: 0x13,
                memory_kib: p.settings.memory_kib,
                iterations: p.settings.iterations,
                parallelism: p.settings.parallelism,
                salt: HEXLOWER.encode(&p.salt),
                nonce: HEXLOWER.encode(&p.wrapped.nonce),
                wrapped_key: HEXLOWER.encode(&p.wrapped.sealed),
            },
            recovery: RawRecovery {
                nonce: HEXLOWER.encode(&self.recovery.nonce),
                wrapped_key: HEXLOWER.encode(&self.recovery.sealed),
            },
        };
        toml::to_string(&raw).expect("keys.toml serializes")
    }
}

impl PassphraseSlot {
    fn seal(
        master_key: &MasterKey,
        passphrase: &str,
        settings: Argon2Settings,
        rng: &mut dyn Random,
    ) -> Result<Self, CryptoError> {
        let salt = random_array(rng)?;
        let kek = settings.derive(passphrase, &salt)?;
        let wrapped = WrappedKey::seal(&kek, &settings.aad(&salt), &master_key.0, rng)?;
        Ok(Self { settings, salt, wrapped })
    }
}

fn decode_hex<const N: usize>(text: &str) -> Result<[u8; N], CryptoError> {
    let bytes = HEXLOWER.decode(text.as_bytes()).map_err(|_| malformed("keys.toml contains invalid hex"))?;
    bytes.try_into().map_err(|_| malformed("keys.toml contains a value of the wrong length"))
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawKeyFile {
    format: String,
    passphrase: RawPassphrase,
    recovery: RawRecovery,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPassphrase {
    algorithm: String,
    version: u32,
    memory_kib: u32,
    iterations: u32,
    parallelism: u32,
    salt: String,
    nonce: String,
    wrapped_key: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRecovery {
    nonce: String,
    wrapped_key: String,
}

#[cfg(feature = "fuzzing")]
pub(crate) mod fuzzing {
    use super::{MasterKey, VaultKeys};

    /// Keys from a fixed master key, for fuzzing the object parsers.
    pub fn fixed_keys() -> VaultKeys {
        MasterKey::from_bytes([0x42; super::KEY_LEN]).vault_keys()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::test_rng::CountingRandom;

    /// Small settings so that tests run quickly. Real vaults use [`Argon2Settings::DEFAULT`].
    const FAST: Argon2Settings = Argon2Settings { memory_kib: 64, iterations: 1, parallelism: 1 };

    fn master_bytes(key: &MasterKey) -> [u8; KEY_LEN] {
        *key.0
    }

    #[test]
    fn unlocks_with_passphrase_and_recovery_key() {
        let new = KeyFile::create("correct horse battery staple", FAST).unwrap();
        let text = new.key_file.to_toml();
        let file = KeyFile::parse(&text).unwrap();
        assert_eq!(file, new.key_file);

        let by_passphrase = file.unlock_with_passphrase("correct horse battery staple").unwrap();
        assert_eq!(master_bytes(&by_passphrase), master_bytes(&new.master_key));

        let recovery = RecoveryKey::parse(&new.recovery_key.display()).unwrap();
        let by_recovery = file.unlock_with_recovery_key(&recovery).unwrap();
        assert_eq!(master_bytes(&by_recovery), master_bytes(&new.master_key));
    }

    #[test]
    fn wrong_secrets_are_reported_as_wrong_key() {
        let new = KeyFile::create("one passphrase", FAST).unwrap();
        assert!(matches!(new.key_file.unlock_with_passphrase("another"), Err(CryptoError::WrongKey)));
        let other = RecoveryKey(Zeroizing::new([9; KEY_LEN]));
        assert!(matches!(new.key_file.unlock_with_recovery_key(&other), Err(CryptoError::WrongKey)));
    }

    #[test]
    fn new_credentials_reject_common_passwords_and_malformed_device_keys() {
        assert!(!KeyFile::strong_passphrase("password123"));
        assert!(!KeyFile::strong_passphrase(""));
        assert!(MasterKey::from_keyring(&[0; KEY_LEN - 1]).is_none());
        assert!(MasterKey::from_keyring(&[0; KEY_LEN + 1]).is_none());
    }

    #[test]
    fn passphrase_is_normalized_to_nfc() {
        let new = KeyFile::create("caf\u{e9}", FAST).unwrap();
        assert!(new.key_file.unlock_with_passphrase("cafe\u{301}").is_ok());
    }

    #[test]
    fn tampered_settings_do_not_unlock() {
        let new = KeyFile::create("passphrase", FAST).unwrap();
        let text = new.key_file.to_toml().replace("iterations = 1", "iterations = 2");
        let file = KeyFile::parse(&text).unwrap();
        assert!(matches!(file.unlock_with_passphrase("passphrase"), Err(CryptoError::WrongKey)));
    }

    #[test]
    fn changing_the_passphrase_keeps_the_master_and_recovery_keys() {
        let new = KeyFile::create("old", FAST).unwrap();
        let changed = new.key_file.change_passphrase(&new.master_key, "new", FAST).unwrap();
        assert!(matches!(changed.unlock_with_passphrase("old"), Err(CryptoError::WrongKey)));
        let key = changed.unlock_with_passphrase("new").unwrap();
        assert_eq!(master_bytes(&key), master_bytes(&new.master_key));
        assert_eq!(changed.recovery, new.key_file.recovery);
    }

    #[test]
    fn refuses_hostile_settings_and_bad_values() {
        let text = KeyFile::create("p", FAST).unwrap().key_file.to_toml();
        let huge = text.replace("memory_kib = 64", "memory_kib = 4000000000");
        assert!(matches!(KeyFile::parse(&huge), Err(CryptoError::Malformed(_))));
        let short_salt = text.replace("salt = \"", "salt = \"00");
        assert!(KeyFile::parse(&short_salt).is_err());
        let unknown = format!("{text}\nextra = 1\n");
        assert!(KeyFile::parse(&unknown).is_err());
        assert!(KeyFile::parse(&text.replace(KEY_FILE_FORMAT, "vmn-keys-2")).is_err());
    }

    #[test]
    fn recovery_key_display_and_parse() {
        let key = RecoveryKey(Zeroizing::new([0xab; KEY_LEN]));
        let shown = key.display();
        assert_eq!(shown.len(), 52 + 12);
        assert_eq!(shown.split('-').count(), 13);
        let typed = shown.to_lowercase().replace('-', " ");
        assert_eq!(*RecoveryKey::parse(&typed).unwrap().0, [0xab; KEY_LEN]);
        assert!(RecoveryKey::parse(&shown[..60]).is_none());
        // 52 characters whose last 4 bits are not zero.
        let mut bad = shown.replace('-', "");
        bad.pop();
        bad.push('7');
        assert!(RecoveryKey::parse(&bad).is_none());
    }

    #[test]
    fn create_is_deterministic_given_the_random_source() {
        let a = KeyFile::create_with("p", FAST, &mut CountingRandom::new()).unwrap();
        let b = KeyFile::create_with("p", FAST, &mut CountingRandom::new()).unwrap();
        assert_eq!(a.key_file, b.key_file);
    }
}
