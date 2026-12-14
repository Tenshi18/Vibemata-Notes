//! Plaintext copies of an encrypted vault's files, for opening them in other apps
//! (ADR-0012, "Local data on trusted devices").
//!
//! Another app can only open a file it can read, so an attachment of an encrypted
//! vault is decrypted into a private folder first:
//! `$XDG_RUNTIME_DIR/vibemata/` on Linux (normally in memory, and private to the
//! user) or the app's private cache on Android. Each process uses its own folder in
//! it, which is removed when the vault is locked or the app closes. Folders left
//! behind by a process that crashed are removed by the next one.

use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use data_encoding::HEXLOWER;

use super::{Vault, VaultError, io_error};

/// This process's folder of plaintext copies. Dropping it deletes the copies.
#[derive(Debug)]
pub struct PlaintextCopies {
    dir: PathBuf,
    next: AtomicU64,
}

impl PlaintextCopies {
    /// Prepares a folder for this process in `base`, which must be private to the
    /// user (no access for group or others); it is created if missing. Removes the
    /// folders of processes that no longer run.
    pub fn new(base: &Path) -> io::Result<Self> {
        DirBuilder::new().recursive(true).mode(0o700).create(base)?;
        let base_meta = fs::symlink_metadata(base)?;
        if !base_meta.is_dir() || base_meta.mode() & 0o077 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("{} must be a folder that only its owner can open", base.display()),
            ));
        }
        remove_stale(base);
        let mut random = [0u8; 8];
        getrandom::fill(&mut random).map_err(io::Error::other)?;
        let dir = base.join(format!("{}-{}", std::process::id(), HEXLOWER.encode(&random)));
        DirBuilder::new().mode(0o700).create(&dir)?;
        let copies = Self { dir, next: AtomicU64::new(0) };
        // A folder owned by someone else would let them read the copies.
        if fs::symlink_metadata(&copies.dir)?.uid() != base_meta.uid() {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "the copies folder has another owner"));
        }
        Ok(copies)
    }

    /// A path for opening the vault file `path` in another app. In an ordinary vault
    /// that is the file itself. In an encrypted vault it is a new decrypted copy,
    /// readable only by the user, kept until [`PlaintextCopies::clear`] or drop.
    /// Changes another app makes to a copy are not saved to the vault.
    pub fn path_to_open(&self, vault: &Vault, path: &Path) -> Result<PathBuf, VaultError> {
        if !vault.is_encrypted() {
            return vault.checked_file(path);
        }
        let bytes = vault.read_file(path)?;
        let name = path.file_name().ok_or_else(|| VaultError::InvalidPath(path.to_path_buf()))?;
        // One folder per copy keeps the file's own name, which other apps show.
        let folder = self.dir.join(self.next.fetch_add(1, Ordering::Relaxed).to_string());
        DirBuilder::new().mode(0o700).create(&folder).map_err(|e| io_error(&folder, e))?;
        let copy = folder.join(name);
        let written = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&copy)
            .and_then(|mut file| file.write_all(&bytes));
        written.map_err(|e| io_error(&copy, e))?;
        Ok(copy)
    }

    /// Deletes every copy made so far, for example when the vault is locked.
    pub fn clear(&self) -> io::Result<()> {
        for entry in fs::read_dir(&self.dir)? {
            fs::remove_dir_all(entry?.path())?;
        }
        Ok(())
    }
}

impl Drop for PlaintextCopies {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// Removes the folders, named `<pid>-<random>`, of processes that no longer run.
fn remove_stale(base: &Path) {
    let Ok(entries) = fs::read_dir(base) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|name| name.split_once('-')).map(|(pid, _)| pid) else { continue };
        let Ok(pid) = pid.parse::<u32>() else { continue };
        if pid != std::process::id() && !Path::new("/proc").join(pid.to_string()).exists() {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::Argon2Settings;
    use crate::test_util::TempDir;
    use crate::vault::NotePath;

    fn private_base(dir: &TempDir) -> PathBuf {
        let base = dir.path().join("runtime");
        DirBuilder::new().mode(0o700).create(&base).unwrap();
        base
    }

    #[test]
    fn encrypted_files_are_copied_privately_and_removed() {
        let vault_dir = TempDir::new();
        let fast = Argon2Settings { memory_kib: 64, iterations: 1, parallelism: 1 };
        let (vault, _) = Vault::create_encrypted(vault_dir.path(), "a long test passphrase", fast).unwrap();
        vault.write_note(&NotePath::new("f/n.md").unwrap(), "secret", None).unwrap();

        let runtime = TempDir::new();
        let copies = PlaintextCopies::new(&private_base(&runtime)).unwrap();
        let first = copies.path_to_open(&vault, Path::new("f/n.md")).unwrap();
        let second = copies.path_to_open(&vault, Path::new("f/n.md")).unwrap();
        assert_ne!(first, second);
        assert_eq!(first.file_name().unwrap(), "n.md");
        assert_eq!(fs::read_to_string(&first).unwrap(), "secret");
        assert_eq!(fs::metadata(&first).unwrap().mode() & 0o777, 0o600);
        assert!(copies.path_to_open(&vault, Path::new("missing.md")).is_err());

        copies.clear().unwrap();
        assert!(!first.exists());
        let dir = copies.dir.clone();
        drop(copies);
        assert!(!dir.exists());
    }

    #[test]
    fn ordinary_vaults_open_the_file_itself() {
        let vault_dir = TempDir::new();
        fs::write(vault_dir.path().join("img.png"), "x").unwrap();
        let vault = Vault::open(vault_dir.path()).unwrap();
        let runtime = TempDir::new();
        let copies = PlaintextCopies::new(&private_base(&runtime)).unwrap();
        assert_eq!(copies.path_to_open(&vault, Path::new("img.png")).unwrap(), vault.root().join("img.png"));
        assert!(copies.path_to_open(&vault, Path::new("../x")).is_err());
    }

    #[test]
    fn refuses_a_shared_base_and_removes_stale_folders() {
        let runtime = TempDir::new();
        let shared = runtime.path().join("shared");
        DirBuilder::new().mode(0o755).create(&shared).unwrap();
        assert!(PlaintextCopies::new(&shared).is_err());

        let base = private_base(&runtime);
        // No process has this ID: Linux's limit is below 2^22.
        let stale = base.join("4294967295-0011223344556677");
        fs::create_dir(&stale).unwrap();
        let _copies = PlaintextCopies::new(&base).unwrap();
        assert!(!stale.exists());
    }
}
