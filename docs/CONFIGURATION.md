# Configuration Reference

`toolcase-gateway` provides a dual-layer configuration model:
1. **Startup Bootstrapping**: Initial settings are loaded from environment variables and an optional `.env` file (configured via `GW_ENV_FILE`).
2. **Standalone Persistent Storage (`gateway_config.json`)**: Settings managed through the Dashboard UI (`/dashboard`) or management APIs are stored in a standalone, crash-safe JSON file (configured via `GW_CONFIG_FILE`), leaving `.env` untouched.

---

## 1. Configuration Precedence

When the gateway initializes and handles requests, configuration resolves in the following strict order of precedence:

```
[Built-in Defaults]
        ↓ overridden by
[Environment Variables & .env file]
        ↓ overridden by
[Persistent JSON Storage (gateway_config.json)]
        ↓ overridden by
[Live Runtime Dashboard API Mutations]
```

1. **Built-in Defaults**: Hardcoded safe fallbacks in `Config::default()`.
2. **Environment & `.env`**: Read on initial boot.
3. **Persistent Config Store (`gateway_config.json`)**: If the JSON file exists on disk, its defined keys overlay the boot configuration.
4. **Live In-Memory State (`ConfigStore`)**: Changes submitted via `/api/v1/dashboard/config`, `/api/v1/dashboard/muse-config`, `/api/v1/dashboard/modules/config`, `/api/v1/dashboard/modules/position`, or `/api/v1/dashboard/accounts` take effect immediately without process restart and are committed atomically to `gateway_config.json`.

---

## 2. Environment Variables Reference

> [!NOTE]
> Currently, there isn't a dedicated standalone file in the root that only generates the key—the existing `--generate-key` flag is built into the gateway seeder:
> ```bash
> # In 1 command (generates key into .env AND seeds the database):
> python3 scripts/seed_gateway.py --generate-key
> # Or via the shell wrapper:
> ./scripts/seed_gateway.sh --generate-key
> ```

| Variable | Default | Type | Subsystem | Description |
| :--- | :--- | :--- | :--- | :--- |
| `GATEWAY_ENV` | build profile | enum | Core | Runtime mode: `development` or `production` (aliases `dev`/`prod`). CLI `--mode` overrides this. Production fails closed without `GW_ENCRYPTION_KEY`. |
| `GW_ENV` | *(fallback)* | enum | Core | Alias for `GATEWAY_ENV`; lower precedence. |
| `GW_STATE_DIR` | `.gw_state` | path | Core | Working state directory holding SQLite DB (`gateway.db`), job metadata, and dynamic personal modules. |
| `DATABASE_URL` | *(optional)* | string | Storage | Database connection URL. Relative SQLite paths resolve under `GW_STATE_DIR` (default `$GW_STATE_DIR/gateway.db`). |
| `GW_ENCRYPTION_KEY` | *(optional)* | string | Storage | Master key for AES-256-GCM credential envelope encryption in SQLite (`openssl rand -hex 32`). Required in production; legacy plaintext credentials are re-encrypted on startup when set. |
| `GW_CONFIG_FILE` | `gateway_config.json` | path | Core | Path to the dedicated persistent JSON configuration file. |
| `GW_ENV_FILE` | `.env` | path | Core | Path to the environment bootstrap file. |
| `GW_LISTEN_HOST` | `127.0.0.1` | host | Core | Bind IP address. Non-loopback addresses emit a security warning. |
| `GW_LISTEN_PORT` | `28130` | u16 | Core | TCP listen port. |
| `GW_TARGET_HOST` | `127.0.0.1` | host | OmniRoute | Upstream OpenAI-compatible host to proxy requests to. |
| `GW_TARGET_PORT` | `20128` | u16 | OmniRoute | Upstream OpenAI-compatible target port. |
| `GW_DEFAULT_MODEL` | *(empty)* | string | OmniRoute | Default model substituted when client request specifies an unknown model. |
| `GW_FALLBACK_MODELS` | `fail-try` | csv | OmniRoute | Comma-separated candidate models attempted in round-robin on retryable errors. |
| `GW_MAX_CONNECTIONS` | `1024` | usize | Runtime | Concurrent TCP connection cap. Excess connections receive `503`. |
| `GW_MAX_IN_FLIGHT_BYTES` | `67108864` (64 MB) | usize | Runtime | Global concurrent in-flight request body byte budget (`503` when exceeded; minimum 1 MB). |
| `GW_IO_TIMEOUT_SECS` | `120` | u64 | Runtime | Socket read and write timeout in seconds (`0` disables timeout). Inbound HTTP header reading is additionally capped at `min(io_timeout, 15s)` to mitigate Slowloris attacks. |
| `GW_RATE_LIMIT_ENABLED` | `true` | bool | Security | Enables per-client two-tier token-bucket HTTP API rate limiting (`429 Too Many Requests`). |
| `GW_RATE_LIMIT_RPM` | `300` | u32 | Security | Sustained requests per minute per client IP on general API routes (status polling, models, MCP, etc.). |
| `GW_RATE_LIMIT_BURST` | `60` | u32 | Security | Maximum burst capacity per client IP on general API routes. |
| `GW_RATE_LIMIT_GENERATION_RPM` | `30` | u32 | Security | Stricter sustained requests per minute per client IP on expensive `POST` generation endpoints (`/muse-ai/v1/create-image`, `/muse-ai/v1/create-video`, `/muse-ai/v1/chat/completions`, `/v1/chat/completions`, `/v1/images/generations`, `/v1/videos`, `/v1/responses`). |
| `GW_RATE_LIMIT_GENERATION_BURST` | `10` | u32 | Security | Maximum burst capacity per client IP on expensive `POST` generation endpoints. |
| `GW_API_KEY` | *(empty)* | string | Security | Optional API key enabling constant-time `Authorization: Bearer <key>` / `X-API-Key: <key>` authentication on `/muse-ai/*`, `/v1/*`, `/api/v1/videos*`, `/mcp*`, and `/custom/*` (`401 Unauthorized` when missing/invalid). Authenticated Admin UI sessions remain permitted. |
| `GW_API_KEYS` | *(empty)* | csv | Security | Optional comma-separated list of API keys for zero-downtime key rotation (merged with `GW_API_KEY`). |
| `GW_TRUST_LOOPBACK` | `false` | bool | Security | When `true`, allows direct `127.0.0.1` / `::1` API & MCP requests without `GW_API_KEY` **only** when no reverse-proxy headers (`Cf-Connecting-Ip`, `Cf-Ray`, `X-Forwarded-For`, `Forwarded`) are present (`v0.18.1+`). |
| `GW_MCP_MODULE_KEYS` | *(empty)* | csv | MCP Security | Comma/semicolon-separated `module_id:token` pairs granting least-privilege MCP access strictly to `/mcp/<module_id>` (`403 Forbidden` on all other routes, `v0.17.0+`). |
| `GW_MCP_KEY_<MODULE>` | *(empty)* | string | MCP Security | Per-module MCP token shorthand (e.g. `GW_MCP_KEY_PROXY_GUARD`, `GW_MCP_KEY_MUSE_AI`) merged into `ApiKeyGuard` (`v0.17.0+`). |
| `GW_MCP_ALLOWED_ORIGINS` | *(empty)* | csv | MCP Security | Explicit non-loopback browser `Origin` allowlist for Streamable HTTP & SSE MCP endpoints (blocks DNS-rebinding with `403`). |
| `GW_MUSEAI_WS_HEARTBEAT_SECS` | `10` | u64 | Muse AI | Active WebSocket `Ping` interval during Noise CVM renders so residential/carrier-NAT proxies do not drop idle sockets. |
| `GW_MUSEAI_STATIC_PROXY_URL` | *(empty)* | URL | Muse AI | Dedicated unmetered static proxy route for heavy media downloads (`0` bytes metered RESI). |
| `GW_MUSEAI_MEDIA_BYPASS_PROXY` | `true` | bool | Muse AI | Download public CDN attachments and finished media clips direct-first before falling back to proxy. |
| `GW_RETRY_BASE_DELAY_MS` | `100` | u64 | OmniRoute | Base backoff delay in milliseconds before candidate failover. |
| `GW_MAX_RETRY_DELAY_MS` | `5000` | u64 | OmniRoute | Maximum backoff delay cap in milliseconds. |
| `GW_JEV_API_KEYS` | *(empty)* | csv | Jev AI | Comma-separated list of Jev API keys (`sk-glm...`) for account pool rotation. Entries can include optional label prefixes (`label:key` or `label=key`). |
| `GW_JEV_BASE_URL` | `https://jev-ai.org` | URL | Jev AI | Target base URL for the direct Jev Decision API. |
| `GW_JEV_OPENROUTER_BASE_URL` | `https://openrouter.ai` | URL | Jev AI | Upstream base URL for OpenRouter Decisions API (`/api/alpha/decisions`). |
| `GW_JEV_OPENROUTER_API_KEY` | *(empty)* | string | Jev AI | OpenRouter API key (`sk-or-...`) used for Bearer token authentication to OpenRouter decisions (`/api/alpha/decisions`). |
| `GW_JEV_OPENROUTER_API_KEYS` | *(empty)* | csv | Jev AI | Comma-separated OpenRouter API keys (`sk-or-...`) with optional label prefixes for pool rotation. |
| `GW_JEV_OPENROUTER_COOKIE` | *(empty)* | string | Jev AI | Browser session cookie used for OpenRouter decision endpoint authentication when no API key is set. |
| `GW_JEV_OPENROUTER_COOKIES` | *(empty)* | string | Jev AI | Line-separated OpenRouter browser session cookies with optional label prefixes for pool rotation. |
| `GW_JEV_OPENROUTER_MODEL` | `typesafe/jev-1.13` | string | Jev AI | Default decision model identifier routed to OpenRouter. |
| `GW_JEV_OPENROUTER_FALLBACK_MODELS` | `baseten/mammoth-1:free,nace-ai/drex-max` | csv | Jev AI | Comma-separated fallback decision models attempted and round-robined on OpenRouter in Step 3 if primary decision model fails. |
| `GW_JEV_OPENROUTER_ENABLED` | `true` | bool | Jev AI | Flag indicating whether failover to OpenRouter browser provider is enabled. |
| `GW_JEV_CREDIT_COOLDOWN_SECS` | `300` | u64 | Jev AI | Duration in seconds a direct account returning HTTP 402 is demoted before retry. |
| `GW_JEV_ENABLED` | `false` | bool | Jev AI | Flag indicating whether Jev provider routing is active. |
| `GW_JEV_SHADOW_MODE` | `true` | bool | Jev AI | Enables non-blocking shadow routing evaluation for telemetry. |
| `GW_MUSEAI_BASE_URL` | `https://muse.ai` | URL | Muse AI | Base URL for Muse REST APIs and artifact downloads. |
| `GW_MUSEAI_WS_URL` | `wss://hatch.metaaivm.com/v1/noise` | URL | Muse AI | WebSocket endpoint for Noise XX Confidential VM sessions. |
| `GW_MUSEAI_ACCESS_TOKEN` | *(empty)* | string | Muse AI | Bearer access token for Muse CVM authentication. |
| `GW_MUSEAI_NOTARY_TOKEN` | *(empty)* | string | Muse AI | Attestation notary token used during Noise XX handshake. |
| `GW_MUSEAI_VM_ID` | *(empty)* | string | Muse AI | Identifier of the target Confidential VM instance. |
| `GW_MUSEAI_COOKIE` | *(empty)* | string | Muse AI | Session cookie (`hatch_sess=...`) for REST and WebSocket bootstrap. |
| `GW_MUSEAI_ACCOUNTS` | *(empty)* | json | Muse AI | JSON array of Muse account objects (`label`, `cookie`, `base_url`, `ws_url`, `vm_id`, `access_token`, `notary_token`, `proxy_url`, `enabled`) for multi-account round-robin. |
| `GW_MUSEAI_COOKIES` | *(empty)* | lines | Muse AI | Newline-separated Muse session cookies with optional `label:cookie` prefixes for multi-account round-robin. |
| `GW_MUSEAI_MAX_CONCURRENT_PER_ACCOUNT` | `2` | usize | Muse AI | Maximum active concurrent image/video/chat jobs permitted per Muse account/CVM. |
| `GW_MUSEAI_ACCOUNT_COOLDOWN_SECS` | `120` | u64 | Muse AI | Cooldown duration in seconds after an account encounters `401`/`403`/`429`/`502` before rotation retry. |
| `GW_MUSEAI_SESSION_CACHE_TTL_SECS` | `300` | u64 | Muse AI | Duration in seconds to reuse cached Muse REST session metadata (`vm_id`, `ws_url`, `access_token`) per account before re-bootstrapping. |
| `GW_MUSEAI_QUEUE_WORKERS` | `32` | usize | Muse AI | Fixed number of bounded worker threads draining async `create-video` and `create-image` jobs. |
| `GW_MUSEAI_MAX_QUEUE_DEPTH` | `2000` | usize | Muse AI | Maximum queued async Muse image/video jobs before rejecting new submissions with backpressure. |
| `GW_MUSEAI_ROUND_ROBIN_ENABLED` | `true` | bool | Muse AI | Enables multi-account round-robin rotation across active Muse accounts for video, image, and chat traffic (`false` falls back to primary-first failover). |
| `GW_MUSEAI_ROTATION_STRATEGY` | `least_loaded_round_robin` | enum | Muse AI | Account selection policy: `least_loaded_round_robin` (default, prefers idle accounts with tie-breaking cursor) or `round_robin` (strict circular). |
| `GW_MUSEAI_POOL_WAIT_TIMEOUT_SECS` | `180` | u64 | Muse AI | Maximum seconds a queued worker waits for an account slot when all accounts are at `GW_MUSEAI_MAX_CONCURRENT_PER_ACCOUNT`. |
| `GW_MUSEAI_PROXY_URL` | *(empty)* | URL | Muse AI | Optional default HTTP/HTTPS proxy URL (`http://` or `https://`, optional Basic auth) used for both Muse REST requests and Noise WebSocket `CONNECT` tunneling (bypassed for loopback hosts). Use a **US-region** proxy for Muse video generation. |
| `GW_MUSEAI_AUTO_CLEANUP_THREADS` | `true` | bool | Muse AI | Automatically clean up background worker threads after retention expiry. |
| `GW_MUSEAI_THREAD_RETENTION_SECS` | `172800` | u64 | Muse AI | Duration in seconds before inactive worker sessions, video jobs, and media are reclaimed (e.g. `7200` = 2 hours, `172800` = 2 days; `0` = immediate ephemeral deletion). |
| `MUSE_LIVE_VIDEO_PROMPT` | *(built-in prompt)* | string | Muse Video | Default prompt template used when generating videos without explicit prompt. |
| `GW_MUSE_APPROVAL_MODE` | `off` | enum | Muse Sentinel | Approval mode: `off` (fail-closed), `observe` (log only), or `on` (scoped auto-approval). |
| `GW_MUSE_APPROVAL_ALLOWED_DESTINATIONS` | *(empty)* | csv | Muse Sentinel | Comma-separated domain patterns permitted for auto-approval (e.g. `muse.ai`). |
| `GW_MUSE_APPROVAL_ALLOWED_TYPES` | `network` | csv | Muse Sentinel | Decision categories eligible for headless approval (e.g. `network`). |
| `GW_MUSE_APPROVAL_PREFER_ALLOW_ONCE` | `true` | bool | Muse Sentinel | Default to single-decision permission grant. |
| `GW_MUSE_APPROVAL_ALLOW_ALWAYS` | `false` | bool | Muse Sentinel | Allow persistent rule creation for pre-scoped destinations. |
| `GW_MUSE_APPROVAL_MAX_DECISIONS` | `3` | usize | Muse Sentinel | Maximum number of automated decisions allowed per video generation job. |
| `GW_MUSE_APPROVAL_TIMEOUT_SECS` | `30` | u64 | Muse Sentinel | Seconds to wait for an auto-approval decision before timing out. |
| `GW_PRISM_BASE_URL` | `https://prism.openai.com` | URL | Prism | Upstream base URL for dedicated Prism completions. |
| `GW_PRISM_PROJECT_ID` | *(built-in default)* | string | Prism | Default project ID for Prism sessions. |
| `GW_PRISM_DEFAULT_MODEL` | `gpt-5.6-sol` | string | Prism | Default reasoning model for Prism requests. |
| `GW_LOG_DIR` | `logs` | path | Logging | Directory where runtime log files are automatically created and stored. |
| `GW_LOG_FILE` | `gateway.log` | string | Logging | Primary log filename within `GW_LOG_DIR`. |
| `GW_LOG_ENABLED` | `true` | bool | Logging | Persist log entries to disk in `GW_LOG_DIR`. |
| `GW_LOG_DAILY` | `true` | bool | Logging | Enable daily rotating log files (`gateway-YYYY-MM-DD.log`, `error-YYYY-MM-DD.log`, `access-YYYY-MM-DD.log`). |
| `GW_LOG_MAX_SIZE_MB` | `10` | u64 | Logging | Maximum size in megabytes before an active log file is rotated and zipped into a `.zip` archive. Defaults to 10 MB. |
| `GW_LOG_ZIP_ENABLED` | `true` | bool | Logging | Automatically compress rotated log files exceeding the size threshold into standard PKZIP archives. |
| `GW_LOG_MAX_SIZE_BYTES` | *(optional)* | u64 | Logging | Exact byte threshold override for log file rotation and zip compression. |
| `GW_LOG_RETENTION_DAYS` | `2` | u64 | Logging | Days to retain rotated daily log files and archived `.zip` files before automatic daemon cleanup (defaults to 2 days). |
| `GW_LOG_CONSOLE` | `true` | bool | Logging | Mirror formatted log entries to standard error (`stderr`). |
| `GW_UI_AUTH_ENABLED` | `true` | bool | UI Auth | Enforce session cookie authentication on protected UI pages, UI APIs, and module UI paths. Public bootstrap routes (`/login`, `/logout`, `/api/v1/auth/status`, `/api/v1/auth/setup`, `/api/v1/auth/login`, `/gateway-ui/*` assets) remain reachable without a session. |
| `GW_UI_USERNAME` | `admin` | string | UI Auth | Default administrator username when configuring via environment credentials or initial setup. |
| `GW_UI_PASSWORD` | *(empty)* | string | UI Auth | Optional bootstrap UI password from environment (never persisted to `gateway_config.json`). |
| `GW_UI_PASSWORD_HASH` | *(empty)* | string | UI Auth | Optional pre-hashed PBKDF2-HMAC-SHA256 password string (`pbkdf2_sha256$...`). |
| `GW_UI_SESSION_TTL_SECS` | `86400` | u64 | UI Auth | UI session cookie lifetime in seconds (minimum `60`). |
| `GW_UI_COOKIE_SECURE` | `false` | bool | UI Auth | Unconditionally set the `Secure` attribute on UI session cookies. Set `true` for every HTTPS deployment path. |
| `GW_UI_TRUST_PROXY_HEADERS` | `false` | bool | UI Auth | Derive `Secure` from `X-Forwarded-Proto` / `Forwarded` headers and key login rate limits on the forwarded client identity (`Forwarded: for=` / `X-Forwarded-For`). Enable only behind a trusted reverse proxy that strips client-supplied forwarding headers; otherwise the socket peer IP is used. |

### Production Bootstrap and Credential Policy

The runtime mode resolves from `--mode`, then `GATEWAY_ENV`, then `GW_ENV`; otherwise the build profile decides (`development` for debug, `production` for release). Production fails closed at startup when `GW_ENCRYPTION_KEY` is empty; there is no opt-out flag. Credentials persisted as plaintext by older builds are re-encrypted by the SQLite adapter on startup before the gateway serves traffic. See `.env.example` for the inline warning.

### Logging Streams and Format

The gateway writes structured log streams into `GW_LOG_DIR` (`logs/`):
- **`access.log`** (`access-YYYY-MM-DD.log`): Records every handled HTTP request including client IP, HTTP method, sanitized path, final HTTP response status code, and elapsed duration in milliseconds:
  ```text
  [2026-10-24T04:19:34Z] [ACCESS] 127.0.0.1 "POST /v1/responses" 200 45ms
  ```
- **`gateway.log`** (`gateway-YYYY-MM-DD.log`): Comprehensive runtime log combining subsystem events (`gateway_proxy`, `museai_chat`, `museai_video`, `jev_ai`) and mirrored access events:
  ```text
  [2026-10-24T04:19:34Z] [INFO] [gateway_proxy] Routing request /v1/responses to model 'gpt-4o' (candidates: gpt-4o)
  [2026-10-24T04:19:34Z] [INFO] [gateway_proxy] Forwarding request /v1/responses to upstream 127.0.0.1:20128 with model 'gpt-4o' (attempt 1/1)
  [2026-10-24T04:19:34Z] [INFO] [gateway_proxy] Upstream model 'gpt-4o' responded with HTTP 200 OK for path /v1/responses
  [2026-10-24T04:19:34Z] [ACCESS] 127.0.0.1 "POST /v1/responses" 200 45ms
  ```
- **`error.log`** (`error-YYYY-MM-DD.log`): Error stream isolating warnings, upstream failovers, network failures, and 5xx conditions.

---

## 3. Standalone Persistent JSON Storage (`gateway_config.json`)

To prevent process race conditions, credential theft, and corruption of the development `.env` file, the gateway uses a dedicated JSON file (`gateway_config.json`) for dashboard mutations.

### JSON Schema & Example
```json
{
  "target_host": "127.0.0.1",
  "target_port": 20128,
  "fallbacks": [
    "fail-try",
    "gpt-4o"
  ],
  "default_model": "gpt-5.6-sol",
  "io_timeout_secs": 120,
  "jev_api_keys": [
    "sk-glm5-00bc9802bf5fd3545cbd00745429569fa4e871adb0c1d74b",
    "sk-glm5-secondary-backup-token-example"
  ],
  "jev_base_url": "https://jev-ai.org",
  "museai_base_url": "https://muse.ai",
  "museai_ws_url": "wss://hatch.metaaivm.com/v1/noise",
  "museai_vm_id": "vm-29402941",
  "museai_access_token": "sk-secret-bearer-token",
  "museai_notary_token": "notary-secret-token",
  "museai_cookie": "hatch_sess=...; datr=...",
  "default_video_prompt": "A colorful butterfly landing gently on a blooming sunflower, macro video",
  "muse_approval_mode": "on",
  "muse_approval_allowed_types": [
    "network"
  ],
  "muse_approval_allowed_destinations": [
    "muse.ai",
    "api.muse.ai"
  ],
  "muse_approval_prefer_allow_once": true,
  "muse_approval_allow_always": false,
  "muse_approval_max_decisions": 5,
  "muse_approval_timeout_secs": 45,
  "module_positions": {
    "jev": {
      "menu_position": "sidebar",
      "menu_order": 5
    }
  },
  "module_configs": {
    "tiktok-studio": {
      "base_url": "https://www.tiktok.com",
      "enabled": true
    }
  }
}
```

### Atomic File Write Guarantees
1. Changes are written to a temporary sibling file (`.gateway_config.json~tmp`).
2. On Unix platforms, permissions are strictly restricted to `0600` (`-rw-------`), readable only by the process user.
3. The temporary file is atomically swapped over the destination via `std::fs::rename`. This eliminates partial writes or corrupted JSON if the process is terminated mid-write.
4. The `.env` file remains untouched.

---

## 4. Compile-Time Limits

These limits are defined in `src/http.rs` and `src/runtime/` to prevent memory exhaustion and request smuggling:

| Constant | Value | Purpose |
| :--- | :--- | :--- |
| `MAX_HEAD_BYTES` | 64 KB | Maximum allowed byte length for HTTP request and response headers. |
| `MAX_REQUEST_BYTES` | 64 MB | Maximum allowed byte length for HTTP request body payloads. |
| `MAX_REWRITE_WINDOW` | 1 MB | Buffer threshold forcing flush if no line breaks are encountered in SSE streams. |
| `DEFAULT_MAX_IN_FLIGHT_BYTES` | 64 MB | Global gateway admission budget for concurrent payload buffering. |
| `RETRYABLE` | `401, 402, 403, 408, 429, 499, 500, 502, 503, 504, 524` | Upstream HTTP status codes that trigger model failover. |

---

## 5. Dashboard Configuration Guide

Access the interactive dashboard at:
```
http://127.0.0.1:28130/dashboard
```

- **Gateway Configuration**: Adjust upstream OmniRoute host, port, default model, I/O timeout, and fallback model chains.
- **Muse AI Subsystem**: Configure REST and WebSocket endpoints, VM ID, bearer tokens, session cookies, default video prompt, and Sentinel auto-approval rules (or import a DevTools HAR at `/muse-config`). Leaving credential fields blank preserves currently active tokens.
- **Automatic Module UI Configuration & Menu Placement**: Configure any installed or catalog module via `/modules/<id>/config` or from its dynamically generated tab in `/dashboard#provider-settings`, and control its Dashboard menu placement (`providers`, `sidebar`, `studios`, `hidden`) and order (`↑` / `↓`).
- **Provider Account Pool**: View active Jev AI accounts with descriptive labels and masked keys. Paste new keys (comma- or newline-separated) with optional labels (using the dedicated Label input or inline `label:key` / `label=key` syntax) to dynamically expand the round-robin rotation pool without restarting the server. Custom labels persist to standalone JSON configuration.
