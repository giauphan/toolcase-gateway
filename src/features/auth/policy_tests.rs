use super::{
    accept_prefers_html, accept_prefers_json, sanitize_next_path, url_decode_component,
    url_encode_component,
};

#[test]
fn sanitize_next_path_blocks_open_redirects() {
    assert_eq!(sanitize_next_path(None), "/dashboard");
    assert_eq!(sanitize_next_path(Some("")), "/dashboard");
    assert_eq!(sanitize_next_path(Some("https://evil.com")), "/dashboard");
    assert_eq!(sanitize_next_path(Some("//evil.com/phish")), "/dashboard");
    assert_eq!(sanitize_next_path(Some("/\\evil.com")), "/dashboard");
    assert_eq!(sanitize_next_path(Some("/dashboard\r\nX: y")), "/dashboard");
    assert_eq!(sanitize_next_path(Some("/login")), "/dashboard");
    assert_eq!(
        sanitize_next_path(Some("/dashboard/../logout")),
        "/dashboard"
    );
    assert_eq!(
        sanitize_next_path(Some("/dashboard/../login")),
        "/dashboard"
    );
    assert_eq!(sanitize_next_path(Some("/dashboard/..")), "/dashboard");
    assert_eq!(
        sanitize_next_path(Some("/dashboard/%2e%2e/logout")),
        "/dashboard"
    );
    assert_eq!(
        sanitize_next_path(Some("/dashboard/.%2E/login")),
        "/dashboard"
    );
    assert_eq!(sanitize_next_path(Some("/dashboard/%2e")), "/dashboard");
    assert_eq!(sanitize_next_path(Some("/muse-config")), "/muse-config");
    assert_eq!(
        sanitize_next_path(Some("/modules/tiktok-studio/config?tab=1")),
        "/modules/tiktok-studio/config?tab=1"
    );
}

#[test]
fn url_encode_decode_roundtrip() {
    let raw = "/modules/my-mod/config?foo=bar&x=1";
    let encoded = url_encode_component(raw);
    assert_eq!(url_decode_component(&encoded), raw);
    // Must not treat leading `+`/`-` in `%+1`/`%-1` as a valid two-hex-digit escape.
    assert_eq!(url_decode_component("%+1"), "% 1");
    assert_eq!(url_decode_component("%-1"), "%-1");
    assert_eq!(url_decode_component("%2B"), "+");
    assert_eq!(url_decode_component("a+b"), "a b");
}

#[test]
fn accept_header_respects_media_weights() {
    let h_zero = vec![(
        "Accept".to_string(),
        "text/html, application/json;q=0".to_string(),
    )];
    assert!(!accept_prefers_json(&h_zero));
    assert!(accept_prefers_html(&h_zero));

    let h_json = vec![("Accept".to_string(), "application/json".to_string())];
    assert!(accept_prefers_json(&h_json));
    assert!(!accept_prefers_html(&h_json));

    let h_text_range = vec![(
        "Accept".to_string(),
        "text/*;q=1, application/json;q=0.2".to_string(),
    )];
    assert!(accept_prefers_html(&h_text_range));
    assert!(!accept_prefers_json(&h_text_range));

    let h_explicit_zero = vec![(
        "Accept".to_string(),
        "text/html;q=0, text/*;q=1, */*;q=1".to_string(),
    )];
    assert!(!accept_prefers_html(&h_explicit_zero));
    assert!(accept_prefers_json(&h_explicit_zero));

    let h_param_range = vec![(
        "Accept".to_string(),
        "text/html;level=1;q=1, text/html;q=0.2, application/json;q=0.8".to_string(),
    )];
    assert!(accept_prefers_json(&h_param_range));

    let h_quoted_comma = vec![(
        "Accept".to_string(),
        "text/html;profile=\"a, application/json, b\", text/html;q=0.5".to_string(),
    )];
    assert!(accept_prefers_html(&h_quoted_comma));
    assert!(!accept_prefers_json(&h_quoted_comma));

    let h_json_over_html = vec![(
        "Accept".to_string(),
        "application/json;q=1, text/html;q=0.2".to_string(),
    )];
    assert!(accept_prefers_json(&h_json_over_html));
    assert!(!accept_prefers_html(&h_json_over_html));

    // Offered representation parameter (`charset=utf-8` on `text/html`) matches and takes precedence.
    let h_html_charset = vec![(
        "Accept".to_string(),
        "text/html;charset=utf-8, application/json;q=0.5".to_string(),
    )];
    assert!(accept_prefers_html(&h_html_charset));
    assert!(!accept_prefers_json(&h_html_charset));

    let h_html_charset_low_q = vec![(
        "Accept".to_string(),
        "text/html;charset=\"utf-8\";q=0.2, application/json;q=0.5".to_string(),
    )];
    assert!(accept_prefers_json(&h_html_charset_low_q));
    assert!(!accept_prefers_html(&h_html_charset_low_q));

    // Unsupported parameter (`level=1`) is still rejected for offered HTML.
    let h_unsupported_param = vec![(
        "Accept".to_string(),
        "text/html;level=1, application/json;q=0.5".to_string(),
    )];
    assert!(accept_prefers_json(&h_unsupported_param));
    assert!(!accept_prefers_html(&h_unsupported_param));

    // Offered parameter listed after `q` is still recognized and keeps exact-range precedence.
    let h_param_after_q = vec![(
        "Accept".to_string(),
        "text/html;q=0.2;charset=utf-8, text/html;q=0.9, application/json;q=0.5".to_string(),
    )];
    assert!(accept_prefers_json(&h_param_after_q));
    assert!(!accept_prefers_html(&h_param_after_q));

    // Offered parameter on a wildcard range matches the UTF-8 HTML representation.
    let h_wildcard_charset = vec![(
        "Accept".to_string(),
        "text/*;charset=utf-8, application/json;q=0.5".to_string(),
    )];
    assert!(accept_prefers_html(&h_wildcard_charset));
    assert!(!accept_prefers_json(&h_wildcard_charset));

    // An applicable exact type still outranks a parameterized wildcard.
    let h_exact_over_wildcard = vec![(
        "Accept".to_string(),
        "text/*;charset=utf-8;q=1, text/html;q=0.1, application/json;q=0.5".to_string(),
    )];
    assert!(accept_prefers_json(&h_exact_over_wildcard));
    assert!(!accept_prefers_html(&h_exact_over_wildcard));
}
