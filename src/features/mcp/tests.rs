use super::module_tools::normalize_module_output;
use super::tools::*;
use crate::config::ConfigStore;
use serde_json::json;

#[test]
fn system_metrics_reports_a_poisoned_registry() {
    let env_path =
        std::env::temp_dir().join(format!("mcp_metrics_test_{}.env", uuid::Uuid::new_v4()));
    let store = ConfigStore::new(crate::config::Config::default(), env_path.clone());
    let registry = store.module_registry();
    let poison_target = registry.clone();
    let _ = std::thread::spawn(move || {
        let _guard = poison_target.write().unwrap();
        panic!("poison module registry for test");
    })
    .join();

    let err = call_tool("gateway_get_system_metrics", &json!({}), &store).unwrap_err();
    assert!(err.contains("Module registry unavailable"));

    let _ = std::fs::remove_file(&store.config_file);
    let _ = std::fs::remove_file(&env_path);
}

#[test]
fn synthesized_chat_accepts_messages_without_prompt_and_normalizes_outputs() {
    let env_path =
        std::env::temp_dir().join(format!("mcp_chat_schema_test_{}.env", uuid::Uuid::new_v4()));
    let store = ConfigStore::new(crate::config::Config::default(), env_path.clone());

    let echo_dir = std::env::temp_dir().join(format!("mcp_echo_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&echo_dir).unwrap();
    let script_path = echo_dir.join("run.sh");
    std::fs::write(
        &script_path,
        "#!/bin/sh\nread _line\necho '{\"status\":200,\"body\":{\"choices\":[{\"message\":{\"content\":\"ok-from-messages\"}}]}}'\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    call_tool(
        "gateway_install_personal_module",
        &json!({
            "id": "msg-chat-mod",
            "name": "Messages Chat Mod",
            "version": "1.0.0",
            "namespace": "/personal/msg-chat",
            "entrypoint": script_path.to_string_lossy(),
            "protocol": "stdio-stream",
            "capabilities": ["chat"]
        }),
        &store,
    )
    .unwrap();

    // Passing `messages` without `prompt` succeeds
    let ok_val = call_tool_checked(
        "msg-chat-mod__chat",
        &json!({"messages": [{"role": "user", "content": "hi"}]}),
        &store,
    )
    .expect("messages-only call succeeds");
    assert_eq!(ok_val["content"][0]["text"], "ok-from-messages");

    // Passing neither `prompt` nor `messages` fails with InvalidParams
    let empty_err = call_tool_checked("msg-chat-mod__chat", &json!({}), &store).unwrap_err();
    assert!(matches!(empty_err, McpToolError::InvalidParams(_)));

    // String `result.content` normalizes into an MCP ContentBlock array
    let norm = normalize_module_output(r#"{"result":{"content":"plain-string"}}"#).unwrap();
    assert!(norm["content"].is_array());
    assert_eq!(norm["content"][0]["text"], "plain-string");

    // Module JSON-RPC error envelope surfaces as Err rather than Ok text
    let err_env = normalize_module_output(r#"{"error":{"code":-32000,"message":"boom"}}"#);
    assert!(err_env.is_err());
    // Falsy/empty `error` values remain valid success payloads
    assert!(normalize_module_output(r#"{"error":false,"data":"ok"}"#).is_ok());
    assert!(normalize_module_output(r#"{"error":"","data":"ok"}"#).is_ok());
    assert!(normalize_module_output(r#"{"error":{},"data":"ok"}"#).is_ok());

    let _ = call_tool(
        "gateway_remove_personal_module",
        &json!({"id": "msg-chat-mod"}),
        &store,
    );
    let _ = std::fs::remove_dir_all(&echo_dir);
    let _ = std::fs::remove_file(&store.config_file);
    let _ = std::fs::remove_file(&env_path);
}

#[test]
fn test_mcp_tools_and_resources_lifecycle() {
    let env_path =
        std::env::temp_dir().join(format!("mcp_tools_test_{}.env", uuid::Uuid::new_v4()));
    let store = ConfigStore::new(crate::config::Config::default(), env_path.clone());

    let tools = list_tools(&store);
    assert!(tools.iter().any(|t| t.name == "gateway_list_modules"));
    assert!(tools
        .iter()
        .any(|t| t.name == "gateway_install_personal_module"));
    assert!(tools
        .iter()
        .any(|t| t.name == "gateway_upgrade_personal_module"));
    assert!(!tools.iter().any(|t| t.name.starts_with("jev__")));

    let res = call_tool("gateway_list_modules", &json!({}), &store).unwrap();
    let text = res["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("omniroute"));
    assert!(text.contains("muse"));
    assert!(text.contains("jev"));

    let install_params = json!({
        "id": "my-claude-agent",
        "name": "Claude Agent Module",
        "version": "1.0.0",
        "namespace": "/personal/claude",
        "entrypoint": "/bin/echo",
        "protocol": "stdio-stream",
        "capabilities": ["chat"]
    });
    let install_res =
        call_tool("gateway_install_personal_module", &install_params, &store).unwrap();
    assert!(install_res["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("installed"));

    let info_res = call_tool(
        "gateway_get_module_info",
        &json!({"id": "my-claude-agent"}),
        &store,
    )
    .unwrap();
    assert!(info_res["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("/personal/claude"));

    let updated_tools = list_tools(&store);
    assert!(updated_tools
        .iter()
        .any(|t| t.name == "my-claude-agent__chat"));
    let res_specific = read_resource("gateway://modules/my-claude-agent", &store).unwrap();
    assert!(res_specific["contents"][0]["text"]
        .as_str()
        .unwrap()
        .contains("my-claude-agent"));

    // Disable module and verify SQLite authoritative table also records enabled=false
    let state_res = call_tool(
        "gateway_set_module_state",
        &json!({"id": "my-claude-agent", "enabled": false}),
        &store,
    )
    .unwrap();
    assert!(state_res["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("Disabled"));
    let stored_mods = store.storage.get_stored_modules().unwrap();
    let stored_claude = stored_mods
        .iter()
        .find(|m| m.manifest.id == "my-claude-agent")
        .expect("stored personal module");
    assert!(
        !stored_claude.enabled,
        "SQLite must persist disabled state from MCP"
    );

    let disabled_err =
        call_tool("my-claude-agent__chat", &json!({"prompt": "hello"}), &store).unwrap_err();
    assert!(disabled_err.contains("is currently disabled"));

    let res_mod = read_resource("gateway://modules", &store).unwrap();
    let mod_text = res_mod["contents"][0]["text"].as_str().unwrap();
    assert!(mod_text.contains("my-claude-agent"));

    let remove_res = call_tool(
        "gateway_remove_personal_module",
        &json!({"id": "my-claude-agent"}),
        &store,
    )
    .unwrap();
    assert!(remove_res["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("removed"));

    let metrics_res = call_tool("gateway_get_system_metrics", &json!({}), &store).unwrap();
    let metrics_text = metrics_res["content"][0]["text"].as_str().unwrap();
    assert!(metrics_text.contains("toolcase-gateway"));
    assert!(metrics_text.contains("active_connections"));
    assert!(metrics_text.contains("total_modules"));

    let _ = std::fs::remove_file(&store.config_file);
    let _ = std::fs::remove_file(&env_path);
}

#[test]
fn test_mcp_upgrade_personal_module_tool() {
    let env_path =
        std::env::temp_dir().join(format!("mcp_upgrade_test_{}.env", uuid::Uuid::new_v4()));
    let store = ConfigStore::new(crate::config::Config::default(), env_path.clone());

    let missing_id_err =
        call_tool("gateway_upgrade_personal_module", &json!({}), &store).unwrap_err();
    assert!(missing_id_err.contains("Missing parameter 'id'"));

    let not_found_err = call_tool(
        "gateway_upgrade_personal_module",
        &json!({"id": "nonexistent-module"}),
        &store,
    )
    .unwrap_err();
    assert!(not_found_err.contains("is not installed; cannot upgrade"));

    let builtin_err = call_tool(
        "gateway_upgrade_personal_module",
        &json!({"id": "omniroute"}),
        &store,
    )
    .unwrap_err();
    assert!(builtin_err.contains("Built-in module 'omniroute' cannot be upgraded"));

    let v1_dir = std::env::temp_dir().join(format!("v1_mcp_{}", uuid::Uuid::new_v4()));
    let v2_dir = std::env::temp_dir().join(format!("v2_mcp_{}", uuid::Uuid::new_v4()));
    let _ = std::fs::create_dir_all(&v1_dir);
    let _ = std::fs::create_dir_all(&v2_dir);

    std::fs::write(
        v1_dir.join("module.json"),
        json!({
            "id": "my-upgradable-mod",
            "name": "My Upgradable Mod v1",
            "version": "1.0.0",
            "namespace": "/personal/upgradable",
            "entrypoint": "run.sh",
            "protocol": "stdio-stream",
            "capabilities": ["chat"]
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(v1_dir.join("run.sh"), "#!/bin/sh\necho v1").unwrap();

    std::fs::write(
        v2_dir.join("module.json"),
        json!({
            "id": "my-upgradable-mod",
            "name": "My Upgradable Mod v2",
            "version": "2.1.0",
            "namespace": "/personal/upgradable",
            "entrypoint": "run.sh",
            "protocol": "stdio-stream",
            "capabilities": ["chat", "decisions"]
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(v2_dir.join("run.sh"), "#!/bin/sh\necho v2").unwrap();

    let install_res = call_tool(
        "gateway_install_personal_module",
        &json!({
            "id": "my-upgradable-mod",
            "source": v1_dir.to_string_lossy().to_string()
        }),
        &store,
    )
    .unwrap();
    assert!(install_res["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("installed"));

    let info_v1 = call_tool(
        "gateway_get_module_info",
        &json!({"id": "my-upgradable-mod"}),
        &store,
    )
    .unwrap();
    let text_v1 = info_v1["content"][0]["text"].as_str().unwrap();
    assert!(text_v1.contains("1.0.0"));

    let upgrade_res = call_tool(
        "gateway_upgrade_personal_module",
        &json!({
            "id": "my-upgradable-mod",
            "source": v2_dir.to_string_lossy().to_string()
        }),
        &store,
    )
    .unwrap();
    let upg_text = upgrade_res["content"][0]["text"].as_str().unwrap();
    assert!(upg_text.contains("upgraded successfully to version 2.1.0"));

    let info_v2 = call_tool(
        "gateway_get_module_info",
        &json!({"id": "my-upgradable-mod"}),
        &store,
    )
    .unwrap();
    let text_v2 = info_v2["content"][0]["text"].as_str().unwrap();
    assert!(text_v2.contains("2.1.0"));
    assert!(text_v2.contains("decisions"));

    let invalid_res = call_tool(
        "gateway_upgrade_personal_module",
        &json!({
            "id": "my-upgradable-mod",
            "source": "/nonexistent/path/for/upgrade"
        }),
        &store,
    );
    assert!(invalid_res.is_err());

    let info_post_fail = call_tool(
        "gateway_get_module_info",
        &json!({"id": "my-upgradable-mod"}),
        &store,
    )
    .unwrap();
    let text_post_fail = info_post_fail["content"][0]["text"].as_str().unwrap();
    assert!(text_post_fail.contains("2.1.0"));

    let _ = call_tool(
        "gateway_remove_personal_module",
        &json!({"id": "my-upgradable-mod"}),
        &store,
    );
    let _ = std::fs::remove_dir_all(&v1_dir);
    let _ = std::fs::remove_dir_all(&v2_dir);
    let _ = std::fs::remove_file(&store.config_file);
    let _ = std::fs::remove_file(&env_path);
}
