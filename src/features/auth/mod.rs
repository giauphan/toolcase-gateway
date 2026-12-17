//! UI authentication subsystem: password hashing, session lifecycle, route policy, middleware, and handlers.

pub mod api_key;
mod credentials;
pub mod external_guard;
pub mod handlers;
mod http_helpers;
pub mod middleware;
mod page_handlers;
pub mod password;
mod password_change;
pub mod policy;
mod rate_limit;
pub mod session;
mod session_persistence;
mod types;

pub use api_key::{enforce_api_key, ApiKeyGuard};
pub use handlers::{dispatch_auth_route, dispatch_protected_auth_route};
pub use middleware::{
    enforce_ui_auth, extract_session_token, format_clear_cookie, format_session_cookie,
};
pub use password::{derive_env_password_hash, hash_password, verify_password};
pub use policy::{classify_ui_route, sanitize_next_path, UiRouteKind};
pub use session::UiAuthState;
