//! Unit tests for module UI positioning, icon/short-name defaults, and registry upgrades.

use super::manifest::ModuleStatus;
use super::registry::ModuleRegistry;
use super::tests::sample_manifest;

#[test]
fn test_module_ui_position_and_auto_config() {
    let mut reg = ModuleRegistry::new();
    let list = reg.list_modules();
    assert_eq!(list[0].id, "omniroute");
    assert_eq!(list[1].id, "muse");
    assert_eq!(list[2].id, "jev");

    // Move jev up above muse
    let moved = reg.move_module_order("jev", "up").unwrap();
    assert!(moved.menu_order < reg.get_module("muse").unwrap().menu_order);

    // Pin jev to sidebar with order 5 (first)
    let updated = reg
        .set_module_position("jev", Some("sidebar".to_string()), Some(5))
        .unwrap();
    assert_eq!(updated.menu_position, "sidebar");
    assert_eq!(updated.menu_order, 5);
    assert_eq!(reg.list_modules()[0].id, "jev");

    // Reject invalid menu_position
    assert!(reg
        .set_module_position("jev", Some("invalid_pos".to_string()), None)
        .is_err());

    // Update module config and verify secret masking
    let mut cfg = serde_json::Map::new();
    cfg.insert(
        "base_url".to_string(),
        serde_json::Value::String("https://api.example.com".to_string()),
    );
    cfg.insert(
        "api_key".to_string(),
        serde_json::Value::String("sk-secret-value-123456".to_string()),
    );
    reg.update_module_config("jev", cfg).unwrap();

    let masked = reg.get_masked_module_config("jev");
    assert_eq!(
        masked.get("base_url").and_then(|v| v.as_str()),
        Some("https://api.example.com")
    );
    assert_eq!(
        masked.get("masked_api_key").and_then(|v| v.as_str()),
        Some("sk-sec...3456")
    );
    assert!(masked.get("api_key").is_none());
}

#[test]
fn test_module_short_name_and_icon_preservation_and_defaults() {
    let mut reg = ModuleRegistry::new();

    // 1. Built-in modules have short names and distinct icons
    let omni = reg.get_module("omniroute").unwrap();
    assert_eq!(omni.short_name.as_deref(), Some("OmniRoute"));
    assert_eq!(omni.icon.as_deref(), Some("◎"));

    let muse = reg.get_module("muse").unwrap();
    assert_eq!(muse.short_name.as_deref(), Some("Muse AI"));
    assert_eq!(muse.icon.as_deref(), Some("✦"));

    // 2. Personal module with auto-detected known defaults (tiktok-studio, facebook-suite)
    let tt_manifest = sample_manifest(
        "tiktok-studio",
        "TikTok Creator Studio Adapter",
        "/custom/tiktok",
    );
    reg.register_personal_module(tt_manifest).unwrap();
    let tt_desc = reg.get_module("tiktok-studio").unwrap();
    assert_eq!(tt_desc.short_name.as_deref(), Some("TikTok Creator Studio"));
    assert_eq!(tt_desc.icon.as_deref(), Some("♬"));

    let tt_alias_manifest = sample_manifest(
        "TikTok-Creator-Studio-Adapter",
        "TikTok Creator Studio Adapter",
        "/custom/tiktok-alias",
    );
    reg.register_personal_module(tt_alias_manifest).unwrap();
    let tt_alias_desc = reg.get_module("TikTok-Creator-Studio-Adapter").unwrap();
    assert_eq!(
        tt_alias_desc.short_name.as_deref(),
        Some("TikTok Creator Studio")
    );
    assert_eq!(tt_alias_desc.icon.as_deref(), Some("♬"));

    let fb_manifest = sample_manifest(
        "facebook-suite",
        "Meta Business Suite / Facebook Creator Studio Adapter",
        "/custom/facebook",
    );
    reg.register_personal_module(fb_manifest).unwrap();
    let fb_desc = reg.get_module("facebook-suite").unwrap();
    assert_eq!(fb_desc.short_name.as_deref(), Some("Meta Business Suite"));
    assert_eq!(fb_desc.icon.as_deref(), Some("ⓕ"));

    // 3. Custom personal module preserving explicit icon and short_name
    let mut custom = sample_manifest(
        "custom-mod",
        "Custom Long Provider Module",
        "/custom/my-tool",
    );
    custom.short_name = Some("Custom Tool".to_string());
    custom.icon = Some("🛠".to_string());
    reg.register_personal_module(custom).unwrap();
    let custom_desc = reg.get_module("custom-mod").unwrap();
    assert_eq!(custom_desc.short_name.as_deref(), Some("Custom Tool"));
    assert_eq!(custom_desc.icon.as_deref(), Some("🛠"));
}

#[test]
fn test_upgrade_personal_module_in_registry() {
    let mut reg = ModuleRegistry::new();

    let mut m1 = sample_manifest("my-upg-mod", "My Upgrade Mod", "/custom/my-upg");
    m1.version = "1.0.0".to_string();
    m1.capabilities = vec!["chat".to_string()];
    m1.source = Some("https://github.com/my-org/my-upg".to_string());
    reg.register_personal_module(m1).unwrap();

    // Set custom position, order, and disabled status
    reg.set_module_position("my-upg-mod", Some("sidebar".to_string()), Some(42))
        .unwrap();
    reg.set_module_status("my-upg-mod", ModuleStatus::Disabled)
        .unwrap();

    let before = reg.get_module("my-upg-mod").unwrap();
    assert_eq!(before.status, ModuleStatus::Disabled);
    assert_eq!(before.menu_position, "sidebar");
    assert_eq!(before.menu_order, 42);
    assert_eq!(before.version.as_deref(), Some("1.0.0"));

    // Upgrade with v2 manifest
    let mut m2 = sample_manifest("my-upg-mod", "My Upgrade Mod v2", "/custom/my-upg");
    m2.version = "2.0.0".to_string();
    m2.capabilities = vec!["chat".to_string(), "embeddings".to_string()];

    let upgraded = reg.upgrade_personal_module(m2).unwrap();
    assert_eq!(upgraded.version.as_deref(), Some("2.0.0"));
    assert_eq!(upgraded.name, "My Upgrade Mod v2");
    assert_eq!(upgraded.status, ModuleStatus::Disabled); // Preserved!
    assert_eq!(upgraded.menu_position, "sidebar"); // Preserved!
    assert_eq!(upgraded.menu_order, 42); // Preserved!
    assert_eq!(
        upgraded.source.as_deref(),
        Some("https://github.com/my-org/my-upg")
    ); // Preserved from existing!
    assert!(upgraded.capabilities.contains(&"embeddings".to_string()));

    // Cannot upgrade built-in module
    let mut fake_builtin = sample_manifest("omniroute", "Fake Omni", "/ominroute");
    fake_builtin.version = "9.9.9".to_string();
    assert!(reg.upgrade_personal_module(fake_builtin).is_err());
}

#[test]
fn test_proxy_guard_catalog_and_generic_schema_upgrade() {
    let catalog = crate::gateway::modules::get_system_module_catalog();
    let pg_cat = catalog
        .iter()
        .find(|c| c.id == "proxy-guard")
        .expect("proxy-guard must be present in system catalog");
    let cat_fields = pg_cat
        .config_schema
        .as_ref()
        .and_then(|s| s.get("fields"))
        .and_then(serde_json::Value::as_array)
        .expect("proxy-guard catalog config_schema fields");
    assert!(cat_fields
        .iter()
        .any(|f| f.get("key").and_then(|k| k.as_str()) == Some("upstream_proxy_pool")));
    assert!(cat_fields
        .iter()
        .any(|f| f.get("key").and_then(|k| k.as_str()) == Some("rotation_strategy")));

    let mut reg = ModuleRegistry::new();
    let mut legacy_pg = sample_manifest("proxy-guard", "Proxy Guard", "/custom/proxy-guard");
    legacy_pg.config_schema = Some(crate::gateway::modules::default_module_config_schema(
        "proxy-guard",
        "Proxy Guard",
        "/custom/proxy-guard",
    ));
    reg.register_personal_module(legacy_pg).unwrap();
    reg.backfill_all_module_documentation();

    let desc = reg.get_module("proxy-guard").unwrap();
    assert_eq!(desc.icon.as_deref(), Some("🛡️"));
    let schema = desc.config_schema.as_ref().expect("upgraded schema");
    assert!(!crate::gateway::modules::is_default_module_config_schema(
        schema
    ));
    let fields = schema["fields"].as_array().expect("fields array");
    assert!(fields
        .iter()
        .any(|f| f["key"].as_str() == Some("upstream_proxy_pool")));
    assert!(fields
        .iter()
        .any(|f| f["key"].as_str() == Some("upstream_proxy_url")));
}

#[test]
fn test_backfill_upgrades_placeholder_v0_1_0_version_from_disk_manifest() {
    let temp = std::env::temp_dir().join(format!("test_v010_backfill_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&temp).unwrap();
    let run_sh = temp.join("run.sh");
    std::fs::write(&run_sh, "#!/bin/sh\n").unwrap();
    std::fs::write(
        temp.join("module.json"),
        serde_json::json!({
            "id": "proxy-guard",
            "name": "Proxy Guard",
            "version": "1.24.1",
            "namespace": "/custom/proxy-guard",
            "entrypoint": "run.sh",
            "protocol": "stdio-stream"
        })
        .to_string(),
    )
    .unwrap();

    let mut reg = ModuleRegistry::new();
    let mut legacy_pg = sample_manifest("proxy-guard", "Proxy Guard", "/custom/proxy-guard");
    legacy_pg.version = "0.1.0".to_string();
    legacy_pg.entrypoint = run_sh.to_string_lossy().to_string();
    reg.register_personal_module(legacy_pg).unwrap();
    reg.backfill_all_module_documentation();

    let desc = reg.get_module("proxy-guard").unwrap();
    assert_eq!(desc.version.as_deref(), Some("1.24.1"));
    assert_eq!(
        reg.get_personal_manifest("proxy-guard")
            .map(|m| m.version.as_str()),
        Some("1.24.1")
    );

    let _ = std::fs::remove_dir_all(&temp);
}

#[test]
fn test_empty_or_fieldless_config_schema_falls_back_to_catalog_schema() {
    let mut reg = ModuleRegistry::new();
    let mut empty_pg = sample_manifest("proxy-guard", "Proxy Guard", "/custom/proxy-guard");
    empty_pg.config_schema = Some(serde_json::json!({ "title": "Proxy Guard", "fields": [] }));
    reg.register_personal_module(empty_pg).unwrap();

    let desc = reg.get_module("proxy-guard").unwrap();
    let fields = desc
        .config_schema
        .as_ref()
        .and_then(|s| s.get("fields"))
        .and_then(serde_json::Value::as_array)
        .expect("resolved fields array");
    assert!(
        fields.len() >= 10,
        "empty/fieldless config_schema must fall back to proxy-guard catalog schema"
    );
    assert!(fields
        .iter()
        .any(|f| f["key"].as_str() == Some("upstream_proxy_pool")));
}

#[test]
fn test_muse_ai_catalog_and_generic_schema_upgrade() {
    let catalog = crate::gateway::modules::get_system_module_catalog();
    let muse_cat = catalog
        .iter()
        .find(|c| c.id == "muse-ai")
        .expect("muse-ai must be present in system catalog");
    assert_eq!(muse_cat.namespace, "/custom/muse-ai");
    assert_eq!(muse_cat.short_name.as_deref(), Some("Muse AI"));
    assert_eq!(muse_cat.icon.as_deref(), Some("🎬"));
    assert_eq!(
        muse_cat.source.as_deref(),
        Some("https://github.com/giauphan/gateway-modules/tree/main/modules/muse-ai")
    );
    assert_eq!(
        muse_cat.doc_url.as_deref(),
        Some("https://github.com/giauphan/gateway-modules/tree/main/modules/muse-ai#readme")
    );
    let schema = muse_cat
        .config_schema
        .as_ref()
        .expect("muse-ai catalog config_schema");
    assert_eq!(
        schema.get("har_endpoint").and_then(|v| v.as_str()),
        Some("/custom/muse-ai/har/import")
    );
    let cat_fields = schema["fields"].as_array().expect("muse-ai schema fields");
    assert!(cat_fields
        .iter()
        .any(|f| f["key"] == "cookie" && f["secret"] == true));
    assert!(cat_fields
        .iter()
        .any(|f| f["key"] == "proxy_url" && f["secret"] == true));
    assert!(cat_fields.iter().any(|f| f["key"] == "round_robin_enabled"));

    let mut reg = ModuleRegistry::new();
    let mut legacy_muse =
        sample_manifest("muse-ai", "Muse AI Standalone Module", "/custom/muse-ai");
    legacy_muse.config_schema = Some(crate::gateway::modules::default_module_config_schema(
        "muse-ai",
        "Muse AI Standalone Module",
        "/custom/muse-ai",
    ));
    reg.register_personal_module(legacy_muse).unwrap();
    reg.backfill_all_module_documentation();

    let desc = reg.get_module("muse-ai").unwrap();
    assert_eq!(desc.icon.as_deref(), Some("🎬"));
    assert_eq!(desc.short_name.as_deref(), Some("Muse AI"));
    let upgraded = desc
        .config_schema
        .as_ref()
        .expect("upgraded muse-ai schema");
    assert!(!crate::gateway::modules::is_default_module_config_schema(
        upgraded
    ));
    assert_eq!(
        upgraded["har_endpoint"].as_str(),
        Some("/custom/muse-ai/har/import")
    );
}
