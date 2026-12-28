//! E2E regression tests for `toolcase-gateway v0.17.3` & `v0.18.1`:
//! 1. Zero-copy `x-gateway-sendfile` streaming of >80 MiB MP4 videos over `/custom/muse-ai`
//!    without triggering `502 Bad Gateway` at the 96 MiB `stdio-stream` stdout line ceiling.
//! 2. Canonical media-root jail blocking path-traversal/secret-file `x-gateway-sendfile` targets.
//! 3. External/reverse-proxied public media auth lock (`Cf-Connecting-Ip`, `Cf-Ray`,
//!    `X-Forwarded-For` -> `401 Unauthorized` when anonymous, `200`/`206` with `gw_session`,
//!    and seamless `200`/`206` on direct local `127.0.0.1` loopback for `tg-bot`).
//! 4. Opt-in `GW_TRUST_LOOPBACK=true` allowing direct loopback tools (`OpenMontage`, `tg-bot`)
//!    without headers while strictly enforcing `GW_API_KEY` on Cloudflare/external requests.

mod ui_auth_support;

use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::thread;
use toolcase_gateway::config::{Config, ConfigStore};
use toolcase_gateway::features::auth::ApiKeyGuard;
use toolcase_gateway::gateway::modules::PersonalManifest;
use toolcase_gateway::http::{header_value, read_response_head};
use toolcase_gateway::routes::route_request;
use toolcase_gateway::storage::{DatabaseEngine, SqliteStorage, StorageRepository};
use ui_auth_support::{send_request, TempDirGuard};

static STATE_ENV_LOCK: Mutex<()> = Mutex::new(());

fn write_large_80mib_mp4(media_dir: &Path, job_id: &str) -> std::path::PathBuf {
    fs::create_dir_all(media_dir).expect("create media dir");
    let total_size: u64 = 80 * 1024 * 1024;
    let mp4_path = media_dir.join(format!("{job_id}.mp4"));
    let mut f = File::create(&mp4_path).expect("create 80MiB mp4");
    f.write_all(b"\x00\x00\x00\x20ftypisom\x00\x00\x02\x00isomiso2avc1mp41")
        .expect("write ftyp");
    let tail = b"GW_SENDFILE_80MIB_TAIL_OK";
    f.seek(SeekFrom::Start(total_size - tail.len() as u64))
        .expect("seek tail");
    f.write_all(tail).expect("write tail");
    f.flush().expect("flush");
    mp4_path
}

fn install_sendfile_mock_module(
    state_dir: &Path,
    mp4_path: &Path,
    non_media_path: &Path,
) -> PersonalManifest {
    let mod_dir = state_dir.join("modules/muse-ai");
    fs::create_dir_all(&mod_dir).expect("create mod dir");
    let script_path = mod_dir.join("run.sh");
    let mp4_canon = fs::canonicalize(mp4_path).expect("canon mp4");
    let non_media_canon = fs::canonicalize(non_media_path).expect("canon non-media");

    let script = format!(
        r#"#!/usr/bin/env python3
import json, sys

MP4_PATH = {mp4:?}
NON_MEDIA_PATH = {nm:?}
TOTAL_LEN = 80 * 1024 * 1024

for raw in sys.stdin:
    line = raw.strip()
    if not line:
        continue
    req = json.loads(line)
    path = req.get("path", "")
    headers = dict((k.lower(), v) for k, v in req.get("headers", []))
    assert headers.get("x-gateway-sendfile-capable") == "1", "gateway must advertise sendfile capability"
    assert "x-gateway-sendfile" not in headers, "untrusted client x-gateway-sendfile must be stripped"

    if "outside-root" in path:
        resp = {{
            "status": 200,
            "headers": {{
                "content-type": "video/mp4",
                "content-length": "16",
                "x-gateway-sendfile": NON_MEDIA_PATH,
            }},
            "body": "",
            "body_b64": "",
        }}
    elif "range" in headers and headers["range"].startswith("bytes="):
        spec = headers["range"].split("=", 1)[1]
        s_str, e_str = spec.split("-", 1)
        start = int(s_str)
        end = int(e_str) if e_str else (TOTAL_LEN - 1)
        length = end - start + 1
        resp = {{
            "status": 206,
            "headers": {{
                "content-type": "video/mp4",
                "accept-ranges": "bytes",
                "content-range": f"bytes {{start}}-{{end}}/{{TOTAL_LEN}}",
                "content-length": str(length),
                "x-gateway-sendfile": MP4_PATH,
                "x-gateway-sendfile-range": f"{{start}}-{{end}}",
            }},
            "body": "",
            "body_b64": "",
        }}
    else:
        resp = {{
            "status": 200,
            "headers": {{
                "content-type": "video/mp4",
                "accept-ranges": "bytes",
                "content-disposition": 'inline; filename="video-80mib.mp4"',
                "content-length": str(TOTAL_LEN),
                "x-gateway-sendfile": MP4_PATH,
            }},
            "body": "",
            "body_b64": "",
        }}
    sys.stdout.write(json.dumps(resp) + "\n")
    sys.stdout.flush()
"#,
        mp4 = mp4_canon.to_string_lossy(),
        nm = non_media_canon.to_string_lossy(),
    );
    fs::write(&script_path, script).expect("write mock module script");
    fs::set_permissions(&script_path, fs::Permissions::from_mode(0o700)).expect("chmod 0700");

    PersonalManifest {
        id: "muse-ai".to_string(),
        name: "Muse AI Standalone".to_string(),
        short_name: Some("Muse AI".to_string()),
        version: "0.2.10".to_string(),
        namespace: "/custom/muse-ai".to_string(),
        entrypoint: script_path.to_string_lossy().to_string(),
        protocol: "stdio-stream".to_string(),
        capabilities: vec!["video".to_string(), "persistent_stdio".to_string()],
        icon: None,
        config_schema: None,
        permissions: vec![],
        group: None,
        source: None,
        tools: None,
        doc_url: None,
        doc_content: None,
        database: None,
        preserve_paths: Vec::new(),
    }
}

#[test]
fn zero_copy_80mib_video_sendfile_and_external_public_media_auth_lock_e2e() {
    let _env_guard = STATE_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::remove_var("GW_TRUST_LOOPBACK");
    let temp_dir = TempDirGuard::new("gw_sendfile_auth_v0173");
    let state_dir = temp_dir.path.clone();
    std::env::set_var("GW_STATE_DIR", &state_dir);

    let storage: Arc<dyn StorageRepository> = Arc::new(
        SqliteStorage::open(
            DatabaseEngine::Sqlite(state_dir.join("gateway.db")),
            &state_dir,
        )
        .expect("open sqlite"),
    );
    let store = ConfigStore::new_with_limits_config_file_and_storage(
        Config::default(),
        state_dir.join(".env"),
        state_dir.join("gateway_config.json"),
        256,
        64 * 1024 * 1024,
        storage,
    );

    let non_media_file = state_dir.join("gateway_config.json");
    fs::write(&non_media_file, br#"{"marker":"outside-media-root"}"#)
        .expect("write non-media file");

    let job_id = "video-80mib-e2e";
    let mp4_path = write_large_80mib_mp4(&state_dir.join("media"), job_id);
    let manifest = install_sendfile_mock_module(&state_dir, &mp4_path, &non_media_file);

    {
        let reg = store.module_registry();
        let mut guard = reg.write().expect("registry write lock");
        guard
            .register_personal_module(manifest)
            .expect("register personal muse-ai");
    }

    // 1. Anonymous external requests (Cloudflare Tunnel / X-Forwarded-For) MUST be blocked with 401!
    for ext_headers in [
        vec![
            ("Cf-Connecting-Ip", "203.0.113.55"),
            ("Cf-Ray", "8f1234567890-SJC"),
        ],
        vec![("X-Forwarded-For", "198.51.100.42")],
        vec![("Forwarded", "for=192.0.2.88;proto=https")],
    ] {
        let (h_custom, _) = send_request(
            "GET",
            &format!("/custom/muse-ai/v1/videos/{job_id}/content"),
            &ext_headers,
            b"",
            &store,
        );
        assert_eq!(
            h_custom.status, 401,
            "anonymous external request to /custom/muse-ai media must return 401"
        );

        let (h_builtin, _) = send_request(
            "GET",
            &format!("/muse-ai/v1/videos/{job_id}/content"),
            &ext_headers,
            b"",
            &store,
        );
        assert_eq!(
            h_builtin.status, 401,
            "anonymous external request to /muse-ai media must return 401"
        );
    }

    // 2. Direct local 127.0.0.1 loopback (`tg-bot`) streams the full 80 MiB MP4 via sendfile (200 OK, zero 502!)
    let total_size: u64 = 80 * 1024 * 1024;
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let store_bg = store.clone();
    let srv = thread::spawn(move || {
        let (client, _) = listener.accept().expect("accept");
        route_request(client, &store_bg).expect("route 80MiB sendfile");
    });

    let mut client = TcpStream::connect(("127.0.0.1", port)).expect("connect");
    write!(
        client,
        "GET /custom/muse-ai/v1/videos/{job_id}/content HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Gateway-Sendfile: /etc/hosts\r\nConnection: close\r\n\r\n"
    )
    .expect("write get");
    client.flush().expect("flush");

    let head = read_response_head(&mut client).expect("read response head");
    assert_eq!(head.status, 200);
    assert_eq!(
        header_value(&head.headers, "content-type"),
        Some("video/mp4")
    );
    assert_eq!(
        header_value(&head.headers, "content-length"),
        Some("83886080")
    );
    assert_eq!(
        header_value(&head.headers, "x-gateway-sendfile"),
        None,
        "internal sendfile header must never leak to HTTP clients"
    );

    let mut total_read = head.buffered_body.len() as u64;
    let mut prefix = head.buffered_body.clone();
    let mut rolling_tail = head.buffered_body.clone();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = client.read(&mut buf).expect("stream 80MiB body");
        if n == 0 {
            break;
        }
        if prefix.len() < 32 {
            let take = (32 - prefix.len()).min(n);
            prefix.extend_from_slice(&buf[..take]);
        }
        total_read += n as u64;
        rolling_tail.extend_from_slice(&buf[..n]);
        if rolling_tail.len() > 64 {
            let drop_n = rolling_tail.len() - 64;
            rolling_tail.drain(..drop_n);
        }
    }
    srv.join().expect("join");
    assert_eq!(total_read, total_size);
    assert_eq!(&prefix[4..12], b"ftypisom");
    assert!(rolling_tail.ends_with(b"GW_SENDFILE_80MIB_TAIL_OK"));

    // 3. Direct local 127.0.0.1 Range seek at tail of 80 MiB MP4 returns exact 25-byte tail (206)
    let tail_start = total_size - 25;
    let tail_end = total_size - 1;
    let range_hdr = format!("bytes={tail_start}-{tail_end}");
    let (r_head, r_body) = send_request(
        "GET",
        &format!("/custom/muse-ai/v1/videos/{job_id}/content"),
        &[("Range", &range_hdr)],
        b"",
        &store,
    );
    assert_eq!(r_head.status, 206);
    assert_eq!(r_body.as_slice(), b"GW_SENDFILE_80MIB_TAIL_OK");

    // 4. Path-traversal / non-media sendfile target outside media/ is rejected with 502!
    let (evil_head, evil_body) = send_request(
        "GET",
        "/custom/muse-ai/v1/videos/outside-root/content",
        &[],
        b"",
        &store,
    );
    assert_eq!(evil_head.status, 502);
    assert!(
        !String::from_utf8_lossy(&evil_body).contains("outside-media-root"),
        "rejected sendfile path must disclose zero file contents"
    );

    // 5. Authenticated external caller (`Cf-Connecting-Ip` + valid `gw_session` OR Bearer token) succeeds!
    let issued_tok = store
        .ui_auth()
        .create_session("admin", 3600)
        .expect("issue ephemeral session");
    let session_cookie = format!("gw_session={issued_tok}");

    let (auth_ext_head, auth_ext_body) = send_request(
        "GET",
        &format!("/custom/muse-ai/v1/videos/{job_id}/content"),
        &[
            ("Cf-Connecting-Ip", "203.0.113.55"),
            ("Cf-Ray", "8f1234567890-SJC"),
            ("Cookie", &session_cookie),
            ("Range", &range_hdr),
        ],
        b"",
        &store,
    );
    assert_eq!(auth_ext_head.status, 206);
    assert_eq!(auth_ext_body.as_slice(), b"GW_SENDFILE_80MIB_TAIL_OK");

    // 6. Verify ApiKeyGuard + GW_TRUST_LOOPBACK behavior
    let runtime_tok = uuid::Uuid::new_v4().to_string();
    let bearer_hdr = format!("Bearer {runtime_tok}");
    let store_with_key = store
        .clone()
        .with_api_key_guard(Arc::new(ApiKeyGuard::from_keys(vec![runtime_tok.clone()])));

    // Default (GW_TRUST_LOOPBACK unset): even direct loopback requires API key
    let (strict_loop_head, _) = send_request(
        "GET",
        &format!("/custom/muse-ai/v1/videos/{job_id}/content"),
        &[("Range", &range_hdr)],
        b"",
        &store_with_key,
    );
    assert_eq!(strict_loop_head.status, 401);

    // Opt-in GW_TRUST_LOOPBACK=true: direct loopback passes without key, while Cloudflare/external still enforces key!
    std::env::set_var("GW_TRUST_LOOPBACK", "true");
    let (trusted_loop_head, trusted_loop_body) = send_request(
        "GET",
        &format!("/custom/muse-ai/v1/videos/{job_id}/content"),
        &[("Range", &range_hdr)],
        b"",
        &store_with_key,
    );
    assert_eq!(trusted_loop_head.status, 206);
    assert_eq!(trusted_loop_body.as_slice(), b"GW_SENDFILE_80MIB_TAIL_OK");

    let (unauth_cf_head, _) = send_request(
        "GET",
        &format!("/custom/muse-ai/v1/videos/{job_id}/content"),
        &[
            ("Cf-Connecting-Ip", "203.0.113.55"),
            ("Cf-Ray", "8f1234567890-SJC"),
            ("Range", &range_hdr),
        ],
        b"",
        &store_with_key,
    );
    assert_eq!(
        unauth_cf_head.status, 401,
        "Cloudflare Tunnel request without key must remain 401 even when GW_TRUST_LOOPBACK=true"
    );

    let (key_ext_head, key_ext_body) = send_request(
        "GET",
        &format!("/custom/muse-ai/v1/videos/{job_id}/content"),
        &[
            ("Cf-Connecting-Ip", "203.0.113.55"),
            ("Authorization", &bearer_hdr),
            ("Range", &range_hdr),
        ],
        b"",
        &store_with_key,
    );
    assert_eq!(key_ext_head.status, 206);
    assert_eq!(key_ext_body.as_slice(), b"GW_SENDFILE_80MIB_TAIL_OK");

    let (x_api_ext_head, x_api_ext_body) = send_request(
        "GET",
        &format!("/custom/muse-ai/v1/videos/{job_id}/content"),
        &[
            ("Cf-Connecting-Ip", "203.0.113.55"),
            ("X-API-Key", &runtime_tok),
            ("Range", &range_hdr),
        ],
        b"",
        &store_with_key,
    );
    assert_eq!(x_api_ext_head.status, 206);
    assert_eq!(x_api_ext_body.as_slice(), b"GW_SENDFILE_80MIB_TAIL_OK");

    std::env::remove_var("GW_TRUST_LOOPBACK");
    toolcase_gateway::modules::personal::evict_personal_workers("muse-ai");
}
