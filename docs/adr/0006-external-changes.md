# ADR-0006: Detecting external changes and resolving conflicts

- Status: Accepted
- Date: 2026-12-11

## Context

Other editors and Syncthing change vault files while the app is open. Editors save in different ways (write in place, write and rename, delete and recreate), and file-system events differ between platforms and can be lost. Requirements §6 forbid silent data loss and call for understandable conflict resolution.

## Decision

- **Events are hints, not facts.** The core's `VaultWatcher` (built on `notify`):
  - drops read-only accesses and anything under hidden entries;
  - groups each burst of events (250 ms of quiet, at most 1 s);
  - reports which visible paths changed, plus a `rescan` flag when events may have been lost.
- **Consumers check the disk again** instead of interpreting event kinds:
  - The desktop app re-lists the notes.
  - It compares the open note with the version it was based on (`Vault::check_note`).
- **Open note changed on disk, no unsaved edits:** reload quietly and keep the cursor and scroll position.
- **Open note gone from disk, no unsaved edits:** close it and offer "Restore" (recreate it from the editor content).
- **Unsaved edits and the disk changed:**
  - If the disk now holds exactly the editor's text, just accept it as saved.
  - Otherwise show a conflict banner. The user keeps editing, but nothing is written until they resolve it.
- **Resolution options**, from a dialog that shows both versions:
  - **Keep both** (recommended): save the edits as `<name> (conflicted copy).md`, then load the disk version.
  - **Use disk version.**
  - **Keep my edits:** overwrite only the disk version the user was shown. If the file changed again, the write fails and the conflict is shown again.
  - **If the file was deleted:** recreate it, or discard the edits.
- Notes with unsaved edits that are not shown are checked too. If the disk changed, they are marked as conflicted, and the conflict is shown when the note is opened. Saving them (Save All) fails for such notes (ADR-0010).

## Consequences

- Robust to every editor's save strategy, at the cost of a full re-list on each burst. The search index will replace this with incremental updates.
- A rename by another app looks like "deleted" plus a new note. Following renames is future work.
- Large vaults can hit the inotify watch limit (`fs.inotify.max_user_watches`). The app then still works, but without change detection, and tells the user.
- No line-level diff or merge yet. The dialog shows the two full versions side by side.
