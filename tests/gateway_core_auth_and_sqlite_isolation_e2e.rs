//! Core gateway auth (global + module-scoped API keys), SQLite `mod_<id>__` prefix isolation,
//! pure-Rust zero-panic `InMemoryFallbackStorage`, and zero active-lease leak regression suite (`toolcase-gateway v0.19.1`).

use std::sync::Arc;
use toolcase_gateway::config::{Config, ConfigStore};
use toolcase_gateway::features::auth::ApiKeyGuard;
use toolcase_gateway::gateway::modules::PersonalManifest;
use toolcase_gateway::museai::accounts::{MuseAccount, MuseAccountPool, MuseVideoLedger};
use toolcase_gateway::museai::chat::{dispatch_across_pool_with_runner, ArtifactWait};
use toolcase_gateway::storage::{InMemoryFallbackStorage, StorageRepository, StoredAccount};

fn sample_account(id: &str, idx: usize) -> MuseAccount {
    MuseAccount {
        id: id.to_string(),
        label: format!("Core Account {id}"),
        base_url: "https://muse.ai".to_string(),
        cookie: format!("datr=core_{id}_{idx};"),
        ws_url: "wss://hatch.metaaivm.com/v1/noise".to_string(),
        vm_id: format!("vm-core-{id}"),
        access_token: format!("tok_core_{id}_{idx}"),
        notary_token: format!("notary_core_{id}_{idx}"),
        proxy_url: None,
        enabled: true,
    }
}

#[test]
fn api_key_guard_enforces_global_secret_and_isolates_per_module_scoped_keys() {
    let guard = ApiKeyGuard::from_keys(vec!["gw_live_secret_token_9f8a7b6c5d4e".to_string()])
        .with_module_keys(vec![
            ("muse-ai".to_string(), "muse_scoped_key_111".to_string()),
            ("proxy-guard".to_string(), "pg_scoped_key_222".to_string()),
        ]);

    let valid_headers = vec![(
        "Authorization".to_string(),
        "Bearer gw_live_secret_token_9f8a7b6c5d4e".to_string(),
    )];
    assert!(guard.has_valid_api_key_header(&valid_headers));

    let valid_x_api = vec![(
        "x-api-key".to_string(),
        "gw_live_secret_token_9f8a7b6c5d4e".to_string(),
    )];
    assert!(guard.has_valid_api_key_header(&valid_x_api));

    assert!(guard.verify_module_candidate("muse-ai", "muse_scoped_key_111"));
    assert!(guard.verify_module_candidate("muse_ai", "muse_scoped_key_111"));
    assert!(!guard.verify_module_candidate("proxy-guard", "muse_scoped_key_111"));
    assert!(!guard.verify_module_candidate("muse-ai", "pg_scoped_key_222"));
    assert!(!guard.has_valid_api_key_header(&[(
        "Authorization".to_string(),
        "Bearer muse_scoped_key_111".to_string(),
    )]));

    for invalid in [
        vec![],
        vec![("Authorization".to_string(), "Bearer ".to_string())],
        vec![(
            "Authorization".to_string(),
            "Bearer gw_live_secret_token_9f8a7b6c5d4".to_string(),
        )],
        vec![(
            "Authorization".to_string(),
            "Bearer gw_live_secret_token_9f8a7b6c5d4e_extra".to_string(),
        )],
        vec![(
            "Authorization".to_string(),
            "Bearer GW_LIVE_SECRET_TOKEN_9F8A7B6C5D4E".to_string(),
        )],
    ] {
        assert!(
            !guard.has_valid_api_key_header(&invalid),
            "ApiKeyGuard must reject invalid credentials: {invalid:?}"
        );
    }
}

#[test]
fn sqlite_module_table_prefixes_isolate_muse_ledger_from_sibling_modules() {
    let dir = std::env::temp_dir().join(format!("gw_sqlite_iso_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("gateway_shared.db");

    let muse_ledger =
        MuseVideoLedger::open(db_path.clone(), "mod_muse_ai__").expect("open muse ledger");
    let other_ledger =
        MuseVideoLedger::open(db_path, "mod_other_suite__").expect("open sibling module ledger");

    let now = 1_800_000_000u64;
    muse_ledger
        .record_clip("shared-acc-1", "video-muse-1", 1, 15, now)
        .expect("record muse clip");
    other_ledger
        .record_clip("shared-acc-1", "video-other-1", 1, 30, now)
        .expect("record sibling clip");

    let muse_stats = muse_ledger.window_stats_for("shared-acc-1", now + 5);
    let other_stats = other_ledger.window_stats_for("shared-acc-1", now + 5);

    assert_eq!(muse_stats.clips_7d, 1);
    assert_eq!(muse_stats.seconds_7d, 15);
    assert_eq!(other_stats.clips_7d, 1);
    assert_eq!(other_stats.seconds_7d, 30);

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn account_pool_releases_all_active_leases_after_exhausted_failover_chain() {
    let pool = Arc::new(MuseAccountPool::new(
        (1..=4)
            .map(|i| sample_account(&format!("lease-acc-{i}"), i))
            .collect(),
        1,
        60,
        120,
    ));

    let err = dispatch_across_pool_with_runner(
        &pool,
        br#"{"prompt":"Test lease release"}"#,
        Some("video-lease-check"),
        ArtifactWait::Video,
        |_lease| {
            Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionReset,
                "Muse chat reset code=5",
            ))
        },
    )
    .expect_err("all 4 accounts failing must return terminal error");
    assert!(err.to_string().contains("Muse chat reset code=5"));

    for summary in pool.summaries() {
        assert_eq!(
            summary.in_flight, 0,
            "leaked an in-flight lease after failed dispatch"
        );
    }
}

#[test]
fn in_memory_fallback_storage_supports_atomic_settings_accounts_and_module_lifecycle() {
    let fallback = Arc::new(InMemoryFallbackStorage::new());
    assert!(fallback.sqlite_db_path().is_none());

    fallback.set_setting("ui.theme", "dark").unwrap();
    fallback
        .set_settings_atomic(&[("auth.user", "admin"), ("auth.ready", "true")])
        .unwrap();
    assert_eq!(
        fallback.get_setting("ui.theme").unwrap().as_deref(),
        Some("dark")
    );
    assert_eq!(
        fallback.get_setting("auth.user").unwrap().as_deref(),
        Some("admin")
    );

    fallback
        .save_accounts(&[StoredAccount {
            id: "jev-1".to_string(),
            provider: "jev".to_string(),
            key: "sk-jev".to_string(),
            label: Some("Jev".to_string()),
            is_active: true,
        }])
        .unwrap();
    fallback
        .save_accounts_for_provider(
            "muse",
            &[StoredAccount {
                id: "muse-1".to_string(),
                provider: "muse".to_string(),
                key: "{}".to_string(),
                label: Some("Muse".to_string()),
                is_active: true,
            }],
        )
        .unwrap();
    assert_eq!(fallback.get_accounts_by_provider("jev").unwrap().len(), 1);
    assert_eq!(fallback.get_accounts_by_provider("muse").unwrap().len(), 1);

    let manifest: PersonalManifest = serde_json::from_str(
        r#"{
            "id": "demo-mod",
            "name": "Demo Mod",
            "version": "0.1.0",
            "namespace": "/custom/demo-mod",
            "entrypoint": "./demo-mod",
            "protocol": "stdio-stream",
            "capabilities": ["http"]
        }"#,
    )
    .unwrap();
    fallback.save_module_with_status(&manifest, false).unwrap();
    fallback.save_module(&manifest).unwrap();
    let mods = fallback.get_stored_modules().unwrap();
    assert_eq!(mods.len(), 1);
    assert!(!mods[0].enabled);

    fallback.set_module_enabled("demo-mod", true).unwrap();
    assert!(fallback.get_stored_modules().unwrap()[0].enabled);
    assert!(fallback.set_module_enabled("missing-mod", true).is_err());

    fallback.remove_module("demo-mod").unwrap();
    assert!(fallback.get_stored_modules().unwrap().is_empty());
    assert_eq!(
        fallback.get_uninstalled_modules().unwrap(),
        vec!["demo-mod".to_string()]
    );
    fallback.clear_module_uninstalled("demo-mod").unwrap();
    assert!(fallback.get_uninstalled_modules().unwrap().is_empty());

    let dir = std::env::temp_dir().join(format!("gw_mem_store_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let store = ConfigStore::new_with_limits_config_file_and_storage(
        Config::default(),
        dir.join(".env"),
        dir.join("gateway_config.json"),
        16,
        1024 * 1024,
        fallback,
    );
    assert_eq!(
        store.add_muse_accounts(vec![sample_account("mem-acc", 1)]),
        1
    );
    let _ = std::fs::remove_dir_all(dir);
}
