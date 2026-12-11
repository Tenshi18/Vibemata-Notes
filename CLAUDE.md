# Vibemata Notes: working notes for Claude

- Requirements: `pkm-requirements.md`. Decisions: `docs/adr/`. Vault spec: `docs/vault-format.md`. Update the ADRs and the spec when a decision changes.
- Never commit, push, build, test or lint. Give the user the exact commands to run instead.
- `crates/vibemata-core` must not depend on GTK or any other UI toolkit. Logic that both clients need belongs in the core.
- All vault file access goes through `vibemata_core::vault::Vault` (ADR-0003). All network access goes through the core network gate (ADR-0004).
- `unsafe_code` is forbidden workspace-wide. Only dedicated FFI crates may relax it.
- GTK code: never hold a `RefCell` borrow across a GTK call that can emit signals.
