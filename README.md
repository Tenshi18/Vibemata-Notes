# Vibemata Notes (WIP)

A privacy-first, local-first personal knowledge management app for Linux (GTK 4/libadwaita) and Android (Jetpack Compose). It works on a shared Rust core and keeps notes as plain Markdown files.

- Requirements: [pkm-requirements.md](pkm-requirements.md)
- [AI settings, OCR and chat roadmap](docs/ai-roadmap.md)
- Architecture decisions: [docs/adr/](docs/adr/)
- Vault format: [docs/vault-format.md](docs/vault-format.md)

## Layout

```
crates/vibemata-core   platform-independent core (no UI toolkit)
apps/desktop           Linux desktop app (gtk4-rs + libadwaita)
apps/android           Android app (planned)
docs/                  ADRs and format specifications
```

## Building (desktop)

Requires Rust 1.92 or newer, GTK 4.10 or newer, libadwaita 1.5 or newer, and `pkgconf`.

```
cargo test -p vibemata-core
cargo run -p vibemata-notes-desktop
```

## Desktop workspace

Use the vault name in the header to open another folder, return to a recent vault, or manage encryption. **Ctrl+O** opens the folder chooser. The **+** menu creates notes and folders. **Ctrl+P** jumps to a note. A dot next to the note name marks unsaved edits.

**Ctrl+B** toggles the sidebar. On wide windows you can drag the divider, and the app remembers the width and visibility. In a narrow tile, the sidebar slides over the editor. Click a note or press Enter to return to writing. The workspace menu provides access to the vault, creation, search and source controls at narrow widths.

Drag a note or folder onto a folder to move it. Pause over a collapsed folder to expand it. The sidebar previews the destination before you drop. Dropping on a note uses its parent folder, and dropping on empty space moves the item to the vault root. You can also use **Move to…** from the context menu.

Use the arrows beside Save to undo (**Ctrl+Z**) or redo (**Ctrl+Shift+Z** or **Ctrl+Y**) editor changes. In narrow windows, these actions are in the workspace menu. Each unsaved note retains its own history while you switch notes.

## AI and model settings

Open **Workspace Menu → AI & Models**. Network access, Chat and Document OCR start off. This stage provides configuration and model discovery. Document import and chat are still in development.

1. Enable network access and enter your OpenAI-compatible API base under **Main model**, including the API prefix such as `https://basalt.example/v1`. Use the address reachable from the device running Notes.
2. Leave the key blank for a server without authentication. Saving a key requires a Linux Secret Service provider. To remove an existing key, disable **Use saved API key**, leave the replacement field blank and save.
3. Enable **Document OCR** or **Chat**. Both share the main settings by default. Turn off **Use main model** for a separate provider.
4. Enter a model ID manually or click **Test & List Models**, choose an ID and click **Use Model**. Tests use the current form, including unsaved changes. Only the model list is requested. Click **Save** to keep your choices.

Private mode includes loopback, LAN and Tailscale addresses. Approve plain HTTP separately for each endpoint if needed. A configured proxy is used unless you explicitly select bypass for a provider. You can review recent attempts under **Connection history**.

## Encrypted vaults on Linux

In the header, open **Vault Encryption → New Encrypted Vault** and choose an empty local folder. Save the recovery key separately and verify it before creating the vault. Existing plaintext files and backups stay where they are. Losing both credentials can make the vault unrecoverable.

Use **Ctrl+L** to lock. The optional five-minute idle lock lasts for the current app session. Unsaved edits stay in memory while locked and require unlocking before you close or switch vaults.

With a running Secret Service provider, you can remember the key when unlocking. Someone with access to your unlocked system keyring can reopen the vault after restarting the app. **Forget Key on This Device** removes the entry for the current vault path. Changing the passphrase preserves the recovery key and remembered keys.

### Export a decrypted copy

Unlock the vault and choose **Vault Encryption → Export Decrypted Copy…**. Select a trusted local parent folder outside encrypted vaults, enter a new folder name, and confirm. If you have unsaved edits, **Save All and Export** saves them to the encrypted vault first. Cancelling the export after that point leaves the saved edits in place.

The copy contains visible Markdown notes, attachments and folders. You can open it as a normal vault. The original stays encrypted. **Anyone with access to the copy can read it.** Avoid synced or shared destinations unless you intend to share plaintext. Locking the source does not lock an exported copy.

Cancellation or a detected error removes the temporary copy. After a crash or power loss, check the selected parent for a hidden `.vibemata-export-*` folder containing unfinished plaintext.

### Support the development

The whole project is vibecoded, and I pay $20 a month for Claude Pro to keep it going. If you find it useful, any support is really appreciated.

[![Support the development: card, Apple Pay, Google Pay, BTC or LTC via NakoPay](https://img.shields.io/badge/Card%2FCrypto-NakoPay-orange?style=for-the-badge)](https://www.nakopay.com/l/plink_cmqjyv1dtbc)
