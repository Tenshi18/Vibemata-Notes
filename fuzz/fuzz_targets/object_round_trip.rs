//! Any metadata and content that `seal_object` accepts must open to the same values.
#![no_main]

use libfuzzer_sys::fuzz_target;
use vibemata_core::crypto::{HEADER_LEN, Metadata, ObjectHeader, ObjectId, ObjectKind, fuzzing, seal_object};

fuzz_target!(|data: &[u8]| {
    let Some((&kind, rest)) = data.split_first() else { return };
    let Some((&name_len, rest)) = rest.split_first() else { return };
    let name_len = usize::from(name_len).min(rest.len());
    let (name, content) = rest.split_at(name_len);
    let Ok(name) = std::str::from_utf8(name) else { return };
    let kind = match kind % 4 {
        0 => ObjectKind::Note,
        1 => ObjectKind::Attachment,
        2 => ObjectKind::Folder,
        _ => ObjectKind::Settings,
    };
    let metadata = Metadata { kind, parent: ObjectId::ROOT, name: name.to_string() };
    let keys = fuzzing::fixed_keys();
    let id = ObjectId::from_bytes([7; 16]);
    let Ok(object) = seal_object(&keys, id, &metadata, content) else { return };
    let header = ObjectHeader::open(&keys, id, &object).expect("a sealed object opens");
    assert_eq!(header.metadata(), &metadata);
    assert_eq!(header.open_content(&object).expect("content opens"), content);
    let renamed = header.reseal(&keys, ObjectId::ROOT, name);
    if let Ok(head) = renamed {
        assert_eq!(head.len(), HEADER_LEN);
    }
});
