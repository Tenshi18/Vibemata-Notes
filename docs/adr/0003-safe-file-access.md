# ADR-0003: Safe vault file access

- Status: Accepted
- Date: 2026-12-11

## Context

Requirements §6 forbid silent data loss from crashes, external edits and concurrent sync. Links and imported content are untrusted and must not reach files outside the vault (Requirements §7).

## Decision

All vault content is accessed through `vibemata_core::vault::Vault`. UI code never uses `std::fs` (or Android file APIs) on vault content.

- **Path confinement:** `NotePath` accepts only relative paths to visible `.md` files. It rejects absolute paths, `..` and hidden components.
- **No symlinks:** listing skips symbolic links, and reads and writes through a symlinked file or folder are refused.
- **Atomic writes:** each write goes to a hidden temporary file in the same folder, which is fsynced, renamed over the target, and the folder is then fsynced. Existing permissions are preserved.
- **Optimistic concurrency:**
  - Reads return a `NoteVersion` (a content hash).
  - Writes must state the version they expect. On a mismatch, the write returns `Conflict` and the file is not touched.
  - Creating a note requires that it does not exist yet.
- **Reviewed image imports:** create a new note and optional sibling attachment in an existing folder. Refuse conflicts at either destination. Plain vaults stage both files in the destination folder and publish each without replacement. Encrypted vaults create independent attachment and note objects under the store lock. Publish the attachment first and attempt to remove the new attachment if note creation fails. Each file is atomic independently. A crash between writes can leave an unlinked attachment.
- **Strict UTF-8:** non-UTF-8 files are refused, not lossily converted. A lossy conversion would corrupt the file on save. The byte-order mark and line endings are preserved.
- **Encryption-ready:** the `Vault` API will gain a storage-backend abstraction (plaintext or encrypted) without any change to callers. ADR-0012 defines the encrypted backend.

## Consequences

- Symlinked notes and folders are not supported in v0. Revisit if users need them.
- Renaming over the target replaces the inode: hard links break and extended attributes are lost.
- Temporary files `.vibemata-tmp-*` may exist briefly. They are hidden, so other apps and our own listing ignore them.
- The check-then-rename sequence has a small race window. Watching files and Syncthing conflict handling cover what remains.
- Next step: a conflict UI (show both versions, merge, or keep a copy).
