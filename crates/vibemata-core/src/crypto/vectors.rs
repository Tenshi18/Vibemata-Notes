//! Test vectors for `docs/encrypted-vault-format.md`.
//!
//! `print_test_vectors` prints them; run it with
//! `cargo test -p vibemata-core crypto::vectors -- --ignored --nocapture`.
//! Its output is copied into the specification and into `EXPECTED` below,
//! so that any change to the format makes `vectors_match_the_specification` fail.

use data_encoding::HEXLOWER;
use sha2::{Digest, Sha256};

use super::keys::{Argon2Settings, KeyFile, MasterKey};
use super::object::{Metadata, ObjectHeader, ObjectKind, seal_object_with};
use super::test_rng::CountingRandom;
use super::{HEADER_LEN, ObjectId};

const PASSPHRASE: &str = "correct horse battery staple";
const SETTINGS: Argon2Settings = Argon2Settings { memory_kib: 64, iterations: 1, parallelism: 1 };

fn master_key() -> MasterKey {
    MasterKey::from_bytes(std::array::from_fn(|i| i as u8))
}

fn object_id() -> ObjectId {
    ObjectId::from_bytes(std::array::from_fn(|i| 0xa0 + i as u8))
}

fn sample_metadata() -> Metadata {
    Metadata { kind: ObjectKind::Note, parent: ObjectId::ROOT, name: "Hello.md".to_string() }
}

const SAMPLE_CONTENT: &[u8] = b"# Hello\n\nWorld.\n";

/// Each vector as `(name, value)`, in the order the specification lists them.
fn vectors() -> Vec<(&'static str, String)> {
    let master = master_key();
    let keys = master.vault_keys();
    let id = object_id();
    let object =
        seal_object_with(&keys, id, &sample_metadata(), SAMPLE_CONTENT, &mut CountingRandom::new()).unwrap();
    let header = ObjectHeader::open(&keys, id, &object).unwrap();
    assert_eq!(header.open_content(&object).unwrap(), SAMPLE_CONTENT);

    let new = KeyFile::create_with(PASSPHRASE, SETTINGS, &mut CountingRandom::new()).unwrap();

    vec![
        ("key_wrap_key", HEXLOWER.encode(keys.wrap_key())),
        ("object_id", id.to_string()),
        ("object_path", id.relative_path().display().to_string()),
        ("object_len", object.len().to_string()),
        ("object_bytes_0_120", HEXLOWER.encode(&object[..120])),
        ("object_metadata_sha256", HEXLOWER.encode(&Sha256::digest(&object[120..HEADER_LEN]))),
        ("object_content", HEXLOWER.encode(&object[HEADER_LEN..])),
        ("object_sha256", HEXLOWER.encode(&Sha256::digest(&object))),
        ("recovery_key", new.recovery_key.display().to_string()),
        ("keys_toml", new.key_file.to_toml()),
        ("local_file", HEXLOWER.encode(&keys.local_key().seal_with("index", b"example", &mut CountingRandom::new()).unwrap())),
    ]
}

/// The output of `print_test_vectors`, as listed in the specification. Every value was
/// also reproduced independently with libsodium and Python's standard library.
const EXPECTED: &[(&str, &str)] = &[
    ("key_wrap_key", "32afdecd53786d33ffaefe0507c33570c18a8afe497f69e976344b98aa07caf2"),
    ("object_id", "ucq2fi5euwtkpkfjvkv2zlnov4"),
    ("object_path", "objects/uc/ucq2fi5euwtkpkfjvkv2zlnov4.vmo"),
    ("object_len", "4224"),
    (
        "object_bytes_0_120",
        "564d4e4f424a0100a0a1a2a3a4a5a6a7a8a9aaabacadaeaf333435363738393a3b3c3d3e3f40414243444546474849\
         4a03ccd8e61f762153a7e5621459b6c612992302914259149d9445b130756d674b283bfbe62b6edee2232bc673a558a6\
         f74b4c4d4e4f505152535455565758595a5b5c5d5e5f606162",
    ),
    ("object_metadata_sha256", "2eca3ab05252205597881e16b2414f48687771103ac0d464140138e0fb96b9ff"),
    ("object_content", "a4947274428df4d689c6e5b71f50dd080970e76b5b32855e3d1b27144f1101c3"),
    ("object_sha256", "c775be765a1254dc2df3c1b524f23760426c01e9bd0ae4b1fe44e6a6a3dea270"),
    ("recovery_key", "EAQS-EIZE-EUTC-OKBJ-FIVS-YLJO-F4YD-CMRT-GQ2T-MNZY-HE5D-WPB5-HY7Q"),
    (
        "keys_toml",
        r#"format = "vmn-keys-1"

[passphrase]
algorithm = "argon2id"
version = 19
memory_kib = 64
iterations = 1
parallelism = 1
salt = "404142434445464748494a4b4c4d4e4f"
nonce = "505152535455565758595a5b5c5d5e5f6061626364656667"
wrapped_key = "87a87cde48df75c8506a1df8f95dd522747160db8f1412cd93c623b3b2f4abc2c1970889bfe5b24c79b5187777203f1b"

[recovery]
nonce = "68696a6b6c6d6e6f707172737475767778797a7b7c7d7e7f"
wrapped_key = "2ca85e41a1bd3210f73029c4da638d800b2aa7f80b5b89b1d86c28694ceff379fbfa9f65a0779b9da2b51eeb8bfd6913"
"#,
    ),
    (
        "local_file",
        "564d4e4c4f430100000102030405060708090a0b0c0d0e0f10111213141516174b907a28dac6561a6c10173da99c169636240ce97c145a",
    ),
];

#[test]
fn every_vector_is_checked() {
    let names: Vec<_> = vectors().into_iter().map(|(name, _)| name).collect();
    let expected: Vec<_> = EXPECTED.iter().map(|(name, _)| *name).collect();
    assert_eq!(names, expected);
}

#[test]
#[ignore = "prints the test vectors for the specification"]
fn print_test_vectors() {
    for (name, value) in vectors() {
        println!("--- {name}\n{value}");
    }
}

#[test]
fn vectors_match_the_specification() {
    let actual = vectors();
    for (name, expected) in EXPECTED {
        let (_, value) = actual.iter().find(|(n, _)| n == name).expect("known vector");
        assert_eq!(value, expected, "test vector {name}");
    }
}
