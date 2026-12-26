//! Reusable, zero-external-network VPS Mock Test Layer for `toolcase-gateway`.
//!
//! Provides thread-safe, ephemeral-port (`127.0.0.1:0`), zero-`env::set_var` loopback harnesses:
//! - [`http_upstream`]: Scripted HTTP upstream server with SSRF redirect traps, `429 Retry-After`,
//!   cold-wake `502/503`, and `MAX_BYTES + 1` truncation stream generators.
//! - [`cvm_noise`]: Full `Noise_XX_25519_ChaChaPoly_SHA256` WebSocket CVM responder supporting
//!   multi-cycle 60s SSE `end_body = true` closes, `ServiceFrameKind::Reset`, `Ping`/`Pong`,
//!   and encrypted `/fs/raw/...` MP4 streaming.
//! - [`stdio_module`]: Isolated `stdio-stream` personal module & Gateway router harness testing
//!   MCP JSON-RPC isolation, header sanitization, `x-gateway-sendfile` byte ranges, and `O_NOFOLLOW`
//!   symlink/traversal blocks.

pub mod cvm_noise;
pub mod http_upstream;
pub mod stdio_module;
