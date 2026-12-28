//! Loopback `stdio-stream` Personal Module & Gateway Router Mock Harness.

use serde_json::{json, Value};
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;
use toolcase_gateway::config::ConfigStore;
use toolcase_gateway::gateway::modules::{ModuleToolDefinition, PersonalManifest};

#[derive(Debug, Clone)]
pub enum MockStdioModuleMode {
    HealthyMcpAndSendfile,
    CrashWithStderr(String),
}

pub struct MockStdioModuleFixture {
    root_dir: PathBuf,
    pub manifest: PersonalManifest,
    pub sample_mp4_bytes: Vec<u8>,
}

impl MockStdioModuleFixture {
    pub fn create(module_id: &str, mode: MockStdioModuleMode) -> Self {
        let root_dir =
            std::env::temp_dir().join(format!("gw_mock_mod_{module_id}_{}", uuid::Uuid::new_v4()));
        let mod_dir = root_dir.join("modules").join(module_id);
        let media_dir = mod_dir.join("media");
        fs::create_dir_all(&media_dir).expect("create mock module media dir");

        let mut sample_mp4_bytes = vec![0x33u8; 64];
        sample_mp4_bytes[0..4].copy_from_slice(&24u32.to_be_bytes());
        sample_mp4_bytes[4..12].copy_from_slice(b"ftypmp42");
        let sample_mp4_path = media_dir.join("sample.mp4");
        fs::write(&sample_mp4_path, &sample_mp4_bytes).expect("write sample.mp4");

        let outside_probe_mp4 = root_dir.join("outside_probe.mp4");
        fs::write(&outside_probe_mp4, b"\x00\x00\x00\x18ftypmp42OUTSIDE_PROBE")
            .expect("write outside probe");

        #[cfg(unix)]
        {
            let symlink_path = media_dir.join("escape_link.mp4");
            let _ = std::os::unix::fs::symlink(&outside_probe_mp4, &symlink_path);
        }

        let entrypoint = mod_dir.join("run_mock.py");
        let namespace = format!("/custom/{module_id}");
        let script = match mode {
            MockStdioModuleMode::HealthyMcpAndSendfile => build_healthy_python_stdio_script(
                module_id,
                &namespace,
                &sample_mp4_path,
                &media_dir.join("escape_link.mp4"),
                &outside_probe_mp4,
            ),
            MockStdioModuleMode::CrashWithStderr(msg) => format!(
                "#!/usr/bin/env python3\nimport sys\nsys.stderr.write({:?} + '\\n')\nsys.stderr.flush()\nsys.exit(1)\n",
                msg
            ),
        };
        fs::write(&entrypoint, script).expect("write mock entrypoint");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&root_dir, fs::Permissions::from_mode(0o700))
                .expect("chmod 0700 root_dir");
            fs::set_permissions(&entrypoint, fs::Permissions::from_mode(0o700))
                .expect("chmod 0700 entrypoint");
        }

        let manifest = PersonalManifest {
            id: module_id.to_string(),
            name: format!("Mock {module_id}"),
            short_name: Some(module_id.to_string()),
            version: "1.0.0".to_string(),
            namespace,
            entrypoint: entrypoint.to_string_lossy().to_string(),
            protocol: "stdio-stream".to_string(),
            capabilities: vec!["mcp".to_string(), "http".to_string()],
            icon: None,
            config_schema: None,
            permissions: Vec::new(),
            group: None,
            source: None,
            tools: Some(vec![ModuleToolDefinition {
                name: "inspect_headers".to_string(),
                description: "Echo sanitized request headers received over stdio-stream"
                    .to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": { "probe": { "type": "string" } }
                }),
            }]),
            doc_url: None,
            doc_content: None,
            database: None,
            preserve_paths: Vec::new(),
        };

        Self {
            root_dir,
            manifest,
            sample_mp4_bytes,
        }
    }

    pub fn register_into(&self, store: &ConfigStore) {
        let reg = store.module_registry();
        let mut guard = reg.write().expect("write module registry");
        guard
            .register_personal_module(self.manifest.clone())
            .expect("register mock module");
    }
}

impl Drop for MockStdioModuleFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root_dir);
    }
}

fn build_healthy_python_stdio_script(
    module_id: &str,
    namespace: &str,
    valid_mp4: &Path,
    symlink_mp4: &Path,
    outside_mp4: &Path,
) -> String {
    format!(
        r#"#!/usr/bin/env python3
import json
import sys

MOD_ID = {mod_id:?}
NS = {ns:?}
VALID_MP4 = {valid:?}
SYMLINK_MP4 = {sym:?}
OUTSIDE_MP4 = {out:?}

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    try:
        frame = json.loads(raw)
    except Exception:
        sys.stdout.write(json.dumps({{"status": 400, "headers": {{"content-type": "application/json"}}, "body": {{"error": "bad_ndjson"}}}}) + "\n")
        sys.stdout.flush()
        continue

    req_id = frame.get("id", "")
    raw_path = str(frame.get("path", "")).split("?", 1)[0]
    rel_path = raw_path[len(NS):] if raw_path.startswith(NS) else raw_path
    if not rel_path.startswith("/"):
        rel_path = "/" + rel_path

    raw_h = frame.get("headers") or {{}}
    h_pairs = raw_h.items() if isinstance(raw_h, dict) else raw_h
    headers = {{str(pair[0]).lower(): str(pair[1]) for pair in h_pairs if len(pair) == 2}}

    if rel_path == "/health":
        resp = {{"id": req_id, "status": 200, "headers": {{"content-type": "application/json"}}, "body": {{"status": "healthy", "module": MOD_ID}}}}
    elif rel_path == "/echo-headers":
        resp = {{"id": req_id, "status": 200, "headers": {{"content-type": "application/json"}}, "body": {{"received_headers": headers}}}}
    elif rel_path == "/media/valid":
        resp = {{"id": req_id, "status": 200, "headers": {{"content-type": "video/mp4", "x-gateway-sendfile": VALID_MP4}}, "body": ""}}
    elif rel_path == "/media/range":
        resp = {{"id": req_id, "status": 206, "headers": {{"content-type": "video/mp4", "content-range": "bytes 4-11/64", "x-gateway-sendfile": VALID_MP4, "x-gateway-sendfile-range": "4-11"}}, "body": ""}}
    elif rel_path == "/media/symlink":
        resp = {{"id": req_id, "status": 200, "headers": {{"content-type": "video/mp4", "x-gateway-sendfile": SYMLINK_MP4}}, "body": ""}}
    elif rel_path == "/media/outside":
        resp = {{"id": req_id, "status": 200, "headers": {{"content-type": "video/mp4", "x-gateway-sendfile": OUTSIDE_MP4}}, "body": ""}}
    elif rel_path == "/mcp":
        raw_body = frame.get("body") or "{{}}"
        rpc = json.loads(raw_body) if isinstance(raw_body, str) else raw_body
        rpc_id = rpc.get("id", 1)
        method = rpc.get("method", "")
        if method == "initialize":
            rpc_res = {{"protocolVersion": "2025-03-26", "capabilities": {{"tools": {{}}}}, "serverInfo": {{"name": MOD_ID, "version": "1.0.0"}}}}
        elif method == "tools/list":
            rpc_res = {{"tools": [{{"name": "inspect_headers", "description": "Echo headers", "inputSchema": {{"type": "object"}}}}]}}
        else:
            rpc_res = {{"content": [{{"type": "text", "text": json.dumps({{"module": MOD_ID, "headers": headers}})}}]}}
        resp = {{"id": req_id, "status": 200, "headers": {{"content-type": "application/json"}}, "body": {{"jsonrpc": "2.0", "id": rpc_id, "result": rpc_res}}}}
    else:
        resp = {{"id": req_id, "status": 404, "headers": {{"content-type": "application/json"}}, "body": {{"error": "not_found"}}}}

    sys.stdout.write(json.dumps(resp) + "\n")
    sys.stdout.flush()
"#,
        mod_id = module_id,
        ns = namespace,
        valid = valid_mp4.to_string_lossy(),
        sym = symlink_mp4.to_string_lossy(),
        out = outside_mp4.to_string_lossy(),
    )
}

#[derive(Debug, Clone)]
pub struct RawHttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl RawHttpResponse {
    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).expect("parse response JSON body")
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

pub struct LoopbackGatewayHarness {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl LoopbackGatewayHarness {
    pub fn start(store: ConfigStore) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback gateway harness");
        let addr = listener.local_addr().expect("gateway harness addr");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_cl = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            while !stop_cl.load(Ordering::Acquire) {
                let Ok((client, _)) = listener.accept() else {
                    break;
                };
                if stop_cl.load(Ordering::Acquire) {
                    break;
                }
                let store_req = store.clone();
                let _ = toolcase_gateway::route_request(client, &store_req);
            }
        });

        Self {
            addr,
            stop,
            handle: Some(handle),
        }
    }

    pub fn request(
        &self,
        method: &str,
        path: &str,
        extra_headers: &[(&str, &str)],
        json_body: Option<&Value>,
    ) -> RawHttpResponse {
        let mut stream = TcpStream::connect(self.addr).expect("connect gateway harness");
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .expect("set read timeout");
        let body_bytes = json_body
            .map(|v| serde_json::to_vec(v).expect("serialize request json"))
            .unwrap_or_default();

        let mut req = format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n");
        for (k, v) in extra_headers {
            req.push_str(&format!("{k}: {v}\r\n"));
        }
        if json_body.is_some() {
            req.push_str(&format!(
                "Content-Type: application/json\r\nContent-Length: {}\r\n",
                body_bytes.len()
            ));
        }
        req.push_str("Connection: close\r\n\r\n");
        stream
            .write_all(req.as_bytes())
            .expect("write request headers");
        if !body_bytes.is_empty() {
            stream
                .write_all(&body_bytes)
                .expect("write request payload");
        }
        stream.flush().expect("flush request");

        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).expect("read gateway response");
        let split = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("valid HTTP response delimiter");
        let head = String::from_utf8_lossy(&raw[..split]);
        let mut lines = head.split("\r\n");
        let status_line = lines.next().expect("HTTP status line");
        let status = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|c| c.parse::<u16>().ok())
            .expect("HTTP status code");
        let mut headers = Vec::new();
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                headers.push((k.trim().to_string(), v.trim().to_string()));
            }
        }
        RawHttpResponse {
            status,
            headers,
            body: raw[split + 4..].to_vec(),
        }
    }
}

impl Drop for LoopbackGatewayHarness {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(100));
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}
