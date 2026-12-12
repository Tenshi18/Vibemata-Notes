# ADR-0010: Unsaved edits are kept per note

- Status: Accepted
- Date: 2026-12-12

## Context

Switching to another note used to save the note being left. Users expect the behaviour of VS Code instead. Edits stay unsaved until the user saves them, the sidebar shows which notes have unsaved edits, and each note keeps its own undo history.

## Decision

- **One `GtkTextBuffer` per loaded note.** Every note's buffer shares one tag table, and the editor shows one of them at a time.
  - Switching notes swaps the editor's buffer and saves nothing. The note left keeps its text, cursor and undo history.
  - A note left without unsaved edits is dropped and read from disk again when shown, so memory holds only the shown note and notes with unsaved edits.
  - "Has unsaved edits" is the buffer's own `modified` flag. Saving clears it. In GTK 4, undoing back to the saved text clears it too.
  - Restyling and state saving react only to the shown buffer's signals.
  - The editor is scrolled to the top before its buffer is swapped. Without that, a short note shown after a note scrolled far down sometimes showed no text at all. GTK had the text laid out but drew none of it, even after typing. The suspected cause is a scroll offset that GTK keeps across `set_buffer`. It was not confirmed, but the problem has not reappeared since.
- **Shown in the sidebar** as a dot after the note's name. The Save action (Ctrl+S) saves the shown note.
- **External changes** (ADR-0006) apply to every note with unsaved edits:
  - If the disk now holds the same text, the note counts as saved.
  - Otherwise it is marked as conflicted, and the banner shows when the note is opened.
- **Renaming or moving** a note, or its folder, moves the file as it is on disk. The unsaved edits follow it to the new path, still unsaved (ADR-0009).
- **Trashing** saves unsaved edits to the trashed notes first, so they go into the trash too.
- **Closing the window or opening another vault** asks whether to save the notes with unsaved edits, and lists them: Save All, Discard or Cancel.
  - If saving any of them fails (a conflict or an I/O error), the window stays open and the problem is reported.
  - Unsaved edits are never written outside the vault, so they do not survive a crash or a restart.

## Consequences

- Undo history survives switching notes, but not closing the app.
- A crash loses unsaved edits. Keeping them across restarts ("hot exit") was considered and left out for now. It needs crash-safe storage outside the vault, and a check against the disk when the edits are restored.
- Workspace positions (ADR-0008) of notes with unsaved edits refer to the unsaved text. They are clamped when the note is next opened from disk.
