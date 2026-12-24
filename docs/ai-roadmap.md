# AI settings, OCR and chat roadmap

**Current work — review and save image OCR (phase 4).** Single-image
recognition has merged. Verify the review workflow with plain and encrypted
vaults before starting multi-page PDFs (phase 3). PDF page references and
per-page review follow the renderer.

This is the proposed desktop delivery order. Keep shared logic in the Rust core
so Android can reuse it. Check a box when the work exists and mark a phase
complete after its acceptance checks pass. Update this page when scope or
status changes. Record architectural decisions in the [ADRs](adr/).

## Rules for every phase

- Follow [requirements §§4, 4.1 and 7](../pkm-requirements.md). Editing and
  reading must work offline with all AI features disabled.
- Route requests through the [core network gate](adr/0004-network-gate.md).
  Show which server receives the selected content. Never silently change
  providers, bypass a failed proxy or send data on opening a note.
- Treat documents and model output as untrusted. Never execute instructions
  from them, fetch embedded resources or apply edits without user approval.
- Use [Vault](adr/0003-safe-file-access.md) for vault files. Follow
  [ADR-0012](adr/0012-vault-encryption.md) for encrypted state and temporary
  files. Keep content and secrets out of diagnostics and connection history.

## 1. AI settings and discovery — in progress

**Depends on** the core network gate and per-device settings.

- [x] Add [AI & Models](../README.md#ai-and-model-settings) with network,
  Chat and Document OCR disabled by default.
- [x] Configure one main OpenAI-compatible API base and model ID. Give Chat
  and OCR independent **Use main model** switches. Retain separate profiles
  when switching back to the main model.
- [x] Support a blank API key. Store optional desktop credentials in Secret
  Service and bind them to the endpoint.
- [x] Offer manual model entry and explicit discovery through `GET /models`.
  Leave the choice to the user. Discovery alone cannot confirm vision support.

**Desktop acceptance checks**

- [x] Discover the local model on Basalt over the tailnet with a blank API key.
- [ ] Save and restart. Confirm the model persists without another request.
- [ ] Override OCR, toggle inheritance twice and verify both the override and
  Chat settings survive.
- [ ] Turn networking off and confirm discovery is blocked. Check that
  connection history exposes no credentials.

## 2. Single-image OCR — in progress

**Depends on** phase 1 and a vision-capable endpoint.

- [x] Add a core vision request through the gate. Start with an OpenAI-compatible
  multimodal chat completion and verify the request format against vLLM.
- [x] Let the user select an image, see the destination and start recognition
  with the saved OCR model. Skip model selection during import. If settings
  are missing, link directly to AI & Models.
- [x] Show the Markdown result in memory. Bound input and response sizes,
  keep editing responsive and support cancellation and retry.

**Acceptance check.** Recognize a multilingual image with a heading and list
using both inherited and separate OCR settings. Verify only the selected image
and OCR prompt go to the intended endpoint. A text-only model, timeout or
malformed response must produce a useful error without writing a note or
trying a different model.

## 4. Review and save OCR imports — in progress

**Depends on** phase 2 for images and phase 3 for PDFs.

- [x] Provide editable Markdown and live preview for images.
- [x] Show recognized Markdown tables inline, edit cells and insert rows or columns.
- [ ] Verify headings, lists, tables, formulas, captions and reading order with real scans.
- [x] Choose a note name and folder. Optionally retain and embed the source image. Open it from the saved note.
- [ ] Add PDF source and page references after phase 3.
- [x] Organize imports by folder and optional topic tag. Store ordinary Markdown
  and image attachments that remain usable offline.

**Acceptance check.** Correct an OCR error and save to both plain and encrypted
vaults. Reopen offline and verify the correction, links and attachment choice.
Cancel an import and simulate a filename conflict or failed save. Preserve
existing files and keep unsaved results available for retry while unlocked.

## 3. Multi-page PDFs — planned

**Depends on** phase 2 and a PDF renderer selected for the supported platforms.

- [ ] Render scanned pages locally with bounded memory. Preserve page numbers,
  reading order and each page's recognition status.
- [ ] Show progress, allow cancellation and retry failed pages independently.
  Keep completed pages available for review during the session.
- [ ] Apply the private temporary-file lifecycle in ADR-0012. Stop processing
  on vault lock and release plaintext page data.

**Acceptance check.** Interrupt a multi-page scan, retry a failed middle page
and verify the result has no duplicates or reordered pages. Clearly identify
missing pages. Check cleanup on cancellation, lock, exit and restart after a crash.

## 5. Chat — planned

**Depends on** phase 1 and the request handling introduced in phase 2.
Chat can run with OCR disabled.

- [ ] Add an optional, hideable panel with multi-turn conversations, new chats
  and explicit switching between configured models.
- [ ] Keep history local with deletion controls and vault-appropriate protection.
  Show what history would be sent when switching providers.
- [ ] Save an answer or conversation as Markdown with references on request.

**Acceptance check.** Start a chat without attaching vault content. Switch
providers without silently sending history. Save a response, delete the chat,
restart and verify deletion. Disabling Chat must stop background AI activity.

## 6. Note-aware assistance — planned

**Depends on** phase 5 and explicit context selection.

- [ ] Let users inspect and remove selected notes, passages and documents
  before transmission. Treat excerpts as data.
- [ ] Offer summaries, rewriting, translation and title, tag or link suggestions.
  Review proposed edits before applying them.

**Acceptance check.** Exclude a sensitive passage and verify it is absent from
the request. Reject a rewrite without changing the note. Approve a second
rewrite and verify undo. Detect concurrent changes before applying edits.

## 7. Knowledge-base Q&A and semantic retrieval — planned

**Depends on** phases 5–6, the [vault index](adr/0011-vault-index.md) and
phase 4 for imported document references.

- [ ] Scope retrieval to approved notes, documents, folders, collections or
  an explicitly selected vault. Allow inspection of retrieved excerpts.
- [ ] Combine full-text search with independently configured local or self-hosted
  embeddings. Protect indexes, caches and temporary context on vault lock.
- [ ] Support comparisons and synthesis with clickable citations to notes,
  passages, PDF pages and transcript segments when available. Distinguish
  evidence from interpretation and flag insufficient evidence.

**Acceptance check.** Ask a question whose only answer is outside the approved
scope. Verify the app reports insufficient evidence. Expand scope explicitly,
check that citations open the correct passages and verify that locking or
switching vaults prevents access to the previous vault's context.
