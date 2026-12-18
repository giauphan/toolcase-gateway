//! Regression tests for unified UI/UX design system assets, server-rendered
//! auth/session pages, theme tokens, accessibility controls, and fail-closed
//! static asset boundaries.

use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use std::time::Duration;
use toolcase_gateway::config::{Config, ConfigStore};
use toolcase_gateway::http::{header_value, read_response_head, ResponseHead};
use toolcase_gateway::routes::route_request;
use toolcase_gateway::storage::{DatabaseEngine, SqliteStorage, StorageRepository};

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let path = std::env::temp_dir().join(format!("{prefix}_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct TestFixture {
    store: ConfigStore,
    _dir: TempDirGuard,
}

fn make_fixture(password: &str) -> TestFixture {
    let dir = TempDirGuard::new("gw_ui_ds");
    let storage: Arc<dyn StorageRepository> = Arc::new(
        SqliteStorage::open(DatabaseEngine::Sqlite(dir.0.join("gateway.db")), &dir.0)
            .expect("open sqlite"),
    );
    let mut cfg = Config::default();
    if !password.is_empty() {
        cfg.ui_auth_password_hash = toolcase_gateway::features::auth::hash_password(password);
    }
    let store = ConfigStore::new_with_limits_config_file_and_storage(
        cfg,
        dir.0.join(".env"),
        dir.0.join("gateway_config.json"),
        256,
        64 * 1024 * 1024,
        storage,
    );
    TestFixture { store, _dir: dir }
}

fn send_req(
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
    store: &ConfigStore,
) -> (ResponseHead, Vec<u8>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind listener");
    let port = listener.local_addr().expect("local addr").port();
    let store_clone = store.clone();
    let handle = thread::spawn(move || {
        let (client, _) = listener.accept().expect("accept");
        let _ = route_request(client, &store_clone);
    });

    let mut client = TcpStream::connect(("127.0.0.1", port)).expect("connect");
    let timeout = Duration::from_secs(20);
    client
        .set_read_timeout(Some(timeout))
        .expect("read timeout");
    client
        .set_write_timeout(Some(timeout))
        .expect("write timeout");

    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n");
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
    client.write_all(req.as_bytes()).expect("write head");
    if !body.is_empty() {
        client.write_all(body).expect("write body");
    }
    client.flush().expect("flush");

    let head = read_response_head(&mut client).expect("read response head");
    let mut resp_body = head.buffered_body.clone();
    client.read_to_end(&mut resp_body).expect("read body");
    handle.join().expect("join");
    (head, resp_body)
}

#[test]
fn shared_design_tokens_and_favicon_support_get_head_and_fail_closed_unknown_paths() {
    let fixture = make_fixture("DesignSystemPass123!");
    let store = &fixture.store;

    // GET /gateway-ui/tokens.css
    let (tok_head, tok_body) = send_req("GET", "/gateway-ui/tokens.css", &[], b"", store);
    assert_eq!(tok_head.status, 200);
    assert!(header_value(&tok_head.headers, "content-type")
        .unwrap_or("")
        .contains("text/css"));
    let css = String::from_utf8_lossy(&tok_body);
    for required in [
        "#181818",
        "#1F1F1F",
        "#272727",
        "#313131",
        "prefers-reduced-motion",
        ".theme-switching",
        ".ui-skip-link",
    ] {
        assert!(
            css.contains(required),
            "tokens.css missing required token/rule: {required}"
        );
    }
    let banned_fonts = ["inter", "roboto", "arial", "helvetica", "open sans"];
    for line in css.lines() {
        let trimmed = line.trim();
        let value_opt = trimmed
            .strip_prefix("--font-sans:")
            .or_else(|| trimmed.strip_prefix("--font-mono:"))
            .or_else(|| trimmed.strip_prefix("font-family:"));
        if let Some(decl_val) = value_opt {
            let list = decl_val.trim().trim_end_matches(';');
            for family in list.split(',') {
                let normalized = family
                    .trim()
                    .trim_matches(|c| c == '"' || c == '\'')
                    .to_ascii_lowercase();
                assert!(
                    !banned_fonts.contains(&normalized.as_str()),
                    "tokens.css must not declare banned font family '{normalized}' in '{trimmed}'"
                );
            }
        }
    }

    // HEAD /gateway-ui/tokens.css returns 200 with empty body
    let (tok_h, tok_h_body) = send_req("HEAD", "/gateway-ui/tokens.css", &[], b"", store);
    assert_eq!(tok_h.status, 200);
    assert!(tok_h_body.is_empty());

    // GET & HEAD /gateway-ui/favicon.svg
    let (fav_head, fav_body) = send_req("GET", "/gateway-ui/favicon.svg", &[], b"", store);
    assert_eq!(fav_head.status, 200);
    assert!(header_value(&fav_head.headers, "content-type")
        .unwrap_or("")
        .contains("image/svg+xml"));
    assert!(String::from_utf8_lossy(&fav_body).contains("<svg"));

    let (fav_h, fav_h_body) = send_req("HEAD", "/gateway-ui/favicon.svg", &[], b"", store);
    assert_eq!(fav_h.status, 200);
    assert!(fav_h_body.is_empty());

    // Unknown and traversal asset paths fail closed with 404
    for invalid in [
        "/gateway-ui/does-not-exist.css",
        "/gateway-ui/../Cargo.toml",
        "/gateway-ui/%2e%2e/Cargo.toml",
    ] {
        let (bad_head, _) = send_req("GET", invalid, &[], b"", store);
        assert_eq!(
            bad_head.status, 404,
            "invalid gateway-ui asset path {invalid} must fail closed with 404"
        );
    }
}

#[test]
fn login_and_logout_pages_include_unified_shell_theme_toggle_and_security_headers() {
    let fixture = make_fixture("ShellCheckPass123!");
    let store = &fixture.store;

    // 1. /login shell & headers
    let (login_head, login_body) = send_req("GET", "/login", &[], b"", store);
    assert_eq!(login_head.status, 200);
    assert_eq!(
        header_value(&login_head.headers, "x-frame-options"),
        Some("DENY")
    );
    let login_html = String::from_utf8_lossy(&login_body);
    for needle in [
        "/gateway-ui/favicon.svg",
        "/gateway-ui/tokens.css",
        "/gateway-ui/login.css",
        "/gateway-ui/login.js",
        "ui-skip-link",
        "login-theme-btn",
    ] {
        assert!(login_html.contains(needle), "/login missing {needle}");
    }

    // 2. Authenticate and inspect GET /logout confirmation page
    let (auth_head, _) = send_req(
        "POST",
        "/api/v1/auth/login",
        &[("Content-Type", "application/json")],
        br#"{"username":"admin","password":"ShellCheckPass123!"}"#,
        store,
    );
    assert_eq!(auth_head.status, 200);
    let cookie = auth_head
        .headers
        .iter()
        .find(|(k, v)| k.eq_ignore_ascii_case("set-cookie") && v.starts_with("gw_session="))
        .and_then(|(_, v)| v.split(';').next())
        .expect("gw_session cookie")
        .to_string();

    let (logout_head, logout_body) = send_req("GET", "/logout", &[("Cookie", &cookie)], b"", store);
    assert_eq!(logout_head.status, 200);
    assert_eq!(
        header_value(&logout_head.headers, "x-frame-options"),
        Some("DENY")
    );
    let csp = header_value(&logout_head.headers, "content-security-policy").unwrap_or("");
    assert!(
        csp.contains("script-src 'self'"),
        "/logout CSP must permit self-hosted studio.js for theme toggle"
    );
    let logout_html = String::from_utf8_lossy(&logout_body);
    for needle in [
        "/gateway-ui/favicon.svg",
        "/gateway-ui/tokens.css",
        "/gateway-ui/login.css",
        "/gateway-ui/studio.js",
        "ui-skip-link",
        "theme-toggle",
        "Confirm Sign Out",
    ] {
        assert!(logout_html.contains(needle), "/logout missing {needle}");
    }
}

#[test]
fn unified_settings_hub_command_palette_and_muse_accounts_shell_contracts() {
    let generated_secret = uuid::Uuid::new_v4().to_string();
    let fixture = make_fixture(&generated_secret);
    let store = &fixture.store;

    let login_body = serde_json::json!({
        "username": "admin",
        "password": generated_secret,
    })
    .to_string();
    let (auth_head, _) = send_req(
        "POST",
        "/api/v1/auth/login",
        &[("Content-Type", "application/json")],
        login_body.as_bytes(),
        store,
    );
    assert_eq!(auth_head.status, 200);
    let cookie = auth_head
        .headers
        .iter()
        .find(|(k, v)| k.eq_ignore_ascii_case("set-cookie") && v.starts_with("gw_session="))
        .and_then(|(_, v)| v.split(';').next())
        .expect("gw_session cookie")
        .to_string();

    // 1. /dashboard includes single-sidebar Settings Hub, horizontal topbar switcher, sub-tabs, command palette, sticky save bars & password toggles
    let (dash_head, dash_body) = send_req("GET", "/dashboard", &[("Cookie", &cookie)], b"", store);
    assert_eq!(dash_head.status, 200);
    let dash_html = String::from_utf8_lossy(&dash_body);
    assert!(
        !dash_html.contains("style="),
        "/dashboard must have zero inline styles"
    );
    assert!(
        !dash_html.contains("<aside class=\"settings-rail"),
        "/dashboard must not render a second vertical <aside> sidebar inside Settings Hub"
    );
    for needle in [
        "global-search-palette",
        "settings-hub-layout",
        "settings-topbar",
        "pinned-all-providers-link",
        "provider-settings-filter",
        "muse-subtabs",
        "gateway-settings-tabs",
        "accounts-filter-bar",
        "settings-save-bar",
        "pw-toggle-btn",
        "ui-switch-input",
    ] {
        assert!(
            dash_html.contains(needle),
            "/dashboard missing upgraded UI element: {needle}"
        );
    }

    // 1b. /gateway-ui/dashboard.css & /gateway-ui/dashboard.js enforce single-sidebar layout & pinned-direct deduplication
    let (css_head, css_body) = send_req(
        "GET",
        "/gateway-ui/dashboard.css",
        &[("Cookie", &cookie)],
        b"",
        store,
    );
    assert_eq!(css_head.status, 200);
    let dash_css = String::from_utf8_lossy(&css_body);
    assert!(
        !dash_css.contains("grid-template-columns: 276px"),
        "dashboard.css must not allocate a second 276px vertical sidebar column"
    );
    assert!(
        !dash_css.contains("max-width: 1560px") && !dash_css.contains("max-width: 1380px"),
        "dashboard.css main/.wrap must expand full fluid width without artificial max-width cap"
    );
    assert!(dash_css.contains("max-width: none;"));
    assert!(dash_css.contains("#view-providers.is-pinned-direct #provider-tabline"));

    let (studio_head, studio_body) = send_req(
        "GET",
        "/gateway-ui/studio.css",
        &[("Cookie", &cookie)],
        b"",
        store,
    );
    assert_eq!(studio_head.status, 200);
    let studio_css = String::from_utf8_lossy(&studio_body);
    assert!(
        !studio_css.contains("max-width: 1080px") && !studio_css.contains("max-width: 860px"),
        "studio.css .wrap/.wrap-narrow must expand full fluid width without artificial max-width cap"
    );
    assert!(studio_css.contains("max-width: none;"));

    let (js_head, js_body) = send_req(
        "GET",
        "/gateway-ui/dashboard.js",
        &[("Cookie", &cookie)],
        b"",
        store,
    );
    assert_eq!(js_head.status, 200);
    let dash_js = String::from_utf8_lossy(&js_body);
    for needle in ["providersPinnedDirectMode", "syncProvidersViewChrome"] {
        assert!(dash_js.contains(needle), "dashboard.js missing {needle}");
    }

    // 2. /muse-accounts uses unified topbar shell, auth.js, theme-toggle, KPIs, and password toggles
    let (ma_head, ma_body) = send_req("GET", "/muse-accounts", &[("Cookie", &cookie)], b"", store);
    assert_eq!(ma_head.status, 200);
    let ma_html = String::from_utf8_lossy(&ma_body);
    assert!(
        !ma_html.contains("style=\""),
        "/muse-accounts must have zero inline styles"
    );
    for needle in [
        "class=\"topbar\"",
        "/gateway-ui/auth.js",
        "id=\"theme-toggle\"",
        "id=\"ui-logout-btn\"",
        "class=\"kpis\"",
        "pw-toggle-btn",
    ] {
        assert!(
            ma_html.contains(needle),
            "/muse-accounts missing unified shell element: {needle}"
        );
    }

    // 3. /modules/omniroute/config includes live field filter, sticky save footer, and Settings Hub navigation
    let (mc_head, mc_body) = send_req(
        "GET",
        "/modules/omniroute/config",
        &[("Cookie", &cookie)],
        b"",
        store,
    );
    assert_eq!(mc_head.status, 200);
    let mc_html = String::from_utf8_lossy(&mc_body);
    for needle in ["mod-cfg-filter", "sticky-save-footer", "Settings Hub"] {
        assert!(
            mc_html.contains(needle),
            "/modules/omniroute/config missing upgraded element: {needle}"
        );
    }
}

#[test]
fn setup_and_unverified_password_change_enforce_typed_errors_and_commit_time_absence() {
    use toolcase_gateway::features::auth::session::{PasswordChangeError, SetupAdminError};

    let fixture = make_fixture("");
    let store = &fixture.store;
    let cfg = store.snapshot();
    let auth = store.ui_auth();

    // Short password returns typed Validation error (HTTP 400 on endpoint)
    assert!(matches!(
        auth.setup_initial_admin_checked(&cfg, "admin", "short"),
        Err(SetupAdminError::Validation(_))
    ));

    // Initial setup succeeds once, then rejects repeats with AlreadyConfigured (HTTP 403)
    assert_eq!(
        auth.setup_initial_admin_checked(&cfg, "alice", "ValidInitial123!")
            .expect("initial setup"),
        "alice"
    );
    assert_eq!(
        auth.setup_initial_admin_checked(&cfg, "bob", "AnotherValid123!"),
        Err(SetupAdminError::AlreadyConfigured)
    );

    // Concurrent absent-credential password change (`expected_version = None`) must fail closed
    // with StaleCredentials once initial setup has committed credentials.
    assert_eq!(
        auth.save_credentials_and_rotate_sessions_checked(
            &cfg,
            "mallory",
            "HijackedPassword123!",
            3600,
            None,
        ),
        Err(PasswordChangeError::StaleCredentials)
    );
}
