use base64::Engine;
use rustls::pki_types::ServerName;
use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

const PROXY_CONNECT_TIMEOUT_SECS: u64 = 30;
const MAX_CONNECT_RESPONSE_BYTES: usize = 16 * 1024;

/// A synchronous stream tunneled through an HTTP or HTTPS proxy via `CONNECT`.
pub enum ProxiedStream {
    Http(TcpStream),
    Https(Box<rustls::StreamOwned<rustls::ClientConnection, TcpStream>>),
}

impl Read for ProxiedStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Http(tcp) => tcp.read(buf),
            Self::Https(tls) => tls.read(buf),
        }
    }
}

impl Write for ProxiedStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Http(tcp) => tcp.write(buf),
            Self::Https(tls) => tls.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Http(tcp) => tcp.flush(),
            Self::Https(tls) => tls.flush(),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ParsedProxy {
    pub use_tls: bool,
    pub host: String,
    pub port: u16,
    pub basic_auth: Option<String>,
}

/// Parses an `http://` or `https://` proxy URL into host, port, TLS mode, and optional Basic auth.
pub(crate) fn parse_proxy_url(raw: &str) -> io::Result<ParsedProxy> {
    let trimmed = raw.trim();
    let (scheme, rest) = trimmed.split_once("://").ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid Muse proxy URL: missing scheme",
        )
    })?;

    let (use_tls, default_port) = if scheme.eq_ignore_ascii_case("http") {
        (false, 80u16)
    } else if scheme.eq_ignore_ascii_case("https") {
        (true, 443u16)
    } else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Unsupported Muse proxy scheme '{scheme}': expected http or https"),
        ));
    };

    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid Muse proxy URL: missing host",
        ));
    }

    let (userinfo, host_port) = match authority.rsplit_once('@') {
        Some((info, hp)) => (Some(info), hp),
        None => (None, authority),
    };

    let (host, port) = parse_host_port(host_port, default_port, "proxy")?;
    let basic_auth = userinfo.and_then(encode_basic_auth);

    Ok(ParsedProxy {
        use_tls,
        host,
        port,
        basic_auth,
    })
}

/// Parses a `ws://` or `wss://` target URL into `(host, port)`.
pub(crate) fn parse_ws_target(target_url: &str) -> io::Result<(String, u16)> {
    let trimmed = target_url.trim();
    let (scheme, rest) = trimmed.split_once("://").ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid Muse WebSocket URL: missing scheme",
        )
    })?;

    let default_port = if scheme.eq_ignore_ascii_case("ws") {
        80u16
    } else if scheme.eq_ignore_ascii_case("wss") {
        443u16
    } else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Unsupported Muse WebSocket scheme '{scheme}': expected ws or wss"),
        ));
    };

    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, hp)| hp);
    parse_host_port(host_port, default_port, "WebSocket target")
}

/// Establishes an HTTP/HTTPS `CONNECT` tunnel to `target_url` through `proxy_url`.
/// Returns the tunneled stream and a cloned `TcpStream` handle for deadline management.
pub fn connect_tunnel(target_url: &str, proxy_url: &str) -> io::Result<(ProxiedStream, TcpStream)> {
    let proxy = parse_proxy_url(proxy_url)?;
    let (target_host, target_port) = parse_ws_target(target_url)?;

    let timeout = Duration::from_secs(PROXY_CONNECT_TIMEOUT_SECS);
    let tcp = connect_tcp_with_timeout(&proxy.host, proxy.port, timeout)?;
    tcp.set_read_timeout(Some(timeout))?;
    tcp.set_write_timeout(Some(timeout))?;
    let tcp_handle = tcp.try_clone()?;

    let mut stream = if proxy.use_tls {
        wrap_proxy_tls(tcp, &proxy.host)?
    } else {
        ProxiedStream::Http(tcp)
    };

    perform_connect_handshake(
        &mut stream,
        &target_host,
        target_port,
        proxy.basic_auth.as_deref(),
    )?;

    Ok((stream, tcp_handle))
}

fn connect_tcp_with_timeout(host: &str, port: u16, timeout: Duration) -> io::Result<TcpStream> {
    let addrs: Vec<_> = (host, port)
        .to_socket_addrs()
        .map_err(|err| {
            io::Error::new(
                err.kind(),
                format!("Failed to resolve Muse proxy host '{host}': {err}"),
            )
        })?
        .collect();

    if addrs.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::AddrNotAvailable,
            format!("Muse proxy host '{host}' resolved to no addresses"),
        ));
    }

    let mut last_err: Option<io::Error> = None;
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, timeout) {
            Ok(stream) => return Ok(stream),
            Err(err) => last_err = Some(err),
        }
    }

    Err(last_err.unwrap_or_else(|| {
        io::Error::new(
            io::ErrorKind::ConnectionRefused,
            format!("Failed to connect to Muse proxy '{host}:{port}'"),
        )
    }))
}

fn shared_proxy_tls_config() -> io::Result<Arc<rustls::ClientConfig>> {
    static TLS_CONFIG: std::sync::OnceLock<Result<Arc<rustls::ClientConfig>, String>> =
        std::sync::OnceLock::new();
    let cached = TLS_CONFIG.get_or_init(|| {
        let mut root_store = rustls::RootCertStore::empty();
        root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let tls_config = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|err| format!("Failed to initialize proxy TLS config: {err}"))?
            .with_root_certificates(root_store)
            .with_no_client_auth();
        Ok(Arc::new(tls_config))
    });
    cached
        .as_ref()
        .map(Arc::clone)
        .map_err(|msg| io::Error::other(msg.clone()))
}

fn wrap_proxy_tls(tcp: TcpStream, proxy_host: &str) -> io::Result<ProxiedStream> {
    let tls_config = shared_proxy_tls_config()?;
    let server_name = ServerName::try_from(proxy_host.to_string()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Invalid Muse proxy TLS host '{proxy_host}'"),
        )
    })?;

    let conn = rustls::ClientConnection::new(tls_config, server_name)
        .map_err(|err| io::Error::other(format!("Failed to start proxy TLS handshake: {err}")))?;

    Ok(ProxiedStream::Https(Box::new(rustls::StreamOwned::new(
        conn, tcp,
    ))))
}

fn perform_connect_handshake<S: Read + Write>(
    stream: &mut S,
    target_host: &str,
    target_port: u16,
    basic_auth: Option<&str>,
) -> io::Result<()> {
    let authority = format_authority(target_host, target_port);
    let mut req = String::with_capacity(256);
    req.push_str("CONNECT ");
    req.push_str(&authority);
    req.push_str(" HTTP/1.1\r\nHost: ");
    req.push_str(&authority);
    req.push_str("\r\nProxy-Connection: Keep-Alive\r\n");
    if let Some(encoded) = basic_auth {
        req.push_str("Proxy-Authorization: Basic ");
        req.push_str(encoded);
        req.push_str("\r\n");
    }
    req.push_str("\r\n");

    stream.write_all(req.as_bytes())?;
    stream.flush()?;

    // Read byte-by-byte until CRLFCRLF so no tunneled payload bytes are over-read.
    let mut response = Vec::with_capacity(256);
    let mut byte = [0u8; 1];
    while response.len() < MAX_CONNECT_RESPONSE_BYTES {
        let n = stream.read(&mut byte)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "Muse proxy closed connection during CONNECT handshake",
            ));
        }
        response.push(byte[0]);
        if response.ends_with(b"\r\n\r\n") {
            break;
        }
    }

    if !response.ends_with(b"\r\n\r\n") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Muse proxy CONNECT response header exceeded limit",
        ));
    }

    let header_text = String::from_utf8_lossy(&response);
    let status_line = header_text.lines().next().unwrap_or_default().trim();
    let mut parts = status_line.split_whitespace();
    let http_ver = parts.next().unwrap_or_default();
    let status_code = parts.next().unwrap_or_default();

    if !http_ver.starts_with("HTTP/1.") || status_code != "200" {
        return Err(io::Error::new(
            io::ErrorKind::ConnectionRefused,
            format!("Muse proxy CONNECT tunnel rejected (status: {status_code})"),
        ));
    }

    Ok(())
}

fn format_authority(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

fn parse_host_port(host_port: &str, default_port: u16, label: &str) -> io::Result<(String, u16)> {
    if host_port.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Invalid Muse {label} URL: empty host"),
        ));
    }

    if let Some(after_bracket) = host_port.strip_prefix('[') {
        let (host, rest) = after_bracket.split_once(']').ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("Invalid Muse {label} URL: unclosed IPv6 bracket"),
            )
        })?;
        if host.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("Invalid Muse {label} URL: empty IPv6 host"),
            ));
        }
        let port = if let Some(port_str) = rest.strip_prefix(':') {
            port_str.parse::<u16>().map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("Invalid Muse {label} URL: invalid port"),
                )
            })?
        } else if rest.is_empty() {
            default_port
        } else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("Invalid Muse {label} URL: unexpected characters after IPv6 host"),
            ));
        };
        return Ok((host.to_string(), port));
    }

    let (host, port) = match host_port.rsplit_once(':') {
        Some((h, port_str)) => {
            let p = port_str.parse::<u16>().map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("Invalid Muse {label} URL: invalid port"),
                )
            })?;
            (h, p)
        }
        None => (host_port, default_port),
    };

    if host.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Invalid Muse {label} URL: empty host"),
        ));
    }

    Ok((host.to_string(), port))
}

fn encode_basic_auth(userinfo: &str) -> Option<String> {
    if userinfo.is_empty() {
        return None;
    }
    let decoded = match userinfo.split_once(':') {
        Some((user, pass)) => format!("{}:{}", percent_decode(user), percent_decode(pass)),
        None => format!("{}:", percent_decode(userinfo)),
    };
    Some(base64::engine::general_purpose::STANDARD.encode(decoded.as_bytes()))
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::thread;

    #[test]
    fn parse_proxy_url_supports_http_https_and_percent_encoded_userinfo() {
        let http = parse_proxy_url("http://proxy.example.com:8080").expect("http proxy");
        assert!(!http.use_tls);
        assert_eq!(http.host, "proxy.example.com");
        assert_eq!(http.port, 8080);
        assert!(http.basic_auth.is_none());

        let https = parse_proxy_url("https://alice%40mail:s%3Aecret@jp.example.com#tag")
            .expect("https proxy");
        assert!(https.use_tls);
        assert_eq!(https.host, "jp.example.com");
        assert_eq!(https.port, 443);
        let expected_auth = base64::engine::general_purpose::STANDARD.encode("alice@mail:s:ecret");
        assert_eq!(https.basic_auth.as_deref(), Some(expected_auth.as_str()));
    }

    #[test]
    fn parse_proxy_url_rejects_unsupported_scheme() {
        let err = parse_proxy_url("socks5://127.0.0.1:1080").expect_err("socks5 rejected");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn parse_ws_target_extracts_default_and_explicit_ports() {
        assert_eq!(
            parse_ws_target("wss://hatch.metaaivm.com/v1/noise?foo=1").expect("wss default"),
            ("hatch.metaaivm.com".to_string(), 443)
        );
        assert_eq!(
            parse_ws_target("ws://127.0.0.1:9001/ws").expect("ws explicit"),
            ("127.0.0.1".to_string(), 9001)
        );
        assert_eq!(
            parse_ws_target("wss://[::1]:8443/v1/noise").expect("ipv6"),
            ("::1".to_string(), 8443)
        );
    }

    #[test]
    fn connect_tunnel_succeeds_against_loopback_http_proxy() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock proxy");
        let addr = listener.local_addr().expect("proxy addr");

        let server = thread::spawn(move || {
            let (mut conn, _) = listener.accept().expect("accept");
            let mut buf = [0u8; 512];
            let n = conn.read(&mut buf).expect("read connect");
            let req = String::from_utf8_lossy(&buf[..n]).into_owned();
            assert!(req.starts_with("CONNECT hatch.metaaivm.com:443 HTTP/1.1\r\n"));
            assert!(req.contains("Proxy-Authorization: Basic "));
            conn.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                .expect("write 200");
            conn.write_all(b"TUNNELED").expect("write tunneled payload");
        });

        let proxy_url = format!("http://user1:tok1@127.0.0.1:{}", addr.port());
        let (mut stream, _tcp) = connect_tunnel("wss://hatch.metaaivm.com/v1/noise", &proxy_url)
            .expect("connect tunnel");

        let mut payload = [0u8; 8];
        stream.read_exact(&mut payload).expect("read tunneled");
        assert_eq!(&payload, b"TUNNELED");
        server.join().expect("server thread");
    }

    #[test]
    fn connect_tunnel_rejects_non_200_proxy_response() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock proxy");
        let addr = listener.local_addr().expect("proxy addr");

        let server = thread::spawn(move || {
            let (mut conn, _) = listener.accept().expect("accept");
            let mut buf = [0u8; 512];
            let _ = conn.read(&mut buf);
            conn.write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\n\r\n")
                .expect("write 407");
        });

        let proxy_url = format!("http://127.0.0.1:{}", addr.port());
        let err = match connect_tunnel("wss://hatch.metaaivm.com/v1/noise", &proxy_url) {
            Ok(_) => panic!("expected 407 rejection"),
            Err(err) => err,
        };
        assert_eq!(err.kind(), io::ErrorKind::ConnectionRefused);
        assert!(err.to_string().contains("407"));
        server.join().expect("server thread");
    }
}
