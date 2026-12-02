//! Muse AI multi-account domain types, session cache, and round-robin pool facade.

pub mod pool;
pub mod types;

pub use pool::{MuseAccountLease, MuseAccountPool};
pub use types::{
    parse_labeled_cookie_line, parse_muse_accounts_env, CachedMuseSession, MuseAccount,
    MuseAccountSummary,
};
