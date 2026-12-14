//! Watching a vault for changes made outside the app (other editors, Syncthing).
//!
//! Raw file-system events are treated only as hints (ADR-0006): they are filtered
//! (hidden entries and read-only accesses are ignored), coalesced, and delivered as
//! one [`VaultChanges`] batch per burst. Consumers then re-check the files they care
//! about instead of trusting event kinds, which differ between editors and platforms.
//!
//! In an encrypted vault, events name object files. After each burst the object tree
//! is refreshed, and the vault paths that appeared, disappeared or changed are
//! reported instead (ADR-0012).

use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use notify::event::{AccessKind, AccessMode, MetadataKind, ModifyKind};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};

use crate::vault::{Vault, VaultError, is_hidden};

/// A burst of events ends after this long without a new event…
const QUIET_PERIOD: Duration = Duration::from_millis(250);
/// …or at the latest after this long, so continuous writes still get reported.
const MAX_DELAY: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VaultChanges {
    /// Changed visible entries (files or folders), relative to the vault root.
    pub paths: BTreeSet<PathBuf>,
    /// Events may have been lost: consumers must re-check everything.
    pub rescan: bool,
}

/// Watches a vault until dropped.
pub struct VaultWatcher {
    _watcher: RecommendedWatcher,
}

impl VaultWatcher {
    /// Starts watching. `on_change` is called on a background thread, once per burst
    /// of changes; it must hand the batch over to the UI thread itself.
    pub fn start<F>(vault: &Vault, on_change: F) -> Result<Self, VaultError>
    where
        F: Fn(VaultChanges) + Send + 'static,
    {
        let root = vault.root().to_path_buf();
        let (sender, receiver) = mpsc::channel::<notify::Result<Event>>();
        let mut watcher = notify::recommended_watcher(sender).map_err(VaultError::Watch)?;
        watcher
            .watch(&root, RecursiveMode::Recursive)
            .map_err(VaultError::Watch)?;
        let store = vault.encrypted_store().cloned();
        // The thread ends once the watcher (and with it the sender) is dropped.
        thread::Builder::new()
            .name("vault-watcher".into())
            .spawn({
                let root = root.clone();
                move || match store {
                    None => debounce(
                        &receiver,
                        |changes, event| add_event(&root, changes, event),
                        |changes| {
                            if changes.rescan || !changes.paths.is_empty() {
                                on_change(changes);
                            }
                        },
                    ),
                    // `rescan` marks a burst that touched `objects/`; the store then
                    // works out which vault paths changed.
                    Some(store) => debounce(
                        &receiver,
                        |changes, event| {
                            if touches_objects(&root, &event) {
                                changes.rescan = true;
                            }
                        },
                        |changes| {
                            if !changes.rescan {
                                return;
                            }
                            match store.refresh_changes() {
                                Ok(paths) if paths.is_empty() => {}
                                Ok(paths) => on_change(VaultChanges { paths, rescan: false }),
                                Err(_) => on_change(VaultChanges { paths: BTreeSet::new(), rescan: true }),
                            }
                        },
                    ),
                }
            })
            .map_err(|source| VaultError::Io { path: root, source })?;
        Ok(Self { _watcher: watcher })
    }
}

/// Collects events into one [`VaultChanges`] per burst with `add`, then hands each
/// burst to `finish`.
fn debounce(
    events: &Receiver<notify::Result<Event>>,
    mut add: impl FnMut(&mut VaultChanges, notify::Result<Event>),
    finish: impl Fn(VaultChanges),
) {
    loop {
        let Ok(first) = events.recv() else { return };
        let mut changes = VaultChanges::default();
        add(&mut changes, first);
        let burst_start = Instant::now();
        while let Some(remaining) = MAX_DELAY.checked_sub(burst_start.elapsed()) {
            match events.recv_timeout(QUIET_PERIOD.min(remaining)) {
                Ok(event) => add(&mut changes, event),
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
        finish(changes);
    }
}

/// Whether an event in an encrypted vault may have changed an object file. Errors
/// and lost events count as changes; the refresh that follows checks everything.
fn touches_objects(root: &Path, event: &notify::Result<Event>) -> bool {
    let Ok(event) = event else { return true };
    if event.need_rescan() {
        return true;
    }
    is_relevant_kind(&event.kind)
        && event.paths.iter().any(|path| {
            path == root
                || relevant_path(root, path).is_some_and(|relative| relative.starts_with(crate::vault::OBJECTS_DIR))
        })
}

fn add_event(root: &Path, changes: &mut VaultChanges, event: notify::Result<Event>) {
    let Ok(event) = event else {
        changes.rescan = true;
        return;
    };
    if event.need_rescan() {
        changes.rescan = true;
    }
    if !is_relevant_kind(&event.kind) {
        return;
    }
    for path in &event.paths {
        if path == root {
            changes.rescan = true;
        } else if let Some(relative) = relevant_path(root, path) {
            changes.paths.insert(relative);
        }
    }
}

/// Reads (including our own) must not trigger change handling.
fn is_relevant_kind(kind: &EventKind) -> bool {
    match kind {
        EventKind::Access(AccessKind::Close(AccessMode::Write)) => true,
        EventKind::Access(_) => false,
        EventKind::Modify(ModifyKind::Metadata(MetadataKind::AccessTime)) => false,
        _ => true,
    }
}

/// The path relative to the vault root, unless it lies outside the vault or inside
/// a hidden entry (our temp files, `.vibemata/`, `.obsidian/`, Syncthing temp files, …).
fn relevant_path(root: &Path, path: &Path) -> Option<PathBuf> {
    let relative = path.strip_prefix(root).ok()?;
    let visible = relative
        .components()
        .all(|c| matches!(c, Component::Normal(name) if !is_hidden(name)));
    (visible && relative.components().next().is_some()).then(|| relative.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::TempDir;
    use std::fs;

    #[test]
    fn relevant_path_keeps_only_visible_entries_inside_the_vault() {
        let root = Path::new("/vault");
        assert_eq!(relevant_path(root, Path::new("/vault/a.md")), Some("a.md".into()));
        assert_eq!(relevant_path(root, Path::new("/vault/sub/b.md")), Some("sub/b.md".into()));
        assert_eq!(relevant_path(root, Path::new("/vault/sub")), Some("sub".into()));
        for ignored in [
            "/vault",
            "/vault/.vibemata-tmp-1-2",
            "/vault/.obsidian/workspace.json",
            "/vault/sub/.syncthing.b.md.tmp",
            "/elsewhere/a.md",
        ] {
            assert_eq!(relevant_path(root, Path::new(ignored)), None, "{ignored}");
        }
    }

    #[test]
    fn reports_visible_changes_and_ignores_hidden_ones() {
        let dir = TempDir::new();
        let vault = Vault::open(dir.path()).unwrap();
        let (sender, receiver) = mpsc::channel();
        let _watcher = VaultWatcher::start(&vault, move |changes| {
            let _ = sender.send(changes);
        })
        .unwrap();

        fs::write(dir.path().join(".hidden.md"), "x").unwrap();
        fs::create_dir(dir.path().join(".vibemata")).unwrap();
        fs::write(dir.path().join(".vibemata/vault.toml"), "x").unwrap();
        fs::write(dir.path().join("visible.md"), "x").unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut seen = BTreeSet::new();
        while !seen.contains(Path::new("visible.md")) {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .expect("timed out waiting for a change notification");
            let changes = receiver
                .recv_timeout(remaining)
                .expect("timed out waiting for a change notification");
            seen.extend(changes.paths);
        }
        assert!(
            seen.iter().all(|p| !p.to_string_lossy().starts_with('.')),
            "hidden entries were reported: {seen:?}"
        );
    }

    #[test]
    fn reports_vault_paths_in_encrypted_vaults() {
        use crate::crypto::Argon2Settings;
        use crate::vault::NotePath;

        const PASSPHRASE: &str = "a long test passphrase";
        let fast = Argon2Settings { memory_kib: 64, iterations: 1, parallelism: 1 };
        let dir = TempDir::new();
        let (vault, _) = Vault::create_encrypted(dir.path(), PASSPHRASE, fast).unwrap();
        let (sender, receiver) = mpsc::channel();
        let _watcher = VaultWatcher::start(&vault, move |changes| {
            let _ = sender.send(changes);
        })
        .unwrap();

        // Another device: a second unlock of the same folder.
        let key = Vault::key_file(dir.path()).unwrap().unlock_with_passphrase(PASSPHRASE).unwrap();
        let other = Vault::unlock(dir.path(), &key).unwrap();
        other.write_note(&NotePath::new("Secret/plan.md").unwrap(), "x", None).unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut seen = BTreeSet::new();
        while !seen.contains(Path::new("Secret/plan.md")) {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .expect("timed out waiting for a change notification");
            let changes = receiver
                .recv_timeout(remaining)
                .expect("timed out waiting for a change notification");
            assert!(!changes.rescan);
            seen.extend(changes.paths);
        }
        assert!(seen.iter().all(|path| !path.starts_with("objects")), "object files were reported: {seen:?}");
    }
}
