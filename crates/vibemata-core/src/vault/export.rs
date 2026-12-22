//! Explicit plaintext export of an unlocked encrypted vault (ADR-0012).
use std::fs::{self, File};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use rustix::fs::{CWD, RenameFlags, renameat_with};
use zeroize::Zeroizing;

use super::{FolderPath, Vault, VaultError, canonical_folder, check_name, checked_join, io_error, is_encrypted_vault};

#[derive(Debug)]
pub struct ExportReport {
    pub destination: PathBuf,
    pub files: usize,
    pub folders: usize,
    pub issues: usize,
    pub missing_timestamps: usize,
}

impl Vault {
    /// Resolve the actual location for the plaintext warning. Never export to
    /// another encrypted vault, including through an alias or subdirectory.
    pub fn export_parent(parent: &Path) -> Result<PathBuf, VaultError> {
        let parent = canonical_folder(parent)?;
        for ancestor in parent.ancestors() {
            if is_encrypted_vault(ancestor)? {
                return Err(VaultError::Export("Choose a destination outside encrypted vaults.".into()));
            }
        }
        Ok(parent)
    }

    /// Check the proposed name for inline feedback. Publication still enforces
    /// no replacement in case a competing writer creates the path later.
    pub fn export_destination(parent: &Path, name: &str) -> Result<PathBuf, VaultError> {
        let destination = checked_join(parent, Path::new(check_name(name)?))?;
        if destination.try_exists().map_err(|e| io_error(&destination, e))? {
            return Err(VaultError::Export("The export folder already exists. Choose a new name.".into()));
        }
        Ok(destination)
    }

    /// Copy the visible tree into a new child of an existing local directory.
    /// The caller must obtain explicit consent for plaintext before calling this.
    /// Returning false from `active` cancels between files and before publication.
    pub fn export_decrypted(
        &self,
        parent: &Path,
        name: &str,
        active: impl Fn() -> bool,
    ) -> Result<ExportReport, VaultError> {
        let Some(store) = self.encrypted_store() else {
            return Err(VaultError::Export("Unlock an encrypted vault before exporting.".into()));
        };
        let resolved = Self::export_parent(parent)?;
        if parent != resolved || resolved.starts_with(self.root()) {
            return Err(VaultError::Export("The destination changed. Choose the export folder again.".into()));
        }
        let destination = Self::export_destination(parent, name)?;

        let check_active = || {
            if active() { Ok(()) } else { Err(VaultError::Export("Export cancelled.".into())) }
        };
        check_active()?;
        let revision = store.export_revision()?;
        let tree = self.scan()?;
        let files = self.list_files(Path::new(""))?;
        let mut report = ExportReport {
            destination,
            files: files.len(),
            folders: tree.folders.len(),
            issues: self.issues().len(),
            missing_timestamps: 0,
        };

        // Stage on the destination filesystem. Only publish a complete tree,
        // never merging with or replacing something created during the copy.
        let staging = tempfile::Builder::new()
            .prefix(".vibemata-export-")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(parent)
            .map_err(|e| io_error(parent, e))?;
        let result = (|| {
            for folder in tree.folders {
                check_active()?;
                let path = output_path(staging.path(), folder.as_path())?;
                fs::DirBuilder::new().mode(0o700).create(&path).map_err(|e| io_error(&path, e))?;
            }
            for entry in files {
                check_active()?;
                let bytes = Zeroizing::new(self.read_file(&entry.path)?);
                check_active()?;
                let path = output_path(staging.path(), &entry.path)?;
                let mut file = File::options()
                    .create_new(true)
                    .write(true)
                    .mode(0o600)
                    .open(&path)
                    .map_err(|e| io_error(&path, e))?;
                file.write_all(&bytes).map_err(|e| io_error(&path, e))?;
                if !restore_modified(&file, entry.stamp.modified_ns) {
                    report.missing_timestamps += 1;
                }
                file.sync_all().map_err(|e| io_error(&path, e))?;
            }
            check_active()?;
            if store.export_revision()? != revision {
                return Err(VaultError::Export("The vault changed during export. Please try again.".into()));
            }
            check_active()?;
            renameat_with(CWD, staging.path(), CWD, &report.destination, RenameFlags::NOREPLACE)
                .map_err(|e| io_error(&report.destination, e.into()))?;
            Ok(report)
        })();
        if result.is_ok() {
            let _ = staging.keep();
        } else {
            let path = staging.path().to_owned();
            staging.close().map_err(|_| {
                VaultError::Export(format!("Export stopped. Remove the remaining plaintext in {}.", path.display()))
            })?;
        }
        result
    }
}

fn output_path(base: &Path, relative: &Path) -> Result<PathBuf, VaultError> {
    let relative = FolderPath::new(relative)?;
    checked_join(base, relative.as_path())
}

fn restore_modified(file: &File, ns: i128) -> bool {
    if ns == 0 {
        return false;
    }
    let Ok(seconds) = u64::try_from(ns.unsigned_abs() / 1_000_000_000) else { return false };
    let offset = Duration::new(seconds, (ns.unsigned_abs() % 1_000_000_000) as u32);
    let time = if ns < 0 { UNIX_EPOCH.checked_sub(offset) } else { UNIX_EPOCH.checked_add(offset) };
    time.is_some_and(|time| file.set_modified(time).is_ok())
}
