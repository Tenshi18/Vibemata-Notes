# Vibemata Notes: working notes for Claude

- Requirements: `pkm-requirements.md`. Decisions: `docs/adr/`. Vault spec: `docs/vault-format.md`. Update the ADRs and the spec when a decision changes.
- Never commit, push, build, test or lint. Give the user the exact commands to run instead.
- Git workflow: nothing is committed to `main` directly.
  - Each piece of work gets its own branch from an up-to-date `main`: `feat/…`, `fix/…` or `docs/…`. Give the `git switch -c` command before the first change.
  - Commit on the branch as steps are verified.
  - When the work is done and tests, clippy and the user's manual check pass, give the merge commands, in this order: `git switch main`, `git pull --ff-only`, `git merge --no-ff <branch>`, `git push`, `git branch -d <branch>`.
  - Write multi-paragraph commit messages with one `-m` per paragraph.
- `crates/vibemata-core` must not depend on GTK or any other UI toolkit. Logic that both clients need belongs in the core.
- All vault file access goes through `vibemata_core::vault::Vault` (ADR-0003). All network access goes through the core network gate (ADR-0004).
- `unsafe_code` is forbidden workspace-wide. Only dedicated FFI crates may relax it.
- GTK code: never hold a `RefCell` borrow across a GTK call that can emit signals.
