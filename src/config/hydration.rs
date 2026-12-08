//! Bootstrapping helpers that hydrate account pools and the module registry from
//! runtime config, persistent JSON config, and SQLite storage.

use super::persistent::PersistentConfig;
use super::types::Config;
use std::sync::Arc;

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

pub(super) fn build_muse_account_pool(
    config: &Config,
    persistent: Option<&PersistentConfig>,
    storage: &dyn crate::storage::StorageRepository,
) -> Arc<crate::providers::museai::accounts::MuseAccountPool> {
    let mut accounts = Vec::new();
    match storage.get_accounts_by_provider("muse") {
        Ok(stored) => {
            for item in stored {
                match serde_json::from_str::<crate::providers::museai::accounts::MuseAccount>(
                    &item.key,
                ) {
                    Ok(mut acc) => {
                        if acc.id.is_empty() {
                            acc.id = item.id;
                        }
                        acc.enabled = item.is_active;
                        accounts.push(acc);
                    }
                    Err(err) => {
                        eprintln!(
                            "warning: skipping malformed stored Muse account '{}': {err}",
                            item.id
                        );
                    }
                }
            }
        }
        Err(err) => {
            eprintln!("warning: failed to load Muse accounts from SQLite storage: {err}");
        }
    }
    if accounts.is_empty() {
        if let Some(p) = persistent {
            if let Some(ref persisted_accs) = p.museai_accounts {
                accounts.extend(persisted_accs.clone());
            }
        }
    }
    let pool = Arc::new(crate::providers::museai::accounts::MuseAccountPool::new(
        accounts,
        config.museai_max_concurrent_per_account,
        config.museai_account_cooldown_secs,
        config.museai_session_cache_ttl_secs,
    ));
    pool.update_routing_policy(
        config.museai_round_robin_enabled,
        crate::providers::museai::accounts::RotationStrategy::parse(
            &config.museai_rotation_strategy,
        )
        .unwrap_or_default(),
        config.museai_pool_wait_timeout_secs,
    );
    if !config.museai_accounts.is_empty() {
        pool.upsert_accounts(config.museai_accounts.clone());
    }
    if pool.account_count() == 0 {
        pool.upsert_default_from_config(config);
    }
    pool
}

pub(super) fn build_jev_account_pool(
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

pub(super) fn build_module_registry(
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
