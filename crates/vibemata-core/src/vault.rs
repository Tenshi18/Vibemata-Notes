//! Access to a vault: a user-chosen folder of ordinary Markdown notes.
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
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Debug)]
pub enum VaultError {
    Io { path: PathBuf, source: io::Error },
    NotADirectory(PathBuf),
    /// Absolute, escaping (`..`), hidden, or not a `.md` file.
    InvalidPath(PathBuf),
    /// The note is not valid UTF-8; it is refused rather than lossily converted,
    /// because saving a lossy conversion would corrupt the file.
    NotUtf8(PathBuf),
    /// The path or one of its parent folders is a symbolic link.
    Symlink(PathBuf),
    /// The note changed (or appeared) on disk since it was read.
    Conflict(PathBuf),
    /// The vault could not be watched for external changes.
    Watch(notify::Error),
}

impl fmt::Display for VaultError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => write!(f, "{}: {source}", path.display()),
            Self::NotADirectory(p) => write!(f, "{} is not a folder", p.display()),
            Self::InvalidPath(p) => write!(f, "{} is not a valid note path", p.display()),
            Self::NotUtf8(p) => write!(f, "{} is not valid UTF-8 text", p.display()),
            Self::Symlink(p) => write!(f, "{} is a symbolic link, which vaults do not follow", p.display()),
            Self::Conflict(p) => write!(f, "{} changed on disk since it was read", p.display()),
            Self::Watch(e) => write!(f, "cannot watch the vault for changes: {e}"),
        }
    }
}

impl Error for VaultError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Watch(source) => Some(source),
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
}

impl fmt::Display for NotePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.display().fmt(f)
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

#[derive(Debug, Clone)]
pub struct Vault {
    root: PathBuf,
}

impl Vault {
    /// Opens an existing folder as a vault. Opening never modifies the folder.
    pub fn open(root: impl AsRef<Path>) -> Result<Self, VaultError> {
        let root = root.as_ref();
        let root = fs::canonicalize(root).map_err(|e| io_error(root, e))?;
        if !root.is_dir() {
            return Err(VaultError::NotADirectory(root));
        }
        Ok(Self { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Lists all visible `.md` files, sorted by path. Hidden entries (names starting
    /// with `.`), symbolic links and non-regular files are skipped.
    pub fn list_notes(&self) -> Result<Vec<NotePath>, VaultError> {
        let mut notes = Vec::new();
        let mut pending = vec![PathBuf::new()];
        while let Some(relative_dir) = pending.pop() {
            let dir = self.root.join(&relative_dir);
            for entry in fs::read_dir(&dir).map_err(|e| io_error(&dir, e))? {
                let entry = entry.map_err(|e| io_error(&dir, e))?;
                let name = entry.file_name();
                if is_hidden(&name) {
                    continue;
                }
                // `file_type` does not follow symlinks, so links are neither files nor dirs here.
                let file_type = entry.file_type().map_err(|e| io_error(&entry.path(), e))?;
                let relative = relative_dir.join(&name);
                if file_type.is_dir() {
                    pending.push(relative);
                } else if file_type.is_file() && has_note_extension(&relative) {
                    notes.push(NotePath(relative));
                }
            }
        }
        notes.sort();
        Ok(notes)
    }

    pub fn read_note(&self, note: &NotePath) -> Result<Note, VaultError> {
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

    /// Resolves a note path, refusing to pass through symbolic links (ADR-0003).
    fn checked_path(&self, note: &NotePath) -> Result<PathBuf, VaultError> {
        let mut path = self.root.clone();
        for component in note.0.components() {
            path.push(component);
            match fs::symlink_metadata(&path) {
                Ok(meta) if meta.file_type().is_symlink() => return Err(VaultError::Symlink(path)),
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => break,
                Err(e) => return Err(io_error(&path, e)),
            }
        }
        Ok(self.root.join(&note.0))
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
