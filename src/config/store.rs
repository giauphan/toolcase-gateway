//! Thread-safe runtime application state and configuration store.

use super::persistent::{load_persistent_config, save_persistent_config, PersistentConfig};
use super::types::Config;
use std::ops::{Deref, DerefMut};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock, RwLockWriteGuard};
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
    admission: Arc<crate::runtime::admission::AdmissionController>,
    pub module_registry: Arc<RwLock<crate::gateway::modules::ModuleRegistry>>,
    pub storage: Arc<dyn crate::storage::StorageRepository>,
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
                    Arc::new(
                        crate::storage::SqliteStorage::open(
                            crate::storage::DatabaseEngine::Sqlite(PathBuf::from(":memory:")),
                            &state_dir,
                        )
                        .expect("in-memory sqlite storage must initialize"),
                    )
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
        let state_dir = crate::gateway::installer::get_state_dir();
        let reg = build_module_registry(storage.as_ref(), &state_dir, persistent.as_ref());

        Self {
            inner: Arc::new(RwLock::new(Arc::new(config))),
            env_file,
            config_file,
            jev_pool: pool,
            admission: Arc::new(crate::runtime::admission::AdmissionController::new(
                max_connections,
                max_in_flight_bytes,
            )),
            module_registry: Arc::new(RwLock::new(reg)),
            storage,
            started_at: Instant::now(),
            last_addon_rescan_tick_ms: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn storage(&self) -> Arc<dyn crate::storage::StorageRepository> {
        self.storage.clone()
    }

    pub fn with_storage(mut self, storage: Arc<dyn crate::storage::StorageRepository>) -> Self {
        self.storage = storage;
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
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn jev_pool(&self) -> Arc<crate::providers::jev::accounts::JevAccountPool> {
        self.jev_pool.clone()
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
        let mut persistent = PersistentConfig::from_config(&self.snapshot());
        persistent.jev_accounts = Some(self.jev_pool.accounts());
        persistent.jev_openrouter_accounts = Some(self.jev_pool.openrouter_accounts());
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

fn resolve_base_accounts(
    config: &Config,
    persistent: Option<&PersistentConfig>,
) -> Vec<crate::providers::jev::accounts::JevAccount> {
    if !config.jev_labeled_accounts.is_empty() {
        config.jev_labeled_accounts.clone()
    } else {
        persistent
            .and_then(|p| p.jev_accounts.clone())
            .unwrap_or_default()
    }
}

fn resolve_openrouter_accounts(
    config: &Config,
    persistent: Option<&PersistentConfig>,
) -> Vec<crate::providers::jev::accounts::OpenRouterAccount> {
    let mut accounts = if !config.jev_openrouter_accounts.is_empty() {
        config.jev_openrouter_accounts.clone()
    } else {
        persistent
            .and_then(|p| p.jev_openrouter_accounts.clone())
            .unwrap_or_default()
    };

    let cfg_api_key = config.jev_openrouter_api_key.trim();
    if !cfg_api_key.is_empty() && !accounts.iter().any(|a| a.credential() == cfg_api_key) {
        accounts.push(crate::providers::jev::accounts::OpenRouterAccount {
            cookie: String::new(),
            api_key: cfg_api_key.to_string(),
            label: "openrouter-api-key".to_string(),
        });
    }

    let cfg_cookie = config.jev_openrouter_cookie.trim();
    if !cfg_cookie.is_empty() && !accounts.iter().any(|a| a.credential() == cfg_cookie) {
        accounts.push(crate::providers::jev::accounts::OpenRouterAccount {
            cookie: cfg_cookie.to_string(),
            api_key: String::new(),
            label: "openrouter-cookie".to_string(),
        });
    }

    accounts
}

fn build_jev_account_pool(
    config: &Config,
    persistent: Option<&PersistentConfig>,
) -> Arc<crate::providers::jev::accounts::JevAccountPool> {
    let base_accounts = resolve_base_accounts(config, persistent);
    let base_or_accounts = resolve_openrouter_accounts(config, persistent);
    let pool = Arc::new(
        crate::providers::jev::accounts::JevAccountPool::new_with_all(
            base_accounts,
            base_or_accounts,
            config.jev_credit_cooldown_secs,
        ),
    );
    pool.add_keys(&config.jev_api_keys);
    pool
}

fn apply_stored_module_statuses(
    reg: &mut crate::gateway::modules::ModuleRegistry,
    stored_modules: &[crate::storage::StoredModule],
) {
    for sm in stored_modules {
        let status = if sm.enabled {
            crate::gateway::modules::ModuleStatus::Enabled
        } else {
            crate::gateway::modules::ModuleStatus::Disabled
        };
        let _ = reg.set_module_status(&sm.manifest.id, status);
    }
}

fn hydrate_stored_modules(
    reg: &mut crate::gateway::modules::ModuleRegistry,
    stored_modules: &[crate::storage::StoredModule],
    storage: Option<&dyn crate::storage::StorageRepository>,
) {
    for sm in stored_modules {
        if let Err(e) = reg.register_personal_module(sm.manifest.clone()) {
            eprintln!(
                "warning: skipping stored personal module '{}': {e}",
                sm.manifest.id
            );
        } else {
            let status = if sm.enabled {
                crate::gateway::modules::ModuleStatus::Enabled
            } else {
                crate::gateway::modules::ModuleStatus::Disabled
            };
            let _ = reg.set_module_status(&sm.manifest.id, status);

            if let Some(storage) = storage {
                if let Some(ref db_schema) = sm.manifest.database {
                    for tbl in &db_schema.tables {
                        let _ = storage.ensure_module_table(&sm.manifest.id, tbl);
                    }
                }
                if let Some(updated_manifest) = reg.get_personal_manifest(&sm.manifest.id) {
                    let docs_changed = updated_manifest.doc_url != sm.manifest.doc_url
                        || updated_manifest.doc_content != sm.manifest.doc_content;
                    if docs_changed {
                        let _ = storage.save_module_with_status(updated_manifest, sm.enabled);
                    }
                }
            }
        }
    }
}

fn apply_persistent_fallback(
    reg: &mut crate::gateway::modules::ModuleRegistry,
    persistent: &PersistentConfig,
    stored_modules: &[crate::storage::StoredModule],
) {
    if let Some(ref personal) = persistent.personal_modules {
        for manifest in personal {
            if reg.get_module(&manifest.id).is_none() {
                if let Err(e) = reg.register_personal_module(manifest.clone()) {
                    eprintln!(
                        "warning: skipping persisted personal module '{}': {e}",
                        manifest.id
                    );
                }
            }
        }
    }
    if let Some(ref enabled_map) = persistent.enabled_modules {
        reg.apply_enablement_map(enabled_map);
    }
    // Re-apply SQLite stored module status to ensure SQLite remains authoritative for personal modules
    apply_stored_module_statuses(reg, stored_modules);

    if let Some(ref pos_map) = persistent.module_positions {
        reg.apply_module_positions(pos_map);
    }
    if let Some(ref cfg_map) = persistent.module_configs {
        reg.apply_module_configs(cfg_map);
    }
}

fn build_module_registry(
    storage: &dyn crate::storage::StorageRepository,
    state_dir: &std::path::Path,
    persistent: Option<&PersistentConfig>,
) -> crate::gateway::modules::ModuleRegistry {
    let mut reg = crate::gateway::modules::ModuleRegistry::new();
    let uninstalled = storage.get_uninstalled_modules().unwrap_or_default();
    reg.set_uninstalled(uninstalled);
    let stored_modules = storage.get_stored_modules().unwrap_or_default();

    // 1. Authoritative hydration from SQLite modules table
    hydrate_stored_modules(&mut reg, &stored_modules, Some(storage));

    // 2. Discover modules on disk (addons, modules dir)
    let discovered = crate::gateway::installer::scan_and_register_modules(&mut reg, state_dir);
    for manifest in &discovered {
        let _ = storage.save_module_with_status(manifest, true);
    }

    // 3. Fallback / supplementary configurations from persistent config (positions, configs, built-in enablement)
    if let Some(persistent) = persistent {
        apply_persistent_fallback(&mut reg, persistent, &stored_modules);
    }

    reg.backfill_all_module_documentation();
    reg
}
