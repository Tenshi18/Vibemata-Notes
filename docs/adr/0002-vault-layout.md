# ADR-0002: Vault layout, app data and per-device state

- Status: Accepted
- Date: 2026-12-11

## Context

Vaults are ordinary Markdown folders that users also edit with other apps (Obsidian, text editors, QOwnNotes) and sync with Syncthing. App-specific data must not interfere with those apps, create sync churn or leak plaintext from encrypted vaults.

## Decision

1. **All information about a note lives in the note**: its front matter and body. No tags, aliases, IDs or links exist only in a hidden database. The test: deleting `.vibemata/` loses nothing except vault-level settings.
2. **`.vibemata/` in the vault root holds only small, portable vault settings** (format version, link style, attachment folder) and is safe to sync. It is created only when the user changes a vault setting. **Opening a vault never modifies it.**
3. **Per-device state lives outside the vault:**
   - Linux:
     - AI providers and network policy go in `$XDG_CONFIG_HOME/vibemata/ai.toml`, defaulting to `~/.config/vibemata/ai.toml`. API keys live in Secret Service (ADR-0004).
     - Rebuildable caches (search index, link graph, embeddings) go in `$XDG_CACHE_HOME/vibemata/<vault-key>/`.
     - Data that cannot be rebuilt (chat history) goes in `$XDG_DATA_HOME/vibemata/<vault-key>/`.
     - Workspace and window state go in `$XDG_STATE_HOME/vibemata/` (ADR-0008).
   - Android: app-private storage.
   - `<vault-key>` is derived from the vault's canonical path. Moving the vault triggers a re-index.
4. **Hidden entries (names starting with `.`) are ignored everywhere.** This includes other apps' folders (`.obsidian/`, `.trash/`, `.stfolder`, `.stversions`), which are never read or modified.

## Consequences

- Existing Obsidian vaults open directly and are left untouched.
- Indexes do not churn through Syncthing, and plaintext indexes of encrypted vaults never sync.
- Each device builds its own index on first open, which takes time on large vaults.
- **Open:** where version history lives (Requirements §2, §6). Deleted notes go to the system trash for now (ADR-0009).
  - Inside the vault, they sync and could expose plaintext.
  - Per device, they cannot recover a deletion made on another device.
  - To be decided together with the encryption design.
