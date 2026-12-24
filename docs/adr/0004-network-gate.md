# ADR-0004: A single network egress gate

- Status: Accepted. Implemented for explicit model discovery and single-image OCR on desktop.
- Date: 2026-12-11

## Context

Requirements §7 require:

- Network access off by default, plus a global network-off mode.
- Endpoint allowlists and a private-network-only mode.
- Proxies with no silent direct fallback.
- A user-visible record of outbound connections, with no connection the user has not approved.

These rules can only be enforced if there is a single path out of the app.

## Decision

- The core holds the **only** network client. The UI, AI/OCR/speech features and future plugins all make requests through the gate. Dependency review rejects crates that open their own connections, such as model downloaders.
- **Default deny.** A request is allowed only if all of the following hold:
  - the global network switch is on;
  - the requesting feature is enabled;
  - the destination (scheme, host, port) is on that feature's allowlist.
- **Private-network-only mode** checks the *resolved* addresses, which prevents DNS rebinding. Allowed ranges are:
  - loopback;
  - RFC 1918;
  - 100.64.0.0/10 (Tailscale/CGNAT);
  - fc00::/7 (IPv6 unique local, ULA);
  - link-local, if enabled.
- **Proxy:** when a proxy is configured and fails, the request fails. It never falls back to a direct connection.
- **TLS:**
  - HTTPS uses rustls and the system trust store, plus optional user-pinned certificates for self-hosted servers.
  - Plain HTTP is allowed only per endpoint, after an explicit warning. This is common for llama.cpp or Ollama over Tailscale, where WireGuard already encrypts the link.
- **Connection record:** time, feature, host, port, bytes sent and received, and outcome. It never records paths, query strings, headers, bodies or secrets.

## Consequences

- Network behaviour can be audited in one place, and network-off mode is enforced by construction.
- Third-party SDKs that manage their own HTTP cannot be used directly.

## Desktop AI settings and discovery

Chat and Document OCR start disabled. Each inherits the main provider by default, including its endpoint, model, authentication and transport options. Disabling inheritance restores that feature's separate profile. No feature silently falls back to another profile. The configured API base is the entire allowlist for that feature. It includes the path prefix, which lets a reverse proxy serve multiple APIs.

The only operation in this stage is an explicit test against the selected feature's effective base URL. It uses the switches and fields currently displayed in the dialog. Saving, opening a vault and launching the app make no request. The core appends `/models`, refuses redirects and caps the response at 2 MiB. A returned ID is used only after the user picks it. Manual entry remains available for servers without discovery.

The core uses a fresh blocking reqwest client on a worker thread. In private mode every resolved address must be allowed and the client uses that checked address set. Environment proxies are disabled. An explicit proxy applies unless the user enables bypass on the endpoint. Private mode checks the proxy too and requires a literal destination IP when proxying because a remote proxy controls its own DNS. An optional base64 DER CA certificate replaces system trust roots for that connection. HTTP consent is bound to the exact API base.

The desktop stores a random reference in per-device settings and binds each Secret Service key to a digest of its endpoint. A blank key with no saved credential skips Secret Service and omits the authorization header. Changing the endpoint clears credential reuse and HTTP approval. New credentials are written before the atomic settings update. Replaced credentials are retired after the update succeeds.

The session record keeps up to 30 attempts. Byte counts cover the request and response payloads read by the client, excluding headers and transport overhead. Server error bodies are never displayed or recorded.

## Single-image OCR

Single-image OCR sends an explicit `POST` to `{endpoint}/chat/completions` through the same `Gate`, using only the saved Document OCR provider (either inherited from the main model or its separate profile, never falling back). The request uses OpenAI-compatible multimodal chat completions (`stream: false`) with a single user message containing a fixed OCR prompt and a base64 `image_url` data URI for the selected image.

Inputs are validated by magic bytes (PNG, JPEG, WebP or GIF) and capped at 10 MiB before encoding. Responses are capped at 2 MiB with a 180-second request timeout and cooperative cancellation across DNS lookup, request wait and response reading. Non-200 error bodies are inspected at most up to 16 KiB only to classify into audited static error messages (for example, rejecting a text-only model or missing model ID); no server error text is displayed or recorded.

On desktop, AI & Models and the non-modal Image OCR window share one `Gate` so all discovery and OCR attempts appear in the same connection history. Image bytes and recognized Markdown stay in memory, never touch the vault during recognition, and are cleared when the OCR window closes or an encrypted vault locks.
