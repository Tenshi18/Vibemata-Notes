# ADR-0008: Workspace state between launches

- Status: Accepted
- Date: 2026-12-12

## Context

The app should reopen where the user left off: the same vault and note, the same cursor and scroll position, the same editor mode and window size. ADR-0002 already keeps per-device state outside the vault.

The desktop app must work equally well beyond GNOME, on:
- KDE Plasma;
- tiling window managers on X11 and Wayland (awesome, dwm, sway, Hyprland, …);
- scrolling window managers (Niri).

The Android app needs the same behaviour from the shared core.

## Decision

- **Three kinds of per-device data, in XDG locations:**

  | Kind | Linux location | Contents |
  |---|---|---|
  | Preferences | `$XDG_CONFIG_HOME/vibemata/` | settings chosen by the user (none yet) |
  | State | `$XDG_STATE_HOME/vibemata/` | `app.toml`: recent vaults, window size. `vaults/<vault key>/workspace.toml`: open note, editor mode, cursor and top line per note |
  | Caches | `$XDG_CACHE_HOME/vibemata/` | search index and other rebuildable data (ADR-0002) |

  `$XDG_STATE_HOME` defaults to `~/.local/state`. Relative values are ignored, as the XDG spec requires.
- **The core owns the format** (`vibemata_core::state`), and each client chooses the directory:
  - The format is TOML via serde, with a `version` field.
  - Unknown keys are ignored and missing ones take defaults, so older and newer files both load.
  - `vault_key` is the vault's folder name plus a stable FNV-1a hash of its canonical path, for example `Notes-3f2a9c1d`.
- **Writes are atomic** (temporary file, then rename). Directories are `0700` and files `0600`, because note paths are private. State is written one second after the last cursor, scroll or note change, and when the window closes or another vault is opened.
- **State is a hint:**
  - A missing or corrupt file means starting fresh. The problem is reported on stderr, never in a dialog.
  - A vault that no longer exists is not reopened.
  - A note that no longer exists is not reopened.
  - Positions are UTF-8 byte offsets, clamped to the current text, so a note changed elsewhere still opens near the old place.
- **Bounded:**
  - up to 20 recent vaults;
  - positions for the 200 most recently used notes in each vault.
- **No unsaved text is stored.** Recovering a crash belongs to the planned version history (Requirements §6).
- **Window handling is portable:**
  - The desktop window requests a minimum of 640 × 480 logical pixels. This leaves room for the editor while keeping the compact sidebar layout available.
  - The window state stores the unmaximized size, maximization, sidebar width and the user’s choice to hide the sidebar (`sidebar_hidden`, default false). The size is a starting hint, which tiling and scrolling window managers override.
  - The window position is never stored or restored: Wayland does not allow it, and it would fight tiling layouts on X11.
  - At 700 scale-independent pixels or less, the note tree opens as a temporary overlay. Showing or hiding this drawer leaves the wide layout’s divider position and visibility unchanged. The threshold uses GTK’s text scaling and the window’s allocated width, independent of the desktop and display protocol.
  - The header displays the current note name and unsaved status inside the app. The system window title remains at vault granularity. Locking clears the note title and tooltip.
  - Fullscreen is not stored.
- **No GNOME-only mechanisms:** no GSettings, because it needs an installed, compiled schema, fits per-vault keys badly and does not exist on Android. GTK's portal-based file dialog falls back to its own dialog where no portal runs.
- **Restoring a note's position:**
  - GTK lays out new text only after the first frame, and `scroll_to_mark` animates once the editor is visible. So the scroll position is set directly, once per frame, until the saved line is at the top.
  - Meanwhile a still image of the previous note (`gtk::WidgetPaintable::current_image`) covers the editor. It is removed once the view and the checkboxes have settled, typically after 3–4 frames, so a switch never shows the top first, a jump or misplaced checkboxes.
  - `VIBEMATA_PROFILE=1` prints the timings and the per-frame state.

## Consequences

- Restarting the app restores the last vault, its open note and its editor mode. Every note reopens at the last cursor position and top line.
- Deleting `~/.local/state/vibemata` resets everything without touching any vault.
- State files reveal vault paths and note file names in plaintext. For encrypted vaults, ADR-0012 encrypts the workspace file with a key derived from the vault's master key. The vault's own folder path stays visible.
- Android will use the same core module with its app-private directory.
