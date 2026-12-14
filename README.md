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

### Support the development

The whole project is vibecoded, and I pay $20 a month for Claude Pro to keep it going. If you find it useful, any support is really appreciated.

[![Support the development: card, Apple Pay, Google Pay, BTC or LTC via NakoPay](https://img.shields.io/badge/Card%2FCrypto-NakoPay-orange?style=for-the-badge)](https://www.nakopay.com/l/plink_cmqjyv1dtbc)
