//! The vault index (ADR-0011): what every note contains, and the queries built
//! on it (link resolution, backlinks, tags, finding notes by name).
//!
//! Links are kept as written ([`crate::meta`]) and resolved when queried, so a
//! file appearing, moving or disappearing never requires re-parsing the notes
//! that link to it. Building and updating read files only through [`Vault`];
//! a file whose size and modification time are unchanged is not read again.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};
use serde::{Deserialize, Serialize};
use unicode_normalization::UnicodeNormalization;

use crate::crypto::LocalKey;
use crate::meta::{Link, LinkSyntax, NoteMeta, note_meta};
use crate::state::write_private_atomically;
use crate::vault::{FileStamp, FolderPath, NotePath, Vault, VaultError};

/// Starts every snapshot file, followed by [`SNAPSHOT_VERSION`].
const SNAPSHOT_MAGIC: &[u8; 8] = b"VMNINDEX";
/// Changed whenever the snapshot's content changes shape, including any type in
/// [`NoteMeta`]; an older snapshot is then discarded and the index rebuilt.
// Version 2 strips highlight delimiters from indexed headings and link labels.
const SNAPSHOT_VERSION: u32 = 2;
/// The purpose a snapshot is sealed under for an encrypted vault (ADR-0012).
const SNAPSHOT_PURPOSE: &str = "index";
/// Files modified this close to when a snapshot was written may have changed
/// again within the same timestamp, so their stamps are not trusted (Git's
/// "racily clean" entries).
const RACY_WINDOW_NS: i128 = 2_000_000_000;

/// A note in the index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexedNote {
    pub stamp: FileStamp,
    pub meta: NoteMeta,
    /// Why the note could not be read (for example, not UTF-8). Its metadata is
    /// then empty.
    pub error: Option<String>,
}

/// What a link points to, from [`VaultIndex::resolve`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolution {
    /// A URL with a scheme (`https:`, `mailto:`); never resolved or fetched.
    External,
    Note { path: NotePath, subpath: Subpath },
    /// Any other file, vault-relative.
    Attachment(PathBuf),
    /// Several files match and none is chosen (vault format §5). Sorted.
    Ambiguous(Vec<PathBuf>),
    Unresolved,
}

/// What a link's `#subpath` points to in the note it resolves to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Subpath {
    /// The link has no subpath.
    None,
    /// An index into [`NoteMeta::headings`].
    Heading(usize),
    /// An index into [`NoteMeta::blocks`].
    Block(usize),
    /// The note was found, the heading or block was not.
    Missing,
}

/// A link from one note, for backlinks and unresolved links.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkRef {
    pub from: NotePath,
    pub link: Link,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagCount {
    /// As first written in the vault (in path order); tags are compared ignoring case.
    pub tag: String,
    /// Notes with this tag or a tag nested below it.
    pub notes: usize,
}

/// A note found by [`VaultIndex::find_notes`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoteMatch {
    pub path: NotePath,
    /// What matched best: the path without `.md`, the title or an alias.
    pub matched: String,
    pub score: u32,
}

/// Everything known about the files of one vault. Plain data: build or update
/// it on any thread, then hand it to the UI.
#[derive(Debug, Clone, Default)]
pub struct VaultIndex {
    notes: BTreeMap<NotePath, IndexedNote>,
    /// Files that are not notes.
    attachments: BTreeMap<PathBuf, FileStamp>,
    /// Resolution tables, rebuilt after each change (see [`Lookup`]).
    lookup: Lookup,
}

impl VaultIndex {
    /// Indexes the whole vault. Notes whose stamp is unchanged in `previous`
    /// (an index of the same vault, or empty) are taken from it without reading.
    pub fn build(vault: &Vault, previous: VaultIndex) -> Result<Self, VaultError> {
        Self::build_while(vault, previous, || true).map(|result| result.expect("uncancelled build"))
    }

    /// Stop between files when a client locks or switches vaults. Never publish
    /// a partial index or write it to the cache.
    pub fn build_while(
        vault: &Vault,
        mut index: VaultIndex,
        active: impl Fn() -> bool,
    ) -> Result<Option<Self>, VaultError> {
        if !active() || !index.refresh_entries(vault, Path::new(""), active)? {
            return Ok(None);
        }
        index.lookup = Lookup::new(&index);
        Ok(Some(index))
    }

    /// Brings the entries at or below each of `changed` (vault-relative files or
    /// folders, as the watcher reports them) up to date with the disk.
    pub fn update<'a>(
        &mut self,
        vault: &Vault,
        changed: impl IntoIterator<Item = &'a Path>,
    ) -> Result<(), VaultError> {
        let mut changed: Vec<&Path> = changed.into_iter().collect();
        changed.sort();
        // Each path once; a path inside another changed folder is covered by it.
        changed.dedup_by(|inner, outer| inner.starts_with(&**outer));
        for path in changed {
            self.refresh_entries(vault, path, || true)?;
        }
        self.lookup = Lookup::new(self);
        Ok(())
    }

    pub fn note(&self, path: &NotePath) -> Option<&IndexedNote> {
        self.notes.get(path)
    }

    /// All notes, sorted by path.
    pub fn notes(&self) -> impl Iterator<Item = (&NotePath, &IndexedNote)> {
        self.notes.iter()
    }

    pub fn note_count(&self) -> usize {
        self.notes.len()
    }

    /// What `link`, written in the note `from`, points to.
    pub fn resolve(&self, from: &NotePath, link: &Link) -> Resolution {
        let file = match link.syntax {
            LinkSyntax::Wiki if link.target.is_empty() => Found::Note(from.clone()),
            LinkSyntax::Wiki => self.lookup.by_name(&link.target),
            LinkSyntax::Markdown if has_scheme(&link.target) => return Resolution::External,
            LinkSyntax::Markdown if link.target.is_empty() => Found::Note(from.clone()),
            LinkSyntax::Markdown => self.lookup.by_relative_path(from, &percent_decode(&link.target)),
        };
        match file {
            Found::Note(path) => {
                let subpath = match (self.notes.get(&path), link.subpath.as_deref()) {
                    (_, None) => Subpath::None,
                    (Some(note), Some(subpath)) => {
                        let markdown = link.syntax == LinkSyntax::Markdown;
                        let subpath = if markdown { percent_decode(subpath) } else { subpath.to_string() };
                        find_subpath(&note.meta, &subpath, markdown)
                    }
                    (None, Some(_)) => Subpath::Missing,
                };
                Resolution::Note { path, subpath }
            }
            Found::Attachment(path) => Resolution::Attachment(path),
            Found::Ambiguous(paths) => Resolution::Ambiguous(paths),
            Found::Nothing => Resolution::Unresolved,
        }
    }

    /// Links in other notes that resolve to `to`, in path order.
    pub fn backlinks(&self, to: &NotePath) -> Vec<LinkRef> {
        self.links_where(|from, resolution| {
            from != to && matches!(resolution, Resolution::Note { path, .. } if path == to)
        })
    }

    /// Links that resolve to nothing, in path order. Ambiguous links are not
    /// included; see [`VaultIndex::resolve`].
    pub fn unresolved_links(&self) -> Vec<LinkRef> {
        self.links_where(|_, resolution| *resolution == Resolution::Unresolved)
    }

    /// Every tag with the number of notes carrying it or a tag nested below it,
    /// sorted ignoring case. `a/b` also counts as `a` (as in Obsidian).
    pub fn tags(&self) -> Vec<TagCount> {
        let mut counts: BTreeMap<String, TagCount> = BTreeMap::new();
        for note in self.notes.values() {
            let mut seen = BTreeSet::new();
            for tag in &note.meta.tags {
                for prefix in tag_and_parents(tag) {
                    let key = prefix.to_lowercase();
                    if seen.insert(key.clone()) {
                        counts.entry(key).or_insert_with(|| TagCount { tag: prefix.to_string(), notes: 0 }).notes += 1;
                    }
                }
            }
        }
        counts.into_values().collect()
    }

    /// Notes carrying `tag` or a tag nested below it, ignoring case, in path order.
    pub fn notes_with_tag(&self, tag: &str) -> Vec<NotePath> {
        let wanted = tag.trim_start_matches('#').to_lowercase();
        self.notes
            .iter()
            .filter(|(_, note)| {
                note.meta.tags.iter().any(|tag| {
                    let tag = tag.to_lowercase();
                    tag == wanted || tag.strip_prefix(&wanted).is_some_and(|rest| rest.starts_with('/'))
                })
            })
            .map(|(path, _)| path.clone())
            .collect()
    }

    /// Notes whose path (without `.md`), title or an alias fuzzy-matches `query`,
    /// best first, at most `limit`. An empty query matches nothing.
    pub fn find_notes(&self, query: &str, limit: usize) -> Vec<NoteMatch> {
        if query.trim().is_empty() {
            return Vec::new();
        }
        let mut matcher = Matcher::new(Config::DEFAULT.match_paths());
        let pattern = Pattern::parse(query, CaseMatching::Smart, Normalization::Smart);
        let mut buffer = Vec::new();
        let mut matches: Vec<NoteMatch> = self
            .notes
            .iter()
            .filter_map(|(path, note)| {
                let name = path.as_path().to_str().map(strip_note_extension)?;
                std::iter::once(name)
                    .chain(note.meta.title.as_deref())
                    .chain(note.meta.aliases.iter().map(String::as_str))
                    .filter_map(|candidate| {
                        let score = pattern.score(Utf32Str::new(candidate, &mut buffer), &mut matcher)?;
                        Some((score, candidate))
                    })
                    .max_by_key(|(score, _)| *score)
                    .map(|(score, matched)| NoteMatch { path: path.clone(), matched: matched.to_string(), score })
            })
            .collect();
        matches.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.path.cmp(&b.path)));
        matches.truncate(limit);
        matches
    }

    /// Writes the index to `path` (a per-device cache, ADR-0011): atomically,
    /// readable only by the user. Paths that are not UTF-8 are left out; they
    /// are read again next time. For an encrypted vault, pass its local key
    /// ([`Vault::local_key`]): the snapshot is then sealed with it (ADR-0012).
    pub fn save_snapshot(&self, path: &Path, key: Option<&LocalKey>) -> Result<(), SnapshotError> {
        let written_ns = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |since| {
            i128::try_from(since.as_nanos()).unwrap_or(i128::MAX)
        });
        let snapshot = Snapshot {
            written_ns,
            notes: self
                .notes
                .iter()
                .filter_map(|(path, note)| Some((path.as_path().to_str()?.to_string(), note.clone())))
                .collect(),
            attachments: self
                .attachments
                .iter()
                .filter_map(|(path, stamp)| Some((path.to_str()?.to_string(), *stamp)))
                .collect(),
        };
        let body = postcard::to_allocvec(&snapshot).map_err(|err| SnapshotError::Corrupt(err.to_string()))?;
        let mut bytes = Vec::with_capacity(12 + body.len());
        bytes.extend_from_slice(SNAPSHOT_MAGIC);
        bytes.extend_from_slice(&SNAPSHOT_VERSION.to_le_bytes());
        bytes.extend_from_slice(&body);
        if let Some(key) = key {
            bytes = key.seal(SNAPSHOT_PURPOSE, &bytes).map_err(|err| SnapshotError::Corrupt(err.to_string()))?;
        }
        write_private_atomically(path, &bytes).map_err(SnapshotError::Io)
    }

    /// Reads an index written by [`VaultIndex::save_snapshot`]; `Ok(None)` if
    /// there is none. Pass it to [`VaultIndex::build`], which checks every file
    /// against it. Every path is validated like any other vault path, and files
    /// modified around the time it was written are read again. `key` must be the
    /// one it was saved with.
    pub fn load_snapshot(path: &Path, key: Option<&LocalKey>) -> Result<Option<Self>, SnapshotError> {
        let mut bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(SnapshotError::Io(err)),
        };
        if let Some(key) = key {
            bytes = key.open(SNAPSHOT_PURPOSE, &bytes).map_err(|err| SnapshotError::Corrupt(err.to_string()))?;
        }
        let body = bytes
            .strip_prefix(SNAPSHOT_MAGIC.as_slice())
            .and_then(|rest| rest.split_first_chunk::<4>())
            .filter(|(version, _)| u32::from_le_bytes(**version) == SNAPSHOT_VERSION)
            .map(|(_, body)| body)
            .ok_or_else(|| SnapshotError::Corrupt("not a snapshot of this version".to_string()))?;
        let snapshot: Snapshot = postcard::from_bytes(body).map_err(|err| SnapshotError::Corrupt(err.to_string()))?;
        let trusted = |stamp: FileStamp| {
            if stamp.modified_ns >= snapshot.written_ns - RACY_WINDOW_NS { FileStamp::default() } else { stamp }
        };
        let mut index = Self::default();
        for (path, mut note) in snapshot.notes {
            let path = NotePath::new(&path).map_err(|_| SnapshotError::Corrupt(format!("invalid note path {path:?}")))?;
            note.stamp = trusted(note.stamp);
            index.notes.insert(path, note);
        }
        for (path, stamp) in snapshot.attachments {
            let path = FolderPath::new(&path)
                .ok()
                .filter(|path| !path.is_root())
                .ok_or_else(|| SnapshotError::Corrupt(format!("invalid file path {path:?}")))?;
            index.attachments.insert(path.as_path().to_path_buf(), trusted(stamp));
        }
        index.lookup = Lookup::new(&index);
        Ok(Some(index))
    }

    fn links_where(&self, keep: impl Fn(&NotePath, &Resolution) -> bool) -> Vec<LinkRef> {
        let mut found = Vec::new();
        for (from, note) in &self.notes {
            for link in &note.meta.links {
                if keep(from, &self.resolve(from, link)) {
                    found.push(LinkRef { from: from.clone(), link: link.clone() });
                }
            }
        }
        found
    }

    /// Replaces the entries at or below `under` with what is on disk now,
    /// keeping notes whose stamp is unchanged without reading them.
    fn refresh_entries(&mut self, vault: &Vault, under: &Path, active: impl Fn() -> bool) -> Result<bool, VaultError> {
        let inside = |path: &Path| path.starts_with(under);
        let (mut kept_notes, notes) = std::mem::take(&mut self.notes)
            .into_iter()
            .partition::<BTreeMap<_, _>, _>(|(path, _)| inside(path.as_path()));
        self.notes = notes;
        self.attachments.retain(|path, _| !inside(path));
        for file in vault.list_files(under)? {
            if !active() {
                return Ok(false);
            }
            let Ok(path) = NotePath::new(&file.path) else {
                self.attachments.insert(file.path, file.stamp);
                continue;
            };
            let note = match kept_notes.remove(&path) {
                Some(note) if note.stamp == file.stamp => note,
                _ => match vault.read_note(&path) {
                    Ok(read) => IndexedNote { stamp: file.stamp, meta: note_meta(&read.text), error: None },
                    // Removed between listing and reading.
                    Err(VaultError::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(error) => IndexedNote { stamp: file.stamp, meta: NoteMeta::default(), error: Some(error.to_string()) },
                },
            };
            self.notes.insert(path, note);
        }
        Ok(active())
    }
}

/// The content of a snapshot file, after its header.
#[derive(Serialize, Deserialize)]
struct Snapshot {
    /// When it was written, in nanoseconds since the Unix epoch.
    written_ns: i128,
    notes: Vec<(String, IndexedNote)>,
    attachments: Vec<(String, FileStamp)>,
}

/// A snapshot could not be read or written. Callers rebuild the index; the
/// snapshot is only a cache.
#[derive(Debug)]
pub enum SnapshotError {
    Io(std::io::Error),
    Corrupt(String),
}

impl fmt::Display for SnapshotError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "index snapshot: {err}"),
            Self::Corrupt(reason) => write!(f, "unusable index snapshot: {reason}"),
        }
    }
}

impl std::error::Error for SnapshotError {}

/// The files a link target can name, by normalized name and by normalized path.
#[derive(Debug, Clone, Default)]
struct Lookup {
    /// Notes by their name without `.md`, attachments by their full name.
    names: HashMap<String, Vec<PathBuf>>,
    /// Every file by its whole path.
    paths: HashMap<String, Vec<PathBuf>>,
}

/// A file found for a link target, before its subpath is looked at.
enum Found {
    Note(NotePath),
    Attachment(PathBuf),
    Ambiguous(Vec<PathBuf>),
    Nothing,
}

impl Lookup {
    fn new(index: &VaultIndex) -> Self {
        let mut lookup = Self::default();
        let files = index.notes.keys().map(NotePath::as_path).chain(index.attachments.keys().map(PathBuf::as_path));
        for path in files {
            let Some(text) = path.to_str() else { continue };
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else { continue };
            if is_conflict_copy(name) {
                continue;
            }
            let name = if NotePath::new(path).is_ok() { strip_note_extension(name) } else { name };
            lookup.names.entry(normalize(name)).or_default().push(path.to_path_buf());
            lookup.paths.entry(normalize(text)).or_default().push(path.to_path_buf());
        }
        lookup
    }

    /// A wiki-link target (vault format §5): a vault path or a path ending, with
    /// or without `.md`, ignoring case. Among several matches, only an exact
    /// whole-path match is chosen.
    fn by_name(&self, target: &str) -> Found {
        let wanted = normalize(strip_note_extension(target.trim().trim_start_matches('/')));
        let name = wanted.rsplit('/').next().unwrap_or(&wanted);
        let suffix = format!("/{wanted}");
        let matching: Vec<&PathBuf> = self
            .names
            .get(name)
            .into_iter()
            .flatten()
            .filter(|path| {
                let path = comparable(path);
                path == wanted || path.ends_with(&suffix)
            })
            .collect();
        choose(matching, |path| comparable(path) == wanted)
    }

    /// A Markdown link destination, already percent-decoded: relative to the
    /// note's folder, or to the vault root if it starts with `/`. If nothing has
    /// that exact path and it has no extension, `.md` is tried.
    fn by_relative_path(&self, from: &NotePath, destination: &str) -> Found {
        let base = if destination.starts_with('/') { PathBuf::new() } else { from.folder().as_path().to_path_buf() };
        let Some(path) = join_inside(&base, destination.trim_start_matches('/')) else { return Found::Nothing };
        let Some(text) = path.to_str() else { return Found::Nothing };
        let exact = |candidate: &&PathBuf| candidate.as_path() == path;
        match self.paths.get(&normalize(text)) {
            Some(found) => choose(found.iter().collect(), exact),
            None if path.extension().is_none() => self.by_relative_path_exact(&format!("{text}.md")),
            None => Found::Nothing,
        }
    }

    fn by_relative_path_exact(&self, text: &str) -> Found {
        let found = self.paths.get(&normalize(text)).map(|found| found.iter().collect()).unwrap_or_default();
        choose(found, |candidate| candidate.to_str() == Some(text))
    }
}

/// The one file among `matching`, or the one for which `exact` is true if there
/// are several, or ambiguity.
fn choose(matching: Vec<&PathBuf>, exact: impl Fn(&&PathBuf) -> bool) -> Found {
    let chosen = match matching.as_slice() {
        [] => return Found::Nothing,
        [one] => *one,
        several => {
            let exact: Vec<&&PathBuf> = several.iter().filter(|path| exact(path)).collect();
            match exact.as_slice() {
                [one] => **one,
                _ => {
                    let mut paths: Vec<PathBuf> = matching.into_iter().cloned().collect();
                    paths.sort();
                    return Found::Ambiguous(paths);
                }
            }
        }
    };
    match NotePath::new(chosen) {
        Ok(note) => Found::Note(note),
        Err(_) => Found::Attachment(chosen.clone()),
    }
}

/// `relative` joined to `base`, with `.` and `..` resolved; `None` if it would
/// leave the vault.
fn join_inside(base: &Path, relative: &str) -> Option<PathBuf> {
    let mut path = base.to_path_buf();
    for component in Path::new(relative).components() {
        match component {
            Component::Normal(part) => path.push(part),
            Component::CurDir => {}
            Component::ParentDir => {
                if !path.pop() {
                    return None;
                }
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(path)
}

/// How paths and names are compared: Unicode NFC, ignoring case (ADR-0011).
fn normalize(text: &str) -> String {
    text.nfc().flat_map(char::to_lowercase).collect()
}

/// A file's path as a wiki-link would name it: normalized, notes without `.md`.
fn comparable(path: &Path) -> String {
    let text = path.to_str().unwrap_or_default();
    let text = if NotePath::new(path).is_ok() { strip_note_extension(text) } else { text };
    normalize(text)
}

fn strip_note_extension(name: &str) -> &str {
    match name.len().checked_sub(3) {
        Some(stem) if name.is_char_boundary(stem) && name[stem..].eq_ignore_ascii_case(".md") => &name[..stem],
        _ => name,
    }
}

/// Whether a file name is a Syncthing conflict copy:
/// `<name>.sync-conflict-<YYYYMMDD>-<HHMMSS>-<device>[.<ext>]` (vault format §2).
fn is_conflict_copy(name: &str) -> bool {
    name.match_indices(".sync-conflict-").any(|(at, marker)| {
        let rest = &name.as_bytes()[at + marker.len()..];
        rest.len() > 16
            && rest[..8].iter().all(u8::is_ascii_digit)
            && rest[8] == b'-'
            && rest[9..15].iter().all(u8::is_ascii_digit)
            && rest[15] == b'-'
    })
}

/// Whether a Markdown link destination starts with a URI scheme (RFC 3986 §3.1):
/// a letter, then letters, digits, `+`, `-` or `.`, then `:`.
fn has_scheme(destination: &str) -> bool {
    let Some((scheme, _)) = destination.split_once(':') else { return false };
    let mut chars = scheme.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

/// Decodes `%XX` escapes (RFC 3986). Invalid escapes, or bytes that are not
/// UTF-8, leave the text as written.
fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |b: u8| char::from(b).to_digit(16);
        match (bytes[i], bytes.get(i + 1).copied().and_then(hex), bytes.get(i + 2).copied().and_then(hex)) {
            (b'%', Some(high), Some(low)) => {
                decoded.push(u8::try_from(high * 16 + low).unwrap_or(b'?'));
                i += 3;
            }
            (byte, ..) => {
                decoded.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8(decoded).unwrap_or_else(|_| text.to_string())
}

/// The heading or block a subpath names. `^id` names a block. Otherwise the
/// parts between `#` name a heading and, before it, headings it is nested in
/// (Obsidian's `A#B`); text is compared like paths. In Markdown links, a
/// GitHub-style heading slug also matches.
fn find_subpath(meta: &NoteMeta, subpath: &str, markdown: bool) -> Subpath {
    if let Some(id) = subpath.strip_prefix('^') {
        return match meta.blocks.iter().position(|block| block.id.eq_ignore_ascii_case(id)) {
            Some(index) => Subpath::Block(index),
            None => Subpath::Missing,
        };
    }
    let parts: Vec<String> = subpath.split('#').map(str::trim).filter(|part| !part.is_empty()).map(normalize).collect();
    let Some((last, ancestors)) = parts.split_last() else { return Subpath::None };
    let slugs = if markdown { heading_slugs(meta) } else { Vec::new() };
    let found = meta.headings.iter().enumerate().position(|(index, heading)| {
        let matches = normalize(&heading.text) == *last || slugs.get(index).is_some_and(|slug| slug == last);
        matches && nested_in(meta, index, ancestors)
    });
    match found {
        Some(index) => Subpath::Heading(index),
        None => Subpath::Missing,
    }
}

/// Whether heading `index` is nested, in order, in headings named `ancestors`
/// (outermost first).
fn nested_in(meta: &NoteMeta, index: usize, ancestors: &[String]) -> bool {
    let mut level = meta.headings[index].level;
    let mut wanted = ancestors.iter().rev().peekable();
    for heading in meta.headings[..index].iter().rev() {
        if heading.level >= level {
            continue;
        }
        level = heading.level;
        if wanted.peek().is_some_and(|name| **name == normalize(&heading.text)) {
            wanted.next();
        }
    }
    wanted.peek().is_none()
}

/// GitHub-style anchors of the headings, in order: lowercase, punctuation
/// removed, spaces as `-`, and `-1`, `-2`, … added to repeats.
fn heading_slugs(meta: &NoteMeta) -> Vec<String> {
    let mut seen: HashMap<String, usize> = HashMap::new();
    meta.headings
        .iter()
        .map(|heading| {
            let base: String = heading
                .text
                .to_lowercase()
                .chars()
                .filter(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_'))
                .map(|c| if c == ' ' { '-' } else { c })
                .collect();
            let repeats = seen.entry(base.clone()).or_insert(0);
            let slug = if *repeats == 0 { base } else { format!("{base}-{repeats}") };
            *repeats += 1;
            normalize(&slug)
        })
        .collect()
}

/// `a/b/c`, `a/b`, `a`.
fn tag_and_parents(tag: &str) -> impl Iterator<Item = &str> {
    std::iter::once(tag).chain(tag.match_indices('/').map(|(at, _)| &tag[..at]))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::test_util::TempDir;

    fn vault_with(files: &[(&str, &str)]) -> (TempDir, Vault) {
        let dir = TempDir::new();
        for (path, text) in files {
            let path = dir.path().join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        let vault = Vault::open(dir.path()).unwrap();
        (dir, vault)
    }

    fn note(path: &str) -> NotePath {
        NotePath::new(path).unwrap()
    }

    /// Resolves the links of `from` in order.
    fn resolve_all(index: &VaultIndex, from: &str) -> Vec<Resolution> {
        let from = note(from);
        let links = index.note(&from).unwrap().meta.links.clone();
        links.iter().map(|link| index.resolve(&from, link)).collect()
    }

    fn to_note(path: &str) -> Resolution {
        Resolution::Note { path: note(path), subpath: Subpath::None }
    }

    #[test]
    fn cancelled_build_does_not_publish_a_partial_index() {
        let (_dir, vault) = vault_with(&[("a.md", "one"), ("b.md", "two")]);
        let calls = std::cell::Cell::new(0);
        let result = VaultIndex::build_while(&vault, VaultIndex::default(), || {
            calls.set(calls.get() + 1);
            calls.get() <= 2
        }).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn wiki_links_resolve_by_name_path_ending_and_exact_path() {
        let (_dir, vault) = vault_with(&[
            ("from.md", "[[Unique]] [[unique.md]] [[x/Dup]] [[Dup]] [[Top]] [[pic.png]] [[Nothing]]"),
            ("a/Unique.md", ""),
            ("x/Dup.md", ""),
            ("y/Dup.md", ""),
            ("Top.md", ""),
            ("z/Top.md", ""),
            ("img/pic.png", ""),
        ]);
        let index = VaultIndex::build(&vault, VaultIndex::default()).unwrap();
        assert_eq!(
            resolve_all(&index, "from.md"),
            [
                to_note("a/Unique.md"),
                to_note("a/Unique.md"),
                to_note("x/Dup.md"),
                Resolution::Ambiguous(vec![PathBuf::from("x/Dup.md"), PathBuf::from("y/Dup.md")]),
                // Two notes named Top, but one is exactly at the path `Top`.
                to_note("Top.md"),
                Resolution::Attachment(PathBuf::from("img/pic.png")),
                Resolution::Unresolved,
            ]
        );
    }

    #[test]
    fn names_are_compared_in_nfc_ignoring_case() {
        // "é" written decomposed in the file name, composed in the link.
        let (_dir, vault) = vault_with(&[("from.md", "[[CAFÉ]]"), ("Cafe\u{301}.md", "")]);
        let index = VaultIndex::build(&vault, VaultIndex::default()).unwrap();
        assert_eq!(resolve_all(&index, "from.md"), [to_note("Cafe\u{301}.md")]);
    }

    #[test]
    fn markdown_links_resolve_relative_to_the_note() {
        let (_dir, vault) = vault_with(&[
            ("a/from.md", "[s](sibling.md) [u](../b/My%20Note.md) [r](/b/My%20Note.md) [n](sibling) [e](https://x.org) [o](../../out.md) [self](#Top)\n# Top"),
            ("a/sibling.md", ""),
            ("b/My Note.md", ""),
        ]);
        let index = VaultIndex::build(&vault, VaultIndex::default()).unwrap();
        assert_eq!(
            resolve_all(&index, "a/from.md"),
            [
                to_note("a/sibling.md"),
                to_note("b/My Note.md"),
                to_note("b/My Note.md"),
                to_note("a/sibling.md"),
                Resolution::External,
                Resolution::Unresolved,
                Resolution::Note { path: note("a/from.md"), subpath: Subpath::Heading(0) },
            ]
        );
    }

    #[test]
    fn subpaths_name_headings_nested_headings_slugs_and_blocks() {
        let (_dir, vault) = vault_with(&[
            ("from.md", "[[t#Intro]] [[t#Part 2#Details]] [[t#Part 1#Details]] [[t#^blk]] [[t#Nope]] [x](t.md#part-2)"),
            ("t.md", "# Intro\n## Part 1\n### Details\n## Part 2\n### Details\nText ^blk\n"),
        ]);
        let index = VaultIndex::build(&vault, VaultIndex::default()).unwrap();
        let subpaths: Vec<Subpath> = resolve_all(&index, "from.md")
            .into_iter()
            .map(|resolution| match resolution {
                Resolution::Note { subpath, .. } => subpath,
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(
            subpaths,
            [
                Subpath::Heading(0),
                Subpath::Heading(4),
                Subpath::Heading(2),
                Subpath::Block(0),
                Subpath::Missing,
                Subpath::Heading(3),
            ]
        );
    }

    #[test]
    fn conflict_copies_are_never_link_targets() {
        let (_dir, vault) = vault_with(&[
            ("from.md", "[[Note]]"),
            ("Note.md", ""),
            ("Note.sync-conflict-20260101-120000-ABCDEFG.md", ""),
        ]);
        let index = VaultIndex::build(&vault, VaultIndex::default()).unwrap();
        assert_eq!(resolve_all(&index, "from.md"), [to_note("Note.md")]);
    }

    #[test]
    fn backlinks_and_unresolved_links() {
        let (_dir, vault) = vault_with(&[
            ("a.md", "[[b]] [[missing]] [[#Self]]"),
            ("c.md", "![[b]] [b](b.md)"),
            ("b.md", "[[b]]"),
        ]);
        let index = VaultIndex::build(&vault, VaultIndex::default()).unwrap();
        let from: Vec<(String, bool)> = index
            .backlinks(&note("b.md"))
            .into_iter()
            .map(|link| (link.from.to_string(), link.link.embed))
            .collect();
        assert_eq!(from, [("a.md".into(), false), ("c.md".into(), true), ("c.md".into(), false)]);
        let unresolved: Vec<String> = index.unresolved_links().into_iter().map(|link| link.link.target).collect();
        assert_eq!(unresolved, ["missing"]);
    }

    #[test]
    fn tags_count_notes_and_nest() {
        let (_dir, vault) = vault_with(&[
            ("1.md", "#Project/alpha #project"),
            ("2.md", "---\ntags: [project/beta]\n---\n"),
            ("3.md", "#other"),
        ]);
        let index = VaultIndex::build(&vault, VaultIndex::default()).unwrap();
        let tags: Vec<(String, usize)> = index.tags().into_iter().map(|tag| (tag.tag, tag.notes)).collect();
        assert_eq!(
            tags,
            [("other".into(), 1), ("Project".into(), 2), ("Project/alpha".into(), 1), ("project/beta".into(), 1)]
        );
        assert_eq!(index.notes_with_tag("#PROJECT"), [note("1.md"), note("2.md")]);
        assert_eq!(index.notes_with_tag("project/alpha"), [note("1.md")]);
    }

    #[test]
    fn updates_follow_changes_on_disk() {
        let (dir, vault) = vault_with(&[("from.md", "[[old]]"), ("f/old.md", ""), ("f/keep.md", "#k")]);
        let mut index = VaultIndex::build(&vault, VaultIndex::default()).unwrap();
        assert_eq!(resolve_all(&index, "from.md"), [to_note("f/old.md")]);

        // A folder renamed: the watcher reports both paths.
        fs::rename(dir.path().join("f"), dir.path().join("g")).unwrap();
        index.update(&vault, [Path::new("f"), Path::new("g")]).unwrap();
        assert_eq!(resolve_all(&index, "from.md"), [to_note("g/old.md")]);
        assert!(index.note(&note("f/keep.md")).is_none());
        assert_eq!(index.notes_with_tag("k"), [note("g/keep.md")]);

        // A note edited and another deleted.
        fs::write(dir.path().join("from.md"), "[[keep]] and more").unwrap();
        fs::remove_file(dir.path().join("g/old.md")).unwrap();
        index.update(&vault, [Path::new("from.md"), Path::new("g/old.md")]).unwrap();
        assert_eq!(resolve_all(&index, "from.md"), [to_note("g/keep.md")]);
        assert_eq!(index.note_count(), 2);
    }

    #[test]
    fn unchanged_notes_are_taken_from_the_previous_index() {
        let (_dir, vault) = vault_with(&[("n.md", "#real")]);
        let mut previous = VaultIndex::build(&vault, VaultIndex::default()).unwrap();
        // Same stamp, different metadata: kept, which shows the file was not read.
        previous.notes.get_mut(&note("n.md")).unwrap().meta.tags = vec!["kept".into()];
        let index = VaultIndex::build(&vault, previous).unwrap();
        assert_eq!(index.note(&note("n.md")).unwrap().meta.tags, ["kept"]);
    }

    #[test]
    fn notes_that_cannot_be_read_are_indexed_with_an_error() {
        let (dir, vault) = vault_with(&[]);
        fs::write(dir.path().join("bad.md"), [0xff, 0xfe, 0x00]).unwrap();
        let index = VaultIndex::build(&vault, VaultIndex::default()).unwrap();
        assert!(index.note(&note("bad.md")).unwrap().error.is_some());
    }

    #[test]
    fn find_notes_matches_paths_titles_and_aliases() {
        let (_dir, vault) = vault_with(&[
            ("projects/Roadmap.md", ""),
            ("misc/x.md", "---\ntitle: Quarterly roadmap\n---\n"),
            ("misc/y.md", "---\naliases: [Groceries]\n---\n"),
        ]);
        let index = VaultIndex::build(&vault, VaultIndex::default()).unwrap();
        let found: Vec<String> = index.find_notes("roadmap", 10).into_iter().map(|m| m.path.to_string()).collect();
        assert_eq!(found.len(), 2);
        assert!(found.contains(&"projects/Roadmap.md".to_string()) && found.contains(&"misc/x.md".to_string()));
        let grocery = index.find_notes("grocer", 10);
        assert_eq!((grocery[0].path.to_string(), grocery[0].matched.as_str()), ("misc/y.md".into(), "Groceries"));
        assert!(index.find_notes("  ", 10).is_empty());
    }

    #[test]
    fn snapshots_round_trip_and_spare_reading_unchanged_notes() {
        let (dir, vault) = vault_with(&[("a.md", "#tag [[b]]"), ("b.md", ""), ("img.png", "")]);
        let index = VaultIndex::build(&vault, VaultIndex::default()).unwrap();
        let file = dir.path().join("cache/index.bin");
        index.save_snapshot(&file, None).unwrap();
        let mode = fs::metadata(&file).unwrap().permissions();
        assert_eq!(std::os::unix::fs::PermissionsExt::mode(&mode) & 0o777, 0o600);

        let loaded = VaultIndex::load_snapshot(&file, None).unwrap().unwrap();
        assert_eq!(loaded.notes_with_tag("tag"), [note("a.md")]);
        assert_eq!(resolve_all(&loaded, "a.md"), [to_note("b.md")]);
        assert!(loaded.attachments.contains_key(Path::new("img.png")));
        // Just written, so every stamp is within the racy window: not trusted.
        assert!(loaded.notes.values().all(|note| note.stamp == FileStamp::default()));
    }

    #[test]
    fn sealed_snapshots_reveal_nothing_and_need_their_key() {
        use crate::crypto::LocalKey;
        use zeroize::Zeroizing;

        let (dir, vault) = vault_with(&[("Secret plan.md", "#private")]);
        let index = VaultIndex::build(&vault, VaultIndex::default()).unwrap();
        let file = dir.path().join("cache/index.sealed");
        let key = LocalKey::new(Zeroizing::new([1; 32]));
        index.save_snapshot(&file, Some(&key)).unwrap();

        let bytes = fs::read(&file).unwrap();
        for secret in ["Secret plan", "private"] {
            assert!(!bytes.windows(secret.len()).any(|w| w == secret.as_bytes()), "{secret} is readable");
        }
        let loaded = VaultIndex::load_snapshot(&file, Some(&key)).unwrap().unwrap();
        assert_eq!(loaded.notes_with_tag("private"), [note("Secret plan.md")]);
        let other = LocalKey::new(Zeroizing::new([2; 32]));
        assert!(matches!(VaultIndex::load_snapshot(&file, Some(&other)), Err(SnapshotError::Corrupt(_))));
        assert!(matches!(VaultIndex::load_snapshot(&file, None), Err(SnapshotError::Corrupt(_))));
    }

    #[test]
    fn stamps_older_than_the_snapshot_are_trusted() {
        let (dir, vault) = vault_with(&[("a.md", "#real")]);
        let mut index = VaultIndex::build(&vault, VaultIndex::default()).unwrap();
        let stamp = index.notes[&note("a.md")].stamp;
        // As if the file had been modified a minute before the snapshot.
        let old = FileStamp { modified_ns: stamp.modified_ns - 60_000_000_000, ..stamp };
        index.notes.get_mut(&note("a.md")).unwrap().stamp = old;
        let file = dir.path().join("index.bin");
        index.save_snapshot(&file, None).unwrap();
        assert_eq!(VaultIndex::load_snapshot(&file, None).unwrap().unwrap().notes[&note("a.md")].stamp, old);
    }

    #[test]
    fn missing_foreign_or_tampered_snapshots_are_not_used() {
        let dir = TempDir::new();
        let file = dir.path().join("index.bin");
        assert!(VaultIndex::load_snapshot(&file, None).unwrap().is_none());

        fs::write(&file, b"garbage").unwrap();
        assert!(matches!(VaultIndex::load_snapshot(&file, None), Err(SnapshotError::Corrupt(_))));

        let mut other_version = SNAPSHOT_MAGIC.to_vec();
        other_version.extend_from_slice(&(SNAPSHOT_VERSION + 1).to_le_bytes());
        fs::write(&file, other_version).unwrap();
        assert!(matches!(VaultIndex::load_snapshot(&file, None), Err(SnapshotError::Corrupt(_))));

        // A path leading out of the vault is refused, not trusted.
        let snapshot = Snapshot {
            written_ns: 0,
            notes: vec![("../outside.md".into(), IndexedNote { stamp: FileStamp::default(), meta: NoteMeta::default(), error: None })],
            attachments: Vec::new(),
        };
        let mut bytes = SNAPSHOT_MAGIC.to_vec();
        bytes.extend_from_slice(&SNAPSHOT_VERSION.to_le_bytes());
        bytes.extend_from_slice(&postcard::to_allocvec(&snapshot).unwrap());
        fs::write(&file, bytes).unwrap();
        assert!(matches!(VaultIndex::load_snapshot(&file, None), Err(SnapshotError::Corrupt(_))));
    }

    #[test]
    fn helpers_follow_their_standards() {
        assert_eq!(percent_decode("My%20Note%C3%A9.md"), "My Noteé.md");
        assert_eq!(percent_decode("100%"), "100%");
        assert!(has_scheme("https://x") && has_scheme("mailto:a@b") && !has_scheme("note.md") && !has_scheme("1x:y"));
        assert!(is_conflict_copy("n.sync-conflict-20260101-120000-ABC1234.md"));
        assert!(!is_conflict_copy("n.sync-conflict-notes.md"));
        assert_eq!(join_inside(Path::new("a/b"), "../c/./d.md"), Some(PathBuf::from("a/c/d.md")));
        assert_eq!(join_inside(Path::new("a"), "../../x"), None);
        assert_eq!(tag_and_parents("a/b/c").collect::<Vec<_>>(), ["a/b/c", "a", "a/b"]);
    }
}
