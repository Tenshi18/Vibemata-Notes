//! Per-device app and workspace state (ADR-0008).
//!
//! State is what the app remembers between launches: recent vaults, window size,
//! the open note and the cursor position in each note. It is never needed to read
//! a vault, so it lives outside the vault (ADR-0002) and every value is a hint:
//! a missing or corrupt file means starting fresh, and restored paths and
//! offsets must be checked against the current vault.
//!
//! Each client chooses the directory (`$XDG_STATE_HOME/vibemata` on Linux,
//! app-private storage on Android); this module defines the files' format and
//! how they are read and written.

use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::crypto::LocalKey;

/// Written into every state file, so later versions can migrate old files.
pub const FORMAT_VERSION: u32 = 1;
/// Vaults listed in [`AppState::recent_vaults`].
const MAX_RECENT_VAULTS: usize = 20;
/// Notes whose positions [`WorkspaceState`] keeps, most recent first.
const MAX_REMEMBERED_NOTES: usize = 200;

/// App-wide state: `app.toml`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppState {
    pub version: u32,
    /// Canonical vault paths, most recently opened first.
    pub recent_vaults: Vec<PathBuf>,
    /// Desktop clients only.
    pub window: WindowState,
}

impl Default for AppState {
    fn default() -> Self {
        Self { version: FORMAT_VERSION, recent_vaults: Vec::new(), window: WindowState::default() }
    }
}

impl AppState {
    /// Moves `vault` to the front of the recent vaults. Paths that are not valid
    /// UTF-8 are not remembered (the file format cannot hold them).
    pub fn add_recent_vault(&mut self, vault: &Path) {
        if vault.to_str().is_none() {
            return;
        }
        self.recent_vaults.retain(|known| known != vault);
        self.recent_vaults.insert(0, vault.to_path_buf());
        self.recent_vaults.truncate(MAX_RECENT_VAULTS);
    }
}

/// The main window's size when it is not maximized or fullscreen. A starting
/// hint only: tiling and scrolling window managers decide the size themselves.
/// The position is deliberately not stored (Wayland does not allow restoring it,
/// and it would fight tiling layouts on X11).
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WindowState {
    /// 0 when unknown.
    pub width: i32,
    pub height: i32,
    pub maximized: bool,
    /// Width of the note list; 0 when unknown.
    pub sidebar_width: i32,
    /// User preference on wide windows. Compact layouts always start closed.
    pub sidebar_hidden: bool,
}

/// State of one vault on this device: `vaults/<vault key>/workspace.toml`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkspaceState {
    pub version: u32,
    /// Vault-relative path of the open note.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub open_note: Option<String>,
    /// Source mode instead of live preview.
    pub source_mode: bool,
    /// Most recently left first.
    pub notes: Vec<NotePosition>,
}

impl Default for WorkspaceState {
    fn default() -> Self {
        Self { version: FORMAT_VERSION, open_note: None, source_mode: false, notes: Vec::new() }
    }
}

/// Where the user was in a note. Offsets are UTF-8 byte offsets into the note
/// text, like the core's other ranges; clamp them with [`clamp_offset`], since
/// the note may have changed since.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotePosition {
    /// Vault-relative path.
    pub path: String,
    pub cursor: usize,
    /// Start of the first visible line.
    pub top: usize,
}

impl WorkspaceState {
    pub fn position(&self, path: &str) -> Option<&NotePosition> {
        self.notes.iter().find(|note| note.path == path)
    }

    /// Follows a renamed or moved note: its position and, if it was open, the
    /// open note.
    pub fn rename_note(&mut self, from: &str, to: &str) {
        self.notes.retain(|note| note.path != to);
        for note in &mut self.notes {
            if note.path == from {
                note.path = to.to_string();
            }
        }
        if self.open_note.as_deref() == Some(from) {
            self.open_note = Some(to.to_string());
        }
    }

    /// Follows a renamed or moved folder: the notes inside it.
    pub fn rename_folder(&mut self, from: &str, to: &str) {
        let moved = |path: &str| {
            let rest = path.strip_prefix(from)?.strip_prefix('/')?;
            Some(format!("{to}/{rest}"))
        };
        for note in &mut self.notes {
            if let Some(path) = moved(&note.path) {
                note.path = path;
            }
        }
        if let Some(path) = self.open_note.as_deref().and_then(moved) {
            self.open_note = Some(path);
        }
    }

    /// Forgets a deleted note.
    pub fn forget_note(&mut self, path: &str) {
        self.notes.retain(|note| note.path != path);
        if self.open_note.as_deref() == Some(path) {
            self.open_note = None;
        }
    }

    /// Forgets the notes of a deleted folder.
    pub fn forget_folder(&mut self, folder: &str) {
        let inside = |path: &str| path.strip_prefix(folder).is_some_and(|rest| rest.starts_with('/'));
        self.notes.retain(|note| !inside(&note.path));
        if self.open_note.as_deref().is_some_and(inside) {
            self.open_note = None;
        }
    }

    /// Records a position, keeping only the most recent notes.
    pub fn remember(&mut self, position: NotePosition) {
        self.notes.retain(|note| note.path != position.path);
        self.notes.insert(0, position);
        self.notes.truncate(MAX_REMEMBERED_NOTES);
    }
}

/// `offset` moved into `text` and down to a `char` boundary.
pub fn clamp_offset(text: &str, offset: usize) -> usize {
    let mut offset = offset.min(text.len());
    while !text.is_char_boundary(offset) {
        offset -= 1;
    }
    offset
}

/// A file-system-safe directory name for a vault: its folder name (readable, for
/// people cleaning up by hand) and a hash of its canonical path (unique).
pub fn vault_key(root: &Path) -> String {
    let name: String = root
        .file_name()
        .map(|name| name.to_string_lossy())
        .unwrap_or_default()
        .chars()
        .map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .take(40)
        .collect();
    // FNV-1a: stable across Rust versions, unlike `DefaultHasher`.
    let hash = root.as_os_str().as_encoded_bytes().iter().fold(0xcbf2_9ce4_8422_2325_u64, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
    });
    let name = if name.is_empty() { "vault".to_string() } else { name };
    format!("{name}-{:08x}", hash >> 32)
}

#[derive(Debug)]
pub enum StateError {
    Io(PathBuf, io::Error),
    /// The file exists but is not valid state; callers start fresh.
    Corrupt(PathBuf, String),
}

impl std::fmt::Display for StateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(path, err) => write!(f, "{}: {err}", path.display()),
            Self::Corrupt(path, err) => write!(f, "{}: unreadable state: {err}", path.display()),
        }
    }
}

impl std::error::Error for StateError {}

/// Reads a state file. `Ok(None)` if it does not exist. Unknown keys are ignored
/// and missing ones take their defaults, so older and newer files still load.
pub fn load<T: DeserializeOwned>(path: &Path) -> Result<Option<T>, StateError> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(StateError::Io(path.to_path_buf(), err)),
    };
    toml::from_str(&text)
        .map(Some)
        .map_err(|err| StateError::Corrupt(path.to_path_buf(), err.to_string()))
}

/// Writes a state file atomically (temporary file, then rename), creating its
/// directory. The directory is private to the user (0700) and the file too
/// (0600): note paths are private.
pub fn save<T: Serialize>(path: &Path, value: &T) -> Result<(), StateError> {
    let text = toml::to_string_pretty(value).map_err(|err| StateError::Corrupt(path.to_path_buf(), err.to_string()))?;
    write_private_atomically(path, text.as_bytes()).map_err(|err| StateError::Io(path.to_path_buf(), err))
}

/// Like [`load`], for a file written by [`save_sealed`]: the state of an encrypted
/// vault, sealed with its local key (ADR-0012). A file that does not decrypt is
/// [`StateError::Corrupt`], so callers start fresh.
pub fn load_sealed<T: DeserializeOwned>(path: &Path, key: &LocalKey) -> Result<Option<T>, StateError> {
    let sealed = match fs::read(path) {
        Ok(sealed) => sealed,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(StateError::Io(path.to_path_buf(), err)),
    };
    let corrupt = |reason: String| StateError::Corrupt(path.to_path_buf(), reason);
    let bytes = key.open(SEALED_STATE_PURPOSE, &sealed).map_err(|err| corrupt(err.to_string()))?;
    let text = String::from_utf8(bytes).map_err(|err| corrupt(err.to_string()))?;
    toml::from_str(&text).map(Some).map_err(|err| corrupt(err.to_string()))
}

/// Like [`save`], sealing the file with an encrypted vault's local key, so note
/// paths and positions cannot be read while the vault is locked (ADR-0012).
pub fn save_sealed<T: Serialize>(path: &Path, value: &T, key: &LocalKey) -> Result<(), StateError> {
    let text = toml::to_string_pretty(value).map_err(|err| StateError::Corrupt(path.to_path_buf(), err.to_string()))?;
    let sealed =
        key.seal(SEALED_STATE_PURPOSE, text.as_bytes()).map_err(|err| StateError::Corrupt(path.to_path_buf(), err.to_string()))?;
    write_private_atomically(path, &sealed).map_err(|err| StateError::Io(path.to_path_buf(), err))
}

/// The purpose sealed state files are bound to.
const SEALED_STATE_PURPOSE: &str = "state";

/// Writes a per-device file atomically (temporary file, then rename), creating
/// its directory. Both are private to the user: the directory 0700, the file
/// 0600. Also used for caches (ADR-0011).
pub(crate) fn write_private_atomically(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let dir = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    let name = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
    let temp = dir.join(format!(".{}.tmp-{}", name.to_string_lossy(), std::process::id()));
    let result = write_private(&temp, bytes).and_then(|()| fs::rename(&temp, path));
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

/// Writes and syncs a new file readable only by the user.
fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::TempDir;

    #[test]
    fn state_round_trips_and_missing_files_load_as_none() {
        let dir = TempDir::new();
        let path = dir.path().join("vaults/x/workspace.toml");
        assert!(load::<WorkspaceState>(&path).unwrap().is_none());

        let mut state = WorkspaceState { open_note: Some("a/b.md".into()), source_mode: true, ..Default::default() };
        state.remember(NotePosition { path: "a/b.md".into(), cursor: 12, top: 3 });
        save(&path, &state).unwrap();
        assert_eq!(load::<WorkspaceState>(&path).unwrap(), Some(state));
        let mode = fs::metadata(&path).unwrap().permissions();
        assert_eq!(std::os::unix::fs::PermissionsExt::mode(&mode) & 0o777, 0o600);
    }

    #[test]
    fn hiding_the_sidebar_keeps_its_width_between_launches() {
        let dir = TempDir::new();
        let path = dir.path().join("app.toml");
        let mut app = AppState::default();
        app.window.sidebar_width = 284;
        app.window.sidebar_hidden = true;
        save(&path, &app).unwrap();
        let restored: AppState = load(&path).unwrap().unwrap();
        assert_eq!(restored.window, app.window);
    }

    #[test]
    fn sealed_state_needs_its_key_and_reveals_no_paths() {
        use zeroize::Zeroizing;

        let dir = TempDir::new();
        let file = dir.path().join("workspace.sealed");
        let key = LocalKey::new(Zeroizing::new([1; 32]));
        let state = WorkspaceState { open_note: Some("Health/Biopsy results.md".into()), ..WorkspaceState::default() };
        save_sealed(&file, &state, &key).unwrap();

        let bytes = fs::read(&file).unwrap();
        assert!(!bytes.windows(6).any(|w| w == b"Biopsy"));
        let loaded: WorkspaceState = load_sealed(&file, &key).unwrap().unwrap();
        assert_eq!(loaded.open_note.as_deref(), Some("Health/Biopsy results.md"));
        let other = LocalKey::new(Zeroizing::new([2; 32]));
        assert!(matches!(load_sealed::<WorkspaceState>(&file, &other), Err(StateError::Corrupt(..))));
        assert!(load_sealed::<WorkspaceState>(&dir.path().join("missing"), &key).unwrap().is_none());
    }

    #[test]
    fn unknown_and_missing_keys_are_tolerated_and_garbage_is_corrupt() {
        let dir = TempDir::new();
        let path = dir.path().join("app.toml");
        fs::write(&path, "future_key = 1\n[window]\nwidth = 800\n").unwrap();
        let state: AppState = load(&path).unwrap().unwrap();
        assert_eq!(state.window.width, 800);
        assert!(!state.window.sidebar_hidden);
        assert!(state.recent_vaults.is_empty());

        fs::write(&path, "this is [not toml").unwrap();
        assert!(matches!(load::<AppState>(&path), Err(StateError::Corrupt(..))));
    }

    #[test]
    fn recent_lists_move_entries_to_the_front_and_stay_bounded() {
        let mut app = AppState::default();
        app.add_recent_vault(Path::new("/a"));
        app.add_recent_vault(Path::new("/b"));
        app.add_recent_vault(Path::new("/a"));
        assert_eq!(app.recent_vaults, [PathBuf::from("/a"), PathBuf::from("/b")]);

        let mut workspace = WorkspaceState::default();
        for i in 0..MAX_REMEMBERED_NOTES + 5 {
            workspace.remember(NotePosition { path: format!("{i}.md"), cursor: i, top: 0 });
        }
        assert_eq!(workspace.notes.len(), MAX_REMEMBERED_NOTES);
        assert_eq!(workspace.position("204.md").map(|p| p.cursor), Some(204));
        assert!(workspace.position("0.md").is_none());
    }

    #[test]
    fn renamed_and_deleted_notes_are_followed() {
        let mut workspace = WorkspaceState { open_note: Some("a.md".into()), ..Default::default() };
        workspace.remember(NotePosition { path: "a.md".into(), cursor: 5, top: 0 });
        workspace.rename_note("a.md", "x/b.md");
        assert_eq!(workspace.open_note.as_deref(), Some("x/b.md"));
        assert_eq!(workspace.position("x/b.md").map(|p| p.cursor), Some(5));
        workspace.forget_note("x/b.md");
        assert!(workspace.open_note.is_none() && workspace.notes.is_empty());
    }

    #[test]
    fn renamed_and_deleted_folders_are_followed() {
        let mut workspace = WorkspaceState { open_note: Some("x/y/a.md".into()), ..Default::default() };
        for path in ["x/y/a.md", "xy/b.md", "c.md"] {
            workspace.remember(NotePosition { path: path.into(), cursor: 0, top: 0 });
        }
        workspace.rename_folder("x", "z/x");
        assert_eq!(workspace.open_note.as_deref(), Some("z/x/y/a.md"));
        assert!(workspace.position("z/x/y/a.md").is_some() && workspace.position("xy/b.md").is_some());
        workspace.forget_folder("z");
        assert!(workspace.open_note.is_none());
        assert_eq!(workspace.notes.len(), 2);
    }

    #[test]
    fn vault_keys_are_readable_unique_and_stable() {
        let key = vault_key(Path::new("/home/me/My Notes"));
        assert!(key.starts_with("My_Notes-"), "{key}");
        assert_ne!(key, vault_key(Path::new("/other/My Notes")));
        assert_eq!(key, vault_key(Path::new("/home/me/My Notes")));
        assert!(vault_key(Path::new("/")).starts_with("vault-"));
    }

    #[test]
    fn offsets_are_clamped_to_char_boundaries() {
        assert_eq!(clamp_offset("aé", 2), 1);
        assert_eq!(clamp_offset("ab", 10), 2);
    }
}
