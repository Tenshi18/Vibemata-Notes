//! Access to a vault: a user-chosen folder of ordinary Markdown notes, or an
//! encrypted vault (ADR-0012), which callers use through the same API.
//!
//! Every read and write of vault content goes through [`Vault`] (ADR-0003):
//! paths are confined to the vault, symlinks are not followed, writes are atomic,
//! and a note that changed on disk since it was read is never overwritten.

use std::error::Error;
use std::ffi::OsStr;
use std::fmt;
use std::fs::{self, File};
use std::hash::{DefaultHasher, Hasher};
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};

use crate::crypto::{Argon2Settings, CryptoError, ENCRYPTION_FORMAT, KeyFile, LocalKey, MasterKey, NewKeys, RecoveryKey};

mod copies;
mod encrypted;
mod export;
mod import;

pub use export::ExportReport;
pub use import::ocr_source_name;

pub use copies::PlaintextCopies;
pub(crate) use encrypted::{EncryptedStore, OBJECTS as OBJECTS_DIR};
pub use encrypted::VaultIssue;

/// Vault settings, relative to the vault root.
const VAULT_FILE: &str = ".vibemata/vault.toml";
/// The wrapped master key of an encrypted vault (ADR-0012).
const KEYS_FILE: &str = ".vibemata/keys.toml";

#[derive(Debug)]
pub enum VaultError {
    Io { path: PathBuf, source: io::Error },
    NotADirectory(PathBuf),
    /// Absolute, escaping (`..`), hidden, or not a `.md` file.
    InvalidPath(PathBuf),
    /// A name typed by the user cannot be used for a note; the text says why.
    InvalidName(String),
    /// The note is not valid UTF-8; it is refused rather than lossily converted,
    /// because saving a lossy conversion would corrupt the file.
    NotUtf8(PathBuf),
    /// The path or one of its parent folders is a symbolic link.
    Symlink(PathBuf),
    /// The note changed (or appeared) on disk since it was read.
    Conflict(PathBuf),
    /// The vault could not be watched for external changes.
    Watch(notify::Error),
    /// The folder is an encrypted vault: open it with [`Vault::unlock`].
    Locked(PathBuf),
    /// The selection is inside encrypted storage. Carries the actual vault root.
    VaultInternal(PathBuf),
    /// A decrypted copy could not be completed safely.
    Export(String),
    /// The folder is a vault this version cannot open; the text says why.
    Unsupported(PathBuf, String),
    /// A new encrypted vault needs an empty folder.
    NotEmpty(PathBuf),
    /// An encrypted object or `keys.toml` could not be decrypted or written.
    Crypto { path: PathBuf, source: CryptoError },
}

impl fmt::Display for VaultError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => write!(f, "{}: {source}", path.display()),
            Self::NotADirectory(p) => write!(f, "{} is not a folder", p.display()),
            Self::InvalidPath(p) => write!(f, "{} is not a valid note path", p.display()),
            Self::InvalidName(reason) => f.write_str(reason),
            Self::NotUtf8(p) => write!(f, "{} is not valid UTF-8 text", p.display()),
            Self::Symlink(p) => write!(f, "{} is a symbolic link, which vaults do not follow", p.display()),
            Self::Conflict(p) => write!(f, "{} changed on disk since it was read", p.display()),
            Self::Watch(e) => write!(f, "cannot watch the vault for changes: {e}"),
            Self::Locked(p) => write!(f, "{} is an encrypted vault and must be unlocked", p.display()),
            Self::VaultInternal(root) => write!(f, "This folder is internal storage for the encrypted vault at {}. Choose the vault folder to open it or an empty folder outside it to create a vault.", root.display()),
            Self::Export(reason) => f.write_str(reason),
            Self::Unsupported(p, reason) => write!(f, "{} cannot be opened: {reason}", p.display()),
            Self::NotEmpty(p) => write!(f, "{} is not empty; a new encrypted vault needs an empty folder", p.display()),
            Self::Crypto { path, source } => write!(f, "{}: {source}", path.display()),
        }
    }
}

impl Error for VaultError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Watch(source) => Some(source),
            Self::Crypto { source, .. } => Some(source),
            _ => None,
        }
    }
}

fn io_error(path: &Path, source: io::Error) -> VaultError {
    VaultError::Io { path: path.to_path_buf(), source }
}

/// A validated, normalized path of a note relative to the vault root.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NotePath(PathBuf);

impl NotePath {
    /// Accepts only relative paths to visible `.md` files that stay inside the vault.
    pub fn new(path: impl AsRef<Path>) -> Result<Self, VaultError> {
        let path = path.as_ref();
        let mut normalized = PathBuf::new();
        for component in path.components() {
            match component {
                Component::CurDir => {}
                Component::Normal(name) if !is_hidden(name) => normalized.push(name),
                _ => return Err(VaultError::InvalidPath(path.to_path_buf())),
            }
        }
        if !has_note_extension(&normalized) {
            return Err(VaultError::InvalidPath(path.to_path_buf()));
        }
        Ok(Self(normalized))
    }

    pub fn as_path(&self) -> &Path {
        &self.0
    }

    /// The folder the note is in.
    pub fn folder(&self) -> FolderPath {
        FolderPath(self.0.parent().map(Path::to_path_buf).unwrap_or_default())
    }

    /// The note renamed to `name`, typed by the user (see [`check_name`]), in the
    /// same folder. The note's extension is kept unless `name` ends in `.md`.
    pub fn renamed(&self, name: &str) -> Result<Self, VaultError> {
        let name = check_name(name)?;
        let file_name = if has_note_extension(Path::new(name)) {
            name.to_string()
        } else {
            let extension = self.0.extension().and_then(OsStr::to_str).unwrap_or("md");
            format!("{name}.{extension}")
        };
        Self::new(self.0.with_file_name(file_name))
    }

    /// The note moved into `folder`, keeping its name.
    pub fn moved_to(&self, folder: &FolderPath) -> Self {
        Self(folder.0.join(self.0.file_name().unwrap_or_default()))
    }
}

/// A validated, normalized path of a folder relative to the vault root. The
/// empty path is the vault root itself.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FolderPath(PathBuf);

impl FolderPath {
    pub fn root() -> Self {
        Self::default()
    }

    /// Accepts only relative paths to visible folders that stay inside the vault.
    pub fn new(path: impl AsRef<Path>) -> Result<Self, VaultError> {
        let path = path.as_ref();
        let mut normalized = PathBuf::new();
        for component in path.components() {
            match component {
                Component::CurDir => {}
                Component::Normal(name) if !is_hidden(name) => normalized.push(name),
                _ => return Err(VaultError::InvalidPath(path.to_path_buf())),
            }
        }
        Ok(Self(normalized))
    }

    pub fn as_path(&self) -> &Path {
        &self.0
    }

    pub fn is_root(&self) -> bool {
        self.0.as_os_str().is_empty()
    }

    /// The folder containing this one; `None` for the vault root.
    pub fn parent(&self) -> Option<Self> {
        self.0.parent().map(|parent| Self(parent.to_path_buf()))
    }

    /// Whether `path` is this folder or inside it.
    pub fn contains(&self, path: &Path) -> bool {
        path.starts_with(&self.0)
    }

    /// A new subfolder named `name`, typed by the user (see [`check_name`]).
    pub fn folder(&self, name: &str) -> Result<Self, VaultError> {
        Ok(Self(self.0.join(check_name(name)?)))
    }

    /// A new note in this folder named `name`, typed by the user (see
    /// [`check_name`]). `.md` is added unless present.
    pub fn note(&self, name: &str) -> Result<NotePath, VaultError> {
        let name = check_name(name)?;
        let path = self.0.join(name);
        if has_note_extension(&path) {
            NotePath::new(path)
        } else {
            NotePath::new(self.0.join(format!("{name}.md")))
        }
    }

    /// The folder renamed to `name`, typed by the user (see [`check_name`]).
    pub fn renamed(&self, name: &str) -> Result<Self, VaultError> {
        let parent = self.parent().ok_or_else(|| VaultError::InvalidPath(PathBuf::new()))?;
        parent.folder(name)
    }

    /// The folder moved into `folder`, keeping its name. `None` for the vault root.
    pub fn moved_to(&self, folder: &FolderPath) -> Option<Self> {
        Some(Self(folder.0.join(self.0.file_name()?)))
    }
}

impl fmt::Display for FolderPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.display().fmt(f)
    }
}

/// Checks a note or folder name typed by the user and returns it trimmed.
///
/// A name is one path component: `/` is refused, since folders are made and
/// chosen separately. Also refused: names starting with `.` (hidden), control
/// characters, characters that break links (`[ ] # ^ |`), and characters not
/// allowed in file names on other systems the vault may sync to (`\ : * ? " < >`).
pub fn check_name(name: &str) -> Result<&str, VaultError> {
    const FORBIDDEN: &[char] = &['/', '[', ']', '#', '^', '|', '\\', ':', '*', '?', '"', '<', '>'];
    let name = name.trim();
    if name.is_empty() {
        return Err(VaultError::InvalidName("Enter a name.".into()));
    }
    if name.starts_with('.') {
        return Err(VaultError::InvalidName("Names cannot start with “.”.".into()));
    }
    if let Some(c) = name.chars().find(|c| FORBIDDEN.contains(c) || c.is_control()) {
        return Err(VaultError::InvalidName(format!("Names cannot contain “{}”.", c.escape_debug())));
    }
    Ok(name)
}

/// The folders and notes of a vault, from one [`Vault::scan`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VaultTree {
    /// Sorted; includes empty folders, but not the vault root.
    pub folders: Vec<FolderPath>,
    /// Sorted.
    pub notes: Vec<NotePath>,
}

impl fmt::Display for NotePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.display().fmt(f)
    }
}

/// A visible regular file, from [`Vault::list_files`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VaultFile {
    /// Vault-relative.
    pub path: PathBuf,
    pub stamp: FileStamp,
}

/// Size and modification time of a file, to tell whether it may have changed
/// since it was last read without reading it again (as Git's index does).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FileStamp {
    pub size: u64,
    /// Nanoseconds since the Unix epoch; 0 if the file system does not say.
    pub modified_ns: i128,
}

impl FileStamp {
    fn of(meta: &fs::Metadata) -> Self {
        let modified_ns = meta.modified().ok().map_or(0, |time| match time.duration_since(UNIX_EPOCH) {
            Ok(after) => i128::try_from(after.as_nanos()).unwrap_or(i128::MAX),
            Err(before) => -i128::try_from(before.duration().as_nanos()).unwrap_or(i128::MAX),
        });
        Self { size: meta.len(), modified_ns }
    }
}

/// Identifies the exact content of a note as read, for detecting concurrent changes.
/// Only meaningful within one process; never persist it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NoteVersion {
    len: u64,
    hash: u64,
}

impl NoteVersion {
    fn of(bytes: &[u8]) -> Self {
        let mut hasher = DefaultHasher::new();
        hasher.write(bytes);
        Self { len: bytes.len() as u64, hash: hasher.finish() }
    }
}

#[derive(Debug, Clone)]
pub struct Note {
    /// Exact file content; byte-order mark and line endings are preserved.
    pub text: String,
    pub version: NoteVersion,
}

/// How a note on disk compares to a version read earlier.
#[derive(Debug, Clone)]
pub enum DiskState {
    Unchanged,
    Changed(Note),
    /// Deleted, or moved/renamed away.
    Missing,
}

/// An open vault. Clones share the same vault, including an encrypted vault's
/// keys and object tree.
#[derive(Debug, Clone)]
pub struct Vault {
    root: PathBuf,
    /// The storage backend of an encrypted vault; `None` for ordinary folders.
    encrypted: Option<Arc<EncryptedStore>>,
}

impl Vault {
    /// Opens an existing folder as a vault. Opening never modifies the folder.
    /// An encrypted vault gives [`VaultError::Locked`]; see [`Vault::unlock`].
    pub fn open(root: impl AsRef<Path>) -> Result<Self, VaultError> {
        let root = canonical_folder(root.as_ref())?;
        if is_encrypted_vault(&root)? {
            return Err(VaultError::Locked(root));
        }
        Ok(Self { root, encrypted: None })
    }

    /// Whether the folder is an encrypted vault, which must be unlocked to be opened.
    pub fn is_encrypted_folder(root: impl AsRef<Path>) -> Result<bool, VaultError> {
        is_encrypted_vault(&canonical_folder(root.as_ref())?)
    }

    /// Reads an encrypted vault's `keys.toml`, to unlock it with the passphrase or
    /// recovery key.
    pub fn key_file(root: impl AsRef<Path>) -> Result<KeyFile, VaultError> {
        let root = canonical_folder(root.as_ref())?;
        let path = checked_join(&root, Path::new(KEYS_FILE))?;
        let text = fs::read_to_string(&path).map_err(|e| io_error(&path, e))?;
        KeyFile::parse(&text).map_err(|source| VaultError::Crypto { path, source })
    }

    /// Opens an encrypted vault with its master key, from [`Vault::key_file`].
    /// Reads the header of every object to build the folder tree. Objects that do
    /// not decrypt are reported by [`Vault::issues`]; the rest of the vault opens.
    pub fn unlock(root: impl AsRef<Path>, master_key: &MasterKey) -> Result<Self, VaultError> {
        Self::unlock_inner(root.as_ref(), master_key, None)
    }

    /// Like [`Vault::unlock`], keeping a snapshot of the decrypted object headers in
    /// `tree_cache`, a file in the device's cache, sealed with the vault's local key.
    /// Later unlocks then read only the objects that changed since (ADR-0012).
    pub fn unlock_with_cache(
        root: impl AsRef<Path>,
        master_key: &MasterKey,
        tree_cache: &Path,
    ) -> Result<Self, VaultError> {
        Self::unlock_inner(root.as_ref(), master_key, Some(tree_cache))
    }

    fn unlock_inner(root: &Path, master_key: &MasterKey, tree_cache: Option<&Path>) -> Result<Self, VaultError> {
        let root = canonical_folder(root)?;
        if !is_encrypted_vault(&root)? {
            return Err(VaultError::Unsupported(root, "it is not an encrypted vault".into()));
        }
        let store = EncryptedStore::unlock(&root, master_key, tree_cache)?;
        Ok(Self { root, encrypted: Some(Arc::new(store)) })
    }

    /// Check the destination before prompting for credentials. Creation repeats
    /// the checks in case the folder changed while the user was answering.
    pub fn check_encrypted_destination(root: impl AsRef<Path>) -> Result<(), VaultError> {
        EncryptedStore::check_destination(&canonical_folder(root.as_ref())?)
    }

    /// Makes `root`, an empty folder, a new encrypted vault. Hidden entries such as
    /// Syncthing's `.stfolder` may already be there. Returns the vault, unlocked, and
    /// the recovery key, which must be shown to the user: it is not stored anywhere.
    pub fn create_encrypted(
        root: impl AsRef<Path>,
        passphrase: &str,
        settings: Argon2Settings,
    ) -> Result<(Self, RecoveryKey), VaultError> {
        let root = canonical_folder(root.as_ref())?;
        let keys = KeyFile::create(passphrase, settings)
            .map_err(|source| VaultError::Crypto { path: root.join(KEYS_FILE), source })?;
        Ok((Self::create_with_keys(root, &keys)?, keys.recovery_key))
    }

    /// Commit only after the client has verified the user's recovery copy.
    pub fn create_with_keys(root: impl AsRef<Path>, keys: &NewKeys) -> Result<Self, VaultError> {
        let root = canonical_folder(root.as_ref())?;
        let store = EncryptedStore::create(&root, keys)?;
        Ok(Self { root, encrypted: Some(Arc::new(store)) })
    }

    /// Refuse to overwrite a synced change made during passphrase derivation.
    pub fn change_passphrase(
        &self,
        expected: &KeyFile,
        master: &MasterKey,
        passphrase: &str,
        settings: Argon2Settings,
    ) -> Result<(), VaultError> {
        let path = self.root.join(KEYS_FILE);
        let Some(store) = &self.encrypted else {
            return Err(VaultError::Unsupported(self.root.clone(), "unencrypted vault".into()));
        };
        if !store.matches(master) {
            return Err(VaultError::Crypto { path, source: CryptoError::WrongKey });
        }
        let updated = expected.change_passphrase(master, passphrase, settings)
            .map_err(|source| VaultError::Crypto { path: path.clone(), source })?;
        if Self::key_file(&self.root)? != *expected {
            return Err(VaultError::Conflict(path));
        }
        atomic_write(&path, updated.to_toml().as_bytes(), None)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn is_encrypted(&self) -> bool {
        self.encrypted.is_some()
    }

    /// The key that seals everything kept about an encrypted vault outside it: the
    /// index snapshot and workspace state (ADR-0012). `None` for ordinary folders,
    /// whose caches are not encrypted.
    pub fn local_key(&self) -> Option<LocalKey> {
        self.encrypted.as_ref().map(|store| store.local_key())
    }

    /// The bytes of a visible file in the vault, a note or an attachment, decrypted
    /// in an encrypted vault.
    pub fn read_file(&self, path: &Path) -> Result<Vec<u8>, VaultError> {
        if let Some(store) = &self.encrypted {
            let path = FolderPath::new(path)?;
            return store.read_file(path.as_path());
        }
        let path = self.checked_file(path)?;
        fs::read(&path).map_err(|e| io_error(&path, e))
    }

    /// The absolute path of a visible regular file in an ordinary vault.
    fn checked_file(&self, path: &Path) -> Result<PathBuf, VaultError> {
        let relative = FolderPath::new(path)?;
        if relative.is_root() {
            return Err(VaultError::InvalidPath(path.to_path_buf()));
        }
        let path = self.checked(relative.as_path())?;
        let meta = fs::symlink_metadata(&path).map_err(|e| io_error(&path, e))?;
        if !meta.is_file() {
            return Err(VaultError::InvalidPath(path));
        }
        Ok(path)
    }

    /// Problems found in an encrypted vault's last scan: duplicates, orphans, cycles
    /// and objects that do not decrypt (ADR-0012). Always empty for ordinary folders.
    pub fn issues(&self) -> Vec<VaultIssue> {
        self.encrypted.as_ref().map(|store| store.issues()).unwrap_or_default()
    }

    pub(crate) fn encrypted_store(&self) -> Option<&Arc<EncryptedStore>> {
        self.encrypted.as_ref()
    }

    /// Lists all visible `.md` files, sorted by path. Hidden entries (names starting
    /// with `.`), symbolic links and non-regular files are skipped.
    pub fn list_notes(&self) -> Result<Vec<NotePath>, VaultError> {
        Ok(self.scan()?.notes)
    }

    /// Lists all visible folders and `.md` files. Hidden entries (names starting
    /// with `.`), symbolic links and non-regular files are skipped.
    pub fn scan(&self) -> Result<VaultTree, VaultError> {
        if let Some(store) = &self.encrypted {
            return store.scan();
        }
        let mut folders = Vec::new();
        let mut notes = Vec::new();
        self.walk(Path::new(""), |relative, entry| {
            let file_type = entry.file_type().map_err(|e| io_error(&entry.path(), e))?;
            if file_type.is_dir() {
                folders.push(FolderPath(relative));
            } else if file_type.is_file() && has_note_extension(&relative) {
                notes.push(NotePath(relative));
            }
            Ok(())
        })?;
        folders.sort();
        notes.sort();
        Ok(VaultTree { folders, notes })
    }

    /// Lists the visible regular files (notes and attachments) at or below
    /// `under`, a vault-relative path; `""` is the whole vault. A path that does
    /// not exist (any more) has no files. Sorted by path.
    pub fn list_files(&self, under: &Path) -> Result<Vec<VaultFile>, VaultError> {
        let under = FolderPath::new(under)?;
        if let Some(store) = &self.encrypted {
            return Ok(store.list_files(&under));
        }
        let path = self.checked(under.as_path())?;
        let mut files = Vec::new();
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_file() => {
                files.push(VaultFile { path: under.0, stamp: FileStamp::of(&meta) });
            }
            Ok(meta) if meta.is_dir() => {
                self.walk(under.as_path(), |relative, entry| {
                    let meta = match entry.metadata() {
                        Ok(meta) => meta,
                        // Removed while listing.
                        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
                        Err(e) => return Err(io_error(&entry.path(), e)),
                    };
                    if meta.is_file() {
                        files.push(VaultFile { path: relative, stamp: FileStamp::of(&meta) });
                    }
                    Ok(())
                })?;
            }
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(io_error(&path, e)),
        }
        files.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(files)
    }

    /// Calls `visit` with the vault-relative path and entry of everything visible
    /// below the folder `start`, recursing into folders. Hidden entries are
    /// skipped; symbolic links are reported but not followed (`DirEntry::file_type`
    /// does not follow them). A folder removed while walking is skipped.
    fn walk(
        &self,
        start: &Path,
        mut visit: impl FnMut(PathBuf, &fs::DirEntry) -> Result<(), VaultError>,
    ) -> Result<(), VaultError> {
        let mut pending = vec![start.to_path_buf()];
        while let Some(relative_dir) = pending.pop() {
            let dir = self.root.join(&relative_dir);
            let entries = match fs::read_dir(&dir) {
                Ok(entries) => entries,
                Err(e) if e.kind() == io::ErrorKind::NotFound && relative_dir != start => continue,
                Err(e) => return Err(io_error(&dir, e)),
            };
            for entry in entries {
                let entry = entry.map_err(|e| io_error(&dir, e))?;
                let name = entry.file_name();
                if is_hidden(&name) {
                    continue;
                }
                let relative = relative_dir.join(&name);
                if entry.file_type().is_ok_and(|file_type| file_type.is_dir()) {
                    pending.push(relative.clone());
                }
                visit(relative, &entry)?;
            }
        }
        Ok(())
    }

    pub fn read_note(&self, note: &NotePath) -> Result<Note, VaultError> {
        if let Some(store) = &self.encrypted {
            return store.read_note(note);
        }
        let path = self.checked_path(note)?;
        let bytes = fs::read(&path).map_err(|e| io_error(&path, e))?;
        let version = NoteVersion::of(&bytes);
        let text = String::from_utf8(bytes).map_err(|_| VaultError::NotUtf8(path))?;
        Ok(Note { text, version })
    }

    /// Atomically writes a note. `expected` must be the version last read, or `None`
    /// to create a note that must not exist yet; otherwise [`VaultError::Conflict`]
    /// is returned and the file is left untouched.
    pub fn write_note(
        &self,
        note: &NotePath,
        text: &str,
        expected: Option<NoteVersion>,
    ) -> Result<NoteVersion, VaultError> {
        if let Some(store) = &self.encrypted {
            return store.write_note(note, text, expected);
        }
        let path = self.checked_path(note)?;
        let current = match fs::read(&path) {
            Ok(bytes) => Some(NoteVersion::of(&bytes)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(io_error(&path, e)),
        };
        if current != expected {
            return Err(VaultError::Conflict(path));
        }
        let parent = path.parent().unwrap_or(&self.root);
        fs::create_dir_all(parent).map_err(|e| io_error(parent, e))?;
        let permissions = match current {
            Some(_) => Some(fs::metadata(&path).map_err(|e| io_error(&path, e))?.permissions()),
            None => None,
        };
        atomic_write(&path, text.as_bytes(), permissions)?;
        Ok(NoteVersion::of(text.as_bytes()))
    }

    /// Compares the note on disk with the version read earlier.
    pub fn check_note(&self, note: &NotePath, known: NoteVersion) -> Result<DiskState, VaultError> {
        match self.read_note(note) {
            Ok(current) if current.version == known => Ok(DiskState::Unchanged),
            Ok(current) => Ok(DiskState::Changed(current)),
            Err(VaultError::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
                Ok(DiskState::Missing)
            }
            Err(err) => Err(err),
        }
    }

    /// Saves `text` as a new note next to `note`, named `<stem> (<label>).md`,
    /// `<stem> (<label> 2).md`, … — whichever does not exist yet. Never overwrites.
    pub fn write_copy(&self, note: &NotePath, text: &str, label: &str) -> Result<NotePath, VaultError> {
        let stem = note.0.file_stem().unwrap_or_default();
        let extension = note.0.extension().unwrap_or_default();
        for n in 1..=999 {
            let mut name = stem.to_os_string();
            name.push(if n == 1 { format!(" ({label}).") } else { format!(" ({label} {n}).") });
            name.push(extension);
            let candidate = NotePath(note.0.with_file_name(name));
            match self.write_note(&candidate, text, None) {
                Ok(_) => return Ok(candidate),
                Err(VaultError::Conflict(_)) => continue,
                Err(err) => return Err(err),
            }
        }
        Err(VaultError::Conflict(self.root.join(&note.0)))
    }

    /// Renames or moves a note, creating the target's folders. Never overwrites:
    /// if `to` exists, [`VaultError::Conflict`] is returned and nothing changes.
    /// The file is moved as it is on disk; save unsaved edits first.
    pub fn rename_note(&self, from: &NotePath, to: &NotePath) -> Result<(), VaultError> {
        if from == to {
            return Ok(());
        }
        if let Some(store) = &self.encrypted {
            return store.rename_note(from, to);
        }
        let source = self.checked(&from.0)?;
        let target = self.checked(&to.0)?;
        let source_meta = fs::symlink_metadata(&source).map_err(|e| io_error(&source, e))?;
        if !source_meta.is_file() {
            return Err(VaultError::InvalidPath(source));
        }
        let parent = target.parent().unwrap_or(&self.root);
        fs::create_dir_all(parent).map_err(|e| io_error(parent, e))?;
        // A hard link is created only if the target does not exist, atomically;
        // removing the source then completes the move.
        match fs::hard_link(&source, &target) {
            Ok(()) => fs::remove_file(&source).map_err(|e| io_error(&source, e))?,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                // On a case-insensitive file system, `a.md` -> `A.md` finds the
                // source itself; renaming it in place is safe.
                if !is_same_file(&source_meta, &target) {
                    return Err(VaultError::Conflict(target));
                }
                fs::rename(&source, &target).map_err(|e| io_error(&target, e))?;
            }
            Err(_) => {
                // File systems without hard links (FAT, some FUSE mounts): check,
                // then rename. Unlike the link, this leaves a short window in which
                // another app could create the target.
                if fs::symlink_metadata(&target).is_ok() {
                    return Err(VaultError::Conflict(target));
                }
                fs::rename(&source, &target).map_err(|e| io_error(&target, e))?;
            }
        }
        for dir in [source.parent(), target.parent()].into_iter().flatten() {
            File::open(dir).and_then(|dir| dir.sync_all()).map_err(|e| io_error(dir, e))?;
        }
        Ok(())
    }

    /// Moves a note to the trash with `trash`, which the platform provides (the
    /// freedesktop trash on Linux). The path is checked like any other vault
    /// access first, so `trash` only ever receives a regular file in the vault.
    pub fn trash_note(
        &self,
        note: &NotePath,
        trash: impl FnOnce(&Path) -> io::Result<()>,
    ) -> Result<(), VaultError> {
        if let Some(store) = &self.encrypted {
            return store.trash_note(note, trash);
        }
        let path = self.checked(&note.0)?;
        let meta = fs::symlink_metadata(&path).map_err(|e| io_error(&path, e))?;
        if !meta.is_file() {
            return Err(VaultError::InvalidPath(path));
        }
        trash(&path).map_err(|e| io_error(&path, e))
    }

    /// Creates an empty folder. Its parent must exist. If something already
    /// exists at that path, [`VaultError::Conflict`] is returned.
    pub fn create_folder(&self, folder: &FolderPath) -> Result<(), VaultError> {
        if let Some(store) = &self.encrypted {
            return store.create_folder(folder);
        }
        let path = self.checked_folder(folder)?;
        match fs::create_dir(&path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Err(VaultError::Conflict(path)),
            Err(e) => Err(io_error(&path, e)),
        }
    }

    /// Renames or moves a folder with everything in it. Never overwrites: if
    /// `to` exists, [`VaultError::Conflict`] is returned and nothing changes. A
    /// folder cannot be moved into itself. Save unsaved edits to notes inside first.
    pub fn rename_folder(&self, from: &FolderPath, to: &FolderPath) -> Result<(), VaultError> {
        if from == to {
            return Ok(());
        }
        if let Some(store) = &self.encrypted {
            return store.rename_folder(from, to);
        }
        let source = self.checked_folder(from)?;
        let target = self.checked_folder(to)?;
        if from.contains(&to.0) {
            return Err(VaultError::InvalidName("A folder cannot be moved into itself.".into()));
        }
        let source_meta = fs::symlink_metadata(&source).map_err(|e| io_error(&source, e))?;
        if !source_meta.is_dir() {
            return Err(VaultError::InvalidPath(source));
        }
        // Folders cannot be hard-linked, so this checks, then renames. rename(2)
        // fails if a file or a non-empty folder appeared at the target in between;
        // only an empty folder created there by another app at that moment would
        // be replaced. On a case-insensitive file system, `a` -> `A` finds the
        // source itself, which is fine.
        if fs::symlink_metadata(&target).is_ok() && !is_same_file(&source_meta, &target) {
            return Err(VaultError::Conflict(target));
        }
        let parent = target.parent().unwrap_or(&self.root);
        fs::create_dir_all(parent).map_err(|e| io_error(parent, e))?;
        fs::rename(&source, &target).map_err(|e| io_error(&target, e))?;
        for dir in [source.parent(), target.parent()].into_iter().flatten() {
            File::open(dir).and_then(|dir| dir.sync_all()).map_err(|e| io_error(dir, e))?;
        }
        Ok(())
    }

    /// Moves a folder with everything in it to the trash with `trash`, like
    /// [`Vault::trash_note`]. The vault root cannot be trashed. `trash` is called once
    /// for an ordinary folder, and once for each object in an encrypted vault.
    pub fn trash_folder(
        &self,
        folder: &FolderPath,
        mut trash: impl FnMut(&Path) -> io::Result<()>,
    ) -> Result<(), VaultError> {
        if let Some(store) = &self.encrypted {
            return store.trash_folder(folder, trash);
        }
        let path = self.checked_folder(folder)?;
        let meta = fs::symlink_metadata(&path).map_err(|e| io_error(&path, e))?;
        if !meta.is_dir() {
            return Err(VaultError::InvalidPath(path));
        }
        trash(&path).map_err(|e| io_error(&path, e))
    }

    /// Resolves a folder path other than the vault root, refusing to pass
    /// through symbolic links.
    fn checked_folder(&self, folder: &FolderPath) -> Result<PathBuf, VaultError> {
        if folder.is_root() {
            return Err(VaultError::InvalidPath(self.root.clone()));
        }
        self.checked(&folder.0)
    }

    fn checked_path(&self, note: &NotePath) -> Result<PathBuf, VaultError> {
        self.checked(&note.0)
    }

    /// Resolves a validated vault-relative path, refusing to pass through
    /// symbolic links (ADR-0003).
    fn checked(&self, relative: &Path) -> Result<PathBuf, VaultError> {
        checked_join(&self.root, relative)
    }
}

/// `root` joined with `relative`, refusing to pass through symbolic links (ADR-0003).
fn checked_join(root: &Path, relative: &Path) -> Result<PathBuf, VaultError> {
    let mut path = root.to_path_buf();
    for component in relative.components() {
        path.push(component);
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_symlink() => return Err(VaultError::Symlink(path)),
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => break,
            Err(e) => return Err(io_error(&path, e)),
        }
    }
    Ok(root.join(relative))
}

fn canonical_folder(root: &Path) -> Result<PathBuf, VaultError> {
    let root = fs::canonicalize(root).map_err(|e| io_error(root, e))?;
    if !root.is_dir() {
        return Err(VaultError::NotADirectory(root));
    }
    // Check the resolved path, including shard directories and selections made
    // through symlinks. An ordinary folder named "objects" is still valid.
    for folder in root.ancestors() {
        let Some(parent) = folder.parent() else { continue };
        let metadata = folder.ends_with(".vibemata");
        if (metadata || folder.ends_with(OBJECTS_DIR)) && is_encrypted_vault(parent)? {
            return Err(VaultError::VaultInternal(parent.to_owned()));
        }
        if metadata {
            return Err(VaultError::Unsupported(root.clone(), "choose a folder outside .vibemata settings".into()));
        }
    }
    Ok(root)
}

/// Whether `.vibemata/vault.toml` marks the folder as an encrypted vault. A folder
/// with a `keys.toml` but no readable `encryption` setting is refused rather than
/// opened as an ordinary folder, where new notes would be written in plaintext.
fn is_encrypted_vault(root: &Path) -> Result<bool, VaultError> {
    #[derive(Deserialize)]
    struct Settings {
        encryption: Option<String>,
    }
    let path = checked_join(root, Path::new(VAULT_FILE))?;
    let encryption = match fs::read_to_string(&path) {
        Ok(text) => toml::from_str::<Settings>(&text).ok().and_then(|settings| settings.encryption),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(io_error(&path, e)),
    };
    let keys = checked_join(root, Path::new(KEYS_FILE))?;
    match encryption.as_deref() {
        Some(ENCRYPTION_FORMAT) => Ok(true),
        Some(other) => Err(VaultError::Unsupported(root.to_path_buf(), format!("it uses the unknown encryption “{other}”"))),
        None if fs::symlink_metadata(&keys).is_ok() => Err(VaultError::Unsupported(
            root.to_path_buf(),
            "it has a keys.toml, but its vault.toml does not say how it is encrypted".into(),
        )),
        None => Ok(false),
    }
}

/// Writes to a hidden temporary file in the same folder, syncs it, renames it over
/// the target and syncs the folder, so a crash leaves either the old or new content.
fn atomic_write(path: &Path, bytes: &[u8], permissions: Option<fs::Permissions>) -> Result<(), VaultError> {
    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
    let dir = path.parent().ok_or_else(|| VaultError::InvalidPath(path.to_path_buf()))?;
    let temp = dir.join(format!(
        ".vibemata-tmp-{}-{}",
        std::process::id(),
        NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
    ));
    let result = (|| -> io::Result<()> {
        let mut file = File::options().write(true).create_new(true).open(&temp)?;
        file.write_all(bytes)?;
        if let Some(permissions) = permissions {
            file.set_permissions(permissions)?;
        }
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, path)?;
        File::open(dir)?.sync_all()
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result.map_err(|e| io_error(path, e))
}

/// Whether `path` is the file described by `meta` (same device and inode).
fn is_same_file(meta: &fs::Metadata, path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    fs::symlink_metadata(path).is_ok_and(|other| other.dev() == meta.dev() && other.ino() == meta.ino())
}

pub(crate) fn is_hidden(name: &OsStr) -> bool {
    name.as_encoded_bytes().first() == Some(&b'.')
}

fn has_note_extension(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::TempDir;

    #[test]
    fn scan_lists_folders_including_empty_ones() {
        let dir = TempDir::new();
        fs::create_dir_all(dir.path().join("a/empty")).unwrap();
        fs::create_dir_all(dir.path().join(".hidden")).unwrap();
        fs::write(dir.path().join("a/n.md"), "").unwrap();
        let tree = Vault::open(dir.path()).unwrap().scan().unwrap();
        assert_eq!(tree.folders, [FolderPath::new("a").unwrap(), FolderPath::new("a/empty").unwrap()]);
        assert_eq!(tree.notes, [NotePath::new("a/n.md").unwrap()]);
    }

    #[test]
    fn list_files_reports_visible_files_below_a_path() {
        let dir = TempDir::new();
        fs::create_dir_all(dir.path().join("a/b")).unwrap();
        fs::create_dir_all(dir.path().join(".obsidian")).unwrap();
        fs::write(dir.path().join("a/n.md"), "12345").unwrap();
        fs::write(dir.path().join("a/b/img.png"), "").unwrap();
        fs::write(dir.path().join(".obsidian/x.json"), "").unwrap();
        fs::write(dir.path().join("top.md"), "").unwrap();
        let vault = Vault::open(dir.path()).unwrap();
        let paths = |under: &str| -> Vec<PathBuf> {
            vault.list_files(Path::new(under)).unwrap().into_iter().map(|file| file.path).collect()
        };
        assert_eq!(paths(""), [PathBuf::from("a/b/img.png"), PathBuf::from("a/n.md"), PathBuf::from("top.md")]);
        assert_eq!(paths("a/b"), [PathBuf::from("a/b/img.png")]);
        assert_eq!(paths("top.md"), [PathBuf::from("top.md")]);
        assert!(paths("gone").is_empty());
        assert_eq!(vault.list_files(Path::new("a/n.md")).unwrap()[0].stamp.size, 5);
        assert!(vault.list_files(Path::new("../x")).is_err());
    }

    #[test]
    fn names_become_paths_in_the_folder() {
        let a = FolderPath::new("a").unwrap();
        let path = |note: NotePath| note.as_path().to_path_buf();
        assert_eq!(path(a.note("Idea").unwrap()), PathBuf::from("a/Idea.md"));
        assert_eq!(path(a.note(" Plan.md ").unwrap()), PathBuf::from("a/Plan.md"));
        assert_eq!(path(FolderPath::root().note("Top").unwrap()), PathBuf::from("Top.md"));
        assert_eq!(a.folder("Sub").unwrap().as_path(), Path::new("a/Sub"));
        for bad in ["", "  ", "x/", "a/b", "/Top", ".hidden", "..", "what?", "a#b", "[[x]]", "c:d", "t\tab"] {
            assert!(a.note(bad).is_err() && a.folder(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn renaming_keeps_the_folder_and_the_extension() {
        let note = NotePath::new("a/Old.MD").unwrap();
        assert_eq!(note.renamed("New").unwrap().as_path(), Path::new("a/New.MD"));
        assert_eq!(note.renamed("New.md").unwrap().as_path(), Path::new("a/New.md"));
        assert_eq!(note.moved_to(&FolderPath::root()).as_path(), Path::new("Old.MD"));
        let folder = FolderPath::new("a/b").unwrap();
        assert_eq!(folder.renamed("c").unwrap().as_path(), Path::new("a/c"));
        assert_eq!(folder.moved_to(&FolderPath::root()).unwrap().as_path(), Path::new("b"));
        assert!(FolderPath::root().renamed("x").is_err());
        assert!(FolderPath::new("../x").is_err() && FolderPath::new(".git").is_err());
    }

    #[test]
    fn folders_are_created_moved_and_trashed_without_overwriting() {
        let dir = TempDir::new();
        let vault = Vault::open(dir.path()).unwrap();
        let a = FolderPath::new("a").unwrap();
        let b = FolderPath::new("b").unwrap();
        vault.create_folder(&a).unwrap();
        vault.create_folder(&b).unwrap();
        assert!(matches!(vault.create_folder(&a), Err(VaultError::Conflict(_))));
        assert!(vault.create_folder(&FolderPath::root()).is_err());
        vault.write_note(&NotePath::new("a/n.md").unwrap(), "N", None).unwrap();

        // Into itself, onto an existing folder: refused, nothing changes.
        assert!(vault.rename_folder(&a, &FolderPath::new("a/x").unwrap()).is_err());
        assert!(matches!(vault.rename_folder(&a, &b), Err(VaultError::Conflict(_))));
        assert!(dir.path().join("a/n.md").exists());

        let moved = a.moved_to(&b).unwrap();
        vault.rename_folder(&a, &moved).unwrap();
        assert_eq!(vault.read_note(&NotePath::new("b/a/n.md").unwrap()).unwrap().text, "N");
        assert!(!dir.path().join("a").exists());

        let mut trashed = None;
        vault
            .trash_folder(&moved, |path| {
                trashed = Some(path.to_path_buf());
                fs::remove_dir_all(path)
            })
            .unwrap();
        assert_eq!(trashed, Some(vault.root().join("b/a")));
        assert!(vault.trash_folder(&FolderPath::root(), |_| Ok(())).is_err());
    }

    #[test]
    fn rename_moves_notes_into_new_folders_and_never_overwrites() {
        let dir = TempDir::new();
        let vault = Vault::open(dir.path()).unwrap();
        let a = NotePath::new("a.md").unwrap();
        let b = NotePath::new("sub/b.md").unwrap();
        let c = NotePath::new("c.md").unwrap();
        vault.write_note(&a, "A", None).unwrap();
        vault.write_note(&c, "C", None).unwrap();

        vault.rename_note(&a, &b).unwrap();
        assert!(!dir.path().join("a.md").exists());
        assert_eq!(vault.read_note(&b).unwrap().text, "A");

        assert!(matches!(vault.rename_note(&b, &c), Err(VaultError::Conflict(_))));
        assert_eq!(vault.read_note(&b).unwrap().text, "A");
        assert_eq!(vault.read_note(&c).unwrap().text, "C");
    }

    #[test]
    fn trash_receives_only_checked_regular_files() {
        let dir = TempDir::new();
        let vault = Vault::open(dir.path()).unwrap();
        let note = NotePath::new("n.md").unwrap();
        vault.write_note(&note, "x", None).unwrap();
        let mut trashed = None;
        vault
            .trash_note(&note, |path| {
                trashed = Some(path.to_path_buf());
                fs::remove_file(path)
            })
            .unwrap();
        assert_eq!(trashed, Some(vault.root().join("n.md")));
        assert!(vault.trash_note(&note, |_| Ok(())).is_err(), "missing note");
    }

    #[test]
    fn check_note_reports_unchanged_changed_and_missing() {
        let dir = TempDir::new();
        let vault = Vault::open(dir.path()).unwrap();
        let note = NotePath::new("a.md").unwrap();
        let version = vault.write_note(&note, "one", None).unwrap();

        assert!(matches!(vault.check_note(&note, version), Ok(DiskState::Unchanged)));
        fs::write(dir.path().join("a.md"), "two").unwrap();
        match vault.check_note(&note, version) {
            Ok(DiskState::Changed(current)) => assert_eq!(current.text, "two"),
            other => panic!("expected Changed, got {other:?}"),
        }
        fs::remove_file(dir.path().join("a.md")).unwrap();
        assert!(matches!(vault.check_note(&note, version), Ok(DiskState::Missing)));
    }

    #[test]
    fn write_copy_picks_a_free_name_and_never_overwrites() {
        let dir = TempDir::new();
        let vault = Vault::open(dir.path()).unwrap();
        let note = NotePath::new("sub/Note.md").unwrap();
        vault.write_note(&note, "original", None).unwrap();

        let first = vault.write_copy(&note, "mine", "conflicted copy").unwrap();
        let second = vault.write_copy(&note, "mine again", "conflicted copy").unwrap();
        assert_eq!(first.to_string(), "sub/Note (conflicted copy).md");
        assert_eq!(second.to_string(), "sub/Note (conflicted copy 2).md");
        assert_eq!(vault.read_note(&first).unwrap().text, "mine");
        assert_eq!(vault.read_note(&note).unwrap().text, "original");
    }

    #[test]
    fn note_path_rejects_paths_outside_visible_markdown() {
        for bad in ["", "a", "a.txt", "/a.md", "../a.md", "a/../../b.md", ".hidden/a.md", "a/.b.md"] {
            assert!(NotePath::new(bad).is_err(), "{bad:?} should be rejected");
        }
        assert_eq!(NotePath::new("./notes/a.md").unwrap(), NotePath::new("notes/a.md").unwrap());
        assert!(NotePath::new("Notes/Readme.MD").is_ok());
    }

    #[test]
    fn lists_only_visible_regular_markdown_files() {
        let dir = TempDir::new();
        let root = dir.path();
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::create_dir_all(root.join(".vibemata")).unwrap();
        for file in ["a.md", "B.MD", "sub/c.md", "notes.txt", ".vibemata/x.md", "sub/.hidden.md"] {
            fs::write(root.join(file), "x").unwrap();
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(root.join("a.md"), root.join("link.md")).unwrap();

        let vault = Vault::open(root).unwrap();
        let listed: Vec<String> = vault.list_notes().unwrap().iter().map(ToString::to_string).collect();
        assert_eq!(listed, ["B.MD", "a.md", "sub/c.md"]);
    }

    #[test]
    fn write_round_trips_and_never_overwrites_external_changes() {
        let dir = TempDir::new();
        let vault = Vault::open(dir.path()).unwrap();
        let note = NotePath::new("folder/new.md").unwrap();
        let on_disk = dir.path().join("folder/new.md");

        let v1 = vault.write_note(&note, "# Hello\n", None).unwrap();
        assert!(matches!(vault.write_note(&note, "again", None), Err(VaultError::Conflict(_))));

        let read = vault.read_note(&note).unwrap();
        assert_eq!(read.text, "# Hello\n");
        assert_eq!(read.version, v1);

        fs::write(&on_disk, "edited elsewhere").unwrap();
        assert!(matches!(vault.write_note(&note, "mine", Some(v1)), Err(VaultError::Conflict(_))));
        assert_eq!(fs::read_to_string(&on_disk).unwrap(), "edited elsewhere");

        let fresh = vault.read_note(&note).unwrap();
        vault.write_note(&note, "mine", Some(fresh.version)).unwrap();
        assert_eq!(fs::read_to_string(&on_disk).unwrap(), "mine");

        let leftovers: Vec<String> = fs::read_dir(dir.path().join("folder"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(leftovers, ["new.md"], "no temporary files may remain");
    }

    #[test]
    fn refuses_non_utf8_notes() {
        let dir = TempDir::new();
        fs::write(dir.path().join("bad.md"), [0xff, 0xfe, 0x00]).unwrap();
        let vault = Vault::open(dir.path()).unwrap();
        let note = NotePath::new("bad.md").unwrap();
        assert!(matches!(vault.read_note(&note), Err(VaultError::NotUtf8(_))));
    }

    #[cfg(unix)]
    #[test]
    fn refuses_to_follow_symlinked_folders() {
        let outside = TempDir::new();
        fs::write(outside.path().join("secret.md"), "secret").unwrap();
        let dir = TempDir::new();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("linked")).unwrap();

        let vault = Vault::open(dir.path()).unwrap();
        let note = NotePath::new("linked/secret.md").unwrap();
        assert!(matches!(vault.read_note(&note), Err(VaultError::Symlink(_))));
        assert!(matches!(vault.write_note(&note, "x", None), Err(VaultError::Symlink(_))));
        assert_eq!(fs::read_to_string(outside.path().join("secret.md")).unwrap(), "secret");
    }
}
