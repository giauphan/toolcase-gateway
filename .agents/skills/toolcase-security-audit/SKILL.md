---
name: toolcase-security-audit
description: >-
  Use this skill when auditing, reviewing, or hardening toolcase-gateway across
  auth, video SSRF, dashboard/SQLite, MCP, proxy prefix rewriting, and HAR/.env
  subsystems.
---

# Toolcase Gateway Six-Domain Security & Protocol Audit

Use this skill to verify boundary invariants across `src/features/` and `src/routes/dashboard.rs`. Read [domain-checklist.md](./references/domain-checklist.md) for the complete per-subsystem checklist.

## Core Cross-Cutting Invariants

1. **Checked UTF-8 Slicing**: Never slice untrusted `&str` with raw byte indices like `s[..N]` after only checking `s.len() >= N`. Always use `s.get(..N)` first so multi-byte characters cannot panic.
2. **Case-Insensitive ASCII Scheme Checks**: Validate `http://`, `https://`, `ws://`, and `wss://` with `.get(..N).is_some_and(|p| p.eq_ignore_ascii_case(...))`.
3. **Fail-Closed Parsing & Persistence**: Reject malformed JSON (`400 Bad Request`) instead of defaulting to `{}`; propagate SQLite persistence failures (`500` or explicit `"persisted": false`) rather than discarding `Result` errors.
4. **Lock Ordering**: Never hold `ModuleRegistry` write locks across `ConfigStore` writes or `SQLite` mutations (`ABBA` deadlock prevention).
5. **Credential Redaction Without Overwrite**: When returning masked secrets (such as `safe_ws_url` `?[credentials masked]`) to UI forms, guard both frontend submission and backend update handlers so saving unrelated fields never overwrites real credentials.
