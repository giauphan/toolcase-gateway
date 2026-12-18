//! Capability-scoped cooldown and region-restriction state for Muse AI accounts.
//!
//! Meta Muse enforces a rolling 7-day video generation cap (`HTTP 429` / `"weekly video
//! generation limit"` / `"video limit for the last 7 days"`) and country-bound video blocks
//! (`HTTP 403` / `"not available for the country/region"`) independently of weekly token
//! quota (`HTTP 412`). Accounts blocked on video continue serving Chat and Image requests.

use crate::providers::museai::media::ArtifactWait;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub fn current_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Generation capability requested from the Muse multi-account pool.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum PoolCapability {
    #[default]
    Chat,
    Image,
    Video,
}

impl From<ArtifactWait> for PoolCapability {
    fn from(wait: ArtifactWait) -> Self {
        match wait {
            ArtifactWait::None => Self::Chat,
            ArtifactWait::Image => Self::Image,
            ArtifactWait::Video => Self::Video,
        }
    }
}

/// Target scope when resetting account cooldowns via REST, Dashboard, or MCP.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum CooldownResetScope {
    #[default]
    All,
    Video,
    Global,
    Region,
}

impl CooldownResetScope {
    pub fn parse_strict(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "all" => Some(Self::All),
            "video" | "video_only" => Some(Self::Video),
            "global" | "token" | "account" => Some(Self::Global),
            "region" | "video_region" => Some(Self::Region),
            _ => None,
        }
    }

    pub fn parse(raw: Option<&str>) -> Self {
        raw.and_then(Self::parse_strict).unwrap_or(Self::All)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Video => "video",
            Self::Global => "global",
            Self::Region => "region",
        }
    }
}

/// Durable SQLite representation of per-account quota and region flags.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PersistedQuotaRow {
    pub global_cooldown_until: u64,
    pub video_cooldown_until: u64,
    pub video_region_blocked: bool,
    pub last_global_error: String,
    pub last_video_error: String,
}

/// In-memory + epoch-backed capability quota state for a pooled Muse account.
#[derive(Clone, Debug, Default)]
pub struct AccountQuotaState {
    pub global_cooldown_until: Option<Instant>,
    pub global_cooldown_until_epoch: u64,
    pub video_cooldown_until: Option<Instant>,
    pub video_cooldown_until_epoch: u64,
    pub video_region_blocked: bool,
    pub last_error: Option<String>,
    pub last_video_error: Option<String>,
}

fn truncate_reason(reason: &str) -> String {
    reason.chars().take(240).collect()
}

impl AccountQuotaState {
    pub fn hydrate_from_persisted(
        &mut self,
        row: &PersistedQuotaRow,
        now_inst: Instant,
        now_epoch: u64,
    ) {
        if row.global_cooldown_until > now_epoch {
            let rem = row.global_cooldown_until - now_epoch;
            self.global_cooldown_until = now_inst.checked_add(Duration::from_secs(rem));
            self.global_cooldown_until_epoch = row.global_cooldown_until;
            if !row.last_global_error.is_empty() {
                self.last_error = Some(row.last_global_error.clone());
            }
        }
        if row.video_cooldown_until > now_epoch {
            let rem = row.video_cooldown_until - now_epoch;
            self.video_cooldown_until = now_inst.checked_add(Duration::from_secs(rem));
            self.video_cooldown_until_epoch = row.video_cooldown_until;
            if !row.last_video_error.is_empty() {
                self.last_video_error = Some(row.last_video_error.clone());
            }
        }
        if row.video_region_blocked {
            self.video_region_blocked = true;
            if !row.last_video_error.is_empty() {
                self.last_video_error = Some(row.last_video_error.clone());
            }
        }
    }

    pub fn to_persisted(&self, now_inst: Instant, now_epoch: u64) -> PersistedQuotaRow {
        let global_until = if self.is_on_global_cooldown(now_inst) {
            self.global_cooldown_until_epoch
                .max(now_epoch.saturating_add(self.global_remaining_secs(now_inst)))
        } else {
            0
        };
        let video_until = if self.is_on_video_cooldown(now_inst) {
            self.video_cooldown_until_epoch
                .max(now_epoch.saturating_add(self.video_remaining_secs(now_inst)))
        } else {
            0
        };
        PersistedQuotaRow {
            global_cooldown_until: global_until,
            video_cooldown_until: video_until,
            video_region_blocked: self.video_region_blocked,
            last_global_error: self.last_error.clone().unwrap_or_default(),
            last_video_error: self.last_video_error.clone().unwrap_or_default(),
        }
    }

    pub fn clear_expired(&mut self, now: Instant) {
        if self.global_cooldown_until.is_some_and(|u| u <= now) {
            self.global_cooldown_until = None;
            self.global_cooldown_until_epoch = 0;
        }
        if self.video_cooldown_until.is_some_and(|u| u <= now) {
            self.video_cooldown_until = None;
            self.video_cooldown_until_epoch = 0;
        }
    }

    pub fn is_on_global_cooldown(&self, now: Instant) -> bool {
        self.global_cooldown_until.is_some_and(|until| until > now)
    }

    pub fn is_on_video_cooldown(&self, now: Instant) -> bool {
        self.video_cooldown_until.is_some_and(|until| until > now)
    }

    pub fn is_eligible_for(&self, capability: PoolCapability, now: Instant) -> bool {
        if self.is_on_global_cooldown(now) {
            return false;
        }
        match capability {
            PoolCapability::Chat | PoolCapability::Image => true,
            PoolCapability::Video => !self.video_region_blocked && !self.is_on_video_cooldown(now),
        }
    }

    pub fn global_remaining_secs(&self, now: Instant) -> u64 {
        if !self.is_on_global_cooldown(now) {
            return 0;
        }
        self.global_cooldown_until
            .and_then(|u| u.checked_duration_since(now))
            .map(|d| d.as_secs())
            .unwrap_or(0)
    }

    pub fn video_remaining_secs(&self, now: Instant) -> u64 {
        if !self.is_on_video_cooldown(now) {
            return 0;
        }
        self.video_cooldown_until
            .and_then(|u| u.checked_duration_since(now))
            .map(|d| d.as_secs())
            .unwrap_or(0)
    }

    pub fn mark_global_until(&mut self, until: Instant, now_inst: Instant, reason: &str) {
        let now_epoch = current_unix_secs();
        let rem = until
            .checked_duration_since(now_inst)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        self.global_cooldown_until = Some(until);
        self.global_cooldown_until_epoch = now_epoch.saturating_add(rem);
        self.last_error = Some(truncate_reason(reason));
    }

    pub fn mark_video_for(&mut self, secs: u64, now_inst: Instant, reason: &str) {
        let bounded = secs.clamp(1, 86_400 * 365);
        let until = now_inst
            .checked_add(Duration::from_secs(bounded))
            .unwrap_or(now_inst);
        let now_epoch = current_unix_secs();
        self.video_cooldown_until = Some(until);
        self.video_cooldown_until_epoch = now_epoch.saturating_add(bounded);
        self.last_video_error = Some(truncate_reason(reason));
    }

    pub fn mark_video_region_blocked(&mut self, reason: &str) {
        self.video_region_blocked = true;
        self.last_video_error = Some(truncate_reason(reason));
    }

    pub fn reset(&mut self, scope: CooldownResetScope) {
        match scope {
            CooldownResetScope::All => {
                self.global_cooldown_until = None;
                self.global_cooldown_until_epoch = 0;
                self.video_cooldown_until = None;
                self.video_cooldown_until_epoch = 0;
                self.video_region_blocked = false;
                self.last_error = None;
                self.last_video_error = None;
            }
            CooldownResetScope::Video => {
                self.video_cooldown_until = None;
                self.video_cooldown_until_epoch = 0;
                if !self.video_region_blocked {
                    self.last_video_error = None;
                }
            }
            CooldownResetScope::Global => {
                self.global_cooldown_until = None;
                self.global_cooldown_until_epoch = 0;
                self.last_error = None;
            }
            CooldownResetScope::Region => {
                self.video_region_blocked = false;
                if self.video_cooldown_until.is_none() {
                    self.last_video_error = None;
                }
            }
        }
    }
}
