//! Server-Sent Events (SSE) session management and scope-isolated streaming adapter for MCP.

use super::protocol::McpScope;
use crate::http::Request;
use std::collections::HashMap;
use std::io::{self, Write};
use std::net::TcpStream;
use std::sync::{mpsc, Mutex, OnceLock};
use std::time::Duration;

const SSE_QUEUE_CAPACITY: usize = 64;
const MAX_SSE_SESSIONS: usize = 256;

#[derive(Clone)]
struct ScopedSseSession {
    scope: McpScope,
    sender: mpsc::SyncSender<String>,
}

/// Outcome of checking or terminating a scoped MCP SSE session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionScopeCheck {
    Matched,
    NotFound,
    ScopeMismatch,
}

static SSE_SESSIONS: OnceLock<Mutex<HashMap<String, ScopedSseSession>>> = OnceLock::new();

fn sessions() -> &'static Mutex<HashMap<String, ScopedSseSession>> {
    SSE_SESSIONS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Registers an active global SSE session sender keyed by `session_id`.
pub fn register_session(session_id: String, sender: mpsc::SyncSender<String>) {
    let _ = register_scoped_session(session_id, McpScope::Global, sender);
}

/// Registers a scope-bound SSE session, enforcing `MAX_SSE_SESSIONS` capacity.
pub fn register_scoped_session(
    session_id: String,
    scope: McpScope,
    sender: mpsc::SyncSender<String>,
) -> bool {
    let Ok(mut lock) = sessions().lock() else {
        return false;
    };
    if !lock.contains_key(&session_id) && lock.len() >= MAX_SSE_SESSIONS {
        return false;
    }
    lock.insert(session_id, ScopedSseSession { scope, sender });
    true
}

/// Removes an active SSE session sender unconditionally.
pub fn remove_session(session_id: &str) {
    if let Ok(mut lock) = sessions().lock() {
        lock.remove(session_id);
    }
}

/// Terminates an active SSE session only if it belongs to `expected_scope`.
pub fn terminate_session_scoped(session_id: &str, expected_scope: &McpScope) -> SessionScopeCheck {
    let Ok(mut lock) = sessions().lock() else {
        return SessionScopeCheck::NotFound;
    };
    match lock.get(session_id) {
        None => SessionScopeCheck::NotFound,
        Some(entry) if &entry.scope != expected_scope => SessionScopeCheck::ScopeMismatch,
        Some(_) => {
            lock.remove(session_id);
            SessionScopeCheck::Matched
        }
    }
}

/// Verifies whether `session_id` exists and is bound to `expected_scope`.
pub fn check_session_scope(session_id: &str, expected_scope: &McpScope) -> SessionScopeCheck {
    let Ok(lock) = sessions().lock() else {
        return SessionScopeCheck::NotFound;
    };
    match lock.get(session_id) {
        None => SessionScopeCheck::NotFound,
        Some(entry) if &entry.scope == expected_scope => SessionScopeCheck::Matched,
        Some(_) => SessionScopeCheck::ScopeMismatch,
    }
}

/// Sends a JSON-RPC message to an active SSE session stream.
pub fn send_to_session(session_id: &str, message: String) -> bool {
    let sender = sessions()
        .lock()
        .ok()
        .and_then(|lock| lock.get(session_id).map(|s| s.sender.clone()));
    let Some(sender) = sender else {
        return false;
    };

    match sender.try_send(message) {
        Ok(()) => true,
        Err(mpsc::TrySendError::Full(_)) | Err(mpsc::TrySendError::Disconnected(_)) => {
            remove_session(session_id);
            false
        }
    }
}

/// Checks whether an active SSE session exists for the given ID.
pub fn has_session(session_id: &str) -> bool {
    sessions()
        .lock()
        .map(|lock| lock.contains_key(session_id))
        .unwrap_or(false)
}

/// Extracts an MCP session ID from request query parameters or `Mcp-Session-Id` header.
pub fn extract_session_id(request: &Request) -> Option<String> {
    if let Some((_, query)) = request.path.split_once('?') {
        for pair in query.split('&') {
            if let Some((k, v)) = pair.split_once('=') {
                if (k.eq_ignore_ascii_case("sessionid") || k.eq_ignore_ascii_case("session_id"))
                    && !v.trim().is_empty()
                {
                    return Some(v.trim().to_string());
                }
            }
        }
    }
    for (k, v) in &request.headers {
        if k.eq_ignore_ascii_case("mcp-session-id") && !v.trim().is_empty() {
            return Some(v.trim().to_string());
        }
    }
    None
}

/// Handles an inbound global SSE connection (`/mcp/sse` or `/sse`).
pub fn handle_sse_stream(client: &mut TcpStream, cors_header: &str) -> io::Result<u16> {
    handle_sse_stream_scoped(client, cors_header, McpScope::Global, "/mcp")
}

/// Handles an inbound scope-isolated SSE connection, announcing `post_endpoint_base?sessionId=<uuid>`.
pub fn handle_sse_stream_scoped(
    client: &mut TcpStream,
    cors_header: &str,
    scope: McpScope,
    post_endpoint_base: &str,
) -> io::Result<u16> {
    let session_id = uuid::Uuid::new_v4().to_string();
    let (tx, rx) = mpsc::sync_channel(SSE_QUEUE_CAPACITY);
    if !register_scoped_session(session_id.clone(), scope, tx) {
        crate::http::write_error(
            client,
            503,
            "Service Unavailable",
            "Maximum concurrent MCP SSE sessions reached",
        )?;
        return Ok(503);
    }

    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nCache-Control: no-cache, no-store, no-transform\r\nX-Content-Type-Options: nosniff\r\nConnection: keep-alive\r\n{cors_header}Access-Control-Allow-Headers: Content-Type, Authorization, X-API-Key, Mcp-Session-Id, MCP-Protocol-Version\r\n\r\n"
    );
    let endpoint_event =
        format!("event: endpoint\r\ndata: {post_endpoint_base}?sessionId={session_id}\r\n\r\n");
    let initial_response = format!("{head}{endpoint_event}");
    if let Err(error) = client
        .write_all(initial_response.as_bytes())
        .and_then(|_| client.flush())
    {
        remove_session(&session_id);
        return Err(error);
    }

    loop {
        match rx.recv_timeout(Duration::from_secs(15)) {
            Ok(msg) => {
                let event = format!("event: message\r\ndata: {msg}\r\n\r\n");
                if client.write_all(event.as_bytes()).is_err() || client.flush().is_err() {
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if client.write_all(b": keep-alive\r\n\r\n").is_err() || client.flush().is_err() {
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    remove_session(&session_id);
    Ok(200)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sse_session_registry_and_scope_isolation() {
        let sid = format!("test-session-{}", uuid::Uuid::new_v4());
        let (tx, rx) = mpsc::sync_channel(SSE_QUEUE_CAPACITY);
        assert!(register_scoped_session(
            sid.clone(),
            McpScope::Module("proxy-guard".to_string()),
            tx
        ));

        assert!(has_session(&sid));
        assert_eq!(
            check_session_scope(&sid, &McpScope::Module("proxy-guard".to_string())),
            SessionScopeCheck::Matched
        );
        assert_eq!(
            check_session_scope(&sid, &McpScope::Global),
            SessionScopeCheck::ScopeMismatch
        );
        assert_eq!(
            check_session_scope(&sid, &McpScope::Module("muse-ai".to_string())),
            SessionScopeCheck::ScopeMismatch
        );
        assert_eq!(
            terminate_session_scoped(&sid, &McpScope::Global),
            SessionScopeCheck::ScopeMismatch
        );
        assert!(has_session(&sid));

        assert!(send_to_session(&sid, "{\"jsonrpc\":\"2.0\"}".to_string()));
        let received = rx.recv_timeout(Duration::from_millis(50)).unwrap();
        assert_eq!(received, "{\"jsonrpc\":\"2.0\"}");

        assert_eq!(
            terminate_session_scoped(&sid, &McpScope::Module("proxy-guard".to_string())),
            SessionScopeCheck::Matched
        );
        assert!(!has_session(&sid));
    }

    #[test]
    fn full_session_queue_is_disconnected_without_blocking() {
        let sid = format!("full-session-{}", uuid::Uuid::new_v4());
        let (tx, _rx) = mpsc::sync_channel(1);
        register_session(sid.clone(), tx);

        assert!(send_to_session(&sid, "first".to_string()));
        assert!(!send_to_session(&sid, "second".to_string()));
        assert!(!has_session(&sid));
    }
}
