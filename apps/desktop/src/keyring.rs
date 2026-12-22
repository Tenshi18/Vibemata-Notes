//! Optional freedesktop Secret Service. Called only on worker threads.
use std::collections::HashMap;

use secret_service::{EncryptionType, Error, blocking::SecretService};
use vibemata_core::crypto::MasterKey;
use zeroize::Zeroizing;

use crate::APP_ID;

fn attributes(id: &str) -> HashMap<&str, &str> {
    HashMap::from([("application", APP_ID), ("vault", id)])
}

/// Probe metadata only. Never fetch a key or unlock the collection on startup.
pub fn has_key(id: &str) -> Result<bool, Error> {
    let service = SecretService::connect(EncryptionType::Dh)?;
    let collection = service.get_default_collection()?;
    Ok(!collection.search_items(attributes(id))?.is_empty())
}

pub fn remember(id: &str, master: &MasterKey) -> Result<(), Error> {
    let service = SecretService::connect(EncryptionType::Dh)?;
    let collection = service.get_default_collection()?;
    if collection.is_locked()? {
        collection.unlock()?;
    }
    collection.create_item(
        "Vibemata Notes vault",
        attributes(id),
        master.for_keyring(),
        true,
        "application/octet-stream",
    )?;
    Ok(())
}

pub fn recall(id: &str) -> Result<Option<MasterKey>, Error> {
    let service = SecretService::connect(EncryptionType::Dh)?;
    let collection = service.get_default_collection()?;
    let Some(item) = collection.search_items(attributes(id))?.into_iter().next() else {
        return Ok(None);
    };
    if item.is_locked()? {
        item.unlock()?;
    }
    let bytes = Zeroizing::new(item.get_secret()?);
    Ok(MasterKey::from_keyring(&bytes))
}

pub fn forget(id: &str) -> Result<(), Error> {
    let service = SecretService::connect(EncryptionType::Dh)?;
    let collection = service.get_default_collection()?;
    for item in collection.search_items(attributes(id))? {
        if item.is_locked()? {
            item.unlock()?;
        }
        item.delete()?;
    }
    Ok(())
}
