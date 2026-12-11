# ADR-0005: Android vault storage access

- Status: **Proposed**. Must be decided before Android work starts.
- Date: 2026-12-11

## Context

On Android, the vault must sit in shared storage so that Syncthing (Syncthing-Fork) and other apps can reach it. The Rust core expects POSIX file paths.

## Options

1. **All-files access (`MANAGE_EXTERNAL_STORAGE`):**
   - Real paths, so the Rust core works unchanged, with fast listing, watching and indexing.
   - Fine for F-Droid builds. Google Play allows it only for approved use cases, and approval for a notes app is uncertain.
2. **Storage Access Framework (SAF), a user-picked tree URI:**
   - Accepted by Google Play and needs no broad permission.
   - Every listing goes through a ContentProvider over inter-process calls, which is slow for vaults with thousands of files.
   - No POSIX paths, so the core needs a storage backend implemented in Kotlin and called through the FFI.
   - Change notifications are limited.
3. **App-private storage:** fast, but Syncthing and other apps cannot reach it. This conflicts with the requirements.

## Recommendation

Use option 1 for the first Android release, which is distributed through F-Droid or GitHub. Keep the storage-backend abstraction from ADR-0003 so that a SAF backend can be added if Google Play distribution becomes a goal.
