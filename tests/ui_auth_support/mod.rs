//! Shared isolated-store fixtures and raw HTTP helpers for UI auth integration tests.
#![allow(dead_code)]

use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use toolcase_gateway::config::{Config, ConfigStore};
use toolcase_gateway::http::{read_response_head, ResponseHead};
use toolcase_gateway::routes::route_request;
use toolcase_gateway::storage::{DatabaseEngine, SqliteStorage, StorageRepository};

pub fn send_request(
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
    store: &ConfigStore,
) -> (ResponseHead, Vec<u8>) {
    // Allow headroom for unoptimized debug-mode 600k PBKDF2 hashing under parallel test load.
    let timeout = Duration::from_secs(20);
    let deadline = Instant::now() + timeout;
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind listener");
    let port = listener.local_addr().expect("local addr").port();
    let store_clone = store.clone();
    let handle = thread::spawn(move || {
        let (client, _) = listener.accept().expect("accept");
        let _ = route_request(client, &store_clone);
    });

    let mut client = TcpStream::connect(("127.0.0.1", port)).expect("connect");
    client
        .set_read_timeout(Some(timeout))
        .expect("set read timeout");
    client
        .set_write_timeout(Some(timeout))
        .expect("set write timeout");

    let mut head_buf =
        format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n");
    for (k, v) in headers {
        head_buf.push_str(&format!("{k}: {v}\r\n"));
    }
    head_buf.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
    client.write_all(head_buf.as_bytes()).expect("write head");
    if !body.is_empty() {
        client.write_all(body).expect("write body");
    }
    client.flush().expect("flush");

    client
        .set_read_timeout(Some(remaining_until(deadline, method, path)))
        .expect("set head read timeout");
    let head = read_response_head(&mut client)
        .unwrap_or_else(|e| panic!("read head for {method} {path} failed: {e}"));
    let mut resp_body = head.buffered_body.clone();
    client
        .set_read_timeout(Some(remaining_until(deadline, method, path)))
        .expect("set body read timeout");
    if let Err(e) = client.read_to_end(&mut resp_body) {
        panic!("read body for {method} {path} failed: {e}");
    }
    assert!(
        Instant::now() < deadline,
        "response for {method} {path} exceeded the request deadline"
    );

    while !handle.is_finished() {
        assert!(
            Instant::now() < deadline,
            "worker thread timed out handling {method} {path}"
        );
        thread::sleep(Duration::from_millis(5));
    }
    handle.join().expect("join");
    (head, resp_body)
}

/// Returns the time left before `deadline`, failing the test once the budget is spent.
fn remaining_until(deadline: Instant, method: &str, path: &str) -> Duration {
    let left = deadline.saturating_duration_since(Instant::now());
    assert!(
        !left.is_zero(),
        "request deadline elapsed before reading response for {method} {path}"
    );
    left
}

pub fn extract_cookie_pair(head: &ResponseHead) -> Option<String> {
    for (k, v) in &head.headers {
        if k.eq_ignore_ascii_case("set-cookie") && v.starts_with("gw_session=") {
            return v.split(';').next().map(str::to_string);
        }
    }
    None
}

pub struct TempDirGuard {
    pub path: PathBuf,
}

impl TempDirGuard {
    pub fn new(prefix: &str) -> Self {
        let path = std::env::temp_dir().join(format!("{prefix}_{}", uuid::Uuid::new_v4()));
        let guard = Self { path };
        fs::create_dir_all(&guard.path).expect("create temp dir");
        guard
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

pub struct AuthFixture {
    // Declared before `_temp_dir` so `ConfigStore` (and its SQLite handles) closes before cleanup.
    pub store: ConfigStore,
    _temp_dir: TempDirGuard,
}

pub fn make_isolated_store(password: &str) -> AuthFixture {
    let temp_dir = TempDirGuard::new("gw_ui_auth");
    let dir = &temp_dir.path;
    let db_path = dir.join("gateway.db");
    let cfg_path = dir.join("gateway_config.json");
    let env_path = dir.join(".env");
    let storage: Arc<dyn StorageRepository> =
        Arc::new(SqliteStorage::open(DatabaseEngine::Sqlite(db_path), dir).expect("open sqlite"));
    let mut cfg = Config::default();
    if !password.is_empty() {
        cfg.ui_auth_password_hash = toolcase_gateway::features::auth::hash_password(password);
    }
    let store = ConfigStore::new_with_limits_config_file_and_storage(
        cfg,
        env_path,
        cfg_path,
        256,
        64 * 1024 * 1024,
        storage,
    );
    AuthFixture {
        store,
        _temp_dir: temp_dir,
    }
}
