//! Muse AI multi-account domain types, capability-scoped cooldowns, 7-day SQLite video ledger,
//! session cache, and round-robin pool facade.

pub mod cooldown;
pub mod ledger;
pub mod pool;
mod pool_mutations;
pub mod selector;
pub mod types;

pub use cooldown::{AccountQuotaState, CooldownResetScope, PersistedQuotaRow, PoolCapability};
pub use ledger::{
    AccountVideoWindowStats, MuseVideoLedger, DEFAULT_7D_FALLBACK_COOLDOWN_SECS,
    MIN_7D_ROLLING_COOLDOWN_SECS, ROLLING_VIDEO_WINDOW_SECS,
};
pub use pool::{MuseAccountLease, MuseAccountPool};
pub use selector::{
    select_account_by_strategy, select_least_loaded_round_robin, AccountCandidate, RotationStrategy,
};
pub use types::{
    parse_labeled_cookie_line, parse_muse_accounts_env, CachedMuseSession, MuseAccount,
    MuseAccountSummary,
};
