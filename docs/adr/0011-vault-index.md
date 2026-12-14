# ADR-0011: Vault index

- Status: Accepted
- Date: 2026-12-12

## Context

Most of Requirements §2 needs to know what is in every note without reading the whole vault each time:
- quick note switching;
- tags;
- wiki-link resolution and autocomplete;
- backlinks, outgoing links and unlinked mentions;
- keeping links valid when notes are renamed or moved;
- later, the graph, full-text search and AI retrieval (§4.1).

The vault format (`docs/vault-format.md`) already defines tags, front matter and links. ADR-0002 puts rebuildable indexes in the per-device cache, never in the vault. Requirements §1 put this logic in the shared core, so that both clients agree on what a link points to.

## Decision

### What is indexed

- **Per note, extracted by one pure function in the core**, `meta::note_meta(text) -> NoteMeta`. It uses the parser and options of ADR-0007, so the index and the editor never disagree.
  - **Front matter** (vault format §3): `title`, `aliases` and `tags`, each a list or a single string, plus `created` and `updated`. Unknown keys are ignored here, never rewritten.
  - **Tags:** from front matter and inline `#tag`, by the rules of vault format §4. Nested tags (`a/b`) also count as their parents (`a`), as in Obsidian.
  - **Headings:** level, text, and the byte range in the note.
  - **Block IDs:** `^id` at the end of a paragraph or list item.
  - **Links:** every wiki-link, embed and Markdown link (or image) outside code, math and HTML. Each is stored as written, with its kind (link or embed), target, subpath (`#Heading`, `#^block`), label and byte range. Links are not resolved at this stage.
- **Per file:** every visible file in the vault, notes and attachments, by path, with its size and modification time (`Vault::list_files`).
- **Not indexed yet:** full note text. Full-text search and unlinked mentions get their own ADR (search engine, storage).

### Link resolution

- **Links are resolved when queried, not when indexed.** The index keeps links as written, plus lookup tables of all paths and file names. So creating, renaming or deleting one file never requires re-parsing the notes that link to it.
- **Wiki-links and embeds** (Obsidian syntax, vault format §5):
  1. The target is matched against vault-relative paths, with or without `.md`, and against path endings at a `/` boundary. `[[b]]` and `[[x/b]]` both match `x/b.md`.
  2. Matching ignores case, as Obsidian's does. It compares Unicode NFC-normalised text, so a name typed on Linux matches a file name stored decomposed (NFD), as macOS's HFS+ did and some sync paths preserve. This settles the vault format's open question on NFC/NFD.
  3. **Exactly one match:** resolved.
     - **Several matches:** a match whose path is exactly the target wins. Otherwise the link is **ambiguous** and is reported with its candidates, never silently guessed (vault format §5).
     - **No match:** **unresolved**.
  4. Embeds resolve to any file; links resolve to notes, or to attachments if written with an extension.
- **Markdown links:** the destination is resolved relative to the note's folder.
  - It is percent-decoded (RFC 3986) and may use `<angle brackets>`.
  - URLs with a scheme (`https:`, `mailto:`) are external, are not resolved, and are never fetched (Requirements §7).
- **Subpaths:**
  - `#Heading` matches heading text, ignoring case; nested headings are written `#A#B`, as in Obsidian.
  - In Markdown links, `#slug` also matches GitHub-style heading slugs (GFM).
  - `#^id` matches a block ID.
  - A missing heading or block makes the link **partially resolved**: the note is found, the subpath is not.
- **Syncthing conflict copies** (vault format §2) are never candidates.

### Storage and updates

- **The index lives in memory** in a core type, `index::VaultIndex`. A vault of 10 000 notes needs a few tens of MB.
- **It is saved as a snapshot** in the per-device cache (ADR-0002), at `$XDG_CACHE_HOME/vibemata/<vault-key>/index.bin` (`vault_key` from ADR-0008).
  - Format: `postcard` (serde) behind a header: the magic bytes `VMNINDEX` and a format version, raised whenever the content changes shape.
  - Every path read back is validated like any other vault path, so a damaged or tampered cache cannot point outside the vault.
  - Written atomically, files `0600` (as in ADR-0008).
  - Any version mismatch or decoding error discards it and rebuilds; the cache can always be rebuilt. The problem is reported on stderr, as for state files (ADR-0008).
  - The worker thread loads it before the first indexing pass and saves it after every pass. It is not rewritten for each small update while the app runs: a slightly older snapshot only means that a few more changed files are read on the next opening.
  - **Racy stamps:** a file changed twice within the timestamp's resolution, around the time the snapshot was written, could keep the same size and time. Stamps within 2 seconds of the snapshot's write time are therefore not trusted, and those files are read again, as Git does with "racily clean" entries.
  - For encrypted vaults it is encrypted like their other caches (ADR-0012). For plaintext vaults it holds the same plaintext as the vault.
- **On opening a vault:** the snapshot is loaded, then every file is checked like a Git index:
  - Size and modification time unchanged: kept.
  - Changed: re-read and re-parsed. Parsing one note is cheap, so no content hash is kept to avoid it.
  - New and deleted files are added and removed.

  This runs on a worker thread inside the app, so the window stays responsive. The thread ends when the pass is done. Editing works meanwhile; features that need the index show that it is still being built.
- **No daemon or separate process.** Nothing runs when the app is not open: no service, no autostart entry, no indexing after the window closes. Changes made while the app is closed are found by the check above on the next opening.
- **While open:** the watcher's batches (ADR-0006) update only the files they name. The `rescan` flag triggers the same check as on opening. The app's own writes arrive the same way.
- **The index reflects files on disk.** Unsaved edits (ADR-0010) are not indexed until saved.

### Robustness

- **Front matter is read with a streaming YAML event parser** (`yaml-rust2`), only for the keys listed above. No document tree is built and anchors are never expanded, so a crafted note cannot cause exponential memory use ("billion laughs").
- **Front matter larger than 64 KiB is ignored**, and so is invalid YAML. The note is still indexed without it, and the problem is reported for that note, never for the vault.
- **Every parser of note content** (`note_meta`, front matter, link destinations) gets a fuzz target (`cargo-fuzz`) before release (Requirements §1).

### Queries

The core answers all of these; clients only display the results.
- **Notes for the quick switcher:** fuzzy matching (`nucleo-matcher`, the matcher behind Helix's picker) over titles, aliases and paths.
- **Resolve a link**, with candidates when ambiguous.
- **Backlinks** of a note, with the linking text's range; **outgoing links** of a note; **unresolved links** in the vault.
- **Tags** with note counts, and the notes that carry a tag.
- **Wiki-link autocomplete** for a partially typed target, including headings and block IDs after `#`.

## Consequences

- The first opening of a large vault indexes every note once. Later openings only check sizes and times.
- Links stay correct as files come and go, because they are resolved when queried. Each query costs a lookup in the path tables.
- Rename-aware link maintenance (vault format §5) can list every link that points to a file, in both link styles, with the exact range to rewrite. It is implemented on top of this index, in a later step.
- New dependencies in the core, all pure Rust: `postcard`, `yaml-rust2`, `nucleo-matcher`, `unicode-normalization`.
- Unsaved edits do not affect backlinks or search until saved.
- **Open:** Obsidian's exact tie-breaking for ambiguous names, and its handling of `[[folder/]]`, are to be pinned down with fixtures from a real Obsidian vault. Until then, ambiguity is reported rather than resolved.

## Implementation steps

Each step is its own branch:
1. `note_meta`, the in-memory index, the background build and watcher updates, and the quick switcher (Ctrl+P) on the desktop. The snapshot follows in the same branch once the in-memory index works.
2. Link maintenance on rename and move, listing the changes before applying them.
3. Backlinks and outgoing links panel; clicking wiki-links in the editor.
4. Wiki-link autocomplete and a tag view.
