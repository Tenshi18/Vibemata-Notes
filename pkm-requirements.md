# Personal Knowledge Management — Product Requirements

A privacy-first, native, local-first personal knowledge management (PKM) system: a second brain for capturing, connecting, organizing and understanding knowledge. It must be more capable than a basic note editor without becoming an all-in-one productivity platform. Users should spend their time working with knowledge, not configuring the application.

All requirements are mandatory unless explicitly marked optional, future or proposed.

## 1. Principles and platforms

- Fully open-source, non-commercial and ethically governed, including any project-provided synchronization components. No paid feature gates, advertising, data monetization, mandatory accounts or vendor lock-in.
- Native Linux desktop application in Rust with GTK 4/libadwaita (gtk4-rs); native Android application in Kotlin/Jetpack Compose. Both share one Rust core library (vault access, parsing, indexing, encryption, networking); Android binds to it through generated bindings. No Electron, WebView-based UI, Tauri web frontend, PWA or browser-based client.
- Prioritize memory safety, especially in native (C/C++) dependencies and FFI boundaries. No `unsafe` Rust outside dedicated, reviewed FFI crates. Require security review, automated memory-safety testing, fuzzing of untrusted input parsers and prompt remediation of vulnerabilities before release.
- Local-first and offline-capable: editing, browsing, linking, searching and organizing knowledge must not require AI or Internet access.
- Both clients must work with the same knowledge base without platform-specific conversions.
- Polished, visually coherent, accessible interface comparable to Obsidian in quality, with native responsiveness, fast startup, smooth scrolling and low resource usage even in large vaults.
- Sensible defaults and immediate usability without plugins or extensive setup. Advanced features, AI, graphs and panels must be independently configurable, hideable and disableable; disabled features must not perform unnecessary background work. Customizable layouts, shortcuts, typography and light/dark themes without making customization a prerequisite.

## 2. Markdown editing and knowledge organization

- User-owned, ordinary Markdown (`.md`) files and attachments in user-selected folders when encryption is disabled. No mandatory proprietary storage or database-only notes. Support external editing and multiple independent vaults.
- One-click switching between Markdown source editing and rendered reading/preview, with a keyboard shortcut on desktop. Preserve reading position, cursor context and unsaved edits when switching.
- Support headings, tables, task lists, code blocks, images, footnotes, mathematical notation, standard relative links and common Markdown extensions. Render content attractively without requiring a web engine.
- Folder navigation, tags, aliases, editable YAML front matter, fast offline full-text search with filters, quick note switching and a command palette.
- Optional wiki-links, link autocomplete, heading/block references, note embeds, backlinks, outgoing links and unlinked mentions. Maintain links when files are renamed or moved.
- Interactive global and local knowledge graphs with search, filters, depth controls and direct note navigation. Graphs must be optional and must not slow down editing when disabled.
- Optional outlines, link previews, bookmarks, saved searches, tabs/split views, templates and daily notes. Support quick capture, note splitting/merging and recovery of accidentally deleted or overwritten notes.
- **Future:** full-fledged native rich editing with visually rendered headings (no visible `#` markers in rich mode), formatting, lists, links, mathematics and editable tables at least comparable to Zettlr. Support cell navigation, row/column insertion, deletion, reordering and alignment. Preserve Markdown fidelity when switching modes; retain raw source editing as an option.
- **Optional future:** visual canvas, filtered views of note properties and a plugin system. Plugins must be explicitly installed, permission-controlled, individually disableable and subject to offline and network restrictions. None should be required for core PKM.

## 3. Portability and migration

- Support bidirectional migration between this application and other PKM tools, particularly Obsidian, Joplin and QOwnNotes. Open compatible existing Markdown vaults directly where possible.
- Provide convenient bulk import/export of entire vaults and selected notes as ordinary Markdown, preserving folder structure, attachments, relative links, tags, aliases, timestamps and portable front matter wherever supported.
- Handle common Obsidian links, embeds and metadata and Joplin Markdown/front-matter exports. Report unsupported constructs, unresolved links and metadata losses instead of silently dropping content.
- Export decrypted Markdown and original attachments from encrypted vaults on explicit user request, without requiring the user to permanently disable encryption. Warn about plaintext exposure. No account, remote service or proprietary tool may be required to recover or export user data.
- Document file formats, encryption formats and recovery procedures publicly. Provide an independently usable recovery/export option. Direct compatibility with another application's encrypted storage format is optional, not a prerequisite for portability.

## 4. Integrated document intelligence

- Built-in PDF and image import, including multi-page scanned PDFs, using vision-language models (VLMs) for OCR, document understanding and conversion into editable Markdown. Preserve headings, lists, tables, formulas, captions and reading order where possible.
- Support local inference and user-configurable self-hosted multimodal OpenAI-compatible APIs, including servers on a home PC reachable over LAN or Tailscale. On-device inference is not required on Android; local inference on capable devices is desirable. No mandatory cloud AI provider. GGUF + mmproj support is optional.
- Independently configure the model, execution mode and endpoint for document OCR/parsing, general text LLM assistance, speech recognition and any semantic retrieval/embedding feature. Allow mixing local and remote execution without changing unrelated settings or silently falling back to another provider.
- Select PDF files, process them, preview and correct structured Markdown, and save notes directly within the client. No external OCR applications, custom scripts or multi-application workflows. Preserve original documents as attachments when requested.
- Organize PDF and other imported sources into user-defined collections or knowledge topics; link source documents and extracted content to notes. Sources and derived notes must remain accessible and usable without AI.
- Provide optional source-grounded questions, summaries, comparisons and synthesis across explicitly selected documents and notes. Cite the source and page or passage where available, allow navigation to the evidence, and distinguish source material from generated interpretation. Clearly report missing or insufficient evidence.
- Provide progress, cancellation, retry and error reporting without blocking normal editing. Preserve original files and completed work on failure. Never silently overwrite existing notes or present incomplete recognition as complete.
- Optional AI assistance: rewriting, translation, suggested titles/tags/links and questions over explicitly selected notes. Review all AI-generated edits before applying them. No unsolicited processing or automatic uploads.

### 4.1. Integrated LLM chat and knowledge-base Q&A

- Provide an optional, native LLM chat panel for conversational assistance and NotebookLM-style research. The panel must be independently configurable, hideable and disableable, with no background AI activity when disabled.
- Allow users to ask questions about a single note, selected notes or documents, folders, collections or the entire vault. Require explicit selection or approval of the context scope; never silently expand it.
- Support multi-turn conversations with context retention, new conversations and direct switching between configured local or self-hosted LLMs from the chat interface.
- Support hybrid retrieval combining full-text and semantic search, with independently configurable local or self-hosted embedding models. Respect the selected vault, context scope and privacy settings.
- Provide source-grounded answers, summaries, comparisons and synthesis with clickable citations to notes, PDF pages, passages and audio transcript segments where available. Distinguish evidence from generated interpretation and clearly indicate insufficient evidence.
- Let users inspect and control the sources and excerpts supplied to the model before transmission, and remove sensitive or irrelevant context. Treat retrieved content as untrusted data rather than instructions.
- Allow individual responses or entire conversations to be saved as ordinary Markdown notes, preserving source references where possible. Require explicit approval before modifying existing notes.
- Store chat history locally, with deletion controls and protection consistent with the vault's opt-in E2EE and local encryption settings. Apply the same protection to retrieval indexes, embeddings, caches and temporary context.
- Respect all network restrictions, endpoint allowlists and offline controls. Never send context to an unapproved provider or silently fall back to a cloud model. Normal PKM functionality must remain fully usable without chat or AI.

## 5. Audio capture and transcription

- Built-in microphone dictation and audio recording, plus importing existing audio files into notes and transcribing them from the client.
- Support local and user-controlled API-based speech recognition independently of the primary text LLM and VLM. Target support for Whisper, GigaAM and Parakeet through appropriate local or self-hosted inference options; do not require all models to run on every device.
- Insert or save editable transcripts as Markdown, optionally retaining the original recording as an attachment. Support multilingual speech, including Russian and English, and preserve the original transcript if AI cleanup is requested.
- Provide explicit recording/transcription controls, visible recording state, progress, cancellation and retry. Never activate the microphone or transmit recordings without user consent.
- **Proposed:** timestamped transcripts with audio seeking, optional speaker labels where supported, and source-grounded summaries of recordings. No mandatory meeting assistant or always-on recording.

## 6. Synchronization, encryption and recovery

- Bidirectional synchronization of notes and attachments through Syncthing, including LAN and Tailscale. No mandatory cloud sync, proprietary sync server or account service.
- Detect external file changes and concurrent edits; provide understandable conflict resolution and recovery without silent data loss. Preserve user data through interruptions, crashes and upgrades.
- E2EE is opt-in and disabled by default. When enabled, protect synchronized content, attachments and sensitive metadata against unauthorized disclosure and undetected tampering. Untrusted storage/relay devices must not have plaintext or decryption keys.
- Support transparent access on authorized devices, safe enabling/disabling of encryption, adding devices, backup and recovery of keys, and independent export of decrypted files. Explain unrecoverable key loss and any metadata that remains exposed.
- Distinguish E2EE for synchronized data from encryption at rest on trusted devices. Provide optional local vault locking/encryption and protect credentials, temporary OCR/audio files, caches, indexes, backups and recovery snapshots consistently with the selected security mode.
- No silent plaintext leakage during encryption transitions, exports, backups or synchronization. Clearly explain that ordinary plaintext Markdown access by external editors and encrypted-at-rest storage are different modes with different privacy properties.
- **Proposed:** configurable local version history, recoverable trash, integrity checks and straightforward full-vault backups with tested restore. Synchronization must not be presented as a substitute for backup.

## 7. Privacy and network control

- Suitable for confidential and non-public documents. No telemetry, analytics, tracking, advertising, automatic crash uploads, remote feature flags, background update checks or unsolicited network requests. Zero phoning home.
- Deny network access by default until the user explicitly enables a network-dependent feature and configures its destination. Provide a global app network-off mode that blocks all application-originated connections, including those from AI features and future plugins, while preserving offline functionality.
- Private-network-only mode, configurable endpoint allowlists, proxy settings and bypass rules, and connection settings suitable for LAN, Tailscale and self-hosted services. Never silently fall back to public services or direct connections when a proxy fails.
- External Syncthing/Tailscale processes remain usable independently of the application network-off mode. Clearly distinguish application controls from system-wide network controls.
- Authenticate and encrypt communication with trusted remote inference endpoints. Explain that a selected inference server receives the content it processes and is within the user's trust boundary. Never send documents, prompts, audio or metadata elsewhere without explicit consent.
- No automatic fetching of remote images, previews, fonts or embedded resources in notes. Provide a user-visible outbound connection record without logging confidential content or secrets.
- Treat imported documents, Markdown, model responses and plugin content as untrusted. Prevent automatic code execution, unauthorized file access, network requests and AI-triggered actions originating from document content. Keep AI assistance read-only unless the user explicitly approves changes.

## 8. Scope and quality boundaries

- Focus on personal knowledge management, document research and note-taking. Do not become an office suite, web browser, project-management platform, social network, cloud service or autonomous agent platform.
- Favor useful defaults and discoverable workflows over excessive configuration. Keep the primary writing and reading interface uncluttered; advanced research and AI tools must remain optional and unobtrusive.
- Prioritize reliability, security, accessibility, portability and responsiveness over feature count. No feature should be mandatory merely because another product has it.
- **Proposed quality requirements:** test large vaults and documents, multilingual search, keyboard navigation, Android accessibility, offline behavior, import/export round trips, concurrent changes and interrupted operations on both platforms. Establish measurable performance targets before release.
