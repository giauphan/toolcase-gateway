# Security Model

## Intended deployment

`toolcase-gateway` is a loopback sidecar. It is designed to run on the same host as
the client it serves, reachable only over `127.0.0.1`.

```mermaid
graph TD
    A["Trusted: Local Client / Editor / Agent"] --> B["Trusted: Gateway on 127.0.0.1"]
    B --> C["Dashboard & Runtime Storage (gateway_config.json 0600)"]
    B --> C2["Encrypted SQLite Database (AES-256-GCM Envelope)"]
    B --> MCP["Model Context Protocol (stdio / SSE / Streamable HTTP)"]
    B --> D["External Upstream: OmniRoute / Prism LLM APIs"]
    B --> E["External Upstream: Jev Decision API (Account Pool)"]
    B --> F["External Upstream: Muse AI (Noise CVM & Sentinel)"]
    B --> G["External Modules: Subprocesses & Local Adapters"]
```

**Defense-in-Depth Loopback & Reverse-Proxy Authentication (`v0.17.0` – `v0.18.1`)**:
- Setting `GW_API_KEY` / `GW_API_KEYS` enforces constant-time bearer/header authentication across all API, media, `/custom/*`, and `/mcp*` routes (`401 Unauthorized` when missing).
- Setting `GW_TRUST_LOOPBACK=true` (`v0.18.1+`) permits direct local `127.0.0.1` / `::1` co-processes **only when zero reverse-proxy forwarding headers (`Cf-Connecting-Ip`, `Cf-Ray`, `X-Forwarded-For`, `Forwarded`) are present**, ensuring Cloudflare Tunnel and nginx/Caddy external requests strictly require `GW_API_KEY` or a per-module `GW_MCP_MODULE_KEYS` token.
- Anonymous external access to `/muse-ai/v1/videos/*/content`, `/custom/*`, and media streams is locked by `external_guard.rs` (`v0.17.3+`), while zero-copy `x-gateway-sendfile` validates canonical media roots.

If remote access is required, terminate authentication in a front end (nginx,
Caddy, an authenticating proxy, or an SSH tunnel) and let it forward to the
gateway on loopback.

---

## Trust boundaries

| Boundary | Direction | Assumption |
| :--- | :--- | :--- |
| **Client to gateway** | inbound | Client is local and authorized by OS-level access control. Bytes are parsed defensively; malformed heads or oversized bodies are rejected before allocation. |
| **Dashboard to gateway** | inbound | Web UI and REST API run strictly over loopback. Submissions are strictly validated; secrets are masked on read. |
| **MCP client to gateway** | inbound | MCP stdio, SSE, or Streamable HTTP callers are local agents. Commands are strictly validated against tool definitions. |
| **Gateway to persistent storage** | local disk | Persistent JSON (`gateway_config.json`) is stored locally with atomic replacement and POSIX `0600` permissions (owner read/write only). Stored credentials in SQLite are protected via AES-256-GCM envelope encryption and blind indexing. `.env` is never overwritten. |
| **Gateway to Personal Modules** | local subprocess | Out-of-tree plugins execute in isolated child processes with sanitized environments. Parent process keys and cookies are not passed downstream. |
| **Gateway to OmniRoute / Prism** | outbound | Upstream is reachable over HTTP/HTTPS. Status lines dictate model candidate failover before body streaming begins. Responses are re-framed and tool casing is repaired. |
| **Gateway to Jev Decision API** | outbound | Upstream is reachable over HTTPS. Accounts in `JevAccountPool` rotate across requests. Account errors (`401, 402, 403, 429`) trigger silent failover without exposing raw keys. |
| **Gateway to Muse AI (Noise CVM)** | outbound | Upstream WebSocket connection is authenticated via Noise XX handshake with mutual attestation. Inbound frames are bounded and strictly correlated to thread IDs. |
| **Gateway to Muse Sentinel** | outbound | Headless auto-approvals run only when explicitly pre-authorized (`scoped_auto` / `on`). Off-scope or connector requests fail closed. |
| **Upstream to client** | passthrough | Upstream body content is re-framed and casing is restored, but not semantically sanitized. Clients must treat model output as untrusted text. |

---

## Threats and mitigations

### Request smuggling

Conflicting framing lets an attacker desynchronize a proxy chain.

**Mitigation**: `read_request` rejects duplicate `Content-Length` headers, and rejects
`Content-Length` together with `Transfer-Encoding: chunked`, instead of picking a
winner. `parse_headers` rejects names that are not HTTP tokens, which catches the
`X-Bad : 1` and `Transfer-Encoding : chunked` obfuscations that some parsers
accept.

### Header injection and response splitting

A `CR` or `LF` smuggled through a header value can inject a second response.

**Mitigation**: Header values containing `CR`, `LF`, or `NUL` are rejected on both
the request and the response path. The request target must be printable ASCII
excluding `"` and `\`. Upstream reason phrases are stripped of control
characters.

### Memory exhaustion

**Mitigation**: Heads are capped at `MAX_HEAD_BYTES` (64 KB), request bodies at `MAX_REQUEST_BYTES` (64 MB).
Global admission control (`GW_MAX_IN_FLIGHT_BYTES`, default 64 MB) rejects incoming requests
with HTTP 503 before buffering begins when total in-flight bytes exceed limits.
The response rewrite buffer flushes at the last newline, or at 1 MB if the body contains no
newline at all, so a single unbroken stream cannot grow without bound.

### Thread and descriptor exhaustion (slowloris)

**Mitigation**: `GW_MAX_CONNECTIONS` (default 1024) caps concurrent connections, and
the check happens before worker dispatch, so excess load costs one `503` write
rather than a thread. Inbound HTTP request reading enforces a strict header-read cap of
`min(GW_IO_TIMEOUT_SECS, 15s)` before restoring the full `GW_IO_TIMEOUT_SECS` (default 120s)
for long-lived streaming responses, preventing slow-header clients from holding slots open.

### High-traffic floods & abusive clients (`v0.10.0`)

**Mitigation**: `TrafficRateLimiter` (`src/runtime/rate_limit.rs`) enforces a two-tier per-client
token bucket on inbound HTTP API requests:
- **General tier** (`GW_RATE_LIMIT_RPM=300`, `GW_RATE_LIMIT_BURST=60`) for read/poll/standard API endpoints.
- **Generation tier** (`GW_RATE_LIMIT_GENERATION_RPM=30`, `GW_RATE_LIMIT_GENERATION_BURST=10`) for expensive `POST` image/video/chat generation endpoints, isolated from polling so status checks stay responsive.
- Exceeded budgets return `429 Too Many Requests` with `Retry-After`, `X-RateLimit-Limit`, `X-RateLimit-Remaining: 0`, and `X-RateLimit-Reset`.
- Client tracking is bounded at `4,096` IPs with 64 FNV-1a overflow stripes and full-bucket-only idle eviction so IP-spoofing floods cannot trigger OOM or evict active throttled peers. Forwarded IP headers (`X-Forwarded-For`, `X-Real-IP`) are only honored when `GW_UI_TRUST_PROXY_HEADERS=true` and the direct peer is loopback.

### API authentication & strict input/output contracts (`v0.11.0`)

- **Optional API Key Guard & SSRF Validation**: Setting `GW_API_KEY` or `GW_API_KEYS` enables constant-time `Authorization: Bearer <key>` / `X-API-Key: <key>` verification on `/muse-ai/*`, `/v1/*`, `/omniroute/v1/*`, `/jev*`, `/jev-ai*`, `/video/v1/*`, `/api/v1/videos*`, `/mcp*`, `/sse`, `/custom/*`, and registered personal module API routes (`401 Unauthorized` + `WWW-Authenticate: Bearer` on failure; authenticated Admin UI sessions remain permitted for built-in template pages). Video reference image URLs enforce strict HTTPS public-host validation blocking query/fragment/userinfo authority tricks, loopback/`.localhost`, RFC 1918, CGNAT (`100.64.0.0/10`), link-local, numeric shorthand IPs, and IPv4-mapped IPv6 addresses.
- **MCP Tool Input Schema Validation**: `tools/call` validates `arguments` against each tool's declared JSON Schema (`type`, `required`, `properties`, `enum`, string/number/array bounds, `additionalProperties: false`, max nesting depth `16`, NUL-byte rejection) before execution, returning JSON-RPC `-32602 Invalid params` on violations.
- **Fail-Closed Media Output Contracts & Error Redaction**: Muse image endpoints only report `completed` with a verified image link (rejecting empty URLs, video extensions, or `/muse-ai/v1/videos/` paths), and video endpoints only report `completed` with a verified video link (rejecting image-only extensions or `/muse-ai/v1/images/` paths). Failed responses clear media URLs and redact embedded URL credentials (`://user:pass@`), `Bearer` tokens, and full `Cookie:` header lines.

### Isolated Per-Module MCP & Least-Privilege Token Security (`v0.17.0` – `v0.18.1`)

- **Strict `McpScope::Module(id)` Firewall**: `/mcp/<module_id>` exposes only `<module_id>`'s unprefixed tools and `gateway://modules/<module_id>` resource; invoking `gateway_*` admin tools or sibling module tools/resources fails closed with JSON-RPC `-32602`.
- **Constant-Time Module Keys (`GW_MCP_MODULE_KEYS` / `GW_MCP_KEY_<MOD>`)**: Verified with fixed-iteration bitwise `constant_time_eq` (with folded length XOR). A module-scoped token presented to global `/mcp`, `/api/v1/*`, or another module fails closed with `HTTP 403 Forbidden` even when global `GW_API_KEY` is unset. Headerless `/t/<token>` routes fail closed (`401`) if no keys are configured and are masked as `/t/[MASKED]` in access logs.
- **Cross-Scope SSE `sessionId` Binding & DNS-Rebinding `Origin` Guard**: SSE sessions cannot be posted or deleted across different `McpScope` endpoints (`403 Forbidden`). Browser `Origin` headers on MCP routes allow loopback and `GW_MCP_ALLOWED_ORIGINS` (`403` otherwise), unsupported `MCP-Protocol-Version` headers return `400`, and responses set `Cache-Control: no-store` + `X-Content-Type-Options: nosniff`.

### Credential and header leakage

**Mitigation**: Hop-by-hop headers (`Connection`, `Keep-Alive`, `Proxy-Authenticate`,
`Proxy-Authorization`, `TE`, `Trailer`, `Transfer-Encoding`, `Upgrade`) are
stripped in both directions. `Host` is rewritten to the real upstream.
Bodies, authorization tokens, cookies, and headers are never printed to stdout/stderr.

### Response corruption from rewriting

**Mitigation**: The tool-name rewrite only fires on `"name"` keys whose value matches, case
insensitively, a `"name"` value from the request that contained an uppercase
letter. Non-UTF-8 bodies pass through byte-for-byte. Flushing at newline
boundaries prevents a key/value pair from being split across chunks, which would
otherwise let a partial match escape rewriting. A missed rewrite degrades to
"casing not fixed", never to a corrupted body.

Because rewriting changes body length, `Content-Length` and `ETag` are dropped
and the response is re-framed as chunked. Clients must not rely on the upstream
digest matching.

### Compressed bodies

A gzip or brotli body cannot be rewritten without decompressing it, which would
mean pulling in a dependency and buffering.

**Mitigation**: `Accept-Encoding: identity` is forced upstream and any client
`Accept-Encoding` is dropped. `Content-Encoding` is stripped from the response so
a non-compliant upstream cannot mislabel a plaintext body.

### Supply chain and memory safety

**Mitigation**: Zero async runtimes (`tokio` / `async-std` forbidden) and standard library focus.
`#![forbid(unsafe_code)]` is enforced at both the crate level and in
`Cargo.toml` lints, so no `unsafe` block can be introduced.

---

### Dashboard & Persistent Configuration Security Model

The runtime configuration dashboard at `/dashboard`, standalone UI studios (`/image-template`, `/video-template`, `/muse-config`, `/modules/*/config`, `/modules/*/doc`), mounted module UIs (`/omniroute/dashboard`, `/custom/*/ui`), and UI REST endpoints
(`GET /api/v1/dashboard/overview`, `POST /api/v1/dashboard/accounts`, `POST /api/v1/dashboard/config`, `POST /api/v1/dashboard/muse-config`) are protected by the **UI Authentication Middleware**:

1. **UI-Scoped Authentication & Login (`/login`)**: Enabled by default (`GW_UI_AUTH_ENABLED=true`); setting `GW_UI_AUTH_ENABLED=false` disables the UI session requirement for local development. When enabled, all UI page routes and UI management APIs require a valid `HttpOnly; SameSite=Lax` session cookie (`gw_session`), while non-UI LLM proxy, provider API, and MCP endpoints remain unaffected. For every HTTPS deployment path, set `GW_UI_COOKIE_SECURE=true` so session cookies always carry `Secure`; client-supplied `X-Forwarded-Proto` / `Forwarded` headers are ignored unless `GW_UI_TRUST_PROXY_HEADERS=true` is explicitly enabled behind a trusted proxy that strips client-supplied forwarding headers. Unauthenticated browsers are redirected to `/login` with open-redirect-sanitized `next` targets, and unauthenticated UI API requests fail closed with HTTP `401 Unauthorized`. Passwords are stored exclusively as salted PBKDF2-HMAC-SHA256 digests (`pbkdf2_sha256$...`), session tokens are stored hashed with SHA-256, auth security-state SQLite commits enforce `PRAGMA synchronous = FULL`, and `/api/v1/auth/login` enforces per-client failure rate limiting.
2. **Credential Masking**: All read responses (`GET /api/v1/dashboard/overview`, `GET /muse-ai/v1/config`) mask API keys, tokens, and cookies. Only the first 6 and last 4 characters are exposed (e.g., `sk-glm...d74b`) or `***` for short secrets. Full plaintext credentials are never returned over read endpoints.
2. **Isolated Persistent Storage (`gateway_config.json`)**: Persistent configuration changes are written to a standalone `gateway_config.json` file. The original `.env` file is left untouched. Updates write to a temporary file (`.gateway_config.json~tmp`) and atomically rename it to the target file.
3. **POSIX File Permissions (`0600`)**: On Unix platforms, `gateway_config.json` and temporary staging files are explicitly created with permissions `0600` (read/write by owner only), preventing non-privileged local users from reading stored API keys.
4. **AES-256-GCM Envelope Encryption & Blind Indexing**: Stored credentials in embedded SQLite are protected using AES-256-GCM authenticated encryption. Searchable queries use deterministic HMAC-SHA256 blind indexing (`derive_blind_index`), preventing raw secret exposure in SQLite tables.
5. **Fail-Closed Validation**: Incoming JSON payloads are strictly validated. Unknown providers, empty key arrays, invalid ports, or malformed URLs immediately return HTTP 400 Bad Request.
6. **Deduplication**: Ingesting existing provider API keys via `POST /api/v1/dashboard/accounts` deduplicates keys in memory to prevent rotation pool bloat.

---

### Jev Decision API Multi-Account Security Model

The Jev Decision API subsystem (`/jev/v1/*`, `/jev-ai/v1/*`) provides automated multi-account rotation and failover:

1. **Account Isolation**: Accounts in `JevAccountPool` are rotated per request using thread-safe atomic counters. If an account encounters billing, authorization, or rate exhaustion (`401, 402, 403, 429`), the gateway transparently retries against the next available account.
2. **Secret Non-Leakage**: Upstream account failure details, balances, and internal credentials are not leaked to the downstream client. If all configured accounts are exhausted, a sanitized error is returned.
3. **Idempotency Protection**: When clients supply an `Idempotency-Key` header, it is preserved and forwarded across candidate retries, preventing duplicate downstream billable executions.

---

### Muse Live Generation & Sentinel Headless Approval Security Model

The Muse AI subsystem (`/muse-ai/v1/*`) interacts with remote Confidential VMs and Sentinel approval brokers:

1. **Default Off (Fail-Closed)**:
   The approval subsystem defaults to `mode = "off"`. In this mode, any pending approval emitted by the Muse platform fails fast as HTTP 409 Conflict (`MuseApprovalRequired`), advising manual browser resolution. Modes are:
   - `off`: No auto-approval; fail-closed.
   - `observe`: Logs pending approvals without issuing write decisions.
   - `scoped_auto` (or `on`): Automatically approves only matching, pre-authorized, server-offered decisions.

2. **Strict Session & Thread Correlation**:
   Approvals must match the active Muse session (`thread_id` or `session_scope_id`) and `vm_id`. Cross-thread, cross-VM, or cross-account approvals are rejected and left pending for user action.

3. **Type and Destination Whitelisting**:
   Only explicitly allowed approval types (`GW_MUSE_APPROVAL_ALLOWED_TYPES`, default `"network"`) are eligible. Connector approvals (such as Google Drive access or permission changes) always require manual authorization, even if `connector` is configured. Sensitive actions (e.g., `outgoing_media`, purchases, messaging, credential access) are rejected by default. An explicit `GW_MUSE_APPROVAL_ALLOWED_DESTINATIONS` allowlist is required; an empty allowlist approves nothing.

4. **Server-Offered Decision Constraint**:
   Decisions must be explicitly offered in `decision_options` by the Muse server. `allow_once` is preferred by default (`prefer_allow_once: true`). Persistent grants (`allow_always: true`) require affirmative opt-in and must be present in the server's options.

5. **Mandatory Post-Decision Verification**:
   The coordinator does not treat HTTP 200/204 or a vanished card as success. It explicitly queries Sentinel (`GET /approvals/{id}`) and verifies `status == "approved"`.

6. **Durable Job State & Idempotency**:
   Video generation tasks write durable records under `.gw_state/video_jobs/` prior to upstream submission. Retries using the same `idempotency_key` / `submission_key` return existing job state rather than submitting duplicate paid generation prompts.

7. **Dynamic Rollback**:
   To immediately disable auto-approval without restarting the process:
   - Submit `POST /api/v1/dashboard/muse-config` with `{"approval_mode": "off"}` via the dashboard or curl.
   - Or set `GW_MUSE_APPROVAL_MODE=off` in `gateway_config.json` / system environment.
   All incoming approvals will immediately fail-closed with HTTP 409 Conflict.

8. **Media Path Confinement, Multipart Hardening & SSRF Controls**:
   - **No Server-Side Local File Reads**: Multipart form parsers reject file-path strings in image fields instead of reading from the server filesystem, preventing arbitrary local file exfiltration and `/dev/zero` OOM DoS.
   - **Strict Job ID Validation**: All video/image job IDs and media paths enforce `is_valid_job_id` (`1..=128` ASCII `[A-Za-z0-9_-]`) via `checked_video_media_path` and early request validation, blocking `../` path traversal on both read and write paths.
   - **Attachment SSRF, Magic-Byte Validation & Credential Redaction**: External image URLs must use HTTPS and non-private public hosts (blocking loopback, RFC1918, link-local, CGNAT `100.64.0.0/10`, `.localhost`, `.localdomain`, `.internal`, `.local`, and single-label intranet hostnames). Trusted CDN domains (including `api.telegram.org`, `fbsbx.com`, `cdninstagram.com`, and `googleusercontent.com`) may omit file extensions because downloaded payloads are verified against PNG, JPEG, WebP, and GIF magic bytes before upload. Telegram bot tokens (`/bot<id>:<secret>`) in attachment URLs are redacted to `bot[REDACTED]` prior to job-state persistence, API responses, upstream prompts, and logs. Thread spawn/delete HTTP fallbacks honor configured per-account or global `museai_proxy_url`.
   - **Push Webhook SSRF & HMAC Signing**: Optional `callback_url` notifications accept public HTTPS targets, loopback HTTP/HTTPS endpoints (for co-located clients such as `tg-bot`), and explicitly allowlisted hostnames via `GW_MUSEAI_WEBHOOK_ALLOW_HOSTS` while blocking RFC1918, link-local, cloud metadata (`169.254.169.254`), CGNAT, and non-loopback HTTP destinations. When `callback_secret` or `GW_MUSEAI_WEBHOOK_SECRET` is configured, deliveries include `X-Muse-Timestamp` and an RFC 2104 `X-Muse-Signature-256: sha256=<hex>` signature computed over `<timestamp>.<raw_body>`.
   - **Authenticated Rate-Limit Fairness**: Read-only Muse job status/content/thumbnail polling (`GET`/`HEAD` on `/muse-ai/v1/videos/*` and `/muse-ai/v1/images/*`) bypasses IP rate limits only when authenticated with a valid constant-time `GW_API_KEY` / `GW_API_KEYS`. Per-user generation bucketing (`X-Telegram-User-Id` or `X-End-User-Id`) is honored exclusively for authenticated internal API-key clients (or trusted loopback requests) so unauthenticated callers cannot spoof headers to rotate rate-limit buckets.
   - **Noise Transport Framing Bounds**: Chunked Noise service frame reassembly enforces sequential `chunk_index` verification starting at `0`, consistent `chunk_id`/`total_chunks`, and a 64 MiB assembled payload cap.
   - **Host Header & Masked Credential Hygiene**: Video/image URL synthesis sanitizes `Host` headers and respects `X-Forwarded-Proto`; account updates ignore `?[credentials masked]` placeholders so stored WebSocket credentials cannot be overwritten.

---

## Non-goals

- **Public Internet Gateway**: Designed as a local loopback sidecar. Does not implement public token authentication, tenant billing, or DDoS mitigation.
- **TLS Termination for Downstream Clients**: Downstream clients connect over loopback HTTP/1.1; outbound upstream connections use HTTPS via standard library or blocking client engines.
- **Prompt and Semantic Content Filtering**: Does not inspect or moderate natural language content.
- **General-Purpose Load Balancer**: Multi-account rotation is specifically implemented for provider account limits (e.g. Jev AI credit rotation), not multi-host edge traffic distribution.

---

## Verification

Run the security and framing test suite:

```sh
cargo test                    # framing, header, parsing, and rewrite tests
cargo clippy --all-targets    # lints and contract verification
grep -rn "unsafe" src/        # verify zero unsafe code
```

Key security tests:
- `rejects_conflicting_framing_headers`
- `rejects_header_injection_in_names`
- `rejects_malformed_request_targets`
- `error_body_escapes_message`
- `forces_identity_encoding_upstream`
- `test_atomic_config_persistence_mode_0600`
- `test_mask_key_redaction`
- `test_approval_policy_evaluator`
- `test_secret_encryption_and_decryption_roundtrip`
- `test_sqlite_account_credential_encryption_and_decryption`
- `test_derive_blind_index_deterministic`

---

## Reporting

See [`../SECURITY.md`](../SECURITY.md).
