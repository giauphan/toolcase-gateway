//! Mounts an upstream web app under a gateway module prefix (e.g. `/omniroute`).
//!
//! The upstream app emits root-relative URLs (`/dashboard/providers`, `/_next/...`).
//! Served as-is they would collide with gateway routes, so text responses are
//! rewritten to carry the module prefix. Only quoted string literals and CSS
//! `url(...)` references that start with a single `/` are touched.

use crate::http::{header_value, read_one_chunk, ResponseHead};
use flate2::read::{DeflateDecoder, GzDecoder, ZlibDecoder};
use std::io::{self, ErrorKind, Read, Write};
use std::net::TcpStream;

/// Largest text body that will be buffered for rewriting.
pub const MAX_REWRITE_BODY: usize = 16 * 1024 * 1024;

fn is_supported_encoding(head: &ResponseHead) -> bool {
    let Some(enc) = header_value(&head.headers, "content-encoding") else {
        return true;
    };
    let enc_trimmed = enc.trim();
    enc_trimmed.is_empty()
        || enc_trimmed.eq_ignore_ascii_case("identity")
        || enc_trimmed.eq_ignore_ascii_case("gzip")
        || enc_trimmed.eq_ignore_ascii_case("x-gzip")
        || enc_trimmed.eq_ignore_ascii_case("deflate")
}

/// True when the response is HTML, JavaScript or CSS and therefore rewritable.
pub fn is_rewritable(head: &ResponseHead) -> bool {
    let status = head.status;
    if status == 304 || status == 204 || (100..=199).contains(&status) {
        return false;
    }
    if !is_supported_encoding(head) {
        return false;
    }
    let Some(ct) = header_value(&head.headers, "content-type") else {
        return false;
    };
    let ct = ct.to_ascii_lowercase();
    ct.starts_with("text/html")
        || ct.starts_with("text/css")
        || ct.contains("javascript")
        || ct.contains("ecmascript")
        || ct.contains("manifest+json")
}

/// Prefixes root-relative URL literals in `body` with `prefix`.
pub fn rewrite_root_relative(body: &str, prefix: &str) -> String {
    let bytes = body.as_bytes();
    let mut out = String::with_capacity(body.len() + 256);
    let mut last = 0;
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        let quoted = matches!(c, b'"' | b'\'' | b'`');
        let css_url = c == b'(' && i >= 3 && bytes[i - 3..i].eq_ignore_ascii_case(b"url");
        if (quoted || css_url) && is_root_relative(&body[i + 1..], prefix) {
            out.push_str(&body[last..=i]);
            out.push_str(prefix);
            last = i + 1;
        }
        i += 1;
    }
    out.push_str(&body[last..]);
    out
}

/// `/name...` (single slash followed by a path character) and not already prefixed.
fn is_root_relative(rest: &str, prefix: &str) -> bool {
    let mut chars = rest.chars();
    if chars.next() != Some('/') {
        return false;
    }
    match chars.next() {
        Some(c) if c.is_ascii_alphanumeric() || c == '_' => {}
        _ => return false,
    }
    let already = rest
        .strip_prefix(prefix)
        .is_some_and(|r| r.is_empty() || r.starts_with(['/', '?', '#', '"', '\'', '`', ')']));
    !already
}

fn read_bounded_decoder<R: Read>(decoder: R) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut limited = decoder.take(MAX_REWRITE_BODY as u64 + 1);
    limited.read_to_end(&mut out)?;
    if out.len() > MAX_REWRITE_BODY {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "rewritable body too large",
        ));
    }
    Ok(out)
}

fn maybe_decompress_body(body: Vec<u8>, head: &ResponseHead) -> io::Result<Vec<u8>> {
    let Some(enc) = header_value(&head.headers, "content-encoding") else {
        return Ok(body);
    };
    let enc_trimmed = enc.trim();
    if enc_trimmed.is_empty() || enc_trimmed.eq_ignore_ascii_case("identity") {
        return Ok(body);
    }
    if enc_trimmed.eq_ignore_ascii_case("gzip") || enc_trimmed.eq_ignore_ascii_case("x-gzip") {
        return read_bounded_decoder(GzDecoder::new(&body[..]));
    }
    if enc_trimmed.eq_ignore_ascii_case("deflate") {
        return read_bounded_decoder(ZlibDecoder::new(&body[..]))
            .or_else(|_| read_bounded_decoder(DeflateDecoder::new(&body[..])));
    }
    Err(io::Error::new(
        ErrorKind::InvalidData,
        format!("unsupported content-encoding for prefix rewrite: {enc_trimmed}"),
    ))
}

/// Reads the complete upstream body (chunked or length-delimited), bounded by [`MAX_REWRITE_BODY`].
pub fn read_full_body(upstream: &mut TcpStream, head: &ResponseHead) -> io::Result<Vec<u8>> {
    let mut buffered = head.buffered_body.clone();
    let mut body = Vec::new();
    let too_big = || io::Error::new(ErrorKind::InvalidData, "rewritable body too large");
    if crate::http::is_chunked(&head.headers) {
        while let Some(chunk) = read_one_chunk(upstream, &mut buffered)? {
            body.extend_from_slice(&chunk);
            if body.len() > MAX_REWRITE_BODY {
                return Err(too_big());
            }
        }
        return maybe_decompress_body(body, head);
    }
    let length: Option<usize> =
        header_value(&head.headers, "content-length").and_then(|v| v.trim().parse().ok());
    if length.is_some_and(|n| n > MAX_REWRITE_BODY) {
        return Err(too_big());
    }
    body.append(&mut buffered);
    if body.len() > MAX_REWRITE_BODY {
        return Err(too_big());
    }
    let mut temp = [0u8; 8192];
    while length.map_or(true, |n| body.len() < n) {
        let count = upstream.read(&mut temp)?;
        if count == 0 {
            break;
        }
        body.extend_from_slice(&temp[..count]);
        if body.len() > MAX_REWRITE_BODY {
            return Err(too_big());
        }
    }
    if let Some(n) = length {
        body.truncate(n);
    }
    maybe_decompress_body(body, head)
}

/// Writes `head` with a rewritten, length-delimited body.
pub fn write_rewritten(
    client: &mut TcpStream,
    head: &ResponseHead,
    body: &[u8],
    allowed_scope: Option<&str>,
) -> io::Result<()> {
    write!(client, "HTTP/1.1 {} {}\r\n", head.status, head.reason)?;
    for (name, value) in &head.headers {
        if name.eq_ignore_ascii_case("content-length")
            || name.eq_ignore_ascii_case("content-encoding")
            || name.eq_ignore_ascii_case("etag")
            || name.eq_ignore_ascii_case("transfer-encoding")
            || name.eq_ignore_ascii_case("connection")
            || name.eq_ignore_ascii_case("keep-alive")
            || (allowed_scope.is_some() && name.eq_ignore_ascii_case("service-worker-allowed"))
        {
            continue;
        }
        write!(client, "{name}: {value}\r\n")?;
    }
    if let Some(scope) = allowed_scope {
        write!(client, "Service-Worker-Allowed: {scope}\r\n")?;
    }
    write!(
        client,
        "Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )?;
    client.write_all(body)?;
    client.flush()
}

fn strip_origin_prefix<'a>(location: &'a str, origin: &str) -> Option<&'a str> {
    let rest = location.strip_prefix(origin)?;
    if rest.is_empty() || rest.starts_with(['/', '?', '#']) {
        Some(rest)
    } else {
        None
    }
}

/// Rewrites redirect `Location` headers from an upstream service to remain within the mounted module prefix.
pub fn rewrite_location_header(
    location: &str,
    prefix: &str,
    upstream_host: &str,
    upstream_port: u16,
) -> String {
    let upstream_prefix_http = format!("http://{upstream_host}:{upstream_port}");
    let upstream_prefix_https = format!("https://{upstream_host}:{upstream_port}");
    let default_http = (upstream_port == 80).then(|| format!("http://{upstream_host}"));
    let default_https = (upstream_port == 443).then(|| format!("https://{upstream_host}"));

    let path = if let Some(stripped) = strip_origin_prefix(location, &upstream_prefix_http) {
        stripped
    } else if let Some(stripped) = strip_origin_prefix(location, &upstream_prefix_https) {
        stripped
    } else if let Some(stripped) = default_http
        .as_deref()
        .and_then(|o| strip_origin_prefix(location, o))
    {
        stripped
    } else if let Some(stripped) = default_https
        .as_deref()
        .and_then(|o| strip_origin_prefix(location, o))
    {
        stripped
    } else if location.starts_with('/') && !location.starts_with("//") {
        location
    } else {
        return location.to_string();
    };

    let already_prefixed = path == prefix
        || path
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with(['/', '?', '#']));

    if path == "/" || path.is_empty() {
        format!("{prefix}/dashboard")
    } else if path.starts_with("/?") || path.starts_with("/#") {
        format!("{prefix}/dashboard{}", &path[1..])
    } else if already_prefixed {
        path.to_string()
    } else if path.starts_with(['?', '#']) {
        format!("{prefix}/dashboard{path}")
    } else {
        format!("{prefix}{path}")
    }
}

#[cfg(test)]
mod tests {
    use super::{
        is_rewritable, maybe_decompress_body, rewrite_location_header, rewrite_root_relative,
    };
    use crate::http::ResponseHead;
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use std::io::Write;

    #[test]
    fn prefixes_quoted_root_relative_paths() {
        let html = r#"<a href="/dashboard/providers"><script src='/_next/a.js'></script>"#;
        assert_eq!(
            rewrite_root_relative(html, "/omniroute"),
            r#"<a href="/omniroute/dashboard/providers"><script src='/omniroute/_next/a.js'></script>"#
        );
    }

    #[test]
    fn leaves_other_literals_alone() {
        for s in [
            r#""//cdn.example.com/x""#,
            r#""https://a.com/x""#,
            r#""/""#,
            r#""text/html""#,
            r#""/omniroute/dashboard""#,
        ] {
            assert_eq!(rewrite_root_relative(s, "/omniroute"), s);
        }
    }

    #[test]
    fn rewrites_css_urls_and_js_strings() {
        assert_eq!(
            rewrite_root_relative("a{background:url(/img/x.png)}", "/omniroute"),
            "a{background:url(/omniroute/img/x.png)}"
        );
        assert_eq!(
            rewrite_root_relative("a{background:URL(/img/x.png)}", "/omniroute"),
            "a{background:URL(/omniroute/img/x.png)}"
        );
        assert_eq!(
            rewrite_root_relative(r#"router.push("/home")"#, "/omniroute"),
            r#"router.push("/omniroute/home")"#
        );
        assert_eq!(
            rewrite_root_relative(
                r#"{"start_url":"/dashboard","icons":[{"src":"/icon-192.png"}]}"#,
                "/ominroute"
            ),
            r#"{"start_url":"/ominroute/dashboard","icons":[{"src":"/ominroute/icon-192.png"}]}"#
        );
    }

    #[test]
    fn rewrite_location_header_respects_prefix_boundaries_and_default_ports() {
        assert_eq!(
            rewrite_location_header("/app-settings", "/app", "127.0.0.1", 8080),
            "/app/app-settings"
        );
        assert_eq!(
            rewrite_location_header("/app/settings", "/app", "127.0.0.1", 8080),
            "/app/settings"
        );
        assert_eq!(
            rewrite_location_header("http://example.local/login", "/app", "example.local", 80),
            "/app/login"
        );
        assert_eq!(
            rewrite_location_header("https://example.local/login", "/app", "example.local", 443),
            "/app/login"
        );
        assert_eq!(
            rewrite_location_header("//cdn.example.com/a", "/app", "127.0.0.1", 8080),
            "//cdn.example.com/a"
        );
    }

    #[test]
    fn decompresses_gzip_upstream_body_before_rewriting() {
        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        enc.write_all(br#"<a href="/login">Sign in</a>"#)
            .expect("gzip");
        let compressed = enc.finish().expect("finish gzip");
        let head = ResponseHead {
            status: 200,
            reason: "OK".into(),
            headers: vec![
                ("Content-Type".into(), "text/html".into()),
                ("Content-Encoding".into(), "gzip".into()),
            ],
            buffered_body: vec![],
        };
        let plain = maybe_decompress_body(compressed, &head).expect("decompress");
        assert_eq!(
            rewrite_root_relative(&String::from_utf8_lossy(&plain), "/omniroute"),
            r#"<a href="/omniroute/login">Sign in</a>"#
        );
    }

    #[test]
    fn is_rewritable_rejects_304_204_and_non_text() {
        let head_304 = ResponseHead {
            status: 304,
            reason: "Not Modified".into(),
            headers: vec![("Content-Type".into(), "application/javascript".into())],
            buffered_body: vec![],
        };
        assert!(!is_rewritable(&head_304));

        let head_204 = ResponseHead {
            status: 204,
            reason: "No Content".into(),
            headers: vec![("Content-Type".into(), "text/html".into())],
            buffered_body: vec![],
        };
        assert!(!is_rewritable(&head_204));

        let head_json = ResponseHead {
            status: 200,
            reason: "OK".into(),
            headers: vec![("Content-Type".into(), "application/json".into())],
            buffered_body: vec![],
        };
        assert!(!is_rewritable(&head_json));

        let head_js = ResponseHead {
            status: 200,
            reason: "OK".into(),
            headers: vec![("Content-Type".into(), "application/javascript".into())],
            buffered_body: vec![],
        };
        assert!(is_rewritable(&head_js));

        let head_manifest = ResponseHead {
            status: 200,
            reason: "OK".into(),
            headers: vec![(
                "Content-Type".into(),
                "application/manifest+json; charset=utf-8".into(),
            )],
            buffered_body: vec![],
        };
        assert!(is_rewritable(&head_manifest));

        let head_br = ResponseHead {
            status: 200,
            reason: "OK".into(),
            headers: vec![
                ("Content-Type".into(), "text/html".into()),
                ("Content-Encoding".into(), "br".into()),
            ],
            buffered_body: vec![],
        };
        assert!(!is_rewritable(&head_br));
        assert!(maybe_decompress_body(vec![1, 2, 3], &head_br).is_err());
    }
}
