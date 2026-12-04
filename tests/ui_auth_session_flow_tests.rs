//! UI auth session lifecycle tests: setup, sign-in, password rotation, logout, templates, and rate limits.

mod ui_auth_support;

use toolcase_gateway::http::header_value;
use ui_auth_support::{extract_cookie_pair, make_isolated_store, send_request};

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
