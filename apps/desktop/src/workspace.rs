//! Remembering the workspace between launches (ADR-0008).
//!
//! Files live in `$XDG_STATE_HOME/vibemata` (default `~/.local/state/vibemata`):
//! `app.toml` for recent vaults and the window, and
//! `vaults/<vault key>/workspace.toml` for each vault (`workspace.sealed`, sealed
//! with the vault's local key, for encrypted vaults: ADR-0012). Plain files rather than
//! GSettings, so the app needs no installed schema and behaves the same on any
//! desktop or window manager. Every failure here is reported on stderr and
//! otherwise ignored: losing state must never stop the app.

use std::path::{Path, PathBuf};

use vibemata_core::crypto::LocalKey;
use vibemata_core::state::{self, AppState, WorkspaceState};

const APP_FILE: &str = "app.toml";
const WORKSPACE_FILE: &str = "workspace.toml";
const SEALED_WORKSPACE_FILE: &str = "workspace.sealed";

pub struct Persistence {
    /// `None` if neither `XDG_STATE_HOME` nor `HOME` is set: nothing is stored.
    dir: Option<PathBuf>,
    app: AppState,
    /// The open vault's workspace, the file it is stored in, and the key it is
    /// sealed with for an encrypted vault.
    workspace: Option<(PathBuf, WorkspaceState, Option<LocalKey>)>,
}

impl Persistence {
    pub fn load() -> Self {
        let dir = state_dir();
        let app = dir
            .as_ref()
            .map(|dir| load_or_default(state::load(&dir.join(APP_FILE))))
            .unwrap_or_default();
        Self { dir, app, workspace: None }
    }

    pub fn app(&self) -> &AppState {
        &self.app
    }

    pub fn app_mut(&mut self) -> &mut AppState {
        &mut self.app
    }

    /// Switches to `root`'s workspace (loading it) and records the vault as recent.
    /// `local_key` is the vault's ([`vibemata_core::vault::Vault::local_key`]): an
    /// encrypted vault's workspace is sealed with it.
    pub fn open_vault(&mut self, root: &Path, local_key: Option<LocalKey>) -> &WorkspaceState {
        self.app.add_recent_vault(root);
        let name = if local_key.is_some() { SEALED_WORKSPACE_FILE } else { WORKSPACE_FILE };
        let file = self.dir.as_ref().map(|dir| dir.join("vaults").join(state::vault_key(root)).join(name));
        let workspace = file
            .as_deref()
            .map(|file| match &local_key {
                Some(key) => load_or_default(state::load_sealed(file, key)),
                None => load_or_default(state::load(file)),
            })
            .unwrap_or_default();
        let (_, workspace, _) = self.workspace.insert((file.unwrap_or_default(), workspace, local_key));
        workspace
    }

    pub fn close_vault(&mut self) {
        self.workspace = None;
    }

    pub fn workspace_mut(&mut self) -> Option<&mut WorkspaceState> {
        self.workspace.as_mut().map(|(_, workspace, _)| workspace)
    }

    pub fn workspace(&self) -> Option<&WorkspaceState> {
        self.workspace.as_ref().map(|(_, workspace, _)| workspace)
    }

    /// Writes the app state and the open vault's workspace.
    pub fn save(&self) {
        let Some(dir) = &self.dir else { return };
        report(state::save(&dir.join(APP_FILE), &self.app));
        if let Some((file, workspace, key)) = &self.workspace
            && !file.as_os_str().is_empty()
        {
            report(match key {
                Some(key) => state::save_sealed(file, workspace, key),
                None => state::save(file, workspace),
            });
        }
    }
}

/// `$XDG_STATE_HOME/vibemata`, or `~/.local/state/vibemata`.
fn state_dir() -> Option<PathBuf> {
    xdg_dir("XDG_STATE_HOME", ".local/state")
}

/// Where the vault index of `vault_root` is cached (ADR-0002, ADR-0011):
/// `$XDG_CACHE_HOME/vibemata/<vault key>/index.bin`, `$XDG_CACHE_HOME`
/// defaulting to `~/.cache`. An encrypted vault's is `index.sealed`, sealed with
/// its local key (ADR-0012).
pub fn index_snapshot_path(vault_root: &Path, encrypted: bool) -> Option<PathBuf> {
    let name = if encrypted { "index.sealed" } else { "index.bin" };
    Some(cache_dir(vault_root)?.join(name))
}

/// `$XDG_CACHE_HOME/vibemata/<vault key>`.
pub(crate) fn cache_dir(vault_root: &Path) -> Option<PathBuf> {
    Some(xdg_dir("XDG_CACHE_HOME", ".cache")?.join(state::vault_key(vault_root)))
}

/// `$<variable>/vibemata`, or `~/<fallback>/vibemata`. The XDG spec says
/// relative values must be ignored.
pub(crate) fn xdg_dir(variable: &str, fallback: &str) -> Option<PathBuf> {
    let base = std::env::var_os(variable)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|home| home.is_absolute())
                .map(|home| home.join(fallback))
        })?;
    Some(base.join("vibemata"))
}

fn load_or_default<T: Default>(loaded: Result<Option<T>, state::StateError>) -> T {
    match loaded {
        Ok(value) => value.unwrap_or_default(),
        Err(err) => {
            eprintln!("vibemata: starting with fresh state: {err}");
            T::default()
        }
    }
}

fn report(result: Result<(), state::StateError>) {
    if let Err(err) = result {
        eprintln!("vibemata: could not save state: {err}");
    }
}

/// Converts a GTK character offset in `text` to a UTF-8 byte offset.
pub fn char_to_byte(text: &str, chars: i32) -> usize {
    let chars = usize::try_from(chars).unwrap_or(0);
    text.char_indices().nth(chars).map_or(text.len(), |(byte, _)| byte)
}

/// Converts a stored byte offset (which may be stale) to a GTK character offset.
pub fn byte_to_char(text: &str, byte: usize) -> i32 {
    let byte = state::clamp_offset(text, byte);
    i32::try_from(text[..byte].chars().count()).unwrap_or(i32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offsets_convert_between_chars_and_bytes() {
        let text = "aé b";
        assert_eq!(char_to_byte(text, 2), 3);
        assert_eq!(char_to_byte(text, 99), text.len());
        assert_eq!(byte_to_char(text, 3), 2);
        assert_eq!(byte_to_char(text, 2), 1); // inside "é": clamped down
        assert_eq!(byte_to_char(text, 99), 4);
    }
}
