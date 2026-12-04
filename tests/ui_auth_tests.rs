//! End-to-end integration tests for UI-only auth middleware and /login flows.

use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use toolcase_gateway::config::{Config, ConfigStore};
use toolcase_gateway::gateway::modules::PersonalManifest;
use toolcase_gateway::http::{header_value, read_response_head, ResponseHead};
use toolcase_gateway::routes::route_request;
use toolcase_gateway::storage::{DatabaseEngine, SqliteStorage, StorageRepository};

fn send_request(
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

    let head = read_response_head(&mut client)
        .unwrap_or_else(|e| panic!("read head for {method} {path} failed: {e}"));
    let mut resp_body = head.buffered_body.clone();
    if let Err(e) = client.read_to_end(&mut resp_body) {
        panic!("read body for {method} {path} failed: {e}");
    }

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

fn extract_cookie_pair(head: &ResponseHead) -> Option<String> {
    for (k, v) in &head.headers {
        if k.eq_ignore_ascii_case("set-cookie") && v.starts_with("gw_session=") {
            return v.split(';').next().map(str::to_string);
        }
    }
    None
}

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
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

struct AuthFixture {
    // Declared before `_temp_dir` so `ConfigStore` (and its SQLite handles) closes before cleanup.
    store: ConfigStore,
    _temp_dir: TempDirGuard,
}

fn make_isolated_store(password: &str) -> AuthFixture {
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

#[test]
fn unauthenticated_ui_pages_redirect_to_login_and_ui_apis_return_401() {
    let fixture = make_isolated_store("TestSecret123!");
    let store = &fixture.store;

    let protected_pages = [
        "/",
        "/dashboard",
        "/muse-config",
        "/video-template",
        "/image-template",
        "/tiktok-config",
        "/modules/omniroute/config",
        "/modules/omniroute/doc",
        "/modules/omniroute/ui",
        "/omniroute",
        "/ominroute/dashboard",
        "/omniroute/home",
    ];

    for path in protected_pages {
        let (head, _) = send_request("GET", path, &[], b"", store);
        assert_eq!(head.status, 302, "expected 302 redirect for {path}");
        let loc = header_value(&head.headers, "location").expect("location header");
        let (loc_path, loc_query) = loc.split_once('?').unwrap_or((loc, ""));
        assert_eq!(
            loc_path, "/login",
            "expected redirect pathname /login for {path}, got {loc}"
        );
        if path != "/" {
            assert!(
                loc_query.starts_with("next="),
                "expected next query param for {path}, got {loc}"
            );
        }
    }

    let protected_apis = [
        ("GET", "/api/v1/dashboard/overview"),
        ("POST", "/api/v1/dashboard/accounts"),
        ("POST", "/api/v1/dashboard/config"),
        ("GET", "/api/v1/muse-config/current"),
        ("GET", "/muse-ai/v1/config"),
        ("POST", "/muse-ai/v1/config/har"),
        ("POST", "/api/v1/auth/change-password"),
    ];

    for (method, path) in protected_apis {
        let (head, body) = send_request(
            method,
            path,
            &[
                ("Accept", "application/json"),
                ("Content-Type", "application/json"),
            ],
            b"{}",
            store,
        );
        assert_eq!(head.status, 401, "expected 401 for {method} {path}");
        assert_eq!(
            header_value(&head.headers, "x-gateway-ui-auth"),
            Some("required"),
            "UI-enforced 401 must carry X-Gateway-UI-Auth: required"
        );
        let json: serde_json::Value = serde_json::from_slice(&body).expect("json error");
        assert_eq!(json["login_url"], "/login");
    }

    // HEAD request on JSON-only UI page gets 401 with UI-auth header and empty body
    let (head_only, body_only) = send_request(
        "HEAD",
        "/dashboard",
        &[("Accept", "application/json")],
        b"",
        store,
    );
    assert_eq!(head_only.status, 401);
    assert_eq!(
        header_value(&head_only.headers, "x-gateway-ui-auth"),
        Some("required")
    );
    assert!(body_only.is_empty(), "HEAD 401 must not send body bytes");

    // Non-JSON media types such as application/jsonx are rejected with 415
    let (head_ct, _) = send_request(
        "POST",
        "/api/v1/auth/login",
        &[("Content-Type", "application/jsonx")],
        br#"{"username":"admin","password":"TestSecret123!"}"#,
        store,
    );
    assert_eq!(head_ct.status, 415);

    // Server-rendered /login preserves query params in hidden next and shows non-JS error feedback
    let (head_login_err, body_login_err) = send_request(
        "GET",
        "/login?error=invalid&next=%2Fdashboard%3Ftab%3Dconfig",
        &[],
        b"",
        store,
    );
    assert_eq!(head_login_err.status, 200);
    let login_err_html = String::from_utf8_lossy(&body_login_err);
    assert!(login_err_html.contains("value=\"/dashboard?tab=config\""));
    assert!(login_err_html.contains(">Invalid username or password.<"));
}

#[test]
fn non_ui_api_mcp_and_unowned_routes_bypass_ui_auth_middleware() {
    let fixture = make_isolated_store("TestSecret123!");
    let store = &fixture.store;

    // 1. Built-in Muse catalog API (no UI cookie needed)
    let (head_muse, _) = send_request("GET", "/muse-ai/models", &[], b"", store);
    assert_eq!(head_muse.status, 200);

    // 2. Built-in Muse create-image validation (returns 400 from handler, NOT 302/401)
    let (head_img, _) = send_request(
        "POST",
        "/muse-ai/v1/create-image",
        &[("Content-Type", "application/json")],
        b"{}",
        store,
    );
    assert_eq!(head_img.status, 400);

    // 3. MCP HTTP JSON-RPC endpoint (no UI cookie needed)
    let mcp_req = br#"{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}"#;
    let (head_mcp, _) = send_request(
        "POST",
        "/mcp",
        &[("Content-Type", "application/json")],
        mcp_req,
        store,
    );
    assert_eq!(head_mcp.status, 200);

    // 4. Personal module UI paths are protected while personal module API paths remain open
    let mock_listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind mock upstream");
    let mock_port = mock_listener.local_addr().expect("mock local addr").port();
    let mock_handle = thread::spawn(move || {
        let (mut upstream_client, _) = mock_listener.accept().expect("mock accept");
        upstream_client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("mock read timeout");
        let mut raw_req = Vec::new();
        let mut chunk = [0u8; 1024];
        let mut header_end = None;
        while header_end.is_none() && raw_req.len() < 8192 {
            let n = upstream_client.read(&mut chunk).expect("mock read request");
            if n == 0 {
                break;
            }
            raw_req.extend_from_slice(&chunk[..n]);
            header_end = raw_req
                .windows(4)
                .position(|w| w == b"\r\n\r\n")
                .map(|pos| pos + 4);
        }
        let body_start = header_end.expect("mock request header terminator");
        let (first_line, content_len) = {
            let head_text = String::from_utf8_lossy(&raw_req[..body_start]);
            let first = head_text.lines().next().unwrap_or("").to_string();
            let cl = head_text
                .lines()
                .find_map(|line| {
                    let (k, v) = line.split_once(':')?;
                    k.trim()
                        .eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse::<usize>().ok())
                        .flatten()
                })
                .unwrap_or(0);
            (first, cl)
        };
        assert!(
            first_line.contains("/v1/chat/completions"),
            "unexpected upstream request line: {first_line}"
        );
        while raw_req.len() < body_start + content_len {
            let n = upstream_client.read(&mut chunk).expect("mock read body");
            if n == 0 {
                break;
            }
            raw_req.extend_from_slice(&chunk[..n]);
        }
        let payload = br#"{"ok":true,"upstream":"mock"}"#;
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            payload.len()
        );
        upstream_client
            .write_all(resp.as_bytes())
            .expect("mock write head");
        upstream_client
            .write_all(payload)
            .expect("mock write payload");
        upstream_client.flush().expect("mock flush");
    });

    {
        let reg = store.module_registry();
        let mut guard = reg.write().expect("reg write");
        guard
            .register_personal_module(PersonalManifest {
                id: "sample-social".to_string(),
                name: "Sample Social".to_string(),
                short_name: None,
                version: "1.0.0".to_string(),
                namespace: "/custom/sample-social".to_string(),
                entrypoint: format!("http://127.0.0.1:{mock_port}"),
                protocol: "local-http".to_string(),
                capabilities: vec!["chat_completions".to_string()],
                icon: None,
                config_schema: None,
                permissions: vec![],
                group: None,
                source: None,
                tools: None,
                doc_url: None,
                doc_content: None,
                database: None,
            })
            .expect("register personal module");
    }

    for ui_path in [
        "/custom/sample-social",
        "/custom/sample-social/",
        "/custom/sample-social/ui",
        "/custom/sample-social/settings",
        "/custom/sample-social/config-page",
        "/custom/sample-social/studio/ui",
    ] {
        let (head, _) = send_request("GET", ui_path, &[], b"", store);
        assert_eq!(
            head.status, 302,
            "personal module UI {ui_path} must redirect"
        );
        let loc = header_value(&head.headers, "location").expect("loc");
        let (loc_path, loc_query) = loc.split_once('?').unwrap_or((loc, ""));
        assert_eq!(
            loc_path, "/login",
            "expected redirect pathname /login for {ui_path}, got {loc}"
        );
        assert!(
            loc_query.starts_with("next="),
            "expected next query param for {ui_path}, got {loc}"
        );
    }

    // Personal module UI API subpath returns 401 JSON even when ending in `/ui`
    let (head_mod_api, body_mod_api) = send_request(
        "GET",
        "/custom/sample-social/api/ui/studio/ui",
        &[],
        b"",
        store,
    );
    assert_eq!(head_mod_api.status, 401);
    assert_eq!(
        header_value(&head_mod_api.headers, "x-gateway-ui-auth"),
        Some("required"),
        "personal module UI API 401 must carry X-Gateway-UI-Auth: required"
    );
    let mod_api_json: serde_json::Value =
        serde_json::from_slice(&body_mod_api).expect("personal module UI API 401 must be JSON");
    assert_eq!(mod_api_json["login_url"], "/login");

    // Personal module API call does NOT get blocked by UI auth (reaches mock upstream -> 200)
    let (head_api, body_api) = send_request(
        "POST",
        "/custom/sample-social/v1/chat/completions",
        &[("Content-Type", "application/json")],
        b"{}",
        store,
    );
    assert_eq!(head_api.status, 200);
    let body_api_str = String::from_utf8_lossy(&body_api);
    assert!(
        body_api_str.contains("\"upstream\":\"mock\""),
        "expected mock upstream response, got {body_api_str}"
    );
    mock_handle.join().expect("mock upstream join");

    // 5. Unowned paths stay fail-closed 404 (not redirected to /login)
    let (head_404, _) = send_request("GET", "/home", &[], b"", store);
    assert_eq!(head_404.status, 404);
}

#[test]
fn login_page_setup_signin_change_password_and_logout_flow() {
    let fixture = make_isolated_store("");
    let store = &fixture.store;

    // 1. /login page & static assets are public
    let (login_head, login_body) = send_request("GET", "/login", &[], b"", store);
    assert_eq!(login_head.status, 200);
    let login_html = String::from_utf8_lossy(&login_body);
    assert!(login_html.contains("Sign in to Gateway UI"));
    assert!(login_html.contains("/gateway-ui/login.js"));
    assert_eq!(
        header_value(&login_head.headers, "x-frame-options"),
        Some("DENY")
    );

    for (asset, expected_ct) in [
        ("/gateway-ui/tokens.css", "text/css"),
        ("/gateway-ui/favicon.svg", "image/svg+xml"),
        ("/gateway-ui/login.css", "text/css"),
        ("/gateway-ui/login.js", "application/javascript"),
        ("/gateway-ui/auth.js", "application/javascript"),
        ("/gateway-ui/studio.css", "text/css"),
        ("/gateway-ui/studio.js", "application/javascript"),
    ] {
        let (asset_head, asset_body) = send_request("GET", asset, &[], b"", store);
        assert_eq!(asset_head.status, 200, "asset {asset} must be public");
        assert!(!asset_body.is_empty(), "asset {asset} must not be empty");
        let ct = header_value(&asset_head.headers, "content-type").unwrap_or("");
        assert!(
            ct.contains(expected_ct),
            "asset {asset} expected content-type containing {expected_ct}, got {ct}"
        );
    }

    // 2. Auth status reports needs_setup: true before any admin is created
    let (st_head, st_body) = send_request("GET", "/api/v1/auth/status", &[], b"", store);
    assert_eq!(st_head.status, 200);
    let st_json: serde_json::Value = serde_json::from_slice(&st_body).expect("status json");
    assert_eq!(st_json["needs_setup"], true);
    assert_eq!(st_json["authenticated"], false);

    // 3. Login before setup returns 409 Conflict
    let (pre_login, _) = send_request(
        "POST",
        "/api/v1/auth/login",
        &[("Content-Type", "application/json")],
        br#"{"username":"admin","password":"Password123!"}"#,
        store,
    );
    assert_eq!(pre_login.status, 409);

    let (pre_form_login, pre_form_body) = send_request(
        "POST",
        "/login",
        &[("Content-Type", "application/x-www-form-urlencoded")],
        b"username=admin&password=Password123!&next=%2Fdashboard",
        store,
    );
    assert_eq!(pre_form_login.status, 409);
    let pre_form_html = String::from_utf8_lossy(&pre_form_body);
    assert!(pre_form_html.contains("Initial admin setup is required"));

    // 4. First-time setup creates admin credentials and issues HttpOnly session cookie
    let (setup_head, setup_body) = send_request(
        "POST",
        "/api/v1/auth/setup",
        &[("Content-Type", "application/json")],
        br#"{"username":"alice","password":"InitialPassword123!","next":"https://evil.com"}"#,
        store,
    );
    assert_eq!(setup_head.status, 200);
    let setup_json: serde_json::Value = serde_json::from_slice(&setup_body).expect("setup json");
    assert_eq!(setup_json["ok"], true);
    assert_eq!(setup_json["username"], "alice");
    // Open-redirect attempt sanitized back to /dashboard
    assert_eq!(setup_json["next"], "/dashboard");
    let raw_set_cookie = setup_head
        .headers
        .iter()
        .find(|(k, v)| k.eq_ignore_ascii_case("set-cookie") && v.starts_with("gw_session="))
        .map(|(_, v)| v.as_str())
        .expect("gw_session Set-Cookie header missing");
    assert!(raw_set_cookie.contains("HttpOnly"));
    assert!(!raw_set_cookie.contains("Secure"));
    assert!(raw_set_cookie.contains("SameSite=Lax"));
    let cookie = extract_cookie_pair(&setup_head).expect("gw_session cookie set");

    // By default (ui_cookie_secure=false, ui_trust_proxy_headers=false), untrusted X-Forwarded-Proto
    // headers are ignored; Secure cookies require explicit ui_cookie_secure or trusted proxy opt-in.
    let (untrusted_fwd_head, _) = send_request(
        "POST",
        "/api/v1/auth/login",
        &[
            ("Content-Type", "application/json"),
            ("X-Forwarded-Proto", "https"),
        ],
        br#"{"username":"alice","password":"InitialPassword123!"}"#,
        store,
    );
    assert_eq!(untrusted_fwd_head.status, 200);
    let untrusted_cookie = untrusted_fwd_head
        .headers
        .iter()
        .find(|(k, v)| k.eq_ignore_ascii_case("set-cookie") && v.starts_with("gw_session="))
        .map(|(_, v)| v.as_str())
        .expect("Set-Cookie missing");
    assert!(!untrusted_cookie.contains("Secure"));

    // Enabling ui_cookie_secure emits Secure on both issued and cleared cookies even without forwarding headers.
    {
        store.write_guard().ui_cookie_secure = true;
    }
    let (https_login_head, _) = send_request(
        "POST",
        "/api/v1/auth/login",
        &[("Content-Type", "application/json")],
        br#"{"username":"alice","password":"InitialPassword123!"}"#,
        store,
    );
    assert_eq!(https_login_head.status, 200);
    let https_set_cookie = https_login_head
        .headers
        .iter()
        .find(|(k, v)| k.eq_ignore_ascii_case("set-cookie") && v.starts_with("gw_session="))
        .map(|(_, v)| v.as_str())
        .expect("https Set-Cookie missing");
    assert!(https_set_cookie.contains("Secure"));
    let https_cookie = extract_cookie_pair(&https_login_head).expect("https cookie");
    let (https_logout_head, _) = send_request(
        "POST",
        "/api/v1/auth/logout",
        &[
            ("Content-Type", "application/json"),
            ("Cookie", &https_cookie),
        ],
        b"{}",
        store,
    );
    assert_eq!(https_logout_head.status, 200);
    let https_clear_cookie = https_logout_head
        .headers
        .iter()
        .find(|(k, v)| k.eq_ignore_ascii_case("set-cookie") && v.starts_with("gw_session="))
        .map(|(_, v)| v.as_str())
        .expect("https clear Set-Cookie missing");
    assert!(https_clear_cookie.contains("Secure"));
    {
        store.write_guard().ui_cookie_secure = false;
    }

    // 5. Second setup call fails closed with 403 Forbidden
    let (setup_again, _) = send_request(
        "POST",
        "/api/v1/auth/setup",
        &[("Content-Type", "application/json")],
        br#"{"username":"mallory","password":"MalloryPassword123!"}"#,
        store,
    );
    assert_eq!(setup_again.status, 403);

    // 6. Authenticated session accesses all protected UI routes & APIs
    for page in [
        "/dashboard",
        "/muse-config",
        "/video-template",
        "/image-template",
        "/modules/omniroute/config",
        "/modules/omniroute/doc",
    ] {
        let (h, _) = send_request("GET", page, &[("Cookie", &cookie)], b"", store);
        assert_eq!(h.status, 200, "authenticated GET {page} must return 200");
    }

    let (ov_head, _) = send_request(
        "GET",
        "/api/v1/dashboard/overview",
        &[("Cookie", &cookie)],
        b"",
        store,
    );
    assert_eq!(ov_head.status, 200);

    // Visiting /login while authenticated redirects to next (/dashboard)
    let (already_in, _) = send_request(
        "GET",
        "/login?next=%2Fmuse-config",
        &[("Cookie", &cookie)],
        b"",
        store,
    );
    assert_eq!(already_in.status, 302);
    assert_eq!(
        header_value(&already_in.headers, "location"),
        Some("/muse-config")
    );

    // 7. Change password rotates session cookie and invalidates old password
    let (cp_head, _) = send_request(
        "POST",
        "/api/v1/auth/change-password",
        &[("Cookie", &cookie), ("Content-Type", "application/json")],
        br#"{"current_password":"InitialPassword123!","new_password":"RotatedPassword456!"}"#,
        store,
    );
    assert_eq!(cp_head.status, 200);
    let rotated_cookie = extract_cookie_pair(&cp_head).expect("rotated cookie");
    assert_ne!(rotated_cookie, cookie);

    // Old cookie is revoked
    let (old_cookie_dash, _) =
        send_request("GET", "/dashboard", &[("Cookie", &cookie)], b"", store);
    assert_eq!(old_cookie_dash.status, 302);

    // GET /logout renders confirmation page without revoking the active session
    let (get_logout_head, get_logout_body) =
        send_request("GET", "/logout", &[("Cookie", &rotated_cookie)], b"", store);
    assert_eq!(get_logout_head.status, 200);
    assert!(String::from_utf8_lossy(&get_logout_body).contains("Confirm Sign Out"));

    let (still_valid_head, _) = send_request(
        "GET",
        "/dashboard",
        &[("Cookie", &rotated_cookie)],
        b"",
        store,
    );
    assert_eq!(still_valid_head.status, 200);

    // Logout via POST revokes rotated cookie
    let (logout_head, _) = send_request(
        "POST",
        "/api/v1/auth/logout",
        &[
            ("Cookie", &rotated_cookie),
            ("Content-Type", "application/json"),
        ],
        b"{}",
        store,
    );
    assert_eq!(logout_head.status, 200);

    let (after_logout, _) = send_request(
        "GET",
        "/dashboard",
        &[("Cookie", &rotated_cookie)],
        b"",
        store,
    );
    assert_eq!(after_logout.status, 302);

    // 8. Old password rejected, new password succeeds
    let (bad_login, _) = send_request(
        "POST",
        "/api/v1/auth/login",
        &[("Content-Type", "application/json")],
        br#"{"username":"alice","password":"InitialPassword123!"}"#,
        store,
    );
    assert_eq!(bad_login.status, 401);

    let (good_login, _) = send_request(
        "POST",
        "/api/v1/auth/login",
        &[("Content-Type", "application/json")],
        br#"{"username":"alice","password":"RotatedPassword456!"}"#,
        store,
    );
    assert_eq!(good_login.status, 200);
    assert!(extract_cookie_pair(&good_login).is_some());
}

#[test]
fn all_ui_templates_include_auth_controls() {
    for (name, html) in [
        ("dashboard.html", include_str!("../assets/dashboard.html")),
        (
            "image-template.html",
            include_str!("../assets/image-template.html"),
        ),
        (
            "video-template.html",
            include_str!("../assets/video-template.html"),
        ),
        (
            "muse-config.html",
            include_str!("../assets/muse-config.html"),
        ),
        (
            "module-config.html",
            include_str!("../assets/module-config.html"),
        ),
    ] {
        assert!(
            html.contains("/gateway-ui/tokens.css"),
            "{name} must include /gateway-ui/tokens.css"
        );
        assert!(
            html.contains("/gateway-ui/favicon.svg"),
            "{name} must include /gateway-ui/favicon.svg"
        );
        assert!(
            html.contains("/gateway-ui/auth.js"),
            "{name} must include /gateway-ui/auth.js"
        );
        assert!(
            html.contains("ui-logout-btn"),
            "{name} must include ui-logout-btn"
        );
    }
}

#[test]
fn login_rate_limit_blocks_repeated_failures_and_form_post_works() {
    let fixture = make_isolated_store("CorrectPass123!");
    let store = &fixture.store;

    for _ in 0..10 {
        let (h, _) = send_request(
            "POST",
            "/api/v1/auth/login",
            &[("Content-Type", "application/json")],
            br#"{"username":"admin","password":"WrongPassword!"}"#,
            store,
        );
        assert_eq!(h.status, 401);
    }

    let (throttled, _) = send_request(
        "POST",
        "/api/v1/auth/login",
        &[("Content-Type", "application/json")],
        br#"{"username":"admin","password":"CorrectPass123!"}"#,
        store,
    );
    assert_eq!(throttled.status, 429);

    drop(fixture);

    // Fresh store: test plain HTML form POST to /login
    let fixture2 = make_isolated_store("FormPass123!");
    let store2 = &fixture2.store;
    let (form_head, _) = send_request(
        "POST",
        "/login",
        &[("Content-Type", "application/x-www-form-urlencoded")],
        b"username=admin&password=FormPass123%21&next=%2Fmuse-config",
        store2,
    );
    assert_eq!(form_head.status, 302);
    assert_eq!(
        header_value(&form_head.headers, "location"),
        Some("/muse-config")
    );
    let cookie = extract_cookie_pair(&form_head).expect("session cookie from form post");

    // Cross-origin form POST /login must be rejected with 403 Forbidden
    let (csrf_head, _) = send_request(
        "POST",
        "/login",
        &[
            ("Origin", "https://evil.example"),
            ("Content-Type", "application/x-www-form-urlencoded"),
        ],
        b"username=admin&password=FormPass123%21",
        store2,
    );
    assert_eq!(csrf_head.status, 403);

    // Repeated failed current_password checks in change-password trigger rate limit 429
    for _ in 0..10 {
        let (bad_cp, _) = send_request(
            "POST",
            "/api/v1/auth/change-password",
            &[("Cookie", &cookie), ("Content-Type", "application/json")],
            br#"{"current_password":"WrongCurrent","new_password":"NewValidPassword123!"}"#,
            store2,
        );
        assert_eq!(bad_cp.status, 401);
    }
    let (throttled_cp, _) = send_request(
        "POST",
        "/api/v1/auth/change-password",
        &[("Cookie", &cookie), ("Content-Type", "application/json")],
        br#"{"current_password":"FormPass123!","new_password":"NewValidPassword123!"}"#,
        store2,
    );
    assert_eq!(throttled_cp.status, 429);
}
