//! `keys.toml` from an untrusted device. Only parsing: unlocking runs Argon2id,
//! whose cost the parser bounds.
#![no_main]

use libfuzzer_sys::fuzz_target;
use vibemata_core::crypto::KeyFile;

fuzz_target!(|data: &[u8]| {
    if let Ok(text) = std::str::from_utf8(data)
        && let Ok(file) = KeyFile::parse(text)
    {
        assert_eq!(KeyFile::parse(&file.to_toml()).expect("re-parses"), file);
    }
});
