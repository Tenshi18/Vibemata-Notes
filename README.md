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

### Spreadsheet preview

In **Live Preview**, click a cell in a Markdown pipe table to edit it directly, both in notes and in OCR review. If you move the document caret onto a table header or row with the keyboard, typing opens the nearest cell for editing. The **Row** and **Column** controls follow the active cell. Hover over a **+** to see a line where the new row or column will go.

- **Row** — on the left, click the plus at the top or bottom of the active row to insert above or below. To insert between rows 2 and 3, click row 2, then the lower plus.
- **Column** — above the table, click the plus at the left or right boundary of the active column to insert on that side.
- **Multiple rows** — drag in either table margin to select rows, then press **Delete** or **Backspace**. A single click in the margin ends cell editing. Partial rows count as whole rows. Selecting the entire table removes it. **Ctrl+Z** restores the selection’s contents in one step.
- **Single row or column** — click a cell, then right-click inside it and choose **Delete Row** or **Delete Column**. Deleting the header promotes the first data row. The last column and a lone header are protected.
- **Keyboard** — press **Alt+Shift** with an arrow key to insert in that direction. **Tab** and **Shift+Tab** move between cells. Tab in the final cell adds a row. **Enter** and **Shift+Enter** move down and up in the same column.

Right-click the active cell for insertion commands. Changes update the Markdown as you type. **Esc** restores the cell’s original text and **Ctrl+Z** undoes an insertion. Formulas display literally.

```markdown
| Product | Quantity | Price |
| :------ | -------: | ----: |
| Tea     |        2 |  3.50 |
| Coffee  |        1 |  6.00 |
```

## AI and model settings

Open **Workspace Menu → AI & Models**. Network access, Chat and Document OCR start off.

1. Enable network access and enter your OpenAI-compatible API base under **Main model**, including the API prefix such as `https://basalt.example/v1`. Use the address reachable from the device running Notes.
2. Leave the key blank for a server without authentication. Saving a key requires a Linux Secret Service provider. To remove an existing key, disable **Use saved API key**, leave the replacement field blank and save.
3. Enable **Document OCR** or **Chat**. Both share the main settings by default. Turn off **Use main model** for a separate provider.
4. Enter a model ID manually or click **Test & List Models**, choose an ID and click **Use Model**. Tests use the current form, including unsaved changes. Only the model list is requested. Click **Save** to keep your choices.

Private mode includes loopback, LAN and Tailscale addresses. Approve plain HTTP separately for each endpoint if needed. A configured proxy is used unless you explicitly select bypass for a provider. You can review recent attempts under **Connection history**.

To recognize text from a single image (PNG, JPEG, WebP or GIF, up to 10 MiB), open **Workspace Menu → Image OCR…**. Choose a local file, drop an image into the OCR window, or use **Paste Image** (Ctrl+V) for a screenshot or copied image file. Verify the preview, destination and saved OCR model, then click **Recognize**. Recognition runs in a non-modal window so you can keep editing notes, supports cancellation and retry, and keeps the Markdown result in memory until you save.

During review, compare the editable Markdown on the left with the source image on the right. Drag the divider to resize the panes or toggle **Original Size** to inspect details. Correct the Markdown directly or turn on **Live Preview**. Choose **Save as Note…** to select a name and existing folder, add an optional topic such as `study/history`, and optionally attach the original image. Saving creates a new note and opens it. The image copy sits beside the note with a relative Markdown image embed. Click **View Image** below the note to see it, including for older `[Source image](<stock.source.jpeg>)` links. The sidebar lists notes and folders only. In an encrypted vault, attachments are stored as encrypted objects. Review and saving work offline in plain and unlocked encrypted vaults.

Cancel returns to review. If a name conflicts, choose another name and retry. **Discard…** clears the result so you can retry recognition or choose another image. Locking an encrypted vault clears unsaved OCR results.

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
