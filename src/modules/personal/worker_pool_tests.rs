use super::*;
use crate::gateway::modules::PersonalManifest;

#[test]
fn test_persistent_stdio_reuses_worker_and_evicts() {
    let temp_dir = std::env::temp_dir().join(format!("tg_warm_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&temp_dir).unwrap();
    let script_path = temp_dir.join("echo_pid.py");
    let script = r#"#!/usr/bin/env python3
import sys, os, json
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    req = json.loads(line)
    print(json.dumps({"status": 200, "body": {"pid": os.getpid(), "path": req.get("path")}}), flush=True)
"#;
    std::fs::write(&script_path, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o700));
    }

    let manifest = PersonalManifest {
        id: format!("warm-test-{}", uuid::Uuid::new_v4()),
        name: "Warm Test".to_string(),
        namespace: "/custom/warm-test".to_string(),
        entrypoint: script_path.to_string_lossy().to_string(),
        protocol: "stdio-stream".to_string(),
        capabilities: vec!["persistent_stdio".to_string()],
        ..Default::default()
    };

    let p1 = serde_json::json!({ "method": "GET", "path": "/one" });
    let r1: serde_json::Value =
        serde_json::from_str(&execute_persistent_stdio(&manifest, None, &p1).unwrap()).unwrap();
    let pid1 = r1["body"]["pid"].as_i64().unwrap();

    let p2 = serde_json::json!({ "method": "GET", "path": "/two" });
    let r2: serde_json::Value =
        serde_json::from_str(&execute_persistent_stdio(&manifest, None, &p2).unwrap()).unwrap();
    let pid2 = r2["body"]["pid"].as_i64().unwrap();
    assert_eq!(pid1, pid2, "persistent stdio worker should be reused");
    assert_eq!(r2["body"]["path"], "/two");

    evict_personal_workers(&manifest.id);

    let r3: serde_json::Value =
        serde_json::from_str(&execute_persistent_stdio(&manifest, None, &p1).unwrap()).unwrap();
    let pid3 = r3["body"]["pid"].as_i64().unwrap();
    assert_ne!(
        pid1, pid3,
        "evicting module workers must force fresh process"
    );

    evict_personal_workers(&manifest.id);
    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[test]
fn test_stalled_stdin_and_eof_and_heavy_stderr_and_generation() {
    let temp_dir = std::env::temp_dir().join(format!("tg_stall_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&temp_dir).unwrap();
    let script_path = temp_dir.join("stall.py");
    std::fs::write(
        &script_path,
        "#!/usr/bin/env python3\nimport time\ntime.sleep(10)\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o700));
    }

    let manifest = PersonalManifest {
        id: format!("stall-test-{}", uuid::Uuid::new_v4()),
        name: "Stall Test".to_string(),
        namespace: "/custom/stall-test".to_string(),
        entrypoint: script_path.to_string_lossy().to_string(),
        protocol: "stdio-stream".to_string(),
        capabilities: vec!["persistent_stdio".to_string()],
        ..Default::default()
    };

    let gen = current_generation(&manifest.id);
    let mut worker = WarmWorker::spawn(&manifest, None, gen).unwrap();
    let big_payload = vec![b'x'; 512 * 1024];
    let err = worker
        .roundtrip_with_timeout(big_payload, Duration::from_millis(120))
        .unwrap_err();
    assert_eq!(err.1, 504);
    worker.shutdown_forced();

    let mut w2 = WarmWorker::spawn(&manifest, None, current_generation(&manifest.id)).unwrap();
    let key = WorkerKey::from_manifest(&manifest, None);
    evict_personal_workers(&manifest.id);
    assert!(w2.is_alive());
    push_warm_worker(key.clone(), w2);
    assert!(pop_warm_worker(&key).0.is_none());

    // Unexpected EOF on stdout wakes immediately with 502
    let eof_script_path = temp_dir.join("eof.py");
    std::fs::write(
        &eof_script_path,
        "#!/usr/bin/env python3\nimport sys\nsys.stdin.readline()\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&eof_script_path, std::fs::Permissions::from_mode(0o700));
    }
    let eof_manifest = PersonalManifest {
        id: format!("eof-test-{}", uuid::Uuid::new_v4()),
        name: "EOF Test".to_string(),
        namespace: "/custom/eof-test".to_string(),
        entrypoint: eof_script_path.to_string_lossy().to_string(),
        protocol: "stdio-stream".to_string(),
        capabilities: vec!["persistent_stdio".to_string()],
        ..Default::default()
    };
    let started = Instant::now();
    let eof_err =
        execute_persistent_stdio(&eof_manifest, None, &serde_json::json!({"ok": 1})).unwrap_err();
    assert_eq!(eof_err.0, 502);
    assert!(started.elapsed() < Duration::from_secs(5));

    // Heavy stderr (>4 KiB) across requests must keep draining without BrokenPipe
    let noisy_script = temp_dir.join("noisy.py");
    std::fs::write(
        &noisy_script,
        "#!/usr/bin/env python3\nimport sys, json\nfor line in sys.stdin:\n    sys.stderr.write('z' * 8192 + '\\n')\n    sys.stderr.flush()\n    print(json.dumps({'status': 200, 'body': {'ok': True}}), flush=True)\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&noisy_script, std::fs::Permissions::from_mode(0o700));
    }
    let noisy_manifest = PersonalManifest {
        id: format!("noisy-test-{}", uuid::Uuid::new_v4()),
        name: "Noisy Test".to_string(),
        namespace: "/custom/noisy-test".to_string(),
        entrypoint: noisy_script.to_string_lossy().to_string(),
        protocol: "stdio-stream".to_string(),
        capabilities: vec!["persistent_stdio".to_string()],
        ..Default::default()
    };
    for _ in 0..3 {
        let ok =
            execute_persistent_stdio(&noisy_manifest, None, &serde_json::json!({"ok": 1})).unwrap();
        assert!(ok.contains("200"));
    }
    evict_personal_workers(&noisy_manifest.id);

    // Bounded stdout reader must reject lines exceeding cap without OOM
    let mut cursor = io::Cursor::new(vec![b'a'; 64]);
    let overflow = read_bounded_line(&mut cursor, 16).unwrap_err();
    assert_eq!(overflow.kind(), io::ErrorKind::InvalidData);
    let mut ok_cursor = io::Cursor::new(b"{\"ok\":true}\n".to_vec());
    assert_eq!(
        read_bounded_line(&mut ok_cursor, 64).unwrap().as_deref(),
        Some("{\"ok\":true}\n")
    );

    // Graceful eviction closes stdin EOF so child can flush cleanly
    let flush_flag = temp_dir.join("flushed.txt");
    let eof_flush_script = temp_dir.join("flush.py");
    let flush_code = format!(
        "#!/usr/bin/env python3\nimport sys, json\nfor line in sys.stdin:\n    print(json.dumps({{'status': 200}}), flush=True)\nwith open({:?}, 'w') as f:\n    f.write('ok')\n",
        flush_flag.to_string_lossy()
    );
    std::fs::write(&eof_flush_script, flush_code).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&eof_flush_script, std::fs::Permissions::from_mode(0o700));
    }
    let flush_manifest = PersonalManifest {
        id: format!("flush-test-{}", uuid::Uuid::new_v4()),
        name: "Flush Test".to_string(),
        namespace: "/custom/flush-test".to_string(),
        entrypoint: eof_flush_script.to_string_lossy().to_string(),
        protocol: "stdio-stream".to_string(),
        capabilities: vec!["persistent_stdio".to_string()],
        ..Default::default()
    };
    let ok =
        execute_persistent_stdio(&flush_manifest, None, &serde_json::json!({"ok": 1})).unwrap();
    assert!(ok.contains("200"));
    evict_personal_workers(&flush_manifest.id);
    assert_eq!(std::fs::read_to_string(&flush_flag).unwrap(), "ok");

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[test]
fn test_daemon_worker_survives_idle_reaper_while_regular_worker_expires() {
    let temp_dir = std::env::temp_dir().join(format!("tg_daemon_idle_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&temp_dir).unwrap();
    let script_path = temp_dir.join("echo.py");
    let script = "#!/usr/bin/env python3\nimport sys, json\nfor line in sys.stdin:\n    if line.strip():\n        print(json.dumps({'status': 200}), flush=True)\n";
    std::fs::write(&script_path, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o700));
    }

    let daemon_manifest = PersonalManifest {
        id: format!("daemon-test-{}", uuid::Uuid::new_v4()),
        name: "Daemon Test".to_string(),
        namespace: "/custom/daemon-test".to_string(),
        entrypoint: script_path.to_string_lossy().to_string(),
        protocol: "stdio-stream".to_string(),
        capabilities: vec!["persistent_stdio".to_string(), "video".to_string()],
        ..Default::default()
    };
    let regular_manifest = PersonalManifest {
        id: format!("regular-test-{}", uuid::Uuid::new_v4()),
        name: "Regular Test".to_string(),
        namespace: "/custom/regular-test".to_string(),
        entrypoint: script_path.to_string_lossy().to_string(),
        protocol: "stdio-stream".to_string(),
        capabilities: vec!["persistent_stdio".to_string()],
        ..Default::default()
    };

    assert!(is_long_lived_daemon_module(&daemon_manifest));
    assert!(!is_long_lived_daemon_module(&regular_manifest));

    let mut daemon_w = WarmWorker::spawn(
        &daemon_manifest,
        None,
        current_generation(&daemon_manifest.id),
    )
    .unwrap();
    let mut regular_w = WarmWorker::spawn(
        &regular_manifest,
        None,
        current_generation(&regular_manifest.id),
    )
    .unwrap();
    let old_instant = Instant::now() - WORKER_IDLE_TTL - Duration::from_secs(10);
    daemon_w.last_used = old_instant;
    regular_w.last_used = old_instant;

    assert!(
        daemon_w.is_alive(),
        "daemon worker must not expire on idle TTL"
    );
    assert!(
        !regular_w.is_alive(),
        "regular worker must expire after idle TTL"
    );

    let daemon_key = WorkerKey::from_manifest(&daemon_manifest, None);
    let regular_key = WorkerKey::from_manifest(&regular_manifest, None);
    {
        let mut guard = global_pool().lock().unwrap();
        guard
            .workers
            .entry(daemon_key.clone())
            .or_default()
            .push_back(daemon_w);
        guard
            .workers
            .entry(regular_key.clone())
            .or_default()
            .push_back(regular_w);
    }

    prune_expired_workers();

    assert!(
        pop_warm_worker(&daemon_key).0.is_some(),
        "daemon worker must survive idle reaper sweep"
    );
    assert!(
        pop_warm_worker(&regular_key).0.is_none(),
        "regular idle worker must be evicted by reaper sweep"
    );

    evict_personal_workers(&daemon_manifest.id);
    evict_personal_workers(&regular_manifest.id);
    let _ = std::fs::remove_dir_all(&temp_dir);
}
