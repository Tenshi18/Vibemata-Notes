# ADR-0009: Managing notes and folders

- Status: Accepted
- Date: 2026-12-12

## Context

Users must be able to create, rename, move and delete notes and folders from the app (Requirements §2), and recover accidentally deleted notes. The vault is also edited by other apps and synced to other systems. ADR-0002 left open where the trash lives.

## Decision

- **Sidebar:** a collapsible folder tree built from `Vault::scan`, which lists every visible folder and note, including empty folders. It works like the file trees of QOwnNotes or VS Code.
  - Folders come first, then notes. Both are sorted by name, ignoring case, and notes are shown without `.md`.
  - Expanded folders stay expanded when the tree is rebuilt after changes on disk.
  - Selecting a note opens it. Clicking a folder's name toggles it.
  - Rename, Move to… and Move to Trash act on the selected row. Right-clicking a row selects it first. With nothing selected, they act on the open note.
- **Names, not paths.** A name typed in the app is always a single file or folder name. Folders are created with New Folder and chosen by selecting them, never typed as `a/b`.
  - `check_name` refuses:
    - empty names, or names starting with `.`;
    - `/`;
    - characters that break links: `[ ] # ^ |`;
    - characters not allowed in file names on other systems the vault may sync to: `\ : * ? " < >`;
    - control characters.

    Existing files with such names still open; only names typed in the app are checked.
  - `FolderPath` is the folder counterpart of `NotePath`. The empty path is the vault's top folder.
- **Creating:** New Note (Ctrl+N) and New Folder, from the header or the right-click menus, ask for a name in a dialog.
  - The new note or folder goes into the selected folder, or the selected note's folder. With nothing selected, or after right-clicking the empty area, it goes into the vault's top folder.
  - `FolderPath::note` adds `.md` unless the name already ends in `.md`.
- **Renaming** happens in place in the tree: F2 or Rename turns the row's name into an entry with the name selected. Enter or moving the focus away renames; Escape cancels.
  - A note keeps its extension unless the new name ends in `.md`.
- **Moving:** drag a row onto a folder, onto a note to move it into that note's folder, or onto the empty area for the top folder. The sidebar accepts drags from its own tree. The preview names the destination folder and highlights it when visible. It rejects moves to the current parent or into the dragged folder’s own subtree. Hovering over a valid collapsed destination for 650 ms expands it. Move to… opens a folder picker that can be searched, for keyboard use.
- **Notes are moved without overwriting.** `Vault::rename_note` creates a hard link at the new path, which fails atomically if that path exists, then removes the old one.
  - On file systems without hard links, it checks and then renames, which leaves a short window for a race.
  - If a case-insensitive file system finds the source itself at the target (`a.md` → `A.md`), it renames in place.
- **Folders are moved without overwriting either.** `Vault::rename_folder` refuses to move a folder into itself.
  - Folders cannot be hard-linked, so it checks, then renames. `rename(2)` fails if a file or a non-empty folder appeared at the target in between. Only an empty folder created there by another app at that moment would be replaced.
- **When notes are moved or renamed** (also when the folder holding them is), the file is moved as it is on disk. Unsaved edits stay unsaved and follow the note (ADR-0010), and so does the workspace state (ADR-0008).
  - **Links to moved notes are not updated yet.** This comes with the link index.
- **Deleting moves notes and folders to the system trash.** Delete in the sidebar does the same, after asking.
  - `Vault::trash_note` and `Vault::trash_folder` check the path like any other vault access, then hand it to a platform trash function. The vault's top folder cannot be trashed.
  - The desktop app uses GIO's freedesktop trash implementation. It works on every Linux desktop and window manager, needs none of them to run, and uses per-volume trash folders on other mounts. Android will use its own.
  - Unsaved edits to the notes trashed are saved first, so they end up in the trash too.
  - If no trash is available on that file system, the app reports it and deletes nothing.

## Consequences

- Deleted notes are recovered with the desktop's trash tools, like any other file. This settles the trash part of ADR-0002's open question for now. Trash on one device cannot restore a deletion made on another device; that remains for the version-history design.
- Renaming or moving a note, or a folder holding notes, breaks links to them until link maintenance exists.
