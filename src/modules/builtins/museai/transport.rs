use crate::config::Config;
use crate::providers::museai::noise::MuseNoiseSession;
use crate::providers::museai::protocol::Header;
use crate::providers::museai::ws_proxy::{connect_tunnel, ProxiedStream};
use std::io;
use std::net::TcpStream;
use std::time::{Duration, Instant};
use tungstenite::client::IntoClientRequest;
use tungstenite::http::HeaderValue;
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{client_tls_with_config, connect, HandshakeError, Message, WebSocket};

const MAX_MUSE_WS_FRAME_BYTES: usize = 16 * 1024 * 1024;
const MAX_MUSE_ASSEMBLED_PAYLOAD_BYTES: usize = 64 * 1024 * 1024;

pub const MUSE_WS_OPERATION_DEADLINE_SECS: u64 = 360;
pub const DEFAULT_MUSE_WS_HEARTBEAT_SECS: u64 = 10;

/// Ensures a process-wide default `rustls` `CryptoProvider` (`ring`) is installed before any TLS
/// handshake when transitive dependencies co-enable `aws-lc-rs` alongside `ring`.
#[allow(deprecated)]
pub fn ensure_rustls_crypto_provider() {
    static INIT: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    INIT.get_or_init(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

fn ws_heartbeat_interval() -> Duration {
    let secs = std::env::var("GW_MUSEAI_WS_HEARTBEAT_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(|s| s.clamp(1, 120))
        .unwrap_or(DEFAULT_MUSE_WS_HEARTBEAT_SECS);
    Duration::from_secs(secs)
}

/// Applies standard browser headers required for HTTP communication with Muse.ai endpoints.
pub fn apply_muse_http_headers<B>(
    mut req: ureq::RequestBuilder<B>,
    base_url: &str,
) -> ureq::RequestBuilder<B> {
    req = req
        .header("Origin", base_url)
        .header("Referer", &format!("{base_url}/"))
        .header(
            "User-Agent",
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/154.0.0.0 Safari/537.36",
        )
        .header(
            "sec-ch-ua",
            r#""Chromium";v="154", "Brave";v="154", "Not A(Brand";v="99""#,
        )
        .header("sec-ch-ua-mobile", "?0")
        .header("sec-ch-ua-platform", r#""Windows""#)
        .header("sec-fetch-dest", "empty")
        .header("sec-fetch-mode", "cors")
        .header("sec-fetch-site", "same-origin");
    req
}

/// Returns true if the URL points to a loopback host (127.0.0.1, localhost, [::1]).
pub fn is_loopback_url(url: &str) -> bool {
    let Some((_, rest)) = url.trim().split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host_port = authority
        .rsplit_once('@')
        .map(|(_, hp)| hp)
        .unwrap_or(authority);
    let host = if host_port.starts_with('[') {
        host_port
            .strip_prefix('[')
            .and_then(|s| s.split(']').next())
            .unwrap_or_default()
    } else {
        host_port.split(':').next().unwrap_or_default()
    };
    host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "::1"
}

fn is_metaaivm_ws_url(url: &str) -> bool {
    let Some((_, rest)) = url.trim().split_once("://") else {
        return false;
    };
    crate::providers::museai::session::is_allowed_muse_ws_authority(rest)
}

/// Validates an optional proxy URL string without silently falling back on malformed inputs.
pub fn validate_proxy_url(raw_proxy: &str) -> io::Result<()> {
    let trimmed = raw_proxy.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    ureq::Proxy::new(trimmed).map(|_| ()).map_err(|err| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Invalid Muse proxy URL: {err}"),
        )
    })
}

/// Returns a pooled `ureq::Agent` configured to bypass ambient HTTP/HTTPS proxies for loopback hosts.
pub fn ureq_agent_for(url: &str) -> ureq::Agent {
    ensure_rustls_crypto_provider();
    let opts = crate::runtime::http_pool::HttpAgentOptions {
        bypass_proxy: is_loopback_url(url),
        ..Default::default()
    };
    crate::runtime::http_pool::pooled_http_agent(opts).unwrap_or_else(|_| {
        let mut builder = ureq::Agent::config_builder();
        if opts.bypass_proxy {
            builder = builder.proxy(None);
        }
        ureq::Agent::new_with_config(builder.build())
    })
}

/// Returns a pooled `ureq::Agent` with optional explicit per-account HTTP/HTTPS proxy (bypassing for loopback)
/// and a bounded 30-second global HTTP timeout so stalled proxies fail over promptly.
/// Fails closed with `InvalidInput` if an explicit non-empty proxy URL cannot be parsed.
pub fn ureq_agent_for_proxy(url: &str, proxy_url: Option<&str>) -> io::Result<ureq::Agent> {
    ureq_agent_for_proxy_with_timeout(url, proxy_url, Duration::from_secs(30))
}

/// Returns a pooled `ureq::Agent` with optional explicit per-account HTTP/HTTPS proxy and custom timeout.
pub fn ureq_agent_for_proxy_with_timeout(
    url: &str,
    proxy_url: Option<&str>,
    timeout: Duration,
) -> io::Result<ureq::Agent> {
    ensure_rustls_crypto_provider();
    let opts = crate::runtime::http_pool::HttpAgentOptions {
        bypass_proxy: is_loopback_url(url),
        proxy_url,
        timeout_global: Some(timeout),
        ..Default::default()
    };
    crate::runtime::http_pool::pooled_http_agent(opts).map_err(|err| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Invalid Muse per-account proxy URL: {err}"),
        )
    })
}

/// Returns a pooled `ureq::Agent` with HTTP redirects strictly disabled (`max_redirects = 0`)
/// to prevent `302 Found` SSRF bypasses on remote media and attachment fetches.
pub fn ureq_agent_no_redirect_with_timeout(
    url: &str,
    proxy_url: Option<&str>,
    timeout: Duration,
) -> io::Result<ureq::Agent> {
    ensure_rustls_crypto_provider();
    let opts = crate::runtime::http_pool::HttpAgentOptions {
        bypass_proxy: is_loopback_url(url) || proxy_url.is_none(),
        proxy_url,
        timeout_global: Some(timeout),
        max_redirects: 0,
        http_status_as_error: true,
    };
    crate::runtime::http_pool::pooled_http_agent(opts).map_err(|err| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Invalid Muse per-account proxy URL: {err}"),
        )
    })
}

enum MuseSocketStream {
    Direct(Box<WebSocket<MaybeTlsStream<TcpStream>>>),
    Proxied {
        socket: Box<WebSocket<MaybeTlsStream<ProxiedStream>>>,
        tcp: TcpStream,
    },
}

impl MuseSocketStream {
    fn set_read_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        match self {
            Self::Direct(socket) => match socket.get_mut() {
                MaybeTlsStream::Plain(tcp) => tcp.set_read_timeout(timeout),
                MaybeTlsStream::Rustls(tls) => tls.get_mut().set_read_timeout(timeout),
                _ => Err(io::Error::other("Unsupported Muse TLS transport")),
            },
            Self::Proxied { tcp, .. } => tcp.set_read_timeout(timeout),
        }
    }

    fn set_deadlines(&mut self, remaining: Duration) -> io::Result<()> {
        match self {
            Self::Direct(socket) => {
                let tcp = match socket.get_mut() {
                    MaybeTlsStream::Plain(tcp) => tcp,
                    MaybeTlsStream::Rustls(tls) => tls.get_mut(),
                    _ => return Err(io::Error::other("Unsupported Muse TLS transport")),
                };
                tcp.set_read_timeout(Some(remaining))?;
                tcp.set_write_timeout(Some(remaining))
            }
            Self::Proxied { tcp, .. } => {
                tcp.set_read_timeout(Some(remaining))?;
                tcp.set_write_timeout(Some(remaining))
            }
        }
    }

    fn send(&mut self, message: Message) -> io::Result<()> {
        let res = match self {
            Self::Direct(socket) => socket.send(message),
            Self::Proxied { socket, .. } => socket.send(message),
        };
        res.map_err(io::Error::other)
    }

    fn read(&mut self) -> io::Result<Message> {
        let res = match self {
            Self::Direct(socket) => socket.read(),
            Self::Proxied { socket, .. } => socket.read(),
        };
        res.map_err(|error| {
            let kind = match error {
                tungstenite::Error::Io(error) => error.kind(),
                _ => io::ErrorKind::Other,
            };
            io::Error::new(kind, "Muse WebSocket read failed")
        })
    }
}

pub(crate) fn build_ws_request(
    url: &str,
    origin: &str,
    cookie: &str,
) -> io::Result<tungstenite::handshake::client::Request> {
    let mut request = url
        .into_client_request()
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
    let base_headers: &[(&str, &str)] = &[
        ("Origin", origin),
        (
            "User-Agent",
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/154.0.0.0 Safari/537.36",
        ),
        ("Accept-Language", "en-US,en;q=0.9"),
        ("Cache-Control", "no-cache"),
        ("Pragma", "no-cache"),
    ];
    for &(name, val) in base_headers {
        let hv = HeaderValue::from_str(val)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
        request.headers_mut().insert(name, hv);
    }
    // Real browsers never attach `muse.ai` domain cookies cross-site to `*.metaaivm.com` WebSockets;
    // keep Cookie attachment strictly for non-metaaivm loopback test mocks.
    if !cookie.is_empty() && !is_metaaivm_ws_url(url) {
        let hv = HeaderValue::from_str(cookie)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
        request.headers_mut().insert("Cookie", hv);
    }
    Ok(request)
}

fn map_ws_connect_error(err: tungstenite::Error, has_cookie: bool) -> io::Error {
    match err {
        tungstenite::Error::Http(ref resp)
            if resp.status().as_u16() == 401 || resp.status().as_u16() == 403 =>
        {
            let code = resp.status().as_u16();
            let detail = if has_cookie {
                "cookie or session token expired"
            } else {
                "access_token expired and no session cookie is configured (export HAR with sensitive data / cookies to enable auto-refresh)"
            };
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("Muse WebSocket authentication failed (HTTP {code}): {detail}"),
            )
        }
        tungstenite::Error::Http(ref resp) if resp.status().as_u16() == 502 => io::Error::new(
            io::ErrorKind::ConnectionRefused,
            "Muse WebSocket connection failed: HTTP error: 502 Bad Gateway (target VM endpoint offline or expired; please verify VM ID and session cookie in settings)",
        ),
        other => io::Error::other(format!("Muse WebSocket connection failed: {other}")),
    }
}

#[allow(dead_code)]
pub struct MuseWebSocket {
    socket: MuseSocketStream,
    deadline: Instant,
}

#[allow(dead_code)]
pub fn muse_ws_operation_deadline_secs() -> u64 {
    MUSE_WS_OPERATION_DEADLINE_SECS
}

#[allow(dead_code)]
impl MuseWebSocket {
    pub fn connect(url: &str, origin: &str, cookie: &str) -> io::Result<Self> {
        Self::connect_with_proxy(url, origin, cookie, None)
    }

    pub fn connect_with_proxy(
        url: &str,
        origin: &str,
        cookie: &str,
        proxy_url: Option<&str>,
    ) -> io::Result<Self> {
        ensure_rustls_crypto_provider();
        let has_cookie = !cookie.trim().is_empty();
        let request = build_ws_request(url, origin, cookie)?;
        let active_proxy = if is_loopback_url(url) {
            None
        } else {
            proxy_url.map(str::trim).filter(|p| !p.is_empty())
        };

        let mut socket = if let Some(proxy) = active_proxy {
            let (tunneled, tcp) = connect_tunnel(url, proxy)?;
            let (ws, _) =
                client_tls_with_config(request, tunneled, None, None).map_err(|err| match err {
                    HandshakeError::Failure(ws_err) => map_ws_connect_error(ws_err, has_cookie),
                    HandshakeError::Interrupted(_) => io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "Muse WebSocket handshake interrupted",
                    ),
                })?;
            MuseSocketStream::Proxied {
                socket: Box::new(ws),
                tcp,
            }
        } else {
            let (ws, _) = connect(request).map_err(|e| map_ws_connect_error(e, has_cookie))?;
            MuseSocketStream::Direct(Box::new(ws))
        };

        socket.set_read_timeout(Some(Duration::from_secs(300)))?;
        Ok(Self {
            socket,
            deadline: Instant::now() + Duration::from_secs(MUSE_WS_OPERATION_DEADLINE_SECS),
        })
    }

    fn apply_deadline(&mut self) -> io::Result<()> {
        let remaining = self
            .deadline
            .checked_duration_since(Instant::now())
            .filter(|remaining| !remaining.is_zero())
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::TimedOut, "Muse operation deadline exceeded")
            })?;
        self.socket.set_deadlines(remaining)
    }

    pub fn send_binary(&mut self, message: &[u8]) -> io::Result<()> {
        self.apply_deadline()?;
        crate::runtime::logger::log_message(
            "DEBUG",
            "museai_transport",
            &format!("Sending binary frame (length: {})", message.len()),
        );
        if message.len() > MAX_MUSE_WS_FRAME_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Muse.ai WebSocket frame too large",
            ));
        }
        self.socket.send(Message::Binary(message.to_vec()))
    }

    fn apply_read_heartbeat_window(&mut self) -> io::Result<()> {
        let remaining = self
            .deadline
            .checked_duration_since(Instant::now())
            .filter(|remaining| !remaining.is_zero())
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::TimedOut, "Muse operation deadline exceeded")
            })?;
        self.socket
            .set_deadlines(remaining.min(ws_heartbeat_interval()))
    }

    pub fn read_binary(&mut self) -> io::Result<Vec<u8>> {
        loop {
            self.apply_read_heartbeat_window()?;
            let msg = match self.socket.read() {
                Ok(m) => m,
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    if Instant::now() >= self.deadline {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "Muse operation deadline exceeded",
                        ));
                    }
                    // Send active WebSocket Ping keepalive so Static ISP proxies / NAT tables
                    // never drop silent 60-180s CVM video render connections, and dead peers fail fast.
                    self.apply_deadline()?;
                    self.socket.send(Message::Ping(b"muse-hb".to_vec()))?;
                    continue;
                }
                Err(err) => return Err(err),
            };
            match msg {
                Message::Binary(message) if message.len() <= MAX_MUSE_WS_FRAME_BYTES => {
                    return Ok(message)
                }
                Message::Binary(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "Muse.ai WebSocket frame too large",
                    ));
                }
                Message::Close(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "Muse.ai WebSocket closed",
                    ));
                }
                Message::Ping(payload) => {
                    self.apply_deadline()?;
                    self.socket.send(Message::Pong(payload))?;
                }
                Message::Text(_) | Message::Pong(_) | Message::Frame(_) => {}
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn send_encrypted_service_request(
        &mut self,
        session: &mut MuseNoiseSession,
        service: u64,
        stream_id: u64,
        verb: &str,
        path: &str,
        headers: &[Header],
        body: &[u8],
    ) -> io::Result<()> {
        let chunk_id = (uuid::Uuid::new_v4().as_u128() & 0x7FFF_FFFF_FFFF_FFFF) as i64;

        // Send single ApplicationRequest with body and end_body = true
        let app_req = crate::providers::museai::protocol::encode_application_request(
            verb, path, headers, body, true,
        );
        let frame_req =
            crate::providers::museai::protocol::encode_service_frame_request(stream_id, &app_req);
        let svc_req =
            crate::providers::museai::protocol::encode_service_request(service, &frame_req);

        let frames =
            crate::providers::museai::protocol::encode_transport_frames(chunk_id, &svc_req)?;
        for frame in frames {
            let mut encrypted = vec![0u8; frame.len() + 64];
            let len = session
                .encrypt(&frame, &mut encrypted)
                .map_err(io::Error::other)?;
            crate::runtime::logger::log_message(
                "DEBUG",
                "museai_transport",
                &format!(
                    "Sending ApplicationRequest frame with full body (len: {})",
                    len
                ),
            );
            self.send_binary(&encrypted[..len])?;
        }

        Ok(())
    }

    pub fn read_encrypted_service_frame(
        &mut self,
        session: &mut crate::providers::museai::noise::MuseNoiseSession,
    ) -> io::Result<crate::providers::museai::protocol::ServiceFrame> {
        let mut assembled_payload: Vec<u8> = Vec::new();
        let mut expected_total: u32 = 0;
        let mut expected_id: i64 = 0;
        let mut expected_index: u32 = 0;

        loop {
            let cipher = self.read_binary()?;
            let mut plain = vec![0u8; cipher.len() + 64];
            let len = session
                .decrypt(&cipher, &mut plain)
                .map_err(io::Error::other)?;
            let frame = crate::providers::museai::protocol::decode_transport_frame(&plain[..len])?;
            if expected_index == 0 {
                if frame.chunk_index != 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "Muse transport stream did not start at chunk_index 0",
                    ));
                }
                expected_id = frame.chunk_id;
                expected_total = frame.total_chunks;
            } else {
                if frame.chunk_id != expected_id || frame.total_chunks != expected_total {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "Mismatched transport chunk ID or total_chunks",
                    ));
                }
                if frame.chunk_index != expected_index {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "Out-of-order Muse transport chunk index",
                    ));
                }
            }
            if assembled_payload.len().saturating_add(frame.payload.len())
                > MAX_MUSE_ASSEMBLED_PAYLOAD_BYTES
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Muse assembled service payload exceeded size limit",
                ));
            }
            assembled_payload.extend_from_slice(&frame.payload);
            expected_index += 1;
            if expected_index >= expected_total {
                break;
            }
        }

        let svc_resp =
            crate::providers::museai::protocol::decode_service_response(&assembled_payload)?;
        crate::providers::museai::protocol::decode_service_frame(&svc_resp)
    }
}

#[derive(Debug)]
pub struct UpstreamResponse {
    pub status: u16,
    pub body: String,
    pub content_type: String,
}

pub fn send_museai_request(
    url: &str,
    method: &str,
    body_json: &str,
    config: &Config,
) -> io::Result<UpstreamResponse> {
    let base = config.museai_base_url.trim_end_matches('/');

    let mut is_json = false;
    let has_body = !body_json.is_empty()
        && (method.eq_ignore_ascii_case("post") || method.eq_ignore_ascii_case("put"));
    if has_body {
        is_json = true;
    }

    let is_auth_check = url.ends_with("/api/auth/check") && method.eq_ignore_ascii_case("post");
    let selected_proxy = crate::providers::museai::chat::proxy_routing::select_single_proxy(
        &config.museai_proxy_url,
    );
    let agent = ureq_agent_for_proxy(url, selected_proxy.as_deref())?;

    let response_res = if method.eq_ignore_ascii_case("get") {
        let mut b = agent
            .get(url)
            .header("Accept", "application/json")
            .header("Origin", base)
            .header("Referer", &format!("{base}/"))
            .header("User-Agent", "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/154.0.0.0 Safari/537.36")
            .header("sec-ch-ua", r#""Chromium";v="154", "Brave";v="154", "Not A(Brand";v="99""#)
            .header("sec-ch-ua-mobile", "?0")
            .header("sec-ch-ua-platform", r#""Windows""#)
            .header("sec-fetch-dest", "empty")
            .header("sec-fetch-mode", "cors")
            .header("sec-fetch-site", "same-origin")
            .header("sec-gpc", "1")
            .header("cache-control", "no-cache")
            .header("pragma", "no-cache");
        if !config.museai_cookie.is_empty() {
            b = b.header("Cookie", &config.museai_cookie);
        }
        b.call()
    } else if method.eq_ignore_ascii_case("put") {
        let mut b = agent
            .put(url)
            .header("Accept", "application/json")
            .header("Origin", base)
            .header("Referer", &format!("{base}/"))
            .header("User-Agent", "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/154.0.0.0 Safari/537.36")
            .header("sec-ch-ua", r#""Chromium";v="154", "Brave";v="154", "Not A(Brand";v="99""#)
            .header("sec-ch-ua-mobile", "?0")
            .header("sec-ch-ua-platform", r#""Windows""#)
            .header("sec-fetch-dest", "empty")
            .header("sec-fetch-mode", "cors")
            .header("sec-fetch-site", "same-origin")
            .header("sec-gpc", "1")
            .header("cache-control", "no-cache")
            .header("pragma", "no-cache");
        if !config.museai_cookie.is_empty() {
            b = b.header("Cookie", &config.museai_cookie);
        }
        if is_json {
            b = b.header("Content-Type", "application/json");
            b.send(body_json)
        } else {
            b.send_empty()
        }
    } else {
        let mut b = agent
            .post(url)
            .header("Accept", "application/json")
            .header("Origin", base)
            .header("Referer", &format!("{base}/"))
            .header("User-Agent", "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/154.0.0.0 Safari/537.36")
            .header("sec-ch-ua", r#""Chromium";v="154", "Brave";v="154", "Not A(Brand";v="99""#)
            .header("sec-ch-ua-mobile", "?0")
            .header("sec-ch-ua-platform", r#""Windows""#)
            .header("sec-fetch-dest", "empty")
            .header("sec-fetch-mode", "cors")
            .header("sec-fetch-site", "same-origin")
            .header("sec-gpc", "1")
            .header("cache-control", "no-cache")
            .header("pragma", "no-cache");
        if !config.museai_cookie.is_empty() {
            b = b.header("Cookie", &config.museai_cookie);
        }
        if is_auth_check {
            b = b.header("next-action", "009276f6a217bd1a06954e5ac591c5cbd42c0afca5");
        }
        if is_json {
            b = b.header("Content-Type", "application/json");
            b.send(body_json)
        } else {
            b.send_empty()
        }
    };

    match response_res {
        Ok(mut res) => {
            let status = u16::from(res.status());
            if status == 401 || status == 403 {
                let msg = "Muse.ai authentication failed: cookie is expired, invalid, or missing. Please configure a valid session cookie in settings.";
                return Ok(UpstreamResponse {
                    status: 401,
                    body: format!("{{\"error\":{{\"message\":\"{msg}\"}},\"message\":\"{msg}\"}}"),
                    content_type: "application/json".to_string(),
                });
            }
            let content_type = res
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("application/json")
                .to_string();

            let body = match res.body_mut().read_to_string() {
                Ok(b) => b,
                Err(e) => {
                    return Err(io::Error::other(format!(
                        "Failed to read upstream body: {e}"
                    )));
                }
            };

            Ok(UpstreamResponse {
                status,
                body,
                content_type,
            })
        }
        Err(e) => {
            let (status, content_type, body) = match e {
                ureq::Error::StatusCode(401 | 403) => {
                    let msg = "Muse.ai authentication failed: cookie is expired, invalid, or missing. Please configure a valid session cookie in settings.";
                    (
                        401,
                        "application/json".to_string(),
                        format!("{{\"error\":{{\"message\":\"{msg}\"}},\"message\":\"{msg}\"}}"),
                    )
                }
                ureq::Error::StatusCode(status) => {
                    let msg = format!("Upstream returned HTTP {status}");
                    let text = serde_json::json!({
                        "error": { "message": &msg },
                        "message": &msg
                    })
                    .to_string();
                    (status, "application/json".to_string(), text)
                }
                _ => {
                    let msg = format!("Upstream network error: {e}");
                    let text = serde_json::json!({
                        "error": { "message": &msg },
                        "message": &msg
                    })
                    .to_string();
                    (502, "application/json".to_string(), text)
                }
            };

            Ok(UpstreamResponse {
                status,
                body,
                content_type,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        build_ws_request, ensure_rustls_crypto_provider, MuseWebSocket,
        DEFAULT_MUSE_WS_HEARTBEAT_SECS,
    };
    use std::net::TcpListener;

    #[test]
    fn default_ws_heartbeat_is_10_seconds_for_carrier_nat_safety() {
        assert_eq!(DEFAULT_MUSE_WS_HEARTBEAT_SECS, 10);
    }

    #[test]
    fn wss_tls_handshake_installs_rustls_crypto_provider_without_panicking() {
        ensure_rustls_crypto_provider();
        assert!(rustls::crypto::CryptoProvider::get_default().is_some());

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let acceptor = std::thread::spawn(move || {
            let _ = listener.accept();
        });
        let res = MuseWebSocket::connect(
            &format!("wss://localhost:{}/v1/noise", addr.port()),
            "https://muse.ai",
            "",
        );
        assert!(
            res.is_err(),
            "closed non-TLS peer returns Err without rustls panic"
        );
        let _ = acceptor.join();
    }

    #[test]
    fn ws_request_omits_muse_cookie_on_metaaivm_hosts_but_keeps_loopback_mock_cookie() {
        let hatch_req = build_ws_request(
            "wss://hatch.metaaivm.com/v1/noise?vm_id=v1&auth_token=t1",
            "https://muse.ai",
            "hatch_sess=secret_muse_cookie",
        )
        .unwrap();
        assert!(hatch_req.headers().get("Cookie").is_none());
        assert!(hatch_req
            .headers()
            .get("User-Agent")
            .unwrap()
            .to_str()
            .unwrap()
            .contains("Chrome/154.0.0.0"));

        let loopback_req = build_ws_request(
            "ws://127.0.0.1:18080/v1/noise",
            "http://127.0.0.1:18080",
            "hatch_sess=loopback_test",
        )
        .unwrap();
        assert_eq!(
            loopback_req
                .headers()
                .get("Cookie")
                .unwrap()
                .to_str()
                .unwrap(),
            "hatch_sess=loopback_test"
        );
    }
}
