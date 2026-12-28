use super::*;
use crate::gateway::installer::install_module;

#[test]
fn test_upgrade_module_preserves_runtime_cache_oauth_and_settings() {
    let temp_state = std::env::temp_dir().join(format!("gw_upg_preserve_{}", uuid::Uuid::new_v4()));
    let v1_dir = std::env::temp_dir().join(format!("v1_pres_{}", uuid::Uuid::new_v4()));
    let v2_dir = std::env::temp_dir().join(format!("v2_pres_{}", uuid::Uuid::new_v4()));

    fs::create_dir_all(&v1_dir).unwrap();
    fs::create_dir_all(&v2_dir).unwrap();

    for (dir, ver) in [(&v1_dir, "1.0.0"), (&v2_dir, "1.1.0")] {
        fs::write(
            dir.join("module.json"),
            serde_json::json!({
                "id": "preserve-mod",
                "name": "Preserve Test",
                "version": ver,
                "namespace": "/custom/preserve-mod",
                "entrypoint": "run.sh",
                "protocol": "stdio-stream"
            })
            .to_string(),
        )
        .unwrap();
        fs::write(dir.join("run.sh"), format!("#!/bin/sh\necho {ver}")).unwrap();
    }

    let opts = InstallOptions {
        id: Some("preserve-mod".to_string()),
        ..Default::default()
    };
    install_module(
        InstallSource::LocalDir(v1_dir.clone()),
        opts.clone(),
        &temp_state,
    )
    .expect("install v1 succeeds");

    let target_dir = temp_state.join("modules").join("preserve-mod");
    fs::write(target_dir.join("config.json"), r#"{"secret":"s3cr3t"}"#).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(
            target_dir.join("config.json"),
            fs::Permissions::from_mode(0o600),
        )
        .unwrap();
    }
    fs::write(
        target_dir.join("oauth_config.json"),
        r#"{"client_id":"cid"}"#,
    )
    .unwrap();
    fs::write(
        target_dir.join("settings.json"),
        r#"{"allow_skip_permissions":false}"#,
    )
    .unwrap();
    fs::create_dir_all(target_dir.join("runtime/web")).unwrap();
    fs::write(
        target_dir.join("runtime/web/state.json"),
        r#"{"port":8797}"#,
    )
    .unwrap();
    fs::create_dir_all(target_dir.join("cache")).unwrap();
    fs::write(target_dir.join("cache/proxies.json"), r#"["1.2.3.4:8080"]"#).unwrap();
    fs::create_dir_all(target_dir.join(".state")).unwrap();
    fs::write(target_dir.join(".state/cursor.txt"), "42").unwrap();
    fs::create_dir_all(target_dir.join("data")).unwrap();
    fs::write(target_dir.join("data/ledger.db"), "sqlite-bytes").unwrap();

    let upgraded = upgrade_module(
        "preserve-mod",
        InstallSource::LocalDir(v2_dir.clone()),
        opts,
        &temp_state,
        None,
    )
    .expect("upgrade succeeds");
    assert_eq!(upgraded.version, "1.1.0");

    assert_eq!(
        fs::read_to_string(target_dir.join("oauth_config.json")).unwrap(),
        r#"{"client_id":"cid"}"#
    );
    assert_eq!(
        fs::read_to_string(target_dir.join("settings.json")).unwrap(),
        r#"{"allow_skip_permissions":false}"#
    );
    assert_eq!(
        fs::read_to_string(target_dir.join("runtime/web/state.json")).unwrap(),
        r#"{"port":8797}"#
    );
    assert_eq!(
        fs::read_to_string(target_dir.join("cache/proxies.json")).unwrap(),
        r#"["1.2.3.4:8080"]"#
    );
    assert_eq!(
        fs::read_to_string(target_dir.join(".state/cursor.txt")).unwrap(),
        "42"
    );
    assert_eq!(
        fs::read_to_string(target_dir.join("data/ledger.db")).unwrap(),
        "sqlite-bytes"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(target_dir.join("config.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "config.json mode 0600 must be preserved");
    }

    let _ = fs::remove_dir_all(&v1_dir);
    let _ = fs::remove_dir_all(&v2_dir);
    let _ = fs::remove_dir_all(&temp_state);
}

#[test]
fn test_upgrade_module_preserves_custom_manifest_preserve_paths_and_rejects_unsafe() {
    let temp_state = std::env::temp_dir().join(format!("gw_upg_custom_{}", uuid::Uuid::new_v4()));
    let v1_dir = std::env::temp_dir().join(format!("v1_cust_{}", uuid::Uuid::new_v4()));
    let v2_dir = std::env::temp_dir().join(format!("v2_cust_{}", uuid::Uuid::new_v4()));
    let bad_v3_dir = std::env::temp_dir().join(format!("v3_bad_{}", uuid::Uuid::new_v4()));

    fs::create_dir_all(&v1_dir).unwrap();
    fs::create_dir_all(&v2_dir).unwrap();
    fs::create_dir_all(&bad_v3_dir).unwrap();

    for (dir, ver, paths) in [
        (&v1_dir, "1.0.0", vec!["custom/tokens.json", "vault_dir"]),
        (&v2_dir, "2.0.0", vec!["custom/tokens.json", "vault_dir"]),
        (&bad_v3_dir, "3.0.0", vec!["../escape.txt"]),
    ] {
        fs::write(
            dir.join("module.json"),
            serde_json::json!({
                "id": "custom-preserve",
                "name": "Custom Preserve",
                "version": ver,
                "namespace": "/custom/custom-preserve",
                "entrypoint": "run.sh",
                "protocol": "stdio-stream",
                "preserve_paths": paths
            })
            .to_string(),
        )
        .unwrap();
        fs::write(dir.join("run.sh"), format!("#!/bin/sh\necho {ver}")).unwrap();
    }

    let opts = InstallOptions {
        id: Some("custom-preserve".to_string()),
        ..Default::default()
    };
    install_module(
        InstallSource::LocalDir(v1_dir.clone()),
        opts.clone(),
        &temp_state,
    )
    .expect("install v1 succeeds");

    let target_dir = temp_state.join("modules").join("custom-preserve");
    fs::create_dir_all(target_dir.join("custom")).unwrap();
    fs::write(target_dir.join("custom/tokens.json"), r#"{"tok":"abc"}"#).unwrap();
    fs::create_dir_all(target_dir.join("vault_dir")).unwrap();
    fs::write(target_dir.join("vault_dir/key.bin"), "keydata").unwrap();

    let upgraded = upgrade_module(
        "custom-preserve",
        InstallSource::LocalDir(v2_dir.clone()),
        opts.clone(),
        &temp_state,
        None,
    )
    .expect("upgrade v2 succeeds");
    assert_eq!(upgraded.version, "2.0.0");
    assert_eq!(
        upgraded.preserve_paths,
        vec!["custom/tokens.json".to_string(), "vault_dir".to_string()]
    );
    assert_eq!(
        fs::read_to_string(target_dir.join("custom/tokens.json")).unwrap(),
        r#"{"tok":"abc"}"#
    );
    assert_eq!(
        fs::read_to_string(target_dir.join("vault_dir/key.bin")).unwrap(),
        "keydata"
    );

    let err = upgrade_module(
        "custom-preserve",
        InstallSource::LocalDir(bad_v3_dir.clone()),
        opts,
        &temp_state,
        None,
    );
    assert!(err.is_err());
    assert_eq!(
        fs::read_to_string(target_dir.join("custom/tokens.json")).unwrap(),
        r#"{"tok":"abc"}"#
    );

    for bad in [
        "",
        "   ",
        "/etc/passwd",
        "../x",
        "a/../b",
        "a\\b",
        ".",
        "a\nb",
    ] {
        assert!(
            validate_safe_preserve_rel_path(bad).is_err(),
            "expected '{bad}' to be rejected"
        );
    }

    let _ = fs::remove_dir_all(&v1_dir);
    let _ = fs::remove_dir_all(&v2_dir);
    let _ = fs::remove_dir_all(&bad_v3_dir);
    let _ = fs::remove_dir_all(&temp_state);
}

#[cfg(unix)]
#[test]
fn test_upgrade_module_rejects_symlink_in_preserve_paths() {
    use std::os::unix::fs::symlink;

    let temp_state = std::env::temp_dir().join(format!("gw_upg_sym_{}", uuid::Uuid::new_v4()));
    let v1_dir = std::env::temp_dir().join(format!("v1_sym_{}", uuid::Uuid::new_v4()));
    let v2_dir = std::env::temp_dir().join(format!("v2_sym_{}", uuid::Uuid::new_v4()));
    let outside = std::env::temp_dir().join(format!("outside_sym_{}.txt", uuid::Uuid::new_v4()));

    fs::create_dir_all(&v1_dir).unwrap();
    fs::create_dir_all(&v2_dir).unwrap();
    fs::write(&outside, "secret-outside").unwrap();

    for (dir, ver) in [(&v1_dir, "1.0.0"), (&v2_dir, "2.0.0")] {
        fs::write(
            dir.join("module.json"),
            serde_json::json!({
                "id": "sym-preserve",
                "name": "Symlink Preserve",
                "version": ver,
                "namespace": "/custom/sym-preserve",
                "entrypoint": "run.sh",
                "protocol": "stdio-stream",
                "preserve_paths": ["link.txt"]
            })
            .to_string(),
        )
        .unwrap();
        fs::write(dir.join("run.sh"), format!("#!/bin/sh\necho {ver}")).unwrap();
    }

    let opts = InstallOptions {
        id: Some("sym-preserve".to_string()),
        ..Default::default()
    };
    install_module(
        InstallSource::LocalDir(v1_dir.clone()),
        opts.clone(),
        &temp_state,
    )
    .expect("install v1 succeeds");

    let target_dir = temp_state.join("modules").join("sym-preserve");
    symlink(&outside, target_dir.join("link.txt")).unwrap();

    let err = upgrade_module(
        "sym-preserve",
        InstallSource::LocalDir(v2_dir.clone()),
        opts,
        &temp_state,
        None,
    );
    assert!(err.is_err(), "symlink in preserve_paths must fail closed");

    let _ = fs::remove_file(&outside);
    let _ = fs::remove_dir_all(&v1_dir);
    let _ = fs::remove_dir_all(&v2_dir);
    let _ = fs::remove_dir_all(&temp_state);
}
