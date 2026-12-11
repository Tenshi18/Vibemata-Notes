# ADR-0001: Rust core, GTK 4/libadwaita desktop, Jetpack Compose Android

- Status: Accepted
- Date: 2026-12-11

## Context

Two native clients must work on the same vault with identical behaviour: link resolution, search, front-matter handling, conflict detection and (later) encryption. Requirements §1 make memory safety a priority, and the core is where untrusted input is parsed (Markdown, YAML, imported documents, encrypted containers, server responses).

## Decision

- **`vibemata-core`** (Rust): vault access, Markdown/front-matter parsing, link index and rename maintenance, search, file watching, encryption, the network gate (ADR-0004) and orchestration of AI/OCR/speech requests. It never depends on a UI toolkit.
- **Desktop** (`apps/desktop`): Rust with gtk4-rs and libadwaita; it calls the core directly.
- **Android** (`apps/android`, later): Kotlin and Jetpack Compose. It reaches the core through UniFFI-generated Kotlin bindings in a dedicated FFI crate, cross-compiled with `cargo-ndk`.
- `unsafe_code = "forbid"` is set for the whole workspace. Only dedicated FFI crates may relax it, and they get security review.

## Alternatives considered

- **C++/Qt with a C++ core shared through the NDK**: one language, but the ongoing memory-safety burden falls on the most exposed code, and the JNI glue has to be written by hand.
- **C++/Qt with a Rust core**: two languages on the desktop and a `cxx` bridge to maintain.
- **cxx-qt**: still needs QML plus C++/CMake glue.
- **Slint, iced, egui**: their text editing and accessibility are not yet good enough for a document-centric editor.

## Consequences

- The core and the desktop use one language and one build tool (Cargo), and Android bindings are generated, not hand-written.
- The desktop has a GNOME look, which does not follow the Qt/KDE theme. It runs on Linux only, as required.
- The future rich editor (rendered headings, editable tables) is custom GTK widget work.
- C dependencies remain (GTK, and possibly SQLite). Untrusted input must be parsed in Rust before it reaches them, and those parsers are fuzzed.
- Android developers need a Rust toolchain and the Android NDK.
