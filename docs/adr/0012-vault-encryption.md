# ADR-0012: End-to-end encrypted vaults

- Status: Accepted
- Date: 2026-12-14

## Context

Requirements §6 make end-to-end encryption (E2EE) opt-in and off by default. When it is on:
- synchronized content, attachments and sensitive metadata are protected against disclosure and undetected tampering;
- untrusted storage or relay devices never hold plaintext or keys;
- authorized devices still open the vault transparently;
- users can turn encryption on and off safely, add devices, back up and recover keys, and export decrypted files without any account or proprietary tool (§3).

Vaults sync through Syncthing (§6), which needs no knowledge of the encryption. It moves files, compares blocks, and, when two devices change the same file, keeps both versions as `<name>.sync-conflict-<date>-<time>-<device>.<ext>`.

**File and folder names must be encrypted.** Note titles are often as sensitive as their contents ("Divorce lawyer", "Biopsy results"). Folder names and nesting show how a person organises their life.

ADR-0003 promised that encryption would sit behind the `Vault` API without changing its callers. ADR-0002, ADR-0008 and ADR-0011 left the protection of caches, workspace state and the index to this design.

## Options considered

1. **One encrypted container** (a single archive or database file). Rejected:
   - every edit changes the file, so Syncthing sends it again;
   - two devices editing different notes produce a conflict over the whole vault.
2. **Syncthing's "untrusted device" encryption alone.** Rejected as the E2EE mechanism. It protects only toward devices the user marks as untrusted, separately for each share. One device set up wrongly receives plaintext, and backups or other sync tools are not covered at all. It still works alongside this design (see Consequences).
3. **Per-file encryption that keeps the folder tree, with encrypted names** (gocryptfs, Cryptomator vault format 8). Rejected:
   - the shape of the tree stays visible: how many folders there are, how they nest, and how many entries each holds;
   - a name's ciphertext is longer when the name is longer, and long names exceed the 255-byte limit of most file systems. This needs special shortening files, as Cryptomator's `.c9s`;
   - Syncthing conflict copies rename the encrypted name itself, which these formats have to work around.

   Reusing Cryptomator's format would make its existing tools a way to recover a vault. Requirements §3 make compatibility with another format optional, and this design ships its own recovery tool instead (see Recovery).
4. **A flat store of objects with random names. Each object's name and parent folder are encrypted inside the object.** Chosen.

## Decision

### Layout

```
<vault>/
  .vibemata/vault.toml     plaintext: format_version, encryption = "vmn-e2ee-1"
  .vibemata/keys.toml      the master key, wrapped (see Keys)
  objects/
    7q/7qk3…x2.vmo         one object per note, attachment or folder
    …
```

- **An object** is one note, one attachment or one folder. Its file name is a random 128-bit ID, encoded as 26 characters of lowercase base32, plus the extension `.vmo`. It is stored under a subfolder named after the ID's first two characters, so no single folder holds too many files.
- **File names never depend on anything the user wrote.** A rename or a move changes only the object's encrypted header; the object keeps its file name.
- **The tree is rebuilt from the objects themselves.** Each object's header holds its name and its parent folder's ID. The vault's top folder has a fixed ID (all zeros) and no object.
  - Moving a folder rewrites only that folder's object, never its contents.
  - Empty folders exist, because folders are objects.
  - No manifest or folder-listing file exists. Such a file would change with every create, rename and delete, and would conflict in Syncthing whenever two devices changed anything at the same time.
- **The other vault settings** (`link_style`, `attachment_folder`) are kept in an encrypted object of their own, not in `vault.toml`. The attachment folder's name is a name like any other.

### Object format

Every integer is little-endian. Exact byte layouts go in the encrypted-vault specification.

1. **Plain prefix:** the magic bytes `VMNOBJ`, the format version and the object ID. The ID must match the file name; otherwise the object is rejected.
2. **Wrapped file key:** a random 256-bit key for this object, encrypted with the vault's key-wrapping key (see Keys). The object ID is authenticated as associated data, so a key copied into another object does not decrypt.
3. **Metadata block, fixed size (4 KiB):** encrypted with the file key under its own random nonce. It holds:
   - the kind (note, attachment, folder or settings);
   - the parent folder's ID and the name, at most 255 bytes of UTF-8;
   - the content length before padding;
   - the content's STREAM nonce prefix. This ties the header to one version of the content: an old header combined with newer content does not decrypt.

   Because the block has a fixed size, a rename rewrites the first 4 KiB and leaves the content's bytes, and so Syncthing's blocks, unchanged.
4. **Content:** split into segments of 64 KiB, each encrypted with the file key under the STREAM construction (as in `age`): a random nonce prefix for each write, a segment counter, and a flag on the last segment. Segments cannot be reordered, dropped or cut off without detection. A new nonce prefix is drawn whenever the content changes.
- **Cipher:** XChaCha20-Poly1305 everywhere. It is fast without AES hardware, which some Android devices lack, and its 192-bit nonces can be drawn at random safely.
- **Padding:** content is padded with Padmé (at most 12 % overhead), so an object's size reveals only its rough size class.

### Keys

- **Master key:** 256 random bits, created when the vault is encrypted. HKDF-SHA-256 derives separate keys from it, each for one purpose: key wrapping, local caches (see Local data) and any later use. The master key itself never encrypts data.
- **`keys.toml`** holds the master key twice, wrapped in two ways:
  - **by the passphrase**, through Argon2id. Its settings are stored beside it and start at 256 MiB of memory and 3 passes, tuned so that unlocking takes about one second on a mid-range phone;
  - **by a recovery key**: 256 random bits shown once, as 52 base32 characters in groups. The user is asked to write it down or print it. The app checks that it was copied correctly before continuing.

  The file syncs with the vault, so any device that has the passphrase or the recovery key can open the vault. Nothing else is needed: no account, no other device.
- **Untrusted devices** therefore hold the wrapped key and can guess passphrases offline. Argon2id makes each guess costly, and the app refuses weak passphrases, using an estimate of their strength (zxcvbn). The user is told this when choosing one.
- **Changing the passphrase** rewraps the master key and rewrites only `keys.toml`.
- **The master key is never rotated in place.** If a device holding the unlocked key may have been compromised, the vault is re-encrypted into a new vault (see Turning encryption on and off).
- **Remembering the key on a device** is opt-in and off by default:
  - Linux: through the freedesktop Secret Service API, which KWallet, GNOME Keyring and KeePassXC provide. If no provider is available, the option is hidden and the passphrase is asked on every unlock.
  - Android: in the Android Keystore, optionally requiring biometric authentication.
- **In memory,** keys live in `zeroize`-on-drop types and are never logged. Locking the vault, and an optional idle timeout, drop them.

### Linux desktop lifecycle

- New vaults require a zxcvbn score of 4 and a matching passphrase confirmation. The same strength check applies when changing the passphrase. Unlock accepts existing credentials regardless of score.
- The user verifies a separate copy of the recovery key before the app creates the vault. Cancelling verification leaves the folder untouched.
- The keyring entry is scoped to the local vault path and a SHA-256 digest of the wrapped recovery key. Only the master key is stored as the secret. Passphrase changes preserve that entry. Forgetting it removes the local entry for the current path.
- Manual lock and the optional five-minute inactivity timer require a passphrase or recovery key to resume the locked session. The timer is off at launch. Remembered keys can be used when opening a vault, including after restarting the app. A user with access to the unlocked system keyring can therefore regain access.
- Locking stops watching, cancels indexing between files and releases the active vault and workspace. In-flight worker operations release their own keys when they finish. Unsaved buffers remain in process memory (ADR-0010). A session-only identity derived from the master key with HKDF label `vmn-e2ee-1 session identity` prevents restoring them into a replacement vault. The app requires unlocking before closing or switching if drafts remain.

### Inside the core

- Vault selection checks the resolved path before opening or creating a vault. The core rejects `.vibemata/` and its descendants, plus `objects/` and its descendants in encrypted vaults. The desktop can offer to open the enclosing encrypted vault with the user's confirmation. An unrelated folder named `objects` remains usable.

- **A storage backend behind `Vault`** (ADR-0003): `PlainStore` for ordinary vaults and `EncryptedStore` for encrypted ones. Callers keep using `NotePath`, `FolderPath`, `NoteVersion` and `Vault::scan`, and never see object IDs.
- **On unlock,** the backend reads the first 4 KiB of every object and builds the tree, with a map from path to object ID, in memory. A snapshot of this map is saved in the encrypted cache (see Local data) and checked like the index of ADR-0011: by the size and modification time of each object file.
- **Writes** are atomic as in ADR-0003. The temporary file holds ciphertext. A note's version (`NoteVersion`) is a hash of its decrypted content, so a rename alone does not create a conflict.
- **Creating and renaming** check the target name against the in-memory tree; the no-overwrite file operations of ADR-0009 are no longer needed for this. Two devices can still create the same name at the same moment, and this is handled under Conflicts.
- **File watching** (ADR-0006) watches `objects/`. An event names an object. The backend reads its header again and reports changes by path: an object whose name or parent changed is reported as a move.
- **The vault index** (ADR-0011) works on paths and needs no changes.

### Conflicts and damaged trees

Syncthing works on object files, so every case below can happen. None of them hides or loses a note.
- **Conflict copies** look like `<id>.sync-conflict-<date>-<time>-<device>.vmo`. Syncthing inserts the marker before the extension, so the backend recognises the pattern, decrypts the copy and offers it to the conflict resolution flow of the original note (vault format §2), exactly as for plaintext vaults. A concurrent rename and edit ends up in a conflict over the same note, because both change the same object.
- **Two objects with the same name in the same folder:** both are shown, one marked as a duplicate, and the user renames or merges them. Neither is overwritten.
- **Orphans** are objects whose parent folder no longer exists, for example a note added on one device while its folder was deleted on another. They are shown in a virtual folder "Recovered" until moved.
- **Cycles,** which concurrent moves can create (A into B on one device, B into A on another), are broken at a fixed point (the folder with the smallest ID moves to "Recovered") and reported.
- **An object that does not decrypt or does not authenticate** is reported by its object ID and left untouched. The rest of the vault opens normally.

How these are shown (step 2). Each device derives the same view from the same objects, and none of it is written back:
- **Conflict copy of a note or attachment:** shown in its own header's folder, under the name a plaintext vault would give it: `<stem>.sync-conflict-<date>-<time>-<device>.<ext>`. Search and link resolution therefore skip it as they do in plaintext vaults. Renaming a copy turns it into an ordinary note, in a new object, and removes the copy's file. Conflict copies of folders and of the settings object are not shown; they are reported.
- **Duplicates:** the original (not a conflict copy) with the smallest ID keeps the name. The others are shown as `<stem> (duplicate).<ext>`, `<stem> (duplicate 2).<ext>`, … skipping names already taken. A folder and a file with the same name count as duplicates too.
- **"Recovered"** is shown at the top of the vault only while it holds something. If a real folder already has that name, it becomes "Recovered 2", and so on. Nothing can be created in it, and it cannot be renamed or trashed; items are moved out of it.
- **Detecting changes:** an object file is re-read when its size, modification time or inode changed. The inode is needed because a rename keeps the size, and two writes can share a modification time. Atomic writes, this app's and Syncthing's, always create a new inode.

### Local data on trusted devices

Everything the app stores about an encrypted vault outside the vault is encrypted with a key derived from the master key. It cannot be read while the vault is locked:
- the index snapshot (ADR-0011) and the object-tree snapshot;
- workspace state (ADR-0008);
- later, search indexes, embeddings, chat history and AI context (Requirements §4.1, §6);
- these use the same cipher, as one sealed file each (encrypted vault format §7). The key is derived from the master key with its own label, and each file's kind (`index`, `tree`, `state`) is authenticated, so one file cannot be passed off as another. The files are named after the vault folder and their kind, which reveals nothing the vault folder itself does not.

Other plaintext that can reach the disk:
- **Opening an attachment in another app** needs a plaintext copy. It is written to `$XDG_RUNTIME_DIR/vibemata/` on Linux (normally tmpfs, mode `0700`) or to the app's private cache on Android. It is deleted when the vault is locked or the app closes, and the user is warned the first time. Each process uses its own folder there; a folder left behind by a process that crashed is removed by the next one. Changes another app makes to a copy are not saved to the vault.
- **OCR and audio files** (§4) follow the same rule.
- **Unsaved edits** stay in memory only (ADR-0010).

**Encryption at rest for plaintext vaults** (Requirements §6, "local vault locking") is a separate feature. An encrypted vault is also protected at rest, but a plaintext vault does not become encrypted at rest through this ADR.

### Deleting

- Moving a note to the trash moves its object file to the system trash (ADR-0009), so the trash holds ciphertext.
- Restoring it with the desktop's trash tools brings the object back. The note reappears in its folder, or under "Recovered" if that folder is gone.
- Trashing a folder trashes the folder's object and every object below it.

### Turning encryption on and off

- **Never in place.** Encrypting a vault writes a new encrypted vault into a new, empty folder. Decrypting exports into a new folder too. Reasons:
  - Syncthing would otherwise sync a half-converted vault;
  - other devices would keep their plaintext copies;
  - Syncthing's file versioning (`.stversions`) would keep old plaintext versions.
- Before encrypting, the app explains that existing plaintext copies remain on every device that synced the old folder, in Syncthing versions and in backups, and that the user must delete them there. The old folder is never deleted automatically.
- **Export** (Requirements §3): decrypted Markdown and original attachments go to a folder the user chooses, after a warning about plaintext exposure. Encryption stays on for the vault.
- Desktop export uses the unlocked vault’s visible tree, including recovered paths and conflict copies. It requires a new folder outside encrypted vaults and explicit confirmation of the plaintext destination. The user can save pending edits before copying. A failed save stops export.
- The core stages the copy under the selected parent with owner-only permissions and publishes it with an atomic no-replace rename. Unsupported filesystems fail without an overwrite fallback. Detected damage, concurrent changes, cancellation and locking stop the operation before publication. Cancellation is cooperative between files. Staging cleanup is attempted on failure. A crash can leave a hidden plaintext directory in the chosen location.
- **Adding a device:** share the encrypted folder over Syncthing, then open it with the passphrase or recovery key. Nothing is transferred outside Syncthing.

### Recovery

- **`vibemata-recover`:** a small command-line tool, built from a crate that depends only on the core's encryption module. With the vault folder and the passphrase or recovery key, it exports every object to a plaintext folder. It also exports orphans, duplicates and conflict copies, each under a name that shows what it is.
- **A public specification,** `docs/encrypted-vault-format.md`, describes every byte, with test vectors, so that the format can be reimplemented without this code (Requirements §3).
- **Losing both the passphrase and the recovery key loses the vault.** No one can recover it, including the developers. The app says so plainly when encryption is turned on.

### What stays visible to an untrusted device

The app shows this list to the user when encryption is turned on (Requirements §6):
- the number of objects (notes, attachments and folders together, not by kind);
- each object's approximate size, rounded up by the padding;
- modification times, and which objects change together and when. Syncthing needs real modification times to detect changes, so these cannot be hidden;
- that the folder is a Vibemata encrypted vault, and its format version;
- whatever Syncthing itself exposes: device IDs and the IP addresses of devices that connect directly.

## Consequences

- Names, folders and their structure are hidden. A rename or move changes 4 KiB of one object.
- No manifest exists, so ordinary syncing between devices causes no conflicts beyond the ones plaintext vaults have.
- Encrypted vaults cannot be opened or edited in Obsidian, text editors or other apps. That is what encrypted vaults are for; the app says so when encryption is turned on (Requirements §6), and the export covers everything else.
- Opening a vault reads 4 KiB of every object once; later openings check sizes and times, as the index does.
- Syncthing's own "untrusted device" encryption can still be added on top, for example for a NAS. It encrypts the already encrypted objects again, and the extra layer costs little.
- The trash of one device cannot undo a deletion made on another device. This remains for the version-history design (ADR-0002), as it does for plaintext vaults.
- New dependencies in the core, all pure Rust (RustCrypto): `chacha20poly1305`, `argon2`, `hkdf`, `sha2`, `zeroize`, `getrandom`, plus `zxcvbn`. The Linux client uses `secret-service` with its Rust crypto backend on worker threads.
- **Open:**
  - **Deleting or rolling back an object is not detected.** Each object is authenticated on its own. A device with write access to the synced folder could delete an object, or put back an older valid version of it, and the app would not notice. Detecting this needs signed records that devices keep for each other. This is a possible later version of the format, and its absence is stated in the list of what stays visible.
  - Argon2id settings are to be confirmed by measuring them on a low-end Android device.

## Implementation steps

Each step or substep has its own branch.
1. `docs/encrypted-vault-format.md`, with test vectors, and the core's encryption module (objects, keys, STREAM), with fuzz targets for every parser of object headers and `keys.toml` (Requirements §1).
2. The `Vault` storage backend (`EncryptedStore`), the object tree, conflicts, duplicates, orphans and cycles.
3. Encrypted caches and state; plaintext copies of attachments in the runtime folder.
4. Desktop: creating an encrypted vault, unlocking, locking, idle timeout, changing the passphrase, the recovery-key flow and remembering the key.
5. Decrypted export and independent recovery
   1. Desktop decrypted export.
   2. Standalone `vibemata-recover`.
