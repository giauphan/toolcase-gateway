//! Domain entities, session cache model, and environment parsing for Muse AI accounts.

use super::cooldown::{AccountQuotaState, PoolCapability};
use super::ledger::AccountVideoWindowStats;
use crate::config::Config;
use sha2::{Digest, Sha256};
use std::time::{Duration, Instant};

pub fn default_base_url() -> String {
    "https://muse.ai".to_string()
}

pub fn default_enabled() -> bool {
    true
}

/// Persisted Muse AI account configuration.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MuseAccount {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub label: String,
    #[serde(default = "default_base_url")]
    pub base_url: String,
    #[serde(default)]
    pub cookie: String,
    #[serde(default)]
    pub ws_url: String,
    #[serde(default)]
    pub vm_id: String,
    #[serde(default)]
    pub access_token: String,
    #[serde(default)]
    pub notary_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy_url: Option<String>,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
}

impl MuseAccount {
    /// Normalizes fields and derives a deterministic account ID and label when omitted.
    pub fn normalized(mut self, index_hint: usize) -> Self {
        self.id = self.id.trim().to_string();
        self.label = self.label.trim().to_string();
        self.base_url = self.base_url.trim().trim_end_matches('/').to_string();
        if self.base_url.is_empty() {
            self.base_url = default_base_url();
        }
        self.cookie = self.cookie.trim().to_string();
        self.ws_url = self.ws_url.trim().to_string();
        self.vm_id = self.vm_id.trim().to_string();
        self.access_token = self.access_token.trim().to_string();
        self.notary_token = self.notary_token.trim().to_string();
        self.proxy_url = self
            .proxy_url
            .take()
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty());

        if self.id.is_empty() {
            self.id = derive_account_id(&self.cookie, &self.access_token, &self.label, index_hint);
        }
        if self.label.is_empty() {
            self.label = format!("muse-{}", index_hint + 1);
        }
        self
    }

    pub fn has_credentials(&self) -> bool {
        !self.cookie.is_empty() || !self.access_token.is_empty()
    }

    /// Produces a per-account `Config` snapshot preserving global gateway defaults.
    pub fn apply_to_config(&self, base: &Config) -> Config {
        let mut out = base.clone();
        if !self.base_url.is_empty() {
            out.museai_base_url = self.base_url.clone();
        }
        out.museai_cookie = self.cookie.clone();
        out.museai_ws_url = self.ws_url.clone();
        out.museai_vm_id = self.vm_id.clone();
        out.museai_access_token = self.access_token.clone();
        out.museai_notary_token = self.notary_token.clone();
        if let Some(ref proxy) = self.proxy_url {
            out.museai_proxy_url = proxy.clone();
        }
        out
    }

    /// Builds a legacy `"default"` pool account from single-account `Config` fields if present.
    pub fn from_config_default(config: &Config) -> Option<Self> {
        if config.museai_cookie.trim().is_empty() && config.museai_access_token.trim().is_empty() {
            return None;
        }
        Some(Self {
            id: "default".to_string(),
            label: "default".to_string(),
            base_url: config.museai_base_url.clone(),
            cookie: config.museai_cookie.clone(),
            ws_url: config.museai_ws_url.clone(),
            vm_id: config.museai_vm_id.clone(),
            access_token: config.museai_access_token.clone(),
            notary_token: config.museai_notary_token.clone(),
            proxy_url: (!config.museai_proxy_url.trim().is_empty())
                .then(|| config.museai_proxy_url.clone()),
            enabled: true,
        })
    }
}

fn derive_account_id(cookie: &str, token: &str, label: &str, index_hint: usize) -> String {
    let seed = if !cookie.is_empty() {
        cookie
    } else if !token.is_empty() {
        token
    } else if !label.is_empty() {
        label
    } else {
        return format!("muse-acc-{}", index_hint + 1);
    };
    let digest = Sha256::digest(seed.as_bytes());
    let mut hex = String::with_capacity(16);
    for b in digest.iter().take(6) {
        use std::fmt::Write;
        let _ = write!(hex, "{b:02x}");
    }
    format!("muse-{hex}")
}

/// Cached session metadata bootstrapped from Muse REST endpoints.
#[derive(Clone, Debug)]
pub struct CachedMuseSession {
    pub ws_url: String,
    pub vm_id: String,
    pub access_token: String,
    pub notary_token: String,
    pub cached_at: Instant,
}

impl CachedMuseSession {
    pub fn is_fresh(&self, ttl_secs: u64) -> bool {
        if ttl_secs == 0 || self.access_token.is_empty() || self.ws_url.is_empty() {
            return false;
        }
        let valid_vm = !self.vm_id.is_empty() && self.vm_id != "." && self.vm_id != "vm-438";
        if !valid_vm {
            return false;
        }
        self.cached_at.elapsed() < Duration::from_secs(ttl_secs)
    }

    pub fn apply_to_config(&self, config: &mut Config) {
        if !self.ws_url.is_empty() {
            config.museai_ws_url = self.ws_url.clone();
        }
        if !self.vm_id.is_empty() {
            config.museai_vm_id = self.vm_id.clone();
        }
        if !self.access_token.is_empty() {
            config.museai_access_token = self.access_token.clone();
        }
        if !self.notary_token.is_empty() {
            config.museai_notary_token = self.notary_token.clone();
        }
    }
}

/// Sanitized account runtime summary safe for API & UI responses.
#[derive(Clone, Debug, serde::Serialize)]
pub struct MuseAccountSummary {
    pub id: String,
    pub label: String,
    pub base_url: String,
    pub ws_url: String,
    pub vm_id: String,
    pub enabled: bool,
    pub has_cookie: bool,
    pub has_access_token: bool,
    pub has_notary_token: bool,
    pub has_proxy: bool,
    pub has_cached_session: bool,
    pub in_flight: usize,
    pub on_cooldown: bool,
    pub cooldown_remaining_secs: u64,
    pub video_eligible: bool,
    pub on_video_cooldown: bool,
    pub video_cooldown_remaining_secs: u64,
    pub video_region_blocked: bool,
    pub clips_7d: u32,
    pub seconds_7d: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_video_slot_at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_video_error: Option<String>,
}

/// Parses `GW_MUSEAI_ACCOUNTS` (JSON array) or `GW_MUSEAI_COOKIES` (newline-separated `label:cookie` or `cookie`).
pub fn parse_muse_accounts_env(json_raw: &str, cookies_raw: &str) -> Vec<MuseAccount> {
    let mut out = Vec::new();
    let trimmed_json = json_raw.trim();
    if !trimmed_json.is_empty() {
        match serde_json::from_str::<Vec<MuseAccount>>(trimmed_json) {
            Ok(parsed) => {
                for (idx, acc) in parsed.into_iter().enumerate() {
                    let norm = acc.normalized(idx);
                    if norm.has_credentials() {
                        out.push(norm);
                    }
                }
            }
            Err(err) => {
                crate::runtime::logger::log_message(
                    "WARN",
                    "museai_accounts",
                    &format!("Failed to parse GW_MUSEAI_ACCOUNTS JSON: {err}"),
                );
            }
        }
    }
    for (idx, line) in cookies_raw
        .split(['\r', '\n'])
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .enumerate()
    {
        let (label, cookie) = parse_labeled_cookie_line(line, out.len() + idx, None);
        let acc = MuseAccount {
            id: String::new(),
            label,
            base_url: default_base_url(),
            cookie,
            ws_url: String::new(),
            vm_id: String::new(),
            access_token: String::new(),
            notary_token: String::new(),
            proxy_url: None,
            enabled: true,
        }
        .normalized(out.len());
        if acc.has_credentials() && !out.iter().any(|existing| existing.id == acc.id) {
            out.push(acc);
        }
    }
    out
}

pub fn parse_labeled_cookie_line(
    line: &str,
    index: usize,
    default_prefix: Option<&str>,
) -> (String, String) {
    if let Some((lbl, val)) = line.split_once(':') {
        let lbl = lbl.trim();
        let val = val.trim();
        if !lbl.is_empty() && !val.is_empty() && !lbl.contains('=') && !lbl.contains(';') {
            return (lbl.to_string(), val.to_string());
        }
    }
    let fallback_label = match default_prefix {
        Some(prefix) => format!("{prefix}-{}", index + 1),
        None => format!("muse-{}", index + 1),
    };
    (fallback_label, line.to_string())
}

impl MuseAccountSummary {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn from_state(
        account: &MuseAccount,
        cached_session: Option<&CachedMuseSession>,
        ttl: u64,
        in_flight: usize,
        quota: &AccountQuotaState,
        window: AccountVideoWindowStats,
        now: Instant,
    ) -> Self {
        let on_cooldown = quota.is_on_global_cooldown(now);
        let remaining = quota.global_remaining_secs(now);
        let on_video_cooldown = quota.is_on_video_cooldown(now);
        let video_remaining = quota.video_remaining_secs(now);
        let video_eligible = account.enabled
            && account.has_credentials()
            && quota.is_eligible_for(PoolCapability::Video, now);

        let fresh_cached = cached_session.filter(|c| c.is_fresh(ttl));
        let effective_vm_id = if !account.vm_id.is_empty() {
            account.vm_id.clone()
        } else {
            fresh_cached.map(|c| c.vm_id.clone()).unwrap_or_default()
        };
        let effective_ws_url = if !account.ws_url.is_empty() {
            account.ws_url.clone()
        } else {
            fresh_cached.map(|c| c.ws_url.clone()).unwrap_or_default()
        };
        Self {
            id: account.id.clone(),
            label: account.label.clone(),
            base_url: account.base_url.clone(),
            ws_url: crate::features::har::safe_ws_url(&effective_ws_url),
            vm_id: effective_vm_id,
            enabled: account.enabled,
            has_cookie: !account.cookie.is_empty(),
            has_access_token: !account.access_token.is_empty()
                || fresh_cached.is_some_and(|c| !c.access_token.is_empty()),
            has_notary_token: !account.notary_token.is_empty()
                || fresh_cached.is_some_and(|c| !c.notary_token.is_empty()),
            has_proxy: account.proxy_url.is_some(),
            has_cached_session: fresh_cached.is_some(),
            in_flight,
            on_cooldown,
            cooldown_remaining_secs: remaining,
            video_eligible,
            on_video_cooldown,
            video_cooldown_remaining_secs: video_remaining,
            video_region_blocked: quota.video_region_blocked,
            clips_7d: window.clips_7d,
            seconds_7d: window.seconds_7d,
            next_video_slot_at: window.next_video_slot_at,
            last_error: quota.last_error.clone(),
            last_video_error: quota.last_video_error.clone(),
        }
    }
}
