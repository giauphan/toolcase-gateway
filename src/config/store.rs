//! Thread-safe runtime application state and configuration store.

use super::hydration::{build_jev_account_pool, build_module_registry, build_muse_account_pool};
use super::persistent::{load_persistent_config, save_persistent_config, PersistentConfig};
use super::types::Config;
use std::collections::HashMap;
use std::ops::{Deref, DerefMut};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, RwLockWriteGuard};
use std::time::Instant;

const ADDON_RESCAN_COOLDOWN_MS: u64 = 5_000;

pub struct ConfigWriteGuard<'a>(RwLockWriteGuard<'a, Arc<Config>>);

impl Deref for ConfigWriteGuard<'_> {
    type Target = Config;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for ConfigWriteGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        Arc::make_mut(&mut self.0)
    }
}

#[derive(Clone)]
pub struct ConfigStore {
    inner: Arc<RwLock<Arc<Config>>>,
    pub env_file: PathBuf,
    pub config_file: PathBuf,
    pub jev_pool: Arc<crate::providers::jev::accounts::JevAccountPool>,
    pub muse_pool: Arc<crate::providers::museai::accounts::MuseAccountPool>,
    pub muse_queue: Arc<crate::providers::museai::queue::MuseJobQueue>,
    pub muse_image_queue: Arc<crate::providers::museai::queue::MuseJobQueue>,
    muse_sync_lock: Arc<Mutex<()>>,
    pending_muse_removals: Arc<Mutex<HashMap<String, u64>>>,
    next_removal_gen: Arc<AtomicU64>,
    admission: Arc<crate::runtime::admission::AdmissionController>,
    rate_limiter: Arc<crate::runtime::rate_limit::TrafficRateLimiter>,
    api_key_guard: Arc<crate::features::auth::ApiKeyGuard>,
    pub module_registry: Arc<RwLock<crate::gateway::modules::ModuleRegistry>>,
    pub storage: Arc<dyn crate::storage::StorageRepository>,
    ui_auth: Arc<crate::features::auth::UiAuthState>,
    started_at: Instant,
    last_addon_rescan_tick_ms: Arc<AtomicU64>,
}

impl ConfigStore {
    pub fn new(config: Config, env_file: PathBuf) -> Self {
        let config_file = if env_file.file_name().map(|n| n == ".env").unwrap_or(false) {
            env_file.with_file_name("gateway_config.json")
        } else {
            env_file.with_extension("config.json")
        };
        Self::new_with_limits_and_config_file(
            config,
            env_file,
            config_file,
            256,
            crate::runtime::admission::DEFAULT_MAX_IN_FLIGHT_BYTES,
        )
    }

    pub fn new_with_limits(
        config: Config,
        env_file: PathBuf,
        max_connections: usize,
        max_in_flight_bytes: usize,
    ) -> Self {
        let config_file = if env_file.file_name().map(|n| n == ".env").unwrap_or(false) {
            env_file.with_file_name("gateway_config.json")
        } else {
            env_file.with_extension("config.json")
        };
        Self::new_with_limits_and_config_file(
            config,
            env_file,
            config_file,
            max_connections,
            max_in_flight_bytes,
        )
    }

    pub fn new_with_limits_and_config_file(
        config: Config,
        env_file: PathBuf,
        config_file: PathBuf,
        max_connections: usize,
        max_in_flight_bytes: usize,
    ) -> Self {
        let state_dir = crate::gateway::installer::get_state_dir();
        let engine = crate::storage::resolve_database_engine(&config_file, &state_dir);
        let storage: Arc<dyn crate::storage::StorageRepository> =
            match crate::storage::SqliteStorage::open(engine, &state_dir) {
                Ok(s) => Arc::new(s),
                Err(e) => {
                    eprintln!(
                        "warning: failed to open sqlite storage at {:?}: {e}; using memory fallback",
                        state_dir
                    );
                    match crate::storage::SqliteStorage::open(
                        crate::storage::DatabaseEngine::Sqlite(PathBuf::from(":memory:")),
                        &state_dir,
                    ) {
                        Ok(mem) => Arc::new(mem),
                        Err(mem_err) => {
                            eprintln!(
                                "warning: in-memory sqlite initialization failed ({mem_err}); using pure-Rust InMemoryFallbackStorage"
                            );
                            Arc::new(crate::storage::InMemoryFallbackStorage::default())
                        }
                    }
                }
            };

        Self::new_with_limits_config_file_and_storage(
            config,
            env_file,
            config_file,
            max_connections,
            max_in_flight_bytes,
            storage,
        )
    }

    pub fn new_with_limits_config_file_and_storage(
        config: Config,
        env_file: PathBuf,
        config_file: PathBuf,
        max_connections: usize,
        max_in_flight_bytes: usize,
        storage: Arc<dyn crate::storage::StorageRepository>,
    ) -> Self {
        let persistent = load_persistent_config(&config_file);
        let pool = build_jev_account_pool(&config, persistent.as_ref());
        let muse_pool = build_muse_account_pool(&config, persistent.as_ref(), storage.as_ref());
        crate::providers::museai::threads::register_cleanup_account_pool(&muse_pool);
        let muse_queue = Arc::new(
            crate::providers::museai::queue::MuseJobQueue::new_recoverable(
                config.museai_queue_workers,
                config.museai_max_queue_depth,
            ),
        );
        let muse_image_queue = Arc::new(
            crate::providers::museai::queue::MuseJobQueue::new_recoverable(
                config.museai_queue_workers,
                config.museai_max_queue_depth,
            ),
        );
        let state_dir = crate::gateway::installer::get_state_dir();
        let reg = build_module_registry(storage.as_ref(), &state_dir, persistent.as_ref());

        Self {
            inner: Arc::new(RwLock::new(Arc::new(config))),
            env_file,
            config_file,
            jev_pool: pool,
            muse_pool,
            muse_queue,
            muse_image_queue,
            muse_sync_lock: Arc::new(Mutex::new(())),
            pending_muse_removals: Arc::new(Mutex::new(HashMap::new())),
            next_removal_gen: Arc::new(AtomicU64::new(1)),
            admission: Arc::new(crate::runtime::admission::AdmissionController::new(
                max_connections,
                max_in_flight_bytes,
            )),
            rate_limiter: Arc::new(crate::runtime::rate_limit::TrafficRateLimiter::new(
                crate::runtime::rate_limit::RateLimitConfig::default(),
            )),
            api_key_guard: Arc::new(crate::features::auth::ApiKeyGuard::default()),
            module_registry: Arc::new(RwLock::new(reg)),
            ui_auth: Arc::new(crate::features::auth::UiAuthState::new(storage.clone())),
            storage,
            started_at: Instant::now(),
            last_addon_rescan_tick_ms: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn ui_auth(&self) -> Arc<crate::features::auth::UiAuthState> {
        self.ui_auth.clone()
    }

    pub fn storage(&self) -> Arc<dyn crate::storage::StorageRepository> {
        self.storage.clone()
    }

    pub fn with_storage(mut self, storage: Arc<dyn crate::storage::StorageRepository>) -> Self {
        self.storage = storage;
        self
    }

    pub fn rate_limiter(&self) -> Arc<crate::runtime::rate_limit::TrafficRateLimiter> {
        self.rate_limiter.clone()
    }

    pub fn with_rate_limiter(
        mut self,
        rate_limiter: Arc<crate::runtime::rate_limit::TrafficRateLimiter>,
    ) -> Self {
        self.rate_limiter = rate_limiter;
        self
    }

    pub fn api_key_guard(&self) -> Arc<crate::features::auth::ApiKeyGuard> {
        self.api_key_guard.clone()
    }

    pub fn with_api_key_guard(
        mut self,
        api_key_guard: Arc<crate::features::auth::ApiKeyGuard>,
    ) -> Self {
        self.api_key_guard = api_key_guard;
        self
    }

    pub fn module_registry(&self) -> Arc<RwLock<crate::gateway::modules::ModuleRegistry>> {
        self.module_registry.clone()
    }

    /// Automatically rescans `addons/` and `$GW_STATE_DIR/modules` on disk,
    /// registering and persisting any newly added modules (rate-limited to avoid disk scans on 404 bursts).
    pub fn rescan_addons(&self) -> Vec<String> {
        let now_tick = u64::try_from(self.started_at.elapsed().as_millis())
            .unwrap_or(u64::MAX)
            .saturating_add(1);
        let prev_tick = self.last_addon_rescan_tick_ms.load(Ordering::Relaxed);
        if prev_tick != 0 && now_tick.saturating_sub(prev_tick) < ADDON_RESCAN_COOLDOWN_MS {
            return Vec::new();
        }
        if self
            .last_addon_rescan_tick_ms
            .compare_exchange(prev_tick, now_tick, Ordering::AcqRel, Ordering::Relaxed)
            .is_err()
        {
            return Vec::new();
        }

        let state_dir = crate::gateway::installer::get_state_dir();
        let mut reg_guard = match self.module_registry.write() {
            Ok(g) => g,
            Err(_) => return Vec::new(),
        };
        let discovered =
            crate::gateway::installer::scan_and_register_modules(&mut reg_guard, &state_dir);
        drop(reg_guard);

        for manifest in &discovered {
            let _ = self.storage.save_module_with_status(manifest, true);
        }
        if !discovered.is_empty() {
            let _ = self.save_to_persistent_file();
        }
        discovered.into_iter().map(|m| m.id).collect()
    }

    pub fn snapshot(&self) -> Arc<Config> {
        self.inner.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn jev_pool(&self) -> Arc<crate::providers::jev::accounts::JevAccountPool> {
        self.jev_pool.clone()
    }

    pub fn muse_pool(&self) -> Arc<crate::providers::museai::accounts::MuseAccountPool> {
        self.muse_pool.clone()
    }

    pub fn muse_queue(&self) -> Arc<crate::providers::museai::queue::MuseJobQueue> {
        self.muse_queue.clone()
    }

    pub fn muse_image_queue(&self) -> Arc<crate::providers::museai::queue::MuseJobQueue> {
        self.muse_image_queue.clone()
    }

    pub fn add_muse_accounts(
        &self,
        accounts: Vec<crate::providers::museai::accounts::MuseAccount>,
    ) -> usize {
        let _sync_guard = self
            .muse_sync_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let added = self.upsert_muse_accounts_and_clear_pending_locked(accounts);
        if let Err(err) = self.try_sync_muse_accounts_locked() {
            eprintln!("warning: failed to persist Muse accounts to storage: {err}");
        }
        added
    }

    /// Upserts accounts and performs a single durable persistence pass across SQLite and config JSON.
    pub fn add_muse_accounts_persisted(
        &self,
        accounts: Vec<crate::providers::museai::accounts::MuseAccount>,
    ) -> Result<usize, String> {
        let _sync_guard = self
            .muse_sync_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let added = self.upsert_muse_accounts_and_clear_pending_locked(accounts);
        self.persist_muse_pool_changes_locked().map(|()| added)
    }

    fn upsert_muse_accounts_and_clear_pending_locked(
        &self,
        accounts: Vec<crate::providers::museai::accounts::MuseAccount>,
    ) -> usize {
        let added = self.muse_pool.upsert_accounts(accounts);
        if let Ok(mut pending) = self.pending_muse_removals.lock() {
            for acc in self.muse_pool.accounts() {
                pending.remove(&acc.id);
            }
        }
        added
    }

    pub fn remove_muse_account(&self, account_id: &str) -> bool {
        let _sync_guard = self
            .muse_sync_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let removed = self.muse_pool.remove_account(account_id);
        if removed {
            if let Err(err) = self.try_sync_muse_accounts_locked() {
                eprintln!("warning: failed to persist Muse accounts to storage: {err}");
            }
        }
        removed
    }

    /// Removes an account in memory and retries pending removal persistence cleanly if a prior save failed.
    pub fn remove_muse_account_persisted(&self, account_id: &str) -> Result<bool, String> {
        let _sync_guard = self
            .muse_sync_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let removed = self.muse_pool.remove_account(account_id);
        let claim_gen = if removed {
            let gen_id = self.next_removal_gen.fetch_add(1, Ordering::Relaxed);
            if let Ok(mut pending) = self.pending_muse_removals.lock() {
                pending.insert(account_id.to_string(), gen_id);
            }
            gen_id
        } else if let Ok(pending) = self.pending_muse_removals.lock() {
            match pending.get(account_id).copied() {
                Some(gen_id) => gen_id,
                None => return Ok(false),
            }
        } else {
            return Ok(false);
        };
        self.persist_muse_pool_changes_locked()?;
        if let Ok(mut pending) = self.pending_muse_removals.lock() {
            if pending.get(account_id).copied() == Some(claim_gen) {
                pending.remove(account_id);
            }
        }
        Ok(true)
    }

    /// Toggles account enabled state and persists once cleanly.
    pub fn set_muse_account_enabled_persisted(
        &self,
        account_id: &str,
        enabled: bool,
    ) -> Result<bool, String> {
        let _sync_guard = self
            .muse_sync_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !self.muse_pool.set_account_enabled(account_id, enabled) {
            return Ok(false);
        }
        self.persist_muse_pool_changes_locked().map(|()| true)
    }

    pub fn sync_default_muse_account_from_config(&self) {
        let _sync_guard = self
            .muse_sync_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let snapshot = self.snapshot();
        self.muse_pool.upsert_default_from_config(&snapshot);
        if let Err(err) = self.try_sync_muse_accounts_locked() {
            eprintln!("warning: failed to persist Muse accounts to storage: {err}");
        }
    }

    pub fn sync_muse_accounts_to_config_and_storage(&self) {
        if let Err(err) = self.try_sync_muse_accounts_to_config_and_storage() {
            eprintln!("warning: failed to persist Muse accounts to storage: {err}");
        }
    }

    pub fn try_sync_muse_accounts_to_config_and_storage(
        &self,
    ) -> Result<(), crate::storage::StorageError> {
        let _sync_guard = self
            .muse_sync_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.try_sync_muse_accounts_locked()
    }

    fn try_sync_muse_accounts_locked(&self) -> Result<(), crate::storage::StorageError> {
        let accounts = self.muse_pool.accounts();
        {
            let mut conf = self.write_guard();
            conf.museai_accounts = accounts.clone();
            self.muse_pool.update_limits(
                conf.museai_max_concurrent_per_account,
                conf.museai_account_cooldown_secs,
                conf.museai_session_cache_ttl_secs,
            );
            self.muse_pool.update_routing_policy(
                conf.museai_round_robin_enabled,
                crate::providers::museai::accounts::RotationStrategy::parse(
                    &conf.museai_rotation_strategy,
                )
                .unwrap_or_default(),
                conf.museai_pool_wait_timeout_secs,
            );
            self.muse_queue
                .update_limits(conf.museai_queue_workers, conf.museai_max_queue_depth);
            self.muse_image_queue
                .update_limits(conf.museai_queue_workers, conf.museai_max_queue_depth);
        }
        let stored: Vec<crate::storage::StoredAccount> = accounts
            .iter()
            .filter_map(|acc| {
                serde_json::to_string(acc)
                    .ok()
                    .map(|json| crate::storage::StoredAccount {
                        id: acc.id.clone(),
                        provider: "muse".to_string(),
                        key: json,
                        label: Some(acc.label.clone()),
                        is_active: acc.enabled,
                    })
            })
            .collect();
        self.storage.save_accounts_for_provider("muse", &stored)
    }

    pub fn persist_muse_pool_changes(&self) -> Result<(), String> {
        let _sync_guard = self
            .muse_sync_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.persist_muse_pool_changes_locked()
    }

    fn persist_muse_pool_changes_locked(&self) -> Result<(), String> {
        let storage_res = self.try_sync_muse_accounts_locked();
        let file_res = self.write_persistent_config_file();
        let sqlite_durable = self.storage.sqlite_db_path().is_some();
        match (storage_res, file_res) {
            (Ok(()), Ok(())) => Ok(()),
            (Ok(()), Err(file_err)) if sqlite_durable => {
                eprintln!(
                    "warning: failed to persist Muse accounts config file (SQLite storage saved): {file_err}"
                );
                Ok(())
            }
            (Ok(()), Err(file_err)) => Err(format!(
                "Runtime Muse account mutation already occurred and was not rolled back, but SQLite storage is in-memory and config file persistence failed ({file_err})"
            )),
            (Err(storage_err), Ok(())) => {
                eprintln!(
                    "warning: failed to persist Muse accounts to SQLite storage (config file saved): {storage_err}"
                );
                Ok(())
            }
            (Err(storage_err), Err(file_err)) => Err(format!(
                "Runtime Muse account mutation already occurred and was not rolled back, but both SQLite storage ({storage_err}) and config file ({file_err}) persistence failed"
            )),
        }
    }

    pub fn admission(&self) -> Arc<crate::runtime::admission::AdmissionController> {
        self.admission.clone()
    }

    pub fn write_guard(&self) -> ConfigWriteGuard<'_> {
        ConfigWriteGuard(self.inner.write().unwrap_or_else(|e| e.into_inner()))
    }

    pub fn add_jev_keys(&self, keys: &[String]) -> usize {
        let added = self.jev_pool.add_keys(keys);
        if added > 0 {
            let mut conf = self.write_guard();
            conf.jev_api_keys = self.jev_pool.keys();
        }
        added
    }

    pub fn add_jev_accounts(&self, entries: &[(String, Option<String>)]) -> usize {
        let added = self.jev_pool.add_account_entries(entries);
        {
            let mut conf = self.write_guard();
            conf.jev_api_keys = self.jev_pool.keys();
        }
        added
    }

    pub fn add_jev_openrouter_accounts(&self, entries: &[(String, Option<String>)]) -> usize {
        self.add_jev_openrouter_typed_accounts(entries, None)
    }

    pub fn add_jev_openrouter_typed_accounts(
        &self,
        entries: &[(String, Option<String>)],
        force_type: Option<bool>,
    ) -> usize {
        let added = self
            .jev_pool
            .add_openrouter_typed_entries(entries, force_type);
        {
            let mut conf = self.write_guard();
            conf.jev_openrouter_accounts = self.jev_pool.openrouter_accounts();
        }
        added
    }

    pub fn save_to_persistent_file(&self) -> std::io::Result<()> {
        let _sync_guard = self
            .muse_sync_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Err(err) = self.try_sync_muse_accounts_locked() {
            eprintln!("warning: failed to persist Muse accounts to storage: {err}");
        }
        self.write_persistent_config_file()
    }

    fn write_persistent_config_file(&self) -> std::io::Result<()> {
        let mut persistent = PersistentConfig::from_config(&self.snapshot());
        persistent.jev_accounts = Some(self.jev_pool.accounts());
        persistent.jev_openrouter_accounts = Some(self.jev_pool.openrouter_accounts());
        persistent.museai_accounts = Some(self.muse_pool.accounts());
        let reg = self
            .module_registry
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut map = std::collections::HashMap::new();
        for m in reg.list_modules() {
            map.insert(
                m.id,
                m.status == crate::gateway::modules::ModuleStatus::Enabled,
            );
        }
        persistent.enabled_modules = Some(map);
        persistent.personal_modules = Some(reg.export_personal_manifests());
        persistent.module_positions = Some(reg.export_module_positions());
        persistent.module_configs = Some(reg.export_module_configs());
        drop(reg);
        save_persistent_config(&self.config_file, &persistent)
    }
}
