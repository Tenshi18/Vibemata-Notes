# Vibemata Notes (WIP)

A privacy-first, local-first personal knowledge management app for Linux (GTK 4/libadwaita) and Android (Jetpack Compose). It works on a shared Rust core and keeps notes as plain Markdown files.

- Requirements: [pkm-requirements.md](pkm-requirements.md)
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
