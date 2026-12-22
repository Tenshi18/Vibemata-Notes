# Encrypted vault format `vmn-e2ee-1` (draft)

This document describes every byte of an encrypted Vibemata vault, so that the format can be read without the Vibemata code (Requirements §3). The decisions behind it are in ADR-0012. The reference implementation is `crates/vibemata-core/src/crypto/`.

Conventions:
- Every integer is little-endian and unsigned.
- `‖` is concatenation. `a..b` is the byte range from `a` up to, not including, `b`.
- Hex is lowercase.
- Where a reader must refuse something, it reports the object or file as damaged. It never guesses.

## 1. Primitives

| Name | Definition |
|---|---|
| AEAD | XChaCha20-Poly1305: 256-bit key, 192-bit nonce, 128-bit tag after the ciphertext (draft-irtf-cfrg-xchacha). `seal(key, nonce, aad, msg)` returns `ciphertext ‖ tag`, as long as `msg` plus 16 bytes. |
| KDF | HKDF-SHA-256 (RFC 5869) with no salt (a salt of 32 zero bytes) and a 32-byte output. `kdf(ikm, info)` is used below. |
| Password hash | Argon2id, version 0x13 (RFC 9106), 32-byte output. |
| Random | Every key, nonce, salt and ID is drawn from the operating system's secure random number generator. |
| base32 | RFC 4648 alphabet without padding. Object IDs use it in lowercase (`a–z`, `2–7`). Recovery keys use it in uppercase. Bits left over after the last full byte must be zero. |
| Padmé | `padme(L)`: `L` if `L < 2`. Otherwise `E = ⌊log2 L⌋`, `S = ⌊log2 E⌋ + 1`, `mask = 2^(E−S) − 1`, and the result is `(L + mask) & ¬mask`. Examples: 9 → 10, 100 → 104, 1000 → 1024, 65 537 → 67 584. |

## 2. Layout of the vault folder

```
<vault>/
  .vibemata/vault.toml
  .vibemata/keys.toml
  objects/<xx>/<id>.vmo
```

- **`vault.toml`** is plaintext:
  ```toml
  format_version = 1
  encryption = "vmn-e2ee-1"
  ```
  The other vault settings are in the settings object (§5), not here.
- **`keys.toml`** holds the wrapped master key (§3).
- **`objects/`** holds one file for each note, attachment and folder, and one for the settings.
  - The file name is the object ID (§4.1) in base32, plus `.vmo`.
  - The file sits in a subfolder named after the first two characters of its ID.
  - A file named `<id>.sync-conflict-<YYYYMMDD>-<HHMMSS>-<device>.vmo` is a conflict copy made by Syncthing. Its ID is the one before the marker. `<device>` is 7 characters of uppercase base32.
  - Readers ignore other files, such as temporary files of interrupted writes.

## 3. Keys

### 3.1 Master key and derived keys

The master key `MK` is 32 random bytes, created when the vault is created. It is used only as input to the KDF:

| Key | Derivation | Use |
|---|---|---|
| key-wrapping key `KWK` | `kdf(MK, "vmn-e2ee-1 key-wrap")` | Seals each object's file key (§4.2) |
| local key `LK` | `kdf(MK, "vmn-e2ee-1 local")` | Seals what a device keeps about the vault outside it (§7) |

Labels are ASCII strings, used as given. Other labels starting with `vmn-e2ee-1 ` are reserved for later keys.

### 3.2 `keys.toml`

```toml
format = "vmn-keys-1"

[passphrase]
algorithm = "argon2id"
version = 19
memory_kib = 262144
iterations = 3
parallelism = 1
salt = "<16 bytes, hex>"
nonce = "<24 bytes, hex>"
wrapped_key = "<48 bytes, hex>"

[recovery]
nonce = "<24 bytes, hex>"
wrapped_key = "<48 bytes, hex>"
```

- Keys other than these are refused.
- Hex values must be lowercase and of exactly the length shown.

**The passphrase slot.**
1. The passphrase is normalized to Unicode NFC and encoded as UTF-8: `P`.
2. `KEK = Argon2id(P, salt, m = memory_kib, t = iterations, p = parallelism)`.
3. `aad = "vmn-keys-1 passphrase" ‖ u32(19) ‖ u32(memory_kib) ‖ u32(iterations) ‖ u32(parallelism) ‖ salt`. This binds the slot to its settings, so altered settings fail to decrypt rather than weaken anything.
4. `wrapped_key = seal(KEK, nonce, aad, MK)`.

Readers refuse `memory_kib` above 2 097 152 (2 GiB), `iterations` above 64 and `parallelism` above 16. A damaged or hostile file must not exhaust a device. New vaults use 262 144 KiB, 3 iterations and parallelism 1.

**The recovery slot.**
- The recovery key `RK` is 32 random bytes.
- `KEK = kdf(RK, "vmn-keys-1 recovery")`.
- `wrapped_key = seal(KEK, nonce, "vmn-keys-1 recovery", MK)`.

**The recovery key as shown to the user.**
- 52 characters of uppercase base32, in 13 groups of 4 joined by `-`, for example `ABCD-EFGH-…`.
- When reading a typed key, whitespace and `-` are removed and lowercase letters are accepted.

A wrapped key that fails to decrypt means a wrong passphrase or recovery key, or a damaged `keys.toml`. Changing the passphrase rewrites the passphrase slot with a new salt and nonce. The recovery slot stays as it is.

Clients verify the user's recovery copy before committing a new vault. On a passphrase change they recheck the original key file before atomic replacement and reject a detected concurrent change. Passphrase strength checks apply to new credentials only. Device keyring entries, idle timeout settings and lock-session identities are local to the client and add no fields to the synchronized format.

## 4. Objects

### 4.1 Object IDs

- An object ID is 16 random bytes. It is written as 26 characters of lowercase base32.
- The ID of 16 zero bytes (`aaaaaaaaaaaaaaaaaaaaaaaaaa`) is the vault's top folder. The top folder has no object, and no object may have this ID.

### 4.2 Object file

| Offset | Length | Field |
|---|---|---|
| 0 | 6 | Magic `VMNOBJ` (ASCII) |
| 6 | 2 | Format version: `1` |
| 8 | 16 | Object ID |
| 24 | 24 | `wrap_nonce` |
| 48 | 48 | `seal(KWK, wrap_nonce, bytes 0..24, FK)` |
| 96 | 24 | `meta_nonce` |
| 120 | 4072 | `seal(FK, meta_nonce, bytes 0..24, metadata)`, where the metadata plaintext is 4056 bytes (§4.3) |
| 4192 | … | Content (§4.4) |

- `FK`, the file key, is 32 random bytes for each object.
- The header is the first 4192 bytes. It is enough to learn an object's kind, name and parent folder.
- The object ID at offset 8 must equal the ID in the file name. Otherwise the object is refused, so that an object copied under another name is detected.
- A rename or move writes a new header: new `wrap_nonce` and `meta_nonce`, the same `FK`, and new metadata with the same content length and nonce prefix. The bytes from offset 4192 on stay unchanged.
- A change of content writes a new object: a new `FK`, nonces and nonce prefix.

### 4.3 Metadata (4056 bytes of plaintext)

| Offset | Length | Field |
|---|---|---|
| 0 | 1 | Kind: `1` note, `2` attachment, `3` folder, `4` settings |
| 1 | 1 | Flags: `0` |
| 2 | 2 | Name length `n`, at most 255 |
| 4 | 16 | Parent folder's object ID |
| 20 | 8 | Content length `L`, before padding |
| 28 | 19 | STREAM nonce prefix of the content |
| 47 | `n` | Name, UTF-8 |
| 47 + `n` | … | Zero bytes up to 4056 |

Readers refuse:
- an unknown kind, non-zero flags, or a name longer than 255 bytes;
- non-zero bytes after the name;
- a name that is not valid UTF-8;
- a name that is empty (except for settings), is `.` or `..`, or contains `/` or NUL;
- a folder with `L ≠ 0`;
- a settings object with a name, or with a parent other than the top folder;
- an object that is its own parent.

The nonce prefix in the metadata ties the header to one version of the content. An old header combined with newer content does not decrypt.

### 4.4 Content

1. The content of `L` bytes is followed by zero bytes up to `padme(L)` bytes.
2. The padded content is split into segments of 65 536 bytes. Every segment but the last is full. The last has 1 to 65 536 bytes, or 0 bytes if the padded content is empty, in which case it is the only segment.
3. Segment `i`, counting from 0, is sealed under the nonce `prefix ‖ u32(i) ‖ last`, where `prefix` is the 19-byte nonce prefix from the metadata and `last` is the byte `1` for the last segment and `0` otherwise. The AAD is bytes 0..24 of the object.
4. The sealed segments are concatenated.

The object file is therefore exactly `4192 + padme(L) + 16 × max(1, ⌈padme(L) / 65 536⌉)` bytes long. Readers refuse:
- any other length;
- a last segment that does not decrypt with `last = 1`;
- padding bytes that are not zero.

## 5. Folders, settings and the tree

- Each folder is an object of kind 3, with no content.
- The tree is rebuilt by reading every object's header: each object sits in the folder named by its parent ID.
- The settings object (kind 4, empty name, parent = top folder) holds the TOML of the vault's settings (`link_style`, `attachment_folder`, as in vault format §6). A vault has at most one. If there are several, the one with the smallest object ID is used.

The format does not prevent duplicates, orphans or cycles, because devices sync independently. A reader should show them without changing anything on disk, deterministically, so that every device shows the same tree:
- **Effective parent:** an object's parent folder if that folder's object exists (and is not a conflict copy), the top folder for the zero ID, and otherwise the virtual folder `Recovered`.
- **Cycles:** following effective parents from a folder may lead back to it. Then the folder with the smallest ID in the cycle is placed in `Recovered`.
- **Names in one folder:** entries are sorted by (name, conflict copy last, ID). The first entry with each name keeps it. Each other entry gets the first free name of `<stem> (duplicate)<ext>`, `<stem> (duplicate 2)<ext>`, …, where `<ext>` is the name's last `.` and what follows it.
- **Conflict copies** of notes and attachments are shown with Syncthing's marker inserted before the extension of their decrypted name. Conflict copies of folders and of the settings object are not shown.
- **`Recovered`** is placed in the top folder, named `Recovered`, or `Recovered 2`, … if that name is taken there.
- Entries whose name starts with `.` are not shown, nor is anything inside them.

## 6. Test vectors

The inputs below produce the outputs listed. They are generated by `crates/vibemata-core/src/crypto/vectors.rs`. The test `vectors_match_the_specification` keeps them in step with the code.

**Random bytes.** Where a vector needs random bytes, it takes them from the sequence `00 01 02 … ff 00 01 …`, continuing across draws, in this order:
- for an object: `FK` (32), nonce prefix (19), `wrap_nonce` (24), `meta_nonce` (24);
- for `keys.toml`: `MK` (32), `RK` (32), salt (16), passphrase-slot nonce (24), recovery-slot nonce (24).

**Inputs:**
- Master key: `000102…1f`.
- Object ID: `a0a1…af`. A note named `Hello.md` in the top folder, with the content `# Hello\n\nWorld.\n` (16 bytes).
- `keys.toml`: passphrase `correct horse battery staple`, Argon2id with `memory_kib = 64`, `iterations = 1`, `parallelism = 1`. These settings are small for speed and are not for real use.

**Outputs.** Every value below was also reproduced with libsodium and Python's standard library, independently of the Rust code.

| Value | Result |
|---|---|
| `KWK` | `32afdecd53786d33ffaefe0507c33570c18a8afe497f69e976344b98aa07caf2` |
| `FK` | `000102…1f` (first random draw) |
| Object ID, base32 | `ucq2fi5euwtkpkfjvkv2zlnov4` |
| Object path | `objects/uc/ucq2fi5euwtkpkfjvkv2zlnov4.vmo` |
| Object length | 4224 (4192 + 16 content + 16 tag; `padme(16) = 16`) |
| SHA-256 of bytes 120..4192 (sealed metadata) | `2eca3ab05252205597881e16b2414f48687771103ac0d464140138e0fb96b9ff` |
| Bytes 4192..4224 (content segment) | `a4947274428df4d689c6e5b71f50dd080970e76b5b32855e3d1b27144f1101c3` |
| SHA-256 of the whole object | `c775be765a1254dc2df3c1b524f23760426c01e9bd0ae4b1fe44e6a6a3dea270` |
| Recovery key `RK` (`202122…3f`), as shown | `EAQS-EIZE-EUTC-OKBJ-FIVS-YLJO-F4YD-CMRT-GQ2T-MNZY-HE5D-WPB5-HY7Q` |

Object bytes 0..120 (prefix, wrapped file key, metadata nonce):

```
564d4e4f424a0100a0a1a2a3a4a5a6a7a8a9aaabacadaeaf333435363738393a3b3c3d3e3f40414243444546474849
4a03ccd8e61f762153a7e5621459b6c612992302914259149d9445b130756d674b283bfbe62b6edee2232bc673a558a6
f74b4c4d4e4f505152535455565758595a5b5c5d5e5f606162
```

`keys.toml` (the master key here is `000102…1f`, the first random draw):

```toml
format = "vmn-keys-1"

[passphrase]
algorithm = "argon2id"
version = 19
memory_kib = 64
iterations = 1
parallelism = 1
salt = "404142434445464748494a4b4c4d4e4f"
nonce = "505152535455565758595a5b5c5d5e5f6061626364656667"
wrapped_key = "87a87cde48df75c8506a1df8f95dd522747160db8f1412cd93c623b3b2f4abc2c1970889bfe5b24c79b5187777203f1b"

[recovery]
nonce = "68696a6b6c6d6e6f707172737475767778797a7b7c7d7e7f"
wrapped_key = "2ca85e41a1bd3210f73029c4da638d800b2aa7f80b5b89b1d86c28694ceff379fbfa9f65a0779b9da2b51eeb8bfd6913"
```

Local key and a sealed local file (§7) for the same master key. The file has purpose `index` and data `example` (7 bytes), and its nonce is the first random draw, `000102…17`:

| Value | Result |
|---|---|
| `LK` | `763caaa1808390132a373b2702fb17ddbfc2ad7ca72058921016e3794b4ada96` |
| Sealed file | `564d4e4c4f430100000102030405060708090a0b0c0d0e0f10111213141516174b907a28dac6561a6c10173da99c169636240ce97c145a` |

## 7. Local files (not synced)

A device keeps some data about an encrypted vault outside it: the index snapshot, the object-tree snapshot and the workspace state. These files never leave the device and are not needed to read a vault. They are described here so that their protection can be checked.

- **Sealed local file:** `"VMNLOC" ‖ u16(1) ‖ nonce (24) ‖ seal(LK, nonce, bytes 0..8 ‖ purpose, data)`.
  - The purpose is an ASCII label: `index`, `tree` or `state`. A file sealed for one purpose does not open as another.
  - The nonce is random for each write.
- **Where the desktop app keeps them:**
  - `$XDG_CACHE_HOME/vibemata/<vault key>/index.sealed` and `tree.sealed`;
  - `$XDG_STATE_HOME/vibemata/vaults/<vault key>/workspace.sealed`.

  `<vault key>` is the vault folder's name plus a hash of its path. It reveals nothing that the vault folder itself does not.
- **Contents after decryption** are the app's own serializations, which change between versions. A file that does not decrypt, or has an unknown version, is ignored and rebuilt.

## Desktop plaintext export

After unlocking, choose **Vault Encryption → Export Decrypted Copy…** and confirm a new folder in a trusted location. The export follows the [ordinary vault layout](vault-format.md#decrypted-copies) and uses the visible paths resolved by ADR-0012. It creates no key file and does not change the encrypted format. Detected damaged objects stop desktop export. This operation is intended for intact vaults.

Plaintext staging directories named `.vibemata-export-*` exist only under the selected destination parent during normal export. After an interrupted process, inspect that location for unfinished copies. They are outside the protection of the encrypted vault.

## Open questions

- Argon2id defaults are to be measured on a low-end Android device (ADR-0012).
- Detecting deleted or rolled-back objects needs a later version of the format (ADR-0012, Open).
