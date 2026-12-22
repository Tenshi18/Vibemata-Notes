//! Keeping the vault index current (ADR-0011).
//!
//! The index is built on a worker thread inside the app when a vault opens; the
//! thread ends when it is done. There is no daemon: nothing runs when the app is
//! closed. Afterwards, the watcher's batches update the index: a few files at
//! once on the UI thread, many files (or a rescan) by building again on a worker
//! thread, which only reads files whose size or modification time changed.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use gtk::glib;
use vibemata_core::index::VaultIndex;
use vibemata_core::vault::NotePath;
use vibemata_core::watch::VaultChanges;

use crate::switcher::{self, Entry};
use crate::{Ui, profile, workspace};

/// How many recently used notes the quick switcher lists before anything is typed.
const RECENT_NOTES: usize = 20;
/// How many matches the quick switcher lists.
const MATCHES: usize = 50;

/// Batches with more changed paths than this are handled by building again on
/// a worker thread, so the window never waits for many files to be read.
const INLINE_UPDATE_LIMIT: usize = 64;

/// Where indexing stands for the open vault.
#[derive(Default)]
pub(crate) struct Indexing {
    /// Incremented for each vault opened, so a build of a previous vault that
    /// finishes late is ignored.
    generation: u32,
    session: Arc<()>,
    /// A worker thread is building the index.
    running: bool,
    /// Changes reported while it was building, applied when it is done.
    pending_paths: BTreeSet<PathBuf>,
    pending_rescan: bool,
}

impl Ui {
    /// Starts indexing a newly opened vault, forgetting the previous vault's index.
    pub(crate) fn index_new_vault(self: &Rc<Self>) {
        {
            let mut state = self.state.borrow_mut();
            state.index = None;
            let generation = state.indexing.generation.wrapping_add(1);
            state.indexing = Indexing { generation, ..Indexing::default() };
        }
        self.build_index();
    }

    /// Shows the quick switcher: recently used notes, or notes matching what is
    /// typed (by path, title or alias), from the index.
    pub(crate) fn go_to_note(self: &Rc<Self>) {
        if self.state.borrow().vault.is_none() {
            self.toast("Open a vault first.");
            return;
        }
        let search = {
            let ui = Rc::clone(self);
            move |query: &str| ui.switcher_entries(query)
        };
        let open = {
            let ui = Rc::clone(self);
            move |path| ui.open_note_focused(path)
        };
        switcher::present(&self.window, search, open);
    }

    fn switcher_entries(&self, query: &str) -> Result<Vec<Entry>, String> {
        let state = self.state.borrow();
        if query.trim().is_empty() {
            // Most recently left first, as recorded for restoring positions; the
            // note shown now is not offered.
            let shown = state.open.as_ref().map(|open| open.path.clone());
            let persistence = self.persistence.borrow();
            let recent = persistence.workspace().map(|workspace| workspace.notes.as_slice()).unwrap_or_default();
            return Ok(recent
                .iter()
                .filter_map(|position| NotePath::new(&position.path).ok())
                .filter(|path| Some(path) != shown.as_ref() && state.tree.notes.contains(path))
                .take(RECENT_NOTES)
                .map(|path| Entry { path, detail: None })
                .collect());
        }
        let Some(index) = &state.index else {
            return Err("The vault is still being indexed…".to_string());
        };
        Ok(index
            .find_notes(query, MATCHES)
            .into_iter()
            .map(|found| {
                // Say what matched when it is not the note's own name.
                let name = found.path.as_path().file_stem().and_then(|stem| stem.to_str()).unwrap_or_default();
                let detail = (found.matched != name && !found.path.to_string().starts_with(&found.matched))
                    .then_some(found.matched);
                Entry { path: found.path, detail }
            })
            .collect())
    }

    /// Applies a batch of changes from the watcher to the index.
    pub(crate) fn index_changes(self: &Rc<Self>, changes: &VaultChanges) {
        let rebuild = {
            let mut state = self.state.borrow_mut();
            if state.indexing.running {
                state.indexing.pending_paths.extend(changes.paths.iter().cloned());
                state.indexing.pending_rescan |= changes.rescan;
                return;
            }
            state.index.is_none() || changes.rescan || changes.paths.len() > INLINE_UPDATE_LIMIT
        };
        if rebuild {
            self.build_index();
            return;
        }
        let Some(vault) = self.state.borrow().vault.clone() else { return };
        // Plain data and file reads only: no GTK call while borrowed.
        let result = self
            .state
            .borrow_mut()
            .index
            .as_mut()
            .map(|index| index.update(&vault, changes.paths.iter().map(PathBuf::as_path)));
        if let Some(Err(err)) = result {
            self.toast(&format!("Could not update the index: {err}"));
        }
    }

    /// Builds the index on a worker thread, starting from the current one, so
    /// unchanged notes are not read again. Queries keep using the current index
    /// until the new one is ready.
    ///
    /// The worker also does the snapshot's file work (ADR-0011): the first build
    /// for a vault starts from the snapshot in the cache, and every build saves
    /// one, so the next launch only reads notes that changed meanwhile. A
    /// snapshot that cannot be used is reported on stderr and rebuilt.
    fn build_index(self: &Rc<Self>) {
        let (vault, previous, generation, session) = {
            let mut state = self.state.borrow_mut();
            let Some(vault) = state.vault.clone() else { return };
            state.indexing.running = true;
            (vault, state.index.clone(), state.indexing.generation, Arc::downgrade(&state.indexing.session))
        };
        // An encrypted vault's snapshot is sealed with its local key (ADR-0012).
        let key = vault.local_key();
        let snapshot = workspace::index_snapshot_path(vault.root(), key.is_some());
        let (sender, receiver) = async_channel::bounded(1);
        let spawned = std::thread::Builder::new().name("vault-index".into()).spawn(move || {
            let started = std::time::Instant::now();
            let previous = previous.unwrap_or_else(|| match snapshot.as_deref().map(|path| VaultIndex::load_snapshot(path, key.as_ref())) {
                Some(Ok(Some(index))) => index,
                Some(Err(err)) => {
                    eprintln!("vibemata: {err}");
                    VaultIndex::default()
                }
                Some(Ok(None)) | None => VaultIndex::default(),
            });
            let active = || session.strong_count() != 0;
            let Some(result) = VaultIndex::build_while(&vault, previous, active).transpose() else { return };
            if !active() {
                return;
            }
            profile::note(|| {
                let notes = result.as_ref().map_or(0, VaultIndex::note_count);
                format!("index {notes} notes: {:.1} ms", started.elapsed().as_secs_f64() * 1000.0)
            });
            if let (Ok(index), Some(snapshot)) = (&result, &snapshot)
                && let Err(err) = index.save_snapshot(snapshot, key.as_ref())
            {
                eprintln!("vibemata: {err}");
            }
            let _ = sender.send_blocking(result);
        });
        if let Err(err) = spawned {
            self.state.borrow_mut().indexing.running = false;
            self.toast(&format!("Could not start indexing: {err}"));
            return;
        }
        let ui = Rc::clone(self);
        glib::spawn_future_local(async move {
            if let Ok(result) = receiver.recv().await {
                ui.index_built(generation, result);
            }
        });
    }

    fn index_built(self: &Rc<Self>, generation: u32, result: Result<VaultIndex, vibemata_core::vault::VaultError>) {
        let (pending, error) = {
            let mut state = self.state.borrow_mut();
            if state.indexing.generation != generation {
                return; // Built for a vault that is no longer open.
            }
            state.indexing.running = false;
            let error = match result {
                Ok(index) => {
                    state.index = Some(index);
                    None
                }
                Err(err) => Some(err),
            };
            let pending = VaultChanges {
                paths: std::mem::take(&mut state.indexing.pending_paths),
                rescan: std::mem::take(&mut state.indexing.pending_rescan),
            };
            (pending, error)
        };
        if let Some(err) = error {
            self.toast(&format!("Could not index the vault: {err}"));
        }
        if pending.rescan || !pending.paths.is_empty() {
            self.index_changes(&pending);
        }
    }
}
