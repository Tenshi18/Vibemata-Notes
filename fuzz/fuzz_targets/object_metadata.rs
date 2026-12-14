//! The decrypted metadata block. Authentication normally stops altered blocks
//! before they reach this parser; this target checks it on its own.
#![no_main]

use libfuzzer_sys::fuzz_target;
use vibemata_core::crypto::fuzzing;

fuzz_target!(|data: &[u8]| fuzzing::decode_metadata(data));
