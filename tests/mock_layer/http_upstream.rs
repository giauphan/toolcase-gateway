//! Deterministic loopback HTTP upstream mock server with fault injection and request recording.

use serde_json::Value;
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

const MAX_MOCK_HEADER_BYTES: usize = 65_536;
const MAX_MOCK_BODY_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone)]
pub struct MockHttpReply {
    pub status: u16,
    pub reason: &'static str,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl MockHttpReply {
    pub fn json_ok(payload: &Value) -> Self {
        Self {
            status: 200,
            reason: "OK",
            headers: vec![("Content-Type".to_string(), "application/json".to_string())],
            body: serde_json::to_vec(payload).expect("serialize mock json"),
        }
    }

    pub fn raw_bytes(status: u16, reason: &'static str, content_type: &str, body: Vec<u8>) -> Self {
        Self {
            status,
            reason,
            headers: vec![("Content-Type".to_string(), content_type.to_string())],
            body,
        }
    }

    pub fn redirect_302(location: &str) -> Self {
        Self {
            status: 302,
            reason: "Found",
            headers: vec![("Location".to_string(), location.to_string())],
            body: Vec::new(),
        }
    }

    pub fn too_many_requests_429(retry_after_secs: u64) -> Self {
        Self {
            status: 429,
            reason: "Too Many Requests",
            headers: vec![
                ("Content-Type".to_string(), "application/json".to_string()),
                ("Retry-After".to_string(), retry_after_secs.to_string()),
            ],
            body: br#"{"error":"rate_limited"}"#.to_vec(),
        }
    }

    pub fn bad_gateway_502(detail: &str) -> Self {
        Self {
            status: 502,
            reason: "Bad Gateway",
            headers: vec![("Content-Type".to_string(), "text/plain".to_string())],
            body: detail.as_bytes().to_vec(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct RecordedHttpRequest {
    pub method: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl RecordedHttpRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

pub struct LoopbackHttpMockServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    replies: Arc<Mutex<VecDeque<MockHttpReply>>>,
    recorded: Arc<Mutex<Vec<RecordedHttpRequest>>>,
    handle: Option<JoinHandle<()>>,
}

impl LoopbackHttpMockServer {
    pub fn start(initial_replies: Vec<MockHttpReply>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback http mock");
        let addr = listener.local_addr().expect("mock local addr");
        let stop = Arc::new(AtomicBool::new(false));
        let replies = Arc::new(Mutex::new(VecDeque::from(initial_replies)));
        let recorded = Arc::new(Mutex::new(Vec::new()));

        let stop_cl = Arc::clone(&stop);
        let replies_cl = Arc::clone(&replies);
        let recorded_cl = Arc::clone(&recorded);

        let handle = thread::spawn(move || {
            while !stop_cl.load(Ordering::Acquire) {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                if stop_cl.load(Ordering::Acquire) {
                    break;
                }
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                if let Some(req) = parse_inbound_http_request(&mut stream) {
                    recorded_cl.lock().expect("lock recorded").push(req);
                    let reply = replies_cl
                        .lock()
                        .expect("lock replies")
                        .pop_front()
                        .unwrap_or_else(|| {
                            MockHttpReply::raw_bytes(
                                404,
                                "Not Found",
                                "application/json",
                                br#"{"error":"mock_queue_exhausted"}"#.to_vec(),
                            )
                        });
                    let _ = write_mock_http_reply(&mut stream, &reply);
                }
            }
        });

        Self {
            addr,
            stop,
            replies,
            recorded,
            handle: Some(handle),
        }
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn url(&self, path: &str) -> String {
        let clean = if path.starts_with('/') {
            path.to_string()
        } else {
            format!("/{path}")
        };
        format!("http://{}{clean}", self.addr)
    }

    pub fn enqueue(&self, reply: MockHttpReply) {
        self.replies.lock().expect("lock replies").push_back(reply);
    }

    pub fn recorded_requests(&self) -> Vec<RecordedHttpRequest> {
        self.recorded.lock().expect("lock recorded").clone()
    }
}

impl Drop for LoopbackHttpMockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(100));
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn parse_inbound_http_request(stream: &mut TcpStream) -> Option<RecordedHttpRequest> {
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 2048];
    let header_end = loop {
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = find_header_end(&buf) {
            break pos;
        }
        if buf.len() > MAX_MOCK_HEADER_BYTES {
            return None;
        }
    };

    let head_str = String::from_utf8_lossy(&buf[..header_end]);
    let mut lines = head_str.split("\r\n");
    let req_line = lines.next()?;
    let mut parts = req_line.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();

    let mut headers = Vec::new();
    let mut content_len = 0usize;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_string();
            let val = v.trim().to_string();
            if key.eq_ignore_ascii_case("content-length") {
                content_len = val.parse::<usize>().unwrap_or(0).min(MAX_MOCK_BODY_BYTES);
            }
            headers.push((key, val));
        }
    }

    let body_start = header_end + 4;
    let initial = &buf[body_start..];
    let capped_initial = &initial[..initial.len().min(content_len)];
    let mut body = Vec::with_capacity(content_len);
    body.extend_from_slice(capped_initial);
    while body.len() < content_len {
        let remaining = content_len - body.len();
        let read_cap = remaining.min(chunk.len());
        let n = stream.read(&mut chunk[..read_cap]).ok()?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
    }

    Some(RecordedHttpRequest {
        method,
        path,
        headers,
        body,
    })
}

fn write_mock_http_reply(stream: &mut TcpStream, reply: &MockHttpReply) -> std::io::Result<()> {
    let mut head = format!(
        "HTTP/1.1 {} {}\r\nContent-Length: {}\r\nConnection: close\r\n",
        reply.status,
        reply.reason,
        reply.body.len()
    );
    for (k, v) in &reply.headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    stream.write_all(&reply.body)?;
    stream.flush()
}
