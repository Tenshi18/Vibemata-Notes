//! The storage backend of encrypted vaults (ADR-0012).
//!
//! Every note, attachment and folder is an object in `objects/`, with a random file
//! name; its name and parent folder are encrypted inside it. The backend reads every
//! object's header, rebuilds the folder tree in memory, and serves the same paths
//! ([`NotePath`], [`FolderPath`]) as an ordinary vault, so callers never see objects.
//!
//! Devices sync objects independently, so the tree can be inconsistent. Nothing is
//! hidden or lost because of it, and nothing is changed on disk to repair it:
//! - **Conflict copies** that Syncthing makes of an object are shown next to the
//!   note under the name a plaintext vault would give them
//!   (`<stem>.sync-conflict-<date>-<time>-<device>.md`).
//! - **Duplicates**: when two entries in a folder have the same name, the original
//!   with the smallest ID keeps it; the others are shown as `<stem> (duplicate).md`,
//!   `<stem> (duplicate 2).md`, ….
//! - **Orphans**, whose folder no longer exists, are shown in a virtual folder
//!   `Recovered` at the top of the vault until they are moved out.
//! - **Cycles** between folders are broken at the folder with the smallest ID, which
//!   is shown in `Recovered`.
//! - **Objects that do not decrypt** are left untouched and reported.
//!
//! These are listed by [`VaultIssue`].
//!
//! The decrypted headers can be kept in a snapshot in the device's cache, sealed
//! with the vault's local key, so that unlocking reads only objects that changed
//! since (ADR-0012, "Inside the core").

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::ffi::OsStr;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::crypto::{
    CryptoError, ENCRYPTION_FORMAT, HEADER_LEN, NewKeys, LocalKey, MasterKey, Metadata, ObjectFileName,
    ObjectHeader, ObjectId, ObjectKind, VaultKeys, seal_object,
};

use super::{
    FileStamp, FolderPath, KEYS_FILE, Note, NotePath, NoteVersion, VAULT_FILE, VaultError, VaultFile, VaultTree,
    atomic_write, has_note_extension, io_error, is_hidden,
};

pub(crate) const OBJECTS: &str = "objects";
/// The name of the virtual folder for orphans; a number is added if it is taken.
const RECOVERED: &str = "Recovered";

/// A problem found while building an encrypted vault's tree (ADR-0012,
/// "Conflicts and damaged trees"). Paths are vault-relative, as shown to the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VaultIssue {
    /// Another entry in the same folder has the name `name`; this one is shown at `path`.
    Duplicate { path: PathBuf, name: String },
    /// The folder this entry was in no longer exists; it is shown in `Recovered`.
    Orphan { path: PathBuf },
    /// This folder and others were inside each other, after moves on two devices;
    /// it is shown in `Recovered`.
    Cycle { path: PathBuf },
    /// An object that does not decrypt or is not valid; it is left untouched.
    Damaged { object: PathBuf, reason: String },
    /// An object that is not shown, such as a conflict copy of a folder.
    Ignored { object: PathBuf, reason: String },
}

/// How an object file is recognized as unchanged without reading it. A rename keeps
/// an object's size, and two writes can share a modification time, so the inode is
/// compared too: atomic writes (this app's and Syncthing's) always make a new one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ObjectStamp {
    file: FileStamp,
    inode: u64,
}

impl ObjectStamp {
    fn of(meta: &fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self { file: FileStamp::of(meta), inode: meta.ino() }
    }
}

/// One object file whose header decrypted.
#[derive(Debug, Clone)]
struct Entry {
    /// Vault-relative path of the object file.
    file: PathBuf,
    id: ObjectId,
    /// Syncthing's `.sync-conflict-…` marker, for a conflict copy.
    conflict: Option<String>,
    metadata: Metadata,
    stamp: ObjectStamp,
}

/// One object file whose header did not decrypt.
#[derive(Debug, Clone)]
struct Damaged {
    file: PathBuf,
    stamp: ObjectStamp,
    reason: String,
}

/// What a shown path refers to.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Node {
    Folder(ObjectId),
    /// The key of the object in [`State::entries`]: its file name.
    File(String),
    /// The virtual folder of orphans.
    Recovered,
}

/// Where an entry is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Parent {
    Root,
    Folder(ObjectId),
    Recovered,
}

/// The tree as shown: every visible path and what it refers to.
#[derive(Debug, Default)]
struct View {
    by_path: BTreeMap<PathBuf, Node>,
    issues: Vec<VaultIssue>,
}

impl View {
    fn file(&self, path: &Path) -> Option<&str> {
        match self.by_path.get(path) {
            Some(Node::File(name)) => Some(name),
            _ => None,
        }
    }
}

#[derive(Debug, Default)]
struct State {
    /// Keyed by object file name; conflict copies have their own.
    entries: BTreeMap<String, Entry>,
    damaged: BTreeMap<String, Damaged>,
    view: View,
    /// Counts changes to `entries`, to save the tree snapshot only when needed.
    changes: u64,
    /// The value of `changes` when the snapshot was last saved or loaded.
    saved_changes: Option<u64>,
}

/// A note's object, read and with its header decrypted.
struct Located {
    key: String,
    entry: Entry,
    /// Absolute path of the object file.
    file: PathBuf,
    bytes: Vec<u8>,
    header: ObjectHeader,
}

impl Located {
    fn content(&self) -> Result<Vec<u8>, VaultError> {
        self.header.open_content(&self.bytes).map_err(|source| crypto_error(&self.file, source))
    }
}

pub(crate) struct EncryptedStore {
    root: PathBuf,
    keys: VaultKeys,
    /// Where the tree snapshot is kept, if anywhere.
    tree_cache: Option<PathBuf>,
    state: Mutex<State>,
}

impl Drop for EncryptedStore {
    /// Locking the vault or closing the app keeps the snapshot current.
    fn drop(&mut self) {
        let state = self.state.get_mut().unwrap_or_else(PoisonError::into_inner);
        save_tree_snapshot(state, self.tree_cache.as_deref(), &self.keys.local_key());
    }
}

/// Bumped whenever the snapshot's content changes shape; older snapshots are ignored.
const TREE_SNAPSHOT_VERSION: u32 = 1;
const TREE_SNAPSHOT_PURPOSE: &str = "tree";
/// Objects modified this close to when the snapshot was written may have changed
/// again within the same timestamp; their headers are read again (as the index does).
const RACY_WINDOW_NS: i128 = 2_000_000_000;

#[derive(Serialize, Deserialize)]
struct TreeSnapshot {
    version: u32,
    written_ns: i128,
    entries: Vec<CachedEntry>,
}

/// An [`Entry`]; the ID, conflict marker and object path follow from `key`.
#[derive(Serialize, Deserialize)]
struct CachedEntry {
    key: String,
    kind: u8,
    parent: [u8; 16],
    name: String,
    size: u64,
    modified_ns: i128,
    inode: u64,
}

fn now_ns() -> i128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| i128::try_from(since.as_nanos()).unwrap_or(i128::MAX))
}

/// Saves the tree snapshot if the entries changed since it was last saved. A
/// snapshot is only a cache: failures are ignored, and the next unlock reads
/// every header again.
fn save_tree_snapshot(state: &mut State, path: Option<&Path>, key: &LocalKey) {
    let Some(path) = path else { return };
    if state.saved_changes == Some(state.changes) {
        return;
    }
    let snapshot = TreeSnapshot {
        version: TREE_SNAPSHOT_VERSION,
        written_ns: now_ns(),
        entries: state
            .entries
            .iter()
            .map(|(key, e)| CachedEntry {
                key: key.clone(),
                kind: e.metadata.kind.to_byte(),
                parent: *e.metadata.parent.as_bytes(),
                name: e.metadata.name.clone(),
                size: e.stamp.file.size,
                modified_ns: e.stamp.file.modified_ns,
                inode: e.stamp.inode,
            })
            .collect(),
    };
    let saved = postcard::to_allocvec(&snapshot)
        .ok()
        .and_then(|bytes| key.seal(TREE_SNAPSHOT_PURPOSE, &bytes).ok())
        .is_some_and(|sealed| crate::state::write_private_atomically(path, &sealed).is_ok());
    if saved {
        state.saved_changes = Some(state.changes);
    }
}

/// The entries of a tree snapshot, if `path` holds a usable one. Entries whose
/// object was modified around the time of writing are left out, so they are read.
fn load_tree_snapshot(path: &Path, key: &LocalKey) -> Option<BTreeMap<String, Entry>> {
    let sealed = fs::read(path).ok()?;
    let bytes = key.open(TREE_SNAPSHOT_PURPOSE, &sealed).ok()?;
    let snapshot: TreeSnapshot = postcard::from_bytes(&bytes).ok()?;
    if snapshot.version != TREE_SNAPSHOT_VERSION {
        return None;
    }
    let mut entries = BTreeMap::new();
    for cached in snapshot.entries {
        if cached.modified_ns >= snapshot.written_ns - RACY_WINDOW_NS {
            continue;
        }
        let parsed = ObjectFileName::parse(&cached.key)?;
        let id = parsed.id();
        let conflict = match parsed {
            ObjectFileName::ConflictCopy(_) => Some(cached.key[26..cached.key.len() - 4].to_string()),
            ObjectFileName::Object(_) => None,
        };
        let metadata = Metadata {
            kind: ObjectKind::from_byte(cached.kind)?,
            parent: ObjectId::from_bytes(cached.parent),
            name: cached.name,
        };
        let stamp = ObjectStamp {
            file: FileStamp { size: cached.size, modified_ns: cached.modified_ns },
            inode: cached.inode,
        };
        let file = Path::new(OBJECTS).join(&id.to_string()[..2]).join(&cached.key);
        entries.insert(cached.key, Entry { file, id, conflict, metadata, stamp });
    }
    Some(entries)
}

impl fmt::Debug for EncryptedStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EncryptedStore").field("root", &self.root).finish_non_exhaustive()
    }
}

fn crypto_error(path: &Path, source: CryptoError) -> VaultError {
    VaultError::Crypto { path: path.to_path_buf(), source }
}

fn recovered_error() -> VaultError {
    VaultError::InvalidName(format!("“{RECOVERED}” is not a real folder. Move items out of it instead."))
}

fn stamp_of(path: &Path) -> Result<ObjectStamp, VaultError> {
    fs::symlink_metadata(path).map(|meta| ObjectStamp::of(&meta)).map_err(|e| io_error(path, e))
}

/// The last component of a validated path, which encrypted names store as UTF-8.
fn last_name(path: &Path) -> Result<&str, VaultError> {
    path.file_name().and_then(OsStr::to_str).ok_or_else(|| VaultError::InvalidPath(path.to_path_buf()))
}

/// `name` with `insert` before its extension: `a.md` → `a<insert>.md`.
fn insert_before_extension(name: &str, insert: &str) -> String {
    match name.rfind('.') {
        Some(dot) if dot > 0 => format!("{}{insert}{}", &name[..dot], &name[dot..]),
        _ => format!("{name}{insert}"),
    }
}

fn duplicate_name(name: &str, n: u32) -> String {
    let label = if n == 1 { " (duplicate)".to_string() } else { format!(" (duplicate {n})") };
    insert_before_extension(name, &label)
}

/// Reads and decrypts the first [`HEADER_LEN`] bytes of an object file.
fn read_header(path: &Path, id: ObjectId, keys: &VaultKeys) -> Result<Metadata, String> {
    let mut head = vec![0u8; HEADER_LEN];
    File::open(path).and_then(|mut file| file.read_exact(&mut head)).map_err(|e| match e.kind() {
        io::ErrorKind::UnexpectedEof => "the file is shorter than an object header".to_string(),
        _ => e.to_string(),
    })?;
    ObjectHeader::open(keys, id, &head).map(|header| header.metadata().clone()).map_err(|e| e.to_string())
}

impl State {
    /// Brings the entries up to date with `objects/`, reading the header of every
    /// object file whose size or modification time changed, then rebuilds the view.
    fn refresh(&mut self, root: &Path, keys: &VaultKeys) -> Result<(), VaultError> {
        let objects = root.join(OBJECTS);
        let subfolders = match fs::symlink_metadata(&objects) {
            Ok(meta) if meta.file_type().is_symlink() => return Err(VaultError::Symlink(objects)),
            Ok(meta) if meta.is_dir() => fs::read_dir(&objects).map_err(|e| io_error(&objects, e))?,
            Ok(_) => return Err(VaultError::InvalidPath(objects)),
            // Syncthing has not created it yet: no objects.
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if !self.entries.is_empty() {
                    self.changes += 1;
                }
                self.entries.clear();
                self.damaged.clear();
                self.rebuild();
                return Ok(());
            }
            Err(e) => return Err(io_error(&objects, e)),
        };
        let mut seen = HashSet::new();
        for subfolder in subfolders {
            let subfolder = subfolder.map_err(|e| io_error(&objects, e))?;
            let Some(prefix) = subfolder.file_name().to_str().map(str::to_owned) else { continue };
            // `file_type` does not follow symbolic links.
            if prefix.len() != 2 || is_hidden(OsStr::new(&prefix)) || !subfolder.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let dir = subfolder.path();
            let files = match fs::read_dir(&dir) {
                Ok(files) => files,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(io_error(&dir, e)),
            };
            for file in files {
                let file = file.map_err(|e| io_error(&dir, e))?;
                // Temporary files of interrupted writes and anything else are skipped.
                let Some(name) = file.file_name().to_str().map(str::to_owned) else { continue };
                let Some(parsed) = ObjectFileName::parse(&name) else { continue };
                let meta = match file.metadata() {
                    Ok(meta) => meta,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                    Err(e) => return Err(io_error(&file.path(), e)),
                };
                if !meta.is_file() {
                    continue;
                }
                let relative = Path::new(OBJECTS).join(&prefix).join(&name);
                self.load(root, keys, &name, relative, parsed, ObjectStamp::of(&meta), &prefix);
                seen.insert(name);
            }
        }
        let count = self.entries.len();
        self.entries.retain(|name, _| seen.contains(name));
        if self.entries.len() != count {
            self.changes += 1;
        }
        self.damaged.retain(|name, _| seen.contains(name));
        self.rebuild();
        Ok(())
    }

    /// Reads one object file's header unless its stamp is unchanged.
    #[allow(clippy::too_many_arguments)]
    fn load(
        &mut self,
        root: &Path,
        keys: &VaultKeys,
        name: &str,
        relative: PathBuf,
        parsed: ObjectFileName,
        stamp: ObjectStamp,
        prefix: &str,
    ) {
        if self.entries.get(name).is_some_and(|entry| entry.stamp == stamp)
            || self.damaged.get(name).is_some_and(|damaged| damaged.stamp == stamp)
        {
            return;
        }
        let id = parsed.id();
        let result = if !id.to_string().starts_with(prefix) {
            Err("the object is in the wrong folder".to_string())
        } else {
            read_header(&root.join(&relative), id, keys)
        };
        match result {
            Ok(metadata) => {
                let conflict = match parsed {
                    // The marker sits between the 26-character ID and `.vmo`.
                    ObjectFileName::ConflictCopy(_) => Some(name[26..name.len() - 4].to_string()),
                    ObjectFileName::Object(_) => None,
                };
                self.damaged.remove(name);
                self.entries.insert(name.to_string(), Entry { file: relative, id, conflict, metadata, stamp });
                self.changes += 1;
            }
            Err(reason) => {
                if self.entries.remove(name).is_some() {
                    self.changes += 1;
                }
                self.damaged.insert(name.to_string(), Damaged { file: relative, stamp, reason });
            }
        }
    }

    /// Records an object this process wrote. The view is rebuilt only if the object
    /// is new or its name or folder changed.
    fn record(&mut self, key: String, entry: Entry) {
        let moved = self.entries.get(&key).is_none_or(|old| old.metadata != entry.metadata);
        self.damaged.remove(&key);
        self.entries.insert(key, entry);
        self.changes += 1;
        if moved {
            self.rebuild();
        }
    }

    fn forget(&mut self, key: &str) {
        self.entries.remove(key);
        self.changes += 1;
        self.rebuild();
    }

    fn rebuild(&mut self) {
        self.view = build_view(&self.entries, &self.damaged);
    }

    /// Every shown path with what it refers to and, for files, its stamp.
    fn snapshot(&self) -> BTreeMap<PathBuf, (Node, Option<ObjectStamp>)> {
        self.view
            .by_path
            .iter()
            .map(|(path, node)| {
                let stamp = match node {
                    Node::File(key) => self.entries.get(key).map(|entry| entry.stamp),
                    _ => None,
                };
                (path.clone(), (node.clone(), stamp))
            })
            .collect()
    }
}

/// One entry to be shown in a folder, before its name is final.
struct Child {
    name: String,
    node: Node,
    is_copy: bool,
    id: ObjectId,
    key: String,
    orphan: bool,
    cycle: bool,
}

/// Builds the shown tree from the decrypted headers. Deterministic: every device
/// with the same objects shows the same paths.
fn build_view(entries: &BTreeMap<String, Entry>, damaged: &BTreeMap<String, Damaged>) -> View {
    let mut issues: Vec<VaultIssue> = damaged
        .values()
        .map(|d| VaultIssue::Damaged { object: d.file.clone(), reason: d.reason.clone() })
        .collect();

    let folders: HashMap<ObjectId, &Entry> = entries
        .values()
        .filter(|e| e.conflict.is_none() && e.metadata.kind == ObjectKind::Folder)
        .map(|e| (e.id, e))
        .collect();
    let resolve = |parent: ObjectId| {
        if parent.is_root() {
            Parent::Root
        } else if folders.contains_key(&parent) {
            Parent::Folder(parent)
        } else {
            Parent::Recovered
        }
    };

    // Each folder's parent, with cycles broken at their smallest ID.
    let mut folder_parent: BTreeMap<ObjectId, Parent> =
        folders.values().map(|e| (e.id, resolve(e.metadata.parent))).collect();
    let mut cycle_breaks = BTreeSet::new();
    let mut done = HashSet::new();
    let ids: Vec<ObjectId> = folder_parent.keys().copied().collect();
    for start in ids {
        let mut chain = Vec::new();
        let mut current = start;
        loop {
            if done.contains(&current) {
                break;
            }
            if let Some(at) = chain.iter().position(|&id| id == current) {
                let smallest = *chain[at..].iter().min().expect("a cycle has members");
                folder_parent.insert(smallest, Parent::Recovered);
                cycle_breaks.insert(smallest);
                break;
            }
            chain.push(current);
            match folder_parent[&current] {
                Parent::Folder(parent) => current = parent,
                Parent::Root | Parent::Recovered => break,
            }
        }
        done.extend(chain);
    }

    let mut children: BTreeMap<Parent, Vec<Child>> = BTreeMap::new();
    for (key, e) in entries {
        let (parent, name, node) = match (e.metadata.kind, &e.conflict) {
            (ObjectKind::Folder, None) => (folder_parent[&e.id], e.metadata.name.clone(), Node::Folder(e.id)),
            (ObjectKind::Folder | ObjectKind::Settings, Some(_)) => {
                let reason = "a Syncthing conflict copy of a folder or of the vault settings".to_string();
                issues.push(VaultIssue::Ignored { object: e.file.clone(), reason });
                continue;
            }
            (ObjectKind::Settings, None) => continue,
            (ObjectKind::Note | ObjectKind::Attachment, conflict) => {
                let name = match conflict {
                    Some(marker) => insert_before_extension(&e.metadata.name, marker),
                    None => e.metadata.name.clone(),
                };
                (resolve(e.metadata.parent), name, Node::File(key.clone()))
            }
        };
        let cycle = matches!(node, Node::Folder(id) if cycle_breaks.contains(&id));
        children.entry(parent).or_default().push(Child {
            name,
            node,
            is_copy: e.conflict.is_some(),
            id: e.id,
            key: key.clone(),
            orphan: parent == Parent::Recovered && !cycle,
            cycle,
        });
    }

    let mut by_path = BTreeMap::new();
    let mut queue = VecDeque::from([(Parent::Root, PathBuf::new())]);
    let recovered_name = children.get(&Parent::Recovered).filter(|list| !list.is_empty()).map(|_| {
        let taken: HashSet<&str> =
            children.get(&Parent::Root).into_iter().flatten().map(|child| child.name.as_str()).collect();
        (1..)
            .map(|n| if n == 1 { RECOVERED.to_string() } else { format!("{RECOVERED} {n}") })
            .find(|name| !taken.contains(name.as_str()))
            .expect("a free name")
    });
    if let Some(name) = &recovered_name {
        by_path.insert(PathBuf::from(name), Node::Recovered);
        queue.push_back((Parent::Recovered, PathBuf::from(name)));
    }

    while let Some((parent, path)) = queue.pop_front() {
        let Some(mut list) = children.remove(&parent) else { continue };
        list.sort_by(|a, b| {
            (a.name.as_str(), a.is_copy, a.id, a.key.as_str()).cmp(&(b.name.as_str(), b.is_copy, b.id, b.key.as_str()))
        });
        let mut used: HashSet<String> = HashSet::new();
        if parent == Parent::Root
            && let Some(name) = &recovered_name
        {
            used.insert(name.clone());
        }
        // The first entry with each name keeps it; the others get a free name after.
        let mut names: Vec<Option<String>> =
            list.iter().map(|child| used.insert(child.name.clone()).then(|| child.name.clone())).collect();
        for (child, slot) in list.iter().zip(names.iter_mut()) {
            if slot.is_none() {
                let name = (1..).map(|n| duplicate_name(&child.name, n)).find(|n| !used.contains(n)).expect("a free name");
                used.insert(name.clone());
                *slot = Some(name);
            }
        }
        for (child, name) in list.into_iter().zip(names) {
            let name = name.expect("every child has a name");
            // Hidden entries are not shown, as in ordinary vaults.
            if is_hidden(OsStr::new(&child.name)) {
                continue;
            }
            let child_path = path.join(&name);
            if name != child.name {
                issues.push(VaultIssue::Duplicate { path: child_path.clone(), name: child.name.clone() });
            }
            if child.orphan {
                issues.push(VaultIssue::Orphan { path: child_path.clone() });
            }
            if child.cycle {
                issues.push(VaultIssue::Cycle { path: child_path.clone() });
            }
            if let Node::Folder(id) = child.node {
                queue.push_back((Parent::Folder(id), child_path.clone()));
            }
            by_path.insert(child_path, child.node);
        }
    }
    View { by_path, issues }
}

impl EncryptedStore {
    /// Opens the vault, starting from the tree snapshot at `tree_cache` if it holds
    /// a usable one, and keeps the snapshot there current.
    pub(crate) fn unlock(root: &Path, master_key: &MasterKey, tree_cache: Option<&Path>) -> Result<Self, VaultError> {
        let keys = master_key.vault_keys();
        let mut state = State::default();
        if let Some(entries) = tree_cache.and_then(|path| load_tree_snapshot(path, &keys.local_key())) {
            state.entries = entries;
            state.saved_changes = Some(state.changes);
        }
        let store = Self { root: root.to_path_buf(), keys, tree_cache: tree_cache.map(Path::to_path_buf), state: Mutex::new(state) };
        // Releases the lock before the store is handed out.
        drop(store.refresh_and_save()?);
        Ok(store)
    }

    /// Brings the tree up to date with the disk and saves the snapshot if it changed.
    fn refresh_and_save(&self) -> Result<MutexGuard<'_, State>, VaultError> {
        let mut state = self.lock();
        state.refresh(&self.root, &self.keys)?;
        save_tree_snapshot(&mut state, self.tree_cache.as_deref(), &self.keys.local_key());
        Ok(state)
    }

    pub(crate) fn matches(&self, master: &MasterKey) -> bool {
        self.keys.wrap_key() == master.vault_keys().wrap_key()
    }

    pub(crate) fn local_key(&self) -> LocalKey {
        self.keys.local_key()
    }

    pub(crate) fn check_destination(root: &Path) -> Result<(), VaultError> {
        for entry in fs::read_dir(root).map_err(|e| io_error(root, e))? {
            let entry = entry.map_err(|e| io_error(root, e))?;
            let name = entry.file_name();
            if !is_hidden(&name) || name == ".vibemata" {
                return Err(VaultError::NotEmpty(root.to_path_buf()));
            }
        }
        Ok(())
    }

    pub(crate) fn create(root: &Path, new: &NewKeys) -> Result<Self, VaultError> {
        Self::check_destination(root)?;
        let keys_path = root.join(KEYS_FILE);
        for dir in [root.join(".vibemata"), root.join(OBJECTS)] {
            fs::create_dir(&dir).map_err(|e| io_error(&dir, e))?;
        }
        atomic_write(&keys_path, new.key_file.to_toml().as_bytes(), None)?;
        // Written last: only a complete vault is marked as encrypted.
        let settings_text = format!("format_version = 1\nencryption = \"{ENCRYPTION_FORMAT}\"\n");
        atomic_write(&root.join(VAULT_FILE), settings_text.as_bytes(), None)?;
        Self::unlock(root, &new.master_key, None)
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn not_found(&self, path: &Path) -> VaultError {
        io_error(&self.root.join(path), io::ErrorKind::NotFound.into())
    }

    pub(crate) fn issues(&self) -> Vec<VaultIssue> {
        self.lock().view.issues.clone()
    }

    /// Re-reads changed objects and returns the shown paths that were added,
    /// removed or changed, for the watcher (ADR-0006).
    pub(crate) fn refresh_changes(&self) -> Result<BTreeSet<PathBuf>, VaultError> {
        let before = self.lock().snapshot();
        let after = self.refresh_and_save()?.snapshot();
        let mut changed: BTreeSet<PathBuf> =
            before.iter().filter(|(path, value)| after.get(*path) != Some(*value)).map(|(path, _)| path.clone()).collect();
        changed.extend(after.keys().filter(|path| !before.contains_key(*path)).cloned());
        Ok(changed)
    }

    /// Detect concurrent edits even if the visible path and file size stay the same.
    pub(super) fn export_revision(&self) -> Result<u64, VaultError> {
        let state = self.refresh_and_save()?;
        if state.view.issues.iter().any(|issue| matches!(issue, VaultIssue::Damaged { .. })) {
            return Err(VaultError::Export("The vault contains damaged objects. A complete export is unavailable.".into()));
        }
        Ok(state.changes)
    }

    pub(crate) fn scan(&self) -> Result<VaultTree, VaultError> {
        let state = self.refresh_and_save()?;
        let mut tree = VaultTree::default();
        for (path, node) in &state.view.by_path {
            match node {
                Node::Folder(_) | Node::Recovered => tree.folders.push(FolderPath(path.clone())),
                Node::File(_) if has_note_extension(path) => tree.notes.push(NotePath(path.clone())),
                Node::File(_) => {}
            }
        }
        Ok(tree)
    }

    /// The files at or below `under`, from the tree as last refreshed (by
    /// [`EncryptedStore::scan`] or the watcher). Stamps are those of the object files.
    pub(crate) fn list_files(&self, under: &FolderPath) -> Vec<VaultFile> {
        let state = self.lock();
        state
            .view
            .by_path
            .iter()
            .filter(|(path, _)| path.starts_with(under.as_path()))
            .filter_map(|(path, node)| match node {
                Node::File(key) => state.entries.get(key).map(|e| VaultFile { path: path.clone(), stamp: e.stamp.file }),
                _ => None,
            })
            .collect()
    }

    /// Reads the object shown at `path` and decrypts its header. If the object
    /// changed since the tree was built (renamed or moved on another device), the
    /// tree is updated first; `None` if no file is shown at `path` any more.
    fn locate(&self, state: &mut State, path: &Path) -> Result<Option<Located>, VaultError> {
        for _ in 0..2 {
            let Some(key) = state.view.file(path).map(str::to_owned) else { return Ok(None) };
            let entry = state.entries[&key].clone();
            let file = self.root.join(&entry.file);
            let bytes = match fs::read(&file) {
                Ok(bytes) => bytes,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    state.forget(&key);
                    continue;
                }
                Err(e) => return Err(io_error(&file, e)),
            };
            let header = ObjectHeader::open(&self.keys, entry.id, &bytes).map_err(|e| crypto_error(&file, e))?;
            if header.metadata() == &entry.metadata {
                return Ok(Some(Located { key, entry, file, bytes, header }));
            }
            let stamp = stamp_of(&file)?;
            state.record(key, Entry { metadata: header.metadata().clone(), stamp, ..entry });
        }
        Ok(None)
    }

    pub(crate) fn read_note(&self, note: &NotePath) -> Result<Note, VaultError> {
        let mut state = self.lock();
        let located = self.locate(&mut state, note.as_path())?.ok_or_else(|| self.not_found(note.as_path()))?;
        let content = located.content()?;
        let version = NoteVersion::of(&content);
        let text = String::from_utf8(content).map_err(|_| VaultError::NotUtf8(self.root.join(note.as_path())))?;
        Ok(Note { text, version })
    }

    /// The decrypted content of any file shown at `path`: a note or an attachment.
    pub(crate) fn read_file(&self, path: &Path) -> Result<Vec<u8>, VaultError> {
        let mut state = self.lock();
        self.locate(&mut state, path)?.ok_or_else(|| self.not_found(path))?.content()
    }

    pub(crate) fn write_note(
        &self,
        note: &NotePath,
        text: &str,
        expected: Option<NoteVersion>,
    ) -> Result<NoteVersion, VaultError> {
        let mut state = self.lock();
        let located = self.locate(&mut state, note.as_path())?;
        let current = match &located {
            Some(located) => Some(NoteVersion::of(&located.content()?)),
            None => None,
        };
        if current != expected {
            return Err(VaultError::Conflict(self.root.join(note.as_path())));
        }
        match located {
            Some(located) => {
                let object = seal_object(&self.keys, located.entry.id, &located.entry.metadata, text.as_bytes())
                    .map_err(|e| crypto_error(&located.file, e))?;
                atomic_write(&located.file, &object, None)?;
                let stamp = stamp_of(&located.file)?;
                state.record(located.key, Entry { stamp, ..located.entry });
            }
            None => {
                // A folder may be shown at this path.
                if state.view.by_path.contains_key(note.as_path()) {
                    return Err(VaultError::Conflict(self.root.join(note.as_path())));
                }
                let parent = self.ensure_folder(&mut state, &note.folder())?;
                self.create_object(&mut state, ObjectKind::Note, parent, last_name(note.as_path())?, text.as_bytes())?;
            }
        }
        Ok(NoteVersion::of(text.as_bytes()))
    }

    pub(super) fn import_image(
        &self,
        note: &NotePath,
        text: &str,
        attachment: Option<(PathBuf, &[u8])>,
    ) -> Result<(), VaultError> {
        let mut state = self.refresh_and_save()?;
        let parent = self.existing_folder(&state, &note.folder())?;
        let name = last_name(note.as_path())?;
        for path in std::iter::once(note.as_path()).chain(attachment.iter().map(|(path, _)| path.as_path())) {
            if state.view.by_path.contains_key(path) {
                return Err(VaultError::Conflict(self.root.join(path)));
            }
        }
        let source = if let Some((path, bytes)) = attachment {
            Some(self.create_object(&mut state, ObjectKind::Attachment, parent, last_name(&path)?, bytes)?)
        } else {
            None
        };
        if let Err(err) = self.create_object(&mut state, ObjectKind::Note, parent, name, text.as_bytes()) {
            if let Some(id) = source {
                let key = id.file_name();
                let file = self.root.join(id.relative_path());
                if stamp_of(&file)? == state.entries[&key].stamp {
                    fs::remove_file(&file).map_err(|e| io_error(&file, e))?;
                    state.forget(&key);
                }
            }
            return Err(err);
        }
        Ok(())
    }

    /// Writes a new object with a new random ID.
    fn create_object(
        &self,
        state: &mut State,
        kind: ObjectKind,
        parent: ObjectId,
        name: &str,
        content: &[u8],
    ) -> Result<ObjectId, VaultError> {
        let id = ObjectId::random().map_err(|e| crypto_error(&self.root, e))?;
        let relative = id.relative_path();
        let file = self.root.join(&relative);
        let metadata = Metadata { kind, parent, name: name.to_string() };
        let object = seal_object(&self.keys, id, &metadata, content).map_err(|e| crypto_error(&file, e))?;
        let dir = file.parent().expect("object paths have a folder");
        fs::create_dir_all(dir).map_err(|e| io_error(dir, e))?;
        atomic_write(&file, &object, None)?;
        let stamp = stamp_of(&file)?;
        state.record(id.file_name(), Entry { file: relative, id, conflict: None, metadata, stamp });
        Ok(id)
    }

    /// The ID of the folder shown at `folder`, creating it and its parents as needed.
    fn ensure_folder(&self, state: &mut State, folder: &FolderPath) -> Result<ObjectId, VaultError> {
        if folder.is_root() {
            return Ok(ObjectId::ROOT);
        }
        match state.view.by_path.get(folder.as_path()) {
            Some(Node::Folder(id)) => Ok(*id),
            Some(Node::Recovered) => Err(recovered_error()),
            Some(Node::File(_)) => Err(VaultError::Conflict(self.root.join(folder.as_path()))),
            None => {
                let parent = self.ensure_folder(state, &folder.parent().unwrap_or_default())?;
                self.create_object(state, ObjectKind::Folder, parent, last_name(folder.as_path())?, b"")
            }
        }
    }

    /// The ID of the folder shown at `folder`, which must exist.
    fn existing_folder(&self, state: &State, folder: &FolderPath) -> Result<ObjectId, VaultError> {
        if folder.is_root() {
            return Ok(ObjectId::ROOT);
        }
        match state.view.by_path.get(folder.as_path()) {
            Some(Node::Folder(id)) => Ok(*id),
            Some(Node::Recovered) => Err(recovered_error()),
            Some(Node::File(_)) => Err(VaultError::InvalidPath(self.root.join(folder.as_path()))),
            None => Err(self.not_found(folder.as_path())),
        }
    }

    pub(crate) fn rename_note(&self, from: &NotePath, to: &NotePath) -> Result<(), VaultError> {
        let mut state = self.lock();
        let located = self.locate(&mut state, from.as_path())?.ok_or_else(|| self.not_found(from.as_path()))?;
        if state.view.by_path.contains_key(to.as_path()) {
            return Err(VaultError::Conflict(self.root.join(to.as_path())));
        }
        let parent = self.ensure_folder(&mut state, &to.folder())?;
        let name = last_name(to.as_path())?;
        if located.entry.conflict.is_some() {
            // A conflict copy's file name carries Syncthing's marker, which would stay
            // in its shown name. Renaming it makes it an ordinary note, in a new object.
            let content = located.content()?;
            self.create_object(&mut state, located.entry.metadata.kind, parent, name, &content)?;
            fs::remove_file(&located.file).map_err(|e| io_error(&located.file, e))?;
            state.forget(&located.key);
            return Ok(());
        }
        // Only the header changes; the content's bytes stay as they are.
        let mut object = located.header.reseal(&self.keys, parent, name).map_err(|e| crypto_error(&located.file, e))?;
        object.extend_from_slice(&located.bytes[HEADER_LEN..]);
        atomic_write(&located.file, &object, None)?;
        let metadata = Metadata { kind: located.entry.metadata.kind, parent, name: name.to_string() };
        let stamp = stamp_of(&located.file)?;
        state.record(located.key, Entry { metadata, stamp, ..located.entry });
        Ok(())
    }

    pub(crate) fn trash_note(
        &self,
        note: &NotePath,
        trash: impl FnOnce(&Path) -> io::Result<()>,
    ) -> Result<(), VaultError> {
        let mut state = self.lock();
        let key = state.view.file(note.as_path()).ok_or_else(|| self.not_found(note.as_path()))?.to_owned();
        let file = self.root.join(&state.entries[&key].file);
        trash(&file).map_err(|e| io_error(&file, e))?;
        state.forget(&key);
        Ok(())
    }

    pub(crate) fn create_folder(&self, folder: &FolderPath) -> Result<(), VaultError> {
        if folder.is_root() {
            return Err(VaultError::InvalidPath(self.root.clone()));
        }
        let mut state = self.lock();
        if state.view.by_path.contains_key(folder.as_path()) {
            return Err(VaultError::Conflict(self.root.join(folder.as_path())));
        }
        let parent = self.existing_folder(&state, &folder.parent().unwrap_or_default())?;
        self.create_object(&mut state, ObjectKind::Folder, parent, last_name(folder.as_path())?, b"")?;
        Ok(())
    }

    /// The folder object shown at `folder`, which must be a real folder.
    fn folder_id(&self, state: &State, folder: &FolderPath) -> Result<ObjectId, VaultError> {
        if folder.is_root() {
            return Err(VaultError::InvalidPath(self.root.clone()));
        }
        self.existing_folder(state, folder)
    }

    pub(crate) fn rename_folder(&self, from: &FolderPath, to: &FolderPath) -> Result<(), VaultError> {
        if to.is_root() {
            return Err(VaultError::InvalidPath(self.root.clone()));
        }
        let mut state = self.lock();
        let id = self.folder_id(&state, from)?;
        if from.contains(to.as_path()) {
            return Err(VaultError::InvalidName("A folder cannot be moved into itself.".into()));
        }
        if state.view.by_path.contains_key(to.as_path()) {
            return Err(VaultError::Conflict(self.root.join(to.as_path())));
        }
        let parent = self.ensure_folder(&mut state, &to.parent().unwrap_or_default())?;
        let name = last_name(to.as_path())?;
        let key = id.file_name();
        let entry = state.entries[&key].clone();
        let file = self.root.join(&entry.file);
        let bytes = fs::read(&file).map_err(|e| io_error(&file, e))?;
        let header = ObjectHeader::open(&self.keys, id, &bytes).map_err(|e| crypto_error(&file, e))?;
        let mut object = header.reseal(&self.keys, parent, name).map_err(|e| crypto_error(&file, e))?;
        object.extend_from_slice(&bytes[HEADER_LEN..]);
        atomic_write(&file, &object, None)?;
        let metadata = Metadata { kind: ObjectKind::Folder, parent, name: name.to_string() };
        let stamp = stamp_of(&file)?;
        state.record(key, Entry { metadata, stamp, ..entry });
        Ok(())
    }

    /// Trashes the folder's object and every object below it, found by parent IDs,
    /// so hidden entries and conflict copies go too. Files go first and the folder
    /// last: if this stops part way, what is left still shows in its folder.
    pub(crate) fn trash_folder(
        &self,
        folder: &FolderPath,
        mut trash: impl FnMut(&Path) -> io::Result<()>,
    ) -> Result<(), VaultError> {
        let mut state = self.lock();
        let id = self.folder_id(&state, folder)?;
        let mut children: HashMap<ObjectId, Vec<&str>> = HashMap::new();
        for (key, entry) in &state.entries {
            children.entry(entry.metadata.parent).or_default().push(key);
            if entry.id == id && entry.conflict.is_some() {
                children.entry(id).or_default().push(key);
            }
        }
        let mut folders = vec![id];
        let mut seen = HashSet::from([id]);
        let mut files = Vec::new();
        let mut at = 0;
        while let Some(&current) = folders.get(at) {
            at += 1;
            for &key in children.get(&current).into_iter().flatten() {
                let entry = &state.entries[key];
                if entry.metadata.kind == ObjectKind::Folder && entry.conflict.is_none() {
                    if seen.insert(entry.id) {
                        folders.push(entry.id);
                    }
                } else {
                    files.push(key.to_string());
                }
            }
        }
        let order: Vec<String> = files.into_iter().chain(folders.iter().rev().map(ObjectId::file_name)).collect();
        for key in order {
            let Some(entry) = state.entries.get(&key) else { continue };
            let file = self.root.join(&entry.file);
            if let Err(e) = trash(&file) {
                state.rebuild();
                return Err(io_error(&file, e));
            }
            state.entries.remove(&key);
        }
        state.rebuild();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::TempDir;
    use crate::vault::{DiskState, Vault};

    use crate::crypto::{Argon2Settings, KeyFile};

    /// Small Argon2id settings so that tests run quickly.
    const FAST: Argon2Settings = Argon2Settings { memory_kib: 64, iterations: 1, parallelism: 1 };
    const PASSPHRASE: &str = "a long test passphrase";

    fn note(path: &str) -> NotePath {
        NotePath::new(path).unwrap()
    }

    fn folder(path: &str) -> FolderPath {
        FolderPath::new(path).unwrap()
    }

    fn new_vault(dir: &TempDir) -> Vault {
        Vault::create_encrypted(dir.path(), PASSPHRASE, FAST).unwrap().0
    }

    fn reopen(dir: &TempDir) -> Vault {
        let key = Vault::key_file(dir.path()).unwrap().unlock_with_passphrase(PASSPHRASE).unwrap();
        Vault::unlock(dir.path(), &key).unwrap()
    }

    fn keys(dir: &TempDir) -> VaultKeys {
        Vault::key_file(dir.path()).unwrap().unlock_with_passphrase(PASSPHRASE).unwrap().vault_keys()
    }

    /// Writes an object directly, as another device would.
    fn put_object(dir: &TempDir, keys: &VaultKeys, id: ObjectId, metadata: Metadata, content: &[u8]) {
        let path = dir.path().join(id.relative_path());
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, seal_object(keys, id, &metadata, content).unwrap()).unwrap();
    }

    fn id(byte: u8) -> ObjectId {
        ObjectId::from_bytes([byte; 16])
    }

    fn paths(tree: &VaultTree) -> (Vec<String>, Vec<String>) {
        let show = |p: &Path| p.display().to_string();
        (
            tree.folders.iter().map(|f| show(f.as_path())).collect(),
            tree.notes.iter().map(|n| show(n.as_path())).collect(),
        )
    }

    /// Every file under the vault folder, concatenated.
    fn all_bytes(dir: &Path) -> Vec<u8> {
        let mut out = Vec::new();
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                out.extend(all_bytes(&path));
            } else {
                out.extend(fs::read(&path).unwrap());
                out.extend(path.to_string_lossy().as_bytes());
            }
        }
        out
    }

    #[test]
    fn changing_credentials_preserves_recovery_and_rejects_stale_or_unrelated_keys() {
        let dir = TempDir::new();
        let keys = KeyFile::create(PASSPHRASE, FAST).unwrap();
        let vault = Vault::create_with_keys(dir.path(), &keys).unwrap();
        let path = note("draft.md");
        vault.write_note(&path, "text", None).unwrap();
        let unrelated = KeyFile::create("another", FAST).unwrap();
        assert!(vault.change_passphrase(&keys.key_file, &unrelated.master_key, "bad", FAST).is_err());
        let restored = MasterKey::from_keyring(keys.master_key.for_keyring()).unwrap();
        vault.change_passphrase(&keys.key_file, &restored, "new", FAST).unwrap();
        assert!(matches!(
            vault.change_passphrase(&keys.key_file, &restored, "stale", FAST),
            Err(VaultError::Conflict(_))
        ));
        let updated = Vault::key_file(dir.path()).unwrap();
        assert_eq!(updated.keyring_id(), keys.key_file.keyring_id());
        assert!(updated.unlock_with_passphrase(PASSPHRASE).is_err());
        let master = updated.unlock_with_passphrase("new").unwrap();
        let recovered = updated.unlock_with_recovery_key(&keys.recovery_key).unwrap();
        assert_eq!(master.session_id(), recovered.session_id());
        let reopened = Vault::unlock(dir.path(), &recovered).unwrap();
        assert_eq!(reopened.read_note(&path).unwrap().text, "text");
    }

    #[test]
    fn internal_folders_cannot_be_opened_or_initialized_as_vaults() {
        let dir = TempDir::new();
        let keys = KeyFile::create(PASSPHRASE, FAST).unwrap();
        let vault = Vault::create_with_keys(dir.path(), &keys).unwrap();
        let objects = vault.root().join(OBJECTS);
        let shard = objects.join("ab");
        fs::create_dir(&shard).unwrap();
        for path in [&objects, &shard, &vault.root().join(".vibemata")] {
            assert!(matches!(Vault::open(path), Err(VaultError::VaultInternal(root)) if root == vault.root()));
            assert!(matches!(Vault::check_encrypted_destination(path), Err(VaultError::VaultInternal(_))));
            assert!(matches!(Vault::create_with_keys(path, &keys), Err(VaultError::VaultInternal(_))));
        }
        assert!(fs::read_dir(&shard).unwrap().next().is_none());

        let plain = TempDir::new();
        let ordinary = plain.path().join(OBJECTS);
        fs::create_dir(&ordinary).unwrap();
        assert!(!Vault::open(&ordinary).unwrap().is_encrypted());
        #[cfg(unix)]
        {
            let alias = plain.path().join("alias");
            std::os::unix::fs::symlink(&shard, &alias).unwrap();
            assert!(matches!(Vault::open(alias), Err(VaultError::VaultInternal(_))));
        }
    }

    #[test]
    fn opening_an_encrypted_vault_as_a_folder_is_refused() {
        let dir = TempDir::new();
        new_vault(&dir);
        assert!(matches!(Vault::open(dir.path()), Err(VaultError::Locked(_))));
        assert!(Vault::is_encrypted_folder(dir.path()).unwrap());

        let plain = TempDir::new();
        assert!(!Vault::open(plain.path()).unwrap().is_encrypted());
        assert!(matches!(Vault::create_encrypted(dir.path(), PASSPHRASE, FAST), Err(VaultError::NotEmpty(_))));
    }

    #[test]
    fn a_keys_file_without_settings_is_not_opened_as_plaintext() {
        let dir = TempDir::new();
        new_vault(&dir);
        fs::remove_file(dir.path().join(VAULT_FILE)).unwrap();
        assert!(matches!(Vault::open(dir.path()), Err(VaultError::Unsupported(..))));
    }

    #[test]
    fn notes_and_folders_survive_reopening_and_leave_no_plaintext() {
        let dir = TempDir::new();
        let vault = new_vault(&dir);
        vault.write_note(&note("Health/Biopsy results.md"), "Benign, thankfully.", None).unwrap();
        vault.create_folder(&folder("Empty")).unwrap();
        assert!(vault.issues().is_empty());

        let vault = reopen(&dir);
        let (folders, notes) = paths(&vault.scan().unwrap());
        assert_eq!(folders, ["Empty", "Health"]);
        assert_eq!(notes, ["Health/Biopsy results.md"]);
        assert_eq!(vault.read_note(&note("Health/Biopsy results.md")).unwrap().text, "Benign, thankfully.");

        let bytes = all_bytes(dir.path());
        for secret in ["Biopsy", "Health", "Benign", "Empty"] {
            assert!(!bytes.windows(secret.len()).any(|w| w == secret.as_bytes()), "{secret} is visible on disk");
        }
    }

    #[test]
    fn reviewed_image_and_source_reopen_encrypted() {
        let dir = TempDir::new();
        let vault = new_vault(&dir);
        let image = crate::ai::OcrImage::from_bytes(b"GIF89aprivate-photo".to_vec()).unwrap();
        let folder = FolderPath::root();
        let path = vault.import_image(&folder, "Private", "corrected words", "", Some(&image)).unwrap();
        let vault = reopen(&dir);
        assert!(vault.read_note(&path).unwrap().text.contains("![Source image](<Private.source.gif>)"));
        assert_eq!(vault.read_ocr_source(&path, "Private.source.gif").unwrap().bytes(), image.bytes());
        assert!(matches!(vault.import_image(&folder, "Private", "replace", "", Some(&image)), Err(VaultError::Conflict(_))));
        let bytes = all_bytes(dir.path());
        for secret in ["Private", "corrected words", "private-photo"] {
            assert!(!bytes.windows(secret.len()).any(|w| w == secret.as_bytes()));
        }
    }

    #[test]
    fn writes_detect_concurrent_changes() {
        let dir = TempDir::new();
        let vault = new_vault(&dir);
        let a = note("a.md");
        let v1 = vault.write_note(&a, "one", None).unwrap();
        assert!(matches!(vault.write_note(&a, "again", None), Err(VaultError::Conflict(_))));

        // Another device changes the note.
        let other = reopen(&dir);
        other.write_note(&a, "two", Some(v1)).unwrap();
        assert!(matches!(vault.write_note(&a, "mine", Some(v1)), Err(VaultError::Conflict(_))));
        assert!(matches!(vault.check_note(&a, v1).unwrap(), DiskState::Changed(n) if n.text == "two"));
    }

    #[test]
    fn renames_and_moves_rewrite_only_the_header() {
        let dir = TempDir::new();
        let vault = new_vault(&dir);
        vault.write_note(&note("a.md"), &"x".repeat(10_000), None).unwrap();
        // The note's object file: the only object that is not a folder.
        let object = |vault: &Vault| {
            let state = vault.encrypted_store().unwrap().lock();
            let entry = state.entries.values().find(|e| e.metadata.kind == ObjectKind::Note).unwrap();
            fs::read(dir.path().join(&entry.file)).unwrap()
        };
        let before = object(&vault);
        vault.rename_note(&note("a.md"), &note("deep/er/b.md")).unwrap();
        let after = object(&vault);
        assert_eq!(before[HEADER_LEN..], after[HEADER_LEN..]);
        assert_ne!(before[..HEADER_LEN], after[..HEADER_LEN]);

        vault.rename_folder(&folder("deep"), &folder("top")).unwrap();
        let (folders, notes) = paths(&reopen(&dir).scan().unwrap());
        assert_eq!(folders, ["top", "top/er"]);
        assert_eq!(notes, ["top/er/b.md"]);

        vault.write_note(&note("c.md"), "", None).unwrap();
        assert!(matches!(vault.rename_note(&note("c.md"), &note("top/er/b.md")), Err(VaultError::Conflict(_))));
        assert!(vault.rename_folder(&folder("top"), &folder("top/er/inside")).is_err());
    }

    #[test]
    fn duplicates_are_shown_side_by_side() {
        let dir = TempDir::new();
        let vault = new_vault(&dir);
        let keys = keys(&dir);
        let meta = |name: &str| Metadata { kind: ObjectKind::Note, parent: ObjectId::ROOT, name: name.into() };
        put_object(&dir, &keys, id(2), meta("a.md"), b"second");
        put_object(&dir, &keys, id(1), meta("a.md"), b"first");
        put_object(&dir, &keys, id(3), meta("a (duplicate).md"), b"real name");

        let (_, notes) = paths(&vault.scan().unwrap());
        assert_eq!(notes, ["a (duplicate 2).md", "a (duplicate).md", "a.md"]);
        assert_eq!(vault.read_note(&note("a.md")).unwrap().text, "first");
        assert_eq!(vault.read_note(&note("a (duplicate).md")).unwrap().text, "real name");
        assert_eq!(vault.read_note(&note("a (duplicate 2).md")).unwrap().text, "second");
        assert_eq!(
            vault.issues(),
            [VaultIssue::Duplicate { path: "a (duplicate 2).md".into(), name: "a.md".into() }]
        );

        // Renaming the duplicate resolves it.
        vault.rename_note(&note("a (duplicate 2).md"), &note("b.md")).unwrap();
        assert!(vault.issues().is_empty());
    }

    #[test]
    fn orphans_and_cycles_go_to_recovered() {
        let dir = TempDir::new();
        let vault = new_vault(&dir);
        let keys = keys(&dir);
        let folder_meta = |parent, name: &str| Metadata { kind: ObjectKind::Folder, parent, name: name.into() };
        // A note whose folder was deleted on another device.
        let lost = Metadata { kind: ObjectKind::Note, parent: id(9), name: "lost.md".into() };
        put_object(&dir, &keys, id(5), lost, b"still here");
        // Two folders moved into each other on two devices.
        put_object(&dir, &keys, id(1), folder_meta(id(2), "A"), b"");
        put_object(&dir, &keys, id(2), folder_meta(id(1), "B"), b"");
        // Someone already has a folder named Recovered.
        vault.create_folder(&folder("Recovered")).unwrap();

        let (folders, notes) = paths(&vault.scan().unwrap());
        assert_eq!(folders, ["Recovered", "Recovered 2", "Recovered 2/A", "Recovered 2/A/B"]);
        assert_eq!(notes, ["Recovered 2/lost.md"]);
        let issues = vault.issues();
        assert!(issues.contains(&VaultIssue::Orphan { path: "Recovered 2/lost.md".into() }));
        assert!(issues.contains(&VaultIssue::Cycle { path: "Recovered 2/A".into() }));

        // Nothing can be created in the virtual folder; items can be moved out.
        assert!(vault.write_note(&note("Recovered 2/new.md"), "", None).is_err());
        assert!(vault.rename_folder(&folder("Recovered 2"), &folder("Other")).is_err());
        vault.rename_note(&note("Recovered 2/lost.md"), &note("found.md")).unwrap();
        vault.rename_folder(&folder("Recovered 2/A"), &folder("A")).unwrap();
        let (folders, notes) = paths(&vault.scan().unwrap());
        assert_eq!(folders, ["A", "A/B", "Recovered"]);
        assert_eq!(notes, ["found.md"]);
        assert!(vault.issues().is_empty());
    }

    #[test]
    fn conflict_copies_are_shown_like_in_plaintext_vaults() {
        let dir = TempDir::new();
        let vault = new_vault(&dir);
        vault.write_note(&note("n.md"), "mine", None).unwrap();
        let entry = vault.encrypted_store().unwrap().lock().entries.values().next().unwrap().clone();
        let original = dir.path().join(&entry.file);
        let copy = original.with_file_name(format!("{}.sync-conflict-20261214-093015-ABCD2EF.vmo", entry.id));
        fs::copy(&original, &copy).unwrap();

        let (_, notes) = paths(&vault.scan().unwrap());
        assert_eq!(notes, ["n.md", "n.sync-conflict-20261214-093015-ABCD2EF.md"]);
        let copy_note = note("n.sync-conflict-20261214-093015-ABCD2EF.md");
        assert_eq!(vault.read_note(&copy_note).unwrap().text, "mine");

        // Keeping the copy under another name makes it an ordinary note.
        vault.rename_note(&copy_note, &note("n (theirs).md")).unwrap();
        assert!(!copy.exists());
        let (_, notes) = paths(&vault.scan().unwrap());
        assert_eq!(notes, ["n (theirs).md", "n.md"]);
    }

    #[test]
    fn damaged_objects_are_reported_and_the_rest_opens() {
        let dir = TempDir::new();
        let vault = new_vault(&dir);
        vault.write_note(&note("good.md"), "fine", None).unwrap();
        let bad = id(7).relative_path();
        fs::create_dir_all(dir.path().join(&bad).parent().unwrap()).unwrap();
        fs::write(dir.path().join(&bad), b"not an object").unwrap();

        let vault = reopen(&dir);
        let (_, notes) = paths(&vault.scan().unwrap());
        assert_eq!(notes, ["good.md"]);
        assert!(matches!(&vault.issues()[..], [VaultIssue::Damaged { object, .. }] if *object == bad));
        assert_eq!(fs::read(dir.path().join(&bad)).unwrap(), b"not an object");
    }

    #[test]
    fn trashing_a_folder_trashes_every_object_below_it() {
        let dir = TempDir::new();
        let vault = new_vault(&dir);
        vault.write_note(&note("f/a.md"), "", None).unwrap();
        vault.write_note(&note("f/g/b.md"), "", None).unwrap();
        vault.write_note(&note("keep.md"), "", None).unwrap();
        let mut trashed = Vec::new();
        vault
            .trash_folder(&folder("f"), |path| {
                trashed.push(path.to_path_buf());
                fs::remove_file(path)
            })
            .unwrap();
        // Two notes, then folder g, then folder f.
        assert_eq!(trashed.len(), 4);
        let (folders, notes) = paths(&reopen(&dir).scan().unwrap());
        assert!(folders.is_empty());
        assert_eq!(notes, ["keep.md"]);
    }

    #[test]
    fn changes_from_another_device_are_reported_by_path() {
        let dir = TempDir::new();
        let vault = new_vault(&dir);
        vault.write_note(&note("a.md"), "", None).unwrap();
        let store = vault.encrypted_store().unwrap();
        assert!(store.refresh_changes().unwrap().is_empty());

        let other = reopen(&dir);
        other.rename_note(&note("a.md"), &note("f/b.md")).unwrap();
        let changed = store.refresh_changes().unwrap();
        let expected: BTreeSet<PathBuf> = ["a.md", "f", "f/b.md"].into_iter().map(PathBuf::from).collect();
        assert_eq!(changed, expected);
    }

    #[test]
    fn list_files_reports_object_stamps_by_path() {
        let dir = TempDir::new();
        let vault = new_vault(&dir);
        vault.write_note(&note("a/n.md"), "12345", None).unwrap();
        vault.write_note(&note("top.md"), "", None).unwrap();
        let files = vault.list_files(Path::new("a")).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, PathBuf::from("a/n.md"));
        assert!(files[0].stamp.size > HEADER_LEN as u64);
        assert_eq!(vault.list_files(Path::new("")).unwrap().len(), 2);
    }

    #[test]
    fn the_tree_snapshot_spares_reading_unchanged_headers() {
        use std::io::{Seek, SeekFrom, Write};
        use std::time::{Duration, SystemTime};

        let dir = TempDir::new();
        let vault = new_vault(&dir);
        vault.write_note(&note("Private/plan.md"), "x", None).unwrap();
        // Old enough that their stamps are trusted, unlike files just written.
        let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        let (files, note_file) = {
            let state = vault.encrypted_store().unwrap().lock();
            let note = state.entries.values().find(|e| e.metadata.kind == ObjectKind::Note).unwrap();
            let files: Vec<PathBuf> = state.entries.values().map(|e| dir.path().join(&e.file)).collect();
            (files, dir.path().join(&note.file))
        };
        for file in &files {
            File::options().write(true).open(file).unwrap().set_modified(old).unwrap();
        }
        drop(vault);

        let cache = TempDir::new();
        let tree = cache.path().join("tree.sealed");
        let key = Vault::key_file(dir.path()).unwrap().unlock_with_passphrase(PASSPHRASE).unwrap();
        drop(Vault::unlock_with_cache(dir.path(), &key, &tree).unwrap());
        let sealed = fs::read(&tree).unwrap();
        assert!(!sealed.windows(7).any(|w| w == b"Private"));

        // Damage the note's header in place, keeping the size, time and inode.
        let mut file = File::options().write(true).open(&note_file).unwrap();
        file.seek(SeekFrom::Start(200)).unwrap();
        file.write_all(&[0xff; 64]).unwrap();
        file.set_modified(old).unwrap();
        drop(file);

        // From the snapshot, the header is not read again…
        let cached = Vault::unlock_with_cache(dir.path(), &key, &tree).unwrap();
        assert_eq!(paths(&cached.scan().unwrap()).1, ["Private/plan.md"]);
        assert!(cached.issues().is_empty());
        // …while without it, every header is read.
        let uncached = Vault::unlock(dir.path(), &key).unwrap();
        assert!(matches!(&uncached.issues()[..], [VaultIssue::Damaged { .. }]));

        // A snapshot sealed with another vault's key is ignored.
        let other = TempDir::new();
        let other_vault = new_vault(&other);
        drop(other_vault);
        let other_key = Vault::key_file(other.path()).unwrap().unlock_with_passphrase(PASSPHRASE).unwrap();
        assert!(load_tree_snapshot(&tree, &other_key.vault_keys().local_key()).is_none());
    }

    #[test]
    fn decrypted_export_preserves_bytes_folders_and_file_times() {
        let dir = TempDir::new();
        let out = TempDir::new();
        let vault = new_vault(&dir);
        let text = "---\ntags: [travel]\n---\n![photo](../photo.png)\n";
        vault.write_note(&note("notes/旅行.md"), text, None).unwrap();
        vault.create_folder(&folder("empty")).unwrap();
        let photo = Metadata { kind: ObjectKind::Attachment, parent: ObjectId::ROOT, name: "photo.png".into() };
        put_object(&dir, &keys(&dir), id(8), photo, b"\x89PNG\0\xff");
        let report = vault.export_decrypted(out.path(), "Copy", || true).unwrap();
        assert_eq!((report.files, report.folders, report.issues, report.missing_timestamps), (2, 2, 0, 0));
        let copy = Vault::open(&report.destination).unwrap();
        assert_eq!(copy.read_note(&note("notes/旅行.md")).unwrap().text, text);
        assert_eq!(copy.read_file(Path::new("photo.png")).unwrap(), b"\x89PNG\0\xff");
        assert!(copy.root().join("empty").is_dir());
        assert!(!copy.root().join(".vibemata").exists());
        assert!(!copy.root().join("objects").exists());
        let stamps = |v: &Vault| v.list_files(Path::new("")).unwrap().into_iter()
            .map(|file| (file.path, file.stamp.modified_ns)).collect::<Vec<_>>();
        assert_eq!(stamps(&vault), stamps(&copy));
        assert!(matches!(Vault::open(dir.path()), Err(VaultError::Locked(_))));
        assert_eq!(reopen(&dir).read_note(&note("notes/旅行.md")).unwrap().text, text);
    }

    #[test]
    fn export_refuses_unsafe_or_existing_destinations() {
        let dir = TempDir::new();
        let out = TempDir::new();
        let vault = new_vault(&dir);
        let other = TempDir::new();
        new_vault(&other);
        fs::create_dir(other.path().join("sub")).unwrap();
        for parent in [dir.path(), &other.path().join("sub")] {
            assert!(vault.export_decrypted(parent, "Copy", || true).is_err());
            assert!(!parent.join("Copy").exists());
        }
        let existing = out.path().join("Copy");
        fs::create_dir(&existing).unwrap();
        fs::write(existing.join("keep"), b"original").unwrap();
        for name in ["Copy", "../escape", ".hidden", "a/b", ""] {
            assert!(vault.export_decrypted(out.path(), name, || true).is_err());
        }
        assert_eq!(fs::read(existing.join("keep")).unwrap(), b"original");
        let alias = out.path().join("alias");
        std::os::unix::fs::symlink(dir.path(), &alias).unwrap();
        assert!(vault.export_decrypted(&alias, "Copy", || true).is_err());
    }

    #[test]
    fn export_cleans_up_on_cancellation_or_a_concurrent_edit() {
        let dir = TempDir::new();
        let out = TempDir::new();
        let vault = new_vault(&dir);
        vault.write_note(&note("one.md"), "one", None).unwrap();
        vault.write_note(&note("two.md"), "two", None).unwrap();
        let started = || fs::read_dir(out.path()).unwrap()
            .any(|entry| entry.unwrap().path().join("one.md").exists());
        assert!(vault.export_decrypted(out.path(), "Copy", || !started()).is_err());
        assert!(fs::read_dir(out.path()).unwrap().next().is_none());

        let changed = std::cell::Cell::new(false);
        let result = vault.export_decrypted(out.path(), "Copy", || {
            if started() && !changed.replace(true) {
                vault.write_note(&note("third.md"), "new", None).unwrap();
            }
            true
        });
        assert!(changed.get());
        assert!(result.is_err());
        assert!(fs::read_dir(out.path()).unwrap().next().is_none());
    }

    #[test]
    fn export_does_not_replace_a_folder_created_during_the_copy() {
        let dir = TempDir::new();
        let out = TempDir::new();
        let vault = new_vault(&dir);
        vault.write_note(&note("note.md"), "private", None).unwrap();
        let copy = out.path().join("Copy");
        let result = vault.export_decrypted(out.path(), "Copy", || {
            if !copy.exists() && fs::read_dir(out.path()).unwrap().next().is_some() {
                fs::create_dir(&copy).unwrap();
            }
            true
        });
        assert!(result.is_err());
        assert!(fs::read_dir(copy).unwrap().next().is_none());
        assert_eq!(fs::read_dir(out.path()).unwrap().count(), 1);
    }

    #[test]
    fn damaged_content_cannot_publish_a_partial_copy() {
        let dir = TempDir::new();
        let out = TempDir::new();
        let vault = new_vault(&dir);
        vault.write_note(&note("a.md"), "first", None).unwrap();
        let metadata = Metadata { kind: ObjectKind::Note, parent: ObjectId::ROOT, name: "z.md".into() };
        put_object(&dir, &keys(&dir), id(7), metadata, b"second");
        let path = dir.path().join(id(7).relative_path());
        let mut bytes = fs::read(&path).unwrap();
        *bytes.last_mut().unwrap() ^= 1;
        fs::write(path, bytes).unwrap();
        assert!(vault.export_decrypted(out.path(), "Copy", || true).is_err());
        assert!(fs::read_dir(out.path()).unwrap().next().is_none());
    }

    #[test]
    fn read_file_decrypts_notes_and_refuses_folders() {
        let dir = TempDir::new();
        let vault = new_vault(&dir);
        vault.write_note(&note("f/n.md"), "body", None).unwrap();
        assert_eq!(vault.read_file(Path::new("f/n.md")).unwrap(), b"body");
        assert!(vault.read_file(Path::new("f")).is_err());
        assert!(vault.read_file(Path::new("../n.md")).is_err());
        assert!(vault.local_key().is_some());
    }
}
