# UI Route and API Contract Baseline

This document specifies the exact baseline route contracts, JSON request/response shapes, error scenarios, and transport constraints for the Toolcase Gateway management console.

## 1. System UI and Asset Routes

All protected UI page routes require an active `gw_session` cookie when `GW_UI_AUTH_ENABLED=true` (default). Unauthenticated browser navigation redirects (`302`) to `/login`, while unauthenticated UI API requests return `401 Unauthorized`.

| Method | Path | Request Body | Response Content-Type | Status | Description |
|---|---|---|---|---|---|
| `GET`, `HEAD`, `POST` | `/login` | Optional form | `text/html; charset=utf-8` | 200 / 302 | Public login & first-time admin setup page. |
| `GET`, `POST` | `/logout` | None | `text/html` / `application/json` | 200 / 302 | `GET` renders sign-out confirmation form; `POST` revokes current UI session and clears `gw_session` cookie. |
| `GET` | `/api/v1/auth/status` | None | `application/json` | 200 | Public auth status (`auth_enabled`, `authenticated`, `needs_setup`, `username`, `default_username`). `username` is the signed-in administrator and is `null` without a valid session (including every unauthenticated request during first-time setup). `default_username` carries the configured setup default only while `needs_setup` is `true`, and is `null` otherwise. |
| `POST` | `/api/v1/auth/setup` | JSON `{username, password}` | `application/json` | 200 / 400 / 403 / 500 / 503 | Initial admin setup (only allowed when `needs_setup` is true). Invalid inputs (including passwords `< 8` characters) return `400`; existing admin returns `403`; credential storage unavailability returns `503`. Setup may persist the admin account yet return `500` or `503` without issuing a session cookie (for example `session_expired: true`), in which case clients should direct the administrator to sign in rather than retrying setup. |
| `POST` | `/api/v1/auth/login` | JSON `{username, password}` | `application/json` | 200 / 401 / 409 / 429 / 500 / 503 | Authenticates UI administrator and sets `HttpOnly` `gw_session` cookie. Returns `409 Conflict` when initial setup is required (clients should direct the administrator to setup rather than retrying the password), `401` on invalid credentials or when the credentials changed after verification (message `Credentials changed during sign-in; please retry` — clients should retry sign-in), `429` when rate-limited, `500` if persisting the new session fails, and `503` on credential-storage outage or expired initial session. |
| `POST` | `/api/v1/auth/logout` | `{}` | `application/json` | 200 / 500 | Revokes active session and clears `gw_session` cookie. |
| `POST` | `/api/v1/auth/change-password` | JSON `{current_password, new_password}` | `application/json` | 200 / 400 / 401 / 409 / 429 / 500 / 503 | Authenticated credential update & session rotation. Returns `400` on invalid new credentials, `401` on incorrect current password or missing session, `409` on concurrent credential-version conflict (retryable), `429` when the login-attempt limiter denies the request, `500` if committing updated credentials and sessions fails, and `503` on credential-read storage outage. |
| `GET`, `HEAD` | `/dashboard` | None | `text/html; charset=utf-8` | 200 / 302 | Serves single-binary embedded dashboard HTML bootstrapped with security headers. |
| `GET`, `HEAD` | `/gateway-ui/tokens.css` | None | `text/css; charset=utf-8` | 200 | Public shared design-system tokens (surfaces, typography, spacing, radii, motion, focus, skeleton primitives). |
| `GET`, `HEAD` | `/gateway-ui/favicon.svg` | None | `image/svg+xml` | 200 | Public geometric SVG favicon shared across all UI pages. |
| `GET`, `HEAD` | `/gateway-ui/dashboard.css` | None | `text/css; charset=utf-8` | 200 / 404 | Allowlisted self-hosted styling asset built on `tokens.css`. |
| `GET`, `HEAD` | `/gateway-ui/dashboard.js` | None | `application/javascript; charset=utf-8` | 200 / 404 | Allowlisted self-hosted client router and component controller. |
| `GET`, `HEAD` | `/gateway-ui/studio.css`, `studio.js` | None | `text/css` / `application/javascript` | 200 | Public shared shell stylesheet and theme/reveal controller for studios, config, docs, and logout pages. |
| `GET`, `HEAD` | `/gateway-ui/login.css`, `login.js`, `auth.js` | None | `text/css` / `application/javascript` | 200 | Public self-hosted login styling, login controller, and shared session/logout script. |
| `GET` | `/image-template` | None | `text/html; charset=utf-8` | 200 / 302 | Direct URL to dedicated Muse Image Generation Studio. |
| `GET` | `/video-template` | None | `text/html; charset=utf-8` | 200 / 302 | Direct URL to dedicated Muse Video Generation Studio. |
| `GET` | `/muse-config` | None | `text/html; charset=utf-8` | 200 / 302 | Direct URL to Muse HAR Import and Credentials Configuration. |
| `GET` | `/modules/{id}/config` | None | `text/html; charset=utf-8` | 200 / 302 | Schema-driven Module UI Configuration page (supports light/dark theme). |
| `GET` | `/modules/{id}/doc` | None | `text/html; charset=utf-8` | 200 / 302 | Module documentation viewer rendered with unified light/dark prose shell. |

## 2. Dashboard REST Endpoints

### 2.1 Overview (`GET /api/v1/dashboard/overview`)
- **Headers:** None required. Cross-origin permitted via `Access-Control-Allow-Origin: *`.
- **Response Shape (200 OK):**
```json
{
  "config": {
    "target_host": "127.0.0.1",
    "target_port": 20128,
    "default_model": "gpt-5.6-sol",
    "io_timeout_secs": 120,
    "fallbacks": ["fail-try"]
  },
  "providers": {
    "omniroute": { "target_host": "127.0.0.1", "target_port": 20128, "default_model": "gpt-5.6-sol" },
    "jev": { "total_accounts": 1, "accounts": [{ "label": "account-1", "masked_key": "sk-dyn...-999" }] },
    "openrouter_jev": { "enabled": true, "credit_cooldown_secs": 300, "total_accounts": 0, "accounts": [] },
    "museai": { "configured": false, "approval": { "mode": "off", "allowed_destinations": [], "allowed_types": [] } }
  },
  "modules": [
    { "id": "omniroute", "name": "OmniRoute LLM Proxy", "namespace": "/ominroute", "kind": "builtin", "status": "enabled", "capabilities": ["chat_completions", "models"] },
    { "id": "muse", "name": "Muse AI Subsystem", "namespace": "/muse-ai", "kind": "builtin", "status": "enabled", "capabilities": ["chat", "models", "video", "image"] },
    { "id": "jev", "name": "Jev Decision Provider", "namespace": "/jev", "kind": "builtin", "status": "enabled", "capabilities": ["decisions", "models"] }
  ],
  "catalog": [...],
  "mcp": { "status": "enabled", "transports": ["stdio", "sse", "streamable_http"], "tools": [...] }
}
```

### 2.2 Module State (`POST /api/v1/dashboard/modules/state`)
- **Request Shape:**
```json
{ "id": "omniroute", "enabled": true }
```
- **Responses:**
  - `200 OK`: `{"ok": true, "id": "omniroute", "enabled": true}`
  - `400 Bad Request`: invalid JSON or unknown module ID
  - `403 Forbidden`: Cross-origin mutation without matching Host

### 2.3 Module Install (`POST /api/v1/dashboard/modules/install`)
- **Request Shape (Catalog Template):**
```json
{ "id": "cohere-provider" }
```
- **Request Shape (Custom Archive/Repository):**
```json
{
  "source": "https://github.com/example/custom-tool",
  "zip_base64": null,
  "id": "custom-tool",
  "name": "Custom Tool",
  "namespace": "/custom/tool",
  "entrypoint": "run.sh",
  "capabilities": ["chat_completions"]
}
```
- **Responses:**
  - `200 OK`: `{"ok": true, "module": {...}}`
  - `400 Bad Request`: Namespace collision or missing required manifest properties
  - `409 Conflict`: Path collision with reserved system routes

### 2.4 Module Removal (`POST /api/v1/dashboard/modules/remove`)
- **Request Shape:**
```json
{ "id": "custom-tool" }
```
- **Responses:**
  - `200 OK`: `{"ok": true, "message": "Module removed"}`
  - `400 Bad Request`: Built-in modules cannot be uninstalled

### 2.5 Provider Configuration Mutations
- `POST /api/v1/dashboard/config` -> Gateway upstream proxy configuration
- `POST /api/v1/dashboard/muse-config` -> Muse AI subsystem and Sentinel approval policies
- `POST /api/v1/dashboard/jev-config` -> Jev endpoint and OpenRouter failover parameters
- `POST /api/v1/dashboard/accounts` -> Account pool credential ingest (Jev API keys, OpenRouter keys, session cookies)
