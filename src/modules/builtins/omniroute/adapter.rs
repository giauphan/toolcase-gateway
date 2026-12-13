use crate::config::Config;
use crate::http::{read_response_head, stream_response, Request, ResponseHead};
use crate::rewrite::replace_model;
use std::io::{self, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

const MAX_CONNECT_TIMEOUT_SECS: u64 = 10;

const HOP_BY_HOP: [&str; 8] = [
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

pub struct OmniRouteAdapter;

impl OmniRouteAdapter {
    pub fn open_upstream(
        client: &TcpStream,
        request: &Request,
        config: &Config,
        model: &str,
    ) -> io::Result<TcpStream> {
        Self::open_upstream_with_path(client, request, None, config, model)
    }

    pub fn open_upstream_with_path(
        client: &TcpStream,
        request: &Request,
        path_override: Option<&str>,
        config: &Config,
        model: &str,
    ) -> io::Result<TcpStream> {
        let host = config.target_host.as_str();
        let port = config.target_port;
        let connect_timeout = match config.io_timeout {
            Some(t) => t.min(Duration::from_secs(MAX_CONNECT_TIMEOUT_SECS)),
            None => Duration::from_secs(MAX_CONNECT_TIMEOUT_SECS),
        };
        let addrs: Vec<_> = (host, port).to_socket_addrs()?.collect();
        let mut last_err: Option<io::Error> = None;
        let mut connected: Option<TcpStream> = None;
        for addr in addrs {
            match TcpStream::connect_timeout(&addr, connect_timeout) {
                Ok(stream) => {
                    connected = Some(stream);
                    break;
                }
                Err(err) => last_err = Some(err),
            }
        }
        let mut upstream = connected.ok_or_else(|| {
            last_err.unwrap_or_else(|| {
                io::Error::new(
                    io::ErrorKind::AddrNotAvailable,
                    format!("No addresses resolved for {host}:{port}"),
                )
            })
        })?;
        if let Some(timeout) = config.io_timeout {
            upstream.set_read_timeout(Some(timeout))?;
            upstream.set_write_timeout(Some(timeout))?;
        }
        let target_path = path_override.unwrap_or(&request.path);
        let body = replace_model(&request.body, model);
        write!(upstream, "{} {} HTTP/1.1\r\n", request.method, target_path)?;
        let mut inbound_proto: Option<&str> = None;
        let mut prior_xff: Option<&str> = None;
        for (name, value) in &request.headers {
            if name.eq_ignore_ascii_case("x-forwarded-proto") {
                let p = value.split(',').next().unwrap_or("").trim();
                if p.eq_ignore_ascii_case("https") {
                    inbound_proto = Some("https");
                } else if p.eq_ignore_ascii_case("http") {
                    inbound_proto = Some("http");
                }
                continue;
            }
            if name.eq_ignore_ascii_case("x-forwarded-for") {
                let trimmed = value.trim();
                if !trimmed.is_empty() {
                    prior_xff = Some(trimmed);
                }
                continue;
            }
            if name.eq_ignore_ascii_case("x-real-ip")
                || name.eq_ignore_ascii_case("host")
                || name.eq_ignore_ascii_case("content-length")
                || name.eq_ignore_ascii_case("accept-encoding")
                || HOP_BY_HOP.iter().any(|h| name.eq_ignore_ascii_case(h))
            {
                continue;
            }
            write!(upstream, "{name}: {value}\r\n")?;
        }
        let client_ip = client
            .peer_addr()
            .map(|a| a.ip().to_string())
            .unwrap_or_else(|_| "unknown".to_string());
        let xff_chain = match prior_xff {
            Some(existing) if config.ui_trust_proxy_headers => format!("{existing}, {client_ip}"),
            _ => client_ip.clone(),
        };
        let proto = if config.ui_trust_proxy_headers {
            inbound_proto.unwrap_or("http")
        } else {
            "http"
        };
        let host_header = if host.contains(':') && !host.starts_with('[') {
            format!("[{host}]:{port}")
        } else {
            format!("{host}:{port}")
        };
        write!(
            upstream,
            "Host: {host_header}\r\nAccept-Encoding: identity\r\nX-Forwarded-For: {xff_chain}\r\nX-Real-Ip: {client_ip}\r\nX-Forwarded-Proto: {proto}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )?;
        upstream.write_all(&body)?;
        upstream.flush()?;
        Ok(upstream)
    }

    pub fn forward_attempt(
        client: &mut TcpStream,
        request: &Request,
        config: &Config,
        model: &str,
    ) -> io::Result<ResponseHead> {
        let mut upstream = Self::open_upstream(client, request, config, model)?;
        let head = read_response_head(&mut upstream)?;
        if !crate::gateway::retry::is_safe_to_retry(head.status) {
            stream_response(client, &mut upstream, head.clone(), &request.body)?;
        }
        Ok(head)
    }
}
