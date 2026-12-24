# Vault format (draft)

Status: **Draft**. This document is the public specification required by Requirements §3. Both clients must follow it exactly. Encrypted vaults are specified in [the encrypted vault format](encrypted-vault-format.md) (ADR-0012).

## 1. Vault

- An ordinary folder can be a vault. A vault root cannot be inside a `.vibemata/` settings directory or an encrypted vault’s `objects/` directory, including either directory itself. No initialization is required, and opening a vault never modifies it (ADR-0002).
- Multiple independent vaults are supported. Vaults never share state.
- The sidebar reflects the vault’s logical folder hierarchy. Expanding a folder during a drag changes only the view. A completed move changes the path without rewriting links (ADR-0009).

### Decrypted copies

Desktop export creates a new ordinary folder from the visible tree of an unlocked encrypted vault. It retains empty folders, file names and file bytes, including Markdown front matter, links and binary attachments. It uses the encrypted objects’ modification times where supported. The completion report flags unavailable timestamps and vault issues. Folder times, device state, keys and encrypted storage files are excluded. Export does not change the source encryption mode.

## 2. Files

- **Notes** are files with the extension `.md` (case-insensitive) and contain UTF-8 text.
  - A byte-order mark and line endings are preserved as found.
  - Non-UTF-8 files are reported, never converted.
  - Syntax: CommonMark, plus tables, task lists, strikethrough, footnotes, `$…$`/`$$…$$` math, wiki-links and embeds (§5) and front matter (§3) (ADR-0007).
  - `==text==` highlights a nonempty stretch of plain text within one inline text run. Each delimiter is exactly two unescaped equals signs. The characters immediately inside the delimiters must be non-whitespace. Highlights do not cross line breaks or other Markdown nodes. Code, math, HTML blocks and front matter keep literal equals signs. Heading text and link labels in the index omit paired highlight delimiters. The note retains them.
- **Names the app creates** for notes and folders avoid the characters `[ ] # ^ |`, because they break links, and `\ : * ? " < >`, because other systems the vault may sync to do not allow them (ADR-0009). Existing files with such names are still read.
- **Attachments** are all other non-hidden files. They are referenced by relative links.
- **Image OCR imports** use ordinary Markdown. An optional topic is appended as an inline tag (§4). If retained, the original bytes are stored beside the note as `<stem>.source.<format>` with a relative `![Source image](<filename>)` embed. Existing `[Source image](<filename>)` links to these files remain readable. The stem comes from the note name, replacing characters outside letters, numbers, spaces, `-` and `_` with `_`. The extension comes from the detected image format (`png`, `jpeg`, `webp` or `gif`).
- **Hidden entries** (names starting with `.`) are ignored, including other apps' folders. Symbolic links are not followed (ADR-0003).
- **Syncthing conflict copies** (`<name>.sync-conflict-<date>-<time>-<device>.md`) are shown as conflicts of the original note, with a resolution flow. They are not treated as independent notes by search or link resolution. *(Not implemented yet.)*

## 3. Front matter

- An optional YAML block at the very start of a note, delimited by lines consisting of `---`.
- Recognized keys (Obsidian/Joplin-compatible):
  - `tags`: a list, or a single string of tags separated by commas or spaces (as Obsidian accepts). A leading `#` is optional; invalid tags (§4) are ignored;
  - `aliases`: a list, or a single string holding one alias;
  - `created` and `updated`: ISO 8601;
  - `title`: used by Joplin exports. The display title otherwise comes from the file name.
- Unknown keys are preserved verbatim. When the app edits front matter, it changes only the keys being edited and preserves order, comments and formatting where possible.

## 4. Tags

- Front-matter `tags` and inline `#tag` (Obsidian rules):
  - allowed characters are letters, digits, `_`, `-` and `/`;
  - a tag must contain at least one non-digit;
  - `/` nests tags.
- Tags in code blocks and inline code are ignored.

## 5. Links

The app always reads both forms below. Which form it writes is a vault setting (`link_style`).

- **Markdown links:** `[label](relative/path.md)`, resolved relative to the note's folder. Spaces are written as `%20` or with `<angle brackets>`.
- **Wiki-links (Obsidian):** `[[target]]`, `[[target|label]]`, `[[target#Heading]]`, `[[target#^block-id]]`.
  - Embeds are written `![[...]]`.
  - A block ID is `^id` at the end of a paragraph or list item.
- **Resolution:** must match Obsidian's behaviour (exact path, then file name with or without `.md`). Ambiguous and unresolved links are reported, never silently guessed. *(Exact rules are to be pinned down against Obsidian with test fixtures.)*
- **Remote resources** (`http(s)://` images and embeds) are never fetched automatically (Requirements §7).
- **Renames and moves:** the app updates links that point to the renamed or moved file, in both link forms, and lists the changes before applying them.

## 6. `.vibemata/`

- Optional. It is created only when the user changes a vault setting.
- `vault.toml` contains `format_version`, `link_style` and `attachment_folder`.
- Only portable settings belong here. Caches, indexes and history live outside the vault (ADR-0002). Sidebar width and visibility are local window state in the device’s `app.toml` (ADR-0008).
- Encrypted vaults have a different layout, described in `docs/encrypted-vault-format.md` (ADR-0012).

## Open questions

- Location of trash and version history (ADR-0002).
- Case sensitivity of link resolution on case-insensitive file systems (Android shared storage).
- Unicode normalization (NFC/NFD) of file names across devices.
- Default attachment folder for new vaults.
