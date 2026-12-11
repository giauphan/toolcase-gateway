# Six-Domain Security & Protocol Checklist

## 1. `features/auth/` (`api_key.rs`, `middleware.rs`, `handlers.rs`, `page_handlers.rs`, `password_change.rs`)
- `is_protected_api_route` uses segment matching (`has_prefix_segment`) for `/mcp`, `/muse-ai`, `/v1`, `/omniroute/v1`, `/ominroute/v1`, `/jev`, `/jev-ai`, `/api/v1/videos`, `/video/v1`, `/custom`, plus exact `/sse` and dynamic `ModuleKind::Personal` routes classified as `UiRouteKind::NonUi`.
- `extract_session_tokens` iterates all `gw_session` cookies in wire order (`find_valid_session`) so stale subpath cookies ahead of a valid `Path=/` cookie cannot lock out sessions.
- Logout (`revoke_all_request_sessions`) deduplicates and revokes every `gw_session` cookie carried on the request.
- `429 Too Many Requests` login throttle responses include `Retry-After`; JSON messages avoid double-escaping via `serde_json::json!`.

## 2. `features/video/` (`types.rs`, `service.rs`)
- `validate_secure_url` trims and rejects backslashes, spaces, and control characters; parses `https://` via `get(..8)`.
- `secure_url_host` splits authority on `['/', '?', '#']`, rejects `@` userinfo, validates bracketed IPv6 + optional port, and blocks non-public IPv4 (RFC 1918, loopback, link-local, CGNAT `100.64.0.0/10`, `0.0.0.0/8`, benchmark, documentation, multicast, reserved) and IPv4-mapped/compatible IPv6.
- `is_valid_public_hostname` rejects `.localhost`, `.internal`, `.local`, `.localdomain`, single-label hosts, and numeric or `0x...` hex final TLD labels.
- `VideoTaskSubmitRequest` fails closed on invalid JSON, non-array `reference_images`, or entries without a string `url`.

## 3. `features/dashboard/` & `src/routes/dashboard.rs`
- `modules/docs.rs`: escape `desc.version` in HTML, set `X-Frame-Options: DENY` and strict CSP, block control/CRLF chars in `doc_url` redirects, and restrict `read_local_doc_file` to relative paths inside `std::fs::canonicalize()`d module directories.
- `routes/dashboard.rs`: enforce `validate_dashboard_mutation_request` (loopback `Origin` + `Content-Type: application/json`) on `DELETE /api/v1/dashboard/module-db/rows` and HAR config POST routes; return accurate `403`/`415` access log status codes.
- `module_db.rs`, `module_ui.rs`, `modules/docs.rs`: URL-decode query parameters (`url_decode_component`); clamp `module_db` query limits to `1..=500`.
- `module_ui.rs`, `modules/mod.rs`, `modules/upgrade.rs`: use `resolve_module_id`, release `ModuleRegistry` write locks before `ConfigStore`/SQLite updates, persist `enabled` state to SQLite (`set_module_enabled` / `save_module_with_status`), propagate DB failures, and avoid overwriting Rust binaries or `http`/`local-http` modules with `adapter.py`/`run.sh`.
- `modules/testing.rs`: send `"headers": []` (wire `Vec<(String, String)>`) to `stdio-stream` probes, deduplicate JEV OpenRouter credentials against the pool, and check `MuseAccountPool`.
- `muse.rs`, `muse_accounts.rs`, `overview.rs`, `assets/ui/dashboard.js`: mask `ws_url` query secrets in responses while ignoring unchanged `?[credentials masked]` placeholders on save; validate `proxy_url` and case-insensitive URL schemes; allow `proxy_url: ""` to clear account proxies.
- `jev.rs`, `service.rs`, `accounts.rs`: propagate persistence errors (`500` or `persisted: false`), sync `JevAccountPool` OpenRouter credentials, filter control characters, and preserve `export ` prefixes when updating `GW_JEV_API_KEYS` in `.env`.

## 4. `features/mcp/` (`module_tools.rs`, `tools.rs`, `core_tools/handlers.rs`)
- Synthesized `<id>__chat` schema omits `"required": ["prompt"]`, accepts non-empty `prompt` or non-empty `messages` (preferring non-empty `messages` arrays), and returns `McpToolError::InvalidParams` (`-32602`) when both are absent.
- `normalize_module_output` wraps string `result.content` into `[{"type": "text", "text": ...}]`, ignores falsy `error` values (`null`, `false`, `""`, `{}`), and maps truthy error envelopes to `Err(...)`.
- `gateway_set_module_state`, `gateway_install_personal_module`, and `gateway_upgrade_personal_module` resolve IDs, trim `source`/`branch`/`zip_base64`, and persist authoritative state to SQLite.

## 5. `features/proxy/` (`prefix_rewrite.rs`, `service.rs`)
- `rewrite_location_header` checks segment boundaries (`/`, `?`, `#`), strips default `:80`/`:443` upstream origins, and ignores protocol-relative `//...`.
- `rewrite_root_relative` matches CSS `url(...)` case-insensitively.
- `handle_empty_body_forward` handles `HEAD`, `304`, `204`, and `1xx` without body stalls; preserves `Content-Encoding` whenever `Content-Length` is preserved on `HEAD`.
- `read_full_body` enforces `MAX_REWRITE_BODY` upfront and decompresses `gzip`/`deflate` cleanly; `is_rewritable` skips unsupported encodings (`br`, `zstd`) so they stream untouched.

## 6. `features/har/` (`parser.rs`, `storage.rs`, `handler.rs`)
- `parse_plain_cookie_text` strips `cookie:` case-insensitively using `get(..7)`.
- `parse_rest_muse_entry` strips `:port` (keeping non-443 ports) and blocks `@` userinfo before matching `muse.ai`.
- `persist_muse_env` recognizes `export` prefixes, comments, and spaced assignments; quotes/escapes values containing whitespace, `#`, `;`, `'`, `"`, or `\`.
- HAR config responses set `X-Content-Type-Options: nosniff`.
