//! A whole object file from an untrusted device: header parsing and, if the header
//! opens, content checks. Never panics, whatever the bytes.
#![no_main]

use libfuzzer_sys::fuzz_target;
use vibemata_core::crypto::{ObjectHeader, ObjectId, fuzzing};

fuzz_target!(|data: &[u8]| {
    let keys = fuzzing::fixed_keys();
    let id = ObjectId::from_bytes([7; 16]);
    if let Ok(header) = ObjectHeader::open(&keys, id, data) {
        let _ = header.object_len();
        let _ = header.open_content(data);
    }
});
