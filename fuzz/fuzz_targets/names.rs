//! File names found in `objects/`, and recovery keys as typed by the user.
#![no_main]

use libfuzzer_sys::fuzz_target;
use vibemata_core::crypto::{ObjectFileName, ObjectId, RecoveryKey};

fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else { return };
    if let Some(name) = ObjectFileName::parse(text) {
        let id = name.id();
        assert_eq!(ObjectId::parse(&id.to_string()), Some(id));
    }
    if let Some(id) = ObjectId::parse(text) {
        assert_eq!(id.to_string(), text);
    }
    if let Some(key) = RecoveryKey::parse(text) {
        assert!(RecoveryKey::parse(&key.display()).is_some());
    }
});
