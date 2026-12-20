//! Muse thread ID extraction, registration, retention, and gateway-owned CVM purge isolation tests.

use super::common::*;
use std::collections::HashSet;
use std::sync::Mutex;

static TEST_MUTEX: Mutex<()> = Mutex::new(());

#[test]
fn test_extract_new_thread_id() {
    let valid_rsc = r#"something something /thread/1234abcd-5678-efgh-ijkl-9876mnopqrst"\n"#;
    assert_eq!(
        extract_new_thread_id(valid_rsc),
        "1234abcd-5678-efgh-ijkl-9876mnopqrst"
    );

    let valid_rsc_2 = r#"/thread/some-id-1234"#;
    assert_eq!(extract_new_thread_id(valid_rsc_2), "some-id-1234");

    let empty_rsc = r#"/thread/ "#;
    assert_eq!(extract_new_thread_id(empty_rsc), "");

    let no_thread = r#"something else"#;
    assert_eq!(extract_new_thread_id(no_thread), "");
}

#[test]
fn test_thread_registration_and_retention() {
    let _lock = TEST_MUTEX.lock().unwrap();
    let config = test_config();

    let thread_id = "test-thread-id-12345".to_string();
    register_thread(
        thread_id.clone(),
        "https://muse.ai".to_string(),
        config.clone(),
    );

    let threads = tracked_threads().lock().unwrap();
    let found = threads.iter().find(|t| t.id == thread_id);
    assert!(found.is_some());
    assert_eq!(found.unwrap().config.museai_thread_retention_secs, 86400);
}

#[test]
fn test_thread_cleanup_active_vs_expired() {
    let _lock = TEST_MUTEX.lock().unwrap();
    let config_active = test_config();

    let mut config_expired = config_active.clone();
    config_expired.museai_thread_retention_secs = 0;

    let active_id = "thread-active-xyz".to_string();
    let expired_id = "thread-expired-abc".to_string();

    register_thread(
        active_id.clone(),
        "https://muse.ai".to_string(),
        config_active,
    );
    register_thread(
        expired_id.clone(),
        "https://muse.ai".to_string(),
        config_expired,
    );

    let deleted = cleanup_tracked_threads_once();
    assert!(deleted >= 1);

    let threads = tracked_threads().lock().unwrap();
    assert!(!threads.iter().any(|t| t.id == expired_id));
    assert!(threads.iter().any(|t| t.id == active_id));
}

#[test]
fn test_thread_persistence_and_restart_recovery() {
    let _lock = TEST_MUTEX.lock().unwrap();
    let config = test_config();
    let thread_id = "test-persist-recover-thread-999".to_string();

    register_thread(thread_id.clone(), "https://muse.ai".to_string(), config);

    let disk_file = toolcase_gateway::museai::threads::thread_state_dir()
        .join(format!("thread-{thread_id}.json"));
    assert!(disk_file.exists());

    {
        let mut threads = tracked_threads().lock().unwrap();
        threads.retain(|t| t.id != thread_id);
        assert!(!threads.iter().any(|t| t.id == thread_id));
    }

    let deleted = toolcase_gateway::museai::threads::cleanup_tracked_threads_with_ttl(0);
    assert!(deleted >= 1);
    assert!(!disk_file.exists());
}

#[test]
fn test_unregister_thread_removes_from_disk_and_memory() {
    let _lock = TEST_MUTEX.lock().unwrap();
    let config = test_config();
    let thread_id = "test-unregister-thread-888".to_string();

    register_thread(thread_id.clone(), "https://muse.ai".to_string(), config);

    let disk_file = toolcase_gateway::museai::threads::thread_state_dir()
        .join(format!("thread-{thread_id}.json"));
    assert!(disk_file.exists());

    toolcase_gateway::museai::threads::unregister_thread(&thread_id);

    assert!(!disk_file.exists());
    let threads = tracked_threads().lock().unwrap();
    assert!(!threads.iter().any(|t| t.id == thread_id));
}

#[test]
fn test_delete_cvm_session_over_noise_guards() {
    let config = test_config();
    let res_empty = toolcase_gateway::museai::delete_cvm_session_over_noise("", &config);
    assert!(res_empty.is_ok());

    let res_no_creds =
        toolcase_gateway::museai::delete_cvm_session_over_noise("session-123", &config);
    assert!(res_no_creds.is_err());
    assert_eq!(
        res_no_creds.unwrap_err().kind(),
        std::io::ErrorKind::NotFound
    );
}

#[test]
fn test_delete_muse_thread_graceful_handling() {
    let config = test_config();
    let res_empty = toolcase_gateway::museai::delete_muse_thread("https://muse.ai", "", &config);
    assert!(res_empty.is_ok());

    let res_offline = toolcase_gateway::museai::delete_muse_thread(
        "https://127.0.0.1:9999",
        "offline-thread-1",
        &config,
    );
    assert!(res_offline.is_ok());
}

#[test]
fn test_purge_remote_cvm_threads_older_than_guards() {
    let _lock = TEST_MUTEX.lock().unwrap();
    let config = test_config();
    let res = toolcase_gateway::museai::purge_remote_cvm_threads_older_than(7200, &config);
    assert!(res.is_ok());
    assert_eq!(res.unwrap(), 0);
}

#[test]
fn test_cleanup_cycle_with_ttl_run() {
    let _lock = TEST_MUTEX.lock().unwrap();
    let (_threads, _jobs) = toolcase_gateway::museai::cleanup_cycle_with_ttl(7200);
}

#[test]
fn test_cleanup_cycle_with_config_run() {
    let _lock = TEST_MUTEX.lock().unwrap();
    let config = test_config();
    let (_threads, _jobs) = toolcase_gateway::museai::cleanup_cycle_with_config(7200, &config);
}

#[test]
fn test_extract_session_timestamp() {
    let s_sec = serde_json::json!({
        "session_id": "s1",
        "created_at": 1729828800
    });
    assert_eq!(
        toolcase_gateway::museai::extract_session_timestamp(&s_sec),
        1729828800
    );

    let s_ms = serde_json::json!({
        "session_id": "s2",
        "created_at": 1792908302000u64
    });
    assert_eq!(
        toolcase_gateway::museai::extract_session_timestamp(&s_ms),
        1792908302
    );

    let s_float = serde_json::json!({
        "session_id": "s3",
        "created_at": 1729828800.5
    });
    assert_eq!(
        toolcase_gateway::museai::extract_session_timestamp(&s_float),
        1729828800
    );

    let s_str = serde_json::json!({
        "session_id": "s4",
        "created_at": "1792908302000"
    });
    assert_eq!(
        toolcase_gateway::museai::extract_session_timestamp(&s_str),
        1792908302
    );

    let s_updated = serde_json::json!({
        "session_id": "s5",
        "updated_at": 1729829900
    });
    assert_eq!(
        toolcase_gateway::museai::extract_session_timestamp(&s_updated),
        1729829900
    );

    let s_empty = serde_json::json!({
        "session_id": "s6"
    });
    assert_eq!(
        toolcase_gateway::museai::extract_session_timestamp(&s_empty),
        0
    );
}

#[test]
fn test_session_list_structure_compatibility() {
    let nested = serde_json::json!({
        "ok": true,
        "result": {
            "sessions": [
                {
                    "session_id": "nested-1",
                    "is_primary": false,
                    "is_thread": true,
                    "created_at": 1792908302000u64
                }
            ]
        }
    });

    let sessions_nested = nested
        .get("result")
        .and_then(|r| r.get("sessions"))
        .and_then(|s| s.as_array())
        .or_else(|| nested.get("sessions").and_then(|s| s.as_array()));

    assert!(sessions_nested.is_some());
    assert_eq!(sessions_nested.unwrap().len(), 1);

    let flat = serde_json::json!({
        "sessions": [
            {
                "session_id": "flat-1",
                "is_primary": false,
                "is_thread": true,
                "created_at": 1729828800
            }
        ]
    });

    let sessions_flat = flat
        .get("result")
        .and_then(|r| r.get("sessions"))
        .and_then(|s| s.as_array())
        .or_else(|| flat.get("sessions").and_then(|s| s.as_array()));

    assert!(sessions_flat.is_some());
    assert_eq!(sessions_flat.unwrap().len(), 1);
}

#[test]
fn test_handle_museai_threads_cleanup_run() {
    use std::io::Read;
    use std::net::{TcpListener, TcpStream};

    let _lock = TEST_MUTEX.lock().unwrap();
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();

    let client_handle = std::thread::spawn(move || {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).unwrap();
        String::from_utf8_lossy(&buf).to_string()
    });

    let (mut server_stream, _) = listener.accept().unwrap();
    let config = test_config();
    let body = br#"{"older_than_secs": 7200}"#;

    let res = toolcase_gateway::museai::handle_museai_threads_cleanup_run(
        &mut server_stream,
        &config,
        body,
    );
    assert!(res.is_ok());
    drop(server_stream);

    let client_res = client_handle.join().unwrap();
    assert!(client_res.starts_with("HTTP/1.1 200 OK"));
    assert!(client_res.contains(r#""object":"threads.cleanup""#));
    assert!(client_res.contains(r#""retention_secs":7200"#));
    assert!(client_res.contains(r#""status":"completed""#));
}

#[test]
fn test_cleanup_stats_and_worker_config() {
    let _lock = TEST_MUTEX.lock().unwrap();
    let mut config = test_config();
    config.museai_auto_cleanup_threads = true;
    config.museai_thread_retention_secs = 1800;
    config.museai_cleanup_interval_secs = 60;

    let initial_stats = toolcase_gateway::museai::get_cleanup_stats();
    let initial_cycles = initial_stats.total_cycles_run;

    let (_threads_purged, _jobs_purged) = toolcase_gateway::museai::cleanup_cycle_with_config(
        config.museai_thread_retention_secs,
        &config,
    );

    let updated_stats = toolcase_gateway::museai::get_cleanup_stats();
    assert!(updated_stats.total_cycles_run > initial_cycles);
    assert!(updated_stats.last_run_timestamp > 0);
}

#[test]
fn test_gateway_owned_remote_cvm_purge_never_deletes_untracked_customer_sessions() {
    use snow::params::NoiseParams;
    use snow::Builder;
    use std::net::TcpListener;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};
    use toolcase_gateway::museai::noise::{MuseNoiseSession, NOISE_PATTERN_XX};
    use toolcase_gateway::museai::protocol::{decode_transport_frame, encode_transport_frames};
    use toolcase_gateway::museai::threads::{
        clear_in_memory_tracked_threads, gateway_owned_thread_ids,
        purge_remote_cvm_threads_older_than, purge_remote_cvm_threads_over_session,
        register_thread_with_account, should_purge_remote_cvm_session,
    };
    use toolcase_gateway::museai::transport::MuseWebSocket;
    use tungstenite::Message;

    fn write_vi(mut v: u64, out: &mut Vec<u8>) {
        while v >= 0x80 {
            out.push((v as u8) | 0x80);
            v >>= 7;
        }
        out.push(v as u8);
    }
    fn read_vi(buf: &[u8], pos: &mut usize) -> Option<u64> {
        let mut v = 0u64;
        for shift in (0..=63).step_by(7) {
            let b = *buf.get(*pos)?;
            *pos += 1;
            v |= u64::from(b & 0x7f) << shift;
            if b & 0x80 == 0 {
                return Some(v);
            }
        }
        None
    }
    fn parse_fields(input: &[u8]) -> Vec<(u64, Vec<u8>)> {
        let mut out = Vec::new();
        let mut pos = 0usize;
        while pos < input.len() {
            let Some(tag) = read_vi(input, &mut pos) else {
                break;
            };
            match tag & 7 {
                0 => {
                    if read_vi(input, &mut pos).is_none() {
                        break;
                    }
                }
                2 => {
                    let Some(len) = read_vi(input, &mut pos) else {
                        break;
                    };
                    let end = pos.saturating_add(len as usize);
                    if end > input.len() {
                        break;
                    }
                    out.push((tag >> 3, input[pos..end].to_vec()));
                    pos = end;
                }
                _ => break,
            }
        }
        out
    }

    let _lock = TEST_MUTEX.lock().unwrap();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    let owned = HashSet::from(["gw-expired".to_string(), "gw-fresh".to_string()]);
    assert!(!should_purge_remote_cvm_session(
        "customer-ai1085-thread",
        false,
        now - 9_000,
        now,
        3_600,
        &owned
    ));
    assert!(!should_purge_remote_cvm_session(
        "gw-expired",
        true,
        now - 9_000,
        now,
        3_600,
        &owned
    ));
    assert!(!should_purge_remote_cvm_session(
        "gw-fresh",
        false,
        now - 60,
        now,
        3_600,
        &owned
    ));
    assert!(should_purge_remote_cvm_session(
        "gw-expired",
        false,
        now - 3_601,
        now,
        3_600,
        &owned
    ));

    let tmp_dir = std::env::temp_dir().join(format!("tg_thread_iso_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let prev_state_dir = std::env::var("GW_STATE_DIR").ok();
    std::env::set_var("GW_STATE_DIR", &tmp_dir);
    clear_in_memory_tracked_threads();

    let mut cfg = test_config();
    cfg.museai_base_url = "http://127.0.0.1:1".to_string();
    cfg.museai_cookie = "hatch_sess=should_not_dial".to_string();
    assert_eq!(purge_remote_cvm_threads_older_than(3_600, &cfg).unwrap(), 0);

    register_thread_with_account(
        "gw-expired-session".to_string(),
        "https://muse.ai".to_string(),
        cfg.clone(),
        Some("muse-acc-1".to_string()),
    );
    register_thread_with_account(
        "gw-fresh-session".to_string(),
        "https://muse.ai".to_string(),
        cfg,
        Some("muse-acc-1".to_string()),
    );
    let live_owned = gateway_owned_thread_ids();
    assert!(live_owned.contains("gw-expired-session"));
    assert!(!live_owned.contains("customer-web-chat-ai1085"));

    let sessions_json = serde_json::json!({
        "result": {
            "sessions": [
                {"session_id": "primary-session", "is_primary": true, "updated_at": now - 9_000},
                {"session_id": "customer-web-chat-ai1085", "is_primary": false, "updated_at": now - 9_000},
                {"session_id": "gw-fresh-session", "is_primary": false, "updated_at": now - 60},
                {"session_id": "gw-expired-session", "is_primary": false, "updated_at": now - 7_200}
            ]
        }
    });

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let ws_url = format!("ws://{addr}/v1/noise");
    let srv = std::thread::spawn(move || {
        let ok_json = serde_json::json!({"ok": true});
        let mut deleted = Vec::<String>::new();
        let (stream, _) = listener.accept().unwrap();
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let mut ws = tungstenite::accept(stream).unwrap();
        let params: NoiseParams = "Noise_XX_25519_AESGCM_SHA256".parse().unwrap();
        let kp = Builder::new(params).generate_keypair().unwrap();
        let mut hs = Builder::new("Noise_XX_25519_AESGCM_SHA256".parse().unwrap())
            .local_private_key(&kp.private)
            .unwrap()
            .build_responder()
            .unwrap();
        let mut buf = vec![0u8; 65535];
        let Message::Binary(m1) = ws.read().unwrap() else {
            panic!("m1");
        };
        let _ = hs.read_message(&m1, &mut buf).unwrap();
        let n2 = hs.write_message(&[], &mut buf).unwrap();
        ws.send(Message::Binary(buf[..n2].to_vec())).unwrap();
        let Message::Binary(m3) = ws.read().unwrap() else {
            panic!("m3");
        };
        let _ = hs.read_message(&m3, &mut buf).unwrap();
        let mut transport = hs.into_transport_mode().unwrap();

        while let Ok(Message::Binary(cipher)) = ws.read() {
            let Ok(n) = transport.read_message(&cipher, &mut buf) else {
                break;
            };
            let tf = decode_transport_frame(&buf[..n]).unwrap();
            let sf = parse_fields(&tf.payload)
                .into_iter()
                .find(|(f, _)| *f == 2)
                .unwrap()
                .1;
            let mut pos = 0usize;
            let _tag1 = read_vi(&sf, &mut pos).unwrap();
            let stream_id = read_vi(&sf, &mut pos).unwrap();
            let _tag2 = read_vi(&sf, &mut pos).unwrap();
            let app_len = read_vi(&sf, &mut pos).unwrap() as usize;
            let app_fields = parse_fields(&sf[pos..pos + app_len]);
            let path = app_fields
                .iter()
                .find(|(f, _)| *f == 2)
                .map(|(_, b)| String::from_utf8_lossy(b).to_string())
                .unwrap_or_default();
            if path == "/api/session/delete" {
                if let Some((_, b)) = app_fields.iter().find(|(f, _)| *f == 4) {
                    if let Ok(v) = serde_json::from_slice::<serde_json::Value>(b) {
                        if let Some(sid) = v.get("session_id").and_then(|s| s.as_str()) {
                            deleted.push(sid.to_string());
                        }
                    }
                }
            }
            let body_bytes = serde_json::to_vec(if path == "/api/session/list" {
                &sessions_json
            } else {
                &ok_json
            })
            .unwrap();
            let mut app_resp = Vec::new();
            write_vi(1 << 3, &mut app_resp);
            write_vi(200, &mut app_resp);
            write_vi((3 << 3) | 2, &mut app_resp);
            write_vi(body_bytes.len() as u64, &mut app_resp);
            app_resp.extend_from_slice(&body_bytes);
            write_vi(4 << 3, &mut app_resp);
            write_vi(1, &mut app_resp);
            let mut svc_frame = Vec::new();
            write_vi(1 << 3, &mut svc_frame);
            write_vi(stream_id, &mut svc_frame);
            write_vi((3 << 3) | 2, &mut svc_frame);
            write_vi(app_resp.len() as u64, &mut svc_frame);
            svc_frame.extend_from_slice(&app_resp);
            let mut svc_resp = Vec::new();
            write_vi((1 << 3) | 2, &mut svc_resp);
            write_vi(svc_frame.len() as u64, &mut svc_resp);
            svc_resp.extend_from_slice(&svc_frame);
            for frame in encode_transport_frames(1, &svc_resp).unwrap() {
                let mut enc = vec![0u8; frame.len() + 64];
                let n_enc = transport.write_message(&frame, &mut enc).unwrap();
                if ws.send(Message::Binary(enc[..n_enc].to_vec())).is_err() {
                    break;
                }
            }
        }
        deleted
    });

    let mut ws = MuseWebSocket::connect(&ws_url, "http://127.0.0.1", "hatch_sess=e2e").unwrap();
    let mut noise = MuseNoiseSession::new_initiator(NOISE_PATTERN_XX, None).unwrap();
    noise.perform_client_handshake(&mut ws, "notary").unwrap();
    let purged =
        purge_remote_cvm_threads_over_session(&mut ws, &mut noise, 3_600, &live_owned).unwrap();
    drop(ws);
    assert_eq!(purged, 1);
    let deleted_sids = srv.join().unwrap();
    assert_eq!(deleted_sids, vec!["gw-expired-session".to_string()]);

    clear_in_memory_tracked_threads();
    if let Some(prev) = prev_state_dir {
        std::env::set_var("GW_STATE_DIR", prev);
    } else {
        std::env::remove_var("GW_STATE_DIR");
    }
    let _ = std::fs::remove_dir_all(tmp_dir);
}
