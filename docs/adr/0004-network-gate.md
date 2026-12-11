# ADR-0004: A single network egress gate

- Status: Accepted (design). No network code exists yet.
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
